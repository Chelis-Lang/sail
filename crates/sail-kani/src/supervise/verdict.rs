//! The executor's side: a harness's result is reported only with clean
//! supervision evidence for every CBMC process it ran.
//!
//! Clean means: the evidence record is final and supervised; the exit status
//! was observed and is consistent with CBMC's own final status (`0` with
//! `success`, `10` with `failure`; `goto-instrument` exits `0`); no signal; no
//! out-of-memory event in the process's cgroup leaf; complete output; CBMC's
//! result count, less what Kani hides, equals the checks Kani reported; Sail's
//! deadline did not fire; nothing was left in the leaf afterwards. Anything
//! else is no-claim with its reasons: timeout, out of memory, crash, or
//! incomplete (stopped). See ADR 0182.
//!
//! A `cbmc` record that is not final is a crash, except when Kani's harness
//! timeout ended it: the driver reported a timeout for the harness and the
//! stand-in left its harness-timeout mark, its own evidence that it was still
//! running when the timeout was due. That is a timeout, as plain Kani reports.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sail_api::bounded::{Evidence, Integrity, Outcome, Parts, Provenance, Sufficiency};
use serde::Serialize;

use crate::discovery::instrumented;

use super::{Cgroup, Memory, Prior, Record, read_cgroup, read_json, records};

/// Every evidence record of one run.
#[derive(Debug)]
pub struct Supervision {
    directory: PathBuf,
    cgroup: Option<Cgroup>,
    records: Vec<Record>,
    unreadable: Vec<String>,
}

/// The supervision verdict for one harness.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    /// Every CBMC process of the harness has clean evidence.
    Clean {
        /// Peak memory of its `cbmc` process.
        peak_memory_bytes: Option<u64>,
        /// Wall time of its `cbmc` process, milliseconds.
        cbmc_ms: Option<u64>,
        /// How memory was supervised.
        memory: Memory,
        /// The `cbmc` run was replayed from the exact-bytes result store
        /// (ADR 0188): its peak and time are the stored run's.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replayed: bool,
        /// Authenticated actual solver when the opt-in policy chose one.
        #[serde(skip_serializing_if = "Option::is_none")]
        solver_choice: Option<super::SolverChoice>,
    },
    /// No claim can be made, for these reasons.
    NoClaim {
        /// Timeout, out of memory, crash or stopped (incomplete evidence).
        outcome: Outcome,
        /// What the evidence showed.
        reasons: Vec<String>,
    },
}

impl Verdict {
    /// Whether the harness's own result may be reported.
    #[must_use]
    pub fn clean(&self) -> bool {
        matches!(self, Self::Clean { .. })
    }

    /// The solver selected by the remembered-best policy, on clean completion.
    #[must_use]
    pub fn solver_choice(&self) -> Option<&super::SolverChoice> {
        match self {
            Self::Clean { solver_choice, .. } => solver_choice.as_ref(),
            Self::NoClaim { .. } => None,
        }
    }

    /// Whether the harness's clean `cbmc` run was replayed from the store.
    #[must_use]
    pub fn replayed(&self) -> bool {
        matches!(self, Self::Clean { replayed: true, .. })
    }

    /// `error[SAIL6340]` text for a no-claim verdict.
    #[must_use]
    pub fn message(&self) -> Option<String> {
        match self {
            Self::Clean { .. } => None,
            Self::NoClaim { outcome, reasons } => Some(format!(
                "SAIL6340: integrity supervision: no claim ({}): {}",
                outcome_text(*outcome),
                reasons.join("; ")
            )),
        }
    }
}

fn outcome_text(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Timeout => "timed out: Sail's deadline or Kani's harness timeout fired",
        Outcome::OutOfMemory => "out of memory",
        Outcome::Crash => "crash: a tool failed or was terminated by a signal",
        _ => "incomplete supervision evidence",
    }
}

#[derive(Default)]
struct Findings {
    timeout: bool,
    memory: bool,
    crash: bool,
    reasons: Vec<String>,
}

impl Findings {
    fn verdict(self, clean: Verdict) -> Verdict {
        if self.reasons.is_empty() {
            return clean;
        }
        let outcome = if self.timeout {
            Outcome::Timeout
        } else if self.memory {
            Outcome::OutOfMemory
        } else if self.crash {
            Outcome::Crash
        } else {
            Outcome::Stopped
        };
        Verdict::NoClaim {
            outcome,
            reasons: self.reasons,
        }
    }

