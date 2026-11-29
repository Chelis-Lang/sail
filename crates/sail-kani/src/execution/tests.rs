//! Actual child and descendant controls for the original-driver capture layer.

use super::*;

#[test]
fn receipt_provenance_wraps_an_original_cbmc_store_record() -> Result<(), Box<dyn std::error::Error>>
{
    use sail_api::bounded::{
        Backend, Cost, Evidence, Integrity, Outcome, Parts, Strength, Subject, SubjectKind,
        Sufficiency, Tool,
    };

    let original = Evidence::new(Parts {
        subject: Subject {
            backend: Backend::Kani,
            kind: SubjectKind::Harness,
            id: "fixture::property".into(),
        },
        outcome: Outcome::Success,
        tier: Outcome::Success.tier(),
        strength: Some(Strength::Bounded),
        bounds: Vec::new(),
        sufficiency: Sufficiency::NotEstablished,
        assumptions: Vec::new(),
        modes: Vec::new(),
        checks: BTreeMap::new(),
        witness: None,
        tools: vec![Tool {
            name: "cbmc".into(),
            version: Some("6.11.0".into()),
            sha256: None,
        }],
        integrity: Integrity::Supervised,
        provenance: Provenance::StoreLocal,
        cost: Cost::default(),
    })?;
    assert_eq!(provenanced(original.clone(), None)?, original);
    let replay = provenanced(original.clone(), Some(Provenance::ReceiptLocal))?;
    assert_eq!(replay.provenance, Provenance::ReceiptLocal);
    let shared = provenanced(original.clone(), Some(Provenance::ReceiptShared))?;
    assert_eq!(shared.provenance, Provenance::ReceiptShared);
    assert_eq!(shared.integrity, original.integrity);
    assert_eq!(original.provenance, Provenance::StoreLocal);
    assert_eq!(replay.outcome, original.outcome);
    assert_eq!(replay.cost, original.cost);
    Ok(())
}

fn directory() -> Result<PathBuf, Box<dyn std::error::Error>> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "sail-kani-execution-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::DirBuilder::new().mode(0o700).create(&path)?;
    Ok(path)
}

