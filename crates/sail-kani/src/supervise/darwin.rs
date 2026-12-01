//! macOS process supervision for the stand-in and the run (ADR 0196).
//!
//! macOS has no cgroups and no child subreaper. Each stand-in leads a
//! process group of its own, which the tool and its descendants inherit; the
//! live stand-in pins the group identifier. A `kqueue` follows every fork of
//! the tool's tree, so a descendant that leaves the group is still tracked.
//! Killing is freeze, verify, kill: every candidate's identity is checked,
//! it is stopped, checked again, and only once a whole round finds nothing
//! new is the stopped set killed. A process whose identity does not hold is
//! never signalled.
//!
//! Every process-table read goes through [`ProcTable`], so the procedures are
//! tested against a fake table as well as the real one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::process::Signal;

/// Rounds a sweep may take to converge before its count is unobserved.
pub(super) const ROUNDS: usize = 64;
/// Processes one stand-in may track before tracking is given up.
const MAX_TRACKED: usize = 1 << 16;

/// What the process table says about one live process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Info {
    pub(super) pid: u32,
    pub(super) ppid: u32,
    pub(super) pgid: u32,
    pub(super) uid: u32,
    /// Start time, microseconds since the Unix epoch.
    pub(super) start_us: u64,
}

impl Info {
    /// The same process: a pid is reused only with a new start time.
    fn same(&self, other: &Self) -> bool {
        self.pid == other.pid && self.start_us == other.start_us && self.uid == other.uid
    }
}

/// One read of the process table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Lookup<T> {
    Found(T),
    /// The process has exited: gone, or a zombie whose task is torn down.
    Gone,
    /// The read failed for another reason.
    Failed(String),
}

/// The process table, as the supervision procedures read and act on it.
pub(super) trait ProcTable {
    /// Every process in a group, including zombies.
    fn group(&self, pgid: u32) -> Result<Vec<u32>, String>;
    /// Every child of a process, including zombies.
    fn children(&self, ppid: u32) -> Result<Vec<u32>, String>;
    /// A live process's identity. Zombies are [`Lookup::Gone`].
    fn info(&self, pid: u32) -> Lookup<Info>;
    /// A live process's current physical footprint in bytes.
    fn footprint(&self, pid: u32) -> Lookup<u64>;
    /// A process's lifetime peak physical footprint, readable from a zombie.
    fn lifetime_peak(&self, pid: u32) -> Lookup<u64>;
    /// Send a signal.
    fn signal(&self, pid: u32, signal: Signal) -> Lookup<()>;
}

/// The real process table: libproc and `kill`.
pub(super) struct Libproc;

/// The errno in one of libproc's error messages (`... errno = N, ...`).
fn errno_of(message: &str) -> Option<i32> {
    let rest = message.split("errno = ").nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn lookup<T>(result: Result<T, String>) -> Lookup<T> {
    match result {
        Ok(value) => Lookup::Found(value),
        Err(message) if errno_of(&message) == Some(rustix::io::Errno::SRCH.raw_os_error()) => {
            Lookup::Gone
        }
        Err(message) => Lookup::Failed(message),
    }
}

fn raw(pid: u32) -> Option<i32> {
    i32::try_from(pid).ok().filter(|pid| *pid > 0)
}

fn listed(filter: libproc::processes::ProcFilter) -> Result<Vec<u32>, String> {
    // libproc tells an empty list from a failure by errno, which a
    // successful call leaves as it was.
    nix::errno::Errno::clear();
    libproc::processes::pids_by_type(filter)
        .map(|pids| pids.into_iter().filter(|pid| *pid != 0).collect())
        .map_err(|error| format!("cannot list processes: {error}"))
}

impl ProcTable for Libproc {
    fn group(&self, pgid: u32) -> Result<Vec<u32>, String> {
        listed(libproc::processes::ProcFilter::ByProgramGroup { pgrpid: pgid })
    }

    fn children(&self, ppid: u32) -> Result<Vec<u32>, String> {
        listed(libproc::processes::ProcFilter::ByParentProcess { ppid })
    }

    fn info(&self, pid: u32) -> Lookup<Info> {
        let Some(raw) = raw(pid) else {
            return Lookup::Gone;
        };
        match lookup(libproc::libproc::proc_pid::pidinfo::<
            libproc::libproc::bsd_info::BSDInfo,
        >(raw, 0))
        {
            Lookup::Found(info) => Lookup::Found(Info {
                pid: info.pbi_pid,
                ppid: info.pbi_ppid,
                pgid: info.pbi_pgid,
                uid: info.pbi_uid,
                start_us: info
                    .pbi_start_tvsec
                    .saturating_mul(1_000_000)
                    .saturating_add(info.pbi_start_tvusec),
            }),
            Lookup::Gone => Lookup::Gone,
            Lookup::Failed(error) => Lookup::Failed(error),
        }
    }

    fn footprint(&self, pid: u32) -> Lookup<u64> {
        self.rusage(pid, |usage| usage.ri_phys_footprint)
    }

    fn lifetime_peak(&self, pid: u32) -> Lookup<u64> {
        self.rusage(pid, |usage| usage.ri_lifetime_max_phys_footprint)
    }

    fn signal(&self, pid: u32, signal: Signal) -> Lookup<()> {
        let Some(pid) = raw(pid).and_then(rustix::process::Pid::from_raw) else {
            return Lookup::Gone;
        };
        match rustix::process::kill_process(pid, signal) {
            Ok(()) => Lookup::Found(()),
            Err(rustix::io::Errno::SRCH) => Lookup::Gone,
            Err(error) => Lookup::Failed(format!("cannot signal process {pid:?}: {error}")),
        }
    }
}

impl Libproc {
    fn rusage(
        &self,
        pid: u32,
        field: impl Fn(&libproc::libproc::pid_rusage::RUsageInfoV4) -> u64,
    ) -> Lookup<u64> {
        let _ = self;
        let Some(raw) = raw(pid) else {
            return Lookup::Gone;
        };
        match lookup(libproc::libproc::pid_rusage::pidrusage::<
            libproc::libproc::pid_rusage::RUsageInfoV4,
        >(raw))
        {
            Lookup::Found(usage) => Lookup::Found(field(&usage)),
            Lookup::Gone => Lookup::Gone,
            Lookup::Failed(error) => Lookup::Failed(error),
        }
    }
}

/// This process's effective user.
pub(super) fn own_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Now, in microseconds since the Unix epoch.
pub(super) fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
        })
}

