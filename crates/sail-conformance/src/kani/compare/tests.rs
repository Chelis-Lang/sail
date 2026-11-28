//! The comparator admits only named, witnessed variation.
use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Value, json};

use super::{KaniVerdict, classify, compare, witness};
use crate::kani::record::{Arm, Claim, KaniRunRecord, NoClaim};

fn export(run: &str, millis: u64, description: &str, status: &str) -> Value {
    json!({
        "metadata": {"version": "1.0", "timestamp": format!("2026-11-28T10:00:0{millis}.1Z")},
        "project": {"output_dir": format!("/r/{run}/target/kani/out")},
        "harness_metadata": [{"pretty_name": "h", "goto_file": format!("/r/{run}/target/kani/out/h.symtab.out")}],
        "cbmc": [{"harness_id": "h", "configuration": {"solver": "cadical", "object_bits": 16},
                  "cbmc_stats": {"runtime_symex_s": 0.01 * f64::from(u32::try_from(millis).unwrap_or(0)), "vccs_generated": 4}}],
        "verification_results": {"summary": {"duration_ms": millis, "status": "completed"},
            "results": [{"harness_id": "h", "status": "Success", "duration_ms": millis, "checks": [
                {"id": 1, "function": "f", "category": "assertion", "status": status,
                 "description": "assertion failed: x", "location": {"file": "src/lib.rs", "line": "3", "column": "5"}},
                {"id": 2, "function": "g", "category": "sanity_check", "status": "Success",
                 "description": description, "location": {"file": "src/lib.rs", "line": "9", "column": "1"}}]}]}
    })
}

fn stdout(run: &str, secs: &str, description: &str) -> String {
    format!(
        "Kani Rust Verifier 0.68.0 (cargo plugin)\nReading GOTO program from file /r/{run}/target/kani/out/h.out\nRuntime Symex: {secs}s\nCheck 1: f.assertion.1\n\t - Status: SUCCESS\nCheck 2: g.sanity_check.1\n\t - Description: \"{description}\"\nVERIFICATION:- SUCCESSFUL\nVerification Time: {secs}s\n"
    )
}

const VTABLE: &str = "Correct CBMC vtable size for Ty { id: 41, kind: X } (DefId { id: 7 })";

fn record(arm: Arm, run: &str, millis: u64, vtable_id: u32) -> KaniRunRecord {
    let description = VTABLE.replace("41", &vtable_id.to_string());
    let mut r = KaniRunRecord {
        arm,
        project: "p".into(),
        harness: "h".into(),
        unwind: Some(2),
        stage: PathBuf::new(),
        argv: vec![
            "kani".into(),
            "--target-dir".into(),
            format!("/r/{run}/target"),
        ],
        environment: BTreeMap::from([
            ("HOME".into(), format!("/r/{run}/home")),
            ("LC_ALL".into(), "C".into()),
        ]),
        capture: PathBuf::from(format!("/r/{run}")),
        exit: Some(0),
        signal: None,
        stdout: stdout(run, &format!("0.{millis}"), &description),
        stderr: format!(
            "   Compiling p v0.1.0 (/src/p)\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.{millis}s\n"
        ),
        export: Some(export(run, millis, &description, "Success")),
        claim: Claim::BoundedSuccess,
        refusal: None,
        sail_exit: None,
        wall_ms: millis,
    };
    if arm == Arm::Sail {
        r.sail_exit = Some(0);
    }
    r
}

#[test]
fn named_timing_paths_and_vtable_indices_vary_and_nothing_else() {
    let a = record(Arm::Direct, "a", 1, 41);
    let mut b = record(Arm::Direct, "b", 2, 43);
    b.stderr = format!(
        "   Compiling q v0.2.0\n{}",
        b.stderr
            .replace("    Finished", "   Compiling r v0.3.0\n    Finished")
    );
    let mut a = a;
    a.stderr = a.stderr.replace(
        "   Compiling p",
        "   Compiling r v0.3.0\n   Compiling q v0.2.0\n   Compiling p",
    );
    let c = compare(&a, &b);
    assert!(c.clean(), "{:?}", c.differences);
    for name in [
        "export:metadata.timestamp",
        "export:verification_results.results[].duration_ms",
        "export:cbmc[].cbmc_stats.runtime_symex_s",
        "export:project.output_dir",
        "export:harness_metadata[].goto_file",
        "stream:Runtime Symex",
        "stream:Verification Time",
        "stream:Cargo Finished",
        "stream:Reading GOTO program",
        "stream:Cargo Compiling order",
        "check:vtable-size description",
    ] {
        assert!(c.variances.contains_key(name), "{name}: {:?}", c.variances);
    }
    assert_eq!(c.checks, 2);
}

