//! `kani-v1` closure receipts (ADR 0189): a run whose whole input closure is
//! unchanged replays the stored results of the run that established it,
//! without building or running CBMC.
//!
//! A receipt binds a request key and a file closure. The request key covers
//! everything that is not a file: the tool identity, the supervisor binary,
//! the project, Cargo home and kept target paths, the exact harness selection
//! and Kani arguments, the bounds and limits, the driver's fixed environment
//! and the workspace as `cargo metadata --no-deps` describes it. The closure
//! is read from the kept target after the run (see `closure`). A receipt
//! is stored only when every harness has a completed result with clean
//! supervision evidence (ADR 0182), and only when nothing outside the kept
//! target changed after the run started. A timeout, out-of-memory, crash or
//! any other no-claim is never stored, and nothing is stored for a run with
//! one.
//!
//! A hit restores the original captures into the new capture directory and
//! is decoded, judged and discovered by the same code as a live run, so its
//! output is the stored run's output. Any store, closure or replay problem is
//! a miss: the real tools run.

mod closure;
pub(crate) mod routes;
mod signed;
mod store;

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use store::Store;
use store::{Blob, NAMESPACE, Receipt, sha256};

/// A receipt store that cannot be used; runs proceed without receipts.
#[derive(Debug)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "warning[SAIL6360]: Kani receipt store: {}", self.0)
    }
}

impl std::error::Error for Error {}

/// What one run did with receipts. Only [`Status::Hit`] replays results.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Status {
    /// Receipts were not requested.
    Off,
    /// Results replayed from a receipt: nothing in the input closure
    /// changed since the run that established it.
    Hit {
        /// The request key.
        key: String,
        /// The receipt: the SHA-256 of its closure.
        receipt: String,
        /// The original run's capture directory.
        original_capture: String,
        /// How many closure paths were checked.
        closure_paths: usize,
        /// Trusted Ed25519 key ID for a signed CI hit.
        #[serde(skip_serializing_if = "Option::is_none")]
        signer: Option<String>,
    },
    /// The run ran and its results were stored as a receipt.
    Stored {
        /// The request key.
        key: String,
        /// The receipt.
        receipt: String,
        /// How many closure paths it binds.
        closure_paths: usize,
        /// Why the configured signed CI receipt was refused before running.
        #[serde(skip_serializing_if = "Option::is_none")]
        replay_refused: Option<String>,
    },
    /// The run ran and nothing was stored, for this reason.
    NotStored {
        /// `SAIL6361` ineligible inputs, `SAIL6362` a no-claim or incomplete
        /// result, `SAIL6363` an input changed during the run, `SAIL6364` a
        /// store error, `SAIL6365` the request could not be keyed, `SAIL6366` a
        /// default-mode option without stock conformance coverage.
        code: String,
        /// Why.
        reason: String,
        /// Why a stored receipt was not replayed, when one matched.
        #[serde(skip_serializing_if = "Option::is_none")]
        replay_refused: Option<String>,
    },
}

impl Status {
    fn not_stored(code: &str, reason: impl Into<String>) -> Self {
        Self::NotStored {
            code: code.into(),
            reason: reason.into(),
            replay_refused: None,
        }
    }

    /// Whether the results were replayed from a receipt.
    #[must_use]
    pub fn hit(&self) -> bool {
        matches!(self, Self::Hit { .. })
    }

