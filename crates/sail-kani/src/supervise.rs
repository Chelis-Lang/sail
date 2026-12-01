//! Integrity supervision at the CBMC boundary (ADR 0182).
//!
//! Kani 0.68.0 runs `cbmc` and `goto-instrument` by name from `PATH`. Sail
//! puts a per-run directory first on the driver's `PATH` whose `cbmc` and
//! `goto-instrument` are links to the small `sail-kani-supervise` binary. That
//! stand-in runs the real authenticated binary from the staged bundle, forwards
//! its bytes unchanged and writes one evidence [`Record`] per process: exit
//! status or signal, output completeness, memory events, peak memory, deadline
//! and leftover processes. The executor reports a harness's result only when
//! every record of its CBMC processes is clean ([`verdict`]); anything else is
//! no-claim with its reason. The stand-in has no network, cache or proof
//! authority, and when its own setup fails it runs the real binary unsupervised
//! and the harness becomes no-claim.
//!
//! On Linux each CBMC process runs in its own cgroup v2 leaf (memory limit,
//! swap off, OOM group kill) below a delegated scope from `systemd-run --user
//! --scope -p Delegate=yes` around the driver. Millisecond-scale
//! `goto-instrument` processes stay in the driver's leaf with exit, signal,
//! deadline and descendant supervision only ([`Memory::DriverLeaf`]). When delegation is unavailable
//! Sail says so; process supervision (exit, signal, output, deadline,
//! descendants) continues and memory supervision is reported unavailable.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

mod admission;
#[cfg(target_os = "linux")]
mod cgroup;
#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "macos")]
pub use darwin::{RunSweep, only_zombies};
#[cfg(target_os = "linux")]
pub mod launch;
mod output;
pub(crate) mod selection;
mod standin;
pub(crate) use standin::Exited;
pub mod store;
mod tee;
pub mod verdict;
#[cfg(target_os = "linux")]
pub mod zygote;

pub use output::Output;

/// Name of the supervising binary, installed beside `sail`.
pub const BINARY: &str = "sail-kani-supervise";
/// Driver environment naming the run's private supervision directory.
pub const ENV_DIRECTORY: &str = "SAIL_KANI_SUPERVISE";
/// Driver environment naming the staged bundle's `bin` directory.
pub const ENV_REAL_BIN: &str = "SAIL_KANI_REAL_BIN";
/// The tools the stand-in supervises; every other name is not linked.
pub const TOOLS: [&str; 2] = ["cbmc", "goto-instrument"];

const CONFIG: &str = "config.json";
const CGROUP: &str = "cgroup.json";
const RECORDS: &str = "records";
const MAX_DOCUMENT_BYTES: u64 = 16 * 1024 * 1024;

/// What the executor fixes for every supervised process of one run.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Document kind.
    pub kind: String,
    /// Schema version.
    pub version: u32,
    /// Sail's deadline for every supervised process, Unix milliseconds.
    pub deadline_unix_ms: u64,
    /// `memory.max` of each CBMC process's cgroup leaf.
    pub harness_memory_max: u64,
    /// Memory the admission gate may reserve across running CBMC processes.
    pub budget: u64,
    /// Admission headroom over a harness's prior peak, in percent.
    pub headroom_percent: u64,
    /// Prior peak memory and CBMC time by GOTO path, from earlier runs.
    pub priors: BTreeMap<String, Prior>,
    /// Fault injection only: run this program instead of the real `cbmc`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_substitute: Option<String>,
    /// The exact-bytes result store, when the run uses it (ADR 0188).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<store::Settings>,
    /// Opt-in selection or measurement, when the strategy can use the store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solver_policy: Option<SolverPolicy>,
    /// Capture the live ordinary arm's complete checks for acceptance.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub capture_checks: bool,
    /// Kani's effective `--harness-timeout`, when the run has one Sail can
    /// read. A `cbmc` stand-in still running when it is due leaves a
    /// [`HARNESS_TIMEOUT_MARK`] beside its record, as the driver's kill on
    /// timeout cannot be caught.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_timeout_ms: Option<u64>,
}

/// Extension of the mark a `cbmc` stand-in leaves beside its record when
/// Kani's harness timeout is due while it still runs.
pub const HARNESS_TIMEOUT_MARK: &str = "harness-timeout";

