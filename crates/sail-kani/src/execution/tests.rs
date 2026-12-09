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
            namespace: None,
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

/// The driver's exit is noticed when it happens, not at the next 10 ms
/// check of the captures: twenty short drivers would take 200 ms then.
#[cfg(target_os = "linux")]
#[test]
fn a_driver_exit_is_noticed_without_waiting_for_the_next_check()
-> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    for _ in 0..20 {
        let root = directory()?;
        let exit = capture(
            Command::new("/bin/sh").args(["-c", "exit 3"]),
            &root,
            Duration::from_secs(5),
            &AtomicBool::new(false),
        )?;
        assert_eq!(exit, 3);
        std::fs::remove_dir_all(root)?;
    }
    assert!(started.elapsed() < Duration::from_millis(150));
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

    // An unreadable record only loses the order, as does the empty or torn
    // record an unsynced write can leave after a crash; the next record
    // replaces it.
    std::fs::write(target.directory().join(DURATIONS), b"{not json")?;
    assert_eq!(target.durations(), BTreeMap::new());
    std::fs::write(target.directory().join(DURATIONS), b"")?;
    assert_eq!(target.durations(), BTreeMap::new());
    target.record_durations([("m::a", 7)])?;
    assert_eq!(target.durations(), BTreeMap::from([("m::a".to_owned(), 7)]));
    drop(target);
    for path in [parent, project, capture] {
        std::fs::remove_dir_all(path)?;
    }
    Ok(())
}

/// A cold target (no prior time for the selection) orders a parallel run by
/// the newest other kept target for the same tools that has times for it,
/// such as the same workspace at another checkout path. Its own times, other
/// tools' targets, unrelated selections and unreadable records never do.
#[test]
fn a_cold_target_orders_by_the_newest_sibling_for_the_same_tools()
-> Result<(), Box<dyn std::error::Error>> {
    let parent = directory()?;
    let capture = directory()?;
    let projects = [directory()?, directory()?, directory()?, directory()?];
    let cancel = AtomicBool::new(false);
    let wait = Duration::from_secs(1);
    let set_age = |target: &Target, seconds: u64| -> Result<(), Box<dyn std::error::Error>> {
        File::options()
            .write(true)
            .open(target.directory().join(DURATIONS))?
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds))?;
        Ok(())
    };
    let older = Target::acquire(&parent, &projects[0], "tools", wait, &cancel)?;
    older.record_durations([("m::a", 10), ("m::b", 900)])?;
    set_age(&older, 1)?;
    let newer = Target::acquire(&parent, &projects[1], "tools", wait, &cancel)?;
    newer.record_durations([("m::a", 700), ("m::b", 20), ("m::c", 5)])?;
    set_age(&newer, 2)?;
    let other_tools = Target::acquire(&parent, &projects[2], "other", wait, &cancel)?;
    other_tools.record_durations([("m::z", 99_999), ("m::b", 99_999)])?;
    set_age(&other_tools, 3)?;
    let cold = Target::acquire(&parent, &projects[3], "tools", wait, &cancel)?;

    let start_order = |harnesses: &[String]| -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let request = Request {
            project: &projects[3],
            cargo_home: &projects[3],
            harnesses,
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
        let mut argv = Vec::new();
        let _ = std::fs::remove_file(capture.join("harness-order"));
        Ok(order_file(&cold, &request, &capture, &mut argv)?)
    };
    // The newest same-tools sibling, not the other tools' newer one.
    assert_eq!(start_order(&[])?, ["m::a", "m::b", "m::c"]);
    assert_eq!(
        std::fs::read_to_string(capture.join("harness-order"))?,
        "m::a\nm::b\nm::c\n"
    );
    // A selection only the older sibling knows falls back to it.
    newer.record_durations([("m::only-newer", 1)])?;
    set_age(&newer, 2)?;
    older.record_durations([("m::d", 3)])?;
    set_age(&older, 1)?;
    assert_eq!(start_order(&["m::d".to_owned()])?, ["m::d"]);
    // Nothing anywhere for the selection: Kani's order.
    assert_eq!(start_order(&["m::none".to_owned()])?, Vec::<String>::new());
    // An unreadable newer record is skipped.
    std::fs::write(newer.directory().join(DURATIONS), b"{not json")?;
    set_age(&newer, 4)?;
    assert_eq!(start_order(&[])?, ["m::b", "m::a", "m::d"]);
    // The target's own times always win.
    cold.record_durations([("m::own", 1)])?;
    assert_eq!(start_order(&[])?, ["m::own"]);
    drop((older, newer, other_tools, cold));
    std::fs::remove_dir_all(parent)?;
    std::fs::remove_dir_all(capture)?;
    for project in projects {
        std::fs::remove_dir_all(project)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
#[test]
fn a_probe_started_early_is_waited_for_and_remembered_only_when_it_worked()
-> Result<(), Box<dyn std::error::Error>> {
    let parent = directory()?;
    let project = directory()?;
    let cancel = AtomicBool::new(false);
    let target = Target::acquire(&parent, &project, "tools", Duration::from_secs(1), &cancel)?;
    let supervisor = project.join("supervisor");
    let probed = |result: Result<(), String>| Delegation {
        key: Some("k1".into()),
        known: false,
        probe: Some(std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            result
        })),
    };
    let refused = probed(Err("no delegated user scope".into())).available(&target, &supervisor);
    assert_eq!(refused, Err("no delegated user scope".into()));
    assert!(!delegation_known(&target, Some("k1")));
    assert_eq!(probed(Ok(())).available(&target, &supervisor), Ok(()));
    assert!(delegation_known(&target, Some("k1")));
    // A prefetched probe is taken once by the same target and supervisor.
    let other = project.join("other-supervisor");
    probes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            (target.directory().to_path_buf(), supervisor.clone()),
            probed(Err("prefetched".into())),
        );
    let taken = Delegation::take_or_start(&target, &supervisor);
    assert_eq!(
        taken.available(&target, &supervisor),
        Err("prefetched".into())
    );
    assert!(
        !probes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&(target.directory().to_path_buf(), other))
    );
    // A remembered probe is not waited for.
    let remembered = Delegation {
        key: Some("k1".into()),
        known: true,
        probe: None,
    };
    assert_eq!(remembered.available(&target, &supervisor), Ok(()));
    Ok(())
}