    /// The Ed25519 key ID of a signed CI hit, when present.
    #[must_use]
    pub fn signer(&self) -> Option<&str> {
        match self {
            Self::Hit { signer, .. } => signer.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn capture_refusal(&self, reason: String) -> String {
        if self.signer().is_some() {
            format!("SAIL6371: Kani CI capture was refused: {reason}")
        } else {
            reason
        }
    }

    pub(crate) fn provenance(&self) -> Option<sail_api::bounded::Provenance> {
        if self.signer().is_some() {
            Some(sail_api::bounded::Provenance::ReceiptShared)
        } else {
            self.hit()
                .then_some(sail_api::bounded::Provenance::ReceiptLocal)
        }
    }
}

/// Everything a request key binds besides the file closure.
#[derive(Serialize)]
pub(crate) struct Identity<'a> {
    pub(crate) single: bool,
    pub(crate) tools: String,
    pub(crate) stage: &'a str,
    pub(crate) supervisor_sha256: String,
    pub(crate) project: &'a str,
    pub(crate) cargo_home: &'a str,
    pub(crate) target: &'a str,
    pub(crate) harnesses: Vec<&'a str>,
    pub(crate) unwind: Option<u32>,
    pub(crate) jobs: Option<String>,
    pub(crate) arguments: Vec<String>,
    pub(crate) process_limit_ms: u128,
    pub(crate) budget: u64,
    pub(crate) harness_memory_max: u64,
    pub(crate) fault_substitute: Option<String>,
    pub(crate) cbmc_store: Option<(String, u64)>,
    pub(crate) environment: Vec<(&'a str, String)>,
    /// A non-default solver policy. Absent in default mode, so default keys
    /// are unchanged; present, it keeps every other policy's receipts apart
    /// from default mode's even if a caller forgets to turn receipts off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) solver_policy: Option<&'static str>,
}

/// A request keyed and ready for lookup and, after a live run, recording.
pub(crate) struct Prepared<'s> {
    store: &'s Store,
    key: String,
    started: SystemTime,
    target: PathBuf,
    workspace_root: PathBuf,
    manifests: Vec<PathBuf>,
    members: Vec<String>,
    stage: PathBuf,
    tool_path: String,
}

/// SHA-256 of a file, streamed. A digest [`prefetch_file_sha256`] started
/// for the same path in this process is taken instead of hashing again.
pub(crate) fn file_sha256(path: &Path) -> Result<String, String> {
    let prefetched = prefetched()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(path);
    match prefetched.map(std::thread::JoinHandle::join) {
        Some(Ok(digest)) => digest,
        Some(Err(_)) | None => hash_file(path),
    }
}

fn hash_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut digest = <sha2::Sha256 as sha2::Digest>::new();
    let mut buffer = vec![0_u8; 1 << 20];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => sha2::Digest::update(&mut digest, &buffer[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    Ok(format!("{:x}", sha2::Digest::finalize(digest)))
}

type Prefetched =
    std::collections::HashMap<PathBuf, std::thread::JoinHandle<Result<String, String>>>;

fn prefetched() -> &'static std::sync::Mutex<Prefetched> {
    static PREFETCHED: std::sync::OnceLock<std::sync::Mutex<Prefetched>> =
        std::sync::OnceLock::new();
    PREFETCHED.get_or_init(std::sync::Mutex::default)
}

/// Start hashing `path` on a thread, so that a later receipt key in this
/// process, which binds the file's digest (the supervisor binary's), does not
/// wait for it. The bytes hashed are the file's bytes when the thread reads
/// them, as when the key hashes them itself; a thread that cannot start, or
/// fails, leaves the key to hash the file as before.
pub fn prefetch_file_sha256(path: &Path) {
    let owned = path.to_path_buf();
    let Ok(handle) = std::thread::Builder::new()
        .name("prefetch-digest".into())
        .spawn(move || hash_file(&owned))
    else {
        return;
    };
    prefetched()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.to_path_buf(), handle);
}

/// How the workspace is described: `cargo metadata --no-deps --offline` run
/// with the staged Cargo and the driver's environment.
pub(crate) struct Metadata<'a> {
    pub(crate) cargo: PathBuf,
    pub(crate) project: &'a Path,
    pub(crate) manifest: &'a Path,
    pub(crate) environment: &'a [(String, String)],
    pub(crate) tool_path: &'a str,
    pub(crate) directory: &'a Path,
}

const METADATA_LIMIT: Duration = Duration::from_secs(60);
const MAX_METADATA_BYTES: u64 = 64 * 1024 * 1024;
/// Revision 11: harness identity includes the crate, and the evidence's
/// unwind bound follows the manifest's Kani flags.
const ELIGIBILITY_REVISION: u32 = 11;

