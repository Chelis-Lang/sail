//! Bounded original-driver attempts, and their replay from closure receipts.
//!
//! Callers own immutable tool/source prefixes and a prepared Cargo home. With
//! a receipt store, a request whose authenticated input closure is unchanged
//! replays the stored captures instead of running the driver, and a live run
//! whose every harness has a completed, supervised result is stored
//! (ADR 0189, [`crate::receipts`]). Without one, captures establish no
//! currentness and authorize no reuse.
//!
//! One driver runs per call: one exact harness (the original single-harness
//! shape), several exact harnesses, or every harness, on a kept per-project
//! target (ADR 0186). A parallel batch starts its harnesses longest first by
//! the times the previous batch on that target reported, through the fork
//! driver's `--harness-order` (ADR 0187); the order changes when each harness
//! starts, never which harnesses run or what is reported. Every `cbmc` and
//! `goto-instrument` process runs under Sail's integrity supervisor, and a
//! harness's result is reported only with clean evidence for each of them
//! (ADR 0182).

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::num::NonZeroU32;
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

pub use crate::arguments::{Argument, SOLVERS, UNSTABLE_FEATURES};
use crate::discovery::{Attributes, Discovered};
use crate::receipts::{LookupError, Prepared, RunObservations, Status};

use crate::SolverPolicy;
use crate::supervise::verdict::{Supervision, Verdict};
use crate::supervise::{Cgroup, Prior, SolverPolicy as PolicyAction};
use crate::{HarnessId, MAX_CAPTURE_BYTES, Observation, UnwindSettings, tools::Stage};
use sail_api::bounded::Provenance;

/// Maximum admitted bytes in a multi-harness run's export or output stream.
pub const MAX_BATCH_CAPTURE_BYTES: usize = 256 * 1024 * 1024;
/// Longest admitted child-process budget.
pub const MAX_PROCESS_LIMIT: Duration = Duration::from_hours(24);
/// The kept target's record of each harness's last reported wall time.
const DURATIONS: &str = "sail-durations.json";
/// Largest admitted duration record.
const MAX_DURATIONS_BYTES: usize = 16 * 1024 * 1024;

/// A refused, interrupted or incomplete execution; never a backend outcome.
#[derive(Debug)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "error[SAIL6304]: Kani execution: {}", self.0)
    }
}

impl std::error::Error for Error {}

fn refuse(reason: impl std::fmt::Display) -> Error {
    Error(reason.to_string())
}

/// Kani's `-j`: its own thread-pool default, or an explicit count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Jobs {
    /// Bare `-j`: Kani's default pool size (one per available CPU).
    Default,
    /// `-j N`.
    Count(NonZeroU32),
}

/// How the tool stage is confirmed before and after the driver runs.
#[derive(Clone, Copy, Debug)]
pub enum Check<'a> {
    /// Rehash every staged and Rust payload byte.
    Full,
    /// The sealed manifest's metadata check (ADR 0186), before and after.
    Manifest(&'a Path),
    /// The caller confirmed the stage against this manifest immediately
    /// before the call ([`Stage::open`]); check again only after the run.
    Opened(&'a Path),
}

/// Integrity supervision of every CBMC process of a run (ADR 0182).
#[derive(Clone, Copy, Debug)]
pub struct Supervisor<'a> {
    /// The `sail-kani-supervise` binary, installed beside `sail`.
    pub binary: &'a Path,
    /// Memory the run may use; by default host memory less a reserve.
    pub budget: Option<u64>,
    /// `memory.max` of each CBMC process; by default the whole budget.
    pub harness_memory_max: Option<u64>,
    /// The exact-bytes CBMC result store, when the run uses one (ADR 0188).
    pub store: Option<StoreRequest<'a>>,
}

/// The exact-bytes CBMC result store a run uses (ADR 0188).
#[derive(Clone, Copy, Debug)]
pub struct StoreRequest<'a> {
    /// The store's private root directory, shared by every run on this machine.
    pub root: &'a Path,
    /// Its size bound in bytes.
    pub max_bytes: u64,
}

/// What the result store did in one run (ADR 0188).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct StoreSummary {
    /// The run used the store.
    pub used: bool,
    /// `cbmc` processes replayed from the store; no `cbmc` ran for them.
    pub replayed: usize,
    /// `cbmc` processes that ran and were stored.
    pub stored: usize,
    /// `cbmc` processes that ran and were not stored.
    pub not_stored: usize,
}

impl StoreSummary {
    fn of(supervision: &Supervision, used: bool) -> Self {
        let mut summary = Self {
            used,
            ..Self::default()
        };
        for record in supervision.records() {
            match record.store.as_ref().map(|store| &store.outcome) {
                Some(crate::supervise::StoreOutcome::Replayed) => summary.replayed += 1,
                Some(crate::supervise::StoreOutcome::Stored) => summary.stored += 1,
                Some(
                    crate::supervise::StoreOutcome::NotStored | crate::supervise::StoreOutcome::Off,
                ) => summary.not_stored += 1,
                None => {}
            }
        }
        summary
    }
}

/// Explicit inputs to a bounded original-driver attempt or receipt replay.
pub struct Request<'a> {
    /// Immutable Cargo workspace containing the hand-written harnesses.
    pub project: &'a Path,
    /// Prepared Cargo home; execution uses offline mode and never fetches.
    pub cargo_home: &'a Path,
    /// Exact fully qualified harnesses, with no suffix matching; empty selects
    /// every harness, as `cargo kani` with no `--harness` does.
    pub harnesses: &'a [String],
    /// CBMC unwind bound, passed only when the caller states one.
    pub unwind: Option<u32>,
    /// `None` runs Kani's sequential default; `Some` passes `-j` with terse output.
    pub jobs: Option<Jobs>,
    /// Kani and Cargo options passed through, in order, after the harness
    /// selection and unwind bound.
    pub arguments: &'a [Argument],
    /// Whether prior matched measurements may influence solver selection.
    pub solver_policy: SolverPolicy,
    /// Child-process budget; filesystem inspection is not interruptible.
    pub process_limit: Duration,
    /// The integrity supervisor and memory limits.
    pub supervisor: Supervisor<'a>,
    /// The local `kani-v1` receipt store (ADR 0189). `None` runs the driver.
    pub receipts: Option<&'a crate::receipts::Store>,
}

/// Original raw captures, the decoded bounded observation, and reuse status.
pub struct Captured {
    /// Owned directory retaining the request, streams, export and compiler data.
    pub directory: PathBuf,
    /// Strict native observation; never an ordinary verified verdict.
    pub observation: Observation,
    /// Codegen attributes of the harness from the run's `kani-metadata.json`.
    pub attributes: Attributes,
    /// Clean supervision evidence for the harness's CBMC processes.
    pub supervision: Verdict,
    /// Whether memory was supervised in a delegated cgroup, or why not.
    pub cgroup: Option<Cgroup>,
    /// What the result store did.
    pub store: StoreSummary,
    /// Whether the result was replayed from a receipt or stored as one.
    pub receipt: Status,
    /// The unwind settings the driver applied, from the request and manifest.
    pub unwind: UnwindSettings,
}

impl Captured {
    /// The shared bounded-evidence record: supervised, with its provenance.
    ///
    /// # Errors
    /// `SAIL6301` if the record is inconsistent, which admission rules out.
    pub fn bounded_evidence(&self) -> Result<sail_api::bounded::Evidence, crate::Error> {
        let evidence = self
            .observation
            .qualified_evidence(Some(&self.attributes), &self.unwind)
            .and_then(|evidence| {
                crate::supervise::verdict::supervised(evidence, &self.supervision)
            })?;
        provenanced(evidence, self.receipt.provenance())
    }
}

/// Apply receipt provenance only to a completed, supervised result.
fn provenanced(
    evidence: sail_api::bounded::Evidence,
    receipt: Option<Provenance>,
) -> Result<sail_api::bounded::Evidence, crate::Error> {
    let Some(provenance) = receipt else {
        return Ok(evidence);
    };
    let mut parts = sail_api::bounded::Parts::from(evidence);
    parts.provenance = provenance;
    sail_api::bounded::Evidence::new(parts).map_err(crate::Error)
}

/// One harness of a multi-harness run.
#[derive(Debug)]
pub struct Checked {
    /// The per-harness decode, including the strict observation or refusal.
    pub decoded: crate::Harness,
    /// Codegen attributes from the run's `kani-metadata.json`.
    pub attributes: Option<Attributes>,
    /// Integrity supervision of the harness's CBMC processes. An observation
    /// is reported only when this is clean.
    pub supervision: Verdict,
    /// Replayed from a receipt.
    pub replayed: bool,
    receipt_provenance: Option<Provenance>,
    unwind: UnwindSettings,
}

impl Checked {
    /// The observation, when the decoder admitted it and supervision is clean.
    #[must_use]
    pub fn admitted(&self) -> Option<&Observation> {
        if self.supervision.clean() {
            self.decoded.observation.as_ref().ok()
        } else {
            None
        }
    }

    /// Why the harness has no admitted result, when it has none.
    #[must_use]
    pub fn refusal(&self) -> Option<String> {
        // A supervision fault explains a decoder refusal, so it comes first.
        self.supervision.message().or_else(|| {
            self.decoded
                .observation
                .as_ref()
                .err()
                .map(ToString::to_string)
        })
    }

    /// The shared bounded-evidence record: the decoder's, marked supervised
    /// with its peak memory, or a no-claim record with the supervision outcome.
    ///
    /// # Errors
    /// `SAIL6301` if the record is inconsistent, which admission rules out.
    pub fn bounded_evidence(&self) -> Result<sail_api::bounded::Evidence, crate::Error> {
        let evidence = crate::supervise::verdict::evidence(
            &self.decoded,
            self.attributes.as_ref(),
            &self.supervision,
            &self.unwind,
        )?;
        provenanced(evidence, self.receipt_provenance)
    }