type Mutation = Box<dyn Fn(&mut KaniRunRecord)>;

#[test]
#[allow(clippy::too_many_lines, reason = "one table of mutations")]
fn every_other_field_is_exact() {
    let a = record(Arm::Direct, "a", 1, 41);
    let mutations: Vec<(&str, Mutation)> = vec![
        (
            "status",
            Box::new(|r| r.export = Some(export("b", 1, VTABLE, "Failure"))),
        ),
        (
            "stats",
            Box::new(|r| {
                if let Some(e) = r.export.as_mut() {
                    e["cbmc"][0]["cbmc_stats"]["vccs_generated"] = json!(5);
                }
            }),
        ),
        (
            "solver",
            Box::new(|r| {
                if let Some(e) = r.export.as_mut() {
                    e["cbmc"][0]["configuration"]["solver"] = json!("kissat");
                }
            }),
        ),
        (
            "location",
            Box::new(|r| {
                if let Some(e) = r.export.as_mut() {
                    e["verification_results"]["results"][0]["checks"][0]["location"]["line"] =
                        json!("4");
                }
            }),
        ),
        (
            "vtable text",
            Box::new(|r| {
                let other = VTABLE.replace("kind: X", "kind: Y");
                r.export = Some(export("b", 1, &other, "Success"));
            }),
        ),
        (
            "extra check",
            Box::new(|r| {
                if let Some(e) = r.export.as_mut()
                    && let Some(checks) =
                        e["verification_results"]["results"][0]["checks"].as_array_mut()
                {
                    checks.push(json!({"id": 3}));
                }
            }),
        ),
        (
            "path escape",
            Box::new(|r| {
                if let Some(e) = r.export.as_mut() {
                    e["project"]["output_dir"] = json!("/r/b/../a/target/kani/out");
                }
            }),
        ),
        (
            "negative time",
            Box::new(|r| {
                if let Some(e) = r.export.as_mut() {
                    e["cbmc"][0]["cbmc_stats"]["runtime_symex_s"] = json!(-1.0);
                }
            }),
        ),
        (
            "stdout line",
            Box::new(|r| r.stdout = r.stdout.replace("Status: SUCCESS", "Status: FAILURE")),
        ),
        (
            "line ending",
            Box::new(|r| r.stdout = r.stdout.replacen('\n', "\r\n", 1)),
        ),
        (
            "extra Compiling line",
            Box::new(|r| r.stderr.push_str("   Compiling z v1.0.0\n")),
        ),
        (
            "extra stderr line",
            Box::new(|r| {
                r.stderr
                    .push_str("    Blocking waiting for file lock on package cache\n");
            }),
        ),
        (
            "runtime label",
            Box::new(|r| {
                r.stdout = r
                    .stdout
                    .replace("Runtime Symex: 0.1s", "Runtime Other: 0.1s");
            }),
        ),
        ("exit", Box::new(|r| r.exit = Some(1))),
        ("argv", Box::new(|r| r.argv.push("--unwind".into()))),
        (
            "environment",
            Box::new(|r| {
                r.environment.insert("RUSTFLAGS".into(), "-C x".into());
            }),
        ),
    ];
    for (name, mutate) in mutations {
        let mut b = record(Arm::Direct, "b", 1, 41);
        mutate(&mut b);
        assert!(!compare(&a, &b).clean(), "{name} must be a difference");
    }
}