/// The stand-in's action for the named policy.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SolverPolicy {
    /// Explicit solver run. Record results as a prior measurement.
    Measure,
    /// Choose from comparable prior measurements for unpinned harnesses.
    Select,
    /// The manifest configures raw CBMC arguments or its own solver.
    Preserve,
}

/// Actual solver selection attested by the stand-in for a replaced solver.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SolverChoice {
    /// Actual SAT solver name.
    pub name: String,
    /// The authenticated store solver identity.
    pub identity: String,
    /// The exact key of the chosen solver's prior measurement.
    pub measurement_key: String,
    /// The exact key of the ordinary solver's prior measurement.
    pub baseline_key: String,
    /// Their common fingerprint of all CBMC checks and completion status.
    pub checks_sha256: String,
}

/// Config document kind.
pub const CONFIG_KIND: &str = "sail-kani-supervision-config";

/// One harness's prior cost.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Prior {
    /// Peak memory of its CBMC process in bytes.
    pub peak_bytes: u64,
    /// CBMC wall time in milliseconds.
    pub cbmc_ms: u64,
    /// The process was killed for memory, so both are lower bounds.
    #[serde(default)]
    pub killed: bool,
}

/// Merge a run's priors into the kept ones. A clean run's peak replaces the
/// old one; a killed run's lower bound only raises it.
pub fn merge_priors(kept: &mut BTreeMap<String, Prior>, new: BTreeMap<String, Prior>) {
    for (goto, prior) in new {
        let merged = match kept.get(&goto) {
            Some(old) if prior.killed => Prior {
                peak_bytes: old.peak_bytes.max(prior.peak_bytes),
                cbmc_ms: old.cbmc_ms.max(prior.cbmc_ms),
                killed: old.killed,
            },
            _ => prior,
        };
        kept.insert(goto, merged);
    }
}

/// Whether the run has a delegated cgroup v2 subtree.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, tag = "state", rename_all = "snake_case")]
pub enum Cgroup {
    /// The scope's absolute cgroup directory; the driver runs in its `driver` leaf.
    Delegated {
        /// Absolute `/sys/fs/cgroup/...` directory of the scope.
        root: String,
    },
    /// No delegated subtree; memory supervision is unavailable.
    Unavailable {
        /// Why delegation was not available.
        reason: String,
    },
    /// macOS: each stand-in samples its tool tree's footprint and enforces
    /// the limit itself (ADR 0196). Never written on Linux.
    Sampled {
        /// The sampling interval, milliseconds.
        interval_ms: u64,
        /// The per-harness limit, bytes.
        limit: u64,
    },
}

/// How a process's memory was supervised.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Memory {
    /// Its own cgroup v2 leaf: limit, events and peak observed.
    Cgroup,
    /// No cgroup: peak sampled from the process, no limit or events.
    Unavailable,
    /// A non-CBMC tool (`goto-instrument`) in a delegated run: it shares the
    /// driver's leaf under the run's scope limit, with no leaf, limit or
    /// events of its own. Exit, signal, deadline and descendants are still
    /// supervised; a kernel kill shows as a signal. Never valid for `cbmc`.
    DriverLeaf,
    /// macOS: the stand-in sampled the footprint of the tool's whole tree,
    /// killed it above the limit and read the tool's lifetime peak, so the
    /// limit, events and peak are observed to the sampling interval
    /// (ADR 0196). Never written on Linux.
    Sampled,
}

impl Memory {
    /// Whether the process ran under a limit whose events and peak are
    /// observed: the result store and remembered-best need it.
    #[must_use]
    pub fn contained(self) -> bool {
        matches!(self, Self::Cgroup | Self::Sampled)
    }
}

/// The contained memory mode of this host, the only one the result store
/// keeps or replays: `cgroup` on Linux, `sampled` on macOS.
pub const CONTAINED: Memory = if cfg!(target_os = "macos") {
    Memory::Sampled
} else {
    Memory::Cgroup
};

/// The default sampling interval of [`Cgroup::Sampled`], milliseconds.
pub const SAMPLE_INTERVAL_MS: u64 = 200;