/// What to do with a candidate whose identity does not hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mismatch {
    /// It is in the stand-in's pinned group, so it is ours but cannot be
    /// verified: the count is unobserved. It is still never signalled.
    Unobserved,
    /// The run sweep: the group may be another's after reuse; skip it.
    Skip,
}

/// Which processes a sweep may stop and kill.
#[derive(Clone, Copy, Debug)]
pub(super) struct Scope {
    /// The process group swept.
    pub(super) pgid: u32,
    /// A process never signalled: the sweeping stand-in itself (0: none).
    pub(super) own: u32,
    /// The only user whose processes are signalled.
    pub(super) uid: u32,
    /// Nothing that started before this (microseconds) is signalled.
    pub(super) not_before_us: u64,
    pub(super) mismatch: Mismatch,
}

/// The outcome of one sweep.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Swept {
    /// Processes stopped and killed.
    pub(super) killed: u64,
    /// Why the count is not a positive observation, if it is not.
    pub(super) unobserved: Option<String>,
}

impl Swept {
    /// The count, when every listing succeeded and the rounds converged.
    pub(super) fn count(&self) -> Option<u64> {
        self.unobserved.is_none().then_some(self.killed)
    }
}

/// Freeze, verify and kill every live process of `scope`'s group, every live
/// tracked process and every descendant of a stopped one.
///
/// The sweep has converged only when a round stops nothing new and lists
/// exactly what the round before it listed. A process that forks and exits
/// over and over (a fork-and-exit chain) can be gone by the time each round
/// reaches it, so a round that stops nothing proves nothing on its own; but
/// a chain always has a live member, which is listed, so two equal
/// listings mean every live member listed was already stopped or is not
/// ours.
pub(super) fn sweep(table: &dyn ProcTable, scope: &Scope, tracked: &BTreeMap<u32, u64>) -> Swept {
    let mut stopped: BTreeMap<u32, Info> = BTreeMap::new();
    let mut ignored: BTreeSet<(u32, u64)> = BTreeSet::new();
    let mut unobserved: Option<String> = None;
    let mut converged = false;
    let mut previous: Option<BTreeSet<u32>> = None;
    for _ in 0..ROUNDS {
        let mut listed: BTreeSet<u32> = BTreeSet::new();
        let mut listings = vec![table.group(scope.pgid)];
        listings.extend(stopped.keys().map(|pid| table.children(*pid)));
        for listing in listings {
            match listing {
                Ok(pids) => listed.extend(pids),
                Err(error) => {
                    unobserved.get_or_insert(error);
                }
            }
        }
        let mut candidates = listed.clone();
        candidates.extend(tracked.keys());
        let mut new = false;
        for pid in candidates {
            if pid == scope.own || stopped.contains_key(&pid) {
                continue;
            }
            match freeze(table, scope, tracked, &stopped, &mut ignored, pid) {
                Frozen::Stopped(info) => {
                    stopped.insert(pid, info);
                    new = true;
                }
                Frozen::Skipped => {}
                Frozen::Unobserved(reason) => {
                    unobserved.get_or_insert(reason);
                }
            }
        }
        if !new && previous.as_ref() == Some(&listed) {
            converged = true;
            break;
        }
        previous = Some(listed);
    }
    if !converged {
        unobserved.get_or_insert_with(|| format!("processes kept appearing for {ROUNDS} rounds"));
    }
    let mut killed = 0;
    for (pid, info) in &stopped {
        // A stopped process cannot change; check its identity once more.
        match table.info(*pid) {
            Lookup::Found(now) if now.same(info) => {}
            Lookup::Found(_) | Lookup::Gone => continue,
            Lookup::Failed(error) => {
                unobserved.get_or_insert(error);
                continue;
            }
        }
        match table.signal(*pid, Signal::KILL) {
            Lookup::Found(()) => killed += 1,
            Lookup::Gone => {}
            Lookup::Failed(error) => {
                unobserved.get_or_insert(error);
            }
        }
    }
    Swept { killed, unobserved }
}

/// End `scope`'s tree: sweep until two sweeps in a row converge and kill
/// nothing, at most [`ROUNDS`] sweeps. One sweep can converge before a process
/// still being created is listed; a later sweep stops and kills it. The count
/// is unobserved when the sweeps never settle.
pub(super) fn end(table: &dyn ProcTable, scope: &Scope, tracked: &BTreeMap<u32, u64>) -> Swept {
    let mut killed = 0;
    let mut quiet = 0;
    for _ in 0..ROUNDS {
        let swept = sweep(table, scope, tracked);
        killed += swept.killed;
        quiet = if swept.count() == Some(0) {
            quiet + 1
        } else {
            0
        };
        if quiet == 2 {
            return Swept {
                killed,
                unobserved: None,
            };
        }
    }
    Swept {
        killed,
        unobserved: Some(format!("the tree kept changing for {ROUNDS} sweeps")),
    }
}