    /// `driver_timeout`: the driver reported that the harness timed out.
    fn process(&mut self, record: &Record, driver_timeout: bool) {
        let tool = record.tool.as_str();
        if !record.finished {
            if tool == "cbmc" && driver_timeout && record.harness_timeout_reached {
                self.timeout = true;
                self.reasons.push(format!(
                    "{tool} process {} was still running when Kani's harness timeout was due, \
                     and the driver stopped it",
                    record.pid
                ));
            } else {
                self.reasons.push(format!(
                    "{tool} process {} has no final evidence",
                    record.pid
                ));
                self.crash = true;
            }
            return;
        }
        if !record.supervised {
            self.reasons.push(format!(
                "{tool} ran unsupervised: {}",
                record.unsupervised.join("; ")
            ));
        }
        if record.deadline_fired {
            self.timeout = true;
            self.reasons.push(format!("{tool} reached Sail's deadline"));
        }
        if record.oom_events.unwrap_or(0) > 0 || record.oom_kill_events.unwrap_or(0) > 0 {
            self.memory = true;
            self.reasons.push(format!(
                "{tool} ran out of memory (oom {}, oom_kill {})",
                record.oom_events.unwrap_or(0),
                record.oom_kill_events.unwrap_or(0)
            ));
        }
        if tool == "cbmc" && record.memory == Some(Memory::DriverLeaf) {
            self.reasons
                .push("cbmc ran without its own memory leaf".into());
        }
        if record.memory.is_some_and(Memory::contained)
            && (record.oom_events.is_none() || record.oom_kill_events.is_none())
        {
            self.reasons
                .push(format!("{tool} memory events were not observed"));
        }
        if let Some(signal) = record.signal {
            self.crash = true;
            self.reasons
                .push(format!("{tool} was terminated by signal {signal}"));
        }
        let allowed: &[i32] = if tool == "cbmc" { &[0, 10] } else { &[0] };
        match record.exit_code {
            Some(code) if allowed.contains(&code) => {}
            Some(code) => {
                self.crash = true;
                self.reasons
                    .push(format!("{tool} exited with status {code}"));
            }
            None if record.signal.is_none() => {
                self.reasons
                    .push(format!("{tool} exit status was not observed"));
            }
            None => {}
        }
        match record.leftover_processes {
            Some(0) => {}
            Some(count) => self.reasons.push(format!(
                "{count} processes were left behind by {tool} and killed"
            )),
            // Never clean without positive evidence, on any platform.
            None => self
                .reasons
                .push(format!("processes left by {tool} were not observed")),
        }
    }

    fn output(&mut self, record: &Record, shown: Option<usize>) {
        let Some(output) = &record.output else {
            self.reasons.push("cbmc output was not observed".into());
            return;
        };
        if !output.complete {
            self.reasons.push(format!(
                "cbmc output is incomplete: {}",
                if output.problems.is_empty() {
                    "not forwarded or not ended".to_owned()
                } else {
                    output.problems.join("; ")
                }
            ));
        }
        let consistent = matches!(
            (output.cprover_status.as_deref(), record.exit_code),
            (Some("success"), Some(0)) | (Some("failure"), Some(10))
        );
        if output.complete && !consistent {
            self.crash = true;
            self.reasons.push(format!(
                "cbmc status {:?} contradicts its exit {:?}",
                output.cprover_status, record.exit_code
            ));
        }
        if let Some(shown) = shown
            && output.shown != Some(shown as u64)
        {
            self.reasons.push(format!(
                "counts do not reconcile: cbmc {:?} results, {:?} shown by Kani's filter, Kani reported {shown}",
                output.results, output.shown
            ));
        }
    }
}