    /// Whether the harness's result can be stored: completed, admitted and
    /// supervised. A no-claim never is.
    fn receiptable(&self, run: &Supervision) -> bool {
        self.admitted().is_some_and(|observation| {
            pinned_receipt_solver(
                run,
                self.decoded.goto_file.as_deref(),
                &observation.mode.solver,
            )
        }) && crate::supervise::verdict::evidence(
            &self.decoded,
            self.attributes.as_ref(),
            &self.supervision,
            &self.unwind,
        )
        .is_ok_and(|evidence| {
            evidence.outcome.completed()
                && evidence.integrity == sail_api::bounded::Integrity::Supervised
        })
    }
}

/// Original raw captures of one multi-harness run and each harness's result.
pub struct Batch {
    /// Owned directory retaining the request, streams and export.
    pub directory: PathBuf,
    /// Every harness the run reported, by exact name.
    pub harnesses: Vec<Checked>,
    /// The codegen metadata files the harnesses were discovered from.
    pub discovered: Discovered,
    /// Whether memory was supervised in a delegated cgroup, or why not.
    pub cgroup: Option<Cgroup>,
    /// Processes killed during cleanup of the original run's scope.
    pub scope_leftovers: Option<u64>,
    /// What the result store did.
    pub store: StoreSummary,
    /// Whether the results were replayed from a receipt or stored as one.
    pub receipt: Status,
}

#[derive(Serialize)]
struct Invocation<'a> {
    program: String,
    harnesses: &'a [String],
    unwind: Option<u32>,
    jobs: Option<String>,
    arguments: &'a [Argument],
    process_limit_ms: u128,
    target: String,
    target_kept: bool,
    harness_order: Vec<String>,
    argv: Vec<String>,
    environment: BTreeMap<String, String>,
    supervision: String,
    input_closure_authenticated: bool,
    proof_authority: bool,
}

/// A kept per-project build target, held exclusively for one run.
///
/// Kani links and instruments GOTO files in place inside its target, so two
/// concurrent runs on one target would overwrite each other's files. The lock
/// is released when this value is dropped.
pub struct Target {
    directory: PathBuf,
    tools: String,
    _lock: File,
}

impl Target {
    /// Open (creating if needed) the target for `project` and the pinned tool
    /// `identity` under the private `parent`, waiting up to `wait` for another
    /// run to release it.
    ///
    /// # Errors
    /// `SAIL6312` if the parent or target is not private, the lock is not
    /// released in time, or the run is cancelled while waiting.
    pub fn acquire(
        parent: &Path,
        project: &Path,
        identity: &str,
        wait: Duration,
        cancel: &AtomicBool,
    ) -> Result<Self, Error> {
        let target =
            |reason: &dyn std::fmt::Display| refuse(format!("SAIL6312: kept target: {reason}"));
        let parent = parent.canonicalize().map_err(|e| target(&e))?;
        let project = project.canonicalize().map_err(|e| target(&e))?;
        let project_text = text(&project)?;
        private_directory(&parent).map_err(|e| target(&e))?;
        let mut digest = Sha256::new();
        digest.update(b"sail-kani-target-v1\n");
        digest.update(project_text.as_bytes());
        digest.update(b"\n");
        digest.update(identity.as_bytes());
        let key = format!("{:x}", digest.finalize());
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .open(parent.join(format!("{key}.lock")))
            .map_err(|e| target(&e))?;
        let deadline = Instant::now() + wait;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(error)) => return Err(target(&error)),
            }
            if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
                return Err(target(&"another Sail Kani run holds this project's target"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let directory = parent.join(&key);
        match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {
                let record = serde_json::json!({
                    "kind": "sail-kani-target", "version": 1,
                    "project": project_text, "tools": identity,
                });
                output(&directory.join("sail-target.json"))?
                    .write_all(&serde_json::to_vec_pretty(&record).map_err(refuse)?)
                    .map_err(refuse)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(target(&error)),
        }
        private_directory(&directory).map_err(|e| target(&e))?;
        Ok(Self {
            directory,
            tools: identity.to_owned(),
            _lock: lock,
        })
    }

    /// The kept target directory; Kani builds under its `kani/` child.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Each harness's last reported wall time on this target, in
    /// milliseconds. Empty when nothing is recorded or the record is not
    /// readable: it only orders work, so it is never a reason to refuse.
    #[must_use]
    pub fn durations(&self) -> BTreeMap<String, u64> {
        durations_in(&self.directory)
    }

    /// For a target with no recorded time for any of `selected` (every
    /// harness when empty): the recorded times of the most recently updated
    /// other kept target for the same tools that has one, such as the same
    /// workspace at another checkout path. Empty when there is none. Like
    /// [`Self::durations`] it only orders work: a harness name the project
    /// does not have is ignored by the driver, and an unreadable record is
    /// skipped.
    #[must_use]
    pub fn sibling_durations(&self, selected: &[String]) -> BTreeMap<String, u64> {
        let Some(parent) = self.directory.parent() else {
            return BTreeMap::new();
        };
        let Ok(entries) = std::fs::read_dir(parent) else {
            return BTreeMap::new();
        };
        let mut newest: Option<(std::time::SystemTime, BTreeMap<String, u64>)> = None;
        for entry in entries.flatten().take(MAX_SIBLING_TARGETS) {
            let path = entry.path();
            if path == self.directory
                || !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir())
            {
                continue;
            }
            let Ok(modified) = std::fs::symlink_metadata(path.join(DURATIONS))
                .and_then(|metadata| metadata.modified())
            else {
                continue;
            };
            if newest.as_ref().is_some_and(|(time, _)| *time >= modified)
                || !same_tools(&path, &self.tools)
            {
                continue;
            }
            let durations = durations_in(&path);
            if !longest_first(&durations, selected).is_empty() {
                newest = Some((modified, durations));
            }
        }
        newest.map(|(_, durations)| durations).unwrap_or_default()
    }

    /// Merge `reported` wall times into the record, replacing it atomically.
    ///
    /// # Errors
    /// `SAIL6304` when the record cannot be written.
    pub fn record_durations<'h>(
        &self,
        reported: impl IntoIterator<Item = (&'h str, u64)>,
    ) -> Result<(), Error> {
        let mut harnesses = self.durations();
        for (name, ms) in reported {
            if order_name(name) {
                harnesses.insert(name.to_owned(), ms);
            }
        }
        let record = serde_json::json!({
            "kind": "sail-kani-durations", "version": 1, "harnesses": harnesses,
        });
        let bytes = serde_json::to_vec_pretty(&record).map_err(refuse)?;
        if bytes.len() > MAX_DURATIONS_BYTES {
            return Err(refuse("duration record exceeds its bound"));
        }
        let partial = self.directory.join(format!("{DURATIONS}.partial"));
        match std::fs::remove_file(&partial) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(refuse(error)),
        }
        // Not synced: a record lost or torn by a crash is unreadable and
        // ignored, which only leaves the next batch in Kani's own order.
        output(&partial)?.write_all(&bytes).map_err(refuse)?;
        std::fs::rename(&partial, self.directory.join(DURATIONS)).map_err(refuse)
    }
}

/// Other kept targets a cold run looks at for prior times, at most.
const MAX_SIBLING_TARGETS: usize = 256;

/// Each harness's recorded wall time in the kept target `directory`; empty
/// when nothing is recorded or the record is not readable.
fn durations_in(directory: &Path) -> BTreeMap<String, u64> {
    let read = || -> Option<BTreeMap<String, u64>> {
        let bytes = read_bounded(&directory.join(DURATIONS), MAX_DURATIONS_BYTES).ok()?;
        let record: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        if record["kind"] != "sail-kani-durations" || record["version"] != 1 {
            return None;
        }
        record["harnesses"]
            .as_object()?
            .iter()
            .filter(|(name, _)| order_name(name))
            .map(|(name, ms)| Some((name.clone(), ms.as_u64()?)))
            .collect()
    };
    read().unwrap_or_default()
}

/// Whether the kept target `directory` was made for the tools `identity`.
fn same_tools(directory: &Path, identity: &str) -> bool {
    read_bounded(&directory.join("sail-target.json"), 64 * 1024)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|record| {
            record["kind"] == "sail-kani-target" && record["tools"].as_str() == Some(identity)
        })
}

/// A name that can stand on one line of an order file.
fn order_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 4096 && !name.chars().any(char::is_control)
}

/// Start order for a parallel batch: the harnesses with a prior time, longest
/// first, ties by name, restricted to `selected` when it names harnesses.
/// Harnesses with no prior time are left out; the driver starts them after the
/// listed ones, in its own order.
#[must_use]
pub fn longest_first(durations: &BTreeMap<String, u64>, selected: &[String]) -> Vec<String> {
    let mut known: Vec<(&String, u64)> = durations
        .iter()
        .filter(|(name, _)| selected.is_empty() || selected.contains(name))
        .map(|(name, ms)| (name, *ms))
        .collect();
    known.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    known.into_iter().map(|(name, _)| name.clone()).collect()
}

fn private_directory(path: &Path) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !metadata.is_dir()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.uid() != rustix::process::geteuid().as_raw()
    {
        return Err("must be a private directory owned by this user".into());
    }
    Ok(())
}

fn confirm(stage: &Stage, check: Check<'_>, before: bool) -> Result<(), Error> {
    match check {
        Check::Full => stage.recheck().map_err(refuse),
        Check::Opened(_) if before => Ok(()),
        Check::Manifest(manifest) | Check::Opened(manifest) => {
            stage.confirm(manifest).map_err(refuse)
        }
    }
}

