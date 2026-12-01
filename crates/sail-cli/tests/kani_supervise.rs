//! The Kani tool supervisor against scripted stand-ins for the real `cbmc`
//! and `goto-instrument` (ADR 0182). Forwarded bytes and exit statuses must be
//! the real tool's; the evidence must show every fault.
//!
//! The unix suite runs on Linux and macOS. Tests that need a delegated
//! cgroup scope, or Linux's address-space limit, are Linux-only; the `macos`
//! module tests process-group supervision and sampled memory (ADR 0196).
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sail_kani::supervise::{self, Cgroup, Config, Memory, Record};

const COMPLETE: &str = r#"[
  {"program": "CBMC 6.11.0 (cbmc-6.11.0)"},
  {"result": [
    {"description": "a", "property": "h.assertion.1", "status": "SUCCESS"},
    {"description": "r", "property": "h.reachability_check.1", "status": "FAILURE"}
  ]},
  {"cProverStatus": "success"}
]
"#;

struct Run {
    root: PathBuf,
    real: PathBuf,
    directory: PathBuf,
    bin: PathBuf,
    goto: PathBuf,
}

fn setup(name: &str, script: &str, deadline_ms: u64) -> Result<Run, Box<dyn std::error::Error>> {
    setup_with(name, script, deadline_ms, 1 << 30)
}

fn setup_with(
    name: &str,
    script: &str,
    deadline_ms: u64,
    memory: u64,
) -> Result<Run, Box<dyn std::error::Error>> {
    setup_full(name, script, deadline_ms, memory, false)
}

fn setup_full(
    name: &str,
    script: &str,
    deadline_ms: u64,
    memory: u64,
    store: bool,
) -> Result<Run, Box<dyn std::error::Error>> {
    setup_timed(name, script, deadline_ms, memory, store, None)
}

/// Sail's deadline for a test that never means to reach it. It counts from
/// setup, and macOS can stall a fresh exec for tens of seconds under load, so
/// it is far beyond any such stall.
const UNREACHED_DEADLINE_MS: u64 = 600_000;

fn setup_timed(
    name: &str,
    script: &str,
    deadline_ms: u64,
    memory: u64,
    store: bool,
    harness_timeout_ms: Option<u64>,
) -> Result<Run, Box<dyn std::error::Error>> {
    let state = Cgroup::Unavailable {
        reason: "test".into(),
    };
    setup_state(
        name,
        script,
        deadline_ms,
        memory,
        store,
        harness_timeout_ms,
        &state,
    )
}

