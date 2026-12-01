//! Linux byte fixtures for Kani supervision documents (ADR 0196).
//!
//! The fixtures were serialized at `cd27d8593`, before macOS supervision. A
//! macOS change may add variants and optional fields, but it must not change
//! a byte of what Linux writes or keys: evidence records, the run state,
//! store headers and store keys, the run configuration and verdicts. Each
//! fixture is parsed and serialized again, and the values Linux builds are
//! serialized and compared, so neither direction may drift.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::ffi::OsString;

use sail_kani::supervise::store::{self, Header, Settings};
use sail_kani::supervise::verdict::Verdict;
use sail_kani::supervise::{
    Cgroup, Config, Memory, Output, Prior, Record, SolverChoice, SolverPolicy, StoreOutcome,
    StoreUse,
};

fn output() -> Output {
    Output {
        bytes: 4_096,
        sha256: "a".repeat(64),
        forwarded: true,
        ended: true,
        parsed: true,
        complete: true,
        cprover_status: Some("failure".into()),
        results: Some(10),
        statuses: BTreeMap::from([("FAILURE".into(), 1), ("SUCCESS".into(), 9)]),
        checks_sha256: Some("c".repeat(64)),
        shown: Some(7),
        errors: Vec::new(),
        problems: Vec::new(),
    }
}

/// A clean delegated `cbmc` record with every Linux field set.
fn cgroup_record() -> Record {
    Record {
        kind: "sail-kani-supervision-record".into(),
        version: 1,
        tool: "cbmc".into(),
        pid: 4_242,
        // Never set on Linux: absent from every Linux record.
        process_group: None,
        argv: vec!["--json-ui".into(), "/t/harness.out".into()],
        argv_sha256: "b".repeat(64),
        goto_file: "/t/harness.out".into(),
        goto_sha256: Some("d".repeat(64)),
        supervised: true,
        unsupervised: Vec::new(),
        memory: Some(Memory::Cgroup),
        admission_wait_ms: 12,
        reservation_bytes: 1 << 30,
        started_unix_ms: 1_700_000_000_000,
        ended_unix_ms: Some(1_700_000_004_000),
        measured_cbmc_ms: Some(3_900),
        exit_code: Some(10),
        signal: None,
        oom_events: Some(0),
        oom_kill_events: Some(0),
        memory_peak_bytes: Some(734_003_200),
        leftover_processes: Some(0),
        deadline_fired: false,
        output: Some(output()),
        fault_substituted: false,
        store: Some(StoreUse {
            key: Some("e".repeat(64)),
            outcome: StoreOutcome::Stored,
            reason: None,
            stored_unix_ms: None,
            stored_cbmc_ms: None,
        }),
        solver_choice: Some(SolverChoice {
            name: "kissat".into(),
            identity: format!("external-unique:kissat:{}", "f".repeat(64)),
            measurement_key: "1".repeat(64),
            baseline_key: "2".repeat(64),
            checks_sha256: "c".repeat(64),
        }),
        finished: true,
        harness_timeout_reached: false,
    }
}

/// An undelegated `goto-instrument` record and a delegated one in the
/// driver's leaf: the other Linux memory modes, with unset optional fields.
fn other_records() -> Vec<Record> {
    let plain = Record {
        kind: "sail-kani-supervision-record".into(),
        version: 1,
        tool: "goto-instrument".into(),
        pid: 77,
        argv: vec!["/t/harness.out".into()],
        goto_file: "/t/harness.out".into(),
        supervised: true,
        memory: Some(Memory::Unavailable),
        started_unix_ms: 1_700_000_000_000,
        ended_unix_ms: Some(1_700_000_000_050),
        exit_code: Some(0),
        memory_peak_bytes: Some(10 << 20),
        leftover_processes: Some(0),
        finished: true,
        ..Record::default()
    };
    let shared = Record {
        memory: Some(Memory::DriverLeaf),
        memory_peak_bytes: None,
        ..plain.clone()
    };
    let unsupervised = Record {
        tool: "cbmc".into(),
        supervised: false,
        unsupervised: vec!["cannot adopt descendants: leftovers unobserved".into()],
        memory: Some(Memory::Unavailable),
        exit_code: None,
        signal: Some(9),
        leftover_processes: None,
        deadline_fired: true,
        store: Some(StoreUse {
            key: None,
            outcome: StoreOutcome::Off,
            reason: Some("memory delegation unavailable".into()),
            stored_unix_ms: None,
            stored_cbmc_ms: None,
        }),
        ..plain.clone()
    };
    vec![plain, shared, unsupervised]
}