#[test]
fn verdicts_follow_the_direct_runs() {
    let d = [
        record(Arm::Direct, "a", 1, 41),
        record(Arm::Direct, "b", 2, 42),
    ];
    let same = classify(&d, &record(Arm::Sail, "s", 3, 44));
    assert_eq!(same.verdict, KaniVerdict::Same, "{:?}", same.sail_against);

    let mut wrong = record(Arm::Sail, "s", 3, 44);
    wrong.claim = Claim::Counterexample;
    assert_eq!(classify(&d, &wrong).verdict, KaniVerdict::Different);

    let mut refused = record(Arm::Sail, "s", 3, 44);
    refused.claim = Claim::NoClaim(NoClaim::Unsupported);
    assert_eq!(classify(&d, &refused).verdict, KaniVerdict::NoClaim);
    refused.stdout.push_str("extra\n");
    assert_eq!(
        classify(&d, &refused).verdict,
        KaniVerdict::Different,
        "raw output still compared"
    );

    let mut unstable = [
        record(Arm::Direct, "a", 1, 41),
        record(Arm::Direct, "b", 2, 42),
    ];
    unstable[0].stdout.push_str("only in a\n");
    assert_eq!(
        classify(&unstable, &record(Arm::Sail, "s", 3, 44)).verdict,
        KaniVerdict::Unstable
    );

    assert_eq!(
        classify(&d[..1], &record(Arm::Sail, "s", 3, 44)).verdict,
        KaniVerdict::InfraError
    );
}

#[test]
fn a_named_field_seen_only_against_sail_is_a_difference() {
    // The two direct runs agree on the vtable text; Sail differs on it.
    let d = [
        record(Arm::Direct, "a", 1, 41),
        record(Arm::Direct, "b", 2, 41),
    ];
    let mut results = vec![classify(&d, &record(Arm::Sail, "s", 3, 44))];
    assert_eq!(results[0].verdict, KaniVerdict::Same);
    let unwitnessed = witness(&mut results);
    assert!(unwitnessed.contains("check:vtable-size description"));
    assert_eq!(results[0].verdict, KaniVerdict::Different);

    // Witnessed by another harness's direct pair in the same project: allowed.
    let other = [
        record(Arm::Direct, "a", 1, 41),
        record(Arm::Direct, "b", 2, 42),
    ];
    let mut results = vec![
        classify(&d, &record(Arm::Sail, "s", 3, 44)),
        classify(&other, &record(Arm::Sail, "t", 3, 41)),
    ];
    assert!(witness(&mut results).is_empty());
    assert!(results.iter().all(|r| r.verdict == KaniVerdict::Same));
}

/// Stock (the direct oracle) against Sail's fork stage and kept target.
fn fork_pair() -> (KaniRunRecord, KaniRunRecord) {
    let mut stock = record(Arm::Direct, "a", 1, 41);
    stock.stage = PathBuf::from("/stock");
    stock
        .environment
        .insert("PATH".into(), "/stock/bin:/usr/bin".into());
    stock.stdout = format!(
        "Using /stock/bin\nReading GOTO program from file /r/a/target/kani/out/h.out\nRESULTS:\nCheck 1: f.assertion.1\n\t - Status: SUCCESS\nCheck 2: g.sanity_check.1\n\t - Description: \"{VTABLE}\"\n\nSUMMARY:\n ** 0 of 2 failed\nFailed Checks: a\n File: x\nFailed Checks: b\n File: y\n\nVERIFICATION:- SUCCESSFUL\n"
    );
    let mut fork = record(Arm::Sail, "s", 1, 41);
    fork.stage = PathBuf::from("/fork");
    fork.environment = stock.environment.clone();
    fork.environment.insert("HOME".into(), "/r/s/home".into());
    fork.environment
        .insert("PATH".into(), "/fork/bin:/usr/bin".into());
    // Kept target outside the capture, swapped check order, fork's description.
    let fork_text = "Correct CBMC vtable size for X";
    fork.argv = vec!["kani".into(), "--target-dir".into(), "/kept/t1".into()];
    let mut export = export("a", 1, fork_text, "Success");
    let text = export.to_string().replace("/r/a/target", "/kept/t1");
    export = serde_json::from_str(&text).unwrap_or(Value::Null);
    if let Some(checks) = export["verification_results"]["results"][0]["checks"].as_array_mut() {
        checks.swap(0, 1);
        checks[0]["id"] = json!(1);
        checks[1]["id"] = json!(2);
    }
    fork.export = Some(export);
    fork.stdout = "Using /fork/bin\nReading GOTO program from file /kept/t1/kani/out/h.out\nRESULTS:\nCheck 1: g.sanity_check.1\n\t - Description: \"Correct CBMC vtable size for X\"\n\nCheck 2: f.assertion.1\n\t - Status: SUCCESS\nSUMMARY:\n ** 0 of 2 failed\nFailed Checks: b\n File: y\nFailed Checks: a\n File: x\n\nVERIFICATION:- SUCCESSFUL\n".into();
    (stock, fork)
}

