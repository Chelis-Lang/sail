//! The Kani tool supervisor against scripted stand-ins for the real `cbmc`
//! and `goto-instrument` (ADR 0182). Forwarded bytes and exit statuses must be
//! the real tool's; the evidence must show every fault.
#![cfg(target_os = "linux")]

use std::io::Write as _;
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
        fault_substitute: None,
    };
    let bin = supervise::prepare(
        &directory,
        Path::new(env!("CARGO_BIN_EXE_sail-kani-supervise")),
        &config,
    )?;
    supervise::write_cgroup(
        &directory,
        &Cgroup::Unavailable {
            reason: "test".into(),
        },
    )?;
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

#[test]
fn parser_allocation_failure_preserves_the_forwarded_bytes_and_tool_exit()
-> Result<(), Box<dyn std::error::Error>> {
    let run = setup("parser-memory", r#"cat "$COMPLETE"; exit 0"#, 60_000)?;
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
        60_000,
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
fn outside_a_sail_run_the_real_binary_replaces_the_stand_in()
-> Result<(), Box<dyn std::error::Error>> {
    let run = setup("plain", r#"cat "$COMPLETE"; exit 10"#, 60_000)?;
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
    let run = setup("cut", cut, 60_000)?;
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
    let run = setup("signal", r#"cat "$COMPLETE"; kill -KILL $$"#, 60_000)?;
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

#[test]
fn sails_deadline_kills_a_hang_and_its_descendants() -> Result<(), Box<dyn std::error::Error>> {
    let run = setup("hang", "sleep 1000 & exec sleep 1000", 1_000)?;
    let started = std::time::Instant::now();
    let output = run.command("cbmc", true).output()?;
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
    assert_eq!(output.status.signal(), Some(9));
    let record = run.one()?;
    assert!(record.deadline_fired, "{record:?}");
    assert_eq!(record.leftover_processes, Some(1));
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

#[test]
fn left_processes_and_goto_instrument_failures_are_recorded()
-> Result<(), Box<dyn std::error::Error>> {
    let run = setup(
        "left",
        "sleep 1000 >/dev/null 2>&1 & echo instrumented; exit 0",
        60_000,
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
    let run = setup("setup", r#"cat "$COMPLETE"; exit 0"#, 60_000)?;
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
#[test]
fn a_delegated_leaf_enforces_memory_and_records_the_kill() -> Result<(), Box<dyn std::error::Error>>
{
    let supervisor = Path::new(env!("CARGO_BIN_EXE_sail-kani-supervise"));
    if let Err(reason) = supervise::launch::available(supervisor) {
        eprintln!("skipped: {reason}");
        return Ok(());
    }
    let hog = "head -c 400000000 /dev/zero | tail > /dev/null; cat \"$COMPLETE\"; exit 0";
    let run = setup_with("oom", hog, 60_000, 64 << 20)?;
    let driver = run.root.join("driver");
    std::fs::write(
        &driver,
        "#!/bin/bash\ncbmc --json-ui \"$GOTO\" >/dev/null\necho \"cbmc $?\"\n",
    )?;
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755))?;
    let mut command = supervise::launch::command(supervisor, &run.directory, &driver, 1 << 30)?;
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
    assert_eq!(String::from_utf8_lossy(&output.stdout), "cbmc 137\n");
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
