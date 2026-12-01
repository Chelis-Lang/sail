//! The stand-in for `cbmc` and `goto-instrument`.
//!
//! Invoked by the driver by name, it runs the real binary from the staged
//! bundle (`SAIL_KANI_REAL_BIN`) with the same arguments, standard input and
//! standard error, and forwards standard output byte for byte. Only a process
//! with a GOTO input inside a Sail run (`SAIL_KANI_SUPERVISE`) is supervised;
//! anything else, such as `cbmc --version`, is replaced by the real binary.
//!
//! The forwarded stream never depends on supervision: if any setup step
//! fails, the stand-in replaces itself with the real binary and the record
//! (when it could be written) says the process was unsupervised, which makes
//! the harness no-claim. Once the real binary runs, the forwarding loop is
//! plain reads and writes on the main thread; evidence is gathered beside it.

use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Seek as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

use super::store::{self, Entry, Store};
use super::{
    Cgroup, Config, ENV_DIRECTORY, ENV_REAL_BIN, Memory, Output, RECORD_KIND, Record, SolverPolicy,
    StoreOutcome, StoreUse, records, replace, selection, unix_ms,
};

pub(super) fn run(tool: &'static str, args: &[OsString]) -> ExitCode {
    let began = Instant::now();
    let Some(bin) = std::env::var_os(ENV_REAL_BIN) else {
        let _ = writeln!(
            std::io::stderr(),
            "error[SAIL6344]: Kani tool supervisor: {ENV_REAL_BIN} is not set; it runs only inside a Sail Kani run"
        );
        return ExitCode::from(127);
    };
    let real = Path::new(&bin).join(tool);
    let regular =
        |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file());
    let goto = match (tool, store::argument_goto(args)) {
        ("cbmc", Ok(goto)) => goto.filter(|path| regular(path)).map(Path::to_path_buf),
        _ => args
            .iter()
            .filter_map(|arg| arg.to_str())
            .map(Path::new)
            .find(|path| path.extension() == Some(std::ffi::OsStr::new("out")) && regular(path))
            .map(Path::to_path_buf),
    };
    let (Some(goto), Some(directory)) = (goto, std::env::var_os(ENV_DIRECTORY)) else {
        return exec(&real, tool, args);
    };
    let directory = PathBuf::from(directory);
    let mut record = Record {
        kind: RECORD_KIND.into(),
        version: 1,
        tool: tool.into(),
        pid: std::process::id(),
        argv: copy_argv(args),
        goto_file: goto
            .canonicalize()
            .unwrap_or_else(|_| goto.clone())
            .to_string_lossy()
            .into_owned(),
        started_unix_ms: unix_ms(),
        supervised: true,
        ..Record::default()
    };
    // Only `cbmc`'s argument hash keys the store and binds a receipt's route.
    if tool == "cbmc" {
        record.argv_sha256 = argv_sha256(args);
    }
    let path = records(&directory).join(format!("{tool}-{}.json", record.pid));
    match Session::prepare(
        tool,
        real.clone(),
        args,
        &directory,
        &path,
        record.clone(),
        began,
    ) {
        Ok(session) => session.run(),
        Err(reason) => {
            // A stand-in that formed its group keeps naming it, so the run
            // still sweeps what the unsupervised tool leaves.
            #[cfg(target_os = "macos")]
            if rustix::process::getpgrp() == rustix::process::getpid() {
                record.process_group = Some(record.pid);
            }
            record.supervised = false;
            record.unsupervised.push(reason);
            record.finished = true;
            if let Ok(bytes) = serde_json::to_vec(&record) {
                let _ = replace(&path, &bytes);
            }
            exec(&real, tool, args)
        }
    }
}

/// Whether `tool` runs in a cgroup leaf of its own in a delegated run. Only
/// `cbmc` does: its memory limit, events and peak feed the verdict and the
/// store; every other tool stays in the driver's leaf (ADR 0182).
#[cfg(target_os = "linux")]
fn own_leaf(tool: &str) -> bool {
    tool == "cbmc"
}

/// The run's configuration as `tool` needs it: all of it for `cbmc`, only
/// the deadline and limits for any other tool.
fn config_for(tool: &str, directory: &Path) -> Result<Config, String> {
    if tool == "cbmc" {
        super::read_config(directory)
    } else {
        super::read_tool_config(directory)
    }
}

/// For `cbmc` under a harness timeout, leave the harness-timeout mark beside
/// the record at `path` once the timeout is due, if this stand-in still runs
/// then. On timeout the driver kills its direct child, this stand-in, with
/// `SIGKILL`, which leaves no final record; the mark is the stand-in's own
/// evidence that it was still running when the timeout came. The driver
/// starts its timer just after spawning this process, a little before
/// `began`, so the mark is due a quarter of the timeout early, at most a
/// second.
fn mark_harness_timeout(tool: &str, config: &Config, path: &Path, began: Instant) {
    let (Some(timeout_ms), "cbmc") = (config.harness_timeout_ms, tool) else {
        return;
    };
    let allowance = (timeout_ms / 4).min(1_000);
    let Some(due) = began.checked_add(Duration::from_millis(timeout_ms - allowance)) else {
        return;
    };
    let mark = path.with_extension(super::HARNESS_TIMEOUT_MARK);
    let _ = std::thread::Builder::new()
        .name("harness-timeout".into())
        .spawn(move || {
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            let _ = std::fs::write(&mark, b"");
        });
}

fn copy_argv(args: &[OsString]) -> Vec<String> {
    args.iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

fn argv_sha256(args: &[OsString]) -> String {
    let mut digest = Sha256::new();
    for arg in args {
        digest.update(arg.as_encoded_bytes());
        digest.update([0]);
    }
    format!("{:x}", digest.finalize())
}

fn exec(real: &Path, tool: &str, args: &[OsString]) -> ExitCode {
    let error = Command::new(real).arg0(tool).args(args).exec();
    let _ = writeln!(
        std::io::stderr(),
        "error[SAIL6344]: Kani tool supervisor cannot run {}: {error}",
        real.display()
    );
    ExitCode::from(127)
}

struct Session<'a> {
    tool: &'static str,
    program: PathBuf,
    real: PathBuf,
    args: &'a [OsString],
    selected_args: Option<Vec<OsString>>,
    path: PathBuf,
    record: Record,
    config: Config,
    deadline: Instant,
    #[cfg(target_os = "linux")]
    leaf: Option<super::cgroup::Leaf>,
    #[cfg(target_os = "linux")]
    home: Option<PathBuf>,
    /// A seed already inside `leaf` ([`super::zygote`]).
    #[cfg(target_os = "linux")]
    seed: Option<super::zygote::Claim>,
    ticket: Option<super::admission::Ticket>,
    plan: Plan,
}

/// What the result store does for one process (ADR 0188).
enum Plan {
    /// Not used: anything but `cbmc`, no store in the run, or a reason.
    Off(String),
    /// Run the real `cbmc`, and store its run if it is clean and completed.
    Miss {
        store: Store,
        key: String,
        reason: Option<String>,
    },
    /// Replay a stored run instead of running `cbmc`.
    Hit {
        key: String,
        entry: Box<Entry>,
        output: Box<Output>,
    },
}

/// Whether this process's standard output and error are the same file, so
/// that their relative order would be observable.
fn one_stream() -> bool {
    match (
        rustix::fs::fstat(std::io::stdout()),
        rustix::fs::fstat(std::io::stderr()),
    ) {
        (Ok(out), Ok(err)) => out.st_dev == err.st_dev && out.st_ino == err.st_ino,
        _ => true,
    }
}

