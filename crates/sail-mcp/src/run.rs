//! Running `sail` subcommands for a tool call, cancellably.
//!
//! The child runs in its own process group (on Unix), so cancelling a call
//! (`notifications/cancelled`) kills `sail verify`, `cargo verus`, Verus, the
//! shims and their solvers together, as `sail watch` does. Cancelling is
//! always safe: a killed shim stores only complete replies. Kani receives
//! SIGINT at its CLI leader to stop its supervised processes and release its
//! execution scope.
//!
//! A Kani run is also tied to the server's lifetime. Its stdin is a pipe whose
//! only write end the server holds and never writes, and
//! [`KANI_STOP_ON_STDIN_EOF`] asks the CLI to cancel, as SIGINT does, when that
//! pipe ends. If the server exits or is killed, the kernel closes the write
//! end and the run stops instead of holding its target lock for up to
//! `timeout_ms`.

use std::io::Read as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
))]
/// The environment setting that makes `sail verify --backend kani` cancel
/// itself when its stdin ends (the server's lifeline; see the module docs).
pub const KANI_STOP_ON_STDIN_EOF: &str = "SAIL_KANI_STOP_ON_STDIN_EOF";

/// How much of the child's stderr a result keeps.
const STDERR_TAIL: usize = 8 * 1024;

/// A cancellation handle for one tool call.
#[derive(Debug, Default)]
pub struct Cancel {
    cancelled: AtomicBool,
    /// The running child's cancellation target, while it runs.
    running: Mutex<Option<Running>>,
    /// A direct job-service read's connection, while it runs.
    stream: Mutex<Option<std::os::unix::net::UnixStream>>,
}

impl Cancel {
    /// Cancels the call: signals the running child, if any,
    /// and makes any later [`run`] return immediately.
    pub fn cancel(&self) {
        if self.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(running) = self.running.lock()
            && let Some(running) = *running
        {
            running.stop();
        }
        if let Ok(stream) = self.stream.lock()
            && let Some(stream) = stream.as_ref()
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Makes `stream` part of this call: cancelling shuts it down, which ends
    /// a blocked read at once. A call already cancelled shuts it down now.
    pub(crate) fn attach(&self, stream: std::os::unix::net::UnixStream) {
        if let Ok(mut slot) = self.stream.lock() {
            if self.is_cancelled() {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            *slot = Some(stream);
        }
    }

    /// Releases the stream attached by [`Cancel::attach`].
    pub(crate) fn detach(&self) {
        if let Ok(mut slot) = self.stream.lock() {
            *slot = None;
        }
    }

    /// Whether the call was cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Verus uses process-group cancellation. Kani supervises its own cgroup and
/// receives SIGINT at its CLI leader so it can stop and reap the scope itself.
#[derive(Clone, Copy, Debug)]
enum Running {
    Group(u32),
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    Supervised(u32),
}

impl Running {
    fn stop(self) {
        let (signal, target) = match self {
            Self::Group(pid) => ("KILL", format!("-{pid}")),
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_os = "macos", target_arch = "aarch64")
            ))]
            Self::Supervised(pid) => ("INT", pid.to_string()),
        };
        let _ = Command::new("kill")
            .args(["-s", signal, "--", &target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// What a child did.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// Its exit code (`None` if killed by a signal).
    pub exit_code: Option<i32>,
    /// Everything it wrote on stdout.
    pub stdout: Vec<u8>,
    /// The last [`STDERR_TAIL`] bytes it wrote on stderr.
    pub stderr_tail: String,
    /// How long it ran.
    pub duration: Duration,
}

/// Runs `program args…` in `dir` with stdin closed, collecting its output.
/// The child never inherits the server's stdout, which carries the MCP
/// stream.
pub fn run(
    program: &Path,
    args: &[String],
    dir: &Path,
    cancel: &Cancel,
) -> std::io::Result<Outcome> {
    run_with_environment(program, args, dir, cancel, &[])
}

/// Runs a child with explicit extra environment settings.
///
/// # Errors
/// Returns startup, I/O, or cancellation errors.
pub fn run_with_environment(
    program: &Path,
    args: &[String],
    dir: &Path,
    cancel: &Cancel,
    environment: &[(&str, &str)],
) -> std::io::Result<Outcome> {
    run_child(
        program,
        args,
        dir,
        cancel,
        environment,
        Running::Group,
        false,
    )
}

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
))]
pub(super) fn run_kani(
    program: &Path,
    args: &[String],
    dir: &Path,
    cancel: &Cancel,
) -> std::io::Result<Outcome> {
    run_child(
        program,
        args,
        dir,
        cancel,
        &[(KANI_STOP_ON_STDIN_EOF, "1")],
        Running::Supervised,
        true,
    )
}

