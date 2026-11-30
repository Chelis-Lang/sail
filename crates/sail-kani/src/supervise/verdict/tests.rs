use super::*;
use crate::supervise::{Output, RECORD_KIND, write_cgroup};

fn directory(name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let root =
        std::env::temp_dir().join(format!("sail-kani-verdict-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(records(&root))?;
    write_cgroup(
        &root,
        &Cgroup::Delegated {
            root: "/sys/fs/cgroup/test.scope".into(),
        },
    )?;
    Ok(root)
}

const GOTO: &str = "/nonexistent/harness.out";

fn clean(tool: &str, pid: u32) -> Record {
    let output = (tool == "cbmc").then(|| Output {
        bytes: 100,
        sha256: "0".repeat(64),
        forwarded: true,
        ended: true,
        parsed: true,
        complete: true,
        cprover_status: Some("failure".into()),
        results: Some(10),
        statuses: BTreeMap::from([("SUCCESS".into(), 9), ("FAILURE".into(), 1)]),
        checks_sha256: None,
        shown: Some(7),
        errors: Vec::new(),
        problems: Vec::new(),
    });
    Record {
        kind: RECORD_KIND.into(),
        version: 1,
        tool: tool.into(),
        pid,
        goto_file: GOTO.into(),
        supervised: true,
        memory: Some(Memory::Cgroup),
        started_unix_ms: 1_000,
        ended_unix_ms: Some(5_000),
        exit_code: Some(if tool == "cbmc" { 10 } else { 0 }),
        oom_events: Some(0),
        oom_kill_events: Some(0),
        memory_peak_bytes: Some(1 << 30),
        leftover_processes: Some(0),
        output,
        finished: true,
        ..Record::default()
    }
}

fn judged(name: &str, records: &[Record]) -> Result<Verdict, Box<dyn std::error::Error>> {
    let root = directory(name)?;
    for record in records {
        std::fs::write(
            super::records(&root).join(format!("{}-{}.json", record.tool, record.pid)),
            serde_json::to_vec(record)?,
        )?;
    }
    let verdict = Supervision::load(&root).judge(Path::new(GOTO), Some(7));
    std::fs::remove_dir_all(root)?;
    Ok(verdict)
}

fn outcome(verdict: &Verdict) -> Option<Outcome> {
    match verdict {
        Verdict::Clean { .. } => None,
        Verdict::NoClaim { outcome, .. } => Some(*outcome),
    }
}

#[test]
fn clean_evidence_for_every_process_is_required() -> Result<(), Box<dyn std::error::Error>> {
    let verdict = judged("clean", &[clean("goto-instrument", 1), clean("cbmc", 2)])?;
    assert_eq!(
        verdict,
        Verdict::Clean {
            peak_memory_bytes: Some(1 << 30),
            cbmc_ms: Some(4_000),
            memory: Memory::Cgroup,
            replayed: false,
            solver_choice: None,
        }
    );
    assert!(verdict.message().is_none());
    // Kani's metadata names the symbol table; `cbmc` gets the linked binary.
    let root = directory("symtab")?;
    for record in [clean("goto-instrument", 1), clean("cbmc", 2)] {
        std::fs::write(
            records(&root).join(format!("{}-{}.json", record.tool, record.pid)),
            serde_json::to_vec(&record)?,
        )?;
    }
    let symtab = Path::new("/nonexistent/harness.symtab.out");
    assert!(Supervision::load(&root).judge(symtab, Some(7)).clean());
    std::fs::remove_dir_all(root)?;
    // No cbmc process, two, or none at all: never clean.
    assert_eq!(
        outcome(&judged("none", &[clean("goto-instrument", 1)])?),
        Some(Outcome::Stopped)
    );
    assert!(!judged("two", &[clean("cbmc", 1), clean("cbmc", 2)])?.clean());
    assert!(!judged("empty", &[])?.clean());
    Ok(())
}

#[test]
fn s6_false_success_paths_are_no_claim() -> Result<(), Box<dyn std::error::Error>> {
    // Way 2: results cut, CBMC's error appended, exit 6.
    let mut cut = clean("cbmc", 2);
    cut.exit_code = Some(6);
    if let Some(output) = cut.output.as_mut() {
        output.complete = false;
        output.cprover_status = None;
        output.problems = vec!["CBMC error: Out of memory".into()];
    }
    let verdict = judged("cut", &[cut])?;
    assert_eq!(outcome(&verdict), Some(Outcome::Crash));
    assert!(verdict.message().is_some_and(|m| m.contains("SAIL6340")));
    // Way 3: complete results, then SIGKILL.
    let mut killed = clean("cbmc", 2);
    killed.exit_code = None;
    killed.signal = Some(9);
    assert_eq!(outcome(&judged("killed", &[killed])?), Some(Outcome::Crash));
    // Memory: the leaf's OOM killer.
    let mut oom = clean("cbmc", 2);
    oom.exit_code = None;
    oom.signal = Some(9);
    oom.oom_kill_events = Some(1);
    assert_eq!(outcome(&judged("oom", &[oom])?), Some(Outcome::OutOfMemory));
    // Sail's deadline.
    let mut late = clean("cbmc", 2);
    late.deadline_fired = true;
    late.exit_code = None;
    late.signal = Some(9);
    assert_eq!(outcome(&judged("late", &[late])?), Some(Outcome::Timeout));
    // A goto-instrument abort, before any cbmc run (Kani #4966).
    let mut abort = clean("goto-instrument", 1);
    abort.exit_code = None;
    abort.signal = Some(9);
    assert_eq!(outcome(&judged("abort", &[abort])?), Some(Outcome::Crash));
    Ok(())
}

#[test]
fn incomplete_or_contradictory_evidence_is_no_claim() -> Result<(), Box<dyn std::error::Error>> {
    let mutate = |change: &dyn Fn(&mut Record)| {
        let mut record = clean("cbmc", 2);
        change(&mut record);
        judged("mutated", &[record])
    };
    for change in [
        &(|r: &mut Record| r.finished = false) as &dyn Fn(&mut Record),
        &|r| {
            r.supervised = false;
            r.unsupervised = vec!["setup".into()];
        },
        &|r| r.leftover_processes = Some(1),
        &|r| r.oom_events = None,
        &|r| r.exit_code = Some(0),
        &|r| r.output = None,
        &|r| {
            if let Some(output) = r.output.as_mut() {
                output.shown = Some(6);
            }
        },
        &|r| {
            if let Some(output) = r.output.as_mut() {
                output.forwarded = false;
                output.complete = false;
            }
        },
    ] {
        assert!(!mutate(change)?.clean());
    }
    // Without a delegated cgroup, process evidence alone is clean, and the
    // record says memory supervision was unavailable.
    let mut plain = clean("cbmc", 2);
    plain.memory = Some(Memory::Unavailable);
    plain.oom_events = None;
    plain.oom_kill_events = None;
    assert!(matches!(
        judged("plain", &[plain])?,
        Verdict::Clean {
            memory: Memory::Unavailable,
            ..
        }
    ));
    Ok(())
}

#[test]
fn missing_run_state_or_unreadable_records_refuse_every_harness()
-> Result<(), Box<dyn std::error::Error>> {
    let root = directory("state")?;
    std::fs::write(
        records(&root).join("cbmc-2.json"),
        serde_json::to_vec(&clean("cbmc", 2))?,
    )?;
    std::fs::write(records(&root).join("cbmc-3.json"), b"{")?;
    assert!(
        !Supervision::load(&root)
            .judge(Path::new(GOTO), Some(7))
            .clean()
    );
    std::fs::remove_file(records(&root).join("cbmc-3.json"))?;
    assert!(
        Supervision::load(&root)
            .judge(Path::new(GOTO), Some(7))
            .clean()
    );
    std::fs::remove_file(root.join(super::super::CGROUP))?;
    assert!(
        !Supervision::load(&root)
            .judge(Path::new(GOTO), Some(7))
            .clean()
    );
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn priors_record_peaks_and_the_limit_after_running_out() -> Result<(), Box<dyn std::error::Error>> {
    let root = directory("priors")?;
    let mut oom = clean("cbmc", 3);
    oom.goto_file = "/other.out".into();
    oom.oom_events = Some(1);
    oom.oom_kill_events = Some(1);
    oom.admission_wait_ms = 500;
    let mut pressed = clean("cbmc", 4);
    pressed.goto_file = "/pressed.out".into();
    pressed.oom_kill_events = Some(1);
    for record in [clean("cbmc", 2), oom, pressed, clean("goto-instrument", 1)] {
        std::fs::write(
            records(&root).join(format!("{}-{}.json", record.tool, record.pid)),
            serde_json::to_vec(&record)?,
        )?;
    }
    let priors = Supervision::load(&root).priors(24 << 30);
    assert_eq!(priors.len(), 3);
    assert_eq!(priors[GOTO].peak_bytes, 1 << 30);
    assert!(!priors[GOTO].killed);
    // Its own limit: it needs more than the limit.
    assert_eq!(priors["/other.out"].peak_bytes, 24 << 30);
    assert_eq!(priors["/other.out"].cbmc_ms, 3_500);
    // Killed under the run's budget: twice what it had reached.
    assert_eq!(priors["/pressed.out"].peak_bytes, 2 << 30);
    // A killed run's lower bound raises a kept peak and never lowers it.
    let mut kept = BTreeMap::from([(
        "/pressed.out".to_owned(),
        crate::supervise::Prior {
            peak_bytes: 5 << 30,
            cbmc_ms: 9_000,
            killed: false,
        },
    )]);
    crate::supervise::merge_priors(&mut kept, priors.clone());
    assert_eq!(kept["/pressed.out"].peak_bytes, 5 << 30);
    assert_eq!(kept["/pressed.out"].cbmc_ms, 9_000);
    crate::supervise::merge_priors(&mut kept, BTreeMap::from([(GOTO.to_owned(), priors[GOTO])]));
    assert_eq!(kept[GOTO].peak_bytes, 1 << 30);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

fn replayed(pid: u32) -> Record {
    let mut record = clean("cbmc", pid);
    record.store = Some(crate::supervise::StoreUse {
        key: Some("a".repeat(64)),
        outcome: crate::supervise::StoreOutcome::Replayed,
        reason: None,
        stored_unix_ms: Some(10),
        stored_cbmc_ms: Some(90_000),
    });
    record
}

#[test]
fn a_replayed_run_is_judged_by_the_same_rule_and_marked() -> Result<(), Box<dyn std::error::Error>>
{
    let verdict = judged("replayed", &[clean("goto-instrument", 1), replayed(2)])?;
    assert_eq!(
        verdict,
        Verdict::Clean {
            peak_memory_bytes: Some(1 << 30),
            cbmc_ms: Some(90_000),
            memory: Memory::Cgroup,
            replayed: true,
            solver_choice: None,
        }
    );
    assert!(verdict.replayed());
    // Replayed bytes that do not reconcile are no claim, as a real run's.
    let mut cut = replayed(2);
    if let Some(output) = cut.output.as_mut() {
        output.complete = false;
    }
    assert!(!judged("replayed-cut", &[cut])?.clean());
    let mut wrong = replayed(2);
    wrong.exit_code = Some(0);
    assert!(!judged("replayed-exit", &[wrong])?.clean());
    // A replay ran nothing, so it leaves the kept prior alone.
    let root = directory("replayed-priors")?;
    std::fs::write(
        records(&root).join("cbmc-2.json"),
        serde_json::to_vec(&replayed(2))?,
    )?;
    assert!(Supervision::load(&root).priors(1 << 40).is_empty());
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn a_replayed_result_carries_store_provenance() -> Result<(), Box<dyn std::error::Error>> {
    use sail_api::bounded::{Provenance, Subject, Tier};
    let parts = Parts {
        subject: Subject {
            backend: sail_api::bounded::Backend::Kani,
            kind: sail_api::bounded::SubjectKind::Harness,
            id: "h".into(),
            namespace: None,
        },
        outcome: Outcome::Success,
        tier: Some(Tier::Bounded),
        strength: Some(sail_api::bounded::Strength::Bounded),
        bounds: Vec::new(),
        sufficiency: Sufficiency::NotEstablished,
        assumptions: Vec::new(),
        modes: Vec::new(),
        checks: BTreeMap::new(),
        witness: None,
        tools: vec![sail_api::bounded::Tool {
            name: "cbmc".into(),
            version: None,
            sha256: None,
        }],
        integrity: Integrity::Reconciled,
        provenance: Provenance::Fresh,
        cost: sail_api::bounded::Cost::default(),
    };
    let evidence = Evidence::new(parts)?;
    let clean = |replayed| Verdict::Clean {
        peak_memory_bytes: Some(5),
        cbmc_ms: Some(1),
        memory: Memory::Cgroup,
        replayed,
        solver_choice: None,
    };
    assert_eq!(
        supervised(evidence.clone(), &clean(true))?.provenance,
        Provenance::StoreLocal
    );
    assert_eq!(
        supervised(evidence, &clean(false))?.provenance,
        Provenance::Fresh
    );
    Ok(())
}

fn selected(pid: u32, measured: &str, actual: Option<&str>) -> Record {
    let mut record = clean("cbmc", pid);
    record.solver_choice = Some(crate::supervise::SolverChoice {
        name: "minisat".into(),
        identity: "builtin:default".into(),
        measurement_key: "b".repeat(64),
        baseline_key: "c".repeat(64),
        checks_sha256: measured.into(),
    });
    if let Some(output) = record.output.as_mut() {
        output.checks_sha256 = actual.map(Into::into);
    }
    record
}

#[test]
fn a_selected_solver_whose_checks_differ_from_the_measurement_is_no_claim()
-> Result<(), Box<dyn std::error::Error>> {
    let measured = "d".repeat(64);
    // Agreement with the measured baseline: clean, carrying the choice.
    let agreeing = judged(
        "selected-agree",
        &[
            clean("goto-instrument", 1),
            selected(2, &measured, Some(&measured)),
        ],
    )?;
    assert!(agreeing.clean());
    assert!(agreeing.solver_choice().is_some());
    // A different per-check fingerprint, or none at all, is SAIL6381.
    for actual in [Some("e".repeat(64)), None] {
        let verdict = judged(
            "selected-differ",
            &[
                clean("goto-instrument", 1),
                selected(2, &measured, actual.as_deref()),
            ],
        )?;
        assert!(!verdict.clean());
        assert!(verdict.solver_choice().is_none());
        assert!(verdict.message().is_some_and(|m| m.contains("SAIL6381")));
    }
    Ok(())
}

/// A `goto-instrument` in the driver's leaf (no leaf, limit or events of its
/// own) is judged as before: the same clean verdict, and every failure it can
/// still show is no-claim. `cbmc` never may run without its own leaf.
#[test]
fn goto_instrument_in_the_driver_leaf_keeps_the_verdict() -> Result<(), Box<dyn std::error::Error>>
{
    let shared = || {
        let mut record = clean("goto-instrument", 1);
        record.memory = Some(Memory::DriverLeaf);
        record.oom_events = None;
        record.oom_kill_events = None;
        record.memory_peak_bytes = None;
        record
    };
    assert_eq!(
        judged("shared-clean", &[shared(), clean("cbmc", 2)])?,
        judged(
            "leaf-clean",
            &[clean("goto-instrument", 1), clean("cbmc", 2)]
        )?
    );
    let mut killed = shared();
    killed.exit_code = None;
    killed.signal = Some(9);
    assert_eq!(
        outcome(&judged("shared-killed", &[killed, clean("cbmc", 2)])?),
        Some(Outcome::Crash)
    );
    let mut late = shared();
    late.deadline_fired = true;
    late.exit_code = None;
    late.signal = Some(9);
    assert_eq!(
        outcome(&judged("shared-late", &[late, clean("cbmc", 2)])?),
        Some(Outcome::Timeout)
    );
    let mut left = shared();
    left.leftover_processes = Some(1);
    assert!(!judged("shared-left", &[left, clean("cbmc", 2)])?.clean());
    let mut unobserved = shared();
    unobserved.leftover_processes = None;
    assert!(!judged("shared-unobserved", &[unobserved, clean("cbmc", 2)])?.clean());
    let mut cbmc = clean("cbmc", 2);
    cbmc.memory = Some(Memory::DriverLeaf);
    let verdict = judged("cbmc-shared", &[shared(), cbmc])?;
    assert!(
        verdict
            .message()
            .is_some_and(|text| text.contains("cbmc ran without its own memory leaf")),
        "{verdict:?}"
    );
    Ok(())
}

/// An unfinished `cbmc` record, with or without the stand-in's timeout mark,
/// judged with or without the driver's timeout report.
fn interrupted(
    name: &str,
    marked: bool,
    driver_timeout: bool,
) -> Result<Verdict, Box<dyn std::error::Error>> {
    let root = directory(name)?;
    let mut cbmc = clean("cbmc", 2);
    cbmc.finished = false;
    cbmc.ended_unix_ms = None;
    cbmc.exit_code = None;
    cbmc.output = None;
    for record in [clean("goto-instrument", 1), cbmc] {
        let path = super::records(&root).join(format!("{}-{}.json", record.tool, record.pid));
        std::fs::write(&path, serde_json::to_vec(&record)?)?;
        if marked && record.tool == "cbmc" {
            std::fs::write(path.with_extension(super::super::HARNESS_TIMEOUT_MARK), b"")?;
        }
    }
    let verdict = Supervision::load(&root).judge_reported(Path::new(GOTO), None, driver_timeout);
    std::fs::remove_dir_all(root)?;
    Ok(verdict)
}

#[test]
fn kanis_harness_timeout_is_a_timeout_only_with_the_stand_ins_mark_and_the_drivers_report()
-> Result<(), Box<dyn std::error::Error>> {
    let timed_out = interrupted("kani-timeout", true, true)?;
    assert_eq!(outcome(&timed_out), Some(Outcome::Timeout), "{timed_out:?}");
    assert!(
        timed_out
            .message()
            .is_some_and(|message| message.contains("Kani's harness timeout was due")),
        "{timed_out:?}"
    );
    // Either piece alone leaves the unfinished record a crash.
    for (name, marked, reported) in [
        ("kani-timeout-unmarked", false, true),
        ("kani-timeout-unreported", true, false),
        ("kani-timeout-neither", false, false),
    ] {
        let verdict = interrupted(name, marked, reported)?;
        assert_eq!(
            outcome(&verdict),
            Some(Outcome::Crash),
            "{name}: {verdict:?}"
        );
        assert!(
            verdict
                .message()
                .is_some_and(|message| message.contains("has no final evidence")),
            "{name}: {verdict:?}"
        );
    }
    Ok(())
}

#[test]
fn the_timeout_mark_does_not_change_a_finished_record() -> Result<(), Box<dyn std::error::Error>> {
    let root = directory("kani-timeout-finished")?;
    for record in [clean("goto-instrument", 1), clean("cbmc", 2)] {
        let path = super::records(&root).join(format!("{}-{}.json", record.tool, record.pid));
        std::fs::write(&path, serde_json::to_vec(&record)?)?;
        std::fs::write(path.with_extension(super::super::HARNESS_TIMEOUT_MARK), b"")?;
    }
    let verdict = Supervision::load(&root).judge_reported(Path::new(GOTO), Some(7), true);
    std::fs::remove_dir_all(root)?;
    assert!(verdict.clean(), "{verdict:?}");
    Ok(())
}

/// Leftovers that were not observed are never clean, for either tool and on
/// every platform: success needs the count positively observed as zero.
#[test]
fn unobserved_leftovers_are_no_claim_on_every_platform() -> Result<(), Box<dyn std::error::Error>> {
    for tool in ["cbmc", "goto-instrument"] {
        let mut unobserved = clean(tool, 1);
        unobserved.leftover_processes = None;
        let mut records = vec![unobserved];
        if tool != "cbmc" {
            records.push(clean("cbmc", 2));
        }
        let verdict = judged(&format!("unobserved-{tool}"), &records)?;
        assert!(
            verdict.message().is_some_and(
                |text| text.contains(&format!("processes left by {tool} were not observed"))
            ),
            "{verdict:?}"
        );
    }
    Ok(())
}

/// `records` judged under a run state of `state`.
fn judged_under(
    name: &str,
    state: &Cgroup,
    records: &[Record],
) -> Result<Verdict, Box<dyn std::error::Error>> {
    let root = directory(name)?;
    write_cgroup(&root, state)?;
    for record in records {
        std::fs::write(
            super::records(&root).join(format!("{}-{}.json", record.tool, record.pid)),
            serde_json::to_vec(record)?,
        )?;
    }
    let verdict = Supervision::load(&root).judge(Path::new(GOTO), Some(7));
    std::fs::remove_dir_all(root)?;
    Ok(verdict)
}

fn sampled(tool: &str, pid: u32) -> Record {
    Record {
        memory: Some(Memory::Sampled),
        ..clean(tool, pid)
    }
}

const SAMPLED_RUN: Cgroup = Cgroup::Sampled {
    interval_ms: 200,
    limit: 2 << 30,
};

/// macOS sampled memory (ADR 0196): clean only with observed, zero events
/// under a sampled run, and every record of a sampled run sampled.
#[test]
fn sampled_memory_needs_observed_events_and_a_sampled_run() -> Result<(), Box<dyn std::error::Error>>
{
    let both = [sampled("goto-instrument", 1), sampled("cbmc", 2)];
    let verdict = judged_under("sampled-clean", &SAMPLED_RUN, &both)?;
    assert!(
        matches!(
            verdict,
            Verdict::Clean {
                memory: Memory::Sampled,
                ..
            }
        ),
        "{verdict:?}"
    );
    // The limit kill and a peak over the limit are out of memory.
    for change in [
        |r: &mut Record| r.oom_kill_events = Some(1),
        |r: &mut Record| r.oom_events = Some(1),
    ] {
        let mut cbmc = sampled("cbmc", 2);
        change(&mut cbmc);
        let verdict = judged_under("sampled-oom", &SAMPLED_RUN, &[cbmc])?;
        assert_eq!(outcome(&verdict), Some(Outcome::OutOfMemory), "{verdict:?}");
    }
    // Unobserved events, as after a failed footprint read, are no claim.
    for change in [
        |r: &mut Record| r.oom_events = None,
        |r: &mut Record| r.oom_kill_events = None,
    ] {
        let mut cbmc = sampled("cbmc", 2);
        change(&mut cbmc);
        let verdict = judged_under("sampled-unobserved", &SAMPLED_RUN, &[cbmc])?;
        assert!(!verdict.clean(), "{verdict:?}");
    }
    // Mixed modes are refused both ways.
    for (state, records) in [
        (SAMPLED_RUN, vec![clean("cbmc", 2)]),
        (
            SAMPLED_RUN,
            vec![sampled("cbmc", 2), clean("goto-instrument", 1)],
        ),
        (
            SAMPLED_RUN,
            vec![Record {
                memory: Some(Memory::Unavailable),
                ..sampled("cbmc", 2)
            }],
        ),
        (
            Cgroup::Delegated {
                root: "/sys/fs/cgroup/test.scope".into(),
            },
            vec![sampled("cbmc", 2)],
        ),
        (
            Cgroup::Unavailable {
                reason: "none".into(),
            },
            vec![sampled("cbmc", 2)],
        ),
    ] {
        let verdict = judged_under("sampled-mixed", &state, &records)?;
        assert!(!verdict.clean(), "{state:?} {records:?}: {verdict:?}");
    }
    Ok(())
}

#[test]
fn only_cgroup_and_sampled_memory_are_contained() {
    assert!(Memory::Cgroup.contained());
    assert!(Memory::Sampled.contained());
    assert!(!Memory::Unavailable.contained());
    assert!(!Memory::DriverLeaf.contained());
    // The store keeps exactly one mode per host.
    let host = if cfg!(target_os = "macos") {
        Memory::Sampled
    } else {
        Memory::Cgroup
    };
    assert_eq!(crate::supervise::CONTAINED, host);
}