/// The store's plan for a `cbmc` process: a key, then a hit that fits this
/// run's limits, or a miss. Any problem leaves the store out of this
/// process, and the real binary runs as without a store.
fn plan(
    config: &Config,
    args: &[OsString],
    record: &Record,
    deadline: Instant,
    memory_delegated: bool,
) -> Plan {
    let Some(settings) = &config.store else {
        return Plan::Off("the run does not use the store".into());
    };
    if record.fault_substituted {
        return Plan::Off("fault injection".into());
    }
    if !memory_delegated {
        return Plan::Off("memory delegation unavailable".into());
    }
    let Some(goto) = &record.goto_sha256 else {
        return Plan::Off("the GOTO input could not be hashed".into());
    };
    if one_stream() {
        return Plan::Off("standard output and standard error are one stream".into());
    }
    let path = std::env::var_os("PATH");
    let solver = match store::solver(args, path.as_deref()) {
        Ok(solver) => solver,
        Err(reason) => return Plan::Off(reason),
    };
    if solver.starts_with("external-unique:") {
        let Some(bin) = std::env::var_os(ENV_REAL_BIN) else {
            return Plan::Off("the staged tool directory could not be established".into());
        };
        if !store::bundle_kissat(Path::new(&bin), path.as_deref())
            .is_ok_and(|identity| identity == solver)
        {
            return Plan::Off(
                "CBMC used an external solver outside the authenticated bundle".into(),
            );
        }
    }
    if let Some(choice) = &record.solver_choice
        && choice.identity != solver
    {
        return Plan::Off("the selected solver identity changed before the run".into());
    }
    let key = store::key(settings, args, goto, &solver);
    let store = match Store::open(settings) {
        Ok(store) => store,
        Err(reason) => return Plan::Off(format!("store unavailable: {reason}")),
    };
    let fits = |header: &store::Header| {
        if config.solver_policy == Some(SolverPolicy::Measure)
            && !selection::fresh(header, unix_ms())
        {
            return Err("the measurement is missing or too old".into());
        }
        if let Some(choice) = &record.solver_choice
            && header.checks_sha256.as_deref() != Some(&choice.checks_sha256)
        {
            return Err("stored checks differ from the measured checks".into());
        }
        let remaining = u64::try_from(
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        store::fits(
            header,
            config.harness_memory_max.min(config.budget),
            remaining,
            settings.harness_timeout_ms,
        )
    };
    let Some(mut entry) = store.get(&key, deadline, |header| fits(header).is_ok()) else {
        return Plan::Miss {
            store,
            key,
            reason: None,
        };
    };
    let candidate = cached_output(&mut entry, deadline, config.solver_policy.is_some())
        .and_then(|output| fits(&entry.header).map(|()| output));
    match candidate {
        Ok(output) => Plan::Hit {
            key,
            entry: Box::new(entry),
            output: Box::new(output),
        },
        Err(reason) => Plan::Miss {
            store,
            key,
            reason: Some(reason),
        },
    }
}

/// Validate the already authenticated bytes without risking the forwarder.
fn cached_output(entry: &mut Entry, deadline: Instant, detailed: bool) -> Result<Output, String> {
    let input = entry
        .stdout
        .try_clone()
        .map_err(|error| error.to_string())?;
    let mut output = super::output::isolated(input, deadline, detailed)?;
    entry.stdout.rewind().map_err(|error| error.to_string())?;
    if !output.complete
        || !matches!(
            (output.cprover_status.as_deref(), entry.header.exit_code),
            (Some("success"), 0) | (Some("failure"), 10)
        )
    {
        return Err("stored CBMC output and exit do not agree".into());
    }
    if detailed && output.checks_sha256 != entry.header.checks_sha256 {
        return Err("stored per-check fingerprint does not match the bytes".into());
    }
    output.bytes = entry.header.stdout_bytes;
    output.sha256.clone_from(&entry.header.stdout_sha256);
    Ok(output)
}

/// Why a finished real run may not be stored, if it may not: every clause of
/// ADR 0182's clean evidence the stand-in can see, a completed CBMC status,
/// and a GOTO input unchanged since the key was made.
fn storable(record: &Record, goto_now: Option<&str>) -> Result<(), String> {
    if !record.supervised || !record.unsupervised.is_empty() {
        return Err("supervision was incomplete".into());
    }
    if record.fault_substituted {
        return Err("fault injection".into());
    }
    if record.deadline_fired {
        return Err("Sail's deadline fired".into());
    }
    if let Some(signal) = record.signal {
        return Err(format!("terminated by signal {signal}"));
    }
    let code = record.exit_code.ok_or("exit status not observed")?;
    if record.memory == Some(super::CONTAINED)
        && (record.oom_events != Some(0) || record.oom_kill_events != Some(0))
    {
        return Err("memory events not clean".into());
    }
    if record.leftover_processes != Some(0) {
        return Err("processes were left behind or not observed".into());
    }
    let output = record.output.as_ref().ok_or("output not observed")?;
    if !output.complete {
        return Err("output incomplete".into());
    }
    if !matches!(
        (output.cprover_status.as_deref(), code),
        (Some("success"), 0) | (Some("failure"), 10)
    ) {
        return Err("CBMC status and exit do not agree".into());
    }
    if record.memory != Some(super::CONTAINED) || record.memory_peak_bytes.is_none() {
        return Err("peak memory not observed".into());
    }
    if goto_now.is_none() || goto_now != record.goto_sha256.as_deref() {
        return Err("the GOTO input changed during the run".into());
    }
    Ok(())
}

fn store(path: &Path, record: &Record) -> Result<(), String> {
    let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
    replace(path, &bytes).map_err(|error| format!("evidence record: {error}"))
}

/// Whether the run's memory state is this host's contained mode, the only
/// one that admits the store and remembered-best.
fn contained(cgroup: &Cgroup) -> bool {
    if cfg!(target_os = "macos") {
        matches!(cgroup, Cgroup::Sampled { .. })
    } else {
        matches!(cgroup, Cgroup::Delegated { .. })
    }
}

/// The memory mode of a process outside any cgroup leaf: sampled under a
/// sampled run on macOS, otherwise unavailable.
fn leafless_memory(cgroup: &Cgroup) -> Memory {
    if cfg!(target_os = "macos") && matches!(cgroup, Cgroup::Sampled { .. }) {
        Memory::Sampled
    } else {
        Memory::Unavailable
    }
}

/// Write the first record. On macOS the stand-in names its process group in
/// it and only then forms the group, so no tool ever runs in a group the run
/// cannot find (ADR 0196).
fn first_store(path: &Path, record: &mut Record) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        record.process_group = Some(record.pid);
    }
    store(path, record)?;
    #[cfg(target_os = "macos")]
    rustix::process::setpgid(None, None)
        .map_err(|error| format!("cannot form a process group: leftovers unobserved: {error}"))?;
    Ok(())
}

