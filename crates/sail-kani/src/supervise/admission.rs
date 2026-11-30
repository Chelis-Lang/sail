//! The memory admission gate across one run's CBMC processes.
//!
//! A CBMC process starts only when its prior peak, with headroom, fits in the
//! run's budget beside every running process, each held at the larger of its
//! prior peak and its current use (spike S6). A running process with a prior
//! time is held only until a quarter past that time; meanwhile the newcomer is
//! assumed to reach its peak no sooner than half-way through its own prior
//! time. So a long harness can start while short ones finish, instead of
//! waiting for all of them. Among waiting processes that fit, the one with
//! the longest prior CBMC time goes first. A harness without a prior reserves
//! nothing: it is admitted, and its leaf's memory limit and the scope's cap
//! still bound it. The gate only delays; it never changes a result: a wrong
//! estimate ends in an out-of-memory no claim, never in a wrong result.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The registry directory inside the run's supervision directory.
pub(super) const DIRECTORY: &str = "admission";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    pid: u32,
    reserve: u64,
    admit: u64,
    prior_ms: u64,
    running: bool,
    #[serde(default)]
    since_ms: u64,
    leaf: Option<String>,
    child: Option<u32>,
}

/// How long a running process is held past its prior time, in percent.
const OVERRUN_PERCENT: u64 = 125;

/// Whether a newcomer needing `need` bytes for about `duration_ms` fits beside
/// `held`: each running process's held bytes and the milliseconds until it is
/// expected to end (`None`: until it ends). The newcomer's use is taken to
/// grow linearly to its peak by half its duration.
fn fits(held: &[(u64, Option<u64>)], need: u64, duration_ms: u64, budget: u64) -> bool {
    if held.is_empty() {
        return true;
    }
    let ramp = |at_ms: u64| -> u64 {
        let half = duration_ms / 2;
        if half == 0 || at_ms >= half {
            need
        } else {
            u64::try_from(u128::from(need) * u128::from(at_ms) / u128::from(half)).unwrap_or(need)
        }
    };
    // Use peaks just before a running process ends; and with all bounded
    // processes gone, the full need beside the unbounded ones.
    let still = |at_ms: u64| -> u64 {
        held.iter()
            .filter(|(_, ends)| ends.is_none_or(|ends| ends >= at_ms))
            .map(|(bytes, _)| *bytes)
            .fold(0, u64::saturating_add)
    };
    let unbounded = held
        .iter()
        .filter(|(_, ends)| ends.is_none())
        .map(|(bytes, _)| *bytes)
        .fold(0, u64::saturating_add);
    unbounded.saturating_add(need) <= budget
        && held
            .iter()
            .filter_map(|(_, ends)| *ends)
            .all(|ends| still(ends).saturating_add(ramp(ends)) <= budget)
}

/// A registered process; its entry is removed when this is dropped.
pub(super) struct Ticket {
    path: PathBuf,
    entry: Entry,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Ticket {
    /// Record the child, so others can read its current use without a cgroup.
    pub(super) fn child(&mut self, pid: u32) {
        self.entry.child = Some(pid);
        let _ = store(&self.path, &self.entry);
    }
}

/// The request of one process.
pub(super) struct Request<'a> {
    pub(super) directory: &'a Path,
    pub(super) prior_peak: u64,
    pub(super) prior_ms: u64,
    pub(super) headroom_percent: u64,
    pub(super) budget: u64,
    pub(super) leaf: Option<&'a Path>,
    pub(super) deadline: Instant,
}

fn store(path: &Path, entry: &Entry) -> std::io::Result<()> {
    super::replace(path, &serde_json::to_vec(entry)?)
}

fn alive(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

fn current(entry: &Entry) -> u64 {
    #[cfg(target_os = "linux")]
    if let Some(leaf) = &entry.leaf {
        return super::cgroup::current_of(Path::new(leaf)).unwrap_or(0);
    }
    entry.child.and_then(resident).unwrap_or(0)
}

/// Resident size of a process from `/proc` (Linux), in bytes.
#[cfg(not(target_os = "macos"))]
pub(super) fn resident(pid: u32) -> Option<u64> {
    status_field(pid, "VmRSS:")
}

/// Resident size of a process from its task information (macOS), in bytes.
#[cfg(target_os = "macos")]
pub(super) fn resident(pid: u32) -> Option<u64> {
    use libproc::libproc::{proc_pid::pidinfo, task_info::TaskInfo};
    pidinfo::<TaskInfo>(i32::try_from(pid).ok()?, 0)
        .ok()
        .map(|info| info.pti_resident_size)
}

/// Peak resident size of a process from `/proc` (Linux), in bytes.
#[cfg(not(target_os = "macos"))]
pub(super) fn peak_resident(pid: u32) -> Option<u64> {
    status_field(pid, "VmHWM:")
}

#[cfg(not(target_os = "macos"))]
fn status_field(pid: u32, field: &str) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let kib: u64 = text
        .lines()
        .find_map(|line| line.strip_prefix(field))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()?;
    kib.checked_mul(1024)
}

fn load(directory: &Path, own: &Path) -> Vec<Entry> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == own || path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Ok(record) = super::read_json::<Entry>(&path) else {
            continue;
        };
        if alive(record.pid) {
            found.push(record);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    found
}