/// Evidence for one supervised CBMC or `goto-instrument` process.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "a flat evidence record: each flag is a separate observation"
)]
pub struct Record {
    /// Document kind.
    pub kind: String,
    /// Schema version.
    pub version: u32,
    /// `cbmc` or `goto-instrument`.
    pub tool: String,
    /// The stand-in's process identifier.
    pub pid: u32,
    /// macOS: the process group the stand-in leads and its tool inherits,
    /// named before the group is formed, so the run can sweep it (ADR 0196).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_group: Option<u32>,
    /// Arguments after the program name.
    pub argv: Vec<String>,
    /// SHA-256 of the arguments, each followed by a NUL byte. Empty for
    /// `goto-instrument`, which nothing keys or routes on.
    pub argv_sha256: String,
    /// Canonical GOTO input path.
    pub goto_file: String,
    /// SHA-256 of the GOTO input when the process started; `cbmc` only.
    pub goto_sha256: Option<String>,
    /// Whether the stand-in supervised the process.
    pub supervised: bool,
    /// Why supervision is incomplete, when it is.
    pub unsupervised: Vec<String>,
    /// How memory was supervised.
    pub memory: Option<Memory>,
    /// Admission wait for memory, milliseconds.
    pub admission_wait_ms: u64,
    /// Memory reserved at admission.
    pub reservation_bytes: u64,
    /// Start, Unix milliseconds.
    pub started_unix_ms: u64,
    /// End, Unix milliseconds.
    pub ended_unix_ms: Option<u64>,
    /// Monotonic CBMC wall time measured by the opt-in policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_cbmc_ms: Option<u64>,
    /// Exit status, when the process exited.
    pub exit_code: Option<i32>,
    /// Terminating signal, when a signal ended it.
    pub signal: Option<i32>,
    /// `oom` count of the leaf's `memory.events`.
    pub oom_events: Option<u64>,
    /// `oom_kill` count of the leaf's `memory.events`.
    pub oom_kill_events: Option<u64>,
    /// Peak memory: the leaf's `memory.peak`, or the sampled peak resident size.
    pub memory_peak_bytes: Option<u64>,
    /// Processes still present after the process exited (then killed).
    pub leftover_processes: Option<u64>,
    /// Sail's deadline fired and the process was killed.
    pub deadline_fired: bool,
    /// The forwarded standard output, for `cbmc`.
    pub output: Option<Output>,
    /// Fault injection only: the program run was a substitute.
    pub fault_substituted: bool,
    /// What the exact-bytes result store did for this process (ADR 0188).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreUse>,
    /// Opt-in solver provenance. When present, argv is the actual CBMC argv.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solver_choice: Option<SolverChoice>,
    /// The record is final: the process ended and every field is observed.
    pub finished: bool,
    /// The stand-in was still running when Kani's harness timeout was due:
    /// its [`HARNESS_TIMEOUT_MARK`] exists. Read from the mark, never stored.
    #[serde(skip)]
    pub harness_timeout_reached: bool,
}

/// What the result store did for one `cbmc` process.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum StoreOutcome {
    /// The stored bytes and exit status were replayed; no `cbmc` ran.
    Replayed,
    /// The real `cbmc` ran and its clean, completed run was stored.
    Stored,
    /// The real `cbmc` ran and its run was not stored.
    NotStored,
    /// The store was not used for this process.
    Off,
}

/// The result store's part in one `cbmc` process.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StoreUse {
    /// The process's key, when one was made.
    pub key: Option<String>,
    /// What happened.
    pub outcome: StoreOutcome,
    /// Why the run was not replayed or not stored, when it was not.
    pub reason: Option<String>,
    /// For a replay: when the stored run ended, Unix milliseconds.
    pub stored_unix_ms: Option<u64>,
    /// For a replay: the stored run's CBMC time, milliseconds.
    pub stored_cbmc_ms: Option<u64>,
}

impl Record {
    /// Whether this process replayed a stored run instead of running `cbmc`.
    #[must_use]
    pub fn replayed(&self) -> bool {
        self.store
            .as_ref()
            .is_some_and(|store| store.outcome == StoreOutcome::Replayed)
    }
}

/// Record document kind.
pub const RECORD_KIND: &str = "sail-kani-supervision-record";

/// The binary's entry point: a stand-in when called as `cbmc` or
/// `goto-instrument`, otherwise one of its subcommands.
#[must_use]
pub fn main() -> std::process::ExitCode {
    let mut args = std::env::args_os();
    let zero = args.next().unwrap_or_default();
    let name = Path::new(&zero)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let rest: Vec<std::ffi::OsString> = args.collect();
    if let Some(tool) = TOOLS.into_iter().find(|tool| *tool == name) {
        return standin::run(tool, &rest);
    }
    subcommand(&rest)
}