#[test]
fn completed_child_preserves_exit_and_exact_streams() -> Result<(), Box<dyn std::error::Error>> {
    let root = directory()?;
    let exit = capture(
        Command::new("/bin/sh").args(["-c", "printf original; printf diagnostic >&2; exit 1"]),
        &root,
        Duration::from_secs(5),
        &AtomicBool::new(false),
    )?;
    assert_eq!(exit, 1);
    assert_eq!(read(&root.join("stdout"))?, b"original");
    assert_eq!(read(&root.join("stderr"))?, b"diagnostic");
    assert_eq!(std::fs::read(root.join("exit"))?, b"1\n");
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn cancellation_before_spawn_and_signal_exit_never_complete()
-> Result<(), Box<dyn std::error::Error>> {
    let cancelled = directory()?;
    assert!(
        capture(
            Command::new("/bin/sh").args(["-c", "touch should-not-start"]),
            &cancelled,
            Duration::from_secs(5),
            &AtomicBool::new(true)
        )
        .is_err()
    );
    assert!(!cancelled.join("stdout").exists());
    let signalled = directory()?;
    assert!(
        capture(
            Command::new("/bin/sh").args(["-c", "kill -KILL $$"]),
            &signalled,
            Duration::from_secs(5),
            &AtomicBool::new(false)
        )
        .is_err()
    );
    assert!(!signalled.join("exit").exists());
    std::fs::remove_dir_all(cancelled)?;
    std::fs::remove_dir_all(signalled)?;
    Ok(())
}

fn inactive(pid: &str) -> Result<bool, std::io::Error> {
    match std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())) {
        Ok(stat) => Ok(stat
            .rsplit_once(')')
            .is_some_and(|(_, fields)| fields.split_whitespace().next() == Some("Z"))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

#[test]
fn timeout_and_leader_exit_stop_inherited_descendants() -> Result<(), Box<dyn std::error::Error>> {
    for leader_exits in [false, true] {
        let root = directory()?;
        let script = if leader_exits {
            "sleep 30 & echo $! > child; exit 0"
        } else {
            "sleep 30 & echo $! > child; wait"
        };
        let result = capture(
            Command::new("/bin/sh")
                .args(["-c", script])
                .current_dir(&root),
            &root,
            Duration::from_millis(200),
            &AtomicBool::new(false),
        );
        assert_eq!(result.is_ok(), leader_exits);
        let pid = std::fs::read_to_string(root.join("child"))?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !inactive(&pid)? && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(inactive(&pid)?, "inherited child remains active");
        std::fs::remove_dir_all(root)?;
    }
    Ok(())
}

#[test]
fn excessive_or_nonregular_capture_never_completes() -> Result<(), Box<dyn std::error::Error>> {
    for script in ["head -c 16777217 /dev/zero", "mkfifo export.json; sleep 30"] {
        let root = directory()?;
        assert!(
            capture(
                Command::new("/bin/sh")
                    .args(["-c", script])
                    .current_dir(&root),
                &root,
                Duration::from_secs(5),
                &AtomicBool::new(false),
            )
            .is_err()
        );
        std::fs::remove_dir_all(root)?;
    }
    Ok(())
}

#[test]
fn live_cancellation_stops_the_owned_group() -> Result<(), Box<dyn std::error::Error>> {
    let root = directory()?;
    let cancelled = std::sync::Arc::new(AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&cancelled);
    let observed = root.join("child");
    let watcher = std::thread::spawn(move || -> std::io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !observed.exists() {
            if Instant::now() >= deadline {
                return Err(std::io::Error::other("child did not start"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        flag.store(true, Ordering::SeqCst);
        Ok(())
    });
    let result = capture(
        Command::new("/bin/sh")
            .args(["-c", "sleep 30 & echo $! > child; wait"])
            .current_dir(&root),
        &root,
        Duration::from_secs(5),
        &cancelled,
    );
    watcher
        .join()
        .map_err(|_| std::io::Error::other("cancellation watcher panicked"))??;
    assert!(result.is_err());
    let pid = std::fs::read_to_string(root.join("child"))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !inactive(&pid)? && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(inactive(&pid)?);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn kept_target_is_private_keyed_and_held_by_one_run() -> Result<(), Box<dyn std::error::Error>> {
    let parent = directory()?;
    let project = directory()?;
    let cancel = AtomicBool::new(false);
    let first = Target::acquire(
        &parent,
        &project,
        "tools-a",
        Duration::from_secs(1),
        &cancel,
    )?;
    assert!(first.directory().starts_with(parent.canonicalize()?));
    assert_eq!(
        std::fs::metadata(first.directory())?.permissions().mode() & 0o777,
        0o700
    );
    // The same project and tools wait for the holder, then refuse.
    assert!(
        Target::acquire(
            &parent,
            &project,
            "tools-a",
            Duration::from_millis(100),
            &cancel
        )
        .is_err()
    );
    // Other tools get their own target and lock.
    let other = Target::acquire(
        &parent,
        &project,
        "tools-b",
        Duration::from_secs(1),
        &cancel,
    )?;
    assert_ne!(other.directory(), first.directory());
    let kept = first.directory().to_path_buf();
    drop(first);
    let again = Target::acquire(
        &parent,
        &project,
        "tools-a",
        Duration::from_secs(1),
        &cancel,
    )?;
    assert_eq!(again.directory(), kept);
    drop((again, other));
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755))?;
    assert!(
        Target::acquire(
            &parent,
            &project,
            "tools-a",
            Duration::from_secs(1),
            &cancel
        )
        .is_err()
    );
    std::fs::remove_dir_all(parent)?;
    std::fs::remove_dir_all(project)?;
    Ok(())
}

#[test]
fn longest_first_orders_known_times_within_the_selection() {
    let durations = BTreeMap::from([
        ("m::a".to_owned(), 10),
        ("m::b".to_owned(), 300),
        ("m::c".to_owned(), 300),
        ("m::d".to_owned(), 7),
    ]);
    assert_eq!(
        longest_first(&durations, &[]),
        ["m::b", "m::c", "m::a", "m::d"]
    );
    let selected = ["m::d".to_owned(), "m::a".to_owned(), "m::new".to_owned()];
    assert_eq!(longest_first(&durations, &selected), ["m::a", "m::d"]);
    assert_eq!(longest_first(&BTreeMap::new(), &[]), Vec::<String>::new());
}

#[test]
fn kept_target_records_durations_and_orders_parallel_runs() -> Result<(), Box<dyn std::error::Error>>
{
    let parent = directory()?;
    let project = directory()?;
    let capture = directory()?;
    let cancel = AtomicBool::new(false);
    let target = Target::acquire(&parent, &project, "tools", Duration::from_secs(1), &cancel)?;
    assert_eq!(target.durations(), BTreeMap::new());
    let harnesses = Vec::new();
    let mut request = Request {
        project: &project,
        cargo_home: &project,
        harnesses: &harnesses,
        unwind: None,
        jobs: Some(Jobs::Default),
        arguments: &[],
        solver_policy: crate::SolverPolicy::Original,
        process_limit: Duration::from_secs(1),
        supervisor: Supervisor {
            binary: Path::new("/nonexistent/sail-kani-supervise"),
            budget: None,
            harness_memory_max: None,
            store: None,
        },
        receipts: None,
    };
    // No prior times: Kani's own order, nothing passed.
    let mut argv = Vec::new();
    assert_eq!(
        order_file(&target, &request, &capture.join("a"), &mut argv)?,
        Vec::<String>::new()
    );
    assert_eq!(argv, Vec::<String>::new());

    target.record_durations([("m::short", 5), ("m::long", 900), ("bad\nname", 1)])?;
    target.record_durations([("m::short", 7), ("m::mid", 40)])?;
    assert_eq!(
        target.durations(),
        BTreeMap::from([
            ("m::long".to_owned(), 900),
            ("m::mid".to_owned(), 40),
            ("m::short".to_owned(), 7),
        ])
    );
    let order = order_file(&target, &request, &capture, &mut argv)?;
    assert_eq!(order, ["m::long", "m::mid", "m::short"]);
    let file = capture.join("harness-order");
    assert_eq!(argv, ["--harness-order", file.to_str().ok_or("path")?]);
    assert_eq!(
        std::fs::read_to_string(&file)?,
        "m::long\nm::mid\nm::short\n"
    );

    // A sequential run keeps Kani's order.
    request.jobs = None;
    let mut sequential = Vec::new();
    assert_eq!(
        order_file(&target, &request, &capture, &mut sequential)?,
        Vec::<String>::new()
    );
    assert_eq!(sequential, Vec::<String>::new());

    // An unreadable record only loses the order.
    std::fs::write(target.directory().join(DURATIONS), b"{not json")?;
    assert_eq!(target.durations(), BTreeMap::new());
    drop(target);
    for path in [parent, project, capture] {
        std::fs::remove_dir_all(path)?;
    }
    Ok(())
}

#[test]
fn a_working_delegation_probe_is_remembered_only_under_its_key()
-> Result<(), Box<dyn std::error::Error>> {
    let parent = directory()?;
    let project = directory()?;
    let cancel = AtomicBool::new(false);
    let target = Target::acquire(&parent, &project, "tools", Duration::from_secs(1), &cancel)?;
    assert!(!delegation_known(&target, Some("k1")));
    assert!(!delegation_known(&target, None));
    remember_delegation(&target, Some("k1"));
    assert!(delegation_known(&target, Some("k1")));
    // Another boot, session or binary is another key: probe again.
    assert!(!delegation_known(&target, Some("k2")));
    assert!(!delegation_known(&target, None));
    // A scope that could not be made forgets the probe.
    remember_delegation(&target, None);
    assert!(!delegation_known(&target, Some("k1")));
    // The key changes with the supervisor binary it names.
    let one = project.join("one");
    std::fs::write(&one, b"a")?;
    let two = project.join("two");
    std::fs::write(&two, b"b")?;
    if let (Some(first), Some(second)) = (delegation_key(&one), delegation_key(&two)) {
        assert_ne!(first, second);
        assert_eq!(delegation_key(&one), Some(first));
    }
    assert_eq!(delegation_key(&project.join("missing")), None);
    Ok(())
}

#[test]
fn the_store_applies_a_manifest_harness_timeout_or_turns_off()
-> Result<(), Box<dyn std::error::Error>> {
    let project = directory()?;
    let manifest = project.join("Cargo.toml");
    let arguments = [Argument::HarnessTimeout("40m".into())];
    let settings = |arguments: &[Argument]| {
        store_settings(&Request {
            project: &project,
            cargo_home: &project,
            harnesses: &[],
            unwind: None,
            jobs: None,
            arguments,
            process_limit: Duration::from_secs(1),
            supervisor: Supervisor {
                binary: Path::new("/nonexistent/sail-kani-supervise"),
                budget: None,
                harness_memory_max: None,
                store: Some(super::StoreRequest {
                    root: &project,
                    max_bytes: 1 << 20,
                }),
            },
            receipts: None,
        })
        .map(|settings| settings.harness_timeout_ms)
    };
    std::fs::write(&manifest, "[package]\nname = \"p\"\n")?;
    assert_eq!(settings(&[]), Some(None));
    assert_eq!(settings(&arguments), Some(Some(2_400_000)));
    // Each table the driver reads, with its precedence: `[kani.flags]` over
    // the package table over the workspace table.
    for (text, expected) in [
        (
            "[workspace.metadata.kani.flags]\nharness-timeout = \"10s\"\n",
            10_000,
        ),
        (
            "[package.metadata.kani.flags]\nharness-timeout = \"2m\"\n",
            120_000,
        ),
        ("[kani.flags]\nharness-timeout = \"30\"\n", 30_000),
        (
            "[kani.flags]\nharness-timeout = \"1h\"\n[package.metadata.kani.flags]\nharness-timeout = \"10s\"\n",
            3_600_000,
        ),
        ("[kani.flags]\nharness-timeout = [\"5m\", \"7s\"]\n", 7_000),
    ] {
        std::fs::write(&manifest, text)?;
        assert_eq!(settings(&[]), Some(Some(expected)), "{text}");
        // The argument and the manifest both reach the driver: the shorter applies.
        assert_eq!(
            settings(&arguments),
            Some(Some(expected.min(2_400_000))),
            "{text}"
        );
    }
    // A timeout or manifest Sail cannot read turns the store off.
    for text in [
        "[kani.flags]\nharness-timeout = 10\n",
        "[kani.flags]\nharness-timeout = \"ten\"\n",
        "[kani.flags]\nharness-timeout = [1]\n",
        "[kani.flags\n",
    ] {
        std::fs::write(&manifest, text)?;
        assert_eq!(settings(&[]), None, "{text}");
    }
    std::fs::remove_file(&manifest)?;
    assert_eq!(settings(&[]), None);
    Ok(())
}

/// A receipt replay's attempt in `directory`, or a live one.
fn replay_attempt(directory: PathBuf, hit: bool) -> Attempt<'static> {
    Attempt {
        exit: 0,
        stdout: Vec::new(),
        export: Vec::new(),
        supervision: Supervision::load(&directory.join("supervision")),
        scope_leftovers: None,
        store: StoreSummary::default(),
        receipt: if hit {
            Status::Hit {
                key: "k".into(),
                receipt: "r".into(),
                original_capture: "/old".into(),
                closure_paths: 1,
                signer: None,
            }
        } else {
            crate::receipts::Prepared::ineligible("live")
        },
        prepared: None,
        project: directory.clone(),
        cargo_home: directory.clone(),
        discovered: None,
        directory,
    }
}

fn refused(status: &Status) -> Option<&str> {
    match status {
        Status::NotStored { replay_refused, .. } => replay_refused.as_deref(),
        _ => None,
    }
}

#[test]
fn a_refused_replay_runs_live_and_records_why() -> Result<(), Box<dyn std::error::Error>> {
    let root = directory()?;
    let admit = |attempt: &Attempt<'_>| -> Result<(PathBuf, Status), Error> {
        if attempt.exit == 7 {
            return Err(refuse("replayed captures fail admission"));
        }
        Ok((attempt.directory.clone(), attempt.receipt.clone()))
    };
    for (case, exit, accepted) in [
        ("admission", 7, Ok(())),
        (
            "route",
            0,
            Err("the replayed solver route disagrees".to_owned()),
        ),
    ] {
        let replay = root.join(case);
        std::fs::create_dir(&replay)?;
        let mut first = replay_attempt(replay.clone(), true);
        first.exit = exit;
        let live = root.join(format!("{case}-live"));
        let (directory, status) = replay_or_live(
            &first,
            admit,
            |_, _| accepted.clone(),
            || Ok(replay_attempt(live.clone(), false)),
        )?;
        assert_eq!(directory, live, "{case}");
        let reason = refused(&status).ok_or("no recorded refusal")?;
        assert!(
            reason.contains(if exit == 7 { "admission" } else { "route" }),
            "{case}: {reason}"
        );
        assert!(!replay.exists(), "{case}: the replay was not set aside");
        assert!(
            root.join(format!("{case}.replay-refused-0")).is_dir(),
            "{case}"
        );
    }

    // An accepted replay stands, and a live first attempt is admitted as is:
    // neither runs the driver again.
    for hit in [true, false] {
        let first = root.join(format!("kept-{hit}"));
        std::fs::create_dir(&first)?;
        let (directory, _) = replay_or_live(
            &replay_attempt(first.clone(), hit),
            admit,
            |_, _| Ok(()),
            || Err(refuse("the driver ran again")),
        )?;
        assert_eq!(directory, first);
    }
    // A live first attempt's own refusal is not retried.
    let failing = root.join("failing");
    std::fs::create_dir(&failing)?;
    let mut first = replay_attempt(failing, false);
    first.exit = 7;
    assert!(
        replay_or_live(&first, admit, |_, _| Ok(()), || Err(refuse("retried")))
            .is_err_and(|error| error.to_string().contains("fail admission"))
    );
    Ok(())
}

#[test]
fn a_replayed_batch_with_a_non_receiptable_harness_is_refused()
-> Result<(), Box<dyn std::error::Error>> {
    let root = directory()?;
    let run = Supervision::load(&root.join("supervision"));
    let harness = |observation: Result<Observation, crate::Error>| Checked {
        decoded: crate::Harness {
            name: "h".into(),
            native_status: "Success".into(),
            native_exit_status: None,
            duration_ms: None,
            goto_file: Some("/target/h.out".into()),
            observation,
        },
        attributes: None,
        supervision: Verdict::Clean {
            peak_memory_bytes: None,
            cbmc_ms: None,
            memory: crate::supervise::Memory::Cgroup,
            replayed: false,
        },
        replayed: true,
        receipt_provenance: Some(Provenance::ReceiptLocal),
    };
    let batch = |harnesses| Batch {
        directory: root.clone(),
        harnesses,
        discovered: Discovered::default(),
        cgroup: None,
        scope_leftovers: None,
        store: StoreSummary::default(),
        receipt: Status::Off,
    };
    // No harness is vacuously acceptable; a harness without an admitted
    // result, or without a supervised solver route, is not.
    assert!(accept_batch(&batch(Vec::new()), None, &run).is_ok());
    assert!(
        accept_batch(
            &batch(vec![harness(Err(crate::refuse("no result")))]),
            None,
            &run
        )
        .is_err()
    );
    let (exit, stdout, export) = recorded("solver_cadical")?;
    let observation = crate::decode("harnesses::solver_cadical", exit, &stdout, &export)?;
    assert!(accept_batch(&batch(vec![harness(Ok(observation))]), None, &run).is_err());
    Ok(())
}

/// A recorded exit status, stdout and export.
type Recorded = (i32, Vec<u8>, Vec<u8>);

/// Kani 0.68.0's own records for one run-modes harness.
fn recorded(harness: &str) -> Result<Recorded, Box<dyn std::error::Error>> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/kani/run-modes/recorded")
        .join(harness);
    Ok((
        std::fs::read_to_string(directory.join("exit"))?
            .trim()
            .parse()?,
        std::fs::read(directory.join("stdout"))?,
        std::fs::read(directory.join("export.json"))?,
    ))
}

#[test]
fn a_replayed_harness_without_its_supervised_route_is_refused()
-> Result<(), Box<dyn std::error::Error>> {
    let root = directory()?;
    let (exit, stdout, export) = recorded("solver_cadical")?;
    let observation = crate::decode("harnesses::solver_cadical", exit, &stdout, &export)?;
    let captured = Captured {
        directory: root.clone(),
        observation,
        attributes: Attributes {
            unwind: None,
            solver: None,
            stubs: Vec::new(),
            verified_stubs: Vec::new(),
        },
        supervision: Verdict::Clean {
            peak_memory_bytes: None,
            cbmc_ms: None,
            memory: crate::supervise::Memory::Cgroup,
            replayed: false,
        },
        cgroup: None,
        store: StoreSummary::default(),
        receipt: Status::Off,
    };
    // The evidence itself is admitted; only the route is missing.
    captured.bounded_evidence(None)?;
    let run = Supervision::load(&root.join("supervision"));
    assert!(
        accept_single(&captured, None, &run)
            .is_err_and(|reason| reason.contains("solver route disagrees"))
    );
    Ok(())
}

#[test]
fn a_receipt_whose_captures_cannot_be_restored_runs_live() -> Result<(), Box<dyn std::error::Error>>
{
    let observations = serde_json::to_vec(&RunObservations {
        scope_leftovers: None,
        cbmc_store_used: false,
    })?;
    for (case, blobs) in [
        // The receipt lacks its run observations.
        ("observations", vec![("exit".to_owned(), b"0\n".to_vec())]),
        // The restored exit status is unreadable.
        (
            "exit",
            vec![
                ("run-observations.json".to_owned(), observations.clone()),
                ("exit".to_owned(), b"zero\n".to_vec()),
            ],
        ),
    ] {
        let root = directory()?.canonicalize()?;
        let store = crate::receipts::Store::open(&root)?;
        let prepared = crate::receipts::tests::current_receipt(&store, &root, &blobs)
            .map_err(|error| error.to_string())?;
        let captures = root.join("captures");
        std::fs::DirBuilder::new().mode(0o700).create(&captures)?;
        let destination = captures.join("run");
        let directory = new_directory(&destination)?;
        let looked = lookup(
            &prepared,
            directory,
            &destination,
            &AtomicBool::new(false),
            MAX_CAPTURE_BYTES,
            &root,
            &root,
        )?;
        let Looked::Live(live, Some(status)) = looked else {
            return Err(format!("{case}: a broken receipt was not refused for a live run").into());
        };
        assert_eq!(live, destination, "{case}");
        assert!(refused(&status).is_some(), "{case}");
        assert!(
            live.join("home").is_dir() && live.join("tmp").is_dir(),
            "{case}"
        );
        assert!(captures.join("run.replay-refused-0").is_dir(), "{case}");
    }
    Ok(())
}