/// Wait until the process may start. Returns its ticket and the wait, or
/// `None` with the wait when the deadline passed first.
///
/// # Errors
/// When the registry cannot be locked or written.
pub(super) fn admit(request: &Request<'_>) -> Result<(Option<Ticket>, Duration), String> {
    let started = Instant::now();
    let directory = request.directory.join(DIRECTORY);
    let pid = std::process::id();
    let path = directory.join(format!("{pid}.json"));
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(".lock"))
        .map_err(|error| format!("admission lock: {error}"))?;
    let admit_bytes = request.prior_peak.saturating_mul(request.headroom_percent) / 100;
    let mut ticket = Ticket {
        path,
        entry: Entry {
            pid,
            reserve: request.prior_peak,
            admit: admit_bytes,
            prior_ms: request.prior_ms,
            running: false,
            since_ms: 0,
            leaf: request.leaf.and_then(Path::to_str).map(str::to_owned),
            child: None,
        },
    };
    loop {
        lock.lock()
            .map_err(|error| format!("admission lock: {error}"))?;
        let others = load(&directory, &ticket.path);
        let running: Vec<&Entry> = others.iter().filter(|entry| entry.running).collect();
        let now = super::unix_ms();
        let held: Vec<(u64, Option<u64>)> = running
            .iter()
            .map(|entry| {
                let ends = (entry.prior_ms > 0 && entry.since_ms > 0)
                    .then(|| {
                        let elapsed = now.saturating_sub(entry.since_ms);
                        (entry.prior_ms.saturating_mul(OVERRUN_PERCENT) / 100).checked_sub(elapsed)
                    })
                    .flatten();
                (entry.reserve.max(current(entry)), ends)
            })
            .collect();
        let fit = |need: u64, duration: u64| fits(&held, need, duration, request.budget);
        let ahead = others.iter().any(|entry| {
            !entry.running
                && (entry.prior_ms, std::cmp::Reverse(entry.pid))
                    > (request.prior_ms, std::cmp::Reverse(pid))
                && fit(entry.admit, entry.prior_ms)
        });
        let go = fit(admit_bytes, request.prior_ms) && !ahead;
        ticket.entry.running = go;
        if go {
            ticket.entry.since_ms = now;
        }
        let stored = store(&ticket.path, &ticket.entry);
        let _ = lock.unlock();
        stored.map_err(|error| format!("admission registry: {error}"))?;
        if go {
            return Ok((Some(ticket), started.elapsed()));
        }
        if Instant::now() >= request.deadline {
            return Ok((None, started.elapsed()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let root =
            std::env::temp_dir().join(format!("sail-kani-admit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(DIRECTORY))?;
        Ok(root)
    }

    fn request(directory: &Path, peak: u64, wait: Duration) -> Request<'_> {
        Request {
            directory,
            prior_peak: peak,
            prior_ms: 1000,
            headroom_percent: 115,
            budget: 10 << 30,
            leaf: None,
            deadline: Instant::now() + wait,
        }
    }

    #[test]
    fn admits_when_it_fits_and_waits_for_reserved_memory() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = registry("fits")?;
        // Another live process (the test's parent) reserves 8 GiB.
        let parent =
            rustix::process::getppid().map_or(1, |pid| pid.as_raw_nonzero().get().cast_unsigned());
        let other = Entry {
            pid: parent,
            reserve: 8 << 30,
            admit: 0,
            prior_ms: 0,
            running: true,
            since_ms: 0,
            leaf: None,
            child: None,
        };
        store(&root.join(DIRECTORY).join(format!("{parent}.json")), &other)?;
        let (ticket, _) = admit(&request(&root, 1 << 30, Duration::ZERO))?;
        assert!(ticket.is_some(), "1 GiB with headroom fits beside 8 GiB");
        drop(ticket);
        let (ticket, waited) = admit(&request(&root, 2 << 30, Duration::from_millis(250)))?;
        assert!(ticket.is_none(), "2.3 GiB does not fit beside 8 GiB");
        assert!(waited >= Duration::from_millis(250));
        assert!(
            !root
                .join(DIRECTORY)
                .join(format!("{}.json", std::process::id()))
                .exists()
        );
        // A dead process's entry is dropped.
        let dead = Entry {
            pid: 0x3fff_fff0,
            ..other
        };
        std::fs::remove_file(root.join(DIRECTORY).join(format!("{parent}.json")))?;
        store(&root.join(DIRECTORY).join("dead.json"), &dead)?;
        let (ticket, _) = admit(&request(&root, 9 << 30, Duration::ZERO))?;
        assert!(ticket.is_some(), "alone, a process is always admitted");
        assert!(!root.join(DIRECTORY).join("dead.json").exists());
        drop(ticket);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn a_long_process_starts_while_short_ones_finish() {
        const G: u64 = 1 << 30;
        // 27 GiB held by processes ending within 45 s, in a 32 GiB budget.
        let short = [
            (9 * G, Some(45_000)),
            (10 * G, Some(30_000)),
            (8 * G, Some(15_000)),
        ];
        // 20 GiB over 228 s reaches about 8 GiB by 45 s: it fits.
        assert!(fits(&short, 20 * G, 228_000, 32 * G));
        // The same need with no prior time is needed at once: it waits.
        assert!(!fits(&short, 20 * G, 0, 32 * G));
        // A process overrunning its prior time is held until it ends.
        let overrun = [(14 * G, None), (8 * G, Some(15_000))];
        assert!(!fits(&overrun, 20 * G, 228_000, 32 * G));
        assert!(fits(&overrun, 18 * G, 228_000, 32 * G));
        // Each process alone always fits.
        assert!(fits(&[], 64 * G, 0, 32 * G));
    }
}