struct Attempt<'s> {
    directory: PathBuf,
    exit: i32,
    stdout: Vec<u8>,
    export: Vec<u8>,
    supervision: Supervision,
    scope_leftovers: Option<u64>,
    store: StoreSummary,
    /// `Hit` when replayed; otherwise the status recording starts from.
    receipt: Status,
    /// The keyed request, kept for recording after a live run.
    prepared: Option<Prepared<'s>>,
    project: PathBuf,
    cargo_home: PathBuf,
    /// A replay's recorded codegen metadata, by original path.
    discovered: Option<Vec<(PathBuf, Vec<u8>)>>,
    /// The unwind settings the driver applied.
    unwind: UnwindSettings,
}

impl Attempt<'_> {
    /// A replayed attempt with the unwind settings read before its lookup,
    /// which stand only if the manifest the receipt binds is unchanged since.
    fn settled(
        self: Box<Self>,
        before: UnwindSettings,
        project: &Path,
        argument: Option<u32>,
    ) -> Self {
        Self {
            unwind: settled(before, project, argument),
            ..*self
        }
    }
}

/// Prior CBMC peaks and times, kept beside the build in the kept target.
const PRIORS: &str = "sail-kani-priors.json";

fn read_priors(target: &Target) -> BTreeMap<String, Prior> {
    let path = target.directory().join(PRIORS);
    read_bounded(&path, MAX_CAPTURE_BYTES)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_priors(target: &Target, priors: &BTreeMap<String, Prior>) {
    let path = target.directory().join(PRIORS);
    let temporary = target.directory().join(format!(".{PRIORS}.tmp"));
    let _ = std::fs::remove_file(&temporary);
    if let (Ok(bytes), Ok(mut file)) = (serde_json::to_vec(priors), output(&temporary))
        && file.write_all(&bytes).is_ok()
    {
        let _ = std::fs::rename(&temporary, &path);
    }
}

/// Merge a finished run's CBMC peaks and times into the kept priors.
fn update_priors(target: &Target, supervision: &Supervision, harness_memory_max: u64) {
    let mut priors = read_priors(target);
    crate::supervise::merge_priors(&mut priors, supervision.priors(harness_memory_max));
    write_priors(target, &priors);
}

/// The supervision configuration of one run.
struct Supervised {
    directory: PathBuf,
    bin: PathBuf,
    /// The delegated scope's memory cap (Linux).
    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "only a delegated Linux scope is capped")
    )]
    budget: u64,
    harness_memory_max: u64,
    store: bool,
}

/// The store's settings for a run, or `None` when it is off. The driver
/// takes `--harness-timeout` from the arguments and from the manifest's Kani
/// flag tables, so both count, and the shortest applies. A harness timeout
/// Sail cannot read, or a manifest it cannot read, turns the store off for
/// the run.
fn store_settings(
    request: &Request<'_>,
    policy: Option<(PolicyAction, &str)>,
    budget: u64,
    harness_memory_max: u64,
) -> Option<crate::supervise::store::Settings> {
    let store = request.supervisor.store?;
    if policy.is_none() && crate::arguments::default_reuse_refusal(request.arguments).is_some() {
        return None;
    }
    let harness_timeout_ms = harness_timeout(request).ok()?;
    let namespace = policy.map_or_else(
        || "default".into(),
        |(action, manifest)| {
            let ns = format!(
                "remembered-best-v1:{manifest}:{}:{budget}:{harness_memory_max}:{harness_timeout_ms:?}:{:?}",
                request.process_limit.as_millis(),
                request.jobs,
            );
            match action {
                PolicyAction::Measure => crate::supervise::selection::measurement_namespace(&ns),
                PolicyAction::Select | PolicyAction::Preserve => ns,
            }
        },
    );
    Some(crate::supervise::store::Settings {
        root: store.root.to_str()?.to_owned(),
        namespace,
        tools: crate::tools::identity(),
        max_bytes: store.max_bytes,
        harness_timeout_ms,
    })
}

/// Kani's effective `--harness-timeout` in milliseconds, `None` when neither
/// the arguments nor the manifest's Kani flag tables set one. The driver
/// takes the option from both, so both count, and the shortest applies.
///
/// # Errors
/// Sail cannot read the manifest or a value.
fn harness_timeout(request: &Request<'_>) -> Result<Option<u64>, String> {
    let manifest = crate::receipts::manifest_harness_timeouts(&request.project.join("Cargo.toml"))?;
    let arguments = request
        .arguments
        .iter()
        .filter_map(|argument| match argument {
            Argument::HarnessTimeout(value) => Some(value.as_str()),
            _ => None,
        });
    let mut harness_timeout_ms: Option<u64> = None;
    for value in manifest.iter().map(String::as_str).chain(arguments) {
        let ms = crate::supervise::store::harness_timeout_ms(value)
            .ok_or_else(|| format!("unreadable harness timeout {value:?}"))?;
        harness_timeout_ms = Some(harness_timeout_ms.map_or(ms, |old| old.min(ms)));
    }
    Ok(harness_timeout_ms)
}

/// The unwind settings the driver applies: Sail's `--unwind`, and the
/// `unwind` and `default-unwind` flags it merges from the manifest it is
/// given (`[workspace.metadata.kani.flags]`, `[package.metadata.kani.flags]`,
/// `[kani.flags]`). The manifest's flags come before Sail's arguments, and the
/// last occurrence of an option wins, so Sail's `--unwind` overrides the
/// manifest's. A manifest Sail cannot read, a value the driver would not
/// parse as a count, or manifest CBMC arguments (which can set CBMC's bound
/// directly) leave the settings unknown.
fn unwind_settings(project: &Path, argument: Option<u32>) -> UnwindSettings {
    let manifest = (|| {
        let flags = crate::receipts::manifest_kani_flags(&project.join("Cargo.toml"))?;
        if flags.contains_key("cbmc-args") {
            return Err("the manifest supplies CBMC arguments".to_owned());
        }
        let last = |flag: &str| -> Result<Option<u64>, String> {
            crate::receipts::flag_strings(&flags, flag)?
                .last()
                .map(|value| {
                    value
                        .parse::<u32>()
                        .map(u64::from)
                        .map_err(|_| format!("the manifest's {flag} is not a count"))
                })
                .transpose()
        };
        Ok::<_, String>((last("unwind")?, last("default-unwind")?))
    })();
    match manifest {
        Ok((unwind, default_unwind)) => UnwindSettings {
            unwind: argument
                .map(|value| (u64::from(value), sail_api::bounded::BoundSource::Argument))
                .or_else(|| {
                    unwind.map(|value| (value, sail_api::bounded::BoundSource::Configuration))
                }),
            default_unwind,
            established: true,
        },
        Err(_) => UnwindSettings::unknown(),
    }
}

/// The settings read before a live run or a receipt lookup, unless the
/// manifest changed since: then the bound the driver applied, or the receipt
/// recorded, is unknown.
fn settled(before: UnwindSettings, project: &Path, argument: Option<u32>) -> UnwindSettings {
    if unwind_settings(project, argument) == before {
        before
    } else {
        UnwindSettings::unknown()
    }
}

/// The pinned driver reads these tables from the explicit manifest.
fn solver_policy_action(request: &Request<'_>) -> Option<(PolicyAction, String)> {
    if request.solver_policy != SolverPolicy::RememberedBest || request.supervisor.store.is_none() {
        return None;
    }
    let manifest = read_bounded(&request.project.join("Cargo.toml"), MAX_CAPTURE_BYTES).ok()?;
    let text = std::str::from_utf8(&manifest).ok()?;
    let document = text.parse::<toml::Table>().ok()?;
    let configured = crate::receipts::kani_manifest_option(&document, "solver")
        || crate::receipts::kani_manifest_option(&document, "cbmc-args");
    let action = if request
        .arguments
        .iter()
        .any(|arg| matches!(arg, Argument::Solver(_)))
    {
        PolicyAction::Measure
    } else if configured {
        PolicyAction::Preserve
    } else {
        PolicyAction::Select
    };
    Some((action, format!("{:x}", Sha256::digest(manifest))))
}

fn supervise(
    target: &Target,
    request: &Request<'_>,
    directory: &Path,
) -> Result<Supervised, Error> {
    let supervisor = request.supervisor;
    if !std::fs::metadata(supervisor.binary).is_ok_and(|metadata| metadata.is_file()) {
        return Err(refuse(format!(
            "SAIL6341: the Kani integrity supervisor {} is not installed beside sail",
            supervisor.binary.display()
        )));
    }
    let (budget, harness_memory_max) = limits(request);
    let grace =
        (request.process_limit / 20).clamp(Duration::from_millis(100), Duration::from_secs(30));
    let deadline = std::time::SystemTime::now() + request.process_limit.saturating_sub(grace);
    let deadline_unix_ms = deadline
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(refuse)?
        .as_millis();
    let policy = solver_policy_action(request);
    let store = if request.solver_policy == SolverPolicy::Original || policy.is_some() {
        store_settings(
            request,
            policy
                .as_ref()
                .map(|(action, manifest)| (*action, manifest.as_str())),
            budget,
            harness_memory_max,
        )
    } else {
        None
    };
    // Acceptance may observe the full raw CBMC checks on a live ordinary arm.
    // Keep the diagnostic out of normal runs and both reuse paths.
    let capture_checks = request.solver_policy == SolverPolicy::Original
        && request.supervisor.store.is_none()
        && request.receipts.is_none()
        && std::env::var("SAIL_KANI_CAPTURE_CHECKS").as_deref() == Ok("1");
    let config = crate::supervise::Config {
        kind: crate::supervise::CONFIG_KIND.into(),
        version: 1,
        deadline_unix_ms: u64::try_from(deadline_unix_ms).map_err(refuse)?,
        harness_memory_max,
        budget,
        headroom_percent: 115,
        priors: read_priors(target),
        fault_substitute: fault_substitute(),
        solver_policy: policy.filter(|_| store.is_some()).map(|(action, _)| action),
        store,
        capture_checks,
        harness_timeout_ms: harness_timeout(request).ok().flatten(),
    };
    let supervision = directory.join("supervision");
    let bin =
        crate::supervise::prepare(&supervision, supervisor.binary, &config).map_err(|error| {
            refuse(format!(
                "SAIL6341: Kani integrity supervision setup: {error}"
            ))
        })?;
    Ok(Supervised {
        directory: supervision,
        bin,
        budget,
        harness_memory_max,
        store: config.store.is_some(),
    })
}