fn setup_state(
    name: &str,
    script: &str,
    deadline_ms: u64,
    memory: u64,
    store: bool,
    harness_timeout_ms: Option<u64>,
    state: &Cgroup,
) -> Result<Run, Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("sail-kani-sup-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("real"))?;
    let real = root.join("real");
    for tool in supervise::TOOLS {
        let path = real.join(tool);
        std::fs::write(&path, format!("#!/bin/bash\n{script}\n"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::write(root.join("complete.json"), COMPLETE)?;
    let goto = root.join("harness.out");
    std::fs::write(&goto, b"goto program bytes")?;
    let directory = root.join("supervision");
    let config = Config {
        kind: supervise::CONFIG_KIND.into(),
        version: 1,
        deadline_unix_ms: now_ms() + deadline_ms,
        harness_memory_max: memory,
        budget: 4 << 30,
        headroom_percent: 115,
        priors: std::collections::BTreeMap::new(),
        solver_policy: None,
        capture_checks: false,
        fault_substitute: None,
        store: store.then(|| supervise::store::Settings {
            root: root.join("store").to_string_lossy().into_owned(),
            namespace: "default".into(),
            tools: "test-tools".into(),
            max_bytes: 1 << 30,
            harness_timeout_ms: None,
        }),
        harness_timeout_ms,
    };
    let bin = supervise::prepare(
        &directory,
        Path::new(env!("CARGO_BIN_EXE_sail-kani-supervise")),
        &config,
    )?;
    supervise::write_cgroup(&directory, state)?;
    Ok(Run {
        root,
        real,
        directory,
        bin,
        goto,
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(0))
}

impl Run {
    fn command(&self, tool: &str, supervised: bool) -> Command {
        let mut command = Command::new(self.bin.join(tool));
        command
            .arg("--json-ui")
            .arg(&self.goto)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("COMPLETE", self.root.join("complete.json"))
            .env(supervise::ENV_REAL_BIN, &self.real)
            .stdin(Stdio::null());
        if supervised {
            command.env(supervise::ENV_DIRECTORY, &self.directory);
        }
        command
    }

    #[cfg(target_os = "linux")]
    fn delegated_cbmc(
        &self,
        unwind: Option<u32>,
    ) -> Result<std::process::Output, Box<dyn std::error::Error>> {
        let supervisor = Path::new(env!("CARGO_BIN_EXE_sail-kani-supervise"));
        let driver = self.root.join("driver");
        std::fs::write(
            &driver,
            format!(
                "#!/bin/bash\n{WAIT_FOR_SEED}if [[ -n \"$TEST_UNWIND\" ]]; then exec cbmc --json-ui \"$GOTO\" --unwind \"$TEST_UNWIND\"; fi\nexec cbmc --json-ui \"$GOTO\"\n"
            ),
        )?;
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755))?;
        let mut command =
            supervise::launch::command(supervisor, &self.directory, &driver, 4 << 30, 1)?;
        command.env_clear();
        supervise::launch::session(&mut command);
        let output = command
            .env(
                "TEST_UNWIND",
                unwind.map_or_else(String::new, |unwind| unwind.to_string()),
            )
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
            .env("GOTO", &self.goto)
            .env("COMPLETE", self.root.join("complete.json"))
            .env(supervise::ENV_REAL_BIN, &self.real)
            .env(supervise::ENV_DIRECTORY, &self.directory)
            .stdin(Stdio::null())
            .output()?;
        assert_eq!(supervise::launch::clean(&self.directory), Some(0));
        Ok(output)
    }

    fn records(&self) -> Result<Vec<Record>, Box<dyn std::error::Error>> {
        let mut records = Vec::new();
        for entry in std::fs::read_dir(supervise::records(&self.directory))? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                records.push(serde_json::from_slice(&std::fs::read(path)?)?);
            }
        }
        Ok(records)
    }

    fn one(&self) -> Result<Record, Box<dyn std::error::Error>> {
        let mut records = self.records()?;
        assert_eq!(records.len(), 1, "{records:?}");
        Ok(records.remove(0))
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_scope_launcher_requires_delegation_evidence_before_starting_the_driver()
-> Result<(), Box<dyn std::error::Error>> {
    let run = setup("failed-scope", "exit 0", 30_000)?;
    let absent = run.root.join("missing-supervision-directory");
    let marker = run.root.join("driver-started");
    let result = Command::new(env!("CARGO_BIN_EXE_sail-kani-supervise"))
        .arg("launch")
        .arg(&absent)
        .args(["--", "/usr/bin/touch"])
        .arg(&marker)
        .output()?;
    assert_eq!(result.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&result.stderr).contains("SAIL6341"));
    assert!(
        !marker.exists(),
        "the driver ran without delegation evidence"
    );
    assert!(supervise::read_cgroup(&absent).is_none());
    Ok(())
}

/// Linux only: macOS does not enforce an address-space limit.
#[cfg(target_os = "linux")]
#[test]
fn parser_allocation_failure_preserves_the_forwarded_bytes_and_tool_exit()
-> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write as _;
    let run = setup(
        "parser-memory",
        r#"cat "$COMPLETE"; exit 0"#,
        UNREACHED_DEADLINE_MS,
    )?;
    let input = run.root.join("complete.json");
    let mut file = std::fs::File::create(&input)?;
    file.write_all(br#"[{"messageText":""#)?;
    let block = vec![b'x'; 1 << 20];
    for _ in 0..70 {
        file.write_all(&block)?;
    }
    file.write_all(br#""},{"result":[]},{"cProverStatus":"success"}]"#)?;
    drop(file);

    let tool = run.command("cbmc", true);
    let result = Command::new("/bin/bash")
        .args(["-c", "ulimit -c 0; ulimit -v 98304 && exec \"$@\"", "limit"])
        .arg(tool.get_program())
        .args(tool.get_args())
        .env_clear()
        .envs(
            tool.get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        )
        .output()?;
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(result.stderr.as_slice(), b"");
    assert!(
        result.stdout == std::fs::read(&input)?,
        "forwarded bytes differ"
    );
    let record = run.one()?;
    assert!(record.finished);
    let output = record.output.ok_or("missing output observation")?;
    assert!(output.forwarded && output.ended && !output.complete);
    assert!(
        output
            .problems
            .iter()
            .any(|text| text.contains("the output parser failed"))
    );
    Ok(())
}

#[test]
fn forwards_exact_bytes_and_status_and_records_complete_evidence()
-> Result<(), Box<dyn std::error::Error>> {
    let run = setup(
        "complete",
        r#"cat "$COMPLETE"; echo err >&2; exit 0"#,
        UNREACHED_DEADLINE_MS,
    )?;
    let output = run.command("cbmc", true).output()?;
    assert_eq!(output.stdout, COMPLETE.as_bytes());
    assert_eq!(output.stderr, b"err\n");
    assert_eq!(output.status.code(), Some(0));
    let record = run.one()?;
    assert!(record.finished && record.supervised, "{record:?}");
    assert_eq!(record.memory, Some(Memory::Unavailable));
    assert_eq!(record.exit_code, Some(0));
    assert_eq!(record.leftover_processes, Some(0));
    assert!(record.goto_sha256.is_some());
    let observed = record.output.ok_or("no output evidence")?;
    assert!(observed.complete, "{observed:?}");
    assert_eq!(observed.bytes, COMPLETE.len() as u64);
    assert_eq!((observed.results, observed.shown), (Some(2), Some(1)));
    assert_eq!(observed.checks_sha256, None);
    let verdict = supervise::verdict::Supervision::load(&run.directory).judge(&run.goto, Some(1));
    assert!(verdict.clean(), "{verdict:?}");
    // The supervision verdict reconciles against the reported check count.
    assert!(
        !supervise::verdict::Supervision::load(&run.directory)
            .judge(&run.goto, Some(2))
            .clean()
    );
    Ok(())
}

#[test]
fn ordinary_capture_fingerprints_hidden_checks_without_changing_the_stream()
-> Result<(), Box<dyn std::error::Error>> {
    let capture = |name, bytes: &str| -> Result<_, Box<dyn std::error::Error>> {
        let run = setup(
            name,
            r#"cat "$COMPLETE"; echo err >&2; exit 0"#,
            UNREACHED_DEADLINE_MS,
        )?;
        let path = run.directory.join("config.json");
        let mut config: Config = serde_json::from_slice(&std::fs::read(&path)?)?;
        config.capture_checks = true;
        std::fs::write(path, serde_json::to_vec(&config)?)?;
        std::fs::write(run.root.join("complete.json"), bytes)?;
        let output = run.command("cbmc", true).output()?;
        assert_eq!(output.stdout, bytes.as_bytes());
        assert_eq!(output.stderr, b"err\n");
        assert_eq!(output.status.code(), Some(0));
        let observed = run.one()?.output.ok_or("no output evidence")?;
        assert!(observed.complete);
        assert_eq!((observed.results, observed.shown), (Some(2), Some(1)));
        assert!(
            supervise::verdict::Supervision::load(&run.directory)
                .judge(&run.goto, Some(1))
                .clean()
        );
        observed
            .checks_sha256
            .ok_or_else(|| "missing full-check fingerprint".into())
    };
    let ordinary = capture("capture-full", COMPLETE)?;
    let changed_hidden = COMPLETE.replace(
        r#""description": "r""#,
        r#""description": "hidden check changed""#,
    );
    assert_ne!(
        ordinary,
        capture("capture-hidden-changed", &changed_hidden)?
    );
    Ok(())
}

/// Small output is parsed in the stand-in and large output by the separate
/// parser; either way the driver gets the exact bytes and status, and the
/// record carries the same observation of the same document.
#[test]
fn small_and_large_output_are_observed_alike() -> Result<(), Box<dyn std::error::Error>> {
    let run = setup(
        "sizes",
        r#"cat "$COMPLETE"; exit 10"#,
        UNREACHED_DEADLINE_MS,
    )?;
    let small = r#"[{"result":[{"description":"a","property":"h.assertion.1","status":"FAILURE"}]},{"cProverStatus":"failure"}]"#;
    // Padding inside one message keeps the document's results the same.
    let large = small.replacen(
        '[',
        &format!(
            r#"[{{"messageText":"{}","messageType":"STATUS-MESSAGE"}},"#,
            "x".repeat(5 << 20)
        ),
        1,
    );
    let mut observed = Vec::new();
    for text in [small.to_owned(), large] {
        std::fs::write(run.root.join("complete.json"), &text)?;
        let output = run.command("cbmc", true).output()?;
        assert!(output.stdout == text.as_bytes(), "forwarded bytes differ");
        assert_eq!(output.status.code(), Some(10));
        let record = run.one()?;
        for entry in std::fs::read_dir(supervise::records(&run.directory))? {
            std::fs::remove_file(entry?.path())?;
        }
        let output = record.output.ok_or("no output evidence")?;
        assert!(output.complete, "{output:?}");
        assert_eq!(output.bytes, text.len() as u64);
        observed.push((
            output.cprover_status,
            output.results,
            output.shown,
            output.statuses,
        ));
    }
    assert_eq!(observed[0], observed[1]);
    Ok(())
}

/// `goto-instrument` reads no CBMC-only configuration and hashes neither its
/// input nor its arguments; `cbmc` still does both.
#[test]
fn goto_instrument_skips_cbmc_only_hashing() -> Result<(), Box<dyn std::error::Error>> {
    let run = setup("cheap", "echo instrumented; exit 0", UNREACHED_DEADLINE_MS)?;
    let output = run.command("goto-instrument", true).output()?;
    assert_eq!(output.stdout, b"instrumented\n");
    let record = run.one()?;
    assert!(record.supervised && record.finished, "{record:?}");
    assert_eq!(record.goto_sha256, None);
    assert_eq!(record.argv_sha256, "");
    assert_eq!(record.argv, ["--json-ui", &run.goto.to_string_lossy()]);
    assert_eq!(record.exit_code, Some(0));
    assert_eq!(record.leftover_processes, Some(0));
    Ok(())
}

#[test]
fn outside_a_sail_run_the_real_binary_replaces_the_stand_in()
-> Result<(), Box<dyn std::error::Error>> {
    let run = setup(
        "plain",
        r#"cat "$COMPLETE"; exit 10"#,
        UNREACHED_DEADLINE_MS,
    )?;
    let output = run.command("cbmc", false).output()?;
    assert_eq!(output.stdout, COMPLETE.as_bytes());
    assert_eq!(output.status.code(), Some(10));
    assert_eq!(run.records()?.len(), 0);
    Ok(())
}

#[test]
fn truncated_results_with_a_failing_exit_are_incomplete() -> Result<(), Box<dyn std::error::Error>>
{
    let cut = r#"printf '[{"result": []}, {"messageText": "Out of memory", "messageType": "ERROR"}]\n'; exit 6"#;
    let run = setup("cut", cut, UNREACHED_DEADLINE_MS)?;
    let output = run.command("cbmc", true).output()?;
    assert_eq!(output.status.code(), Some(6));
    let record = run.one()?;
    assert_eq!(record.exit_code, Some(6));
    assert!(!record.output.as_ref().is_some_and(|output| output.complete));
    assert!(
        !supervise::verdict::Supervision::load(&run.directory)
            .judge(&run.goto, Some(0))
            .clean()
    );
    Ok(())
}

#[test]
fn a_signal_after_complete_results_is_mirrored_and_recorded()
-> Result<(), Box<dyn std::error::Error>> {
    let run = setup(
        "signal",
        r#"cat "$COMPLETE"; kill -KILL $$"#,
        UNREACHED_DEADLINE_MS,
    )?;
    let output = run.command("cbmc", true).output()?;
    assert_eq!(output.stdout, COMPLETE.as_bytes());
    assert_eq!(output.status.signal(), Some(9));
    let record = run.one()?;
    assert_eq!((record.exit_code, record.signal), (None, Some(9)));
    assert!(record.output.as_ref().is_some_and(|output| output.complete));
    let verdict = supervise::verdict::Supervision::load(&run.directory).judge(&run.goto, Some(1));
    assert!(
        verdict.message().is_some_and(|m| m.contains("signal 9")),
        "{verdict:?}"
    );
    Ok(())
}

/// Whether a process recorded by a test script in `name` still runs.
fn still_running(run: &Run, name: &str) -> Result<bool, Box<dyn std::error::Error>> {
    let pid = std::fs::read_to_string(run.root.join(name))?;
    Ok(Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()?
        .success())
}

/// A descendant for a deadline test: a marked `perl` that sleeps, started in
/// the background by a shell that then records its pid in `ready`. A
/// recorded pid proves the descendant was forked.
const READY_DESCENDANT: &str =
    r#"R=${COMPLETE%/*}; (exec perl -e 'sleep 1000' sail-test-marker "$R") & echo $! > "$R/ready""#;

/// Whether any marked descendant of `run` still runs.
fn marked_running(run: &Run) -> Result<bool, Box<dyn std::error::Error>> {
    let pattern = format!("sail-test-marker {}", run.root.display());
    Ok(Command::new("pgrep")
        .args(["-f", &pattern])
        .stdout(Stdio::null())
        .status()?
        .success())
}

/// Run a deadline test's `cbmc` until its descendant existed before the
/// deadline fired. The descendant's existence is the test's precondition:
/// a slow first start (macOS can stall a fresh exec for tens of seconds)
/// can let the deadline fire first, and then the run is set up again with a
/// longer deadline. Fails if the descendant never existed.
fn with_ready_descendant(
    name: &str,
    script: &str,
) -> Result<(Run, std::process::Output, std::time::Duration), Box<dyn std::error::Error>> {
    for (attempt, deadline_ms) in [1_000, 5_000, 20_000].into_iter().enumerate() {
        let run = setup(&format!("{name}-{attempt}"), script, deadline_ms)?;
        let started = std::time::Instant::now();
        let output = run.command("cbmc", true).output()?;
        let elapsed = started.elapsed();
        let ready = std::fs::read_to_string(run.root.join("ready")).unwrap_or_default();
        if ready.trim().parse::<u32>().is_ok() {
            return Ok((run, output, elapsed));
        }
        assert!(
            !marked_running(&run)?,
            "a descendant that never recorded itself still runs"
        );
    }
    Err(format!("{name}: the descendant never started before the deadline").into())
}

#[test]
fn sails_deadline_kills_a_hang_and_its_descendants() -> Result<(), Box<dyn std::error::Error>> {
    let script = format!("{READY_DESCENDANT}; exec sleep 1000");
    let (run, output, elapsed) = with_ready_descendant("hang", &script)?;
    assert!(elapsed < std::time::Duration::from_secs(30));
    assert_eq!(output.status.signal(), Some(9));
    let record = run.one()?;
    assert!(record.deadline_fired, "{record:?}");
    // Linux kills the tool and finds the orphan as a leftover; macOS's
    // deadline freezes and kills the whole group, which leaves nothing.
    let expected = u64::from(cfg!(target_os = "linux"));
    assert_eq!(record.leftover_processes, Some(expected));
    // The descendant existed and is gone.
    assert!(!still_running(&run, "ready")?);
    assert!(!marked_running(&run)?);
    let verdict = supervise::verdict::Supervision::load(&run.directory).judge(&run.goto, None);
    assert!(
        matches!(
            verdict,
            supervise::verdict::Verdict::NoClaim {
                outcome: sail_api::bounded::Outcome::Timeout,
                ..
            }
        ),
        "{verdict:?}"
    );
    Ok(())
}

/// Run a hanging `cbmc` stand-in under Kani's harness timeout and kill it
/// with `SIGKILL` after `kill_after`, as the driver does on timeout.
fn killed_by_the_driver(
    name: &str,
    harness_timeout_ms: u64,
    kill_after: std::time::Duration,
) -> Result<Run, Box<dyn std::error::Error>> {
    use std::os::unix::process::CommandExt as _;
    // Sail's deadline counts from setup and must not fire before the
    // driver's kill, even when macOS stalls the stand-in's first exec.
    let run = setup_timed(
        name,
        "exec sleep 900",
        UNREACHED_DEADLINE_MS,
        1 << 30,
        false,
        Some(harness_timeout_ms),
    )?;
    let mut child = run
        .command("cbmc", true)
        .stdout(Stdio::null())
        .process_group(0)
        .spawn()?;
    // Count from the stand-in's first record, not from a slow first start
    // (macOS can stall a fresh exec for tens of seconds under load).
    let started = std::time::Instant::now();
    while run.records().map_or(true, |records| records.is_empty())
        && started.elapsed() < std::time::Duration::from_secs(120)
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::thread::sleep(kill_after);
    let killed = Command::new("kill")
        .args(["-KILL", &child.id().to_string()])
        .status();
    let status = child.wait()?;
    // Then the rest of the group: the real tool the stand-in left.
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .status();
    assert!(killed?.success());
    assert_eq!(status.signal(), Some(9));
    Ok(run)
}

#[test]
fn kanis_harness_timeout_kill_is_a_timeout_not_a_crash() -> Result<(), Box<dyn std::error::Error>> {
    let run = killed_by_the_driver("kani-timeout", 1_000, std::time::Duration::from_secs(2))?;
    let record = run.one()?;
    assert!(!record.finished, "{record:?}");
    let supervision = supervise::verdict::Supervision::load(&run.directory);
    let verdict = supervision.judge_reported(&run.goto, None, true);
    assert!(
        matches!(
            verdict,
            supervise::verdict::Verdict::NoClaim {
                outcome: sail_api::bounded::Outcome::Timeout,
                ..
            }
        ),
        "{verdict:?}"
    );
    // Without the driver's own timeout report it stays a crash.
    let unreported = supervision.judge(&run.goto, None);
    assert!(
        matches!(
            unreported,
            supervise::verdict::Verdict::NoClaim {
                outcome: sail_api::bounded::Outcome::Crash,
                ..
            }
        ),
        "{unreported:?}"
    );
    Ok(())
}

#[test]
fn a_kill_before_kanis_harness_timeout_stays_a_crash() -> Result<(), Box<dyn std::error::Error>> {
    let run = killed_by_the_driver(
        "kani-early-kill",
        60_000,
        std::time::Duration::from_millis(500),
    )?;
    let verdict =
        supervise::verdict::Supervision::load(&run.directory).judge_reported(&run.goto, None, true);
    assert!(
        matches!(
            verdict,
            supervise::verdict::Verdict::NoClaim {
                outcome: sail_api::bounded::Outcome::Crash,
                ..
            }
        ),
        "{verdict:?}"
    );
    Ok(())
}

#[test]
fn left_processes_and_goto_instrument_failures_are_recorded()
-> Result<(), Box<dyn std::error::Error>> {
    let run = setup(
        "left",
        "sleep 1000 >/dev/null 2>&1 & echo instrumented; exit 0",
        UNREACHED_DEADLINE_MS,
    )?;
    let output = run.command("goto-instrument", true).output()?;
    assert_eq!(output.stdout, b"instrumented\n");
    assert_eq!(output.status.code(), Some(0));
    let record = run.one()?;
    assert_eq!(record.tool, "goto-instrument");
    assert_eq!(record.leftover_processes, Some(1));
    assert!(record.output.is_none());
    Ok(())
}

#[test]
fn failed_setup_runs_the_real_binary_unsupervised() -> Result<(), Box<dyn std::error::Error>> {
    let run = setup("setup", r#"cat "$COMPLETE"; exit 0"#, UNREACHED_DEADLINE_MS)?;
    std::fs::remove_file(run.directory.join("config.json"))?;
    let output = run.command("cbmc", true).output()?;
    assert_eq!(output.stdout, COMPLETE.as_bytes());
    assert_eq!(output.status.code(), Some(0));
    let record = run.one()?;
    assert!(!record.supervised && record.finished, "{record:?}");
    assert!(
        !supervise::verdict::Supervision::load(&run.directory)
            .judge(&run.goto, Some(1))
            .clean()
    );
    Ok(())
}

/// With a delegated user scope (skipped where none can be made, as in the CI
/// container): the CBMC process's own leaf enforces its memory limit, and the
/// kill is recorded as out of memory.
#[cfg(target_os = "linux")]
#[test]
fn a_delegated_leaf_enforces_memory_and_records_the_kill() -> Result<(), Box<dyn std::error::Error>>
{
    delegated_oom(0, 64 << 20)?;
    delegated_oom(1, 64 << 20)?;
    // The kernel keeps `memory.max` in whole pages: a limit that is not a
    // multiple of the page size (as the default budget often is) reads back
    // rounded down, and the seed's leaf must still check out.
    delegated_oom(1, (64 << 20) + 1)
}

/// A driver prologue that waits (up to two seconds) until the spawner has a
/// seed inside its leaf, so a test exercises the seeded start.
#[cfg(target_os = "linux")]
const WAIT_FOR_SEED: &str = r#"cg=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup); root=${cg%/driver}
for i in $(seq 200); do [[ -n "$(cat "$root"/cbmc-z*/cgroup.procs 2>/dev/null)" ]] && break; sleep 0.01; done
"#;

/// A tool prologue that records which leaf the real tool runs in.
#[cfg(target_os = "linux")]
const RECORD_LEAF: &str = r#"[[ "$(basename "$0")" == cbmc ]] && sed -n 's/^0::.*\///p' /proc/self/cgroup >> "$LEAF_LOG""#;

/// The leaves the real `cbmc` ran in, and whether each was the expected kind:
/// a seed's (`cbmc-z<n>`) with a spawner, the stand-in's own otherwise.
#[cfg(target_os = "linux")]
fn assert_leaves(run: &Run, seeds: usize, count: usize) -> Result<(), Box<dyn std::error::Error>> {
    let log = std::fs::read_to_string(run.root.join("leaves"))?;
    let leaves: Vec<&str> = log.lines().collect();
    assert_eq!(leaves.len(), count, "{leaves:?}");
    for leaf in leaves {
        assert!(leaf.starts_with("cbmc-"), "{leaf}");
        assert_eq!(leaf.starts_with("cbmc-z"), seeds > 0, "{leaf}");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn delegated_oom(seeds: usize, memory: u64) -> Result<(), Box<dyn std::error::Error>> {
    let supervisor = Path::new(env!("CARGO_BIN_EXE_sail-kani-supervise"));
    if let Err(reason) = supervise::launch::available(supervisor) {
        eprintln!("skipped: {reason}");
        return Ok(());
    }
    let hog = format!(
        "{RECORD_LEAF}\nhead -c 400000000 /dev/zero | tail > /dev/null; cat \"$COMPLETE\"; exit 0"
    );
    let run = setup_with(
        &format!("oom{seeds}-{memory}"),
        &hog,
        UNREACHED_DEADLINE_MS,
        memory,
    )?;
    let driver = run.root.join("driver");
    std::fs::write(
        &driver,
        format!(
            "#!/bin/bash\n{WAIT_FOR_SEED}cbmc --json-ui \"$GOTO\" >/dev/null\necho \"cbmc $?\"\n"
        ),
    )?;
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755))?;
    let mut command =
        supervise::launch::command(supervisor, &run.directory, &driver, 1 << 30, seeds)?;
    command.env_clear();
    supervise::launch::session(&mut command);
    let output = command
        .env("PATH", format!("{}:/usr/bin:/bin", run.bin.display()))
        .env("GOTO", &run.goto)
        .env("COMPLETE", run.root.join("complete.json"))
        .env("LEAF_LOG", run.root.join("leaves"))
        .env(supervise::ENV_REAL_BIN, &run.real)
        .env(supervise::ENV_DIRECTORY, &run.directory)
        .stdin(Stdio::null())
        .output()?;
    assert_eq!(String::from_utf8_lossy(&output.stdout), "cbmc 137\n");
    assert_leaves(&run, seeds, 1)?;
    assert!(matches!(
        supervise::read_cgroup(&run.directory),
        Some(Cgroup::Delegated { .. })
    ));
    let record = run.one()?;
    assert_eq!(record.memory, Some(Memory::Cgroup));
    assert!(record.oom_kill_events.unwrap_or(0) >= 1, "{record:?}");
    assert_eq!(record.signal, Some(9));
    assert!(
        record.memory_peak_bytes.unwrap_or(0) >= 60 << 20,
        "{record:?}"
    );
    let verdict = supervise::verdict::Supervision::load(&run.directory).judge(&run.goto, Some(1));
    assert!(
        matches!(
            verdict,
            supervise::verdict::Verdict::NoClaim {
                outcome: sail_api::bounded::Outcome::OutOfMemory,
                ..
            }
        ),
        "{verdict:?}"
    );
    assert_eq!(supervise::launch::clean(&run.directory), Some(0));
    Ok(())
}

/// With a delegated user scope (skipped where none can be made):
/// `goto-instrument` runs in the driver's leaf with no leaf of its own, its
/// leftovers are still found and killed, and `cbmc` keeps its own leaf. The
/// forwarded bytes, statuses and verdict are those of a leaf per process.
#[cfg(target_os = "linux")]
#[test]
fn goto_instrument_shares_the_driver_leaf_and_cbmc_keeps_its_own()
-> Result<(), Box<dyn std::error::Error>> {
    let supervisor = Path::new(env!("CARGO_BIN_EXE_sail-kani-supervise"));
    if let Err(reason) = supervise::launch::available(supervisor) {
        eprintln!("skipped: {reason}");
        return Ok(());
    }
    let script = r#"if [[ "$(basename "$0")" == goto-instrument ]]; then
  sleep 1000 >/dev/null 2>&1 &
  echo instrumented; exit 0
fi
cat "$COMPLETE"; exit 0"#;
    let run = setup("shared-leaf", script, UNREACHED_DEADLINE_MS)?;
    let driver = run.root.join("driver");
    std::fs::write(
        &driver,
        "#!/bin/bash
goto-instrument --json-ui \"$GOTO\"\necho \"gi $?\"\ncbmc --json-ui \"$GOTO\"\necho \"cbmc $?\"\n",
    )?;
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755))?;
    let mut command = supervise::launch::command(supervisor, &run.directory, &driver, 4 << 30, 1)?;
    command.env_clear();
    supervise::launch::session(&mut command);
    let output = command
        .env("PATH", format!("{}:/usr/bin:/bin", run.bin.display()))
        .env("GOTO", &run.goto)
        .env("COMPLETE", run.root.join("complete.json"))
        .env(supervise::ENV_REAL_BIN, &run.real)
        .env(supervise::ENV_DIRECTORY, &run.directory)
        .stdin(Stdio::null())
        .output()?;
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("instrumented\ngi 0\n{COMPLETE}cbmc 0\n")
    );
    assert!(matches!(
        supervise::read_cgroup(&run.directory),
        Some(Cgroup::Delegated { .. })
    ));
    let mut records = run.records()?;
    records.sort_by(|a, b| a.tool.cmp(&b.tool));
    let [cbmc, instrument] = records.as_slice() else {
        return Err(format!("{records:?}").into());
    };
    assert_eq!(instrument.tool, "goto-instrument");
    assert_eq!(instrument.memory, Some(Memory::DriverLeaf));
    assert_eq!(instrument.leftover_processes, Some(1));
    assert_eq!(instrument.exit_code, Some(0));
    assert!(
        instrument.supervised && instrument.finished,
        "{instrument:?}"
    );
    assert_eq!(cbmc.memory, Some(Memory::Cgroup));
    assert_eq!((cbmc.oom_events, cbmc.oom_kill_events), (Some(0), Some(0)));
    assert!(cbmc.output.as_ref().is_some_and(|output| output.complete));
    // A leftover makes the harness no-claim, exactly as with a leaf of its own.
    assert!(
        !supervise::verdict::Supervision::load(&run.directory)
            .judge(&run.goto, Some(1))
            .clean()
    );
    assert_eq!(supervise::launch::clean(&run.directory), Some(0));
    Ok(())
}

