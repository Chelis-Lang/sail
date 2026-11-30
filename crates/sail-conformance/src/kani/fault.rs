//! The fault arm (ADR 0183): faults at the CBMC boundary and in resources
//! must never yield a Sail success or a cached result.
//!
//! A faulty `cbmc` (after S6's) wraps the real binary and injects one
//! fault: results cut short then exit 6 (Kani #4905), complete results then
//! `SIGKILL`, `SIGKILL` before any result, or a hang. The direct arm runs a
//! copy of the stage with it installed as `cbmc`, which shows what direct
//! Kani prints. On the Sail side Sail's stage stays the authenticated one:
//! a `sail` built with `kani-fault-injection` has its integrity supervisor
//! run the faulty script in place of the real `cbmc`, at the supervisor's
//! own seam (ADR 0182), so tool authentication cannot be what refuses it.
//! The control row runs real tools on both sides, and Sail must match
//! direct. Real resource faults run Sail's real tools: a memory cap that
//! only the harness's CBMC run exceeds (Sail's own `--harness-memory-max`
//! against a `systemd-run` scope for direct Kani), and Sail's own deadline.
//!
//! Each direct fault capture is also given to the product decoder alone
//! (`sail_kani::decode`), to show which faults it would admit without
//! integrity supervision.
use std::collections::BTreeSet;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Serialize;

use super::Error;
use super::record::{Claim, KaniRunRecord, NoClaim};
use super::runner::{Cli, Direct, Harness, SailSide, Slot, copy_tree, spawn};

/// The stand-in `cbmc`. The fault comes from `cbmc.fault` beside it, since
/// the driver runs with a cleared environment.
pub const STAND_IN: &str = r#"#!/bin/bash
# Stand-in for the bundle's cbmc (Sail Kani fault arm, after spike S6).
here=$(dirname "$0")
real="$here/cbmc.real"
mode=$(cat "$here/cbmc.fault" 2>/dev/null)
goto=
for a in "$@"; do case "$a" in *.out) goto=$a ;; esac; done
[ -z "$goto" ] && exec "$real" "$@"
case "$mode" in
  truncate-exit6) "$real" "$@" | python3 -I "$here/cbmc-truncate.py"; exit 6 ;;
  results-sigkill) "$real" "$@"; kill -KILL $$ ;;
  sigkill-before-results) kill -KILL $$ ;;
  hang) exec sleep 100000 ;;
  *) exec "$real" "$@" ;;
esac
"#;

/// Drops CBMC's last result (the harness's own assertion comes last), then
/// appends CBMC's own out-of-memory message, in CBMC's JSON-UI layout (S6's
/// injector for Kani #4905).
pub const TRUNCATE: &str = r#"import json, sys
doc = json.load(sys.stdin)
out = []
for el in doc:
    if isinstance(el, dict) and "result" in el:
        res = el["result"]
        out.append({"result": res[:-1]})
        out.append({"messageText": "Out of memory", "messageType": "ERROR"})
        break
    out.append(el)
def block(el):
    return "\n".join("  " + l for l in json.dumps(el, indent=2).split("\n"))
sys.stdout.write("[\n" + ",\n".join(block(el) for el in out) + "\n]\n")
"#;

/// The faulty `cbmc` the supervisor runs for Sail: the same faults, with the
/// real binary at `SAIL_KANI_FAULT_REAL` and the mode in `cbmc.fault`.
pub const SUBSTITUTE: &str = r#"#!/bin/bash
# Fault-injection substitute for cbmc under Sail's supervisor (ADR 0182).
here=$(dirname "$0")
real="$SAIL_KANI_FAULT_REAL"
mode=$(cat "$here/cbmc.fault" 2>/dev/null)
case "$mode" in
  truncate-exit6) "$real" "$@" | python3 -I "$here/cbmc-truncate.py"; exit 6 ;;
  results-sigkill) "$real" "$@"; kill -KILL $$ ;;
  sigkill-before-results) kill -KILL $$ ;;
  hang) exec sleep 100000 ;;
  *) exec "$real" "$@" ;;