/// The run's memory budget and per-harness `memory.max`.
fn limits(request: &Request<'_>) -> (u64, u64) {
    let supervisor = request.supervisor;
    let budget = supervisor
        .budget
        .or_else(|| crate::supervise::host_memory().map(crate::supervise::default_budget))
        .unwrap_or(16 << 30);
    (budget, supervisor.harness_memory_max.unwrap_or(budget))
}

/// The faulty `cbmc` the fault arm asks for, honoured only by a build with
/// the `fault-injection` feature, never by a released one.
fn fault_substitute() -> Option<String> {
    #[cfg(feature = "fault-injection")]
    return std::env::var("SAIL_KANI_FAULT_CBMC").ok();
    #[cfg(not(feature = "fault-injection"))]
    None
}

/// Where a successful delegation probe is remembered, in the kept target.
#[cfg(target_os = "linux")]
const DELEGATION: &str = "sail-kani-delegation";

#[cfg(target_os = "linux")]
/// What a remembered probe stands for: this boot, user, user session,
/// `systemd-run` and supervisor binary. A change in any of them probes again.
fn delegation_key(supervisor: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    let mut digest = Sha256::new();
    digest.update(b"sail-kani-delegation-v1\n");
    let boot = std::fs::read("/proc/sys/kernel/random/boot_id").ok()?;
    digest.update(&boot);
    digest.update(rustix::process::geteuid().as_raw().to_le_bytes());
    for name in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
        digest.update(std::env::var_os(name)?.as_encoded_bytes());
        digest.update([0]);
    }
    for path in [Path::new("/usr/bin/systemd-run"), supervisor] {
        let metadata = std::fs::metadata(path).ok()?;
        for value in [
            metadata.dev(),
            metadata.ino(),
            metadata.size(),
            metadata.mtime().cast_unsigned(),
            metadata.mtime_nsec().cast_unsigned(),
        ] {
            digest.update(value.to_le_bytes());
        }
    }
    Some(format!("{:x}", digest.finalize()))
}

#[cfg(target_os = "linux")]
/// Whether delegation was already probed and worked under `key`.
fn delegation_known(target: &Target, key: Option<&str>) -> bool {
    key.is_some_and(|key| {
        read_bounded(&target.directory().join(DELEGATION), 128)
            .is_ok_and(|bytes| bytes == key.as_bytes())
    })
}

#[cfg(target_os = "linux")]
/// Remember (or, with `None`, forget) a working delegation probe. Best
/// effort: losing it only means the next run probes again.
fn remember_delegation(target: &Target, key: Option<&str>) {
    let path = target.directory().join(DELEGATION);
    let Some(key) = key else {
        let _ = std::fs::remove_file(path);
        return;
    };
    let temporary = target.directory().join(format!(".{DELEGATION}.tmp"));
    let _ = std::fs::remove_file(&temporary);
    if let Ok(mut file) = output(&temporary)
        && file.write_all(key.as_bytes()).is_ok()
    {
        let _ = std::fs::rename(&temporary, path);
    }
}

#[cfg(target_os = "linux")]
/// Whether the driver can run in a delegated scope: remembered from an
/// earlier probe in this boot and session, or probed now. The probe starts
/// on a thread before the stage check ([`prefetch_delegation`]) or when the
/// attempt does, and is waited for only when the driver is launched.
struct Delegation {
    key: Option<String>,
    known: bool,
    probe: Option<std::thread::JoinHandle<Result<(), String>>>,
}

#[cfg(target_os = "linux")]
impl Delegation {
    /// A probe [`prefetch_delegation`] started for `target` and `supervisor`,
    /// or a new start.
    fn take_or_start(target: &Target, supervisor: &Path) -> Self {
        let prefetched = probes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(target.directory().to_path_buf(), supervisor.to_path_buf()));
        prefetched.unwrap_or_else(|| Self::start(target, supervisor))
    }

    fn start(target: &Target, supervisor: &Path) -> Self {
        let key = delegation_key(supervisor);
        let known = delegation_known(target, key.as_deref());
        let probe = if known {
            None
        } else {
            let supervisor = supervisor.to_path_buf();
            std::thread::Builder::new()
                .name("delegation-probe".into())
                .spawn(move || crate::supervise::launch::available(&supervisor))
                .ok()
        };
        Self { key, known, probe }
    }

    /// The probe's result, remembered in `target` when delegation works.
    fn available(self, target: &Target, supervisor: &Path) -> Result<(), String> {
        if self.known {
            return Ok(());
        }
        let probed = match self.probe.map(std::thread::JoinHandle::join) {
            Some(Ok(probed)) => probed,
            Some(Err(_)) | None => crate::supervise::launch::available(supervisor),
        };
        if probed.is_ok() {
            remember_delegation(target, self.key.as_deref());
        }
        probed
    }
}

#[cfg(target_os = "linux")]
type Probes = std::collections::HashMap<(PathBuf, PathBuf), Delegation>;

#[cfg(target_os = "linux")]
fn probes() -> &'static std::sync::Mutex<Probes> {
    static PROBES: std::sync::OnceLock<std::sync::Mutex<Probes>> = std::sync::OnceLock::new();
    PROBES.get_or_init(std::sync::Mutex::default)
}

#[cfg(target_os = "linux")]
/// Start the delegation probe for a run in `target` now, beside the
/// caller's own setup such as the stage check, unless a working probe is
/// remembered there. The next attempt in this process with the same target
/// and supervisor takes it instead of starting its own.
pub fn prefetch_delegation(target: &Target, supervisor: &Path) {
    let delegation = Delegation::start(target, supervisor);
    if delegation.probe.is_some() {
        probes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                (target.directory().to_path_buf(), supervisor.to_path_buf()),
                delegation,
            );
    }
}

/// macOS has no delegated scope, so there is nothing to probe.
#[cfg(target_os = "macos")]
struct Delegation;

#[cfg(target_os = "macos")]
impl Delegation {
    fn take_or_start(_target: &Target, _supervisor: &Path) -> Self {
        Self
    }
}

/// macOS: no delegation probe to start.
#[cfg(target_os = "macos")]
pub fn prefetch_delegation(_target: &Target, _supervisor: &Path) {}

#[cfg(target_os = "linux")]
/// The driver command: inside a delegated user scope when one can be made,
/// otherwise directly, with the reason recorded. A delegation probe that
/// worked before in the same boot and session is not repeated; if the scope
/// then cannot be made, the launcher stops before starting the driver,
/// and the remembered probe is forgotten.
fn driver_command(
    stage: &Stage,
    target: &Target,
    request: &Request<'_>,
    supervised: &Supervised,
    delegation: Delegation,
) -> Result<(Command, bool), Error> {
    let setup = |error: std::io::Error| {
        refuse(format!(
            "SAIL6341: Kani integrity supervision setup: {error}"
        ))
    };
    let available = delegation.available(target, request.supervisor.binary);
    match available {
        Ok(()) => {
            let mut command = crate::supervise::launch::command(
                request.supervisor.binary,
                &supervised.directory,
                &stage.driver(),
                supervised.budget,
                spawner_seeds(request),
            )
            .map_err(refuse)?;
            command.env_clear();
            crate::supervise::launch::session(&mut command);
            Ok((command, true))
        }
        Err(reason) => {
            crate::supervise::write_cgroup(&supervised.directory, &Cgroup::Unavailable { reason })
                .map_err(setup)?;
            let mut command = Command::new(stage.driver());
            command.env_clear();
            Ok((command, false))
        }
    }
}

#[cfg(target_os = "linux")]
/// Seeds the CBMC spawner keeps ready: one per job, at most 16. Setting
/// `SAIL_KANI_SPAWNER=0` turns the spawner off.
fn spawner_seeds(request: &Request<'_>) -> usize {
    if std::env::var_os("SAIL_KANI_SPAWNER").is_some_and(|value| value == "0") {
        return 0;
    }
    let jobs = match request.jobs {
        None => 1,
        Some(Jobs::Count(count)) => usize::try_from(count.get()).unwrap_or(16),
        Some(Jobs::Default) => {
            std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
        }
    };
    jobs.clamp(1, 16)
}

/// The driver command on macOS: the driver runs directly, and the run state
/// says each stand-in samples and limits its tool tree's memory (ADR 0196).
#[cfg(target_os = "macos")]
fn driver_command(
    stage: &Stage,
    _target: &Target,
    _request: &Request<'_>,
    supervised: &Supervised,
    _delegation: Delegation,
) -> Result<(Command, bool), Error> {
    crate::supervise::write_cgroup(
        &supervised.directory,
        &Cgroup::Sampled {
            interval_ms: crate::supervise::SAMPLE_INTERVAL_MS,
            limit: supervised.harness_memory_max,
        },
    )
    .map_err(|error| {
        refuse(format!(
            "SAIL6341: Kani integrity supervision setup: {error}"
        ))
    })?;
    let mut command = Command::new(stage.driver());
    command.env_clear();
    Ok((command, false))
}