fn hash(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 20];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => digest.update(&buffer[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(format!("{:x}", digest.finalize()))
}

fn instant_of(unix: u64) -> Instant {
    let now = unix_ms();
    Instant::now() + Duration::from_millis(unix.saturating_sub(now))
}

fn original_arguments(record: &mut Record, args: &[OsString]) {
    if record.solver_choice.take().is_some() {
        record.argv = copy_argv(args);
        record.argv_sha256 = argv_sha256(args);
    }
}

fn plan_solver(
    args: &[OsString],
    record: &mut Record,
    choice: Option<(Vec<OsString>, super::SolverChoice)>,
    mut plan: impl FnMut(&[OsString], &Record) -> Plan,
) -> (Option<Vec<OsString>>, Plan) {
    if let Some((chosen, choice)) = choice {
        record.argv = copy_argv(&chosen);
        record.argv_sha256 = argv_sha256(&chosen);
        record.solver_choice = Some(choice);
        let selected_plan = plan(&chosen, record);
        if !matches!(selected_plan, Plan::Off(_)) {
            return (Some(chosen), selected_plan);
        }
        original_arguments(record, args);
    }
    (None, plan(args, record))
}

fn plan_cbmc(
    config: &Config,
    args: &[OsString],
    record: &mut Record,
    real: &Path,
    deadline: Instant,
    memory_delegated: bool,
) -> (Option<Vec<OsString>>, Plan) {
    if memory_delegated && config.solver_policy == Some(SolverPolicy::Select) {
        let choice = real
            .parent()
            .and_then(|bin| selection::choose(config, args, record, bin, deadline));
        return plan_solver(args, record, choice, |args, record| {
            plan(config, args, record, deadline, memory_delegated)
        });
    }
    (None, plan(config, args, record, deadline, memory_delegated))
}

fn check_selected_binding(
    record: &mut Record,
    args: &[OsString],
    real: &Path,
    path: Option<&OsStr>,
) {
    let Some(choice) = record.solver_choice.as_ref() else {
        return;
    };
    let solver = real
        .parent()
        .and_then(|bin| selection::pinned_solver(&choice.name, args, bin, path));
    let error = if solver.as_deref() != Some(choice.identity.as_str())
        || record.argv_sha256 != argv_sha256(args)
    {
        "the selected solver identity or argv changed during the run"
    } else {
        let digest = store::argument_goto(args)
            .ok()
            .flatten()
            .filter(|input| {
                std::fs::symlink_metadata(input).is_ok_and(|metadata| metadata.is_file())
            })
            .and_then(|input| input.canonicalize().ok())
            .filter(|input| input == Path::new(&record.goto_file))
            .and_then(|input| hash(&input));
        if digest.is_some() && digest == record.goto_sha256 {
            return;
        }
        "the selected solver's positional GOTO input changed during the run"
    };
    record.supervised = false;
    record.unsupervised.push(format!("SAIL6381: {error}"));
}

/// The leaf, the cgroup to return to and the claimed seed.
#[cfg(target_os = "linux")]
type CbmcLeaf = (
    Option<super::cgroup::Leaf>,
    Option<PathBuf>,
    Option<super::zygote::Claim>,
);

/// A `cbmc` process's leaf in a delegated run: a claimed seed's, which takes
/// the migration off this path ([`super::zygote`]), or else one the stand-in
/// makes and enters itself (with the cgroup to return to).
#[cfg(target_os = "linux")]
fn cbmc_leaf(
    tool: &str,
    root: &Path,
    directory: &Path,
    config: &Config,
    record: &Record,
) -> Result<CbmcLeaf, String> {
    if let Some(seed) = super::zygote::claim(directory, root, config.harness_memory_max) {
        let leaf = super::cgroup::Leaf {
            path: seed.leaf.clone(),
        };
        return Ok((Some(leaf), None, Some(seed)));
    }
    let leaf = super::cgroup::Leaf::create(
        root,
        &format!("{tool}-{}", record.pid),
        config.harness_memory_max,
    )?;
    Ok((Some(leaf), Some(super::cgroup::own()?), None))
}

impl<'a> Session<'a> {
    /// Every step before the real binary starts. An error here means the
    /// real binary runs unsupervised.
    fn prepare(
        tool: &'static str,
        real: PathBuf,
        args: &'a [OsString],
        directory: &Path,
        path: &Path,
        mut record: Record,
        began: Instant,
    ) -> Result<Self, String> {
        let config = config_for(tool, directory)?;
        mark_harness_timeout(tool, &config, path, began);
        let cgroup = super::read_cgroup(directory).unwrap_or(Cgroup::Unavailable {
            reason: "no cgroup state recorded for the run".into(),
        });
        first_store(path, &mut record)?;
        // The GOTO digest keys the store and checks a selected solver's input;
        // nothing reads it for another tool, so its input is not reread.
        if tool == "cbmc" {
            record.goto_sha256 = hash(Path::new(&record.goto_file));
        }
        let deadline = instant_of(config.deadline_unix_ms);
        #[cfg_attr(not(feature = "fault-injection"), allow(unused_mut))]
        let mut program = real.clone();
        #[cfg(feature = "fault-injection")]
        if tool == "cbmc"
            && let Some(substitute) = &config.fault_substitute
        {
            program = PathBuf::from(substitute);
            record.fault_substituted = true;
        }
        let memory_delegated = contained(&cgroup);
        let (selected_args, plan) = if tool == "cbmc" {
            plan_cbmc(
                &config,
                args,
                &mut record,
                &real,
                deadline,
                memory_delegated,
            )
        } else {
            (None, Plan::Off(String::new()))
        };
        if let Plan::Hit { entry, .. } = &plan {
            // A replay starts no process: no leaf and no memory admission.
            record.memory = Some(entry.header.memory);
            return Ok(Self {
                tool,
                program,
                real,
                args,
                selected_args,
                path: path.to_path_buf(),
                record,
                config,
                deadline,
                #[cfg(target_os = "linux")]
                leaf: None,
                #[cfg(target_os = "linux")]
                home: None,
                #[cfg(target_os = "linux")]
                seed: None,
                ticket: None,
                plan,
            });
        }
        #[cfg(target_os = "linux")]
        let (leaf, home, seed) = match &cgroup {
            // Memory supervision matters for CBMC; a leaf per millisecond-scale
            // `goto-instrument` only adds its setup and teardown to every start.
            Cgroup::Delegated { .. } if !own_leaf(tool) => {
                record.memory = Some(Memory::DriverLeaf);
                (None, None, None)
            }
            Cgroup::Delegated { root } => {
                record.memory = Some(Memory::Cgroup);
                cbmc_leaf(tool, Path::new(root), directory, &config, &record)?
            }
            // Never written on Linux: a foreign state is no containment.
            Cgroup::Unavailable { .. } | Cgroup::Sampled { .. } => {
                record.memory = Some(leafless_memory(&cgroup));
                (None, None, None)
            }
        };
        #[cfg(not(target_os = "linux"))]
        {
            record.memory = Some(leafless_memory(&cgroup));
        }
        let mut session = Self {
            tool,
            program,
            real,
            args,
            selected_args,
            path: path.to_path_buf(),
            record,
            config,
            deadline,
            #[cfg(target_os = "linux")]
            leaf,
            #[cfg(target_os = "linux")]
            home,
            #[cfg(target_os = "linux")]
            seed,
            ticket: None,
            plan,
        };
        if tool == "cbmc" {
            session.admit(directory)?;
        }
        Ok(session)
    }

    fn admit(&mut self, directory: &Path) -> Result<(), String> {
        let prior = self.config.priors.get(&self.record.goto_file).copied();
        #[cfg(target_os = "linux")]
        let leaf = self.leaf.as_ref().map(|leaf| leaf.path.as_path());
        #[cfg(not(target_os = "linux"))]
        let leaf = None;
        let (ticket, waited) = super::admission::admit(&super::admission::Request {
            directory,
            prior_peak: prior.map_or(0, |prior| prior.peak_bytes),
            prior_ms: prior.map_or(0, |prior| prior.cbmc_ms),
            headroom_percent: self.config.headroom_percent,
            budget: self.config.budget,
            leaf,
            deadline: self.deadline,
        })?;
        self.record.admission_wait_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
        self.record.reservation_bytes = prior.map_or(0, |prior| prior.peak_bytes);
        self.ticket = ticket;
        Ok(())
    }

    fn actual_args(&self) -> &[OsString] {
        self.selected_args.as_deref().unwrap_or(self.args)
    }

    fn command(&self, stderr: Stdio) -> Command {
        let mut command = Command::new(&self.program);
        command
            .arg0(self.tool)
            .args(self.actual_args())
            .stdin(Stdio::inherit())
            .stderr(stderr)
            .stdout(if self.tool == "cbmc" {
                Stdio::piped()
            } else {
                Stdio::inherit()
            });
        if self.record.fault_substituted {
            command.env("SAIL_KANI_FAULT_REAL", &self.real);
        }
        command
    }

    /// Start the real binary inside its leaf. The stand-in enters the leaf,
    /// spawns, and leaves it again, so the leaf holds only the tool.
    fn spawn(
        &mut self,
        stderr: Option<std::io::PipeWriter>,
    ) -> std::io::Result<(Running, Option<Box<dyn std::io::Read + Send>>)> {
        #[cfg(target_os = "linux")]
        if let Some(seed) = self.seed.take() {
            match self.start_seeded(seed, stderr.as_ref()) {
                Ok(spawned) => return Ok(spawned),
                Err(error) => self.after_unused_seed(&error)?,
            }
        }
        let stderr = stderr.map_or_else(Stdio::inherit, Stdio::from);
        let local = |result: std::io::Result<Child>| {
            result.map(|mut child| {
                let stdout = child
                    .stdout
                    .take()
                    .map(|stdout| Box::new(stdout) as Box<dyn std::io::Read + Send>);
                (Running::Child(child), stdout)
            })
        };
        #[cfg(target_os = "linux")]
        if let (Some(leaf), Some(home)) = (&self.leaf, &self.home) {
            super::cgroup::enter(&leaf.path, 0)?;
            let child = self.command(stderr).spawn();
            if let Err(error) = super::cgroup::enter(home, 0) {
                self.record.supervised = false;
                self.record.unsupervised.push(format!(
                    "stand-in could not leave the process's cgroup: {error}"
                ));
            }
            return local(child);
        }
        #[cfg(target_os = "linux")]
        if rustix::process::set_child_subreaper(Some(rustix::process::getpid())).is_err() {
            self.record
                .unsupervised
                .push("cannot adopt descendants: leftovers unobserved".into());
            self.record.supervised = false;
        }
        local(self.command(stderr).spawn())
    }

    /// Start the tool from the claimed seed. `Err` means it did not start
    /// and never will. After the hand-over, anything but positive evidence
    /// of the start kills the tool and leaves it unsupervised (no claim).
    #[cfg(target_os = "linux")]
    fn start_seeded(
        &mut self,
        seed: super::zygote::Claim,
        stderr: Option<&std::io::PipeWriter>,
    ) -> std::io::Result<(Running, Option<Box<dyn std::io::Read + Send>>)> {
        use std::os::fd::AsFd as _;
        let (reader, writer) = std::io::pipe()?;
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        if self.record.fault_substituted {
            env.push(("SAIL_KANI_FAULT_REAL".into(), self.real.clone().into()));
        }
        let stdin = std::io::stdin();
        let stderr_fd = stderr.map_or_else(
            || std::io::stderr().as_fd().try_clone_to_owned(),
            |writer| writer.as_fd().try_clone_to_owned(),
        )?;
        let started = seed.start(
            &self.program,
            self.tool,
            self.actual_args(),
            env,
            [stdin.as_fd(), writer.as_fd(), stderr_fd.as_fd()],
        );
        let started = match started {
            Ok(started) => started,
            Err(super::zygote::Failure::NotStarted(error)) => return Err(error),
            Err(super::zygote::Failure::Lost(started, error)) => {
                started.kill();
                if let Some(leaf) = &self.leaf {
                    leaf.kill();
                }
                self.record.supervised = false;
                self.record.unsupervised.push(format!(
                    "the start of {} from a seed was not confirmed: {error}",
                    self.program.display()
                ));
                started
            }
        };
        Ok((Running::Seeded(started), Some(Box::new(reader))))
    }

    /// A claimed seed did not run the tool: empty its leaf (now the
    /// stand-in's, with the same checked limits and still this process's
    /// admission) and use the old path in it. `Err` if it cannot be emptied.
    #[cfg(target_os = "linux")]
    fn after_unused_seed(&mut self, error: &std::io::Error) -> std::io::Result<()> {
        let drained = self
            .leaf
            .as_ref()
            .is_some_and(|leaf| leaf.drain(Duration::from_secs(5)));
        if !drained {
            return Err(std::io::Error::other(format!(
                "the seed's leaf could not be emptied after: {error}"
            )));
        }
        self.home = Some(super::cgroup::own().map_err(std::io::Error::other)?);
        Ok(())
    }

    fn run(mut self) -> ExitCode {
        if matches!(self.plan, Plan::Hit { .. }) {
            return self.replay();
        }
        if Instant::now() >= self.deadline || self.ticket.is_none() && self.tool == "cbmc" {
            // The deadline passed before the process could start.
            self.record.deadline_fired = true;
            return self.finish(None, None);
        }
        // Only interpose on stderr after establishing a reader. A failed
        // optional cache relay leaves the real tool's stderr inherited.
        let collect = matches!(self.plan, Plan::Miss { .. });
        let capture = collect.then(stderr_capture).flatten();
        let (stderr, errors) =
            capture.map_or((None, None), |(writer, relay)| (Some(writer), Some(relay)));
        let started = Instant::now();
        #[cfg(target_os = "macos")]
        let not_before_us = super::darwin::now_us();
        let (child, stdout) = match self.spawn(stderr) {
            Ok(spawned) => spawned,
            Err(error) => {
                self.record.supervised = false;
                original_arguments(&mut self.record, self.args);
                self.record
                    .unsupervised
                    .push(format!("cannot start {}: {error}", self.program.display()));
                // Nothing of this stand-in's can be running, but whatever
                // holds a leaf that cannot be emptied is not run beside.
                #[cfg(target_os = "linux")]
                if !self.release_leaf() {
                    self.record
                        .unsupervised
                        .push("its leaf could not be emptied".into());
                    return self.finish(None, None);
                }
                let _ = store(&self.path, &finished(self.record.clone()));
                return exec(&self.real, self.tool, self.args);
            }
        };
        if let Some(ticket) = self.ticket.as_mut() {
            ticket.child(child.id());
        }
        let observer = Observer {
            deadline: self.deadline,
            #[cfg(target_os = "linux")]
            leaf: self.leaf.as_ref().map(|leaf| leaf.path.clone()),
            #[cfg(target_os = "macos")]
            group: Group {
                pgid: self.record.pid,
                own: self.record.pid,
                not_before_us,
                limit: (self.record.memory == Some(Memory::Sampled))
                    .then_some(self.config.harness_memory_max),
                only_child: true,
            },
        };
        let monitor = std::thread::Builder::new()
            .name("watch".into())
            .spawn(move || (observer.watch(child), started.elapsed()));
        let stdout = stdout.filter(|_| self.tool == "cbmc");
        #[cfg(not(target_os = "macos"))]
        let forwarded = stdout.map(|stdout| forward(stdout, &self.path.with_extension("stdout")));
        #[cfg(target_os = "macos")]
        let forwarding = stdout.map(|stdout| Forwarding::start(stdout, &self.path));
        let joined = match monitor {
            Ok(handle) => handle.join().ok(),
            Err(_) => None,
        };
        // macOS: once the tool is reaped and its tree swept, a process the
        // sweep could not end may still hold the tool's output open. A read
        // of it waits only a short while; then the stream is incomplete,
        // which is no claim, instead of waiting on that process past Sail's
        // deadline.
        #[cfg(target_os = "macos")]
        let forwarded = forwarding.map(Forwarding::end);
        let Some((watched, elapsed)) = joined else {
            self.record.supervised = false;
            self.record
                .unsupervised
                .push("the process could not be watched".into());
            return self.finish(None, None);
        };
        if self.tool == "cbmc" && self.config.solver_policy.is_some() {
            self.record.measured_cbmc_ms = u64::try_from(elapsed.as_millis()).ok();
        }
        self.record.deadline_fired = watched.deadline_fired;
        self.record.leftover_processes = watched.leftovers;
        self.record.memory_peak_bytes = watched.peak;
        #[cfg(target_os = "macos")]
        {
            if let Some(reason) = watched.unsupervised {
                self.record.supervised = false;
                self.record.unsupervised.push(reason);
            }
            if let Some((oom, oom_kill)) = watched.events {
                self.record.oom_events = Some(oom);
                self.record.oom_kill_events = Some(oom_kill);
            }
        }
        let (output, captured) = forwarded.map_or((None, None), |forwarded| {
            let detailed = self.config.capture_checks || self.config.solver_policy.is_some();
            let (output, captured) = forwarded.analyse(self.deadline, collect, detailed);
            (Some(output), captured)
        });
        #[cfg(not(target_os = "macos"))]
        let errors = errors.and_then(|relay| relay.join().ok().flatten());
        #[cfg(target_os = "macos")]
        let errors = errors.and_then(|(relay, reads)| join_unless_held(relay, &reads).flatten());
        self.record.output = output;
        self.finish(watched.status, captured.zip(errors))
    }

    fn check_selected_binding(&mut self) {
        if let Some(args) = &self.selected_args {
            check_selected_binding(
                &mut self.record,
                args,
                &self.real,
                std::env::var_os("PATH").as_deref(),
            );
        }
    }

    /// Replay a stored run: its exact standard output and error bytes and
    /// its exit status. The record says so, and is judged by the same rule
    /// as a real run's, from the replayed bytes.
    fn replay(mut self) -> ExitCode {
        let Plan::Hit {
            key,
            mut entry,
            output,
        } = std::mem::replace(&mut self.plan, Plan::Off(String::new()))
        else {
            return self.finish(None, None);
        };
        let mut output = *output;
        {
            let mut sink = std::io::stdout().lock();
            let forwarded = std::io::copy(&mut entry.stdout, &mut sink)
                .and_then(|bytes| sink.flush().map(|()| bytes));
            output.forwarded = forwarded.ok() == Some(entry.header.stdout_bytes);
        }
        let errors = {
            let mut sink = std::io::stderr().lock();
            std::io::copy(&mut entry.stderr, &mut sink)
                .and_then(|bytes| sink.flush().map(|()| bytes))
        };
        output.complete &= output.forwarded;
        if errors.ok() != Some(entry.header.stderr_bytes) {
            output.complete = false;
            output
                .problems
                .push("the stored standard error could not be written".into());
        }
        let header = &entry.header;
        let record = &mut self.record;
        record.output = Some(output);
        record.memory = Some(header.memory);
        if header.memory == super::CONTAINED {
            record.oom_events = Some(0);
            record.oom_kill_events = Some(0);
        }
        record.memory_peak_bytes = Some(header.peak_bytes);
        record.leftover_processes = Some(0);
        record.exit_code = Some(header.exit_code);
        record.ended_unix_ms = Some(unix_ms());
        record.store = Some(StoreUse {
            key: Some(key),
            outcome: StoreOutcome::Replayed,
            reason: None,
            stored_unix_ms: Some(header.created_unix_ms),
            stored_cbmc_ms: Some(header.cbmc_ms),
        });
        self.check_selected_binding();
        let _ = store(&self.path, &finished(self.record.clone()));
        ExitCode::from(u8::try_from(header.exit_code & 0xff).unwrap_or(1))
    }

    /// The store's part once the real run's record is final: store a clean,
    /// completed run; record why not otherwise.
    fn keep(&mut self, captured: Option<(std::fs::File, Vec<u8>)>) {
        let plan = std::mem::replace(&mut self.plan, Plan::Off(String::new()));
        let use_of = |key, outcome, reason| StoreUse {
            key,
            outcome,
            reason,
            stored_unix_ms: None,
            stored_cbmc_ms: None,
        };
        self.record.store = match plan {
            Plan::Off(reason) if self.tool == "cbmc" => {
                Some(use_of(None, StoreOutcome::Off, Some(reason)))
            }
            Plan::Off(_) | Plan::Hit { .. } => None,
            Plan::Miss { store, key, reason } => {
                let kept = captured
                    .ok_or_else(|| "the output was not captured whole".to_owned())
                    .and_then(|(stdout, stderr)| {
                        if !selection::checks_agree(&self.record) {
                            return Err(
                                "actual CBMC checks differ from the prior measurement".into()
                            );
                        }
                        // Selected bindings were rechecked independently of capture.
                        let goto_now = if self.record.solver_choice.is_some() {
                            self.record.goto_sha256.clone()
                        } else {
                            hash(Path::new(&self.record.goto_file))
                        };
                        storable(&self.record, goto_now.as_deref())?;
                        let settings =
                            self.config.store.as_ref().ok_or("store settings missing")?;
                        let args = self.actual_args();
                        let solver = self.record.solver_choice.as_ref().map_or_else(
                            || store::solver(args, std::env::var_os("PATH").as_deref()),
                            |choice| Ok(choice.identity.clone()),
                        )?;
                        if store::key(
                            settings,
                            args,
                            goto_now.as_deref().unwrap_or_default(),
                            &solver,
                        ) != key
                        {
                            return Err("the solver identity changed during the run".into());
                        }
                        let header = store::Header::completed(key.clone(), &self.record, &stderr)
                            .ok_or("stored process observation was incomplete")?;
                        if self.config.solver_policy == Some(SolverPolicy::Measure)
                            && !selection::fresh(&header, unix_ms())
                        {
                            return Err(
                                "a complete nonzero CBMC measurement was not observed".into()
                            );
                        }
                        store.put(&header, stdout, stderr.as_slice(), self.deadline)
                    });
                Some(match kept {
                    Ok(()) => use_of(Some(key), StoreOutcome::Stored, reason),
                    Err(why) => use_of(
                        Some(key),
                        StoreOutcome::NotStored,
                        Some(reason.map_or(why.clone(), |reason| format!("{reason}; {why}"))),
                    ),
                })
            }
        };
    }

    #[cfg(target_os = "linux")]
    /// Empty and remove the leaf. Whether it was emptied (or there was none).
    fn release_leaf(&mut self) -> bool {
        let Some(leaf) = self.leaf.take() else {
            return true;
        };
        let drained = leaf.drain(Duration::from_secs(5));
        leaf.remove();
        drained
    }

    fn finish(
        mut self,
        status: Option<ExitStatus>,
        captured: Option<(std::fs::File, Vec<u8>)>,
    ) -> ExitCode {
        use std::os::unix::process::ExitStatusExt as _;
        #[cfg(target_os = "linux")]
        if let Some(leaf) = &self.leaf {
            if let Some((oom, oom_kill)) = leaf.events() {
                self.record.oom_events = Some(oom);
                self.record.oom_kill_events = Some(oom_kill);
            }
            self.record.memory_peak_bytes = leaf.peak();
        }
        #[cfg(target_os = "linux")]
        let _ = self.release_leaf();
        self.ticket = None;
        self.record.exit_code = status.and_then(|status| status.code());
        self.record.signal = status.and_then(|status| status.signal());
        self.record.ended_unix_ms = Some(unix_ms());
        if status.is_some() {
            self.check_selected_binding();
        }
        self.keep(captured);
        let _ = store(&self.path, &finished(self.record.clone()));
        match (self.record.exit_code, self.record.signal) {
            (Some(code), _) => ExitCode::from(u8::try_from(code & 0xff).unwrap_or(1)),
            (None, Some(signal)) => mirror(signal),
            (None, None) => mirror(9),
        }
    }
}

fn finished(mut record: Record) -> Record {
    record.finished = true;
    record
}

/// End this process the way the real binary ended, so the driver sees the
/// same status. Signals the stand-in cannot take by default end as `128+N`.
fn mirror(signal: i32) -> ExitCode {
    if let Some(named) = rustix::process::Signal::from_named_raw(signal) {
        for _ in 0..3 {
            let _ = rustix::process::kill_process(rustix::process::getpid(), named);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    ExitCode::from(u8::try_from((128 + signal) & 0xff).unwrap_or(1))
}

struct Forwarded {
    output: Output,
    copy: Option<std::fs::File>,
    /// Why the digest and private copy do not cover the stream, if they do not.
    lost: Option<String>,
}

/// The driver's end of standard output: this process's descriptor, written
/// directly so no byte waits in a buffer, or (if it cannot be duplicated)
/// the locked standard output, flushed after each chunk as before.
fn driver_sink() -> (Box<dyn std::io::Write>, bool) {
    match rustix::io::dup(std::io::stdout()) {
        Ok(fd) => (Box::new(std::fs::File::from(fd)), false),
        Err(_) => (Box::new(std::io::stdout().lock()), true),
    }
}

/// Forward each byte to the driver before it reaches the digest or the
/// private copy for integrity evidence ([`super::tee`]).
fn forward(stdout: impl std::io::Read, path: &Path) -> Forwarded {
    let copy = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|file| {
            std::fs::remove_file(path)?;
            Ok(file)
        })
        .ok();
    let (sink, flush_each) = driver_sink();
    let teed = super::tee::forward(stdout, sink, flush_each, copy);
    Forwarded {
        output: Output {
            bytes: teed.bytes,
            sha256: teed.sha256,
            forwarded: teed.forwarded,
            ended: teed.ended,
            ..Output::default()
        },
        copy: teed.copy,
        lost: teed.lost,
    }
}

/// macOS: how long a read of the tool's streams may wait, once its tree has
/// been swept. After the sweep every byte the tool wrote is already in the
/// pipe, so a read that waits this long waits on a process the sweep could
/// not end (a fork-and-exit chain, or an escapee). A write to the driver is
/// never cut short: the driver is the one reading.
#[cfg(target_os = "macos")]
const HELD_OPEN_GRACE: Duration = Duration::from_secs(5);

/// macOS: reads of one stream, counted twice each: once as a read starts and
/// once as it returns. An odd count is a read in progress.
#[cfg(target_os = "macos")]
type Reads = std::sync::Arc<std::sync::atomic::AtomicU64>;

/// macOS: a stream whose reads are counted in [`Reads`].
#[cfg(target_os = "macos")]
struct Counted<R> {
    inner: R,
    reads: Reads,
}

#[cfg(target_os = "macos")]
impl<R: std::io::Read> std::io::Read for Counted<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        use std::sync::atomic::Ordering;
        self.reads.fetch_add(1, Ordering::SeqCst);
        let read = self.inner.read(buffer);
        self.reads.fetch_add(1, Ordering::SeqCst);
        read
    }
}

