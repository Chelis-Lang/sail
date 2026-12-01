//! Pre-migrated CBMC seeds (Linux).
//!
//! Moving a process into a cgroup (a write to `cgroup.procs`) takes the
//! cgroup core's thread-group lock for writing, which waits for an RCU grace
//! period unless cgroup2 is mounted with `favordynmods`. That is about 10 to
//! 20 ms on stock kernels, and it used to sit on every `cbmc` start: the
//! stand-in entered the new leaf, spawned and left again.
//!
//! The spawner takes the migration off that path. The launcher starts it in
//! the run's `driver` leaf before the driver. It keeps a few seeds ready: a
//! seed is a `sail-kani-supervise seed` process that has created nothing,
//! moved itself into a fresh leaf `cbmc-z<n>` (with the same limits a
//! stand-in sets) and waits on a private socket. A `cbmc` stand-in claims a
//! seed, checks the leaf's limits and that the seed is its only process,
//! then hands it the exact program, arguments, environment, working
//! directory and its three standard descriptors. The seed replaces itself
//! with the tool, so the tool is born in its leaf, holds the seed's pid and
//! is the leaf's only process. The spawner is the tool's parent: it reaps it
//! and sends the raw wait status to the stand-in.
//!
//! The stand-in trusts only the run's own spawner: the listening socket's
//! peer credentials must be this user and the pid in `spawner.json`, the
//! seed must be the spawner's child and the pidfd it sends must be the
//! seed's. The seed announces the exec on its channel just before it
//! replaces itself, and the channel is close-on-exec, so the announcement
//! followed by the end of the stream is positive evidence that the tool
//! started. A seed reports every failure before that, and exits nonzero.
//!
//! Anything that fails before the tool can have started (no spawner, no
//! ready seed, a leaf or seed that does not check out, a failed hand-over,
//! a seed that reports a failure or ends without announcing the exec) makes
//! the stand-in use the old path, in the same leaf once the seed is gone.
//! Anything after the hand-over that is not that positive evidence (a lost
//! connection, a timeout, the spawner dying, a lost status) is no claim:
//! the stand-in kills the tool and records no exit status of its own. A
//! seed exits as soon as its channel closes, so an unused or abandoned seed
//! never runs anything.

use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd, OwnedFd};
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::Cgroup;
use super::cgroup::{Leaf, enter, own};

/// The spawner's state file in the run's supervision directory.
const STATE: &str = "spawner.json";
/// Leaf names of seeds; the suffix is the spawner's counter.
const LEAF_PREFIX: &str = "cbmc-z";
/// The bound on a control message.
const MAX_MESSAGE: usize = 1 << 20;
/// The bound on the tool's [`Exec`]: its arguments and environment, encoded
/// as JSON byte arrays (up to four bytes each), well above any `ARG_MAX`. A
/// larger one is refused by the seed, before the start, so the old path runs.
const MAX_EXEC: usize = 64 << 20;
/// A seed's exit code for any failure before it ran the tool.
const SEED_FAILED: u8 = 125;
const MAX_SEEDS: usize = 16;

#[derive(Serialize, Deserialize)]
struct State {
    pid: u32,
    socket: String,
}

#[derive(Serialize, Deserialize)]
enum Request {
    Claim,
    Stop,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    /// A seed follows as two descriptors: its channel and its pidfd.
    Claimed {
        pid: u32,
        leaf: String,
    },
    None,
    Stopped,
    /// The tool's raw wait status.
    Exit {
        status: i32,
    },
}

#[derive(Serialize, Deserialize)]
struct Exec {
    program: OsString,
    arg0: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    cwd: PathBuf,
    /// The stand-in's resource limits, in [`RESOURCES`] order, and umask:
    /// the attributes a child of the stand-in would have inherited.
    limits: Vec<(Option<u64>, Option<u64>)>,
    umask: u32,
}

const RESOURCES: [rustix::process::Resource; 16] = {
    use rustix::process::Resource as R;
    [
        R::Cpu,
        R::Fsize,
        R::Data,
        R::Stack,
        R::Core,
        R::Rss,
        R::Nproc,
        R::Nofile,
        R::Memlock,
        R::As,
        R::Locks,
        R::Sigpending,
        R::Msgqueue,
        R::Nice,
        R::Rtprio,
        R::Rttime,
    ]
};

fn own_umask() -> std::io::Result<u32> {
    let text = std::fs::read_to_string("/proc/self/status")?;
    text.lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .and_then(|value| u32::from_str_radix(value.trim(), 8).ok())
        .ok_or_else(|| std::io::Error::other("no umask in /proc/self/status"))
}