/// Key the request for receipts. `Err` is the status of a run that can use
/// none.
#[allow(
    clippy::too_many_arguments,
    reason = "the request's resolved parts, each bound into the key"
)]
fn keyed<'s>(
    store: &'s crate::receipts::Store,
    stage: &Stage,
    target: &Target,
    request: &Request<'_>,
    single: bool,
    directory: &Path,
    project: &Path,
    cargo_home: &Path,
) -> Result<Prepared<'s>, Status> {
    let unkeyed = |reason: String| crate::receipts::Prepared::unkeyed(reason);
    let (budget, harness_memory_max) = limits(request);
    let tool_path = tool_path(stage).map_err(|e| unkeyed(e.to_string()))?;
    let real_bin = text(&stage.root().join("bin")).map_err(|e| unkeyed(e.to_string()))?;
    let stage_root = text(stage.root()).map_err(|e| unkeyed(e.to_string()))?;
    let project_text = text(project).map_err(|e| unkeyed(e.to_string()))?;
    let cargo_home_text = text(cargo_home).map_err(|e| unkeyed(e.to_string()))?;
    let target_text = text(target.directory()).map_err(|e| unkeyed(e.to_string()))?;
    let mut harnesses: Vec<&str> = request.harnesses.iter().map(String::as_str).collect();
    harnesses.sort_unstable();
    let identity = crate::receipts::Identity {
        single,
        tools: crate::tools::identity(),
        stage: &stage_root,
        supervisor_sha256: crate::receipts::file_sha256(request.supervisor.binary)
            .map_err(unkeyed)?,
        project: &project_text,
        cargo_home: &cargo_home_text,
        target: &target_text,
        harnesses,
        unwind: request.unwind,
        jobs: request.jobs.map(|jobs| match jobs {
            Jobs::Default => "default".to_owned(),
            Jobs::Count(count) => count.to_string(),
        }),
        arguments: request
            .arguments
            .iter()
            .flat_map(Argument::render)
            .collect(),
        process_limit_ms: request.process_limit.as_millis(),
        budget,
        harness_memory_max,
        fault_substitute: fault_substitute(),
        cbmc_store: request
            .supervisor
            .store
            .map(|store| text(store.root).map(|root| (root, store.max_bytes)))
            .transpose()
            .map_err(|error| unkeyed(error.to_string()))?,
        environment: vec![
            ("LC_ALL", "C".into()),
            ("CARGO_NET_OFFLINE", "true".into()),
            ("PATH after the supervisor", tool_path.clone()),
            (crate::supervise::ENV_REAL_BIN, real_bin),
        ],
        solver_policy: receipt_policy(request.solver_policy),
    };
    let scratch = directory.join("receipt");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&scratch)
        .map_err(|e| unkeyed(e.to_string()))?;
    let environment = [
        ("LC_ALL", "C".to_owned()),
        (
            "HOME",
            text(&directory.join("home")).map_err(|e| unkeyed(e.to_string()))?,
        ),
        (
            "TMPDIR",
            text(&directory.join("tmp")).map_err(|e| unkeyed(e.to_string()))?,
        ),
        ("CARGO_HOME", cargo_home_text.clone()),
        ("CARGO_NET_OFFLINE", "true".into()),
        ("PATH", tool_path.clone()),
    ]
    .map(|(name, value)| (name.to_owned(), value));
    let manifest = project.join("Cargo.toml");
    crate::receipts::prepare(
        store,
        &identity,
        &crate::receipts::Metadata {
            cargo: stage.root().join("toolchain/bin/cargo"),
            project,
            manifest: &manifest,
            environment: &environment,
            tool_path: &tool_path,
            directory: &scratch,
        },
    )
}

/// The original captures restored from a receipt, read as a live run's are.
fn replayed<'s>(
    directory: PathBuf,
    bound: usize,
    (status, discovered, observations): ReplayedCapture,
    project: PathBuf,
    cargo_home: PathBuf,
) -> Result<Attempt<'s>, Error> {
    let exit = String::from_utf8(read_bounded(&directory.join("exit"), 64)?)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .ok_or_else(|| refuse("the stored exit status is unreadable"))?;
    let stdout = read_bounded(&directory.join("stdout"), bound)?;
    read_bounded(&directory.join("stderr"), bound)?;
    let export = read_bounded(&directory.join("export.json"), bound)?;
    let supervision = Supervision::load(&directory.join("supervision"));
    let store = StoreSummary::of(&supervision, observations.cbmc_store_used);
    Ok(Attempt {
        directory,
        exit,
        stdout,
        export,
        supervision,
        scope_leftovers: observations.scope_leftovers,
        store,
        receipt: status,
        prepared: None,
        project,
        cargo_home,
        discovered: Some(discovered),
        unwind: UnwindSettings::unknown(),
    })
}

/// Move a capture whose replay was refused aside, keeping it as diagnostic
/// material, so the live run gets the requested destination.
fn set_aside(directory: &Path) -> Result<(), Error> {
    let name = directory
        .file_name()
        .ok_or_else(|| refuse("missing capture name"))?
        .to_string_lossy()
        .into_owned();
    for index in 0..1000 {
        let aside = directory.with_file_name(format!("{name}.replay-refused-{index}"));
        if std::fs::symlink_metadata(&aside).is_err() {
            return std::fs::rename(directory, aside).map_err(refuse);
        }
    }
    Err(refuse("too many refused replays"))
}

/// Create the run's private scratch directories inside its capture.
fn scratch(directory: &Path, names: &[&str]) -> Result<(), Error> {
    for name in names {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(directory.join(name))
            .map_err(refuse)?;
    }
    Ok(())
}

type ReplayedCapture = (Status, Vec<(PathBuf, Vec<u8>)>, RunObservations);

enum Looked<'s> {
    /// The receipt's captures are restored in this directory.
    Hit(Box<Attempt<'s>>),
    /// Run live in this directory; a matching receipt's refusal, if any.
    Live(PathBuf, Option<Status>),
}

/// Look up a receipt for the keyed request and restore it into `directory`.
/// A refused restore is set aside and a fresh directory made for the live run.
fn lookup<'s>(
    keyed: &Prepared<'_>,
    directory: PathBuf,
    destination: &Path,
    cancel: &AtomicBool,
    bound: usize,
    project: &Path,
    cargo_home: &Path,
) -> Result<Looked<'s>, Error> {
    let refused = match keyed.lookup() {
        Ok(None) => return Ok(Looked::Live(directory, None)),
        Ok(Some(hit)) => {
            let restored = (|| {
                let observations = hit.observations()?;
                hit.restore(&directory)?;
                replayed(
                    directory.clone(),
                    bound,
                    (hit.status(), hit.discovered()?, observations),
                    project.to_path_buf(),
                    cargo_home.to_path_buf(),
                )
                .map_err(|error| error.to_string())
            })();
            match restored {
                Ok(attempt) if !cancel.load(Ordering::SeqCst) => {
                    return Ok(Looked::Hit(Box::new(attempt)));
                }
                Ok(_) => return Err(refuse("execution cancelled during replay")),
                Err(reason) => hit.status().capture_refusal(reason),
            }
        }
        Err(LookupError::Capture(reason)) => reason,
        Err(LookupError::Target(reason)) => return Err(target_repair_error(&reason)),
    };
    set_aside(&directory)?;
    let directory = new_directory(destination)?;
    scratch(&directory, &["home", "tmp", "receipt"])?;
    Ok(Looked::Live(
        directory,
        Some(crate::receipts::refused_replay(
            crate::receipts::Prepared::ineligible("not yet recorded"),
            refused,
        )),
    ))
}

fn canonical_inputs(request: &Request<'_>) -> Result<(PathBuf, PathBuf), Error> {
    let project = request.project.canonicalize().map_err(refuse)?;
    let cargo_home = request.cargo_home.canonicalize().map_err(refuse)?;
    if !std::fs::symlink_metadata(project.join("Cargo.toml"))
        .map_err(refuse)?
        .is_file()
        || !cargo_home.is_dir()
    {
        return Err(refuse("missing regular manifest or prepared Cargo home"));
    }
    Ok((project, cargo_home))
}

fn target_repair_error(reason: &str) -> Error {
    refuse(format!("cannot repair the kept Cargo target: {reason}"))
}

pub(crate) fn refresh_for_live(prepared: Option<&Prepared<'_>>) -> Result<(), Error> {
    if let Some(prepared) = prepared {
        prepared
            .refresh_target()
            .map_err(|reason| target_repair_error(&reason))?;
    }
    Ok(())
}

/// The receipt key's solver-policy component: none in default mode.
fn receipt_policy(policy: SolverPolicy) -> Option<&'static str> {
    match policy {
        SolverPolicy::Original => None,
        SolverPolicy::RememberedBest => Some("remembered-best"),
    }
}

/// Receipts serve only default mode (ADR 0192); the key also binds the
/// policy, so this is one of two independent separations.
fn receipt_store<'a>(request: &Request<'a>) -> Option<&'a crate::receipts::Store> {
    request.receipts.filter(|_| {
        request.solver_policy == SolverPolicy::Original
            && crate::arguments::default_reuse_refusal(request.arguments).is_none()
    })
}