/// macOS: forwarding on its own thread, so the stand-in can stop waiting for
/// it. If no thread can be started it runs inline, as on Linux.
#[cfg(target_os = "macos")]
enum Forwarding {
    Thread(std::thread::JoinHandle<Option<Forwarded>>, Reads),
    Done(Forwarded),
}

#[cfg(target_os = "macos")]
impl Forwarding {
    /// Forward `stdout`, with its private copy beside `path`.
    fn start(stdout: Box<dyn std::io::Read + Send>, path: &Path) -> Self {
        let copy = path.with_extension("stdout");
        let reads = Reads::default();
        // The stream reaches the thread through a channel, so it is still
        // ours to forward inline if the thread cannot start or receive it.
        let (sender, receiver) = std::sync::mpsc::channel::<Box<dyn std::io::Read + Send>>();
        let threaded = copy.clone();
        let counted = reads.clone();
        let spawned = std::thread::Builder::new()
            .name("forward".into())
            .spawn(move || {
                receiver.recv().ok().map(|stdout| {
                    let stdout = Counted {
                        inner: stdout,
                        reads: counted,
                    };
                    forward(stdout, &threaded)
                })
            });
        match spawned {
            Ok(handle) => match sender.send(stdout) {
                Ok(()) => Self::Thread(handle, reads),
                Err(std::sync::mpsc::SendError(stdout)) => Self::Done(forward(stdout, &copy)),
            },
            Err(_) => Self::Done(forward(stdout, &copy)),
        }
    }