/// Take on the stand-in's limits and umask before becoming the tool.
fn inherit(exec: &Exec) -> Result<(), String> {
    if exec.limits.len() != RESOURCES.len() {
        return Err("unexpected resource limits".into());
    }
    for (resource, &(current, maximum)) in RESOURCES.into_iter().zip(&exec.limits) {
        let limit = rustix::process::Rlimit { current, maximum };
        if rustix::process::getrlimit(resource) != limit {
            rustix::process::setrlimit(resource, limit)
                .map_err(|error| format!("{resource:?} limit: {error}"))?;
        }
    }
    rustix::process::umask(rustix::fs::Mode::from_bits_truncate(exec.umask));
    Ok(())
}

/// What a seed says on its channel after the hand-over.
#[derive(Serialize, Deserialize)]
enum Seeded {
    /// Sent immediately before the exec: the end of the stream after it
    /// means the tool replaced the seed.
    Exec,
    /// The seed did not run the tool and exits.
    Failed { error: String },
}

fn send<T: Serialize>(mut stream: &UnixStream, value: &T) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    let length = u32::try_from(bytes.len()).map_err(std::io::Error::other)?;
    let mut message = Vec::with_capacity(bytes.len() + 4);
    message.extend_from_slice(&length.to_le_bytes());
    message.extend_from_slice(&bytes);
    stream.write_all(&message)
}

/// One message, or `Ok(None)` at a clean end of stream.
fn receive<T: serde::de::DeserializeOwned>(stream: &UnixStream) -> std::io::Result<Option<T>> {
    receive_bounded(stream, MAX_MESSAGE)
}

