//! The delegated cgroup v2 scope around the driver (Linux).
//!
//! Sail starts the driver as `systemd-run --user --scope -p Delegate=yes
//! -p MemoryMax=<budget> -p MemorySwapMax=0 -p OOMPolicy=continue --
//! sail-kani-supervise launch <dir> -- <driver> ...`. The launcher moves
//! itself into the scope's `driver` leaf, enables the memory controller for
//! the scope's children, records the scope, and replaces itself with the
//! driver. `OOMPolicy=continue` keeps systemd from stopping the whole scope
//! when one CBMC process is killed for memory (S6: the default policy lost
//! every result). When the availability probe fails, Sail records why and
//! runs the driver directly with memory supervision unavailable. If an actual
//! scope fails after a successful probe, the launcher stops before the driver.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use super::Cgroup;
use super::cgroup::{DRIVER, enter, own};

/// Environment the user manager's client needs; removed before the driver.
const SESSION: [&str; 2] = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];

/// Make this process's fresh cgroup a delegated parent: move into its
/// `driver` leaf and enable the memory controller below it.
fn delegate() -> Result<PathBuf, String> {
    let root = own()?;
    let controllers = std::fs::read_to_string(root.join("cgroup.controllers"))
        .map_err(|error| format!("cgroup controllers: {error}"))?;
    if !controllers.split_whitespace().any(|name| name == "memory") {
        return Err("the memory controller is not delegated".into());
    }
    let driver = root.join(DRIVER);
    std::fs::create_dir(&driver).map_err(|error| format!("driver leaf: {error}"))?;
    enter(&driver, 0).map_err(|error| format!("entering the driver leaf: {error}"))?;
    std::fs::write(root.join("cgroup.subtree_control"), "+memory")
        .map_err(|error| format!("enabling memory below the scope: {error}"))?;
    let _ = std::fs::write(root.join("cgroup.subtree_control"), "+pids");
    if !driver.join("memory.max").exists() {
        return Err("memory controller inactive below the scope".into());
    }
    root.to_str()
        .map(PathBuf::from)
        .ok_or_else(|| "non-UTF-8 cgroup path".into())
}

/// `sail-kani-supervise probe`: exit 0 when delegation works here.
pub(super) fn probe() -> ExitCode {
    match delegate() {
        Ok(_) => {
            let _ = writeln!(std::io::stdout(), "delegated");
            ExitCode::SUCCESS
        }
        Err(reason) => {
            let _ = writeln!(std::io::stdout(), "{reason}");
            ExitCode::from(1)
        }
    }
}

/// `sail-kani-supervise launch <dir> -- <driver> <args>...`
pub(super) fn launch(args: &[OsString]) -> ExitCode {
    // `launch <dir> --seeds N -- <driver> ...` also starts the CBMC spawner.
    let (seeds, args) = match args {
        [directory, flag, count, rest @ ..] if flag == "--seeds" => {
            let mut kept = vec![directory.clone()];
            kept.extend_from_slice(rest);
            (Some(count.clone()), kept)
        }
        _ => (None, args.to_vec()),
    };
    let args = args.as_slice();
    let (Some(directory), Some(separator), Some(driver)) = (args.first(), args.get(1), args.get(2))
    else {
        let _ = writeln!(
            std::io::stderr(),
            "error[SAIL6344]: launch <dir> -- <driver> ..."
        );
        return ExitCode::from(2);
    };
    if separator != "--" {
        let _ = writeln!(
            std::io::stderr(),
            "error[SAIL6344]: launch <dir> -- <driver> ..."
        );
        return ExitCode::from(2);
    }
    let directory = Path::new(directory);
    let delegated = delegate().and_then(|root| {
        let state = Cgroup::Delegated {
            root: root.to_string_lossy().into_owned(),
        };
        super::write_cgroup(directory, &state).map_err(|error| error.to_string())
    });
    if let Err(reason) = delegated {
        let _ = writeln!(
            std::io::stderr(),
            "error[SAIL6341]: Kani integrity supervision setup: {reason}"
        );
        return ExitCode::from(2);
    }
    if let Some(seeds) = seeds {
        spawner(directory, &seeds);
    }
    let mut command = Command::new(driver);
    command.args(&args[3..]);
    for name in SESSION {
        command.env_remove(name);
    }
    let error = command.exec();
    let _ = writeln!(
        std::io::stderr(),
        "error[SAIL6344]: cannot start the Kani driver: {error}"
    );
    ExitCode::from(127)
}