fn run_child(
    program: &Path,
    args: &[String],
    dir: &Path,
    cancel: &Cancel,
    environment: &[(&str, &str)],
    cancellation_target: impl FnOnce(u32) -> Running,
    lifeline: bool,
) -> std::io::Result<Outcome> {
    if cancel.is_cancelled() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "cancelled",
        ));
    }
    let start = Instant::now();
    let mut cmd = Command::new(program);
    cmd.args(args)
        .envs(environment.iter().copied())
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if lifeline {
        cmd.stdin(Stdio::piped());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    // Held, never written, until the child is reaped or this process ends.
    let _lifeline = child.stdin.take();
    if let Ok(mut slot) = cancel.running.lock() {
        let running = cancellation_target(child.id());
        if cancel.is_cancelled() {
            // Cancellation raced spawn before it could see our child.
            running.stop();
        } else {
            *slot = Some(running);
        }
    }
    let stdout = child.stdout.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });
    let stderr = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });
    // Poll, holding the lock across reaping, so a cancel never signals a
    // process group whose leader has been reaped (its id could be reused).
    let status = loop {
        let mut slot = cancel
            .running
            .lock()
            .map_err(|_| std::io::Error::other("cancel lock poisoned"))?;
        if let Some(status) = child.try_wait()? {
            *slot = None;
            break status;
        }
        drop(slot);
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = stdout.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
    let tail_from = stderr.len().saturating_sub(STDERR_TAIL);
    Ok(Outcome {
        exit_code: status.code(),
        stdout,
        stderr_tail: String::from_utf8_lossy(stderr.get(tail_from..).unwrap_or_default())
            .into_owned(),
        duration: start.elapsed(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn collects_output_and_exit_code() {
        let cancel = Cancel::default();
        let out = run(
            Path::new("/bin/sh"),
            &["-c".to_owned(), "echo out; echo err >&2; exit 3".to_owned()],
            Path::new("/"),
            &cancel,
        );
        let Ok(out) = out else {
            unreachable!("cannot run sh")
        };
        assert_eq!(out.exit_code, Some(3));
        assert_eq!(out.stdout, b"out\n");
        assert_eq!(out.stderr_tail, "err\n");
    }

    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    #[test]
    fn kani_cancel_allows_the_cli_to_finish_cleanup() -> std::io::Result<()> {
        let marker = std::env::temp_dir().join(format!("sail-kani-cancel-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let cancel = Arc::new(Cancel::default());
        let child_cancel = Arc::clone(&cancel);
        let args = [
            "-c".to_owned(),
            "trap 'echo cleaned; exit 17' INT; touch \"$1\"; n=0; \
             while [ \"$n\" -lt 100 ]; do sleep .02; n=$((n + 1)); done"
                .to_owned(),
            "sail-kani-cancel".to_owned(),
            marker.to_string_lossy().into_owned(),
        ];
        let handle = std::thread::spawn(move || {
            run_kani(Path::new("/bin/sh"), &args, Path::new("/"), &child_cancel)
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        let out = handle
            .join()
            .map_err(|_| std::io::Error::other("child runner panicked"))??;
        let _ = std::fs::remove_file(&marker);
        assert_eq!(out.exit_code, Some(17));
        assert_eq!(out.stdout, b"cleaned\n");
        Ok(())
    }

    /// Where the lifeline helper's stand-in CLI records what it saw.
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    const LIFELINE_DIR: &str = "SAIL_TEST_KANI_LIFELINE_DIR";

    /// Plays the MCP server for [`a_killed_server_ends_its_kani_run`]: starts
    /// a Kani run that waits for its stdin to end, and blocks until killed.
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    #[test]
    #[ignore = "helper process for a_killed_server_ends_its_kani_run"]
    fn kani_lifeline_helper() -> std::io::Result<()> {
        let Some(dir) = std::env::var_os(LIFELINE_DIR) else {
            return Ok(());
        };
        let dir = std::path::PathBuf::from(dir);
        let script = format!(
            "[ \"${KANI_STOP_ON_STDIN_EOF}\" = 1 ] || exit 9; touch \"{started}\"; \
             cat >/dev/null; touch \"{ended}\"",
            started = dir.join("started").display(),
            ended = dir.join("stdin-ended").display()
        );
        run_kani(
            Path::new("/bin/sh"),
            &["-c".to_owned(), script],
            Path::new("/"),
            &Cancel::default(),
        )
        .map(drop)
    }

    /// A Kani run started by a server that is then killed sees its stdin end,
    /// which the CLI treats as cancellation, so the run cannot outlive the
    /// server for up to `timeout_ms`.
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    #[test]
    fn a_killed_server_ends_its_kani_run() -> std::io::Result<()> {
        let dir = std::env::temp_dir().join(format!("sail-kani-lifeline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let (started, ended) = (dir.join("started"), dir.join("stdin-ended"));
        let mut server = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "run::tests::kani_lifeline_helper",
                "--ignored",
                "--nocapture",
            ])
            .env(LIFELINE_DIR, &dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while !started.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let was_started = started.exists();
        // While the server lives, the run's stdin stays open.
        std::thread::sleep(Duration::from_millis(300));
        let held = !ended.exists();
        server.kill()?;
        server.wait()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ended.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let released = ended.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            was_started,
            "the Kani run never started with its lifeline setting"
        );
        assert!(held, "the Kani run's stdin ended while the server lived");
        assert!(released, "the Kani run's stdin outlived the killed server");
        Ok(())
    }

    #[test]
    fn cancel_kills_the_process_group() {
        let cancel = Arc::new(Cancel::default());
        let c = Arc::clone(&cancel);
        let handle = std::thread::spawn(move || {
            run(
                Path::new("/bin/sh"),
                &["-c".to_owned(), "sleep 30 & sleep 30; echo done".to_owned()],
                Path::new("/"),
                &c,
            )
        });
        std::thread::sleep(Duration::from_millis(300));
        cancel.cancel();
        let out = handle.join().ok().and_then(Result::ok);
        let Some(out) = out else {
            unreachable!("run failed")
        };
        assert_eq!(out.exit_code, None);
        assert!(out.duration < Duration::from_secs(10));
        assert_eq!(out.stdout, b"");
        // A cancelled handle refuses to start anything else.
        assert!(run(Path::new("/bin/true"), &[], Path::new("/"), &cancel).is_err());
    }
}