/// [`receive`] with its own bound. An interrupted read is retried: with a
/// receive timeout set, a stop and continue (job control, a debugger)
/// interrupts it even without a signal handler.
fn receive_bounded<T: serde::de::DeserializeOwned>(
    mut stream: &UnixStream,
    bound: usize,
) -> std::io::Result<Option<T>> {
    let mut length = [0_u8; 4];
    let mut read = 0;
    while read < length.len() {
        match stream.read(&mut length[read..]) {
            Ok(0) if read == 0 => return Ok(None),
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => read += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let length = u32::from_le_bytes(length) as usize;
    if length > bound {
        return Err(std::io::Error::other("message exceeds its bound"));
    }
    let mut bytes = vec![0_u8; length];
    stream.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map(Some).map_err(Into::into)
}

fn send_fds(stream: &UnixStream, fds: &[BorrowedFd<'_>]) -> std::io::Result<()> {
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
    let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
    if !control.push(rustix::net::SendAncillaryMessage::ScmRights(fds)) {
        return Err(std::io::Error::other("too many descriptors"));
    }
    let sent = loop {
        match rustix::net::sendmsg(
            stream,
            &[std::io::IoSlice::new(b"F")],
            &mut control,
            rustix::net::SendFlags::NOSIGNAL,
        ) {
            Err(rustix::io::Errno::INTR) => {}
            sent => break sent?,
        }
    };
    if sent == 1 {
        Ok(())
    } else {
        Err(std::io::ErrorKind::WriteZero.into())
    }
}

fn receive_fds(stream: &UnixStream, count: usize) -> std::io::Result<Vec<OwnedFd>> {
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
    let mut control = rustix::net::RecvAncillaryBuffer::new(&mut space);
    let mut byte = [0_u8; 1];
    let received = loop {
        match rustix::net::recvmsg(
            stream,
            &mut [std::io::IoSliceMut::new(&mut byte)],
            &mut control,
            rustix::net::RecvFlags::CMSG_CLOEXEC,
        ) {
            Err(rustix::io::Errno::INTR) => {}
            received => break received?,
        }
    };
    let mut fds = Vec::new();
    for message in control.drain() {
        if let rustix::net::RecvAncillaryMessage::ScmRights(received) = message {
            fds.extend(received);
        }
    }
    if received.bytes != 1 || byte != *b"F" || fds.len() != count {
        return Err(std::io::Error::other("unexpected descriptor message"));
    }
    Ok(fds)
}

fn abstract_address(name: &str) -> std::io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(name.as_bytes())
}

/// Whether the peer runs as this user in this process's own cgroup (the
/// run's `driver` leaf), so only this run's stand-ins are served.
fn trusted_peer(stream: &UnixStream, own_cgroup: &Path) -> bool {
    let Ok(credentials) = rustix::net::sockopt::socket_peercred(stream) else {
        return false;
    };
    if credentials.uid != rustix::process::getuid() {
        return false;
    }
    let pid = credentials.pid.as_raw_nonzero().get();
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return false;
    };
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .is_some_and(|path| {
            Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/')) == own_cgroup
        })
}

/// A ready seed held by the spawner.
struct Seed {
    child: Child,
    channel: UnixStream,
    leaf: Leaf,
}

impl Seed {
    fn discard(mut self) {
        drop(self.channel);
        self.leaf.kill();
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.leaf.remove();
    }
}

#[derive(Default)]
struct Pool {
    ready: Vec<Seed>,
    pending: usize,
    stopping: bool,
}

struct Spawner {
    pool: Mutex<Pool>,
    changed: Condvar,
    target: usize,
    root: PathBuf,
    memory_max: u64,
    counter: std::sync::atomic::AtomicU64,
    supervisor: PathBuf,
}

impl Spawner {
    fn lock(&self) -> std::sync::MutexGuard<'_, Pool> {
        self.pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Start one seed and wait until it is inside its leaf.
    fn seed(&self) -> Result<Seed, String> {
        let n = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let leaf = Leaf::create(&self.root, &format!("{LEAF_PREFIX}{n}"), self.memory_max)?;
        let (ours, theirs) = UnixStream::pair().map_err(|error| error.to_string())?;
        let child = Command::new(&self.supervisor)
            .arg("seed")
            .arg(&leaf.path)
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                leaf.remove();
                return Err(error.to_string());
            }
        };
        let ready = ours
            .set_read_timeout(Some(Duration::from_secs(10)))
            .and_then(|()| {
                let mut byte = [0_u8; 1];
                (&ours).read_exact(&mut byte)?;
                if byte == *b"R" {
                    Ok(())
                } else {
                    Err(std::io::Error::other("unexpected seed reply"))
                }
            })
            .and_then(|()| ours.set_read_timeout(None));
        if let Err(error) = ready {
            leaf.kill();
            let _ = child.kill();
            let _ = child.wait();
            leaf.remove();
            return Err(format!("seed did not enter its leaf: {error}"));
        }
        Ok(Seed {
            child,
            channel: ours,
            leaf,
        })
    }

    /// Keep `target` seeds ready or starting, starting missing ones together
    /// so their migrations share grace periods.
    fn refill(self: &Arc<Self>) {
        loop {
            let missing = {
                let mut pool = self.lock();
                while !pool.stopping && pool.ready.len() + pool.pending >= self.target {
                    pool = self
                        .changed
                        .wait(pool)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if pool.stopping {
                    return;
                }
                let missing = self.target - pool.ready.len() - pool.pending;
                pool.pending += missing;
                missing
            };
            let mut failures = 0;
            let started: Vec<_> = (0..missing)
                .map(|_| {
                    let spawner = Arc::clone(self);
                    std::thread::Builder::new()
                        .name("seed".into())
                        .spawn(move || spawner.seed())
                })
                .collect();
            for handle in started {
                let seed = match handle {
                    Ok(handle) => handle.join().ok().and_then(Result::ok),
                    Err(_) => None,
                };
                let mut pool = self.lock();
                pool.pending -= 1;
                match seed {
                    Some(seed) if !pool.stopping => pool.ready.push(seed),
                    Some(seed) => {
                        drop(pool);
                        seed.discard();
                    }
                    None => failures += 1,
                }
                self.changed.notify_all();
            }
            if failures > 0 {
                // Do not spin on a leaf that cannot be made; stand-ins
                // fall back to the old path meanwhile.
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    fn claim(&self) -> Option<Seed> {
        let mut pool = self.lock();
        let seed = pool.ready.pop();
        self.changed.notify_all();
        seed
    }

    /// Stop: discard every ready seed and wait for pending ones.
    fn stop(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut pool = self.lock();
        pool.stopping = true;
        self.changed.notify_all();
        while pool.pending > 0 && Instant::now() < deadline {
            pool = self
                .changed
                .wait_timeout(pool, Duration::from_millis(50))
                .map_or_else(|error| error.into_inner().0, |(pool, _)| pool);
        }
        let ready = std::mem::take(&mut pool.ready);
        drop(pool);
        for seed in ready {
            seed.discard();
        }
    }

    fn serve(self: &Arc<Self>, stream: &UnixStream) {
        let Ok(Some(request)) = receive::<Request>(stream) else {
            return;
        };
        match request {
            Request::Stop => {
                self.stop();
                let _ = send(stream, &Reply::Stopped);
                std::process::exit(0);
            }
            Request::Claim => {}
        }
        let Some(seed) = self.claim() else {
            let _ = send(stream, &Reply::None);
            return;
        };
        let Seed {
            mut child,
            channel,
            leaf,
        } = seed;
        let pidfd = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .and_then(|pid| {
                rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
            });
        let handed = pidfd.as_ref().is_some_and(|pidfd| {
            send(
                stream,
                &Reply::Claimed {
                    pid: child.id(),
                    leaf: leaf.path.to_string_lossy().into_owned(),
                },
            )
            .and_then(|()| send_fds(stream, &[channel.as_fd(), pidfd.as_fd()]))
            .is_ok()
        });
        // The stand-in now holds the only other end of the channel: if it
        // goes away before handing over the tool, the seed sees the end of
        // its channel and exits without running anything.
        drop(channel);
        drop(pidfd);
        if !handed {
            leaf.kill();
        }
        let status = child.wait();
        if let Ok(status) = status {
            let _ = send(
                stream,
                &Reply::Exit {
                    status: status.into_raw(),
                },
            );
        }
    }
}

/// `sail-kani-supervise spawner <dir> <seeds>`: run until stopped or until
/// the driver (this process's parent) exits.
pub(super) fn spawner(args: &[OsString]) -> ExitCode {
    let (Some(directory), Some(target)) = (args.first(), args.get(1)) else {
        return ExitCode::from(2);
    };
    let directory = Path::new(directory);
    let target = target
        .to_str()
        .and_then(|text| text.parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, MAX_SEEDS);
    let Some(Cgroup::Delegated { root }) = super::read_cgroup(directory) else {
        return ExitCode::from(1);
    };
    let Ok(config) = super::read_tool_config(directory) else {
        return ExitCode::from(1);
    };
    let (Ok(supervisor), Ok(own_cgroup)) = (std::env::current_exe(), own()) else {
        return ExitCode::from(1);
    };
    let parent = rustix::process::getppid().and_then(|pid| {
        rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
    });
    let name = format!(
        "sail-kani-spawner-{}-{}",
        std::process::id(),
        super::unix_ms()
    );
    let Ok(listener) =
        abstract_address(&name).and_then(|address| UnixListener::bind_addr(&address))
    else {
        return ExitCode::from(1);
    };
    let spawner = Arc::new(Spawner {
        pool: Mutex::new(Pool::default()),
        changed: Condvar::new(),
        target,
        root: PathBuf::from(root),
        memory_max: config.harness_memory_max,
        counter: std::sync::atomic::AtomicU64::new(0),
        supervisor,
    });
    {
        let spawner = Arc::clone(&spawner);
        if std::thread::Builder::new()
            .name("refill".into())
            .spawn(move || spawner.refill())
            .is_err()
        {
            return ExitCode::from(1);
        }
    }
    if let Some(parent) = parent {
        let spawner = Arc::clone(&spawner);
        let _ = std::thread::Builder::new()
            .name("parent".into())
            .spawn(move || {
                let mut fds = [rustix::event::PollFd::new(
                    &parent,
                    rustix::event::PollFlags::IN,
                )];
                while rustix::event::poll(&mut fds, None).is_err() {}
                spawner.stop();
                std::process::exit(0);
            });
    }
    let state = State {
        pid: std::process::id(),
        socket: name,
    };
    let written = serde_json::to_vec(&state)
        .map_err(std::io::Error::other)
        .and_then(|bytes| super::replace(&directory.join(STATE), &bytes));
    if written.is_err() {
        spawner.stop();
        return ExitCode::from(1);
    }
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        if !trusted_peer(&stream, &own_cgroup) {
            continue;
        }
        let spawner = Arc::clone(&spawner);
        let _ = std::thread::Builder::new()
            .name("claim".into())
            .spawn(move || spawner.serve(&stream));
    }
    ExitCode::SUCCESS
}

/// `sail-kani-supervise seed <leaf>`: enter the leaf, report ready on the
/// channel (standard input), then run what the claiming stand-in sends.
pub(super) fn seed(args: &[OsString]) -> ExitCode {
    let Some(leaf) = args.first() else {
        return ExitCode::from(2);
    };
    let Ok(channel) = rustix::io::fcntl_dupfd_cloexec(std::io::stdin(), 3) else {
        return ExitCode::from(1);
    };
    let channel = UnixStream::from(channel);
    if enter(Path::new(leaf), 0).is_err() || (&channel).write_all(b"R").is_err() {
        return ExitCode::from(SEED_FAILED);
    }
    // Every exit before the exec reports why (when anyone is listening)
    // and is nonzero, so it can never pass for the tool's.
    let failed = |error: String| {
        let _ = send(&channel, &Seeded::Failed { error });
        ExitCode::from(SEED_FAILED)
    };
    let exec = match receive_bounded::<Exec>(&channel, MAX_EXEC) {
        Ok(Some(exec)) => exec,
        // Not claimed, or abandoned before the hand-over.
        Ok(None) => return ExitCode::from(SEED_FAILED),
        Err(error) => return failed(format!("the tool was not received: {error}")),
    };
    let fds = match receive_fds(&channel, 3) {
        Ok(fds) => fds,
        Err(error) => return failed(format!("the descriptors were not received: {error}")),
    };
    let mut fds = fds.into_iter();
    let (Some(stdin), Some(stdout), Some(stderr)) = (fds.next(), fds.next(), fds.next()) else {
        return failed("the descriptors were not received".into());
    };
    if let Err(error) = inherit(&exec) {
        return failed(error);
    }
    if send(&channel, &Seeded::Exec).is_err() {
        return ExitCode::from(SEED_FAILED);
    }
    let error = Command::new(&exec.program)
        .arg0(&exec.arg0)
        .args(&exec.args)
        .env_clear()
        .envs(exec.env)
        .current_dir(&exec.cwd)
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .exec();
    failed(error.to_string())
}

/// A seed a stand-in claimed, checked and not yet started.
pub(super) struct Claim {
    pub(super) pid: u32,
    pub(super) leaf: PathBuf,
    channel: UnixStream,
    pidfd: OwnedFd,
    connection: UnixStream,
}

fn read_value(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
}

/// `memory.max` as the kernel shows it after `memory_max` was written: in
/// whole pages, rounded down.
fn shown_memory_max(memory_max: u64) -> String {
    let page = u64::try_from(rustix::param::page_size())
        .unwrap_or(4096)
        .max(1);
    (memory_max / page * page).to_string()
}

/// A `Name:` field of `/proc/<pid>/status` (`self` for this process).
fn status_field(pid: &str, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
        .map(|value| value.trim().to_owned())
}

/// The scheduling and placement attributes a child inherits but the
/// hand-over does not carry: nice value, real-time priority and policy,
/// OOM score adjustment, and allowed CPUs and memory nodes. A seed whose
/// attributes differ from the stand-in's is not used.
fn inherited(pid: &str) -> Option<Vec<String>> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the command name, which may hold spaces: field 3 first.
    let fields: Vec<&str> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    let mut values: Vec<String> = [16, 37, 38]
        .into_iter()
        .map(|index| fields.get(index).map(|value| (*value).to_owned()))
        .collect::<Option<_>>()?;
    values.push(read_value(Path::new(&format!(
        "/proc/{pid}/oom_score_adj"
    )))?);
    values.push(status_field(pid, "Cpus_allowed_list")?);
    values.push(status_field(pid, "Mems_allowed_list")?);
    Some(values)
}

/// The pid a pidfd refers to, from its `fdinfo`.
fn pidfd_pid(pidfd: &OwnedFd) -> Option<u32> {
    let text = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd())).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .and_then(|value| value.trim().parse().ok())
}