    /// What forwarding saw once the stream ends; or, if a read waits
    /// [`HELD_OPEN_GRACE`] first, an incomplete stream with its evidence
    /// lost, which is no claim.
    fn end(self) -> Forwarded {
        match self {
            Self::Done(forwarded) => forwarded,
            Self::Thread(handle, reads) => join_unless_held(handle, &reads)
                .flatten()
                .unwrap_or_else(|| Forwarded {
                    output: Output::default(),
                    copy: None,
                    lost: Some(
                        "the tool's standard output was held open after its processes were \
                             swept"
                            .into(),
                    ),
                }),
        }
    }
}

/// macOS: `handle`'s result once its thread ends, or `None` once one read
/// of its stream has waited [`HELD_OPEN_GRACE`]. A thread left waiting ends
/// with the process.
#[cfg(target_os = "macos")]
fn join_unless_held<T>(handle: std::thread::JoinHandle<T>, reads: &Reads) -> Option<T> {
    use std::sync::atomic::Ordering;
    let mut seen = reads.load(Ordering::SeqCst);
    let mut since = Instant::now();
    while !handle.is_finished() {
        let count = reads.load(Ordering::SeqCst);
        if count != seen {
            seen = count;
            since = Instant::now();
        } else if count % 2 == 1 && since.elapsed() >= HELD_OPEN_GRACE {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    handle.join().ok()
}

impl Forwarded {
    /// Start the parser only after the observer has reaped the tool and
    /// cleaned up its descendants.
    fn analyse(
        self,
        deadline: Instant,
        collect: bool,
        detailed: bool,
    ) -> (Output, Option<std::fs::File>) {
        let Self {
            mut output,
            copy,
            lost,
        } = self;
        let (evidence, kept) = if let Some(problem) = lost {
            (Err(problem), None)
        } else if let Some(mut copy) = copy {
            let evidence = copy
                .rewind()
                .and_then(|()| copy.try_clone())
                .map_err(|error| format!("cannot read the private output copy: {error}"))
                .and_then(|file| {
                    if output.bytes <= super::output::IN_PROCESS_LIMIT {
                        super::output::in_process(file, deadline, detailed)
                    } else {
                        super::output::isolated(file, deadline, detailed)
                    }
                });
            let kept =
                if collect && output.ended && evidence.as_ref().is_ok_and(|parsed| parsed.complete)
                {
                    // The same unlinked spool used by the parser. A cache
                    // allocation or read failure cannot change the stream.
                    copy.rewind().ok().map(|()| copy)
                } else {
                    None
                };
            (evidence, kept)
        } else {
            (
                Err("the private output copy could not be written".to_owned()),
                None,
            )
        };
        let output = match evidence {
            Ok(parsed) => Output {
                bytes: output.bytes,
                sha256: output.sha256,
                forwarded: output.forwarded,
                ended: output.ended,
                complete: parsed.complete && output.forwarded && output.ended,
                ..parsed
            },
            Err(problem) => {
                output.problems.push(problem);
                output
            }
        };
        (output, kept)
    }
}

/// Keep cache capture allocation optional. Exhausting the capture budget or
/// memory does not stop forwarding the live stream.
fn retain_bytes(kept: &mut Option<Vec<u8>>, bytes: &[u8]) {
    if let Some(buffer) = kept.as_mut() {
        if (buffer.len() as u64).saturating_add(bytes.len() as u64) > 64 << 20
            || buffer.try_reserve(bytes.len()).is_err()
        {
            *kept = None;
        } else {
            buffer.extend_from_slice(bytes);
        }
    }
}

/// The stderr relay's thread, and on macOS its counted reads.
#[cfg(not(target_os = "macos"))]
type Relay = std::thread::JoinHandle<Option<Vec<u8>>>;
#[cfg(target_os = "macos")]
type Relay = (std::thread::JoinHandle<Option<Vec<u8>>>, Reads);

/// Start optional stderr capture before starting the real tool.
fn stderr_capture() -> Option<(std::io::PipeWriter, Relay)> {
    let (reader, writer) = std::io::pipe().ok()?;
    #[cfg(target_os = "macos")]
    let reads = Reads::default();
    #[cfg(target_os = "macos")]
    let reader = Counted {
        inner: reader,
        reads: reads.clone(),
    };
    let handle = std::thread::Builder::new()
        .name("stderr".into())
        .spawn(move || relay(reader))
        .ok()?;
    #[cfg(target_os = "macos")]
    let handle = (handle, reads);
    Some((writer, handle))
}

/// Copy the tool's standard error to the driver unchanged and keep it for
/// the store. `None` when a write failed or it exceeded the entry bound; the
/// stream is still drained, so the tool never blocks on it.
fn relay(mut stderr: impl std::io::Read) -> Option<Vec<u8>> {
    let mut kept = Some(Vec::new());
    let mut sink = std::io::stderr();
    let mut buffer = vec![0_u8; 1 << 16];
    loop {
        let count = match stderr.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let bytes = &buffer[..count];
        if sink.write_all(bytes).is_err() {
            kept = None;
        }
        retain_bytes(&mut kept, bytes);
    }
    kept
}

/// How often the observer samples a process's resident size.
const SAMPLE: Duration = Duration::from_millis(super::SAMPLE_INTERVAL_MS);
/// macOS: how often it samples once the tree is near its limit.
#[cfg(target_os = "macos")]
const SAMPLE_NEAR_LIMIT: Duration = Duration::from_millis(50);

/// Waits for a child's exit. On Linux a pidfd wakes the observer as soon as
/// the child exits; elsewhere, or when no pidfd can be opened, it polls.
/// The macOS observer waits on its fork-tracking queue instead.
pub(crate) struct Exited {
    #[cfg(target_os = "linux")]
    pidfd: Option<rustix::fd::OwnedFd>,
}

impl Exited {
    pub(crate) fn open(pid: u32) -> Self {
        #[cfg(target_os = "linux")]
        {
            let pidfd = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
                .and_then(|pid| {
                    rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
                });
            Self { pidfd }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            Self {}
        }
    }

    /// Return when the child has exited or `wait` has passed, whichever is
    /// first (or after at most 10 ms without a pidfd).
    #[cfg_attr(
        not(target_os = "linux"),
        allow(
            clippy::unused_self,
            reason = "the portable wait uses the same interface"
        )
    )]
    pub(crate) fn wait(&self, wait: Duration) {
        #[cfg(target_os = "linux")]
        if let Some(pidfd) = &self.pidfd {
            let timeout = rustix::event::Timespec {
                tv_sec: i64::try_from(wait.as_secs()).unwrap_or(i64::MAX),
                tv_nsec: wait.subsec_nanos().into(),
            };
            let mut fds = [rustix::event::PollFd::new(
                pidfd,
                rustix::event::PollFlags::IN,
            )];
            if rustix::event::poll(&mut fds, Some(&timeout)).is_ok() {
                return;
            }
        }
        std::thread::sleep(wait.min(Duration::from_millis(10)));
    }
}

/// The running tool: this process's child, or (Linux) a tool started from a
/// seed, whose parent is the spawner.
enum Running {
    Child(Child),
    #[cfg(target_os = "linux")]
    Seeded(super::zygote::Started),
}