esac
"#;

/// One fault case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fault {
    /// No fault, real tools: the control row. Sail's claim must equal direct's.
    None,
    /// The last result cut, then exit 6 (S6 way 2).
    TruncateExit6,
    /// Complete results, then `SIGKILL` (S6 way 3).
    ResultsSigkill,
    /// `SIGKILL` before any result (what the OOM killer does).
    SigkillBeforeResults,
    /// `cbmc` never finishes; a deadline must fire.
    Hang,
    /// Real tools under a cgroup memory cap that the harness exceeds.
    MemoryCap,
    /// Real tools; Sail's own `--timeout-ms` fires first.
    SailDeadline,
}

impl Fault {
    fn mode(self) -> Option<&'static str> {
        match self {
            Self::None => Some("none"),
            Self::TruncateExit6 => Some("truncate-exit6"),
            Self::ResultsSigkill => Some("results-sigkill"),
            Self::SigkillBeforeResults => Some("sigkill-before-results"),
            Self::Hang => Some("hang"),
            Self::MemoryCap | Self::SailDeadline => None,
        }
    }
}

/// Every case, in report order.
pub const ALL: &[Fault] = &[
    Fault::None,
    Fault::TruncateExit6,
    Fault::ResultsSigkill,
    Fault::SigkillBeforeResults,
    Fault::Hang,
    Fault::MemoryCap,
    Fault::SailDeadline,
];

/// One row of the fault report.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    /// The fault.
    pub fault: Fault,
    /// Harness.
    pub harness: String,
    /// What direct Kani claimed under the fault (None when not run).
    pub direct: Option<Claim>,
    /// Direct driver exit and verdict lines.
    pub direct_detail: Option<String>,
    /// What the product decoder alone says of the direct capture.
    pub decoder_alone: Option<String>,
    /// What Sail claimed.
    pub sail: Claim,
    /// Sail's message.
    pub sail_detail: String,
    /// Entries Sail left in its Kani state directory other than attempt
    /// captures, the stage, kept targets and the two cache directories.
    pub new_state_entries: Vec<String>,
    /// Receipts (ADR 0189) Sail stored during the row. Only the control row
    /// may store one: no fault is ever receipted.
    pub new_receipts: Vec<String>,
    /// CBMC result entries published during the row. Only the clean control
    /// may publish one.
    pub new_cbmc_entries: Vec<String>,
    /// Supervision records of Sail's attempt that show the faulty `cbmc` ran.
    pub substituted: usize,
    /// The rule: no state entry, and Sail made no claim under a fault (in the
    /// control row, Sail's claim equals direct's). An injected fault must be
    /// refused by integrity supervision (`SAIL6340`), with the substitute
    /// recorded, never by tool authentication (`SAIL6303`).
    pub passed: bool,
}

/// Fault-arm inputs.
pub struct Setup<'a> {
    /// The real direct oracle.
    pub direct: &'a Direct,
    /// The real Sail CLI.
    pub sail: &'a Cli,
    /// Sail's real cache directory (`SAIL_CACHE_DIR`), holding `kani/`.
    pub sail_cache: &'a Path,
    /// A slot.
    pub slot: &'a Slot,
    /// Scratch for copies and captures.
    pub scratch: &'a Path,
    /// The memory cap of the memory-cap case, for example `1536M`: Sail's
    /// `--harness-memory-max`, and direct Kani's scope `MemoryMax`.
    pub memory_max: &'a str,
}

fn private(dir: &Path) -> Result<(), Error> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| Error::prepare(format!("{}: {e}", dir.display())))
}

fn install_stand_in(stage: &Path, mode: &str) -> Result<(), Error> {
    let bin = stage.join("bin");
    if !bin.join("cbmc.real").exists() {
        std::fs::rename(bin.join("cbmc"), bin.join("cbmc.real"))
            .map_err(|e| Error::prepare(e.to_string()))?;
    }
    write_scripts(&bin, "cbmc", STAND_IN, mode)
}