fn metadata(request: &Metadata<'_>) -> Result<Vec<u8>, String> {
    let output = request.directory.join("cargo-metadata.json");
    let errors = request.directory.join("cargo-metadata.stderr");
    let mut child = Command::new(&request.cargo)
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .arg("--manifest-path")
        .arg(request.manifest)
        .current_dir(request.project)
        .env_clear()
        .envs(request.environment.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&output).map_err(|e| e.to_string())?)
        .stderr(std::fs::File::create(&errors).map_err(|e| e.to_string())?)
        .spawn()
        .map_err(|e| format!("cargo metadata: {e}"))?;
    let deadline = Instant::now() + METADATA_LIMIT;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("cargo metadata did not finish".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    if !status.success() {
        return Err(format!("cargo metadata exited {status}"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&output)
        .map_err(|e| e.to_string())?
        .take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_METADATA_BYTES {
        return Err("cargo metadata output exceeds its bound".into());
    }
    Ok(bytes)
}

/// Kani reads these three tables in the same explicit Cargo manifest. The
/// top-level form is deliberately absent from Cargo's JSON metadata.
pub(crate) fn kani_manifest_option(document: &toml::Table, option: &str) -> bool {
    [
        document.get("kani"),
        document
            .get("package")
            .and_then(|table| table.get("metadata")?.get("kani")),
        document
            .get("workspace")
            .and_then(|table| table.get("metadata")?.get("kani")),
    ]
    .into_iter()
    .flatten()
    .any(|kani| {
        kani.get("flags")
            .is_some_and(|flags| flags.get(option).is_some())
    })
}

/// The Kani flags the driver merges from the manifest's three tables, with
/// its precedence: `[kani.flags]` over `[package.metadata.kani.flags]` over
/// `[workspace.metadata.kani.flags]`. A `flags` entry that is not a table is
/// ignored, as the driver ignores it.
fn kani_manifest_flags(document: &toml::Table) -> toml::Table {
    let mut merged = toml::Table::new();
    for kani in [
        document
            .get("workspace")
            .and_then(|table| table.get("metadata")?.get("kani")),
        document
            .get("package")
            .and_then(|table| table.get("metadata")?.get("kani")),
        document.get("kani"),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(flags) = kani.get("flags").and_then(toml::Value::as_table) {
            merged.extend(
                flags
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
        }
    }
    merged
}

/// The merged Kani flags of the manifest at `path`, as the driver reads them.
/// `Err` when the manifest cannot be read.
pub(crate) fn manifest_kani_flags(path: &Path) -> Result<toml::Table, String> {
    Ok(kani_manifest_flags(&read_manifest(path)?))
}

/// Every value the driver passes for `flag` from merged manifest flags, in
/// order: a string is one value and an array of strings one per element.
/// `Err` for any other form, which the driver refuses.
pub(crate) fn flag_strings(flags: &toml::Table, flag: &str) -> Result<Vec<String>, String> {
    match flags.get(flag) {
        None => Ok(Vec::new()),
        Some(toml::Value::String(value)) => Ok(vec![value.clone()]),
        Some(toml::Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("a manifest {flag} value is not a string"))
            })
            .collect(),
        Some(_) => Err(format!("the manifest {flag} is not a string")),
    }
}

/// Every `--harness-timeout` value the driver takes from the manifest at
/// `path`. `Err` when the manifest cannot be read or a value is not one the
/// driver would pass as a duration.
pub(crate) fn manifest_harness_timeouts(path: &Path) -> Result<Vec<String>, String> {
    flag_strings(&manifest_kani_flags(path)?, "harness-timeout")
}

fn read_manifest(path: &Path) -> Result<toml::Table, String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .take(MAX_METADATA_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() as u64 > MAX_METADATA_BYTES {
        return Err("Cargo manifest exceeds the Kani receipt bound".into());
    }
    text.parse::<toml::Table>().map_err(|e| e.to_string())
}

fn manifest_allows_receipt(path: &Path) -> Result<(), String> {
    let document = read_manifest(path)?;
    if kani_manifest_option(&document, "cbmc-args") {
        return Err("Cargo manifest supplies opaque CBMC arguments".into());
    }
    Ok(())
}

/// Key the request. `Err` is the reason no receipt can be used or stored.
pub(crate) fn prepare<'s>(
    store: &'s Store,
    identity: &Identity<'_>,
    request: &Metadata<'_>,
) -> Result<Prepared<'s>, Status> {
    let started = SystemTime::now();
    let unkeyed = |reason: String| Status::not_stored("SAIL6365", reason);
    manifest_allows_receipt(request.manifest)
        .map_err(|reason| Status::not_stored("SAIL6361", reason))?;
    let described = metadata(request).map_err(unkeyed)?;
    let value: Value =
        serde_json::from_slice(&described).map_err(|e| unkeyed(format!("cargo metadata: {e}")))?;
    let workspace_root = value["workspace_root"]
        .as_str()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| unkeyed("cargo metadata names no workspace root".into()))?;
    let manifests = value["packages"]
        .as_array()
        .map(|packages| {
            packages
                .iter()
                .filter_map(|package| package["manifest_path"].as_str().map(PathBuf::from))
                .collect()
        })
        .unwrap_or_default();
    let members = value["packages"]
        .as_array()
        .map(|packages| {
            packages
                .iter()
                .filter_map(|package| package["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let framed = serde_json::to_vec(&(
        NAMESPACE,
        ELIGIBILITY_REVISION,
        env!("CARGO_PKG_VERSION"),
        identity,
        sha256(&described),
    ))
    .map_err(|e| unkeyed(e.to_string()))?;
    Ok(Prepared {
        store,
        key: sha256(&framed),
        started,
        target: PathBuf::from(identity.target),
        workspace_root,
        manifests,
        members,
        stage: PathBuf::from(identity.stage),
        tool_path: request.tool_path.to_owned(),
    })
}

/// A matching receipt with its verified captures.
pub(crate) struct Hit {
    status: Status,
    receipt: Receipt,
    blobs: Vec<(String, Vec<u8>)>,
}

/// Run-level observations that remain about the original attempt on replay.
#[derive(Deserialize, Serialize)]
pub(crate) struct RunObservations {
    pub(crate) scope_leftovers: Option<u64>,
    pub(crate) cbmc_store_used: bool,
}

impl Hit {
    /// Original run-level observations, verified with the other captures.
    pub(crate) fn observations(&self) -> Result<RunObservations, String> {
        let (_, bytes) = self
            .blobs
            .iter()
            .find(|(name, _)| name == "run-observations.json")
            .ok_or_else(|| "the receipt lacks run-observations.json".to_owned())?;
        serde_json::from_slice(bytes).map_err(|e| format!("run-observations.json: {e}"))
    }

    /// The status a successful replay reports.
    pub(crate) fn status(&self) -> Status {
        self.status.clone()
    }

    /// The codegen metadata the original run discovered its harnesses from,
    /// by original path.
    pub(crate) fn discovered(&self) -> Result<Vec<(PathBuf, Vec<u8>)>, String> {
        self.receipt
            .discovered
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let name = format!("discovered/{index}.kani-metadata.json");
                self.blobs
                    .iter()
                    .find(|(stored, _)| *stored == name)
                    .map(|(_, bytes)| (PathBuf::from(path), bytes.clone()))
                    .ok_or_else(|| format!("the receipt lacks {name}"))
            })
            .collect()
    }

    /// Write the original captures into the new capture `directory`.
    /// `request.json` is Sail's own record of the invocation: it is moved to
    /// the new directory and names the receipt it was replayed from.
    pub(crate) fn restore(&self, directory: &Path) -> Result<(), String> {
        let new = directory
            .to_str()
            .ok_or_else(|| "capture path is not UTF-8".to_owned())?;
        for (name, bytes) in &self.blobs {
            let path = directory.join(name);
            if let Some(parent) = path.parent() {
                std::os::unix::fs::DirBuilderExt::mode(
                    std::fs::DirBuilder::new().recursive(true),
                    0o700,
                )
                .create(parent)
                .map_err(|e| e.to_string())?;
            }
            let bytes = if name == "request.json" {
                let mut value: Value =
                    serde_json::from_slice(bytes).map_err(|e| format!("request.json: {e}"))?;
                relocate(&mut value, &self.receipt.capture, new);
                value["input_closure_authenticated"] = Value::Bool(true);
                value["replayed_from"] = serde_json::json!({
                    "namespace": NAMESPACE,
                    "key": self.receipt.key,
                    "receipt": self.receipt.closure_sha256,
                    "capture": self.receipt.capture,
                });
                if let Some(signer) = self.status.signer() {
                    value["replayed_from"]["signer"] = Value::String(signer.to_owned());
                }
                serde_json::to_vec_pretty(&value).map_err(|e| e.to_string())?
            } else {
                bytes.clone()
            };
            let mut file = std::fs::OpenOptions::new();
            std::os::unix::fs::OpenOptionsExt::mode(file.write(true).create_new(true), 0o600);
            std::io::Write::write_all(&mut file.open(&path).map_err(|e| e.to_string())?, &bytes)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// A damaged receipt can fall through to live verification. A target whose
/// freshness could not be repaired must not be used after matching a receipt.
pub(crate) enum LookupError {
    Capture(String),
    Target(String),
}

fn relocate(value: &mut Value, old: &str, new: &str) {
    match value {
        Value::String(text) if text.contains(old) => *text = text.replace(old, new),
        Value::Array(items) => items.iter_mut().for_each(|item| relocate(item, old, new)),
        Value::Object(map) => map.values_mut().for_each(|item| relocate(item, old, new)),
        _ => {}
    }
}

/// The captures a receipt keeps: everything the decoder, the supervision
/// judge and the conformance harness read.
fn captured(
    directory: &Path,
    discovered: &[PathBuf],
    observations: &RunObservations,
) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut names: Vec<String> = ["request.json", "stdout", "stderr", "exit", "export.json"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    if directory.join("harness-order").is_file() {
        names.push("harness-order".into());
    }
    names.push("supervision/cgroup.json".into());
    let records = directory.join("supervision/records");
    let mut found: Vec<String> = std::fs::read_dir(&records)
        .map_err(|e| format!("{}: {e}", records.display()))?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.') && closure::suffixed(name, "json"))
        .map(|name| format!("supervision/records/{name}"))
        .collect();
    found.sort();
    names.extend(found);
    if names.len() + discovered.len() + 1 > store::MAX_BLOBS {
        return Err("too many capture files".into());
    }
    let mut blobs = names
        .into_iter()
        .map(|name| {
            if !store::valid_name(&name) {
                return Err(format!("unsupported capture name {name}"));
            }
            let path = directory.join(&name);
            let metadata =
                std::fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            if !metadata.is_file()
                || metadata.len() > crate::execution::MAX_BATCH_CAPTURE_BYTES as u64
            {
                return Err(format!("{} is not a bounded regular file", path.display()));
            }
            let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok((name, bytes))
        })
        .collect::<Result<Vec<_>, String>>()?;
    blobs.push((
        "run-observations.json".into(),
        serde_json::to_vec(observations).map_err(|e| e.to_string())?,
    ));
    for (index, path) in discovered.iter().enumerate() {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        blobs.push((format!("discovered/{index}.kani-metadata.json"), bytes));
    }
    Ok(blobs)
}

/// What a live run recorded, for [`Prepared::record`].
pub(crate) struct Run<'a> {
    pub(crate) capture: &'a Path,
    pub(crate) target: &'a Path,
    pub(crate) project: &'a Path,
    pub(crate) cargo_home: &'a Path,
    pub(crate) discovered: &'a [PathBuf],
    pub(crate) harnesses: Vec<crate::HarnessId>,
    pub(crate) observations: RunObservations,
}

impl Prepared<'_> {
    /// Repair contradicted Cargo freshness before invoking the real driver.
    pub(crate) fn refresh_target(&self) -> Result<(), String> {
        closure::invalidate_stale(&self.target, &self.workspace_root)
    }

    /// The newest receipt of this request whose closure is current, with its
    /// captures verified. Repair the kept target even though replay skips Cargo.
    pub(crate) fn lookup(&self) -> Result<Option<Hit>, LookupError> {
        let mut memo = std::collections::BTreeMap::new();
        for (directory, receipt) in self.store.candidates(&self.key) {
            if !closure::current(&receipt.closure, &mut memo) {
                continue;
            }
            let blobs = Store::blobs(&directory, &receipt).map_err(LookupError::Capture)?;
            return self.hit(receipt, blobs, None).map(Some);
        }
        let Some(ci) = &self.store.ci else {
            return Ok(None);
        };
        let candidate = ci.candidate(&self.key).map_err(LookupError::Capture)?;
        if !closure::current(&candidate.receipt.closure, &mut memo) {
            return Err(LookupError::Capture(
                "SAIL6372: Kani CI source closure differs".into(),
            ));
        }
        self.hit(candidate.receipt, candidate.blobs, Some(candidate.signer))
            .map(Some)
    }

    fn hit(
        &self,
        receipt: Receipt,
        blobs: Vec<(String, Vec<u8>)>,
        signer: Option<String>,
    ) -> Result<Hit, LookupError> {
        routes::validate_bundle(&blobs, &self.stage, &self.tool_path).map_err(|error| {
            let reason = if signer.is_some() {
                format!("SAIL6371: Kani CI solver route: {error}")
            } else {
                error
            };
            LookupError::Capture(reason)
        })?;
        self.refresh_target().map_err(LookupError::Target)?;
        Ok(Hit {
            status: Status::Hit {
                key: self.key.clone(),
                receipt: receipt.closure_sha256.clone(),
                original_capture: receipt.capture.clone(),
                closure_paths: receipt.closure.len(),
                signer,
            },
            receipt,
            blobs,
        })
    }

    /// Bind the finished run's results to its closure. Call only when every
    /// harness has a completed, supervised result; never for a no-claim.
    pub(crate) fn record(&self, run: &Run<'_>) -> Status {
        let sources = closure::Sources {
            target: run.target,
            project: run.project,
            cargo_home: run.cargo_home,
            workspace_root: &self.workspace_root,
            manifests: &self.manifests,
            members: &self.members,
            discovered: run.discovered,
            started: self.started,
        };
        let entries = match closure::collect(&sources) {
            Ok(entries) => entries,
            Err(closure::Refusal::Ineligible(reason)) => {
                return Status::not_stored("SAIL6361", reason);
            }
            Err(closure::Refusal::Changed(reason)) => {
                return Status::not_stored("SAIL6363", reason);
            }
        };
        let blobs = match captured(run.capture, run.discovered, &run.observations) {
            Ok(blobs) => blobs,
            Err(reason) => return Status::not_stored("SAIL6364", reason),
        };
        if let Err(reason) = routes::validate_bundle(&blobs, &self.stage, &self.tool_path) {
            return Status::not_stored("SAIL6361", reason);
        }
        let stored = (|| {
            let closure_sha256 = store::closure_sha256(&entries)?;
            let capture = run
                .capture
                .to_str()
                .ok_or_else(|| "capture path is not UTF-8".to_owned())?
                .to_owned();
            let receipt = Receipt {
                kind: store::KIND.into(),
                version: store::VERSION,
                namespace: NAMESPACE.into(),
                key: self.key.clone(),
                closure_sha256: closure_sha256.clone(),
                closure: entries,
                capture,
                created_unix_ms: SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |since| {
                        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
                    }),
                harnesses: run.harnesses.clone(),
                discovered: run
                    .discovered
                    .iter()
                    .map(|path| {
                        path.to_str()
                            .map(str::to_owned)
                            .ok_or_else(|| "metadata path is not UTF-8".to_owned())
                    })
                    .collect::<Result<_, _>>()?,
                files: blobs
                    .iter()
                    .map(|(name, bytes)| Blob {
                        name: name.clone(),
                        sha256: sha256(bytes),
                        bytes: bytes.len() as u64,
                    })
                    .collect(),
            };
            let paths = receipt.closure.len();
            self.store.publish(&receipt, &blobs)?;
            Ok::<_, String>((closure_sha256, paths))
        })();
        match stored {
            Ok((receipt, closure_paths)) => Status::Stored {
                key: self.key.clone(),
                receipt,
                closure_paths,
                replay_refused: None,
            },
            Err(reason) => Status::not_stored("SAIL6364", reason),
        }
    }

    /// The status of a run whose request could not be keyed.
    pub(crate) fn unkeyed(reason: impl Into<String>) -> Status {
        Status::not_stored("SAIL6365", reason)
    }

    /// The status of a live run that had no eligible results.
    pub(crate) fn ineligible(reason: impl Into<String>) -> Status {
        Status::not_stored("SAIL6362", reason)
    }
}

/// Mark a status with the reason a matching receipt was not replayed.
pub(crate) fn refused_replay(status: Status, reason: String) -> Status {
    match status {
        Status::NotStored {
            code,
            reason: why,
            replay_refused: None,
        } => Status::NotStored {
            code,
            reason: why,
            replay_refused: Some(reason),
        },
        Status::Stored {
            key,
            receipt,
            closure_paths,
            replay_refused: None,
        } if reason.starts_with("SAIL637") => Status::Stored {
            key,
            receipt,
            closure_paths,
            replay_refused: Some(reason),
        },
        other => other,
    }
}

#[cfg(test)]
pub(crate) mod tests;