impl Supervision {
    /// Read every record of a run's supervision directory.
    #[must_use]
    pub fn load(directory: &Path) -> Self {
        let mut found = Vec::new();
        let mut unreadable = Vec::new();
        match std::fs::read_dir(records(directory)) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with('.') || !name.ends_with(".json") {
                        continue;
                    }
                    match read_json::<Record>(&path) {
                        Ok(mut record)
                            if record.kind == super::RECORD_KIND && record.version == 1 =>
                        {
                            record.harness_timeout_reached =
                                path.with_extension(super::HARNESS_TIMEOUT_MARK).exists();
                            found.push(record);
                        }
                        Ok(_) => unreadable.push(format!("{name}: unsupported record")),
                        Err(error) => unreadable.push(error),
                    }
                }
            }
            Err(error) => unreadable.push(format!("records: {error}")),
        }
        found.sort_by_key(|record| (record.started_unix_ms, record.pid));
        Self {
            directory: directory.to_path_buf(),
            cgroup: read_cgroup(directory),
            records: found,
            unreadable,
        }
    }

    /// The run's supervision directory.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The run's cgroup state.
    #[must_use]
    pub fn cgroup(&self) -> Option<&Cgroup> {
        self.cgroup.as_ref()
    }

    /// Every record, in start order.
    #[must_use]
    pub fn records(&self) -> &[Record] {
        &self.records
    }

    /// The unique supervised CBMC record for the harness, when available.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn cbmc_record(&self, goto_file: &Path) -> Option<&Record> {
        let goto = instrumented(goto_file);
        let goto = goto.canonicalize().unwrap_or(goto);
        let mut matches = self
            .records
            .iter()
            .filter(|record| record.tool == "cbmc" && Path::new(&record.goto_file) == goto);
        let record = matches.next()?;
        matches.next().is_none().then_some(record)
    }

    /// The verdict for the harness whose GOTO file is `goto_file`, given the
    /// number of checks Kani reported for it.
    #[must_use]
    pub fn judge(&self, goto_file: &Path, shown: Option<usize>) -> Verdict {
        self.judge_reported(goto_file, shown, false)
    }

    /// [`Self::judge`], given also whether the driver reported that the
    /// harness timed out. That report alone never makes a timeout: the
    /// stand-in's own mark must show it was running when the timeout was due.
    #[must_use]
    pub fn judge_reported(
        &self,
        goto_file: &Path,
        shown: Option<usize>,
        driver_timeout: bool,
    ) -> Verdict {
        let goto = instrumented(goto_file);
        let goto = goto.canonicalize().unwrap_or(goto);
        let goto = goto.to_string_lossy();
        let mut findings = Findings::default();
        match &self.cgroup {
            None => findings
                .reasons
                .push("the run's cgroup state was not recorded".into()),
            Some(
                Cgroup::Delegated { .. } | Cgroup::Unavailable { .. } | Cgroup::Sampled { .. },
            ) => {}
        }
        for problem in &self.unreadable {
            findings
                .reasons
                .push(format!("unreadable evidence record: {problem}"));
        }
        let mine: Vec<&Record> = self
            .records
            .iter()
            .filter(|record| record.goto_file == goto)
            .collect();
        let cbmc: Vec<&&Record> = mine.iter().filter(|record| record.tool == "cbmc").collect();
        let sampled_run = matches!(self.cgroup, Some(Cgroup::Sampled { .. }));
        for record in &mine {
            findings.process(record, driver_timeout);
            // Sampled memory is evidence only under a sampled run, and a
            // sampled run's evidence is only sampled memory (ADR 0196).
            let sampled = record.memory == Some(Memory::Sampled);
            if record.finished && sampled != sampled_run {
                findings.reasons.push(format!(
                    "{} memory supervision {:?} does not match the run's",
                    record.tool, record.memory
                ));
            }
        }
        let [cbmc] = cbmc.as_slice() else {
            findings.reasons.push(format!(
                "{} supervised cbmc processes for this harness instead of one",
                cbmc.len()
            ));
            // Reasons are not empty, so this is always a no-claim verdict.
            return findings.verdict(Verdict::NoClaim {
                outcome: Outcome::Stopped,
                reasons: Vec::new(),
            });
        };
        if cbmc.finished {
            findings.output(cbmc, shown);
            if !super::selection::checks_agree(cbmc) {
                findings
                    .reasons
                    .push("SAIL6381: actual CBMC checks differ from the prior measurement".into());
            }
        }
        let memory = cbmc.memory.unwrap_or(Memory::Unavailable);
        let replayed = cbmc.replayed();
        let cbmc_ms = if replayed {
            cbmc.store.as_ref().and_then(|store| store.stored_cbmc_ms)
        } else {
            cbmc.ended_unix_ms.map(|end| {
                end.saturating_sub(cbmc.started_unix_ms)
                    .saturating_sub(cbmc.admission_wait_ms)
            })
        };
        findings.verdict(Verdict::Clean {
            peak_memory_bytes: cbmc.memory_peak_bytes,
            cbmc_ms,
            memory,
            replayed,
            solver_choice: cbmc.solver_choice.clone(),
        })
    }

    /// Priors for the next run: each finished `cbmc` process's peak memory
    /// (its limit when it ran out) and wall time, by GOTO path.
    #[must_use]
    pub fn priors(&self, harness_memory_max: u64) -> BTreeMap<String, Prior> {
        let mut priors = BTreeMap::new();
        for record in &self.records {
            // A replay ran nothing, so the kept prior stands.
            if record.tool != "cbmc" || !record.finished || record.replayed() {
                continue;
            }
            // Its own limit (`oom` in its leaf) means it needs more than the
            // limit; a kill under the run's budget only bounds it below.
            let own_limit = record.oom_events.unwrap_or(0) > 0;
            let pressed = record.oom_kill_events.unwrap_or(0) > 0;
            // Any other early end (a signal, the deadline) bounds it below too.
            let killed = own_limit
                || pressed
                || record.signal.is_some()
                || record.deadline_fired
                || record.exit_code.is_none();
            let observed = record.memory_peak_bytes.unwrap_or(0);
            let peak = if own_limit {
                harness_memory_max
            } else if pressed {
                observed.saturating_mul(2).min(harness_memory_max)
            } else {
                observed
            };
            let Some(end) = record.ended_unix_ms else {
                continue;
            };
            priors.insert(
                record.goto_file.clone(),
                Prior {
                    peak_bytes: peak,
                    cbmc_ms: end
                        .saturating_sub(record.started_unix_ms)
                        .saturating_sub(record.admission_wait_ms),
                    killed,
                },
            );
        }
        priors
    }
}