fn subcommand(args: &[std::ffi::OsString]) -> std::process::ExitCode {
    let first = args.first().and_then(|arg| arg.to_str());
    if first == Some("parse-cbmc-output") && args.len() == 1 {
        return output::worker(false);
    }
    if first == Some("parse-cbmc-checks") && args.len() == 1 {
        return output::worker(true);
    }
    #[cfg(target_os = "linux")]
    {
        match first {
            Some("launch") => return launch::launch(&args[1..]),
            Some("probe") => return launch::probe(),
            Some("spawner") => return zygote::spawner(&args[1..]),
            Some("seed") => return zygote::seed(&args[1..]),
            _ => {}
        }
    }
    let _ = writeln!(
        std::io::stderr(),
        "error[SAIL6344]: {BINARY} is Sail's Kani tool supervisor; it runs as `cbmc` or `goto-instrument` inside a Sail Kani run{}",
        first.map_or(String::new(), |first| format!(
            " (unknown subcommand `{first}`)"
        ))
    );
    std::process::ExitCode::from(2)
}

/// The run's records directory.
#[must_use]
pub fn records(directory: &Path) -> PathBuf {
    directory.join(RECORDS)
}

/// Prepare a run's private supervision directory: the configuration, the
/// records directory and the `PATH` directory whose `cbmc` and
/// `goto-instrument` link to `supervisor`. Returns that `PATH` directory.
///
/// # Errors
/// When a directory, link or file cannot be created.
pub fn prepare(directory: &Path, supervisor: &Path, config: &Config) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt as _;
    let builder = || {
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    builder().create(directory)?;
    builder().create(records(directory))?;
    builder().create(directory.join(admission::DIRECTORY))?;
    let bin = directory.join("bin");
    builder().create(&bin)?;
    for tool in TOOLS {
        std::os::unix::fs::symlink(supervisor, bin.join(tool))?;
    }
    write_new(&directory.join(CONFIG), &serde_json::to_vec_pretty(config)?)?;
    Ok(bin)
}

/// Record the run's cgroup state (the launcher writes it when it ran).
///
/// # Errors
/// When the file cannot be written.
pub fn write_cgroup(directory: &Path, state: &Cgroup) -> std::io::Result<()> {
    replace(&directory.join(CGROUP), &serde_json::to_vec(state)?)
}

/// The run's cgroup state, when recorded.
#[must_use]
pub fn read_cgroup(directory: &Path) -> Option<Cgroup> {
    read_json(&directory.join(CGROUP)).ok()
}

fn read_config(directory: &Path) -> Result<Config, String> {
    let config: Config = read_json(&directory.join(CONFIG))?;
    if config.kind != CONFIG_KIND || config.version != 1 {
        return Err("unsupported supervision configuration".into());
    }
    Ok(config)
}

/// The part of the run's configuration a tool other than `cbmc` uses: its
/// deadline and (on macOS) its memory limit. Priors, store settings and the
/// solver policy are only for `cbmc`, so they are skipped, not built.
#[derive(Deserialize)]
struct ToolConfig {
    kind: String,
    version: u32,
    deadline_unix_ms: u64,
    harness_memory_max: u64,
    budget: u64,
    headroom_percent: u64,
}

/// The configuration of a non-CBMC tool: [`read_config`]'s checks and limits,
/// with every CBMC-only part empty.
fn read_tool_config(directory: &Path) -> Result<Config, String> {
    let view: ToolConfig = read_json(&directory.join(CONFIG))?;
    if view.kind != CONFIG_KIND || view.version != 1 {
        return Err("unsupported supervision configuration".into());
    }
    Ok(Config {
        kind: view.kind,
        version: view.version,
        deadline_unix_ms: view.deadline_unix_ms,
        harness_memory_max: view.harness_memory_max,
        budget: view.budget,
        headroom_percent: view.headroom_percent,
        priors: BTreeMap::new(),
        fault_substitute: None,
        store: None,
        solver_policy: None,
        capture_checks: false,
        harness_timeout_ms: None,
    })
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|error| format!("{}: {error}", path.display()))?;
    let mut bytes = Vec::new();
    std::fs::File::from(fd)
        .take(MAX_DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(format!("{}: exceeds its bound", path.display()));
    }
    serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))
}

fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)
}