/// Every entry file in a test run's store.
fn entries(run: &Run) -> usize {
    let Ok(shards) = std::fs::read_dir(
        run.root
            .join("store")
            .join(format!("v{}", supervise::store::VERSION)),
    ) else {
        return 0;
    };
    shards
        .flatten()
        .filter(|shard| shard.file_name().len() == 2)
        .filter_map(|shard| std::fs::read_dir(shard.path()).ok())
        .map(Iterator::count)
        .sum()
}

/// The real tool counts its runs in `runs`.
const COUNTED: &str = r#"echo run >> "$COMPLETE.runs""#;

fn runs(run: &Run) -> usize {
    std::fs::read_to_string(run.root.join("complete.json.runs"))
        .map_or(0, |text| text.lines().count())
}

fn store_outcome(record: &Record) -> Option<supervise::StoreOutcome> {
    record.store.as_ref().map(|store| store.outcome.clone())
}

#[cfg(target_os = "linux")]
#[test]
fn a_clean_run_is_stored_then_replayed_byte_for_byte() -> Result<(), Box<dyn std::error::Error>> {
    if let Err(reason) =
        supervise::launch::available(Path::new(env!("CARGO_BIN_EXE_sail-kani-supervise")))
    {
        eprintln!("skipped: {reason}");
        return Ok(());
    }
    let script = format!(r#"{COUNTED}; cat "$COMPLETE"; echo warning >&2; exit 0"#);
    let run = setup_full("store", &script, UNREACHED_DEADLINE_MS, 1 << 30, true)?;
    let first = run.delegated_cbmc(None)?;
    assert_eq!(runs(&run), 1);
    assert_eq!(entries(&run), 1, "{:?}", run.records()?);
    let second = run.delegated_cbmc(None)?;
    assert_eq!(runs(&run), 1, "the replay ran no cbmc");
    assert_eq!(second.stdout, first.stdout);
    assert_eq!(second.stdout, COMPLETE.as_bytes());
    assert_eq!(second.stderr, b"warning\n");
    assert_eq!(second.status.code(), Some(0));
    let mut records = run.records()?;
    records.sort_by_key(|record| record.started_unix_ms);
    assert_eq!(records.len(), 2);
    assert_eq!(
        store_outcome(&records[0]),
        Some(supervise::StoreOutcome::Stored)
    );
    assert_eq!(
        store_outcome(&records[1]),
        Some(supervise::StoreOutcome::Replayed)
    );
    assert_eq!(
        records[0].store.as_ref().map(|s| &s.key),
        records[1].store.as_ref().map(|s| &s.key)
    );
    // The replay's evidence is judged by the same rule, and passes.
    std::fs::remove_file(
        supervise::records(&run.directory).join(format!("cbmc-{}.json", records[0].pid)),
    )?;
    let verdict = supervise::verdict::Supervision::load(&run.directory).judge(&run.goto, Some(1));
    assert!(verdict.clean() && verdict.replayed(), "{verdict:?}");
    // Changed GOTO bytes are another key: the real tool runs.
    std::fs::write(&run.goto, b"another goto program")?;
    let third = run.delegated_cbmc(None)?;
    assert_eq!(runs(&run), 2);
    assert_eq!(third.stdout, COMPLETE.as_bytes());
    assert_eq!(entries(&run), 2);
    // So does another argv.
    let fourth = run.delegated_cbmc(Some(3))?;
    assert_eq!(runs(&run), 3);
    assert_eq!(fourth.status.code(), Some(0));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_damaged_entry_is_a_miss_and_the_real_tool_runs() -> Result<(), Box<dyn std::error::Error>> {
    if let Err(reason) =
        supervise::launch::available(Path::new(env!("CARGO_BIN_EXE_sail-kani-supervise")))
    {
        eprintln!("skipped: {reason}");
        return Ok(());
    }
    let script = format!(r#"{COUNTED}; cat "$COMPLETE"; exit 0"#);
    let run = setup_full("damaged", &script, UNREACHED_DEADLINE_MS, 1 << 30, true)?;
    run.delegated_cbmc(None)?;
    let shard = std::fs::read_dir(
        run.root
            .join("store")
            .join(format!("v{}", supervise::store::VERSION)),
    )?
    .flatten()
    .find(|shard| shard.file_name().len() == 2)
    .ok_or("no shard")?;
    let entry = std::fs::read_dir(shard.path())?
        .flatten()
        .next()
        .ok_or("no entry")?;
    let mut bytes = std::fs::read(entry.path())?;
    let last = bytes.len() - 2;
    bytes[last] ^= 0x20;
    std::fs::write(entry.path(), bytes)?;
    let again = run.delegated_cbmc(None)?;
    assert_eq!(runs(&run), 2);
    assert_eq!(again.stdout, COMPLETE.as_bytes());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn no_fault_is_ever_stored() -> Result<(), Box<dyn std::error::Error>> {
    let supervisor = Path::new(env!("CARGO_BIN_EXE_sail-kani-supervise"));
    if let Err(reason) = supervise::launch::available(supervisor) {
        eprintln!("skipped: {reason}");
        return Ok(());
    }
    let faults = [
        // Results cut, then CBMC's out-of-memory error and exit 6.
        r#"printf '[{"result": []}, {"messageText": "Out of memory", "messageType": "ERROR"}]\n'; exit 6"#,
        // Complete results, then SIGKILL.
        r#"cat "$COMPLETE"; kill -KILL $$"#,
        // Complete results with an exit that contradicts them.
        r#"cat "$COMPLETE"; exit 10"#,
        // A hang that Sail's deadline ends.
        r#"cat "$COMPLETE"; sleep 30"#,
        // Complete results, then a process left behind.
        r#"cat "$COMPLETE"; (sleep 30 &) ; exit 0"#,
    ];
    for (index, fault) in faults.iter().enumerate() {
        let script = format!("{COUNTED}; {fault}");
        let run = setup_full(&format!("fault-{index}"), &script, 1_500, 1 << 30, true)?;
        run.delegated_cbmc(None)?;
        assert_eq!(entries(&run), 0, "fault {index} was stored");
        let record = run.one()?;
        assert_eq!(
            store_outcome(&record),
            Some(supervise::StoreOutcome::NotStored),
            "fault {index}: {record:?}"
        );
        let config_path = run.directory.join("config.json");
        let mut config: Config = serde_json::from_slice(&std::fs::read(&config_path)?)?;
        config.deadline_unix_ms = now_ms() + 1_500;
        std::fs::write(config_path, serde_json::to_vec(&config)?)?;
        run.delegated_cbmc(None)?;
        assert_eq!(runs(&run), 2, "fault {index} was replayed");
    }
    Ok(())
}

#[test]
fn goto_instrument_is_never_stored() -> Result<(), Box<dyn std::error::Error>> {
    let script = format!("{COUNTED}; exit 0");
    let run = setup_full("instrument", &script, UNREACHED_DEADLINE_MS, 1 << 30, true)?;
    run.command("goto-instrument", true).output()?;
    run.command("goto-instrument", true).output()?;
    assert_eq!(runs(&run), 2);
    assert_eq!(entries(&run), 0);
    assert!(run.records()?.iter().all(|record| record.store.is_none()));
    Ok(())
}

/// A delegated run with the spawner (skipped where no scope can be made):
/// every `cbmc` starts from a seed already in its leaf, gets the exact
/// arguments, environment, working directory and standard input, and its
/// bytes and status reach the driver unchanged; a fault after the start is
/// still observed (leftovers, Sail's deadline) and no claim.
#[cfg(target_os = "linux")]
#[test]
fn seeded_cbmc_keeps_every_observation() -> Result<(), Box<dyn std::error::Error>> {
    let supervisor = Path::new(env!("CARGO_BIN_EXE_sail-kani-supervise"));
    if let Err(reason) = supervise::launch::available(supervisor) {
        eprintln!("skipped: {reason}");
        return Ok(());
    }
    let script = format!(
        r#"{RECORD_LEAF}
case "$MODE" in
  echo) printf '%s|' "$0" "$@" "$PWD" "$EXTRA" "$(ulimit -Sn)" "$(umask)" >&2; head -c 5 >&2; cat "$COMPLETE"; exit 10 ;;
  left) sleep 1000 >/dev/null 2>&1 & cat "$COMPLETE"; exit 0 ;;
  hang) sleep 1000 & exec sleep 1000 ;;
esac"#
    );
    for (mode, deadline) in [("echo", 60_000), ("left", 60_000), ("hang", 2_000)] {
        let run = setup(&format!("seeded-{mode}"), &script, deadline)?;
        let driver = run.root.join("driver");
        std::fs::write(
            &driver,
            format!(
                "#!/bin/bash\n{WAIT_FOR_SEED}cd \"$WORK\" && ulimit -S -n 777 && umask 027 && echo input | cbmc --json-ui \"$GOTO\" 'two words' ''\necho \"cbmc $?\"\n"
            ),
        )?;
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755))?;
        let work = run.root.join("work dir");
        std::fs::create_dir_all(&work)?;
        let mut command =
            supervise::launch::command(supervisor, &run.directory, &driver, 4 << 30, 2)?;
        command.env_clear();
        supervise::launch::session(&mut command);
        let output = command
            .env("PATH", format!("{}:/usr/bin:/bin", run.bin.display()))
            .env("GOTO", &run.goto)
            .env("MODE", mode)
            .env("WORK", &work)
            .env("EXTRA", "kept")
            .env("COMPLETE", run.root.join("complete.json"))
            .env("LEAF_LOG", run.root.join("leaves"))
            .env(supervise::ENV_REAL_BIN, &run.real)
            .env(supervise::ENV_DIRECTORY, &run.directory)
            .stdin(Stdio::null())
            .output()?;
        assert_leaves(&run, 1, 1)?;
        let record = run.one()?;
        assert_eq!(record.memory, Some(Memory::Cgroup), "{record:?}");
        assert!(record.supervised, "{record:?}");
        let verdict =
            supervise::verdict::Supervision::load(&run.directory).judge(&run.goto, Some(1));
        match mode {
            "echo" => {
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout),
                    format!("{COMPLETE}cbmc 10\n")
                );
                assert_eq!(
                    String::from_utf8_lossy(&output.stderr),
                    format!(
                        "{}|--json-ui|{}|two words||{}|kept|777|0027|input",
                        run.real.join("cbmc").display(),
                        run.goto.display(),
                        work.display()
                    )
                );
                assert_eq!(record.exit_code, Some(10));
                assert_eq!(record.leftover_processes, Some(0));
                assert_eq!(
                    (record.oom_events, record.oom_kill_events),
                    (Some(0), Some(0))
                );
                assert!(record.output.as_ref().is_some_and(|output| output.complete));
            }
            "left" => {
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout),
                    format!("{COMPLETE}cbmc 0\n")
                );
                assert_eq!(record.leftover_processes, Some(1), "{record:?}");
                assert!(!verdict.clean(), "{verdict:?}");
            }
            _ => {
                assert_eq!(String::from_utf8_lossy(&output.stdout), "cbmc 137\n");
                assert!(record.deadline_fired, "{record:?}");
                assert_eq!(record.signal, Some(9));
                // The deadline kills the whole leaf, the descendant too, as
                // for a leaf the stand-in made itself.
                assert_eq!(record.leftover_processes, Some(0), "{record:?}");
                assert!(
                    matches!(
                        verdict,
                        supervise::verdict::Verdict::NoClaim {
                            outcome: sail_api::bounded::Outcome::Timeout,
                            ..
                        }
                    ),
                    "{verdict:?}"
                );
            }
        }
        assert_eq!(supervise::launch::clean(&run.directory), Some(0));
    }
    Ok(())
}