#[test]
fn the_store_applies_a_manifest_harness_timeout_or_turns_off()
-> Result<(), Box<dyn std::error::Error>> {
    let project = directory()?;
    let manifest = project.join("Cargo.toml");
    let arguments = [Argument::HarnessTimeout("40m".into())];
    let settings = |arguments: &[Argument]| {
        store_settings(
            "test tools",
            &Request {
                project: &project,
                cargo_home: &project,
                harnesses: &[],
                unwind: None,
                jobs: None,
                arguments,
                solver_policy: crate::SolverPolicy::Original,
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
            },
            None,
            1 << 30,
            1 << 30,
        )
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

#[test]
fn every_remembered_best_store_namespace_applies_the_manifest_harness_timeout()
-> Result<(), Box<dyn std::error::Error>> {
    let project = directory()?;
    let manifest = project.join("Cargo.toml");
    let arguments = [Argument::HarnessTimeout("40m".into())];
    let settings = |arguments: &[Argument], action| {
        store_settings(
            "test tools",
            &Request {
                project: &project,
                cargo_home: &project,
                harnesses: &[],
                unwind: None,
                jobs: None,
                arguments,
                solver_policy: crate::SolverPolicy::RememberedBest,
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
            },
            Some((action, "manifest")),
            1 << 30,
            1 << 30,
        )
        .map(|settings| (settings.harness_timeout_ms, settings.namespace))
    };
    for action in [
        crate::supervise::SolverPolicy::Measure,
        crate::supervise::SolverPolicy::Select,
        crate::supervise::SolverPolicy::Preserve,
    ] {
        std::fs::write(&manifest, "[package]\nname = \"p\"\n")?;
        let (timeout, unbounded) = settings(&[], action).ok_or("no store without a timeout")?;
        assert_eq!(timeout, None, "{action:?}");
        std::fs::write(&manifest, "[kani.flags]\nharness-timeout = \"10s\"\n")?;
        let (timeout, bounded) = settings(&[], action).ok_or("no store with a timeout")?;
        assert_eq!(timeout, Some(10_000), "{action:?}");
        // The timeout is part of the namespace, so an entry made under one
        // effective timeout is never found under another.
        assert_ne!(bounded, unbounded, "{action:?}");
        // The argument and the manifest both reach the driver: the shorter applies.
        let (timeout, _) = settings(&arguments, action).ok_or("no store with both")?;
        assert_eq!(timeout, Some(10_000), "{action:?}");
        // A manifest timeout Sail cannot read turns the store off.
        std::fs::write(&manifest, "[kani.flags]\nharness-timeout = \"ten\"\n")?;
        assert_eq!(settings(&[], action), None, "{action:?}");
    }
    std::fs::remove_dir_all(project)?;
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
        unwind: crate::UnwindSettings::argument(None),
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

fn choice(name: &str, identity: &str) -> crate::supervise::SolverChoice {
    crate::supervise::SolverChoice {
        name: name.into(),
        identity: identity.into(),
        measurement_key: "b".repeat(64),
        baseline_key: "c".repeat(64),
        checks_sha256: "d".repeat(64),
    }
}

fn observed(solver: &str) -> Observation {
    Observation {
        harness: "h".into(),
        crate_name: "pkg".into(),
        outcome: crate::Outcome::BoundedSuccess,
        evidence_tier: None,
        check_counts: BTreeMap::new(),
        failed_checks: Vec::new(),
        cover_checks: Vec::new(),
        mode: crate::Mode {
            native_success: true,
            should_panic: false,
            contract_target: None,
            recursive_contract: false,
            loop_contracts: false,
            solver: solver.into(),
            solver_version: None,
        },
        harness_metadata: serde_json::Value::Null,
        backend_configuration: serde_json::Value::Null,
        property_details: serde_json::Value::Null,
    }
}

#[test]
fn a_selected_solver_is_admitted_only_over_an_unconfigured_original_run() {
    let clean = |choice| Verdict::Clean {
        peak_memory_bytes: None,
        cbmc_ms: Some(1),
        memory: crate::supervise::Memory::Cgroup,
        replayed: false,
        solver_choice: choice,
    };
    let unpinned = Attributes {
        unwind: None,
        solver: None,
        stubs: Vec::new(),
        verified_stubs: Vec::new(),
    };
    let pinned = Attributes {
        solver: Some(serde_json::json!("cadical")),
        ..unpinned.clone()
    };
    let minisat = clean(Some(choice("minisat", "builtin:default")));

    // No choice: the observation is untouched.
    let mut plain = observed("cadical");
    assert!(apply_solver_choice(&mut plain, Some(&pinned), &clean(None)).is_ok());
    assert_eq!(plain, observed("cadical"));

    // An unpinned CaDiCaL run that selection replaced with MiniSat.
    let mut selected = observed("cadical");
    assert!(apply_solver_choice(&mut selected, Some(&unpinned), &minisat).is_ok());
    assert_eq!(selected.mode.solver, "minisat");
    assert_eq!(selected.mode.solver_version, None);

    // Refusals: an annotated harness, unknown attributes, a run the driver
    // did not configure for CaDiCaL, or an identity that is not the pin.
    for (mut observation, attributes, verdict) in [
        (observed("cadical"), Some(&pinned), &minisat),
        (observed("cadical"), None, &minisat),
        (observed("minisat"), Some(&unpinned), &minisat),
        (
            observed("cadical"),
            Some(&unpinned),
            &clean(Some(choice("minisat", "builtin:cadical"))),
        ),
        (
            observed("cadical"),
            Some(&unpinned),
            &clean(Some(choice("kissat", "external:/elsewhere/kissat"))),
        ),
        (
            observed("cadical"),
            Some(&unpinned),
            &clean(Some(choice("glucose", "builtin:default"))),
        ),
    ] {
        let refused = apply_solver_choice(&mut observation, attributes, verdict);
        assert!(refused.is_err_and(|error| error.to_string().contains("SAIL6381")));
    }
}

#[test]
fn remembered_best_never_shares_receipts_or_store_entries_with_default_mode()
-> Result<(), Box<dyn std::error::Error>> {
    let project = directory()?;
    // The store reads harness timeouts from the manifest the driver reads.
    std::fs::write(project.join("Cargo.toml"), "[package]\nname = \"p\"\n")?;
    let root = project.join("store");
    let harnesses = Vec::new();
    let receipts = crate::receipts::Store::open(&project)?;
    let mut request = Request {
        project: &project,
        cargo_home: &project,
        harnesses: &harnesses,
        unwind: None,
        jobs: None,
        arguments: &[],
        solver_policy: crate::SolverPolicy::Original,
        process_limit: Duration::from_secs(60),
        supervisor: Supervisor {
            binary: Path::new("/nonexistent/sail-kani-supervise"),
            budget: None,
            harness_memory_max: None,
            store: Some(StoreRequest {
                root: &root,
                max_bytes: 1 << 30,
            }),
        },
        receipts: Some(&receipts),
    };

    // Receipts: off under the policy, and keyed apart if ever consulted.
    assert!(receipt_store(&request).is_some());
    assert_eq!(receipt_policy(request.solver_policy), None);
    request.solver_policy = crate::SolverPolicy::RememberedBest;
    assert!(receipt_store(&request).is_none());
    assert_eq!(
        receipt_policy(request.solver_policy),
        Some("remembered-best")
    );
    let identity = |solver_policy| crate::receipts::Identity {
        single: true,
        tools: "tools".into(),
        stage: "/stage",
        supervisor_sha256: "0".repeat(64),
        project: "/project",
        cargo_home: "/home",
        target: "/target",
        harnesses: vec!["h"],
        unwind: None,
        jobs: None,
        arguments: Vec::new(),
        process_limit_ms: 60_000,
        budget: 1,
        harness_memory_max: 1,
        fault_substitute: None,
        cbmc_store: None,
        environment: Vec::new(),
        solver_policy,
    };
    let default_key = serde_json::to_string(&identity(None))?;
    assert!(!default_key.contains("solver_policy"));
    assert_ne!(
        default_key,
        serde_json::to_string(&identity(receipt_policy(request.solver_policy)))?
    );

    store_namespaces_are_disjoint(&request)?;
    std::fs::remove_dir_all(project)?;
    Ok(())
}

/// Each policy action has its own CBMC store namespace, so an entry made
/// under one is never found by another's lookup of the same run.
fn store_namespaces_are_disjoint(request: &Request<'_>) -> Result<(), Box<dyn std::error::Error>> {
    use crate::supervise::store::{self, Header, Store};
    let default =
        store_settings("test tools", request, None, 1 << 30, 1 << 30).ok_or("default store")?;
    assert_eq!(default.namespace, "default");
    let mut namespaces = vec![default];
    for action in [
        crate::supervise::SolverPolicy::Select,
        crate::supervise::SolverPolicy::Measure,
    ] {
        namespaces.push(
            store_settings(
                "test tools",
                request,
                Some((action, "manifest")),
                1 << 30,
                1 << 30,
            )
            .ok_or("policy store")?,
        );
    }
    let args: Vec<std::ffi::OsString> = ["--sat-solver", "cadical", "h.out", "--json-ui"]
        .iter()
        .map(Into::into)
        .collect();
    let deadline = Instant::now() + Duration::from_secs(30);
    let empty = format!("{:x}", Sha256::digest(b""));
    for (written, settings) in namespaces.iter().enumerate() {
        let key = store::key(settings, &args, "goto", "builtin:cadical");
        Store::open(settings)?.put(
            &Header {
                kind: "sail-kani-cbmc-entry".into(),
                version: store::VERSION,
                key,
                exit_code: 0,
                stdout_bytes: 0,
                stdout_sha256: empty.clone(),
                stderr_bytes: 0,
                stderr_sha256: empty.clone(),
                created_unix_ms: 1,
                cbmc_ms: 1,
                checks_sha256: Some("d".repeat(64)),
                peak_bytes: 1,
                memory: crate::supervise::CONTAINED,
            },
            &b""[..],
            &b""[..],
            deadline,
        )?;
        for (read, other) in namespaces.iter().enumerate() {
            let key = store::key(other, &args, "goto", "builtin:cadical");
            let found = Store::open(other)?.get(&key, deadline, |_| true).is_some();
            assert_eq!(found, read <= written, "written {written}, read {read}");
        }
    }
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
            crate_name: "pkg".into(),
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
            solver_choice: None,
        },
        replayed: true,
        receipt_provenance: Some(Provenance::ReceiptLocal),
        unwind: crate::UnwindSettings::argument(None),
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
    assert!(accept_batch(&batch(Vec::new()), &run).is_ok());
    assert!(accept_batch(&batch(vec![harness(Err(crate::refuse("no result")))]), &run).is_err());
    let (exit, stdout, export) = recorded("solver_cadical")?;
    let observation = crate::decode("harnesses::solver_cadical", exit, &stdout, &export)?;
    assert!(accept_batch(&batch(vec![harness(Ok(observation))]), &run).is_err());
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
            solver_choice: None,
        },
        cgroup: None,
        store: StoreSummary::default(),
        receipt: Status::Off,
        unwind: crate::UnwindSettings::argument(None),
    };
    // The evidence itself is admitted; only the route is missing.
    captured.bounded_evidence()?;
    let run = Supervision::load(&root.join("supervision"));
    assert!(
        accept_single(&captured, &run)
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

#[test]
fn randomize_layout_runs_live_in_default_mode() -> Result<(), Box<dyn std::error::Error>> {
    let project = directory()?;
    // The store reads harness timeouts from the manifest the driver reads.
    std::fs::write(project.join("Cargo.toml"), "[package]\nname = \"p\"\n")?;
    let root = project.join("store");
    let harnesses = Vec::new();
    let receipts = crate::receipts::Store::open(&project)?;
    let arguments = [Argument::RandomizeLayout];
    let mut request = Request {
        project: &project,
        cargo_home: &project,
        harnesses: &harnesses,
        unwind: None,
        jobs: None,
        arguments: &arguments,
        solver_policy: crate::SolverPolicy::Original,
        process_limit: Duration::from_secs(60),
        supervisor: Supervisor {
            binary: Path::new("/nonexistent/sail-kani-supervise"),
            budget: None,
            harness_memory_max: None,
            store: Some(StoreRequest {
                root: &root,
                max_bytes: 1 << 30,
            }),
        },
        receipts: Some(&receipts),
    };
    // Default mode: admitted, but no receipt and no store entry is used.
    assert!(validate(&request, &AtomicBool::new(false)).is_ok());
    assert!(receipt_store(&request).is_none());
    assert!(matches!(
        receipts_refused(&request),
        Status::NotStored { ref code, .. } if code == "SAIL6366"
    ));
    assert!(store_settings("test tools", &request, None, 1 << 30, 1 << 30).is_none());
    // Without the option, default mode reuses as before.
    request.arguments = &[];
    assert!(receipt_store(&request).is_some());
    assert!(matches!(receipts_refused(&request), Status::Off));
    assert!(store_settings("test tools", &request, None, 1 << 30, 1 << 30).is_some());
    // The opt-in policy keeps its own store namespace and never uses receipts.
    request.arguments = &arguments;
    request.solver_policy = crate::SolverPolicy::RememberedBest;
    assert!(receipt_store(&request).is_none());
    assert!(matches!(receipts_refused(&request), Status::Off));
    let policy = (crate::supervise::SolverPolicy::Select, "manifest");
    assert!(store_settings("test tools", &request, Some(policy), 1 << 30, 1 << 30).is_some());
    std::fs::remove_dir_all(project)?;
    Ok(())
}

/// The evidence's unwind settings follow the driver: the manifest's Kani
/// flags under Sail's `--unwind`, and nothing Sail cannot read (#854).
#[test]
fn unwind_settings_follow_the_manifest_kani_flags() -> Result<(), Box<dyn std::error::Error>> {
    use sail_api::bounded::BoundSource::{Argument, Configuration};
    let project = directory()?;
    let manifest = project.join("Cargo.toml");
    let with = |text: &str, argument: Option<u32>| -> std::io::Result<crate::UnwindSettings> {
        std::fs::write(&manifest, text)?;
        Ok(super::unwind_settings(&project, argument))
    };
    let known = |unwind, default_unwind| crate::UnwindSettings {
        unwind,
        default_unwind,
        established: true,
    };
    assert_eq!(with("[package]\nname = \"p\"\n", None)?, known(None, None));
    assert_eq!(
        with("[package]\nname = \"p\"\n", Some(4))?,
        known(Some((4, Argument)), None)
    );
    // All three tables, `[kani.flags]` over the package's over the workspace's.
    assert_eq!(
        with(
            "[workspace.metadata.kani.flags]\nunwind = \"2\"\ndefault-unwind = \"9\"\n\
             [package.metadata.kani.flags]\nunwind = \"5\"\n",
            None
        )?,
        known(Some((5, Configuration)), Some(9))
    );
    assert_eq!(
        with(
            "[package.metadata.kani.flags]\nunwind = \"5\"\n[kani.flags]\nunwind = [\"6\", \"7\"]\n",
            None
        )?,
        known(Some((7, Configuration)), None)
    );
    assert_eq!(
        with("[kani.flags]\ndefault-unwind = \"3\"\n", None)?,
        known(None, Some(3))
    );
    // Sail's `--unwind` follows the manifest's flags, so it wins.
    assert_eq!(
        with(
            "[kani.flags]\nunwind = \"5\"\ndefault-unwind = \"3\"\n",
            Some(8)
        )?,
        known(Some((8, Argument)), Some(3))
    );
    // Values the driver would refuse, CBMC arguments that can set the bound
    // themselves, and an unreadable manifest establish nothing.
    for text in [
        "[kani.flags]\nunwind = 5\n",
        "[kani.flags]\nunwind = \"five\"\n",
        "[kani.flags]\ndefault-unwind = [3]\n",
        "[kani.flags]\ncbmc-args = [\"--unwind\", \"2\"]\n",
        "[kani.flags\n",
    ] {
        assert_eq!(
            with(text, Some(4))?,
            crate::UnwindSettings::unknown(),
            "{text}"
        );
    }
    // A manifest that changes during the run leaves the bound unknown.
    let before = with("[kani.flags]\nunwind = \"5\"\n", None)?;
    assert_eq!(super::settled(before, &project, None), before);
    std::fs::write(&manifest, "[kani.flags]\nunwind = \"6\"\n")?;
    assert_eq!(
        super::settled(before, &project, None),
        crate::UnwindSettings::unknown()
    );
    // A receipt hit keeps the settings read before its lookup only while the
    // manifest the receipt binds still has them.
    let hit = || Box::new(replay_attempt(project.clone(), true));
    let before = with("[kani.flags]\nunwind = \"5\"\n", None)?;
    assert_eq!(hit().settled(before, &project, None).unwind, before);
    std::fs::write(&manifest, "[kani.flags]\nunwind = \"6\"\n")?;
    assert_eq!(
        hit().settled(before, &project, None).unwind,
        crate::UnwindSettings::unknown()
    );
    std::fs::remove_dir_all(project)?;
    Ok(())
}

/// A single-harness run of a name two crates define refuses with
/// `SAIL6314`, naming both crates, before the missing GOTO path of a lone
/// harness can turn it into a supervision refusal (#853).
#[test]
fn a_single_harness_run_of_a_shared_name_refuses_as_a_collision()
-> Result<(), Box<dyn std::error::Error>> {
    let parent = directory()?;
    let project = directory()?;
    let capture = directory()?;
    let cancel = AtomicBool::new(false);
    let target = Target::acquire(&parent, &project, "tools", Duration::from_secs(1), &cancel)?;
    let harnesses = vec!["proofs::check".to_owned()];
    let request = Request {
        project: &project,
        cargo_home: &project,
        harnesses: &harnesses,
        unwind: None,
        jobs: None,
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
    let record = |crate_name: &str| {
        serde_json::json!({
            "pretty_name": "proofs::check",
            "crate_name": crate_name,
            "goto_file": format!("/target/{crate_name}.out"),
        })
    };
    let mut attempt = replay_attempt(capture.clone(), false);
    attempt.export = serde_json::to_vec(&serde_json::json!({
        "metadata": {"version": "1.0", "kani_version": "0.68.0"},
        "tools": {"kani": "0.68.0", "cbmc": "6.11.0 (cbmc-6.11.0)"},
        "harness_metadata": [record("pilot"), record("copilot")],
    }))?;
    let refusal = admit_single(&target, &request, &attempt, &cancel)
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(refusal.contains("SAIL6314"), "{refusal}");
    assert!(!refusal.contains("SAIL6340"), "{refusal}");
    assert!(refusal.contains("(`copilot`, `pilot`)"), "{refusal}");
    // One harness of the name is not a collision.
    attempt.export = serde_json::to_vec(&serde_json::json!({
        "harness_metadata": [record("pilot")],
    }))?;
    let refusal = admit_single(&target, &request, &attempt, &cancel)
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(!refusal.contains("SAIL6314"), "{refusal}");
    drop(target);
    for path in [parent, project, capture] {
        std::fs::remove_dir_all(path)?;
    }
    Ok(())
}