/// Start the CBMC spawner ([`super::zygote`]) in the driver's leaf. It
/// becomes the driver's child once this process replaces itself. Any failure
/// leaves every `cbmc` stand-in on the path without a spawner.
fn spawner(directory: &Path, seeds: &OsString) {
    let Ok(supervisor) = std::env::current_exe() else {
        return;
    };
    let _ = Command::new(supervisor)
        .arg("spawner")
        .arg(directory)
        .arg(seeds)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// `systemd-run`, when installed in a root-owned system directory.
fn systemd_run() -> Option<PathBuf> {
    ["/usr/bin/systemd-run", "/bin/systemd-run"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| {
            std::fs::metadata(path).is_ok_and(|metadata| {
                metadata.is_file() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0
            })
        })
}

fn session_environment() -> Vec<(String, OsString)> {
    SESSION
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name.to_owned(), value)))
        .collect()
}

fn scope(systemd_run: &Path, budget: Option<u64>) -> Command {
    let mut command = Command::new(systemd_run);
    command.args([
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "-p",
        "Delegate=yes",
        "-p",
        &format!(
            "MemoryMax={}",
            budget.map_or_else(|| "infinity".to_owned(), |budget| budget.to_string())
        ),
        "-p",
        "MemorySwapMax=0",
        "-p",
        "OOMPolicy=continue",
        "--",
    ]);
    command
}

/// Whether a delegated user scope with the memory controller can be made
/// here. Takes about a tenth of a second.
///
/// # Errors
/// Why delegation is unavailable.
pub fn available(supervisor: &Path) -> Result<(), String> {
    let systemd_run = systemd_run().ok_or("systemd-run is not installed")?;
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        return Err("no user session (XDG_RUNTIME_DIR is not set)".into());
    }
    let mut command = scope(&systemd_run, None);
    command
        .arg(supervisor)
        .arg("probe")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(session_environment())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("systemd-run: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let exited = super::Exited::open(child.id());
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                exited.wait(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the delegation probe did not finish".into());
            }
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("systemd-run: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
    Err(format!(
        "no delegated user scope: {} {}",
        text(&output.stdout),
        text(&output.stderr)
    )
    .trim()
    .to_owned())
}

/// The command that runs `driver` inside a delegated scope capped at `budget`.
/// The caller adds the driver's arguments and environment; the session
/// variables the user manager needs are added here and removed again before
/// the driver starts.
///
/// # Errors
/// When `systemd-run` is not installed.
pub fn command(
    supervisor: &Path,
    directory: &Path,
    driver: &Path,
    budget: u64,
    seeds: usize,
) -> Result<Command, String> {
    let systemd_run = systemd_run().ok_or("systemd-run is not installed")?;
    let mut command = scope(&systemd_run, Some(budget));
    command.arg(supervisor).arg("launch").arg(directory);
    if seeds > 0 {
        command.arg("--seeds").arg(seeds.to_string());
    }
    command.arg("--").arg(driver);
    Ok(command)
}

/// Add the session variables `systemd-run --user` needs.
pub fn session(command: &mut Command) {
    command.envs(session_environment());
}

/// After the driver: kill whatever is still in the run's scope and remove
/// the empty leaves. Returns the number of processes that were left.
#[must_use]
pub fn clean(directory: &Path) -> Option<u64> {
    // The spawner and its unclaimed seeds are Sail's, not the run's: they
    // go first, so only processes the tools left are counted.
    super::zygote::stop(directory);
    let Some(Cgroup::Delegated { root }) = super::read_cgroup(directory) else {
        return None;
    };
    let root = Path::new(&root);
    let mut left = 0_u64;
    // systemd removes a scope once its last process has exited, so a scope
    // that is gone held nothing.
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(0),
        Err(_) => return None,
    };
    let leaves: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    for leaf in &leaves {
        if let Ok(text) = std::fs::read_to_string(leaf.join("cgroup.procs")) {
            left += text.lines().filter(|line| !line.trim().is_empty()).count() as u64;
        }
    }
    if left > 0 {
        let _ = std::fs::write(root.join("cgroup.kill"), "1");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && leaves.iter().any(|leaf| {
                std::fs::read_to_string(leaf.join("cgroup.procs"))
                    .is_ok_and(|text| !text.trim().is_empty())
            })
        {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    for leaf in &leaves {
        if leaf.file_name().is_some_and(|name| name != DRIVER) {
            let _ = std::fs::remove_dir(leaf);
        }
    }
    Some(left)
}