/// A finished seeded run, its driver's output and the `cbmc` record.
#[cfg(target_os = "linux")]
type Seeded = (Run, std::process::Output, Record);

/// The common part of the seeded tests below: a delegated run with one seed
/// whose driver waits for it, runs `prologue`, then `cbmc` once, and the
/// cbmc stand-in's own record.
#[cfg(target_os = "linux")]
fn seeded_run(
    name: &str,
    script: &str,
    prologue: &str,
    store: bool,
    fault: Option<&str>,
) -> Result<Option<Seeded>, Box<dyn std::error::Error>> {
    let supervisor = Path::new(env!("CARGO_BIN_EXE_sail-kani-supervise"));
    if let Err(reason) = supervise::launch::available(supervisor) {
        eprintln!("skipped: {reason}");
        return Ok(None);
    }
    let run = setup_full(
        name,
        &format!("{RECORD_LEAF}\n{script}"),
        UNREACHED_DEADLINE_MS,
        1 << 30,
        store,
    )?;
    if let Some(fault) = fault {
        let substitute = run.root.join("substitute");
        std::fs::write(&substitute, format!("#!/bin/bash\n{fault}\n"))?;
        std::fs::set_permissions(&substitute, std::fs::Permissions::from_mode(0o755))?;
        let path = run.directory.join("config.json");
        let mut config: Config = serde_json::from_slice(&std::fs::read(&path)?)?;
        config.fault_substitute = Some(substitute.to_string_lossy().into_owned());
        std::fs::write(path, serde_json::to_vec(&config)?)?;
    }
    let driver = run.root.join("driver");
    std::fs::write(
        &driver,
        format!(
            "#!/bin/bash\n{WAIT_FOR_SEED}{prologue}\ncbmc --json-ui \"$GOTO\"\necho \"cbmc $?\"\n"
        ),
    )?;
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755))?;
    let mut command = supervise::launch::command(supervisor, &run.directory, &driver, 4 << 30, 1)?;
    command.env_clear();
    supervise::launch::session(&mut command);
    let output = command
        .env("PATH", format!("{}:/usr/bin:/bin", run.bin.display()))
        .env("GOTO", &run.goto)
        .env("COMPLETE", run.root.join("complete.json"))
        .env("LEAF_LOG", run.root.join("leaves"))
        .env("WORK", run.root.join("work"))
        .env(supervise::ENV_REAL_BIN, &run.real)
        .env(supervise::ENV_DIRECTORY, &run.directory)
        .stdin(Stdio::null())
        .output()?;
    let record = run.one()?;
    Ok(Some((run, output, record)))
}