/// Whether the peer of `connection` is the spawner `spawner.json` names:
/// this user, and that pid. Anyone may bind an abstract name once the
/// spawner is gone; only the spawner may be trusted with the tool.
fn is_spawner(connection: &UnixStream, state: &State) -> bool {
    rustix::net::sockopt::socket_peercred(connection).is_ok_and(|credentials| {
        credentials.uid == rustix::process::getuid()
            && u32::try_from(credentials.pid.as_raw_nonzero().get()) == Ok(state.pid)
    })
}

/// Claim a ready seed for a `cbmc` process, or `None` (use the old path).
/// The peer must be the run's spawner, the seed its child, and the seed's
/// leaf a fresh `cbmc-z` leaf of this run's scope with the run's limit, swap
/// off and group OOM kill, holding only the seed, which must have the
/// stand-in's inherited attributes.
pub(super) fn claim(directory: &Path, root: &Path, memory_max: u64) -> Option<Claim> {
    let state: State = super::read_json(&directory.join(STATE)).ok()?;
    let connection = UnixStream::connect_addr(&abstract_address(&state.socket).ok()?).ok()?;
    if !is_spawner(&connection, &state) {
        return None;
    }
    let timeout = Some(Duration::from_secs(5));
    connection.set_read_timeout(timeout).ok()?;
    send(&connection, &Request::Claim).ok()?;
    let Some(Reply::Claimed { pid, leaf }) = receive::<Reply>(&connection).ok()? else {
        return None;
    };
    let mut fds = receive_fds(&connection, 2).ok()?.into_iter();
    let (channel, pidfd) = (fds.next()?, fds.next()?);
    let leaf = PathBuf::from(leaf);
    let fresh = leaf.parent() == Some(root)
        && leaf
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(LEAF_PREFIX));
    let swap = leaf.join("memory.swap.max");
    let seed = pid.to_string();
    let checked = fresh
        && pidfd_pid(&pidfd) == Some(pid)
        && status_field(&seed, "PPid") == Some(state.pid.to_string())
        && read_value(&leaf.join("memory.max")) == Some(shown_memory_max(memory_max))
        && read_value(&leaf.join("memory.oom.group")).as_deref() == Some("1")
        && (!swap.exists() || read_value(&swap).as_deref() == Some("0"))
        && read_value(&leaf.join("cgroup.procs")) == Some(seed.clone())
        && inherited(&seed).is_some_and(|seed| inherited("self") == Some(seed));
    if !checked {
        // Dropping the channel ends the seed.
        return None;
    }
    connection.set_read_timeout(None).ok()?;
    Some(Claim {
        pid,
        leaf,
        channel: UnixStream::from(channel),
        pidfd,
        connection,
    })
}