fn states() -> Vec<Cgroup> {
    vec![
        Cgroup::Delegated {
            root: "/sys/fs/cgroup/user.slice/run-u7.scope".into(),
        },
        Cgroup::Unavailable {
            reason: "systemd-run --user is not available".into(),
        },
    ]
}

fn settings() -> Settings {
    Settings {
        root: "/home/u/.cache/sail/kani/store".into(),
        namespace: "default".into(),
        tools: "3".repeat(64),
        max_bytes: 8 << 30,
        harness_timeout_ms: Some(60_000),
    }
}

fn header() -> Header {
    Header {
        kind: "sail-kani-cbmc-entry".into(),
        version: store::VERSION,
        key: "e".repeat(64),
        exit_code: 10,
        stdout_bytes: 4_096,
        stdout_sha256: "a".repeat(64),
        stderr_bytes: 0,
        stderr_sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        created_unix_ms: 1_700_000_004_000,
        cbmc_ms: 3_900,
        checks_sha256: Some("c".repeat(64)),
        peak_bytes: 734_003_200,
        memory: Memory::Cgroup,
    }
}

fn config() -> Config {
    Config {
        kind: "sail-kani-supervision-config".into(),
        version: 1,
        deadline_unix_ms: 1_700_000_900_000,
        harness_memory_max: 28 << 30,
        budget: 28 << 30,
        headroom_percent: 115,
        priors: BTreeMap::from([(
            "/t/harness.out".into(),
            Prior {
                peak_bytes: 734_003_200,
                cbmc_ms: 3_900,
                killed: false,
            },
        )]),
        fault_substitute: None,
        store: Some(settings()),
        solver_policy: Some(SolverPolicy::Select),
        capture_checks: false,
        harness_timeout_ms: Some(60_000),
    }
}

fn verdicts() -> Vec<Verdict> {
    vec![
        Verdict::Clean {
            peak_memory_bytes: Some(734_003_200),
            cbmc_ms: Some(3_900),
            memory: Memory::Cgroup,
            replayed: true,
            solver_choice: None,
        },
        Verdict::NoClaim {
            outcome: sail_api::bounded::Outcome::OutOfMemory,
            reasons: vec!["cbmc ran out of memory (oom 1, oom_kill 1)".into()],
        },
    ]
}

/// Store keys for fixed inputs, one per line.
fn keys() -> String {
    let args: Vec<OsString> = ["--json-ui", "--sat-solver", "cadical", "/t/harness.out"]
        .into_iter()
        .map(OsString::from)
        .collect();
    let mut text = String::new();
    for solver in [
        "builtin:default",
        &format!("external-unique:kissat:{}", "f".repeat(64)),
    ] {
        text.push_str(&store::key(&settings(), &args, &"d".repeat(64), solver));
        text.push('\n');
    }
    text
}

fn lines<T: serde::Serialize>(values: &[T]) -> Result<String, serde_json::Error> {
    let mut text = String::new();
    for value in values {
        text.push_str(&serde_json::to_string(value)?);
        text.push('\n');
    }
    Ok(text)
}

/// Each fixture line parses and serializes back to the same bytes.
fn round_trips<T: serde::Serialize + serde::de::DeserializeOwned>(
    fixture: &str,
) -> Result<(), serde_json::Error> {
    for line in fixture.lines() {
        let value: T = serde_json::from_str(line)?;
        assert_eq!(serde_json::to_string(&value)?, line);
    }
    Ok(())
}

#[test]
fn linux_records_are_byte_identical() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = include_str!("golden/linux/records.jsonl");
    let mut records = vec![cgroup_record()];
    records.extend(other_records());
    assert_eq!(lines(&records)?, fixture);
    round_trips::<Record>(fixture)?;
    Ok(())
}

#[test]
fn linux_run_states_are_byte_identical() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = include_str!("golden/linux/cgroup.jsonl");
    assert_eq!(lines(&states())?, fixture);
    round_trips::<Cgroup>(fixture)?;
    Ok(())
}

#[test]
fn linux_store_headers_and_keys_are_byte_identical() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = include_str!("golden/linux/store-header.jsonl");
    assert_eq!(lines(&[header()])?, fixture);
    round_trips::<Header>(fixture)?;
    assert_eq!(keys(), include_str!("golden/linux/store-keys.txt"));
    Ok(())
}

#[test]
fn linux_configs_are_byte_identical() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = include_str!("golden/linux/config.jsonl");
    assert_eq!(lines(&[config()])?, fixture);
    round_trips::<Config>(fixture)?;
    Ok(())
}

#[test]
fn linux_verdicts_are_byte_identical() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        lines(&verdicts())?,
        include_str!("golden/linux/verdicts.jsonl")
    );
    Ok(())
}