#[cfg(target_os = "linux")]
fn leaves(run: &Run) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    Ok(std::fs::read_to_string(run.root.join("leaves"))?
        .lines()
        .map(str::to_owned)
        .collect())
}

/// The spawner dies while a seeded `cbmc` runs: the tool's status is lost,
/// which is no claim, even with complete results and exit 0, and nothing is
/// stored.
#[cfg(target_os = "linux")]
#[test]
fn a_spawner_killed_mid_run_loses_the_status_and_makes_no_claim()
-> Result<(), Box<dyn std::error::Error>> {
    // A seeded tool's parent is the spawner.
    let script = r#"cat "$COMPLETE"; kill -KILL $PPID; sleep 0.2; exit 0"#;
    let Some((run, output, record)) = seeded_run("spawner-killed", script, "", true, None)? else {
        return Ok(());
    };
    assert!(leaves(&run)?.iter().all(|leaf| leaf.starts_with("cbmc-z")));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{COMPLETE}cbmc 137\n")
    );
    assert!(record.output.as_ref().is_some_and(|output| output.complete));
    assert_eq!(
        (record.exit_code, record.signal),
        (None, None),
        "{record:?}"
    );
    assert_eq!(
        store_outcome(&record),
        Some(supervise::StoreOutcome::NotStored),
        "{record:?}"
    );
    assert_eq!(entries(&run), 0);
    let verdict = supervise::verdict::Supervision::load(&run.directory).judge(&run.goto, Some(1));
    assert!(!verdict.clean(), "{verdict:?}");
    let _ = supervise::launch::clean(&run.directory);
    Ok(())
}