/// The tool, started from a seed. The spawner is its parent.
pub(super) struct Started {
    pid: u32,
    pidfd: OwnedFd,
    connection: UnixStream,
}

/// Why a seeded start did not give a running tool.
pub(super) enum Failure {
    /// The tool did not start and never will: the seed failed, said so or
    /// ended without announcing the exec. The caller empties the seed's
    /// leaf and may use the old path.
    NotStarted(std::io::Error),
    /// The tool may have started: after the hand-over, there was no
    /// positive evidence either way. The caller kills it and makes no claim.
    Lost(Started, std::io::Error),
}

impl Claim {
    /// Hand the seed the tool and wait until it has replaced itself.
    ///
    /// # Errors
    ///
    /// [`Failure`] says whether the tool can have started.
    pub(super) fn start(
        self,
        program: &Path,
        name: &str,
        args: &[OsString],
        env: Vec<(OsString, OsString)>,
        stdio: [BorrowedFd<'_>; 3],
    ) -> Result<Started, Failure> {
        let handed = (|| {
            let exec = Exec {
                program: program.as_os_str().to_owned(),
                arg0: name.into(),
                args: args.to_vec(),
                env,
                cwd: std::env::current_dir()?,
                limits: RESOURCES
                    .into_iter()
                    .map(|resource| {
                        let limit = rustix::process::getrlimit(resource);
                        (limit.current, limit.maximum)
                    })
                    .collect(),
                umask: own_umask()?,
            };
            send(&self.channel, &exec)?;
            // The seed cannot run anything before it has the descriptors.
            send_fds(&self.channel, &stdio)?;
            self.channel.set_read_timeout(Some(Duration::from_secs(30)))
        })();
        if let Err(error) = handed {
            return Err(Failure::NotStarted(error));
        }
        let Self {
            pid,
            channel,
            pidfd,
            connection,
            ..
        } = self;
        let started = Started {
            pid,
            pidfd,
            connection,
        };
        let failed = |error: String| std::io::Error::other(format!("seed: {error}"));
        match receive::<Seeded>(&channel) {
            Ok(Some(Seeded::Exec)) => {}
            Ok(Some(Seeded::Failed { error })) => return Err(Failure::NotStarted(failed(error))),
            Ok(None) => {
                return Err(Failure::NotStarted(failed(
                    "ended before running the tool".into(),
                )));
            }
            Err(error) => return Err(Failure::Lost(started, error)),
        }
        // The seed's copy of the channel is close-on-exec: after the
        // announcement, the end of the stream means the tool replaced it.
        match receive::<Seeded>(&channel) {
            Ok(None) => Ok(started),
            Ok(Some(Seeded::Failed { error })) => Err(Failure::NotStarted(failed(error))),
            Ok(Some(Seeded::Exec)) => Err(Failure::Lost(
                started,
                std::io::Error::other("unexpected seed message"),
            )),
            Err(error) => Err(Failure::Lost(started, error)),
        }
    }
}

impl Started {
    pub(super) fn id(&self) -> u32 {
        self.pid
    }