enum Frozen {
    Stopped(Info),
    Skipped,
    Unobserved(String),
}

/// Whether a live process belongs to the sweep: the right user, started no
/// earlier than the scope, and in the group, tracked by identity, or a
/// child of a stopped process.
fn belongs(
    info: &Info,
    scope: &Scope,
    tracked: &BTreeMap<u32, u64>,
    stopped: &BTreeMap<u32, Info>,
) -> bool {
    info.uid == scope.uid
        && info.start_us >= scope.not_before_us
        && (info.pgid == scope.pgid
            || tracked.get(&info.pid) == Some(&info.start_us)
            || stopped.contains_key(&info.ppid))
}

fn freeze(
    table: &dyn ProcTable,
    scope: &Scope,
    tracked: &BTreeMap<u32, u64>,
    stopped: &BTreeMap<u32, Info>,
    ignored: &mut BTreeSet<(u32, u64)>,
    pid: u32,
) -> Frozen {
    let info = match table.info(pid) {
        Lookup::Found(info) => info,
        Lookup::Gone => return Frozen::Skipped,
        Lookup::Failed(error) => return Frozen::Unobserved(error),
    };
    if ignored.contains(&(pid, info.start_us)) {
        return Frozen::Skipped;
    }
    if !belongs(&info, scope, tracked, stopped) {
        // Only a mismatch that cannot change is remembered: the user, the
        // start time and a tracked pid's start time are fixed for the life
        // of a process, but its group and parent are not, and a process not
        // yet in the sweep may belong once its parent is stopped.
        let permanent = info.uid != scope.uid
            || info.start_us < scope.not_before_us
            || tracked
                .get(&pid)
                .is_some_and(|start_us| *start_us != info.start_us);
        if permanent {
            ignored.insert((pid, info.start_us));
        }
        // A tracked pid with a new start time is a reused pid: the tracked
        // process is gone. Anything else in the pinned group is ours.
        let ours = info.pgid == scope.pgid && scope.mismatch == Mismatch::Unobserved;
        return if ours {
            Frozen::Unobserved(format!(
                "process {pid} in the group cannot be verified as the tool's"
            ))
        } else {
            Frozen::Skipped
        };
    }
    match table.signal(pid, Signal::STOP) {
        Lookup::Found(()) => {}
        Lookup::Gone => return Frozen::Skipped,
        Lookup::Failed(error) => return Frozen::Unobserved(error),
    }
    match table.info(pid) {
        Lookup::Found(now) if now.same(&info) => Frozen::Stopped(info),
        Lookup::Found(_) => {
            // The pid changed hands between the checks: undo the stop.
            let _ = table.signal(pid, Signal::CONT);
            ignored.insert((pid, info.start_us));
            Frozen::Skipped
        }
        Lookup::Gone => Frozen::Skipped,
        Lookup::Failed(error) => Frozen::Unobserved(error),
    }
}

/// The sum of the current footprints of the group's and the tracked live
/// processes, except `own`. `None` with the reason when a read failed for
/// any reason but the process having exited.
pub(super) fn footprint(
    table: &dyn ProcTable,
    pgid: u32,
    own: u32,
    tracked: &BTreeMap<u32, u64>,
) -> Result<u64, String> {
    let mut pids: BTreeSet<u32> = table.group(pgid)?.into_iter().collect();
    pids.extend(tracked.keys());
    pids.remove(&own);
    let mut sum = 0_u64;
    for pid in pids {
        match table.footprint(pid) {
            Lookup::Found(bytes) => sum = sum.saturating_add(bytes),
            Lookup::Gone => {}
            Lookup::Failed(error) => return Err(error),
        }
    }
    Ok(sum)
}

/// Whether every process in a group has exited: the group lists only
/// zombies, which macOS refuses to signal with `EPERM`.
#[must_use]
pub fn only_zombies(pgid: u32) -> bool {
    let table = Libproc;
    table.group(pgid).is_ok_and(|pids| {
        pids.into_iter()
            .all(|pid| matches!(table.info(pid), Lookup::Gone))
    })
}

/// How often the run sweep looks for stand-ins that are gone.
const RUN_POLL: Duration = Duration::from_millis(200);

/// One stand-in's group, as its record names it.
#[derive(Clone, Copy, Debug)]
struct Recorded {
    pgid: u32,
    started_unix_ms: u64,
}

/// The run-level sweep of every recorded stand-in group (ADR 0196).
///
/// macOS stand-ins leave the driver's process group, so the driver-group
/// kill does not reach them or their tools. While the driver runs, the
/// group of every stand-in that is gone (as after Kani's harness-timeout
/// `SIGKILL` of a stand-in, which orphans its `cbmc`) is swept at once; when
/// the driver has ended, every recorded group still live is swept. A group
/// whose leader pid now belongs to a process started after its record is
/// another's group and is skipped. A group seen empty once its leader is
/// gone is retired and never swept again: macOS reuses a group's number
/// only after the group is empty, so anything in it later is another's.
/// The count is `scope_leftovers`.
pub struct RunSweep {
    directory: PathBuf,
    not_before_us: u64,
    uid: u32,
    groups: BTreeMap<String, Recorded>,
    swept: BTreeSet<u32>,
    retired: BTreeSet<u32>,
    killed: u64,
    unobserved: bool,
    polled: Option<Instant>,
}