/// A stand-in whose inherited scheduling differs from the seed's (here the
/// driver reniced itself after the spawner started) does not use the seed:
/// `cbmc` runs in a leaf of its own with the stand-in's niceness.
#[cfg(target_os = "linux")]
#[test]
fn a_seed_with_other_inherited_attributes_is_not_used() -> Result<(), Box<dyn std::error::Error>> {
    let script = r#"cut -d' ' -f19 /proc/self/stat > "$LEAF_LOG.nice"; cat "$COMPLETE"; exit 0"#;
    let Some((run, output, record)) = seeded_run(
        "reniced",
        script,
        "renice -n 5 -p $$ >/dev/null",
        false,
        None,
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{COMPLETE}cbmc 0\n")
    );
    let leaves = leaves(&run)?;
    assert_eq!(leaves.len(), 1);
    assert!(
        leaves[0].starts_with("cbmc-") && !leaves[0].starts_with("cbmc-z"),
        "{leaves:?}"
    );
    assert_eq!(
        std::fs::read_to_string(run.root.join("leaves.nice"))?.trim(),
        "5"
    );
    assert!(record.supervised, "{record:?}");
    assert_eq!(supervise::launch::clean(&run.directory), Some(0));
    Ok(())
}

/// A seed claimed but not used (here the stand-in's working directory was
/// removed, so it cannot hand one over) is emptied out of its leaf and the
/// tool starts on the old path in that same checked leaf, supervised.
#[cfg(target_os = "linux")]
#[test]
fn a_seed_not_handed_the_tool_falls_back_in_its_leaf() -> Result<(), Box<dyn std::error::Error>> {
    let script = r#"cat /proc/$PPID/comm > "$LEAF_LOG.parent"; cat "$COMPLETE"; exit 0"#;
    let prologue = r#"mkdir -p "$WORK" && cd "$WORK" && rmdir "$WORK""#;
    let Some((run, output, record)) = seeded_run("unused-seed", script, prologue, false, None)?
    else {
        return Ok(());
    };
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{COMPLETE}cbmc 0\n")
    );
    let leaves = leaves(&run)?;
    assert_eq!(leaves.len(), 1);
    assert!(leaves[0].starts_with("cbmc-z"), "{leaves:?}");
    // The stand-in, not the spawner, started it.
    assert_eq!(
        std::fs::read_to_string(run.root.join("leaves.parent"))?.trim(),
        "cbmc"
    );
    assert!(record.supervised, "{record:?}");
    assert_eq!(record.exit_code, Some(0));
    assert_eq!(record.leftover_processes, Some(0));
    let verdict = supervise::verdict::Supervision::load(&run.directory).judge(&run.goto, Some(1));
    assert!(verdict.clean(), "{verdict:?}");
    assert_eq!(supervise::launch::clean(&run.directory), Some(0));
    Ok(())
}

/// The fault arm's substitute starts from a seed too, so the CBMC-boundary
/// faults exercise the seeded start: complete results then `SIGKILL` is a
/// crash and nothing is stored.
#[cfg(target_os = "linux")]
#[cfg(feature = "kani-fault-injection")]
#[test]
fn a_fault_substitute_starts_from_a_seed() -> Result<(), Box<dyn std::error::Error>> {
    let fault = r#""$SAIL_KANI_FAULT_REAL" "$@"; kill -KILL $$"#;
    let Some((run, output, record)) = seeded_run(
        "fault-seeded",
        r#"cat "$COMPLETE"; exit 0"#,
        "",
        true,
        Some(fault),
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{COMPLETE}cbmc 137\n")
    );
    // The real tool the substitute ran was in the seed's leaf.
    let leaves = leaves(&run)?;
    assert_eq!(leaves.len(), 1, "{leaves:?}");
    assert!(leaves[0].starts_with("cbmc-z"), "{leaves:?}");
    assert!(record.fault_substituted && record.supervised, "{record:?}");
    assert_eq!(record.signal, Some(9));
    assert_eq!(entries(&run), 0);
    let verdict = supervise::verdict::Supervision::load(&run.directory).judge(&run.goto, Some(1));
    assert!(!verdict.clean(), "{verdict:?}");
    assert_eq!(supervise::launch::clean(&run.directory), Some(0));
    Ok(())
}