/// Write a whole file by rename, so a reader never sees a partial document.
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("record");
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    write_new(&temporary, bytes)?;
    std::fs::rename(&temporary, path)
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Default memory budget for a run: host memory less a reserve of a tenth or
/// 2 GiB, whichever is larger, and at least 1 GiB. Each CBMC process may use
/// the whole budget by default, so the largest harnesses (25 GiB class) fit
/// on hosts that can hold them.
#[must_use]
pub fn default_budget(total: u64) -> u64 {
    let reserve = (total / 10).max(2 << 30);
    total.saturating_sub(reserve).max(1 << 30)
}

/// Host memory in bytes, when known (macOS `sysctl hw.memsize`).
#[cfg(target_os = "macos")]
#[must_use]
pub fn host_memory() -> Option<u64> {
    let output = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "hw.memsize"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    std::str::from_utf8(&output.stdout)
        .ok()?
        .trim()
        .parse()
        .ok()
        .filter(|bytes| *bytes > 0)
}

/// Host memory in bytes, when known (Linux `/proc/meminfo`).
#[cfg(not(target_os = "macos"))]
#[must_use]
pub fn host_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kib: u64 = text
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()?;
    kib.checked_mul(1024)
}

/// Parse a memory size: bytes, or a number with a `K`, `M`, `G` or `T`
/// suffix (binary multiples).
///
/// # Errors
/// When the text is not a positive size.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let (number, shift) = match text.as_bytes().last() {
        Some(b'K' | b'k') => (&text[..text.len() - 1], 10),
        Some(b'M' | b'm') => (&text[..text.len() - 1], 20),
        Some(b'G' | b'g') => (&text[..text.len() - 1], 30),
        Some(b'T' | b't') => (&text[..text.len() - 1], 40),
        _ => (text, 0),
    };
    number
        .parse::<u64>()
        .ok()
        .filter(|value| *value > 0)
        .and_then(|value| value.checked_mul(1 << shift))
        .ok_or_else(|| format!("`{text}` is not a memory size such as 32G"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_reads_only_its_limits_from_the_full_configuration()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory =
            std::env::temp_dir().join(format!("sail-kani-tool-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory)?;
        let full = Config {
            kind: CONFIG_KIND.into(),
            version: 1,
            deadline_unix_ms: 123_456,
            harness_memory_max: 7 << 30,
            budget: 9 << 30,
            headroom_percent: 115,
            priors: BTreeMap::from([(
                "/t/h.out".to_owned(),
                Prior {
                    peak_bytes: 1,
                    cbmc_ms: 2,
                    killed: false,
                },
            )]),
            fault_substitute: Some("/bin/false".into()),
            store: Some(store::Settings {
                root: "/s".into(),
                namespace: "default".into(),
                tools: "t".into(),
                max_bytes: 1,
                harness_timeout_ms: Some(3),
            }),
            solver_policy: Some(SolverPolicy::Select),
            capture_checks: true,
            harness_timeout_ms: Some(3_000),
        };
        std::fs::write(directory.join(CONFIG), serde_json::to_vec(&full)?)?;
        assert_eq!(read_config(&directory)?, full);
        assert_eq!(
            read_tool_config(&directory)?,
            Config {
                priors: BTreeMap::new(),
                fault_substitute: None,
                store: None,
                solver_policy: None,
                capture_checks: false,
                harness_timeout_ms: None,
                ..full.clone()
            }
        );
        let other = Config {
            kind: "other".into(),
            ..full
        };
        std::fs::write(directory.join(CONFIG), serde_json::to_vec(&other)?)?;
        assert!(read_tool_config(&directory).is_err());
        std::fs::write(directory.join(CONFIG), b"{")?;
        assert!(read_tool_config(&directory).is_err());
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn sizes_and_default_budget() {
        assert_eq!(parse_size("32G"), Ok(32 << 30));
        assert_eq!(parse_size("1536M"), Ok(1536 << 20));
        assert_eq!(parse_size("4096"), Ok(4096));
        assert!(parse_size("0").is_err());
        assert!(parse_size("G").is_err());
        assert!(parse_size("-1G").is_err());
        assert!(parse_size("99999999999T").is_err());
        assert_eq!(default_budget(64 << 30), (64 << 30) - (64 << 30) / 10);
        assert_eq!(default_budget(8 << 30), 6 << 30);
        assert_eq!(default_budget(1 << 30), 1 << 30);
        // A 25 GiB harness fits the default on a 32 GiB host.
        assert!(default_budget(32 << 30) > 25 << 30);
    }
}