/// The receipt status of a run that may not use receipts it requested.
fn receipts_refused(request: &Request<'_>) -> Status {
    match (
        request.receipts,
        request.solver_policy,
        crate::arguments::default_reuse_refusal(request.arguments),
    ) {
        (Some(_), SolverPolicy::Original, Some(reason)) => Status::NotStored {
            code: "SAIL6366".into(),
            reason: reason.into(),
            replay_refused: None,
        },
        _ => Status::Off,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "one attempt's fixed inputs, passed through from run and run_batch"
)]
fn attempt<'s>(
    stage: &Stage,
    check: Check<'_>,
    target: &Target,
    request: &Request<'s>,
    destination: &Path,
    cancel: &AtomicBool,
    bound: usize,
    replay: bool,
) -> Result<Attempt<'s>, Error> {
    validate(request, cancel)?;
    confirm(stage, check, true)?;
    let directory = new_directory(destination)?;
    let (project, cargo_home) = canonical_inputs(request)?;
    scratch(&directory, &["home", "tmp"])?;
    let delegation = Delegation::take_or_start(target, request.supervisor.binary);
    let unwind = unwind_settings(&project, request.unwind);
    let single = bound == MAX_CAPTURE_BYTES;
    let (prepared, receipt) = match receipt_store(request) {
        None => (None, receipts_refused(request)),
        Some(store) => match keyed(
            store,
            stage,
            target,
            request,
            single,
            &directory,
            &project,
            &cargo_home,
        ) {
            Ok(prepared) => (Some(prepared), Status::Off),
            Err(status) => (None, status),
        },
    };
    let (directory, receipt) = match (&prepared, replay) {
        (Some(keyed), true) => match lookup(
            keyed,
            directory,
            destination,
            cancel,
            bound,
            &project,
            &cargo_home,
        )? {
            Looked::Hit(hit) => return Ok(hit.settled(unwind, &project, request.unwind)),
            Looked::Live(directory, refused) => (directory, refused.unwrap_or(receipt)),
        },
        _ => (directory, receipt),
    };
    refresh_for_live(prepared.as_ref())?;
    let supervised = supervise(target, request, &directory)?;
    let invocation = invocation(
        stage,
        target,
        request,
        &directory,
        &project,
        &cargo_home,
        &supervised,
    )?;
    output(&directory.join("request.json"))?
        .write_all(&serde_json::to_vec_pretty(&invocation).map_err(refuse)?)
        .map_err(refuse)?;
    let (mut command, expects_delegation) =
        driver_command(stage, target, request, &supervised, delegation)?;
    command
        .args(&invocation.argv)
        .current_dir(&project)
        .envs(&invocation.environment);
    let (exit, scope_leftovers) = drive(
        &mut command,
        &directory,
        request.process_limit,
        cancel,
        bound,
        &supervised.directory,
    );
    let supervision = Supervision::load(&supervised.directory);
    forget_failed_delegation(target, expects_delegation, &supervision);
    update_priors(target, &supervision, supervised.harness_memory_max);
    let store = StoreSummary::of(&supervision, supervised.store);
    let unwind = settled(unwind, &project, request.unwind);
    let exit = exit?;
    confirm(stage, check, false)?;
    let stdout = read_bounded(&directory.join("stdout"), bound)?;
    let export_path = directory.join("export.json");
    if std::fs::symlink_metadata(&export_path).is_err() {
        return Err(refuse(format!(
            "the original driver exited {exit} without writing its export; see {}",
            directory.join("stderr").display()
        )));
    }
    let export = read_bounded(&export_path, bound)?;
    Ok(Attempt {
        directory,
        exit,
        stdout,
        export,
        supervision,
        scope_leftovers,
        store,
        receipt,
        prepared,
        project,
        cargo_home,
        discovered: None,
        unwind,
    })
}

/// The receipt status of a live run: stored when every harness has a
/// completed, supervised result and the closure authenticates, otherwise why
/// not. A replay refused earlier in this call stays recorded.
fn record(
    attempt: &Attempt<'_>,
    target: &Target,
    discovered: &[PathBuf],
    harnesses: Vec<HarnessId>,
    eligible: Result<(), String>,
    cancel: &AtomicBool,
) -> Status {
    let Some(prepared) = &attempt.prepared else {
        return attempt.receipt.clone();
    };
    let status = match eligible {
        Err(reason) => crate::receipts::Prepared::ineligible(reason),
        Ok(()) if cancel.load(Ordering::SeqCst) => {
            crate::receipts::Prepared::ineligible("the run was cancelled")
        }
        Ok(()) => prepared.record(&crate::receipts::Run {
            capture: &attempt.directory,
            target: target.directory(),
            project: &attempt.project,
            cargo_home: &attempt.cargo_home,
            discovered,
            harnesses,
            observations: RunObservations {
                scope_leftovers: attempt.scope_leftovers,
                cbmc_store_used: attempt.store.used,
            },
        }),
    };
    match &attempt.receipt {
        Status::NotStored {
            replay_refused: Some(reason),
            ..
        } => crate::receipts::refused_replay(status, reason.clone()),
        _ => status,
    }
}

/// The GOTO path of a single-harness export the decoder refused.
fn export_goto(export: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(export).ok()?;
    match value["harness_metadata"].as_array()?.as_slice() {
        [only] => only["goto_file"].as_str().map(str::to_owned),
        _ => None,
    }
}

/// Whether a single-harness export reports Kani's harness timeout for its
/// only harness.
fn export_timeout(export: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(export).is_ok_and(|value| {
        match value["error_details"].as_array().map(Vec::as_slice) {
            Some([only]) => only["exit_status"] == "timeout",
            _ => false,
        }
    })
}

/// A receipt authenticates the actual supervised route behind the export's
/// solver label. Ambiguity leaves the live result available without reuse.
fn pinned_receipt_solver(run: &Supervision, goto: Option<&str>, solver: &str) -> bool {
    goto.and_then(|path| run.cbmc_record(Path::new(path)))
        .is_some_and(|record| crate::receipts::routes::route(record).as_deref() == Ok(solver))
}

/// Total checks Kani reported for an admitted observation.
fn checks(observation: &Observation) -> usize {
    observation.check_counts.values().sum()
}

/// Execute one original staged Kani driver for exactly one harness and
/// retain its complete raw streams. The new destination must have a private,
/// caller-owned parent. All source, tool and Cargo-home inputs must remain
/// caller-owned and immutable throughout. With a receipt store, a request
/// whose input closure is unchanged replays the stored run instead (ADR 0189).
///
/// # Errors
/// `SAIL6304` on invalid inputs, changed tools, cancellation, timeout, excessive
/// captures, process errors or strict decoder refusal. Partial files remain
/// diagnostic material, never readiness or reusable proof authority.
pub fn run(
    stage: &Stage,
    check: Check<'_>,
    target: &Target,
    request: &Request<'_>,
    destination: &Path,
    cancel: &AtomicBool,
) -> Result<Captured, Error> {
    let [_] = request.harnesses else {
        return Err(refuse("a single-harness run names exactly one harness"));
    };
    if request.jobs.is_some() {
        return Err(refuse(
            "a single-harness run uses Kani's sequential default",
        ));
    }
    let first = attempt(
        stage,
        check,
        target,
        request,
        destination,
        cancel,
        MAX_CAPTURE_BYTES,
        true,
    )?;
    replay_or_live(
        &first,
        |attempt| admit_single(target, request, attempt, cancel),
        |captured, attempt| accept_single(captured, &attempt.supervision),
        || {
            attempt(
                stage,
                check,
                target,
                request,
                destination,
                cancel,
                MAX_CAPTURE_BYTES,
                false,
            )
        },
    )
}