/// macOS process-group supervision and sampled memory (ADR 0196).
#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use sail_api::bounded::Outcome;
    use supervise::verdict::{Supervision, Verdict};

    const LIMIT: u64 = 64 << 20;

    fn sampled(name: &str, script: &str, store: bool) -> Result<Run, Box<dyn std::error::Error>> {
        setup_state(
            name,
            script,
            UNREACHED_DEADLINE_MS,
            LIMIT,
            store,
            None,
            &Cgroup::Sampled {
                interval_ms: supervise::SAMPLE_INTERVAL_MS,
                limit: LIMIT,
            },
        )
    }

    fn outcome(verdict: &Verdict) -> Option<Outcome> {
        match verdict {
            Verdict::NoClaim { outcome, .. } => Some(*outcome),
            Verdict::Clean { .. } => None,
        }
    }

    /// Print the complete document from `perl` itself, so the tool is perl.
    const PRINT: &str = "open my $f, q(<), $ENV{COMPLETE}; print <$f>;";

    #[test]
    fn a_clean_sampled_run_is_clean_and_names_its_group() -> Result<(), Box<dyn std::error::Error>>
    {
        let run = sampled("mac-clean", r#"cat "$COMPLETE"; exit 0"#, false)?;
        let output = run.command("cbmc", true).output()?;
        assert_eq!(output.stdout, COMPLETE.as_bytes());
        let record = run.one()?;
        assert_eq!(record.memory, Some(Memory::Sampled));
        assert_eq!(record.process_group, Some(record.pid));
        assert_eq!(
            (record.oom_events, record.oom_kill_events),
            (Some(0), Some(0))
        );
        assert_eq!(record.leftover_processes, Some(0));
        assert!(record.memory_peak_bytes.is_some_and(|peak| peak > 0));
        let verdict = Supervision::load(&run.directory).judge(&run.goto, Some(1));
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
        Ok(())
    }

    #[test]
    fn a_footprint_hog_is_killed_and_out_of_memory() -> Result<(), Box<dyn std::error::Error>> {
        let hog = "exec perl -e 'my $x = q(a) x (512 << 20); sleep 60;'";
        let run = sampled("mac-hog", hog, false)?;
        let started = std::time::Instant::now();
        let output = run.command("cbmc", true).output()?;
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
        assert_eq!(output.status.signal(), Some(9));
        let record = run.one()?;
        assert_eq!(record.oom_kill_events, Some(1), "{record:?}");
        assert_eq!(record.oom_events, Some(1));
        let verdict = Supervision::load(&run.directory).judge(&run.goto, Some(1));
        assert_eq!(outcome(&verdict), Some(Outcome::OutOfMemory), "{verdict:?}");
        Ok(())
    }

    /// A spike over the limit that ends before a sample, in a run that then
    /// completes and exits 0, is caught by the tool's lifetime peak.
    #[test]
    fn a_fast_spike_over_the_limit_is_out_of_memory() -> Result<(), Box<dyn std::error::Error>> {
        let spike = format!("exec perl -e '{{ my $x = q(a) x (256 << 20); }} {PRINT} exit 0;'");
        let run = sampled("mac-spike", &spike, false)?;
        let output = run.command("cbmc", true).output()?;
        let record = run.one()?;
        // A sample can land inside the spike and end the tree; otherwise the
        // tool exits 0 and its lifetime peak reports the spike. Either is
        // out of memory.
        if record.oom_kill_events == Some(1) {
            assert_eq!(output.status.signal(), Some(9));
            assert_eq!(record.oom_events, Some(1));
        } else {
            assert_eq!(output.status.code(), Some(0));
            assert_eq!(output.stdout, COMPLETE.as_bytes());
            assert_eq!(
                (record.oom_events, record.oom_kill_events),
                (Some(1), Some(0))
            );
        }
        let verdict = Supervision::load(&run.directory).judge(&run.goto, Some(1));
        assert_eq!(outcome(&verdict), Some(Outcome::OutOfMemory), "{verdict:?}");
        Ok(())
    }

    /// A descendant that leaves the group with `setsid` under a live parent
    /// is found by fork tracking, killed and counted.
    #[test]
    fn a_setsid_daemon_is_tracked_and_counted() -> Result<(), Box<dyn std::error::Error>> {
        let daemon = format!(
            "exec perl -e 'use POSIX; if (fork() == 0) {{ POSIX::setsid(); open my $p, q(>), \"$ENV{{COMPLETE}}.child\"; print $p $$; close $p; sleep 60; exit 0 }} sleep 1; {PRINT} exit 0;'"
        );
        let run = sampled("mac-setsid", &daemon, false)?;
        let output = run.command("cbmc", true).output()?;
        assert_eq!(output.status.code(), Some(0));
        let record = run.one()?;
        assert!(record.supervised, "{record:?}");
        assert_eq!(record.leftover_processes, Some(1));
        assert!(!still_running(&run, "complete.json.child")?);
        assert!(
            !Supervision::load(&run.directory)
                .judge(&run.goto, Some(1))
                .clean()
        );
        Ok(())
    }

    /// A child that exited unreaped is no leftover.
    #[test]
    fn an_exited_orphan_is_not_counted() -> Result<(), Box<dyn std::error::Error>> {
        let zombie =
            format!("exec perl -e 'if (fork() == 0) {{ exit 0 }} sleep 1; {PRINT} exit 0;'");
        let run = sampled("mac-zombie", &zombie, false)?;
        run.command("cbmc", true).output()?;
        let record = run.one()?;
        assert_eq!(record.leftover_processes, Some(0), "{record:?}");
        assert!(
            Supervision::load(&run.directory)
                .judge(&run.goto, Some(1))
                .clean()
        );
        Ok(())
    }

    /// A spike between samples in a descendant the tool waits for is out of
    /// memory: the reaped tree's resident peak reports it.
    #[test]
    fn a_waited_for_descendants_spike_is_out_of_memory() -> Result<(), Box<dyn std::error::Error>> {
        let script = r#"perl -e '{ my $x = q(a) x (256 << 20); }'; cat "$COMPLETE"; exit 0"#;
        for attempt in 0..3 {
            let run = sampled(&format!("mac-child-spike-{attempt}"), script, false)?;
            let output = run.command("cbmc", true).output()?;
            let record = run.one()?;
            // A sample inside the spike ends the tree; otherwise the run
            // completes and the peak reports the spike. Either is out of memory.
            if record.oom_kill_events == Some(1) {
                assert_eq!(output.status.signal(), Some(9));
            } else {
                assert_eq!(output.status.code(), Some(0));
                assert_eq!(output.stdout, COMPLETE.as_bytes());
            }
            assert_eq!(record.oom_events, Some(1), "{record:?}");
            assert!(record.memory_peak_bytes.is_some_and(|peak| peak > LIMIT));
            let verdict = Supervision::load(&run.directory).judge(&run.goto, Some(1));
            assert_eq!(outcome(&verdict), Some(Outcome::OutOfMemory), "{verdict:?}");
        }
        Ok(())
    }

    /// A compiled fork-and-exit chain: each member forks its successor and
    /// exits at once, for `argv[1]` seconds. Compiled C, as perl forks too
    /// slowly to outrun a sweep.
    fn compile_chain(name: &str) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        const CHAIN: &str = "#include <stdlib.h>\n#include <time.h>\n#include <unistd.h>\n\
            int main(int argc, char **argv) { time_t end = time(0) + (argc > 1 ? atoi(argv[1]) : 4); \
            while (time(0) < end) { pid_t pid = fork(); if (pid < 0) _exit(1); \
            if (pid > 0) _exit(0); } return 0; }\n";
        let build = std::env::temp_dir().join(format!("sail-kani-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&build)?;
        std::fs::write(build.join("chain.c"), CHAIN)?;
        let compiled = Command::new("cc")
            .args(["-O2", "-o"])
            .arg(build.join("chain"))
            .arg(build.join("chain.c"))
            .status()?;
        assert!(compiled.success());
        Ok(build.join("chain"))
    }

    /// End `run`'s marked chain, which no sweep may have stopped.
    fn end_chain(run: &super::Run) -> Result<(), Box<dyn std::error::Error>> {
        let pattern = format!("sail-test-marker {}", run.root.display());
        // The chain forks a new process each step, so a listing-then-kill
        // `pkill` can miss it until it ends by itself. Its members stay in
        // the stand-in's group, which the group kill reaches at once; the
        // group exists while a marked member runs, so its id is not reused.
        let group = run.one().ok().and_then(|record| record.process_group);
        let started = std::time::Instant::now();
        while super::marked_running(run)? && started.elapsed() < std::time::Duration::from_secs(300)
        {
            if let Some(group) = group {
                let _ = Command::new("kill")
                    .args(["-KILL", "--", &format!("-{group}")])
                    .status();
            }
            let _ = Command::new("pkill")
                .args(["-KILL", "-f", &pattern])
                .status();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!super::marked_running(run)?, "the chain outlived the test");
        Ok(())
    }

    /// A fork-and-exit chain left in the group, each member gone by the time
    /// a sweep reaches it, is never a clean run with no leftovers. The chain
    /// runs for a second under the tool, so fork tracking has many exited
    /// members for each sweep round to check.
    #[test]
    fn a_fork_and_exit_chain_is_never_clean() -> Result<(), Box<dyn std::error::Error>> {
        let chain = compile_chain("chain")?;
        let script = format!(
            r#"R=${{COMPLETE%/*}}; "{}" 4 sail-test-marker "$R" </dev/null >/dev/null 2>&1 & sleep 1; cat "$COMPLETE"; exit 0"#,
            chain.display()
        );
        for attempt in 0..10 {
            let run = setup(
                &format!("mac-chain-{attempt}"),
                &script,
                UNREACHED_DEADLINE_MS,
            )?;
            let output = run.command("cbmc", true).output()?;
            assert_eq!(output.stdout, COMPLETE.as_bytes());
            let record = run.one()?;
            assert_ne!(record.leftover_processes, Some(0), "{attempt}: {record:?}");
            let verdict = Supervision::load(&run.directory).judge(&run.goto, None);
            assert!(!verdict.clean(), "{attempt}: {verdict:?}");
            end_chain(&run)?;
        }
        if let Some(build) = chain.parent() {
            let _ = std::fs::remove_dir_all(build);
        }
        Ok(())
    }

    /// A fork-and-exit chain that holds the tool's standard output open
    /// keeps the stand-in only a short while after the sweep, whether the
    /// tool exits or Sail's deadline ends it, and the run is never clean.
    /// The sweep sometimes stops the chain, so each case runs four times;
    /// without the bound a run the sweep misses waits out the chain's 150 s.
    /// Time is counted from the chain's start, as macOS can stall a fresh
    /// exec for tens of seconds under load; a run whose deadline fired
    /// before the chain started is set up again with a longer deadline.
    #[test]
    fn a_chain_holding_the_output_does_not_hold_the_stand_in()
    -> Result<(), Box<dyn std::error::Error>> {
        let chain = compile_chain("held")?;
        let start = format!(
            r#"R=${{COMPLETE%/*}}; cat "$COMPLETE"; "{}" 150 sail-test-marker "$R" </dev/null 2>/dev/null & : > "$R/ready";"#,
            chain.display()
        );
        for (name, script, deadlines) in [
            ("exits", format!("{start} sleep 1; exit 0"), &[300_000][..]),
            (
                "deadline",
                format!("{start} exec sleep 1000"),
                &[5_000, 20_000, 60_000][..],
            ),
        ] {
            for attempt in 0..4 {
                let mut ran = None;
                for (retry, deadline_ms) in deadlines.iter().enumerate() {
                    let run = setup(
                        &format!("mac-held-{name}-{attempt}-{retry}"),
                        &script,
                        *deadline_ms,
                    )?;
                    let output = run.command("cbmc", true).output()?;
                    let ready = std::fs::metadata(run.root.join("ready"))
                        .and_then(|metadata| metadata.modified())
                        .ok();
                    end_chain(&run)?;
                    if let Some(ready) = ready {
                        ran = Some((run, output, ready));
                        break;
                    }
                }
                let Some((run, output, ready)) = ran else {
                    return Err(format!("{name} {attempt}: the chain never started").into());
                };
                let record = run.one()?;
                let ready_ms = ready.duration_since(std::time::UNIX_EPOCH)?.as_millis();
                let ended_ms = u128::from(record.ended_unix_ms.unwrap_or(u64::MAX));
                // Well inside the chain's 150 s.
                assert!(
                    ended_ms.saturating_sub(ready_ms) < 100_000,
                    "{name} {attempt}: {record:?}"
                );
                assert_eq!(record.deadline_fired, name == "deadline", "{record:?}");
                if name == "deadline" {
                    assert_eq!(output.status.signal(), Some(9));
                }
                // Either the sweep stopped the chain and counted it, or the
                // chain held the output and it is incomplete.
                let held = record
                    .output
                    .as_ref()
                    .is_some_and(|output| !output.complete);
                let counted = record.leftover_processes.is_some_and(|count| count > 0);
                assert!(held || counted, "{name} {attempt}: {record:?}");
                let verdict = Supervision::load(&run.directory).judge(&run.goto, None);
                assert!(!verdict.clean(), "{name} {attempt}: {verdict:?}");
            }
        }
        if let Some(build) = chain.parent() {
            let _ = std::fs::remove_dir_all(build);
        }
        Ok(())
    }

    /// Sail's deadline fired while the tool forks without pause leaves
    /// nothing: the deadline sweeps until the tree is quiet.
    #[test]
    fn a_deadline_during_a_fork_storm_leaves_nothing() -> Result<(), Box<dyn std::error::Error>> {
        let script = r#"R=${COMPLETE%/*}; while :; do perl -e 'sleep 1000' sail-test-marker "$R" >/dev/null 2>&1 & done"#;
        for attempt in 0..3 {
            let run = setup(&format!("mac-storm-{attempt}"), script, 1_000)?;
            let output = run.command("cbmc", true).output()?;
            assert_eq!(output.status.signal(), Some(9));
            let record = run.one()?;
            assert!(record.deadline_fired, "{record:?}");
            assert_eq!(record.leftover_processes, Some(0), "{attempt}: {record:?}");
            assert!(
                !super::marked_running(&run)?,
                "{attempt}: a forked process survived"
            );
        }
        Ok(())
    }

    /// A driver slow to read never loses output: the bound on a held-open
    /// stream applies only to a read that waits, not to forwarding blocked
    /// on the driver. The tool's output fits the pipes, so the tool exits
    /// and is swept while forwarding still waits for the driver.
    #[test]
    fn a_slow_driver_gets_every_byte() -> Result<(), Box<dyn std::error::Error>> {
        const BYTES: usize = 100_000;
        let script = format!(
            r#"head -c {BYTES} /dev/zero | tr '\0' a; : > "${{COMPLETE%/*}}/exited"; exit 0"#
        );
        let run = setup("mac-slow-driver", &script, UNREACHED_DEADLINE_MS)?;
        let mut child = run.command("cbmc", true).stdout(Stdio::piped()).spawn()?;
        // Wait for the tool's exit to be recorded, then longer than the bound.
        let started = std::time::Instant::now();
        while !run.root.join("exited").exists()
            && started.elapsed() < std::time::Duration::from_secs(120)
        {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(run.root.join("exited").exists(), "the tool never exited");
        std::thread::sleep(std::time::Duration::from_secs(8));
        let mut stdout = Vec::new();
        if let Some(mut pipe) = child.stdout.take() {
            std::io::Read::read_to_end(&mut pipe, &mut stdout)?;
        }
        let status = child.wait()?;
        assert_eq!(status.code(), Some(0));
        assert_eq!(stdout.len(), BYTES);
        let record = run.one()?;
        let output = record.output.as_ref();
        assert!(
            output.is_some_and(|output| output.ended
                && output.forwarded
                && output.bytes == BYTES as u64),
            "{record:?}"
        );
        Ok(())
    }

    /// Wait, with builtins only, until the descendant has been recorded.
    const AWAIT_READY: &str = r#"until [ -s "${COMPLETE%/*}/ready" ]; do :; done"#;

    /// A deadline reaches a three-level tree: nothing survives.
    #[test]
    fn the_deadline_kills_a_three_level_tree() -> Result<(), Box<dyn std::error::Error>> {
        // The tool forks a subshell that forks a subshell that forks the
        // descendant: three levels, each waiting on the next.
        let tree = format!(
            "( ( {}; wait ) & wait ) & {AWAIT_READY}; exec sleep 1000",
            super::READY_DESCENDANT
        );
        let (run, output, _) = super::with_ready_descendant("mac-tree", &tree)?;
        assert_eq!(output.status.signal(), Some(9));
        let record = run.one()?;
        assert!(record.deadline_fired);
        assert!(!still_running(&run, "ready")?);
        assert!(!super::marked_running(&run)?);
        let verdict = Supervision::load(&run.directory).judge(&run.goto, None);
        assert_eq!(outcome(&verdict), Some(Outcome::Timeout), "{verdict:?}");
        Ok(())
    }

    /// Kani's harness timeout kills only the stand-in; the run sweep finds
    /// the orphaned tool in the stand-in's recorded group.
    #[test]
    fn the_run_sweep_catches_a_killed_stand_ins_orphan() -> Result<(), Box<dyn std::error::Error>> {
        let run = setup(
            "mac-orphan",
            r#"echo $$ > "$COMPLETE.child"; exec sleep 60"#,
            UNREACHED_DEADLINE_MS,
        )?;
        let mut sweep = supervise::RunSweep::new(&run.directory);
        let mut child = run.command("cbmc", true).stdout(Stdio::null()).spawn()?;
        let marker = run.root.join("complete.json.child");
        let started = std::time::Instant::now();
        // A precondition, not a timing claim: macOS can stall a fresh exec.
        while !marker.exists() && started.elapsed() < std::time::Duration::from_secs(120) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        child.kill()?;
        child.wait()?;
        assert!(still_running(&run, "complete.json.child")?);
        // While the driver would still run, the gone stand-in's group is swept.
        let started = std::time::Instant::now();
        while still_running(&run, "complete.json.child")?
            && started.elapsed() < std::time::Duration::from_secs(10)
        {
            sweep.poll();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!still_running(&run, "complete.json.child")?);
        assert_eq!(sweep.finish(), Some(1));
        Ok(())
    }

    /// The store keeps and replays a clean sampled run, and never a fault.
    #[test]
    fn a_clean_sampled_run_is_stored_then_replayed() -> Result<(), Box<dyn std::error::Error>> {
        let script = format!(r#"{COUNTED}; cat "$COMPLETE"; echo warning >&2; exit 0"#);
        let run = sampled("mac-store", &script, true)?;
        let first = run.command("cbmc", true).output()?;
        assert_eq!(runs(&run), 1);
        assert_eq!(entries(&run), 1, "{:?}", run.records()?);
        let second = run.command("cbmc", true).output()?;
        assert_eq!(runs(&run), 1, "the replay ran no cbmc");
        assert_eq!(second.stdout, first.stdout);
        assert_eq!(second.stderr, b"warning\n");
        let records = run.records()?;
        assert!(
            records
                .iter()
                .any(|record| store_outcome(record) == Some(supervise::StoreOutcome::Replayed))
        );
        // A damaged entry is a miss: the real tool runs.
        let shard = std::fs::read_dir(
            run.root
                .join("store")
                .join(format!("v{}", supervise::store::VERSION)),
        )?
        .flatten()
        .find(|shard| shard.file_name().len() == 2)
        .ok_or("no shard")?;
        let entry = std::fs::read_dir(shard.path())?
            .flatten()
            .next()
            .ok_or("no entry")?;
        let mut bytes = std::fs::read(entry.path())?;
        let last = bytes.len() - 2;
        bytes[last] ^= 0x20;
        std::fs::write(entry.path(), bytes)?;
        let third = run.command("cbmc", true).output()?;
        assert_eq!(runs(&run), 2);
        assert_eq!(third.stdout, COMPLETE.as_bytes());
        Ok(())
    }

    #[test]
    fn no_sampled_fault_is_ever_stored() -> Result<(), Box<dyn std::error::Error>> {
        let faults = [
            r#"printf '[{"result": []}, {"messageText": "Out of memory", "messageType": "ERROR"}]\n'; exit 6"#.to_owned(),
            r#"cat "$COMPLETE"; kill -KILL $$"#.to_owned(),
            r#"cat "$COMPLETE"; exit 10"#.to_owned(),
            r#"cat "$COMPLETE"; (sleep 30 &) ; exit 0"#.to_owned(),
            format!("exec perl -e '{{ my $x = q(a) x (256 << 20); }} {PRINT} exit 0;'"),
        ];
        for (index, fault) in faults.iter().enumerate() {
            let script = format!("{COUNTED}; {fault}");
            let run = sampled(&format!("mac-fault-{index}"), &script, true)?;
            run.command("cbmc", true).output()?;
            assert_eq!(entries(&run), 0, "fault {index} was stored");
            let record = run.one()?;
            assert_eq!(
                store_outcome(&record),
                Some(supervise::StoreOutcome::NotStored),
                "fault {index}: {record:?}"
            );
        }
        Ok(())
    }

    /// Contributor fault builds: a failed fork-tracking setup makes the
    /// process unsupervised, and a failed footprint read leaves the memory
    /// events unobserved. Neither is ever clean.
    #[cfg(feature = "kani-fault-injection")]
    #[test]
    fn injected_supervision_failures_are_no_claim() -> Result<(), Box<dyn std::error::Error>> {
        for (fault, check) in [
            (
                "tracking",
                (|r: &Record| !r.supervised) as fn(&Record) -> bool,
            ),
            ("footprint", |r: &Record| r.oom_events.is_none()),
            // Without the tool's lifetime footprint, the resident peak of
            // the reaped tree is kept for the peak but observes no event.
            ("lifetime", |r: &Record| {
                r.oom_events.is_none() && r.memory_peak_bytes.is_some()
            }),
        ] {
            let run = sampled(
                &format!("mac-inject-{fault}"),
                r#"cat "$COMPLETE"; exit 0"#,
                false,
            )?;
            let output = run
                .command("cbmc", true)
                .env("SAIL_KANI_FAULT_SUPERVISION", fault)
                .output()?;
            assert_eq!(output.stdout, COMPLETE.as_bytes());
            let record = run.one()?;
            assert!(check(&record), "{fault}: {record:?}");
            assert!(
                !Supervision::load(&run.directory)
                    .judge(&run.goto, Some(1))
                    .clean(),
                "{fault}"
            );
        }
        Ok(())
    }
}