    /// A descriptor that becomes readable when the exit status arrives.
    pub(super) fn wakeup(&self) -> Option<OwnedFd> {
        rustix::io::dup(&self.connection).ok()
    }

    /// The exit status, once the spawner sent it. An error means it never
    /// will (the spawner is gone).
    pub(super) fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let mut fds = [rustix::event::PollFd::new(
            &self.connection,
            rustix::event::PollFlags::IN,
        )];
        let zero = rustix::event::Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if rustix::event::poll(&mut fds, Some(&zero))? == 0 {
            return Ok(None);
        }
        self.connection
            .set_read_timeout(Some(Duration::from_secs(5)))?;
        match receive::<Reply>(&self.connection)? {
            Some(Reply::Exit { status }) => Ok(Some(ExitStatus::from_raw(status))),
            _ => Err(std::io::Error::other("the spawner ended without a status")),
        }
    }

    pub(super) fn kill(&self) {
        let _ = rustix::process::pidfd_send_signal(&self.pidfd, rustix::process::Signal::KILL);
    }
}

/// Stop the run's spawner after the driver, before the scope is cleaned:
/// it discards its ready seeds and exits. Returns whether it is gone.
pub fn stop(directory: &Path) -> bool {
    let Ok(state) = super::read_json::<State>(&directory.join(STATE)) else {
        return true;
    };
    let pidfd = i32::try_from(state.pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .and_then(|pid| {
            rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
        });
    let Some(pidfd) = pidfd else {
        return true;
    };
    if let Ok(connection) =
        abstract_address(&state.socket).and_then(|address| UnixStream::connect_addr(&address))
    {
        let _ = connection.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = send(&connection, &Request::Stop);
        let _ = receive::<Reply>(&connection);
    }
    let mut fds = [rustix::event::PollFd::new(
        &pidfd,
        rustix::event::PollFlags::IN,
    )];
    let timeout = rustix::event::Timespec {
        tv_sec: 5,
        tv_nsec: 0,
    };
    matches!(rustix::event::poll(&mut fds, Some(&timeout)), Ok(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn scratch(name: &str) -> Result<PathBuf> {
        let directory = std::env::temp_dir().join(format!(
            "sail-kani-zygote-{name}-{}-{}",
            std::process::id(),
            super::super::unix_ms()
        ));
        std::fs::create_dir_all(&directory)?;
        Ok(directory)
    }

    /// A listener on a fresh abstract name that answers one connection
    /// with `Reply::None`, returning whether it was asked for a seed.
    fn impostor(name: &str) -> Result<std::thread::JoinHandle<bool>> {
        let listener = UnixListener::bind_addr(&abstract_address(name)?)?;
        Ok(std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return false;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let asked = matches!(receive::<Request>(&stream), Ok(Some(Request::Claim)));
            let _ = send(&stream, &Reply::None);
            asked
        }))
    }

    fn claims_from(state_pid: u32, label: &str) -> Result<bool> {
        let directory = scratch(label)?;
        let name = format!(
            "sail-kani-test-{label}-{}-{}",
            std::process::id(),
            super::super::unix_ms()
        );
        let listener = impostor(&name)?;
        let state = State {
            pid: state_pid,
            socket: name,
        };
        std::fs::write(directory.join(STATE), serde_json::to_vec(&state)?)?;
        assert!(claim(&directory, &directory, 1 << 30).is_none());
        let asked = listener.join().map_err(|_| "impostor panicked")?;
        std::fs::remove_dir_all(&directory)?;
        Ok(asked)
    }

    /// Whoever holds the abstract name but is not the spawner `spawner.json`
    /// names is never asked for a seed, so it never gets the tool, its
    /// descriptors or the right to report its status.
    #[test]
    fn only_the_named_spawner_is_asked_for_a_seed() -> Result {
        assert!(!claims_from(std::os::unix::process::parent_id(), "other")?);
        // The same listener as the named spawner is asked.
        assert!(claims_from(std::process::id(), "self")?);
        Ok(())
    }

    #[test]
    fn the_checked_memory_limit_is_the_kernels_page_rounded_one() {
        let page = u64::try_from(rustix::param::page_size()).unwrap_or(4096);
        assert_eq!(shown_memory_max(64 << 20), (64_u64 << 20).to_string());
        assert_eq!(shown_memory_max((64 << 20) + 1), (64_u64 << 20).to_string());
        assert_eq!(shown_memory_max(3 * page - 1), (2 * page).to_string());
    }

    /// What a fake seed does after receiving the tool and its descriptors.
    #[derive(Clone, Copy)]
    enum Behaviour {
        /// Closes the channel without a word (it died before the exec).
        Vanish,
        Fail,
        /// Announces the exec, then the channel ends (the exec happened).
        Exec,
        /// Announces the exec, then fails it.
        ExecFails,
        /// Announces the exec, then says something that is not evidence.
        Garbage,
    }

    fn start_with(behaviour: Behaviour) -> Result<std::result::Result<Started, Failure>> {
        let (ours, theirs) = UnixStream::pair()?;
        let (connection, _spawner) = UnixStream::pair()?;
        let mut child = Command::new("sleep").arg("30").spawn()?;
        let pid = i32::try_from(child.id())?;
        let pidfd = rustix::process::pidfd_open(
            rustix::process::Pid::from_raw(pid).ok_or("pid")?,
            rustix::process::PidfdFlags::empty(),
        )?;
        let seed = std::thread::spawn(move || -> std::io::Result<bool> {
            let exec = receive_bounded::<Exec>(&theirs, MAX_EXEC)?;
            let fds = receive_fds(&theirs, 3)?;
            match behaviour {
                Behaviour::Vanish => {}
                Behaviour::Fail => send(&theirs, &Seeded::Failed { error: "no".into() })?,
                Behaviour::Exec => send(&theirs, &Seeded::Exec)?,
                Behaviour::ExecFails => {
                    send(&theirs, &Seeded::Exec)?;
                    send(
                        &theirs,
                        &Seeded::Failed {
                            error: "exec".into(),
                        },
                    )?;
                }
                Behaviour::Garbage => {
                    send(&theirs, &Seeded::Exec)?;
                    send(&theirs, &Seeded::Exec)?;
                }
            }
            Ok(exec.is_some_and(|exec| exec.args == [OsString::from("a")]) && fds.len() == 3)
        });
        let claim = Claim {
            pid: child.id(),
            leaf: PathBuf::new(),
            channel: ours,
            pidfd,
            connection,
        };
        let null = std::fs::File::open("/dev/null")?;
        let started = claim.start(
            Path::new("/bin/true"),
            "cbmc",
            &[OsString::from("a")],
            Vec::new(),
            [null.as_fd(), null.as_fd(), null.as_fd()],
        );
        let handed = seed.join().map_err(|_| "seed panicked")??;
        assert!(handed);
        if let Err(Failure::Lost(started, _)) = &started {
            started.kill();
        }
        let _ = child.kill();
        let _ = child.wait();
        Ok(started)
    }

    /// Only the announcement followed by the end of the channel is a start;
    /// a seed that ends silently or reports a failure did not run the tool,
    /// and anything else after the hand-over is lost, never a fallback.
    #[test]
    fn only_an_announced_exec_is_a_start() -> Result {
        assert!(start_with(Behaviour::Exec)?.is_ok());
        for behaviour in [Behaviour::Vanish, Behaviour::Fail, Behaviour::ExecFails] {
            assert!(matches!(
                start_with(behaviour)?,
                Err(Failure::NotStarted(_))
            ));
        }
        assert!(matches!(
            start_with(Behaviour::Garbage)?,
            Err(Failure::Lost(..))
        ));
        Ok(())
    }

    /// With a receive timeout set, a stop and continue interrupts a blocked
    /// read even without a signal handler; the read is retried.
    #[test]
    fn a_stop_and_continue_does_not_break_a_receive() -> Result {
        let (ours, theirs) = UnixStream::pair()?;
        ours.set_read_timeout(Some(Duration::from_secs(10)))?;
        let pid = std::process::id();
        let mut signals = Command::new("sh")
            .arg("-c")
            .arg(format!("sleep 0.2; kill -STOP {pid}; kill -CONT {pid}"))
            .spawn()?;
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            send(&theirs, &Reply::Stopped)
        });
        let received = receive::<Reply>(&ours);
        signals.wait()?;
        sender.join().map_err(|_| "sender panicked")??;
        assert!(matches!(received?, Some(Reply::Stopped)));
        Ok(())
    }
}
