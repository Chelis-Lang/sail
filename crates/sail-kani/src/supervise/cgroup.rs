//! cgroup v2 leaves below the run's delegated scope (Linux).
//!
//! The scope's own directory holds no process: the driver runs in its
//! `driver` leaf and each CBMC process in a leaf of its own, so memory limits,
//! events and peaks are per process and readable after the process exits.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The leaf the driver and the stand-ins themselves run in.
pub(super) const DRIVER: &str = "driver";

fn read(path: &Path) -> std::io::Result<String> {
    std::fs::read_to_string(path)
}

fn write(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, text)
}

/// This process's cgroup v2 directory.
pub(super) fn own() -> Result<PathBuf, String> {
    let text = read(Path::new("/proc/self/cgroup")).map_err(|error| error.to_string())?;
    let path = text
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or("no cgroup v2 membership")?;
    if !path.starts_with('/') || path.contains("..") {
        return Err("unsupported cgroup path".into());
    }
    Ok(Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/')))
}

/// Move `pid` (0 for this process) into `cgroup`.
pub(super) fn enter(cgroup: &Path, pid: u32) -> std::io::Result<()> {
    write(&cgroup.join("cgroup.procs"), &pid.to_string())
}

/// One CBMC process's leaf.
pub(super) struct Leaf {
    pub(super) path: PathBuf,
}

impl Leaf {
    /// Create a leaf with its memory limit, swap off and group OOM kill.
    pub(super) fn create(root: &Path, name: &str, memory_max: u64) -> Result<Self, String> {
        let path = root.join(name);
        std::fs::create_dir(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        let leaf = Self { path };
        let set = |file: &str, value: &str| {
            write(&leaf.path.join(file), value).map_err(|error| format!("{file}: {error}"))
        };
        set("memory.max", &memory_max.to_string())?;
        // Absent when swap accounting is off, in which case nothing can swap.
        if leaf.path.join("memory.swap.max").exists() {
            set("memory.swap.max", "0")?;
        }
        set("memory.oom.group", "1")?;
        Ok(leaf)
    }

    fn value(&self, file: &str) -> Option<u64> {
        read(&self.path.join(file)).ok()?.trim().parse().ok()
    }

    /// Peak memory use.
    pub(super) fn peak(&self) -> Option<u64> {
        self.value("memory.peak")
    }

    /// `oom` and `oom_kill` from `memory.events`.
    pub(super) fn events(&self) -> Option<(u64, u64)> {
        let text = read(&self.path.join("memory.events")).ok()?;
        let field = |name: &str| {
            text.lines().find_map(|line| {
                let (key, value) = line.split_once(' ')?;
                (key == name).then(|| value.trim().parse().ok()).flatten()
            })
        };
        Some((field("oom")?, field("oom_kill")?))
    }

    /// Processes in the leaf.
    pub(super) fn processes(&self) -> Option<u64> {
        let text = read(&self.path.join("cgroup.procs")).ok()?;
        Some(text.lines().filter(|line| !line.trim().is_empty()).count() as u64)
    }

    /// Kill every process in the leaf.
    pub(super) fn kill(&self) -> bool {
        write(&self.path.join("cgroup.kill"), "1").is_ok()
    }

    /// Kill and wait until the leaf is empty, up to `wait`.
    pub(super) fn drain(&self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        loop {
            if self.processes() == Some(0) {
                return true;
            }
            self.kill();
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Remove the empty leaf.
    pub(super) fn remove(&self) -> bool {
        std::fs::remove_dir(&self.path).is_ok()
    }
}

/// Read `memory.current` of a leaf path recorded by another stand-in.
pub(super) fn current_of(path: &Path) -> Option<u64> {
    read(&path.join("memory.current")).ok()?.trim().parse().ok()
}