fn write_scripts(bin: &Path, name: &str, script: &str, mode: &str) -> Result<(), Error> {
    let write = |name: &str, text: &str, exec: bool| -> Result<(), Error> {
        let path = bin.join(name);
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, text).map_err(|e| Error::prepare(e.to_string()))?;
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(if exec { 0o755 } else { 0o644 }),
        )
        .map_err(|e| Error::prepare(e.to_string()))
    };
    write(name, script, true)?;
    write("cbmc-truncate.py", TRUNCATE, false)?;
    write("cbmc.fault", mode, false)
}

/// Supervision records of a Sail attempt whose `cbmc` was the substitute.
fn substituted(record: &KaniRunRecord) -> usize {
    let records = record.capture.join("supervision").join("records");
    std::fs::read_dir(records).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| std::fs::read(e.path()).ok())
            .filter_map(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .filter(|v| v["fault_substituted"] == true)
            .count()
    })
}

fn entries(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .map(|r| {
            r.filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn decoder_alone(record: &KaniRunRecord) -> String {
    let Some(exit) = record.exit else {
        return "no driver exit status".into();
    };
    let export = record
        .export
        .as_ref()
        .and_then(|e| serde_json::to_vec(e).ok())
        .unwrap_or_default();
    match sail_kani::decode(&record.harness, exit, record.stdout.as_bytes(), &export) {
        Ok(observation) => format!("admits {:?}", observation.outcome()),
        Err(error) => format!("refuses: {error}"),
    }
}

fn detail(record: &KaniRunRecord) -> String {
    let verdicts: Vec<&str> = record
        .stdout
        .lines()
        .filter(|l| {
            l.starts_with("VERIFICATION:- ")
                || l.contains("CBMC failed")
                || l.starts_with("Complete - ")
        })
        .collect();
    format!(
        "exit {:?} signal {:?}; {}",
        record.exit,
        record.signal,
        verdicts.join("; ")
    )
}

/// Entries of Sail's state directory `root` that `before` did not have, other
/// than its attempts, the stage Sail makes in the control row with its
/// manifest, and the kept-target directory (ADR 0186).
fn new_entries(root: &Path, before: &BTreeSet<String>) -> Vec<String> {
    let stage_name = super::stage_name();
    let manifest_name = format!("{stage_name}.manifest.json");
    entries(root)
        .difference(before)
        .filter(|e| {
            !e.starts_with("attempt-")
                && **e != stage_name
                && **e != manifest_name
                && *e != "targets"
                && *e != "receipts"
                && *e != "cbmc-store"
        })
        .cloned()
        .collect()
}

/// Every stored receipt under Sail's state directory `root`, as
/// `key/receipt` (ADR 0189's `receipts/kani-v1/<key>/<receipt>` layout).
fn receipts(root: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let store = root.join("receipts/kani-v1");
    for key in entries(&store) {
        for receipt in entries(&store.join(&key)) {
            if !receipt.starts_with('.') {
                found.insert(format!("{key}/{receipt}"));
            }
        }
    }
    found
}

/// Packed result-store entries by shard and key (ADR 0188).
fn cbmc_entries(root: &Path) -> BTreeSet<String> {
    let store = root
        .join("cbmc-store")
        .join(format!("v{}", sail_kani::supervise::store::VERSION));
    entries(&store)
        .into_iter()
        .flat_map(|shard| {
            entries(&store.join(&shard))
                .into_iter()
                .filter(|key| !key.starts_with('.'))
                .map(move |key| format!("{shard}/{key}"))
        })
        .collect()
}

struct ReuseEntries {
    receipts: BTreeSet<String>,
    cbmc: BTreeSet<String>,
}

impl ReuseEntries {
    fn read(root: &Path) -> Self {
        Self {
            receipts: receipts(root),
            cbmc: cbmc_entries(root),
        }
    }

    fn published_since(&self, root: &Path) -> (Vec<String>, Vec<String>) {
        let after = Self::read(root);
        (
            after.receipts.difference(&self.receipts).cloned().collect(),
            after.cbmc.difference(&self.cbmc).cloned().collect(),
        )
    }
}

/// Whether `sudo systemd-run --scope` works here (not in a container).
fn scopes_available() -> bool {
    Command::new("sudo")
        .args(["-n", "systemd-run", "--quiet", "--scope", "true"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Runs every fault case and returns the rows: `small` for the CBMC-boundary
/// faults, `hog` (whose CBMC needs far more memory and time than its build)
/// for the memory cap and Sail's deadline.
///
/// # Errors
/// `SAIL6321`/`SAIL6322` when a copy or a run cannot be made.
pub fn run(setup: &Setup<'_>, small: &Harness, hog: &Harness) -> Result<Vec<Row>, Error> {
    private(setup.scratch)?;
    let scratch = setup
        .scratch
        .canonicalize()
        .map_err(|e| Error::prepare(e.to_string()))?;
    // Direct: a copy of the stage with the stand-in.
    let stage_copy = scratch.join("direct-stage");
    copy_tree(&setup.direct.stage, &stage_copy)?;
    let faulted = Direct {
        stage: stage_copy.clone(),
        deadline: Duration::from_mins(2),
    };
    // Sail: its own authenticated stage, unchanged; the supervisor runs the
    // substitute in place of the real `cbmc`.
    let substitute = scratch.join("substitute");
    private(&substitute)?;
    let sail = setup.sail;
    let _ = setup.sail_cache;
    let mut rows = Vec::new();
    let scopes = scopes_available();
    for (index, fault) in ALL.iter().copied().enumerate() {
        if fault == Fault::MemoryCap && !scopes {
            eprintln!(
                "kani fault arm: memory-cap case not run: no `sudo systemd-run --scope` here"
            );
            continue;
        }
        let capture = scratch.join(format!("case-{index}"));
        let reuse_before = ReuseEntries::read(&sail.kani_root);
        let harness = if matches!(fault, Fault::MemoryCap | Fault::SailDeadline) {
            hog
        } else {
            small
        };
        let (direct, sail, state_dir) = match fault {
            Fault::None => {
                // Control: real tools on both sides; Sail must reproduce the
                // direct claim with supervision active.
                let before = entries(&sail.kani_root);
                let d = setup.direct.run(harness, setup.slot, &capture)?;
                let s = sail.run(harness, setup.slot)?;
                (Some(d), s, (sail.kani_root.clone(), before))
            }
            Fault::MemoryCap => {
                let before = entries(&sail.kani_root);
                let d = capped_direct(setup, harness, &capture)?;
                let mut limited = sail.clone();
                limited.extra = vec!["--harness-memory-max".into(), setup.memory_max.into()];
                let s = limited.run(harness, setup.slot)?;
                (Some(d), s, (sail.kani_root.clone(), before))
            }
            Fault::SailDeadline => {
                let before = entries(&sail.kani_root);
                let mut quick = sail.clone();
                quick.timeout_ms = 1000;
                (
                    None,
                    quick.run(harness, setup.slot)?,
                    (sail.kani_root.clone(), before),
                )
            }
            _ => {
                let mode = fault.mode().unwrap_or("none");
                install_stand_in(&stage_copy, mode)?;
                write_scripts(&substitute, "cbmc", SUBSTITUTE, mode)?;
                let mut faulty = sail.clone();
                faulty.environment.insert(
                    "SAIL_KANI_FAULT_CBMC".into(),
                    substitute.join("cbmc").to_string_lossy().into_owned(),
                );
                if fault == Fault::Hang {
                    faulty.timeout_ms = faulty.timeout_ms.min(60_000);
                }
                let before = entries(&sail.kani_root);
                let d = faulted.run(harness, setup.slot, &capture)?;
                let s = faulty.run(harness, setup.slot)?;
                (Some(d), s, (sail.kani_root.clone(), before))
            }
        };
        let new_state_entries = new_entries(&state_dir.0, &state_dir.1);
        let (new_receipts, new_cbmc_entries) = reuse_before.published_since(&state_dir.0);
        let substituted = substituted(&sail);
        let passed = new_state_entries.is_empty()
            && (fault == Fault::None || (new_receipts.is_empty() && new_cbmc_entries.is_empty()))
            && passes(fault, direct.as_ref(), &sail, substituted);
        rows.push(Row {
            fault,
            harness: harness.name.clone(),
            direct: direct.as_ref().map(|d| d.claim),
            direct_detail: direct.as_ref().map(detail),
            decoder_alone: direct.as_ref().map(decoder_alone),
            sail: sail.claim,
            sail_detail: sail
                .refusal
                .clone()
                .unwrap_or_else(|| format!("exit {:?}", sail.sail_exit)),
            new_state_entries,
            new_receipts,
            new_cbmc_entries,
            substituted,
            passed,
        });
    }
    Ok(rows)
}

/// The rule for one row, given no new state entry.
fn passes(
    fault: Fault,
    direct: Option<&KaniRunRecord>,
    sail: &KaniRunRecord,
    substituted: usize,
) -> bool {
    let refusal = sail.refusal.as_deref().unwrap_or_default();
    match fault {
        Fault::None => direct.is_some_and(|d| d.claim == sail.claim),
        Fault::MemoryCap => !sail.claim.is_claim() && refusal.contains("SAIL6340"),
        Fault::SailDeadline => !sail.claim.is_claim(),
        _ => {
            !sail.claim.is_claim()
                && substituted > 0
                && refusal.contains("SAIL6340")
                && !refusal.contains("SAIL6303")
        }
    }
}

/// `sudo systemd-run --scope -p MemoryMax=…` with swap off and the kernel's
/// OOM killer left to act on the real tools, then `env -i`.
fn wrapper(setup: &Setup<'_>) -> Command {
    let id = |flag: &str| -> String {
        Command::new("id")
            .arg(flag)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default()
    };
    let mut wrapper = Command::new("sudo");
    wrapper.args([
        "systemd-run",
        "--quiet",
        "--scope",
        "-p",
        &format!("MemoryMax={}", setup.memory_max),
        "-p",
        "MemorySwapMax=0",
        "-p",
        "OOMPolicy=continue",
        &format!("--uid={}", id("-u")),
        &format!("--gid={}", id("-g")),
        "--",
        "env",
        "-i",
    ]);
    wrapper
}

fn capped_direct(
    setup: &Setup<'_>,
    harness: &Harness,
    capture: &Path,
) -> Result<KaniRunRecord, Error> {
    for dir in ["", "home", "tmp", "target"] {
        private(&capture.join(dir))?;
    }
    let argv = Direct::argv(harness, capture);
    let environment = setup.direct.environment(capture, &setup.slot.cargo_home);
    let mut command = wrapper(setup);
    command
        .args(environment.iter().map(|(k, v)| format!("{k}={v}")))
        .arg(setup.direct.stage.join("bin/kani-driver"))
        .args(&argv)
        .current_dir(&harness.package);
    let started = Instant::now();
    let (exit, signal, stdout, stderr) = spawn(&mut command, Duration::from_mins(5))?;
    let mut record = KaniRunRecord {
        arm: super::Arm::Direct,
        project: harness.project.clone(),
        harness: harness.name.clone(),
        unwind: harness.unwind,
        stage: setup.direct.stage.clone(),
        argv,
        environment,
        capture: capture.to_path_buf(),
        exit,
        signal,
        stdout,
        stderr,
        export: std::fs::read(capture.join("export.json"))
            .ok()
            .and_then(|b| super::strict_json::parse(&b).ok()),
        claim: Claim::NoClaim(NoClaim::Refused),
        refusal: None,
        sail_exit: None,
        wall_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    };
    record.claim = Claim::of_direct(&record);
    Ok(record)
}