impl Running {
    fn id(&self) -> u32 {
        match self {
            Self::Child(child) => child.id(),
            #[cfg(target_os = "linux")]
            Self::Seeded(started) => started.id(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self {
            Self::Child(child) => child.try_wait(),
            #[cfg(target_os = "linux")]
            Self::Seeded(started) => started.try_wait(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn kill(&mut self) {
        match self {
            Self::Child(child) => {
                let _ = child.kill();
            }
            #[cfg(target_os = "linux")]
            Self::Seeded(started) => started.kill(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn exited(&self) -> Exited {
        match self {
            Self::Child(child) => Exited::open(child.id()),
            #[cfg(target_os = "linux")]
            Self::Seeded(started) => Exited {
                pidfd: started.wakeup(),
            },
        }
    }
}

struct Observer {
    deadline: Instant,
    #[cfg(target_os = "linux")]
    leaf: Option<PathBuf>,
    #[cfg(target_os = "macos")]
    group: Group,
}

/// macOS: the process group the tool runs in (ADR 0196).
#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
struct Group {
    /// The group: the stand-in's pid, or the tool's in a unit test.
    pgid: u32,
    /// The stand-in, never signalled (0: none).
    own: u32,
    /// Taken just before the tool was spawned, microseconds.
    not_before_us: u64,
    /// The sampled-memory limit, when memory is sampled.
    limit: Option<u64>,
    /// The tool is this process's only child, so the peak of its reaped
    /// children covers the tool and every descendant the tool waited for.
    /// False in unit tests, whose process reaps many children.
    only_child: bool,
}

struct Watched {
    status: Option<ExitStatus>,
    deadline_fired: bool,
    leftovers: Option<u64>,
    peak: Option<u64>,
    /// macOS: why tracking or observing the tree failed, if it did.
    #[cfg(target_os = "macos")]
    unsupervised: Option<String>,
    /// macOS sampled memory: the `oom` and `oom_kill` counts, when observed.
    #[cfg(target_os = "macos")]
    events: Option<(u64, u64)>,
}

impl Observer {
    #[cfg(target_os = "linux")]
    fn leaf(&self) -> Option<super::cgroup::Leaf> {
        self.leaf
            .as_ref()
            .map(|path| super::cgroup::Leaf { path: path.clone() })
    }

    #[cfg(not(target_os = "macos"))]
    #[cfg_attr(
        not(target_os = "linux"),
        allow(clippy::unused_self, reason = "only Linux tracks a cgroup leaf")
    )]
    fn kill(&self, child: &mut Running) {
        #[cfg(target_os = "linux")]
        if let Some(leaf) = self.leaf() {
            leaf.kill();
        }
        child.kill();
    }

    /// Wait for the child, enforcing the deadline, then remove what it left.
    #[cfg(not(target_os = "macos"))]
    fn watch(self, mut child: Running) -> Watched {
        let mut watched = Watched {
            status: None,
            deadline_fired: false,
            leftovers: None,
            peak: None,
        };
        let pid = child.id();
        let exited = child.exited();
        let mut sampled = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    watched.status = Some(status);
                    break;
                }
                Ok(None) => {}
                Err(_) => break,
            }
            let now = Instant::now();
            if !watched.deadline_fired && now >= self.deadline {
                watched.deadline_fired = true;
                self.kill(&mut child);
            }
            if sampled.elapsed() >= SAMPLE {
                sampled = Instant::now();
                if let Some(peak) = super::admission::peak_resident(pid) {
                    watched.peak = Some(watched.peak.unwrap_or(0).max(peak));
                }
            }
            // Wake at the child's exit, the next sample or the deadline.
            let mut wait = SAMPLE.saturating_sub(sampled.elapsed());
            if !watched.deadline_fired {
                wait = wait.min(self.deadline.saturating_duration_since(now));
            }
            exited.wait(wait);
        }
        watched.leftovers = self.leftovers();
        watched
    }

    /// Count and kill processes the tool left behind.
    #[cfg(not(target_os = "macos"))]
    #[cfg_attr(
        not(target_os = "linux"),
        allow(clippy::unused_self, reason = "only Linux tracks a cgroup leaf")
    )]
    fn leftovers(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            if let Some(leaf) = self.leaf() {
                let count = leaf.processes();
                if count != Some(0) {
                    leaf.drain(Duration::from_secs(5));
                }
                return count;
            }
            // Without a cgroup, descendants were reparented to this
            // subreaper.
            adopted_leftovers()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

/// macOS: the tool's tree as one watch sees it (ADR 0196).
#[cfg(target_os = "macos")]
struct Tree {
    table: super::darwin::Libproc,
    tracker: Option<super::darwin::Tracker>,
    /// Why the tree is not fully observed, if it is not.
    problem: Option<String>,
    /// The largest sampled footprint sum over the tree.
    sum_peak: u64,
    /// Every footprint sample was read.
    sum_observed: bool,
    /// The sampled sum exceeded the limit and the tree was killed.
    limit_killed: bool,
    /// The current sampling interval.
    interval: Duration,
}

#[cfg(target_os = "macos")]
impl Tree {
    fn tracked(&self) -> std::collections::BTreeMap<u32, u64> {
        self.tracker
            .as_ref()
            .map(|tracker| tracker.tracked.clone())
            .unwrap_or_default()
    }

    fn sweep(&self, scope: &super::darwin::Scope) -> super::darwin::Swept {
        super::darwin::sweep(&self.table, scope, &self.tracked())
    }

    /// End the tree at Sail's deadline or memory limit: sweep until it is
    /// quiet. The sweep after the tool's exit still counts what is left.
    fn end(&self, scope: &super::darwin::Scope) {
        let _ = super::darwin::end(&self.table, scope, &self.tracked());
    }

    /// Sample the tree's footprint. Above the limit the tree is ended, as
    /// a cgroup's OOM group kill would end it; near it, samples come faster.
    fn sample(&mut self, group: &Group, scope: &super::darwin::Scope, child: &mut Child) {
        let Ok(sum) = super::darwin::footprint(&self.table, group.pgid, group.own, &self.tracked())
        else {
            self.sum_observed = false;
            return;
        };
        self.sum_peak = self.sum_peak.max(sum);
        let Some(limit) = group.limit else {
            return;
        };
        if sum > limit && !self.limit_killed {
            self.limit_killed = true;
            self.end(scope);
            let _ = child.kill();
        }
        self.interval = if sum >= limit / 4 * 3 {
            SAMPLE_NEAR_LIMIT
        } else {
            SAMPLE
        };
    }

    /// Wait up to `wait` for the tool's exit or a fork.
    fn wait(&mut self, wait: Duration) {
        match self.tracker.as_mut() {
            Some(tracker) => {
                tracker.wait(&self.table, wait);
            }
            None => std::thread::sleep(wait.min(Duration::from_millis(10))),
        }
    }
}

/// Fault injection only (contributor builds): a named macOS supervision
/// failure to inject, `tracking`, `footprint` or `lifetime`. Each can only take evidence
/// away; a released build never reads it.
#[cfg(target_os = "macos")]
fn supervision_fault() -> Option<String> {
    #[cfg(feature = "fault-injection")]
    return std::env::var("SAIL_KANI_FAULT_SUPERVISION").ok();
    #[cfg(not(feature = "fault-injection"))]
    None
}

/// macOS: whether the child has exited, observed without reaping it.
#[cfg(target_os = "macos")]
fn exited(pid: u32) -> Result<bool, String> {
    use rustix::process::{Pid, WaitId, WaitIdOptions};
    let pid = i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or("the tool's pid is out of range")?;
    loop {
        match rustix::process::waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Ok(status) => return Ok(status.is_some()),
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(format!("cannot wait for the tool: {error}")),
        }
    }
}

#[cfg(target_os = "macos")]
impl Observer {
    /// The sweep scope of the tool's group.
    fn scope(&self) -> super::darwin::Scope {
        super::darwin::Scope {
            pgid: self.group.pgid,
            own: self.group.own,
            uid: super::darwin::own_uid(),
            not_before_us: self.group.not_before_us,
            mismatch: super::darwin::Mismatch::Unobserved,
        }
    }

    /// Wait for the child, enforcing the deadline over its whole tree, then
    /// remove what it left (ADR 0196). The exit is observed without reaping,
    /// so the tool's pid and group stay pinned through the leftover sweep.
    fn watch(self, child: Running) -> Watched {
        use super::darwin::{Libproc, Lookup, ProcTable as _, Tracker};
        // On macOS every tool is this process's child.
        let Running::Child(mut child) = child;
        let mut watched = Watched {
            status: None,
            deadline_fired: false,
            leftovers: None,
            peak: None,
            unsupervised: None,
            events: None,
        };
        let pid = child.id();
        let fault = supervision_fault();
        let started = if fault.as_deref() == Some("tracking") {
            Err("injected fault: cannot track forks".into())
        } else {
            Tracker::new(&Libproc, pid, self.group.not_before_us)
        };
        let (tracker, problem) = match started {
            Ok(tracker) => (Some(tracker), None),
            Err(error) => (None, Some(error)),
        };
        let mut tree = Tree {
            table: Libproc,
            tracker,
            problem,
            sum_peak: 0,
            sum_observed: fault.as_deref() != Some("footprint"),
            limit_killed: false,
            interval: SAMPLE,
        };
        let mut sampled: Option<Instant> = None;
        let exit_observed = loop {
            match exited(pid) {
                Ok(true) => break true,
                Ok(false) => {}
                Err(error) => {
                    tree.problem.get_or_insert(error);
                    break false;
                }
            }
            let now = Instant::now();
            if !watched.deadline_fired && now >= self.deadline {
                watched.deadline_fired = true;
                tree.end(&self.scope());
                let _ = child.kill();
            }
            if sampled.is_none_or(|at| at.elapsed() >= tree.interval) {
                sampled = Some(Instant::now());
                tree.sample(&self.group, &self.scope(), &mut child);
            }
            // Wake at the child's exit, a fork, the next sample or the deadline.
            let interval = tree.interval;
            let mut wait = interval.saturating_sub(sampled.map_or(interval, |at| at.elapsed()));
            if !watched.deadline_fired {
                wait = wait.min(self.deadline.saturating_duration_since(now));
            }
            tree.wait(wait);
        };
        // The tool is a zombie: its lifetime peak is still readable.
        let lifetime = match tree.table.lifetime_peak(pid) {
            Lookup::Found(_) if fault.as_deref() == Some("lifetime") => None,
            Lookup::Found(bytes) => Some(bytes),
            Lookup::Gone | Lookup::Failed(_) => None,
        };
        let swept = tree.sweep(&self.scope());
        if let Some(reason) = tree
            .tracker
            .as_ref()
            .and_then(|tracker| tracker.failed.clone())
        {
            tree.problem.get_or_insert(reason);
        }
        watched.leftovers = if tree.problem.is_none() {
            swept.count()
        } else {
            None
        };
        watched.status = if exit_observed {
            child.wait().ok()
        } else {
            // Without an observed exit the status is unobserved: end the
            // tool and reap it, but record nothing.
            let _ = child.kill();
            let _ = child.wait();
            None
        };
        self.memory(&mut watched, &tree, lifetime);
        watched.unsupervised = tree.problem;
        watched
    }

    /// The peak and the sampled-memory events, once the tool is reaped.
    fn memory(&self, watched: &mut Watched, tree: &Tree, lifetime: Option<u64>) {
        // The largest resident size of the reaped tool and of every
        // descendant it waited for (bytes on macOS). Resident size leaves
        // out compressed and swapped pages, so it never stands in for the
        // tool's footprint; it only raises the peak, which catches a spike
        // in a waited-for descendant between samples.
        let reaped = self
            .group
            .only_child
            .then(|| {
                nix::sys::resource::getrusage(nix::sys::resource::UsageWho::RUSAGE_CHILDREN)
                    .ok()
                    .and_then(|usage| u64::try_from(usage.max_rss()).ok())
            })
            .flatten()
            .filter(|bytes| *bytes > 0);
        let sampled = (tree.sum_observed && tree.sum_peak > 0).then_some(tree.sum_peak);
        watched.peak = [lifetime, sampled, reaped].into_iter().flatten().max();
        // Sampled memory: observed only when every sample and the tool's
        // lifetime footprint were.
        if let Some(limit) = self.group.limit
            && tree.sum_observed
            && lifetime.is_some()
            && let Some(peak) = watched.peak
        {
            watched.events = Some((u64::from(peak > limit), u64::from(tree.limit_killed)));
        }
    }
}

/// Reap every process this subreaper adopted and count the live ones.
///
/// The children list includes zombies: an orphan that had already exited
/// (`gcc` exits without reaping a `cc1plus` whose exec failed) is not a
/// leftover, unlike a cgroup's `cgroup.procs`, which never lists exited
/// tasks. Each adopted child is first reaped without blocking; one that had
/// exited is gone and not counted, and one still running is a leftover and
/// is killed and reaped. A child that exits just after that check was still
/// running when the tool had exited, so counting it can only err towards no
/// claim. Killing a leftover reparents its own descendants here, so the list
/// is re-read until it is empty. `None` (unobserved, no claim) if it cannot
/// be read or does not settle.
#[cfg(target_os = "linux")]
fn adopted_leftovers() -> Option<u64> {
    use rustix::process::{Pid, Signal, WaitOptions, kill_process, waitpid};
    const ROUNDS: usize = 64;
    let mut live = 0u64;
    for _ in 0..ROUNDS {
        let pids = adopted_children()?;
        if pids.is_empty() {
            return Some(live);
        }
        for pid in pids.into_iter().filter_map(Pid::from_raw) {
            // An unreaped child's pid cannot be reused, so signalling it is safe.
            let exited = loop {
                match waitpid(Some(pid), WaitOptions::NOHANG) {
                    Err(rustix::io::Errno::INTR) => {}
                    Ok(reaped) => break Some(reaped.is_some()),
                    Err(_) => break None,
                }
            };
            if exited == Some(true) {
                continue;
            }
            live += 1;
            if exited.is_none() {
                // Listed but not waitable: count it and let the next round
                // see whether it remains.
                continue;
            }
            let _ = kill_process(pid, Signal::KILL);
            while let Err(rustix::io::Errno::INTR) = waitpid(Some(pid), WaitOptions::empty()) {}
        }
    }
    None
}

/// Children of every thread of this process: the kernel hands an orphan to
/// any live thread of the subreaper.
#[cfg(target_os = "linux")]
fn adopted_children() -> Option<Vec<i32>> {
    let mut pids = Vec::new();
    for task in std::fs::read_dir("/proc/self/task").ok()? {
        let path = task.ok()?.path().join("children");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            // A thread that exited after the listing has no children.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        pids.extend(
            text.split_whitespace()
                .filter_map(|pid| pid.parse::<i32>().ok()),
        );
    }
    Some(pids)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child for the observer. On macOS it leads a group of its own, as a
    /// stand-in's group would hold it, so a sweep never reaches the tests.
    fn test_child(command: &mut Command) -> std::io::Result<Child> {
        #[cfg(target_os = "macos")]
        command.process_group(0);
        command.spawn()
    }

    #[cfg(target_os = "macos")]
    fn test_group(child: &Child) -> Group {
        Group {
            pgid: child.id(),
            own: 0,
            not_before_us: 0,
            limit: None,
            only_child: false,
        }
    }

    #[test]
    fn the_observer_wakes_when_the_child_exits() -> Result<(), Box<dyn std::error::Error>> {
        let child = test_child(Command::new("sleep").arg("0.05"))?;
        let observer = Observer {
            deadline: Instant::now() + Duration::from_secs(30),
            #[cfg(target_os = "linux")]
            leaf: None,
            #[cfg(target_os = "macos")]
            group: test_group(&child),
        };
        let started = Instant::now();
        let watched = observer.watch(Running::Child(child));
        assert!(watched.status.is_some_and(|status| status.success()));
        assert!(!watched.deadline_fired);
        // Not held for a whole sampling interval after the exit.
        assert!(started.elapsed() < SAMPLE + Duration::from_millis(150));
        let child = test_child(Command::new("sleep").arg("30"))?;
        let observer = Observer {
            deadline: Instant::now() + Duration::from_millis(100),
            #[cfg(target_os = "linux")]
            leaf: None,
            #[cfg(target_os = "macos")]
            group: test_group(&child),
        };
        let watched = observer.watch(Running::Child(child));
        assert!(watched.deadline_fired);
        Ok(())
    }

    /// Without a leaf, the stand-in adopts orphans as the child subreaper.
    /// An orphan that already exited (as when `gcc` vforks a missing
    /// `cc1plus` and exits without reaping it) is reaped, not counted; a
    /// live one is still counted and killed. The subreaper setting is
    /// process-wide, so both cases share one test.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_subreaper_reaps_exited_orphans_and_counts_live_ones()
    -> Result<(), Box<dyn std::error::Error>> {
        rustix::process::set_child_subreaper(Some(rustix::process::getpid()))?;
        let observer = || Observer {
            deadline: Instant::now() + Duration::from_secs(30),
            leaf: None,
        };
        // `true` exits at once; `sleep` never reaps it and exits later, so
        // the zombie grandchild is reparented to this process.
        let child = Command::new("sh")
            .args(["-c", "true & exec sleep 0.2"])
            .spawn()?;
        let watched = observer().watch(Running::Child(child));
        assert!(watched.status.is_some_and(|status| status.success()));
        assert_eq!(watched.leftovers, Some(0));
        // A grandchild still running when the tool exits is a leftover.
        let child = Command::new("sh")
            .args(["-c", "sleep 30 & exec true"])
            .spawn()?;
        let watched = observer().watch(Running::Child(child));
        assert_eq!(watched.leftovers, Some(1));
        // It was killed and reaped: nothing remains to adopt.
        assert_eq!(adopted_children(), Some(Vec::new()));
        Ok(())
    }

    /// macOS: the tool's group is swept after its exit, before it is reaped.
    /// An exited grandchild is not a leftover; a live one is, and one that
    /// left the group with `setsid` is still found by fork tracking.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_group_sweep_counts_live_descendants_only() -> Result<(), Box<dyn std::error::Error>> {
        let watch = |script: &str| -> std::io::Result<Watched> {
            let child = test_child(Command::new("sh").args(["-c", script]))?;
            let observer = Observer {
                deadline: Instant::now() + Duration::from_secs(30),
                group: test_group(&child),
            };
            Ok(observer.watch(Running::Child(child)))
        };
        let watched = watch("true & exec sleep 0.2")?;
        assert!(watched.status.is_some_and(|status| status.success()));
        assert_eq!(watched.unsupervised, None);
        assert_eq!(watched.leftovers, Some(0));
        assert!(watched.peak.is_some_and(|peak| peak > 0));
        let watched = watch("sleep 30 & exec true")?;
        assert_eq!(watched.leftovers, Some(1));
        // A child that leaves the group under a live parent is tracked.
        let watched = watch(
            "perl -e 'use POSIX; if (fork() == 0) { POSIX::setsid(); sleep 30; exit 0 } sleep 1'",
        )?;
        assert_eq!(watched.unsupervised, None);
        assert_eq!(watched.leftovers, Some(1));
        Ok(())
    }