impl RunSweep {
    /// Start, just before the driver is spawned, for the run whose
    /// supervision directory is `directory`.
    #[must_use]
    pub fn new(directory: &Path) -> Self {
        Self {
            directory: directory.to_path_buf(),
            not_before_us: now_us(),
            uid: own_uid(),
            groups: BTreeMap::new(),
            swept: BTreeSet::new(),
            retired: BTreeSet::new(),
            killed: 0,
            unobserved: false,
            polled: None,
        }
    }

    /// Read the groups of records not yet known. `false` when a record that
    /// should name one could not be read.
    fn discover(&mut self) -> bool {
        let Ok(entries) = std::fs::read_dir(super::records(&self.directory)) else {
            return false;
        };
        let mut complete = true;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let json = Path::new(&name)
                .extension()
                .is_some_and(|extension| extension == "json");
            if name.starts_with('.') || !json || self.groups.contains_key(&name) {
                continue;
            }
            match super::read_json::<super::Record>(&entry.path()) {
                Ok(record) => {
                    if let Some(pgid) = record.process_group {
                        self.groups.insert(
                            name,
                            Recorded {
                                pgid,
                                started_unix_ms: record.started_unix_ms,
                            },
                        );
                    }
                }
                Err(_) => complete = false,
            }
        }
        complete
    }

    /// Whether the group's leader pid is a process started after its record:
    /// then the group identifier is another's.
    fn reused(recorded: &Recorded, table: &dyn ProcTable) -> Option<bool> {
        match table.info(recorded.pgid) {
            Lookup::Found(info) => Some(
                info.start_us
                    > recorded
                        .started_unix_ms
                        .saturating_add(1)
                        .saturating_mul(1_000),
            ),
            Lookup::Gone => Some(false),
            Lookup::Failed(_) => None,
        }
    }

    /// Retire a group whose leader is gone once it lists no process at all,
    /// zombies included. `true` when it is (now) retired.
    fn retire_if_empty(&mut self, table: &dyn ProcTable, pgid: u32) -> bool {
        if !self.retired.contains(&pgid) && table.group(pgid).is_ok_and(|pids| pids.is_empty()) {
            self.retired.insert(pgid);
        }
        self.retired.contains(&pgid)
    }

    fn sweep_group(&mut self, table: &dyn ProcTable, pgid: u32) {
        let scope = Scope {
            pgid,
            own: 0,
            uid: self.uid,
            not_before_us: self.not_before_us,
            mismatch: Mismatch::Skip,
        };
        let swept = sweep(table, &scope, &BTreeMap::new());
        self.killed += swept.killed;
        self.unobserved |= swept.unobserved.is_some();
        self.swept.insert(pgid);
    }

    /// While the driver runs: sweep the group of every stand-in that is
    /// gone. Cheap when called often; it acts at most every 200 ms.
    pub fn poll(&mut self) {
        if self.polled.is_some_and(|at| at.elapsed() < RUN_POLL) {
            return;
        }
        self.polled = Some(Instant::now());
        self.discover();
        self.poll_table(&Libproc);
    }

    fn poll_table(&mut self, table: &dyn ProcTable) {
        let pending: Vec<Recorded> = self
            .groups
            .values()
            .filter(|recorded| !self.retired.contains(&recorded.pgid))
            .copied()
            .collect();
        for recorded in pending {
            // The stand-in leads its group: its pid is the group's.
            match table.info(recorded.pgid) {
                Lookup::Found(_) if Self::reused(&recorded, table) == Some(true) => {
                    self.retired.insert(recorded.pgid);
                }
                Lookup::Gone => {
                    if !self.retire_if_empty(table, recorded.pgid)
                        && !self.swept.contains(&recorded.pgid)
                    {
                        self.sweep_group(table, recorded.pgid);
                    }
                }
                Lookup::Found(_) | Lookup::Failed(_) => {}
            }
        }
    }

    /// After the driver: sweep every recorded group not retired. The number
    /// of processes killed by the whole run sweep, or `None` when a record,
    /// a listing or a group's leader could not be read or a sweep did not
    /// converge.
    #[must_use]
    pub fn finish(mut self) -> Option<u64> {
        if !self.discover() {
            self.unobserved = true;
        }
        self.finish_table(&Libproc)
    }

    fn finish_table(mut self, table: &dyn ProcTable) -> Option<u64> {
        let groups: Vec<Recorded> = self
            .groups
            .values()
            .filter(|recorded| !self.retired.contains(&recorded.pgid))
            .copied()
            .collect();
        for recorded in groups {
            match Self::reused(&recorded, table) {
                Some(false) => {
                    if !self.retire_if_empty(table, recorded.pgid) {
                        self.sweep_group(table, recorded.pgid);
                    }
                }
                Some(true) => {}
                None => self.unobserved = true,
            }
        }
        (!self.unobserved).then_some(self.killed)
    }
}

/// Fork tracking: a `kqueue` that reports every fork in the tool's tree.
pub(super) struct Tracker {
    queue: nix::sys::event::Kqueue,
    tool: u32,
    not_before_us: u64,
    /// Every process forked in the tree: pid and start time.
    pub(super) tracked: BTreeMap<u32, u64>,
    /// Why tracking is incomplete, if it is.
    pub(super) failed: Option<String>,
}