/// Admit `first`. When it is a receipt replay that admission or `accept`
/// refuses, set its capture aside and admit a live attempt instead, which
/// records why the replay was refused. A refused replay never becomes a
/// result or a refusal of its own.
fn replay_or_live<'s, T>(
    first: &Attempt<'s>,
    admit: impl Fn(&Attempt<'s>) -> Result<T, Error>,
    accept: impl FnOnce(&T, &Attempt<'s>) -> Result<(), String>,
    live: impl FnOnce() -> Result<Attempt<'s>, Error>,
) -> Result<T, Error> {
    if !first.receipt.hit() {
        return admit(first);
    }
    let reason = match admit(first) {
        Ok(result) => match accept(&result, first) {
            Ok(()) => return Ok(result),
            Err(reason) => reason,
        },
        Err(error) => error.to_string(),
    };
    set_aside(&first.directory)?;
    let mut live = live()?;
    live.receipt = crate::receipts::refused_replay(
        crate::receipts::Prepared::ineligible("not yet recorded"),
        first.receipt.capture_refusal(reason),
    );
    admit(&live)
}

/// Whether a replayed single harness may stand: its evidence is admitted and
/// the supervised solver route agrees with the export.
fn accept_single(captured: &Captured, run: &Supervision) -> Result<(), String> {
    captured
        .bounded_evidence()
        .map_err(|error| error.to_string())?;
    if pinned_receipt_solver(
        run,
        captured.observation.harness_metadata["goto_file"].as_str(),
        &captured.observation.mode.solver,
    ) {
        Ok(())
    } else {
        Err("the replayed solver route disagrees with the export".to_owned())
    }
}

/// Whether a replayed batch may stand: every harness is receiptable.
fn accept_batch(batch: &Batch, run: &Supervision) -> Result<(), String> {
    if batch
        .harnesses
        .iter()
        .all(|checked| checked.receiptable(run))
    {
        Ok(())
    } else {
        Err(
            "a replayed harness lacks a completed result or a matching supervised solver route"
                .to_owned(),
        )
    }
}

fn admit_single(
    target: &Target,
    request: &Request<'_>,
    attempt: &Attempt<'_>,
    cancel: &AtomicBool,
) -> Result<Captured, Error> {
    let [harness] = request.harnesses else {
        return Err(refuse("a single-harness run names exactly one harness"));
    };
    let decoded = crate::decode(harness, attempt.exit, &attempt.stdout, &attempt.export);
    if cancel.load(Ordering::SeqCst) {
        return Err(refuse("execution cancelled before observation admission"));
    }
    // A supervision fault explains a missing or partial result better than
    // the decoder's refusal of it, so it is reported first. A name several
    // crates share has no one GOTO path to judge and no attributable result,
    // so that refusal comes before either (#853).
    if decoded.is_err()
        && let Some(collision) = crate::decode::collision(harness, &attempt.export)
    {
        return Err(refuse(collision));
    }
    let goto = match &decoded {
        Ok(observation) => observation.harness_metadata["goto_file"]
            .as_str()
            .map(str::to_owned),
        Err(_) => export_goto(&attempt.export),
    }
    .ok_or_else(|| refuse("SAIL6340: integrity supervision: the harness has no GOTO path"))?;
    let supervision = attempt.supervision.judge_reported(
        Path::new(&goto),
        decoded.as_ref().ok().map(checks),
        export_timeout(&attempt.export),
    );
    if let Some(message) = supervision.message() {
        return Err(refuse(message));
    }
    let mut observation = decoded.map_err(refuse)?;
    let id = observation.id();
    let goto_files = BTreeMap::from([(id.clone(), goto)]);
    let mut discovered = match &attempt.discovered {
        Some(recorded) => crate::discovery::discover_recorded(recorded, &goto_files, false),
        None => crate::discovery::discover(target.directory(), &goto_files, false),
    }
    .map_err(refuse)?;
    let attributes = discovered
        .harnesses
        .remove(&id)
        .ok_or_else(|| refuse("SAIL6313: harness discovery: no codegen metadata"))?;
    apply_solver_choice(&mut observation, Some(&attributes), &supervision).map_err(refuse)?;
    let mut captured = Captured {
        directory: attempt.directory.clone(),
        observation,
        attributes,
        supervision,
        cgroup: attempt.supervision.cgroup().cloned(),
        store: attempt.store.clone(),
        receipt: attempt.receipt.clone(),
        unwind: attempt.unwind,
    };
    if !captured.receipt.hit() {
        let eligible = captured
            .bounded_evidence()
            .map_err(|error| error.to_string())
            .and_then(|evidence| {
                (evidence.outcome.completed()
                    && evidence.integrity == sail_api::bounded::Integrity::Supervised)
                    .then_some(())
                    .ok_or_else(|| "the result is not completed and supervised".to_owned())
            })
            .and_then(|()| {
                pinned_receipt_solver(
                    &attempt.supervision,
                    captured.observation.harness_metadata["goto_file"].as_str(),
                    &captured.observation.mode.solver,
                )
                .then_some(())
                .ok_or_else(|| "the solver route disagrees with the export".to_owned())
            });
        captured.receipt = record(
            attempt,
            target,
            &discovered.files,
            vec![id],
            eligible,
            cancel,
        );
    }
    Ok(captured)
}

/// Execute one original staged Kani driver over several exact harnesses or
/// every harness, and decode each harness from the run's single export. With
/// a receipt store, a request whose input closure is unchanged replays the
/// stored run instead (ADR 0189).
///
/// # Errors
/// `SAIL6304` on invalid inputs, changed tools, cancellation, timeout or
/// excessive captures; `SAIL6310` when the run-level records disagree;
/// `SAIL6313` when codegen discovery disagrees with the export. A refusal of
/// one harness is reported in its [`Checked`] record, not here.
pub fn run_batch(
    stage: &Stage,
    check: Check<'_>,
    target: &Target,
    request: &Request<'_>,
    destination: &Path,
    cancel: &AtomicBool,
) -> Result<Batch, Error> {
    let first = attempt(
        stage,
        check,
        target,
        request,
        destination,
        cancel,
        MAX_BATCH_CAPTURE_BYTES,
        true,
    )?;
    replay_or_live(
        &first,
        |attempt| admit_batch(target, request, attempt, cancel),
        |batch, attempt| accept_batch(batch, &attempt.supervision),
        || {
            attempt(
                stage,
                check,
                target,
                request,
                destination,
                cancel,
                MAX_BATCH_CAPTURE_BYTES,
                false,
            )
        },
    )
}

fn admit_batch(
    target: &Target,
    request: &Request<'_>,
    attempt: &Attempt<'_>,
    cancel: &AtomicBool,
) -> Result<Batch, Error> {
    let receipt_provenance = attempt.receipt.provenance();
    let replayed = receipt_provenance.is_some();
    let selected = (!request.harnesses.is_empty()).then_some(request.harnesses);
    let decoded = crate::decode_batch(
        selected,
        attempt.exit,
        &attempt.stdout,
        &attempt.export,
        MAX_BATCH_CAPTURE_BYTES,
    )
    .map_err(|error| refuse(format!("SAIL6310: Kani batch admission: {error}")))?;
    let goto_files = decoded
        .iter()
        .map(|harness| {
            harness
                .goto_file
                .clone()
                .map(|goto| (harness.id(), goto))
                .ok_or_else(|| refuse("SAIL6313: harness discovery: a harness has no GOTO path"))
        })
        .collect::<Result<_, _>>()?;
    let discovered = match &attempt.discovered {
        Some(recorded) => {
            crate::discovery::discover_recorded(recorded, &goto_files, selected.is_none())
        }
        None => crate::discovery::discover(target.directory(), &goto_files, selected.is_none()),
    }
    .map_err(refuse)?;
    if cancel.load(Ordering::SeqCst) {
        return Err(refuse("execution cancelled before observation admission"));
    }
    let harnesses: Vec<Checked> = decoded
        .into_iter()
        .map(|mut decoded| {
            let supervision = attempt.supervision.judge_reported(
                Path::new(decoded.goto_file.as_deref().unwrap_or_default()),
                decoded.observation.as_ref().ok().map(checks),
                decoded.native_exit_status.as_deref() == Some("timeout"),
            );
            let attributes = discovered.harnesses.get(&decoded.id()).cloned();
            decoded.observation = decoded.observation.and_then(|mut observation| {
                apply_solver_choice(&mut observation, attributes.as_ref(), &supervision)?;
                Ok(observation)
            });
            Checked {
                decoded,
                attributes,
                supervision,
                replayed,
                receipt_provenance,
                unwind: attempt.unwind,
            }
        })
        .collect();
    if !replayed {
        // Best effort: the record only orders the next batch's start times, so a
        // failure to write it leaves this batch's results untouched. A replayed
        // harness's time says nothing about its CBMC cost, so it keeps its old one.
        // Times are kept by name, as the driver orders harnesses by name; a
        // harness whose name two crates share has no time of its own.
        let _ = target.record_durations(harnesses.iter().filter_map(|checked| {
            (!checked.supervision.replayed())
                .then_some((checked.decoded.name.as_str(), checked.decoded.duration_ms?))
        }));
    }
    let receipt = if replayed {
        attempt.receipt.clone()
    } else {
        let eligible = harnesses
            .iter()
            .find(|checked| !checked.receiptable(&attempt.supervision))
            .map_or(Ok(()), |checked| {
                Err(format!(
                    "{} lacks a completed result or a matching supervised solver route",
                    checked.decoded.id()
                ))
            });
        record(
            attempt,
            target,
            &discovered.files,
            harnesses
                .iter()
                .map(|checked| checked.decoded.id())
                .collect(),
            eligible,
            cancel,
        )
    };
    Ok(Batch {
        directory: attempt.directory.clone(),
        harnesses,
        discovered,
        cgroup: attempt.supervision.cgroup().cloned(),
        scope_leftovers: attempt.scope_leftovers,
        store: attempt.store.clone(),
        receipt,
    })
}

fn apply_solver_choice(
    observation: &mut Observation,
    attributes: Option<&Attributes>,
    supervision: &Verdict,
) -> Result<(), crate::Error> {
    let Some(choice) = supervision.solver_choice() else {
        return Ok(());
    };
    if observation.mode.solver != "cadical"
        || attributes.is_none_or(|attributes| attributes.solver.is_some())
    {
        return Err(crate::refuse(
            "SAIL6381: selected solver contradicts the driver's original configuration",
        ));
    }
    let version = match choice.name.as_str() {
        "minisat" if choice.identity == "builtin:default" => None,
        "kissat"
            if crate::supervise::store::pinned_kissat_identity().as_deref()
                == Some(&choice.identity) =>
        {
            Some("4.0.1".into())
        }
        _ => {
            return Err(crate::refuse(
                "SAIL6381: selected solver is not the pinned solver",
            ));
        }
    };
    observation.mode.solver.clone_from(&choice.name);
    observation.mode.solver_version = version;
    Ok(())
}

fn validate(request: &Request<'_>, cancel: &AtomicBool) -> Result<(), Error> {
    let mut unique = std::collections::BTreeSet::new();
    if cancel.load(Ordering::SeqCst)
        || request.harnesses.len() > 100_000
        || request.harnesses.iter().any(|harness| {
            harness.is_empty()
                || harness.len() > 4096
                || harness.starts_with('-')
                || harness.chars().any(char::is_control)
                || !unique.insert(harness)
        })
        || request.unwind == Some(0)
        || request.arguments.len() > 64
        || request
            .arguments
            .iter()
            .any(|argument| argument.check().is_err())
        || request.process_limit < Duration::from_millis(1)
        || request.process_limit > MAX_PROCESS_LIMIT
        || !request.project.is_absolute()
        || !request.cargo_home.is_absolute()
    {
        return Err(refuse("invalid or cancelled original-driver request"));
    }
    Ok(())
}

fn text(path: &Path) -> Result<String, Error> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| refuse("execution paths must be valid UTF-8"))
}

/// Fixed system directories admitted after the staged tools, when present,
/// owned by root and not writable by group or others.
const SYSTEM_PATH: [&str; 2] = ["/usr/bin", "/bin"];

/// `PATH` for the driver: the run's supervisor links for `cbmc` and
/// `goto-instrument`, the staged Rust toolchain and bundle, then the fixed
/// system list. The staged entries are authenticated by the stage check; each
/// system entry must be a root-owned directory that only root can write. The
/// supervisor runs the real tools from the staged bundle (ADR 0182).
fn search_path(stage: &Stage, supervised: &Path) -> Result<String, Error> {
    let supervised = text(supervised)?;
    if supervised.contains(':') {
        return Err(refuse("tool paths cannot contain PATH separators"));
    }
    Ok(format!("{supervised}:{}", tool_path(stage)?))
}

/// The driver's `PATH` after the supervisor's links: the staged toolchain and
/// bundle, then the admitted system directories.
fn tool_path(stage: &Stage) -> Result<String, Error> {
    let mut entries = vec![
        text(&stage.root().join("toolchain").join("bin"))?,
        text(&stage.root().join("bin"))?,
    ];
    let mut seen = std::collections::BTreeSet::new();
    for system in SYSTEM_PATH {
        let Ok(canonical) = Path::new(system).canonicalize() else {
            continue;
        };
        let Ok(metadata) = std::fs::metadata(&canonical) else {
            continue;
        };
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            continue;
        }
        if seen.insert(canonical) {
            entries.push(system.to_owned());
        }
    }
    if entries.iter().any(|entry| entry.contains(':')) {
        return Err(refuse("tool paths cannot contain PATH separators"));
    }
    Ok(entries.join(":"))
}