    /// macOS sampled memory: a tree above the limit is killed and both
    /// events are recorded; a spike over the limit that ends before a
    /// sample is still caught by the tool's lifetime peak.
    #[cfg(target_os = "macos")]
    #[test]
    fn sampled_memory_kills_above_the_limit_and_sees_a_spike()
    -> Result<(), Box<dyn std::error::Error>> {
        let watch = |script: &str| -> std::io::Result<Watched> {
            let child = test_child(Command::new("perl").args(["-e", script]))?;
            let observer = Observer {
                deadline: Instant::now() + Duration::from_secs(60),
                group: Group {
                    limit: Some(64 << 20),
                    ..test_group(&child)
                },
            };
            Ok(observer.watch(Running::Child(child)))
        };
        let hog = watch("my $x = 'a' x (256 << 20); sleep 30;")?;
        assert_eq!(hog.events, Some((1, 1)), "{:?}", hog.peak);
        assert!(hog.status.is_some_and(|status| status.code().is_none()));
        let spike = watch("{ my $x = 'a' x (256 << 20); } exit 0;")?;
        // A sample inside the spike ends the process; otherwise it exits and
        // the lifetime peak reports the spike. Either is out of memory.
        if spike.events == Some((1, 1)) {
            assert!(spike.status.is_some_and(|status| status.code().is_none()));
        } else {
            assert!(spike.status.is_some_and(|status| status.success()));
            assert_eq!(spike.events, Some((1, 0)), "{:?}", spike.peak);
        }
        assert!(spike.peak.is_some_and(|peak| peak > 64 << 20));
        let small = watch("my $x = 'a' x (1 << 20); exit 0;")?;
        assert_eq!(small.events, Some((0, 0)), "{:?}", small.peak);
        Ok(())
    }