/// What one wait observed.
#[derive(Debug, Default)]
pub(super) struct Woke {
    /// The tool's exit was reported.
    pub(super) exited: bool,
}

impl Tracker {
    /// Watch `tool` (started no earlier than `not_before_us`) and every
    /// process it has forked so far.
    ///
    /// # Errors
    /// When the queue cannot be made or the tool cannot be registered.
    pub(super) fn new(
        table: &dyn ProcTable,
        tool: u32,
        not_before_us: u64,
    ) -> Result<Self, String> {
        let queue = nix::sys::event::Kqueue::new()
            .map_err(|error| format!("cannot track forks: kqueue: {error}"))?;
        let mut tracker = Self {
            queue,
            tool,
            not_before_us,
            tracked: BTreeMap::new(),
            failed: None,
        };
        match tracker.register(tool, true) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => {}
            Err(error) => return Err(format!("cannot track forks of the tool: {error}")),
        }
        tracker.forked(table, tool);
        Ok(tracker)
    }

    fn register(&self, pid: u32, exit: bool) -> Result<(), rustix::io::Errno> {
        use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent};
        let Ok(ident) = usize::try_from(pid) else {
            return Err(rustix::io::Errno::SRCH);
        };
        let mut flags = FilterFlag::NOTE_FORK;
        if exit {
            flags |= FilterFlag::NOTE_EXIT;
        }
        let change = KEvent::new(
            ident,
            EventFilter::EVFILT_PROC,
            EvFlags::EV_ADD,
            flags,
            0,
            0,
        );
        let zero = nix::libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut none: [KEvent; 0] = [];
        self.queue
            .kevent(&[change], &mut none, Some(zero))
            .map(|_| ())
            .map_err(|error| rustix::io::Errno::from_raw_os_error(error as i32))
    }

    /// `parent` forked: track each new child, then that child's own children,
    /// so a grandchild forked before its parent was registered is found.
    fn forked(&mut self, table: &dyn ProcTable, parent: u32) {
        let mut pending = vec![parent];
        while let Some(parent) = pending.pop() {
            let children = match table.children(parent) {
                Ok(children) => children,
                Err(error) => {
                    self.failed.get_or_insert(error);
                    continue;
                }
            };
            for child in children {
                let info = match table.info(child) {
                    Lookup::Found(info) => info,
                    Lookup::Gone => continue,
                    Lookup::Failed(error) => {
                        self.failed.get_or_insert(error);
                        continue;
                    }
                };
                if info.ppid != parent
                    || info.start_us < self.not_before_us
                    || self.tracked.get(&child) == Some(&info.start_us)
                {
                    continue;
                }
                if self.tracked.len() >= MAX_TRACKED {
                    self.failed
                        .get_or_insert_with(|| "too many processes to track".into());
                    return;
                }
                match self.register(child, false) {
                    Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                    Err(error) => {
                        self.failed.get_or_insert_with(|| {
                            format!("cannot track process {child}: {error}")
                        });
                    }
                }
                self.tracked.insert(child, info.start_us);
                pending.push(child);
            }
        }
    }

    /// Wait up to `wait` for the tool's exit, handling every fork reported
    /// meanwhile.
    pub(super) fn wait(&mut self, table: &dyn ProcTable, wait: Duration) -> Woke {
        use nix::sys::event::{EventFilter, FilterFlag, KEvent};
        let timeout = nix::libc::timespec {
            tv_sec: nix::libc::time_t::try_from(wait.as_secs()).unwrap_or(nix::libc::time_t::MAX),
            tv_nsec: nix::libc::c_long::from(wait.subsec_nanos()),
        };
        let mut events = [KEvent::new(
            0,
            EventFilter::EVFILT_PROC,
            nix::sys::event::EvFlags::empty(),
            FilterFlag::empty(),
            0,
            0,
        ); 64];
        let mut woke = Woke::default();
        let count = match self.queue.kevent(&[], &mut events, Some(timeout)) {
            Ok(count) => count,
            Err(nix::errno::Errno::EINTR) => return woke,
            Err(error) => {
                self.failed
                    .get_or_insert_with(|| format!("cannot wait for forks: {error}"));
                // Keep the loop's cadence without a working queue.
                std::thread::sleep(wait.min(Duration::from_millis(10)));
                return woke;
            }
        };
        for event in events.iter().take(count) {
            let Ok(pid) = u32::try_from(event.ident()) else {
                continue;
            };
            if event.fflags().contains(FilterFlag::NOTE_FORK) {
                // The parent may have exited; its pid is then checked by
                // each child's recorded parent and start time.
                self.forked(table, pid);
            }
            if pid == self.tool && event.fflags().contains(FilterFlag::NOTE_EXIT) {
                woke.exited = true;
            }
        }
        woke
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Clone, Debug)]
    struct Process {
        info: Info,
        zombie: bool,
        stopped: bool,
        killed: bool,
        footprint: Lookup<u64>,
    }

    /// A process table in memory. `forks` lists processes that appear (as
    /// children forked by a running parent) each time the table is listed,
    /// until their parent is stopped.
    #[derive(Default)]
    struct Fake {
        processes: RefCell<BTreeMap<u32, Process>>,
        forks: RefCell<Vec<Info>>,
        signals: RefCell<Vec<(u32, Signal)>>,
        fail_listing: bool,
        /// Replace this pid with a new process after it is stopped.
        reuse_after_stop: Option<u32>,
        /// A fork-and-exit chain's current member: each time its identity is
        /// read it has already forked its successor (the next pid) and exited.
        chain: RefCell<Option<u32>>,
        /// This process calls `setsid` just before its identity is first read.
        setsid_on_info: Option<u32>,
        /// A process that becomes visible at this group listing, whatever
        /// its parent's state: a fork still in flight when a sweep settles.
        late: RefCell<Option<(usize, Info)>>,
        listings: std::cell::Cell<usize>,
    }

    fn info(process: u32, parent: u32, group: u32, start_us: u64) -> Info {
        Info {
            pid: process,
            ppid: parent,
            pgid: group,
            uid: 501,
            start_us,
        }
    }

    impl Fake {
        fn add(&self, info: Info) {
            self.processes.borrow_mut().insert(
                info.pid,
                Process {
                    info,
                    zombie: false,
                    stopped: false,
                    killed: false,
                    footprint: Lookup::Found(1 << 20),
                },
            );
        }

        fn spawn_forks(&self) {
            let mut forks = self.forks.borrow_mut();
            let mut kept = Vec::new();
            for child in forks.drain(..) {
                let parent_running = self
                    .processes
                    .borrow()
                    .get(&child.ppid)
                    .is_some_and(|parent| !parent.stopped && !parent.killed && !parent.zombie);
                if parent_running {
                    self.add(child);
                } else {
                    kept.push(child);
                }
            }
            *forks = kept;
        }

        fn live(&self, pid: u32) -> bool {
            self.processes
                .borrow()
                .get(&pid)
                .is_some_and(|process| !process.killed && !process.zombie)
        }
    }

    impl ProcTable for Fake {
        fn group(&self, pgid: u32) -> Result<Vec<u32>, String> {
            if self.fail_listing {
                return Err("listing failed".into());
            }
            self.listings.set(self.listings.get() + 1);
            let due = matches!(*self.late.borrow(), Some((at, _)) if at <= self.listings.get());
            if due && let Some((_, late)) = self.late.borrow_mut().take() {
                self.add(late);
            }
            self.spawn_forks();
            Ok(self
                .processes
                .borrow()
                .values()
                .filter(|process| process.info.pgid == pgid && !process.killed)
                .map(|process| process.info.pid)
                .collect())
        }

        fn children(&self, ppid: u32) -> Result<Vec<u32>, String> {
            self.spawn_forks();
            Ok(self
                .processes
                .borrow()
                .values()
                .filter(|process| process.info.ppid == ppid && !process.killed)
                .map(|process| process.info.pid)
                .collect())
        }

        fn info(&self, pid: u32) -> Lookup<Info> {
            if self.setsid_on_info == Some(pid)
                && let Some(process) = self.processes.borrow_mut().get_mut(&pid)
            {
                process.info.pgid = pid;
            }
            let head = *self.chain.borrow();
            if head == Some(pid) {
                let next = {
                    let mut processes = self.processes.borrow_mut();
                    let Some(process) = processes.get_mut(&pid) else {
                        return Lookup::Gone;
                    };
                    // Exited and reaped at once, as by launchd.
                    process.killed = true;
                    Info {
                        pid: pid + 1,
                        ppid: pid,
                        start_us: process.info.start_us + 1,
                        ..process.info
                    }
                };
                self.add(next);
                *self.chain.borrow_mut() = Some(pid + 1);
                return Lookup::Gone;
            }
            match self.processes.borrow().get(&pid) {
                Some(process) if !process.killed && !process.zombie => Lookup::Found(process.info),
                _ => Lookup::Gone,
            }
        }

        fn footprint(&self, pid: u32) -> Lookup<u64> {
            match self.processes.borrow().get(&pid) {
                Some(process) if !process.killed && !process.zombie => process.footprint.clone(),
                _ => Lookup::Gone,
            }
        }

        fn lifetime_peak(&self, pid: u32) -> Lookup<u64> {
            self.footprint(pid)
        }

        fn signal(&self, pid: u32, signal: Signal) -> Lookup<()> {
            self.signals.borrow_mut().push((pid, signal));
            let reuse = self.reuse_after_stop == Some(pid) && signal == Signal::STOP;
            {
                let mut processes = self.processes.borrow_mut();
                let Some(process) = processes.get_mut(&pid) else {
                    return Lookup::Gone;
                };
                if process.killed || process.zombie {
                    return Lookup::Gone;
                }
                if signal == Signal::STOP {
                    process.stopped = true;
                } else if signal == Signal::CONT {
                    process.stopped = false;
                } else if signal == Signal::KILL {
                    process.killed = true;
                }
            }
            if reuse {
                // The process exited and its pid went to a stranger.
                self.add(Info {
                    pgid: 1,
                    start_us: 9_999_999,
                    ..info(pid, 1, 1, 0)
                });
            }
            Lookup::Found(())
        }
    }

    fn scope(pgid: u32) -> Scope {
        Scope {
            pgid,
            own: pgid,
            uid: 501,
            not_before_us: 1_000,
            mismatch: Mismatch::Unobserved,
        }
    }

    #[test]
    fn a_group_tree_is_frozen_then_killed_except_the_stand_in() {
        let table = Fake::default();
        table.add(info(100, 1, 100, 500)); // the stand-in
        table.add(info(101, 100, 100, 1_100)); // the tool
        table.add(info(102, 101, 100, 1_200));
        table.add(info(103, 102, 100, 1_300));
        let swept = sweep(&table, &scope(100), &BTreeMap::new());
        assert_eq!(
            swept,
            Swept {
                killed: 3,
                unobserved: None
            }
        );
        assert!(table.live(100));
        assert!(!table.live(101) && !table.live(102) && !table.live(103));
        // Every kill followed a stop.
        let signals = table.signals.borrow();
        for pid in [101, 102, 103] {
            let stop = signals.iter().position(|s| *s == (pid, Signal::STOP));
            let kill = signals.iter().position(|s| *s == (pid, Signal::KILL));
            assert!(stop.is_some() && stop < kill, "{pid}: {signals:?}");
        }
    }

    #[test]
    fn zombies_are_not_leftovers() {
        let table = Fake::default();
        table.add(info(100, 1, 100, 500));
        table.add(info(101, 100, 100, 1_100));
        table
            .processes
            .borrow_mut()
            .entry(101)
            .and_modify(|p| p.zombie = true);
        let swept = sweep(&table, &scope(100), &BTreeMap::new());
        assert_eq!(swept.count(), Some(0));
        assert!(table.signals.borrow().is_empty());
    }

    #[test]
    fn a_fork_storm_converges_once_the_forkers_are_stopped() {
        let table = Fake::default();
        table.add(info(100, 1, 100, 500));
        table.add(info(101, 100, 100, 1_100));
        // Each listing makes a running parent fork its next child.
        for (pid, parent) in (200..260).zip([101].into_iter().chain(200..259)) {
            table
                .forks
                .borrow_mut()
                .push(info(pid, parent, 100, 2_000 + u64::from(pid)));
        }
        let swept = sweep(&table, &scope(100), &BTreeMap::new());
        assert_eq!(swept.unobserved, None);
        // Everything that ever appeared was stopped and killed.
        let processes = table.processes.borrow();
        assert!(
            processes
                .values()
                .filter(|p| p.info.pid != 100)
                .all(|p| p.killed)
        );
        assert_eq!(swept.killed, processes.len() as u64 - 1);
    }

    /// A process listed only after a sweep settled (a fork in flight) is a
    /// leftover after one sweep, but the deadline's repeated sweeps end it.
    #[test]
    fn ending_a_tree_reaches_a_process_listed_only_after_a_sweep_settled() {
        let tree = || {
            let table = Fake::default();
            table.add(info(100, 1, 100, 500));
            table.add(info(101, 100, 100, 1_100));
            // One sweep lists the group twice; the third listing shows it.
            *table.late.borrow_mut() = Some((3, info(102, 101, 100, 1_200)));
            table
        };
        let once = tree();
        assert_eq!(sweep(&once, &scope(100), &BTreeMap::new()).count(), Some(1));
        assert_eq!(sweep(&once, &scope(100), &BTreeMap::new()).count(), Some(1));
        let ended = tree();
        assert_eq!(end(&ended, &scope(100), &BTreeMap::new()).count(), Some(2));
        assert!(!ended.live(101) && !ended.live(102));
        assert_eq!(
            sweep(&ended, &scope(100), &BTreeMap::new()).count(),
            Some(0)
        );
    }

    #[test]
    fn a_reused_pid_is_never_killed() {
        let table = Fake {
            reuse_after_stop: Some(102),
            ..Fake::default()
        };
        table.add(info(100, 1, 100, 500));
        table.add(info(102, 100, 100, 1_200));
        let swept = sweep(&table, &scope(100), &BTreeMap::new());
        assert_eq!(swept.killed, 0);
        // The stranger was resumed, never killed.
        assert!(table.live(102));
        let signals = table.signals.borrow();
        assert!(!signals.contains(&(102, Signal::KILL)), "{signals:?}");
        assert!(signals.contains(&(102, Signal::CONT)));
    }

    #[test]
    fn a_tracked_pid_with_another_start_time_is_a_stranger() {
        let table = Fake::default();
        table.add(info(100, 1, 100, 500));
        // Tracked at start 1_500, now a different process outside the group.
        table.add(info(300, 1, 300, 5_000));
        let tracked = BTreeMap::from([(300, 1_500)]);
        let swept = sweep(&table, &scope(100), &tracked);
        assert_eq!(swept.count(), Some(0));
        assert!(table.signals.borrow().is_empty());
        // The same process, still tracked, escaped the group: it is a leftover.
        let tracked = BTreeMap::from([(300, 5_000)]);
        let swept = sweep(&table, &scope(100), &tracked);
        assert_eq!(swept.count(), Some(1));
        assert!(!table.live(300));
    }

    #[test]
    fn a_group_member_that_cannot_be_verified_is_unobserved_and_untouched() {
        let table = Fake::default();
        table.add(info(100, 1, 100, 500));
        // In the group but started before the tool.
        table.add(info(105, 100, 100, 900));
        let swept = sweep(&table, &scope(100), &BTreeMap::new());
        assert_eq!(swept.count(), None);
        assert!(table.signals.borrow().is_empty());
        // Another user's process in the group: the same.
        let table = Fake::default();
        table.add(info(100, 1, 100, 500));
        table.add(Info {
            uid: 0,
            ..info(106, 100, 100, 1_200)
        });
        let swept = sweep(&table, &scope(100), &BTreeMap::new());
        assert_eq!(swept.count(), None);
        assert!(table.signals.borrow().is_empty());
    }

    #[test]
    fn the_run_sweep_skips_what_it_cannot_verify() {
        let table = Fake::default();
        // An orphaned tool whose stand-in is gone, and another user's process.
        table.add(info(101, 1, 100, 1_100));
        table.add(Info {
            uid: 0,
            ..info(106, 1, 100, 1_200)
        });
        // Started before the run.
        table.add(info(107, 1, 100, 900));
        let run = Scope {
            own: 0,
            mismatch: Mismatch::Skip,
            ..scope(100)
        };
        let swept = sweep(&table, &run, &BTreeMap::new());
        assert_eq!(swept.count(), Some(1));
        assert!(!table.live(101));
        assert!(table.live(106) && table.live(107));
        let signals = table.signals.borrow();
        assert!(signals.iter().all(|(pid, _)| *pid == 101), "{signals:?}");
    }

    /// A fork-and-exit chain is gone each time a round reaches it, but it
    /// is never converged on: every listing names a different member.
    #[test]
    fn a_fork_and_exit_chain_is_never_a_converged_zero() {
        let table = Fake::default();
        table.add(info(100, 1, 100, 500));
        table.add(info(1_000, 100, 100, 1_100));
        *table.chain.borrow_mut() = Some(1_000);
        let swept = sweep(&table, &scope(100), &BTreeMap::new());
        assert_eq!(swept.count(), None, "{swept:?}");
        assert!(table.signals.borrow().is_empty());
    }

    /// A process that leaves the group just before it is checked, and whose
    /// parent is stopped later in the same round, is caught in the next.
    #[test]
    fn a_setsid_child_of_a_later_stopped_parent_is_killed() {
        let table = Fake {
            setsid_on_info: Some(800),
            ..Fake::default()
        };
        table.add(info(100, 1, 100, 500));
        // The parent's pid is above the child's: pids wrapped.
        table.add(info(900, 100, 100, 2_000));
        table.add(info(800, 900, 100, 2_100));
        let swept = sweep(&table, &scope(100), &BTreeMap::new());
        assert_eq!(swept.count(), Some(2), "{swept:?}");
        assert!(!table.live(800) && !table.live(900));
        assert!(table.live(100));
    }

    fn run_sweep(groups: &[(&str, u32)]) -> RunSweep {
        RunSweep {
            directory: PathBuf::new(),
            not_before_us: 1_000,
            uid: 501,
            groups: groups
                .iter()
                .map(|(name, pgid)| {
                    (
                        (*name).to_owned(),
                        Recorded {
                            pgid: *pgid,
                            started_unix_ms: 1,
                        },
                    )
                })
                .collect(),
            swept: BTreeSet::new(),
            retired: BTreeSet::new(),
            killed: 0,
            unobserved: false,
            polled: None,
        }
    }

    /// A gone stand-in's group is swept, then retired once it is empty: a
    /// same-user process that later leads a group with the reused number is
    /// never signalled.
    #[test]
    fn a_retired_group_is_never_swept_after_its_number_is_reused() {
        let table = Fake::default();
        // The stand-in 4242 is gone; its orphaned tool is still in its group.
        table.add(info(5_000, 1, 4_242, 2_000));
        let mut run = run_sweep(&[("a.json", 4_242)]);
        run.poll_table(&table);
        assert!(!table.live(5_000));
        // The group is empty now.
        run.poll_table(&table);
        // Later in the run the number is reused by a stranger's group,
        // whose leader has exited and left a member behind.
        table.processes.borrow_mut().remove(&5_000);
        table.add(info(5_000, 1, 4_242, 50_100));
        table.signals.borrow_mut().clear();
        assert_eq!(run.finish_table(&table), Some(1));
        assert!(table.live(5_000));
        let signals = table.signals.borrow();
        assert!(signals.is_empty(), "{signals:?}");
    }

    /// A group that was not empty when last seen is still swept at the end.
    #[test]
    fn the_final_sweep_reaches_a_group_not_yet_seen_empty() {
        let table = Fake::default();
        table.add(info(5_000, 1, 4_242, 2_000));
        let run = run_sweep(&[("a.json", 4_242)]);
        assert_eq!(run.finish_table(&table), Some(1));
        assert!(!table.live(5_000));
    }

    #[test]
    fn a_failed_listing_is_unobserved() {
        let table = Fake {
            fail_listing: true,
            ..Fake::default()
        };
        assert_eq!(sweep(&table, &scope(100), &BTreeMap::new()).count(), None);
    }

    #[test]
    fn footprints_skip_exited_processes_and_refuse_other_failures() {
        let table = Fake::default();
        table.add(info(100, 1, 100, 500));
        table.add(info(101, 100, 100, 1_100));
        table.add(info(102, 101, 100, 1_200));
        assert_eq!(footprint(&table, 100, 100, &BTreeMap::new()), Ok(2 << 20));
        table
            .processes
            .borrow_mut()
            .entry(102)
            .and_modify(|p| p.footprint = Lookup::Gone);
        assert_eq!(footprint(&table, 100, 100, &BTreeMap::new()), Ok(1 << 20));
        table
            .processes
            .borrow_mut()
            .entry(102)
            .and_modify(|p| p.footprint = Lookup::Failed("denied".into()));
        assert!(footprint(&table, 100, 100, &BTreeMap::new()).is_err());
    }

    #[test]
    fn libproc_errors_carry_their_errno() {
        assert_eq!(
            errno_of("return code = 0, errno = 3, message = 'No such process'"),
            Some(3)
        );
        assert_eq!(errno_of("no number"), None);
        assert_eq!(
            lookup::<u64>(Err("return code = 0, errno = 3, message = 'x'".into())),
            Lookup::Gone
        );
        assert!(matches!(
            lookup::<u64>(Err("return code = 0, errno = 1, message = 'x'".into())),
            Lookup::Failed(_)
        ));
    }
}