#[test]
fn stock_against_the_fork_maps_stage_target_and_check_order_only() {
    let (stock, fork) = fork_pair();
    let c = compare(&stock, &fork);
    assert!(c.clean(), "{:#?}", c.differences);
    for name in [
        "fork:check order",
        "fork:stage path",
        "fork:vtable-size description",
    ] {
        assert!(c.variances.contains_key(name), "{name}: {:?}", c.variances);
    }
    // Fork names never need a direct-run witness.
    let mut results = [classify(&[stock.clone(), stock.clone()], &fork)];
    assert_eq!(results[0].verdict, KaniVerdict::Same);
    assert!(
        witness(&mut results)
            .iter()
            .all(|name| !name.starts_with("fork:"))
    );

    // A reordered check whose status changed is still a difference.
    let (stock, mut fork) = fork_pair();
    if let Some(export) = fork.export.as_mut() {
        export["verification_results"]["results"][0]["checks"][1]["status"] = json!("Failure");
    }
    assert!(!compare(&stock, &fork).clean());
    // So is a printed block that is not one of stock's.
    let (stock, mut fork) = fork_pair();
    fork.stdout = fork.stdout.replace("Status: SUCCESS", "Status: FAILURE");
    assert!(fork.stdout.contains("FAILURE"));
    assert!(!compare(&stock, &fork).clean());
    let (stock, mut fork) = fork_pair();
    fork.stdout = fork.stdout.replace("File: y", "File: z");
    assert!(!compare(&stock, &fork).clean());
    // Within one stage the order is exact.
    let (mut stock, mut fork) = fork_pair();
    stock.stage = PathBuf::from("/fork");
    fork.environment = stock.environment.clone();
    fork.environment.insert("HOME".into(), "/r/s/home".into());
    assert!(!compare(&stock, &fork).clean());
}

#[test]
fn a_warm_sail_build_may_only_omit_build_output() {
    let build = "warning: dep\n  |\n\nwarning: crate\n\nChecking harness h...\n";
    let mut direct = record(Arm::Direct, "a", 1, 41);
    direct.stdout = format!("{build}{}", direct.stdout);
    direct.stderr = format!("   Compiling dep v1.0.0\n{}", direct.stderr);
    let mut sail = record(Arm::Sail, "a", 1, 41);
    sail.stdout = format!("warning: crate\n\nChecking harness h...\n{}", sail.stdout);
    let c = compare(&direct, &sail);
    assert!(c.clean(), "{:#?}", c.differences);
    assert!(c.variances.contains_key("sail:kept-target build"));
    // Anything Sail adds or changes is a difference, and so is an omission
    // after the build.
    let mut added = sail.clone();
    added.stdout = format!("warning: new\n\n{}", sail.stdout);
    assert!(!compare(&direct, &added).clean());
    let mut extra = sail.clone();
    extra.stderr = format!("   Compiling other v1.0.0\n{}", sail.stderr);
    assert!(!compare(&direct, &extra).clean());
    let mut late = sail.clone();
    late.stdout = late.stdout.replace("Runtime Symex: 0.1s\n", "");
    assert_ne!(late.stdout, sail.stdout);
    assert!(!compare(&direct, &late).clean());
    // Between two direct runs nothing is omitted.
    let mut other = sail;
    other.arm = Arm::Direct;
    assert!(!compare(&direct, &other).clean());
}