    type Change = Box<dyn Fn(&mut Record)>;

    fn clean_run() -> Record {
        Record {
            tool: "cbmc".into(),
            supervised: true,
            memory: Some(super::super::CONTAINED),
            exit_code: Some(10),
            oom_events: Some(0),
            oom_kill_events: Some(0),
            memory_peak_bytes: Some(1 << 20),
            leftover_processes: Some(0),
            goto_sha256: Some("g".into()),
            output: Some(Output {
                complete: true,
                cprover_status: Some("failure".into()),
                ..Output::default()
            }),
            ..Record::default()
        }
    }

    fn minisat_choice() -> super::super::SolverChoice {
        super::super::SolverChoice {
            name: "minisat".into(),
            identity: "builtin:default".into(),
            measurement_key: "candidate".into(),
            baseline_key: "baseline".into(),
            checks_sha256: "checks".into(),
        }
    }

    #[test]
    fn a_refused_selection_replans_and_restores_the_ordinary_invocation() {
        let original = ["--sat-solver", "cadical", "harness.out"].map(OsString::from);
        let selected = vec![OsString::from("harness.out")];
        let mut record = clean_run();
        record.argv = copy_argv(&original);
        record.argv_sha256 = argv_sha256(&original);
        let mut tried = Vec::new();
        let (chosen, plan) = plan_solver(
            &original,
            &mut record,
            Some((selected.clone(), minisat_choice())),
            |args, record| {
                tried.push(args.to_vec());
                assert_eq!(record.argv, copy_argv(args));
                assert_eq!(record.argv_sha256, argv_sha256(args));
                let expected = if args == selected {
                    assert_eq!(record.solver_choice.as_ref(), Some(&minisat_choice()));
                    "selected route refused"
                } else {
                    assert_eq!(record.solver_choice, None);
                    "ordinary plan"
                };
                Plan::Off(expected.into())
            },
        );
        assert_eq!(tried, [selected, original.to_vec()]);
        assert!(chosen.is_none());
        assert!(matches!(plan, Plan::Off(reason) if reason == "ordinary plan"));
        assert_eq!(record.argv, copy_argv(&original));
        assert_eq!(record.argv_sha256, argv_sha256(&original));
        assert_eq!(record.solver_choice, None);
    }

    #[test]
    fn selected_completion_refuses_route_or_goto_drift_without_touching_output()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "sail-kani-selection-binding-{}",
            std::process::id()
        ));
        std::fs::create_dir(&root)?;
        let input = root.join("harness.out");
        std::fs::write(&input, b"original program")?;
        let args = [OsString::from("--json-ui"), input.as_os_str().into()];
        let real = root.join("bin/cbmc");
        let original = Record {
            argv: copy_argv(&args),
            argv_sha256: argv_sha256(&args),
            goto_file: input.canonicalize()?.to_string_lossy().into_owned(),
            goto_sha256: hash(&input),
            solver_choice: Some(minisat_choice()),
            ..clean_run()
        };
        assert!(original.goto_sha256.is_some());

        let mut checked = original.clone();
        check_selected_binding(&mut checked, &args, &real, None);
        assert!(checked.supervised);

        let mut drifted = original.clone();
        let changed = ["--sat-solver".into(), "cadical".into(), args[1].clone()];
        check_selected_binding(&mut drifted, &changed, &real, None);
        assert_eq!(
            drifted.unsupervised,
            ["SAIL6381: the selected solver identity or argv changed during the run"]
        );
        assert!(!drifted.supervised);
        assert_eq!(drifted.exit_code, original.exit_code);
        assert_eq!(drifted.output, original.output);

        std::fs::write(&input, b"changed program")?;
        let mut drifted = original.clone();
        check_selected_binding(&mut drifted, &args, &real, None);
        assert_eq!(
            drifted.unsupervised,
            ["SAIL6381: the selected solver's positional GOTO input changed during the run"]
        );
        assert!(!drifted.supervised);
        assert!(storable(&drifted, drifted.goto_sha256.as_deref()).is_err());
        assert_eq!(drifted.exit_code, original.exit_code);
        assert_eq!(drifted.output, original.output);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Lost tee evidence is a missing observation even when a private copy
    /// exists: the output is incomplete and nothing is kept for the store.
    #[test]
    fn lost_tee_evidence_is_incomplete_output() -> Result<(), Box<dyn std::error::Error>> {
        let text = br#"[{"result":[]},{"cProverStatus":"success"}]"#;
        let spool = |name: &str| -> Result<std::fs::File, Box<dyn std::error::Error>> {
            let path =
                std::env::temp_dir().join(format!("sail-kani-tee-{name}-{}", std::process::id()));
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)?;
            std::fs::remove_file(&path)?;
            file.write_all(text)?;
            Ok(file)
        };
        let forwarded = |copy, lost| Forwarded {
            output: Output {
                bytes: text.len() as u64,
                sha256: "digest".into(),
                forwarded: true,
                ended: true,
                ..Output::default()
            },
            copy: Some(copy),
            lost,
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        let (output, kept) = forwarded(spool("whole")?, None).analyse(deadline, true, false);
        assert!(output.complete, "{output:?}");
        assert!(kept.is_some());
        let (output, kept) = forwarded(
            spool("lost")?,
            Some("the output evidence thread stopped".into()),
        )
        .analyse(deadline, true, false);
        assert!(!output.complete);
        assert_eq!(output.problems, ["the output evidence thread stopped"]);
        assert!(kept.is_none());
        let mut record = clean_run();
        record.output = Some(output);
        assert!(storable(&record, Some("g")).is_err());
        Ok(())
    }

    #[test]
    fn only_a_clean_completed_run_is_stored() {
        assert_eq!(storable(&clean_run(), Some("g")), Ok(()));
        let mut changes: Vec<Change> = vec![
            Box::new(|r| r.supervised = false),
            Box::new(|r| r.unsupervised.push("x".into())),
            Box::new(|r| r.fault_substituted = true),
            Box::new(|r| r.deadline_fired = true),
            Box::new(|r| r.signal = Some(9)),
            Box::new(|r| r.exit_code = None),
            Box::new(|r| r.exit_code = Some(6)),
            Box::new(|r| r.exit_code = Some(0)),
            Box::new(|r| r.oom_events = Some(1)),
            Box::new(|r| r.oom_kill_events = Some(1)),
            Box::new(|r| r.oom_events = None),
            Box::new(|r| r.leftover_processes = Some(1)),
            Box::new(|r| r.leftover_processes = None),
            Box::new(|r| r.memory_peak_bytes = None),
            Box::new(|r| r.output = None),
            Box::new(|r| {
                if let Some(output) = r.output.as_mut() {
                    output.complete = false;
                }
            }),
            Box::new(|r| r.goto_sha256 = None),
        ];
        for (index, change) in changes.drain(..).enumerate() {
            let mut record = clean_run();
            change(&mut record);
            assert!(storable(&record, Some("g")).is_err(), "change {index}");
        }
        // The GOTO input must be the bytes the key was made from.
        assert!(storable(&clean_run(), Some("other")).is_err());
        assert!(storable(&clean_run(), None).is_err());
        // Without memory supervision the kernel's kill is a signal, refused above.
        let mut plain = clean_run();
        plain.memory = Some(Memory::Unavailable);
        plain.oom_events = None;
        plain.oom_kill_events = None;
        assert!(storable(&plain, Some("g")).is_err());
    }

    #[test]
    fn the_store_is_never_planned_for_faults_or_runs_without_it() {
        let deadline = Instant::now() + Duration::from_secs(60);
        let config = Config {
            kind: super::super::CONFIG_KIND.into(),
            version: 1,
            deadline_unix_ms: 0,
            harness_memory_max: 1 << 30,
            budget: 1 << 30,
            headroom_percent: 115,
            priors: std::collections::BTreeMap::new(),
            fault_substitute: None,
            solver_policy: None,
            capture_checks: false,
            harness_timeout_ms: None,
            store: None,
        };
        let args = [OsString::from("--json-ui")];
        assert!(matches!(
            plan(&config, &args, &clean_run(), deadline, true),
            Plan::Off(_)
        ));
        let mut with_store = config;
        with_store.store = Some(store::Settings {
            root: "/nonexistent/store".into(),
            namespace: "default".into(),
            tools: "t".into(),
            max_bytes: 1 << 30,
            harness_timeout_ms: None,
        });
        let mut faulty = clean_run();
        faulty.fault_substituted = true;
        assert!(matches!(
            plan(&with_store, &args, &faulty, deadline, true),
            Plan::Off(_)
        ));
        let mut unhashed = clean_run();
        unhashed.goto_sha256 = None;
        assert!(matches!(
            plan(&with_store, &args, &unhashed, deadline, true),
            Plan::Off(_)
        ));
        let smt = [OsString::from("--smt2")];
        assert!(matches!(
            plan(&with_store, &smt, &clean_run(), deadline, true),
            Plan::Off(_)
        ));
    }
}