/// The GOTO binary Kani instruments and passes to `cbmc` for a harness whose
/// codegen metadata names its symbol table, `<stem>.symtab.out`: the driver
/// links that table into `<stem>.out` first.
/// The bounded-evidence record of one batch harness under supervision: an
/// admitted result with clean evidence is marked supervised, with its peak
/// memory; a no-claim verdict replaces any result with its own outcome.
///
/// # Errors
/// `SAIL6301` if the record is inconsistent, which admission rules out.
pub fn evidence(
    harness: &crate::Harness,
    attributes: Option<&crate::discovery::Attributes>,
    verdict: &Verdict,
    unwind: &crate::UnwindSettings,
) -> Result<Evidence, crate::Error> {
    supervised(harness.bounded_evidence(attributes, unwind)?, verdict)
}

/// `evidence` under `verdict`: a completed result with clean supervision is
/// marked supervised, with its peak memory; a no-claim verdict replaces any
/// result with its own outcome.
///
/// # Errors
/// `SAIL6301` if the record is inconsistent, which admission rules out.
pub fn supervised(evidence: Evidence, verdict: &Verdict) -> Result<Evidence, crate::Error> {
    let mut parts = Parts::from(evidence);
    match verdict {
        Verdict::Clean {
            peak_memory_bytes,
            replayed,
            solver_choice,
            ..
        } => {
            if parts.outcome.completed() {
                parts.integrity = Integrity::Supervised;
                if *replayed {
                    parts.provenance = Provenance::StoreLocal;
                }
            }
            parts.cost.peak_memory_bytes = *peak_memory_bytes;
            if let Some(choice) = solver_choice
                && let Some(tool) = parts.tools.iter_mut().find(|tool| tool.name == choice.name)
            {
                let binary = if choice.name == "kissat" {
                    "bin/kissat"
                } else {
                    "bin/cbmc"
                };
                tool.sha256 = crate::tools::bundle_file_sha256(binary);
            }
        }
        Verdict::NoClaim { outcome, .. } => {
            parts.outcome = *outcome;
            parts.tier = None;
            parts.strength = None;
            parts.bounds.clear();
            parts.sufficiency = Sufficiency::NotEstablished;
            parts.checks.clear();
            parts.witness = None;
            parts.integrity = Integrity::NotEstablished;
        }
    }
    Evidence::new(parts).map_err(crate::refuse)
}

#[cfg(test)]
mod tests;