#[test]
fn the_fork_may_take_other_solver_rounds_and_nothing_else() {
    let round = "Running propositional reduction\nSolving with CaDiCaL 3.0.0\n10 variables, 20 clauses\nSAT checker: instance is SATISFIABLE\nRuntime Solver: 0.1s\n";
    let (mut stock, mut fork) = fork_pair();
    stock.stdout = stock
        .stdout
        .replace("RESULTS:\n", &format!("{round}RESULTS:\n"));
    fork.stdout = fork
        .stdout
        .replace("RESULTS:\n", &format!("{round}{round}RESULTS:\n"));
    let c = compare(&stock, &fork);
    assert!(c.clean(), "{:#?}", c.differences);
    assert!(c.variances.contains_key("fork:solver rounds"));
    // Not within one stage, and not for any other line.
    let mut same_stage = fork.clone();
    same_stage.stage = stock.stage.clone();
    assert!(!compare(&stock, &same_stage).clean());
    fork.stdout = fork
        .stdout
        .replace("RESULTS:\n", "Post-processing\nRESULTS:\n");
    assert!(!compare(&stock, &fork).clean());
}

#[test]
fn cargo_build_times_from_one_minute_on_are_timing() {
    let a = record(Arm::Direct, "a", 1, 41);
    let mut b = record(Arm::Direct, "b", 1, 41);
    b.stderr = b.stderr.replace("in 0.1s", "in 1m 22s");
    assert_ne!(a.stderr, b.stderr);
    let c = compare(&a, &b);
    assert!(c.clean(), "{:#?}", c.differences);
    let mut bad = b.clone();
    bad.stderr = bad.stderr.replace("1m 22s", "1m 22x");
    assert!(!compare(&a, &bad).clean());
}

/// Sail's record with its integrity supervisor's driver environment (ADR 0182).
fn supervised(mut fork: KaniRunRecord) -> KaniRunRecord {
    let path = fork.environment["PATH"].clone();
    fork.environment
        .insert("PATH".into(), format!("/r/s/supervision/bin:{path}"));
    fork.environment
        .insert("SAIL_KANI_SUPERVISE".into(), "/r/s/supervision".into());
    fork.environment
        .insert("SAIL_KANI_REAL_BIN".into(), "/fork/bin".into());
    fork
}

#[test]
fn only_the_exact_supervisor_entries_are_mapped() {
    let (stock, fork) = fork_pair();
    let c = compare(&stock, &supervised(fork.clone()));
    assert!(c.clean(), "{:#?}", c.differences);
    assert!(c.variances.contains_key("sail:integrity supervision"));
    let mut results = [classify(
        &[stock.clone(), stock.clone()],
        &supervised(fork.clone()),
    )];
    assert_eq!(results[0].verdict, KaniVerdict::Same);
    // Sail names never need a direct-run witness.
    assert!(
        witness(&mut results)
            .iter()
            .all(|name| !name.starts_with("sail:"))
    );
    // Without the supervisor nothing is mapped.
    assert!(
        !compare(&stock, &fork)
            .variances
            .contains_key("sail:integrity supervision")
    );
    // Each entry must be exactly the supervisor's, and only on Sail's side.
    let changes: [fn(&mut KaniRunRecord); 4] = [
        |r| {
            r.environment
                .insert("SAIL_KANI_REAL_BIN".into(), "/elsewhere/bin".into());
        },
        |r| {
            r.environment
                .insert("SAIL_KANI_SUPERVISE".into(), "/r/other/supervision".into());
        },
        |r| {
            let path = r.environment["PATH"].replace("/r/s/supervision/bin:", "/x/bin:");
            r.environment.insert("PATH".into(), path);
        },
        |r| {
            r.environment.remove("SAIL_KANI_REAL_BIN");
        },
    ];
    for change in changes {
        let mut changed = supervised(fork.clone());
        change(&mut changed);
        assert!(!compare(&stock, &changed).clean());
    }
    let mut direct = supervised(fork.clone());
    direct.arm = Arm::Direct;
    direct.sail_exit = None;
    assert!(!compare(&stock, &direct).clean());
}
