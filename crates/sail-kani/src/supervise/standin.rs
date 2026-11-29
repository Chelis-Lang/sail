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

use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

use super::{
    Cgroup, Config, ENV_DIRECTORY, ENV_REAL_BIN, Memory, Output, RECORD_KIND, Record, records,
    replace, unix_ms,
};

pub(super) fn run(tool: &'static str, args: &[OsString]) -> ExitCode {
    let Some(bin) = std::env::var_os(ENV_REAL_BIN) else {
        let _ = writeln!(
            std::io::stderr(),
            "error[SAIL6344]: Kani tool supervisor: {ENV_REAL_BIN} is not set; it runs only inside a Sail Kani run"
        );
        return ExitCode::from(127);
    };
    let real = Path::new(&bin).join(tool);
    let goto = args
        .iter()
        .filter_map(|arg| arg.to_str())
        .find(|arg| {
            #[allow(
                clippy::case_sensitive_file_extension_comparisons,
                reason = "Kani names every GOTO file with exactly `.out`"
            )]
            let goto = arg.ends_with(".out");
            goto && std::fs::symlink_metadata(arg).is_ok_and(|metadata| metadata.is_file())
        })
        .map(PathBuf::from);
    let (Some(goto), Some(directory)) = (goto, std::env::var_os(ENV_DIRECTORY)) else {
        return exec(&real, tool, args);
    };
    let directory = PathBuf::from(directory);
    let mut record = Record {
        kind: RECORD_KIND.into(),
        version: 1,
        tool: tool.into(),
        pid: std::process::id(),
        argv: args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect(),
        goto_file: goto
            .canonicalize()
            .unwrap_or_else(|_| goto.clone())
            .to_string_lossy()
            .into_owned(),
        started_unix_ms: unix_ms(),
        supervised: true,
        ..Record::default()
    };
    let mut digest = Sha256::new();
    for arg in args {
        digest.update(arg.as_encoded_bytes());
        digest.update([0]);
    }
    record.argv_sha256 = format!("{:x}", digest.finalize());
    let path = records(&directory).join(format!("{tool}-{}.json", record.pid));
    match Session::prepare(tool, real.clone(), args, &directory, &path, record.clone()) {
        Ok(session) => session.run(),
        Err(reason) => {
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
    path: PathBuf,
    record: Record,
    config: Config,
    deadline: Instant,
    #[cfg(target_os = "linux")]
    leaf: Option<super::cgroup::Leaf>,
    #[cfg(target_os = "linux")]
    home: Option<PathBuf>,
    ticket: Option<super::admission::Ticket>,
}

fn store(path: &Path, record: &Record) -> Result<(), String> {
    let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
    replace(path, &bytes).map_err(|error| format!("evidence record: {error}"))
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
    ) -> Result<Self, String> {
        let config = super::read_config(directory)?;
        let cgroup = super::read_cgroup(directory).unwrap_or(Cgroup::Unavailable {
            reason: "no cgroup state recorded for the run".into(),
        });
        store(path, &record)?;
        record.goto_sha256 = hash(Path::new(&record.goto_file));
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
        #[cfg(target_os = "linux")]
        let (leaf, home) = match &cgroup {
            Cgroup::Delegated { root } => {
                let root = Path::new(root);
                let leaf = super::cgroup::Leaf::create(
                    root,
                    &format!("{tool}-{}", record.pid),
                    config.harness_memory_max,
                )?;
                record.memory = Some(Memory::Cgroup);
                (Some(leaf), Some(super::cgroup::own()?))
            }
            Cgroup::Unavailable { .. } => {
                record.memory = Some(Memory::Unavailable);
                (None, None)
            }
        };
        #[cfg(not(target_os = "linux"))]
        {
            let _ = &cgroup;
            record.memory = Some(Memory::Unavailable);
        }
        let mut session = Self {
            tool,
            program,
            real,
            args,
            path: path.to_path_buf(),
            record,
            config,
            deadline,
            #[cfg(target_os = "linux")]
            leaf,
            #[cfg(target_os = "linux")]
            home,
            ticket: None,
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

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .arg0(self.tool)
            .args(self.args)
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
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
    fn spawn(&mut self) -> std::io::Result<Child> {
        #[cfg(target_os = "linux")]
        if let (Some(leaf), Some(home)) = (&self.leaf, &self.home) {
            super::cgroup::enter(&leaf.path, 0)?;
            let child = self.command().spawn();
            if let Err(error) = super::cgroup::enter(home, 0) {
                self.record.supervised = false;
                self.record.unsupervised.push(format!(
                    "stand-in could not leave the process's cgroup: {error}"
                ));
            }
            return child;
        }
        #[cfg(target_os = "linux")]
        if rustix::process::set_child_subreaper(Some(rustix::process::getpid())).is_err() {
            self.record
                .unsupervised
                .push("cannot adopt descendants: leftovers unobserved".into());
            self.record.supervised = false;
        }
        #[cfg(target_os = "macos")]
        {
            let limit = rustix::process::getrlimit(rustix::process::Resource::Data);
            let _ = rustix::process::setrlimit(
                rustix::process::Resource::Data,
                rustix::process::Rlimit {
                    current: Some(self.config.harness_memory_max),
                    maximum: limit.maximum,
                },
            );
        }
        self.command().spawn()
    }

    fn run(mut self) -> ExitCode {
        if Instant::now() >= self.deadline || self.ticket.is_none() && self.tool == "cbmc" {
            // The deadline passed before the process could start.
            self.record.deadline_fired = true;
            return self.finish(None);
        }
        let mut child = match self.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.record.supervised = false;
                self.record
                    .unsupervised
                    .push(format!("cannot start {}: {error}", self.program.display()));
                #[cfg(target_os = "linux")]
                self.release_leaf();
                let _ = store(&self.path, &finished(self.record.clone()));
                return exec(&self.real, self.tool, self.args);
            }
        };
        if let Some(ticket) = self.ticket.as_mut() {
            ticket.child(child.id());
        }
        let stdout = child.stdout.take();
        let observer = Observer {
            deadline: self.deadline,
            #[cfg(target_os = "linux")]
            leaf: self.leaf.as_ref().map(|leaf| leaf.path.clone()),
        };
        let monitor = std::thread::Builder::new()
            .name("watch".into())
            .spawn(move || observer.watch(child));
        let output = stdout.map(forward);
        let joined = match monitor {
            Ok(handle) => handle.join().ok(),
            Err(_) => None,
        };
        let Some(watched) = joined else {
            self.record.supervised = false;
            self.record
                .unsupervised
                .push("the process could not be watched".into());
            return self.finish(None);
        };
        self.record.deadline_fired = watched.deadline_fired;
        self.record.leftover_processes = watched.leftovers;
        self.record.memory_peak_bytes = watched.peak;
        self.record.output = output;
        self.finish(watched.status)
    }

    #[cfg(target_os = "linux")]
    fn release_leaf(&mut self) {
        if let Some(leaf) = self.leaf.take() {
            leaf.drain(Duration::from_secs(5));
            leaf.remove();
        }
    }

    fn finish(mut self, status: Option<ExitStatus>) -> ExitCode {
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
        self.release_leaf();
        self.ticket = None;
        self.record.exit_code = status.and_then(|status| status.code());
        self.record.signal = status.and_then(|status| status.signal());
        self.record.ended_unix_ms = Some(unix_ms());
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

/// The stream's bytes, handed from the forwarding loop to the parser thread.
struct Chunks {
    receiver: std::sync::mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
    at: usize,
}

impl std::io::Read for Chunks {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while self.at == self.current.len() {
            match self.receiver.recv() {
                Ok(chunk) => {
                    self.current = chunk;
                    self.at = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let count = buffer.len().min(self.current.len() - self.at);
        buffer[..count].copy_from_slice(&self.current[self.at..self.at + count]);
        self.at += count;
        Ok(count)
    }
}

/// Chunks the forwarding loop may run ahead of the parser (64 KiB each).
const PARSE_BACKLOG: usize = 256;

/// Copy the tool's output to the driver unchanged, with a digest, while a
/// second thread parses the same bytes, so the parse is done when the stream
/// ends. A failed write to the driver stops forwarding but not draining; a
/// parser that stops early or cannot start only makes the evidence
/// incomplete, never the forwarded stream.
fn forward(mut stdout: std::process::ChildStdout) -> Output {
    let mut output = Output {
        forwarded: true,
        ..Output::default()
    };
    let (sender, receiver) = std::sync::mpsc::sync_channel::<Vec<u8>>(PARSE_BACKLOG);
    let parser = std::thread::Builder::new()
        .name("parse".into())
        .spawn(move || {
            super::output::parse(Chunks {
                receiver,
                current: Vec::new(),
                at: 0,
            })
        })
        .ok();
    let mut sender = parser.as_ref().map(|_| sender);
    let mut sink = std::io::stdout().lock();
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 16];
    loop {
        let count = match stdout.read(&mut buffer) {
            Ok(0) => {
                output.ended = true;
                break;
            }
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let bytes = &buffer[..count];
        if output.forwarded && sink.write_all(bytes).and_then(|()| sink.flush()).is_err() {
            output.forwarded = false;
        }
        digest.update(bytes);
        output.bytes += count as u64;
        // A parser that stopped (malformed output) has dropped its receiver.
        if sender
            .as_ref()
            .is_some_and(|sender| sender.send(bytes.to_vec()).is_err())
        {
            sender = None;
        }
    }
    drop(sender);
    output.sha256 = format!("{:x}", digest.finalize());
    match parser.map(std::thread::JoinHandle::join) {
        Some(Ok(parsed)) => output.apply(parsed),
        Some(Err(_)) => output.problems.push("the output parser failed".into()),
        None => output
            .problems
            .push("the output parser could not be started".into()),
    }
    output
}

/// How often the observer samples a process's resident size.
const SAMPLE: Duration = Duration::from_millis(200);

/// Waits for a child's exit. On Linux a pidfd wakes the observer as soon as
/// the child exits; elsewhere, or when no pidfd can be opened, it polls.
struct Exited {
    #[cfg(target_os = "linux")]
    pidfd: Option<rustix::fd::OwnedFd>,
}

impl Exited {
    fn open(pid: u32) -> Self {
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
    fn wait(&self, wait: Duration) {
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

struct Observer {
    deadline: Instant,
    #[cfg(target_os = "linux")]
    leaf: Option<PathBuf>,
}

struct Watched {
    status: Option<ExitStatus>,
    deadline_fired: bool,
    leftovers: Option<u64>,
    peak: Option<u64>,
}

impl Observer {
    #[cfg(target_os = "linux")]
    fn leaf(&self) -> Option<super::cgroup::Leaf> {
        self.leaf
            .as_ref()
            .map(|path| super::cgroup::Leaf { path: path.clone() })
    }

    #[cfg_attr(
        not(target_os = "linux"),
        allow(clippy::unused_self, reason = "only Linux tracks a cgroup leaf")
    )]
    fn kill(&self, child: &mut Child) {
        #[cfg(target_os = "linux")]
        if let Some(leaf) = self.leaf() {
            leaf.kill();
        }
        let _ = child.kill();
    }

    /// Wait for the child, enforcing the deadline, then remove what it left.
    fn watch(self, mut child: Child) -> Watched {
        let mut watched = Watched {
            status: None,
            deadline_fired: false,
            leftovers: None,
            peak: None,
        };
        let pid = child.id();
        let exited = Exited::open(pid);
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
            // subreaper: kill and reap them.
            let text =
                std::fs::read_to_string(format!("/proc/self/task/{}/children", std::process::id()))
                    .ok()?;
            let pids: Vec<i32> = text
                .split_whitespace()
                .filter_map(|pid| pid.parse().ok())
                .collect();
            for pid in &pids {
                if let Some(pid) = rustix::process::Pid::from_raw(*pid) {
                    let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
                    let _ =
                        rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty());
                }
            }
            Some(pids.len() as u64)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed_in_chunks(text: &[u8], size: usize) -> Output {
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let parser = std::thread::spawn(move || {
            super::super::output::parse(Chunks {
                receiver,
                current: Vec::new(),
                at: 0,
            })
        });
        for chunk in text.chunks(size) {
            if sender.send(chunk.to_vec()).is_err() {
                break;
            }
        }
        drop(sender);
        let mut output = Output {
            forwarded: true,
            ended: true,
            ..Output::default()
        };
        match parser.join() {
            Ok(parsed) => output.apply(parsed),
            Err(_) => output.problems.push("parser panicked".into()),
        }
        output
    }

    const COMPLETE: &[u8] = br#"[{"program": "CBMC"}, {"result": [
        {"property": "f.assertion.1", "status": "SUCCESS", "trace": [{"x": 1}]}]},
        {"cProverStatus": "success"}]"#;

    #[test]
    fn the_stream_is_parsed_as_it_is_forwarded_whatever_the_chunking() {
        for size in [1, 3, 17, COMPLETE.len()] {
            let output = parsed_in_chunks(COMPLETE, size);
            assert!(output.complete, "{size}: {output:?}");
            assert_eq!(output.shown, Some(1));
        }
        // Malformed output stops the parser early; the sender sees it, and
        // the evidence is incomplete.
        let mut bad = COMPLETE.to_vec();
        bad.extend_from_slice(b"[]");
        assert!(!parsed_in_chunks(&bad, 5).complete);
        assert!(!parsed_in_chunks(&COMPLETE[..40], 5).complete);
        assert!(!parsed_in_chunks(b"", 5).complete);
    }

    #[test]
    fn the_observer_wakes_when_the_child_exits() -> Result<(), Box<dyn std::error::Error>> {
        let child = Command::new("sleep").arg("0.05").spawn()?;
        let observer = Observer {
            deadline: Instant::now() + Duration::from_secs(30),
            #[cfg(target_os = "linux")]
            leaf: None,
        };
        let started = Instant::now();
        let watched = observer.watch(child);
        assert!(watched.status.is_some_and(|status| status.success()));
        assert!(!watched.deadline_fired);
        // Not held for a whole sampling interval after the exit.
        assert!(started.elapsed() < SAMPLE + Duration::from_millis(150));
        let child = Command::new("sleep").arg("30").spawn()?;
        let observer = Observer {
            deadline: Instant::now() + Duration::from_millis(100),
            #[cfg(target_os = "linux")]
            leaf: None,
        };
        let watched = observer.watch(child);
        assert!(watched.deadline_fired);
        Ok(())
    }
}