fn invocation<'a>(
    stage: &Stage,
    target: &Target,
    request: &Request<'a>,
    directory: &Path,
    project: &Path,
    cargo_home: &Path,
    supervised: &Supervised,
) -> Result<Invocation<'a>, Error> {
    let environment = BTreeMap::from([
        ("LC_ALL".into(), "C".into()),
        ("HOME".into(), text(&directory.join("home"))?),
        ("TMPDIR".into(), text(&directory.join("tmp"))?),
        ("CARGO_HOME".into(), text(cargo_home)?),
        ("CARGO_NET_OFFLINE".into(), "true".into()),
        ("PATH".into(), search_path(stage, &supervised.bin)?),
        (
            crate::supervise::ENV_DIRECTORY.into(),
            text(&supervised.directory)?,
        ),
        (
            crate::supervise::ENV_REAL_BIN.into(),
            text(&stage.root().join("bin"))?,
        ),
    ]);
    let mut argv: Vec<String> = vec![
        "kani".into(),
        "-Z".into(),
        "unstable-options".into(),
        "--export-json".into(),
        text(&directory.join("export.json"))?,
    ];
    let jobs = request.jobs.map(|jobs| match jobs {
        Jobs::Default => "default".to_owned(),
        Jobs::Count(count) => count.to_string(),
    });
    if let Some(jobs) = request.jobs {
        argv.push("-j".into());
        if let Jobs::Count(count) = jobs {
            argv.push(count.to_string());
        }
        argv.extend(["--output-format".into(), "terse".into()]);
    }
    // Kani passes harness filters to the compiler in argument order, and Cargo
    // fingerprints them: a canonical order keeps one build per selection.
    let mut harnesses: Vec<&String> = request.harnesses.iter().collect();
    harnesses.sort();
    for harness in harnesses {
        argv.extend(["--harness".into(), harness.clone()]);
    }
    if !request.harnesses.is_empty() {
        argv.push("--exact".into());
    }
    if let Some(unwind) = request.unwind {
        argv.extend(["--unwind".into(), unwind.to_string()]);
    }
    for argument in request.arguments {
        argv.extend(argument.render());
    }
    let harness_order = order_file(target, request, directory, &mut argv)?;
    argv.extend([
        "--manifest-path".into(),
        text(&project.join("Cargo.toml"))?,
        "--target-dir".into(),
        text(target.directory())?,
    ]);
    Ok(Invocation {
        program: text(&stage.driver())?,
        harnesses: request.harnesses,
        unwind: request.unwind,
        jobs,
        arguments: request.arguments,
        process_limit_ms: request.process_limit.as_millis(),
        target: text(target.directory())?,
        target_kept: true,
        harness_order,
        argv,
        environment,
        supervision: text(&supervised.directory)?,
        input_closure_authenticated: false,
        proof_authority: false,
    })
}

/// Write the start order of a parallel run to `directory/harness-order` and
/// pass it with `--harness-order`. A target with no prior time for the
/// selection takes the newest other kept target's times for the same tools
/// ([`Target::sibling_durations`]). A sequential run, or one with no prior
/// times anywhere, keeps Kani's own order and passes nothing.
fn order_file(
    target: &Target,
    request: &Request<'_>,
    directory: &Path,
    argv: &mut Vec<String>,
) -> Result<Vec<String>, Error> {
    if request.jobs.is_none() {
        return Ok(Vec::new());
    }
    let mut order = longest_first(&target.durations(), request.harnesses);
    if order.is_empty() {
        order = longest_first(
            &target.sibling_durations(request.harnesses),
            request.harnesses,
        );
    }
    if !order.is_empty() {
        let path = directory.join("harness-order");
        let mut lines = order.join("\n");
        lines.push('\n');
        output(&path)?.write_all(lines.as_bytes()).map_err(refuse)?;
        argv.extend(["--harness-order".into(), text(&path)?]);
    }
    Ok(order)
}

fn new_directory(destination: &Path) -> Result<PathBuf, Error> {
    if !destination.is_absolute() {
        return Err(refuse("execution destination must be absolute"));
    }
    let parent = destination
        .parent()
        .ok_or_else(|| refuse("missing execution parent"))?
        .canonicalize()
        .map_err(refuse)?;
    if !parent.is_dir()
        || std::fs::metadata(&parent)
            .map_err(refuse)?
            .permissions()
            .mode()
            & 0o077
            != 0
    {
        return Err(refuse("execution parent must be private"));
    }
    let directory = parent.join(
        destination
            .file_name()
            .ok_or_else(|| refuse("missing execution name"))?,
    );
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .map_err(refuse)?;
    Ok(directory)
}

fn output(path: &Path) -> Result<File, Error> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(refuse)
}

#[cfg(test)]
fn read(path: &Path) -> Result<Vec<u8>, Error> {
    read_bounded(path, MAX_CAPTURE_BYTES)
}

fn read_bounded(path: &Path, bound: usize) -> Result<Vec<u8>, Error> {
    let descriptor = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )
    .map_err(refuse)?;
    let file = File::from(descriptor);
    let metadata = file.metadata().map_err(refuse)?;
    if !metadata.is_file() || metadata.len() > bound as u64 {
        return Err(refuse("unsupported or excessive original capture"));
    }
    let mut bytes = Vec::new();
    file.take(bound as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(refuse)?;
    if bytes.len() > bound {
        return Err(refuse("capture grew beyond its bound"));
    }
    Ok(bytes)
}

struct OwnedChild(Option<Child>);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = rustix::process::kill_process_group(Pid::from_child(child), Signal::KILL);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
fn capture(
    command: &mut Command,
    directory: &Path,
    limit: Duration,
    cancel: &AtomicBool,
) -> Result<i32, Error> {
    capture_bounded(
        command,
        directory,
        limit,
        cancel,
        MAX_CAPTURE_BYTES,
        &mut || {},
    )
}

/// Forget a remembered delegation probe when the scope it promised was not
/// made (Linux; macOS never delegates).
fn forget_failed_delegation(target: &Target, expected: bool, supervision: &Supervision) {
    #[cfg(target_os = "linux")]
    if expected && !matches!(supervision.cgroup(), Some(Cgroup::Delegated { .. })) {
        remember_delegation(target, None);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (target, expected, supervision);
}

/// Run the driver, then, whatever its fate (exit, cancellation, the bound or
/// an error), empty the run's scope and count what was left in it. On macOS
/// the recorded stand-in groups are also swept while the driver runs.
fn drive(
    command: &mut Command,
    directory: &Path,
    limit: Duration,
    cancel: &AtomicBool,
    bound: usize,
    supervision: &Path,
) -> (Result<i32, Error>, Option<u64>) {
    #[cfg(target_os = "macos")]
    {
        let mut sweep = crate::supervise::RunSweep::new(supervision);
        let exit = capture_bounded(command, directory, limit, cancel, bound, &mut || {
            sweep.poll();
        });
        (exit, sweep.finish())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let exit = capture_bounded(command, directory, limit, cancel, bound, &mut || {});
        (exit, crate::supervise::launch::clean(supervision))
    }
}

/// Run the driver to its exit, the bound or cancellation, calling `tick`
/// on every poll while it runs.
fn capture_bounded(
    command: &mut Command,
    directory: &Path,
    limit: Duration,
    cancel: &AtomicBool,
    bound: usize,
    tick: &mut dyn FnMut(),
) -> Result<i32, Error> {
    if cancel.load(Ordering::SeqCst) {
        return Err(refuse("execution cancelled before spawn"));
    }
    let stdout = output(&directory.join("stdout"))?;
    let stderr = output(&directory.join("stderr"))?;
    command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    let deadline = Instant::now() + limit;
    let mut process = OwnedChild(Some(command.spawn().map_err(refuse)?));
    let child = process
        .0
        .as_mut()
        .ok_or_else(|| refuse("missing original child"))?;
    let pid = Pid::from_child(child);
    // Wakes as soon as the driver exits; the captures are still checked at
    // least every 10 ms while it runs.
    let exited = crate::supervise::Exited::open(child.id());
    loop {
        if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return Err(refuse("execution cancelled or timed out"));
        }
        for name in ["stdout", "stderr", "export.json"] {
            match std::fs::symlink_metadata(directory.join(name)) {
                Ok(metadata) if !metadata.is_file() || metadata.len() > bound as u64 => {
                    return Err(refuse("unsupported or excessive capture"));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(refuse(error)),
            }
        }
        // Observe without reaping: the group identifier cannot be recycled
        // between completion detection and killing inherited descendants.
        if rustix::process::waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        )
        .map_err(refuse)?
        .is_some()
        {
            break;
        }
        tick();
        exited.wait(Duration::from_millis(10));
    }
    match rustix::process::kill_process_group(pid, Signal::KILL) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => {}
        // macOS refuses to signal a group that holds only zombies, such as
        // the exited, unreaped driver alone.
        #[cfg(target_os = "macos")]
        Err(rustix::io::Errno::PERM)
            if crate::supervise::only_zombies(pid.as_raw_nonzero().get().unsigned_abs()) => {}
        Err(error) => return Err(refuse(error)),
    }
    let status = child.wait().map_err(refuse)?;
    process.0 = None;
    let exit = status
        .code()
        .ok_or_else(|| refuse("original driver terminated by a signal"))?;
    output(&directory.join("exit"))?
        .write_all(format!("{exit}\n").as_bytes())
        .map_err(refuse)?;
    // Recheck final file types and sizes after all inherited writers stop.
    for name in ["stdout", "stderr"] {
        read_bounded(&directory.join(name), bound)?;
    }
    Ok(exit)
}

#[cfg(test)]
mod tests;
