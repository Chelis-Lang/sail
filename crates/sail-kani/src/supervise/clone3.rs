//! MEASUREMENT PROTOTYPE, NOT FOR MERGE: start `cbmc` directly in its leaf
//! with `clone3(CLONE_INTO_CGROUP | CLONE_PIDFD)`.
//!
//! It exists only to measure the gain against the safe seed spawner
//! ([`super::zygote`]). The assurance case for any unsafe code Sail ships is
//! worked out separately. Every buffer is built before the clone; the child
//! makes only raw system calls (`dup2`, `rt_sigprocmask`, `rt_sigaction`,
//! `execve`, `write`, `exit_group`): no allocation, no locks. `ENOSYS`,
//! `EINVAL` or `EPERM` from `clone3` (an old kernel or an unusable cgroup)
//! return `Unsupported`, and the caller uses the migration path.
#![allow(
    unsafe_code,
    reason = "measurement prototype; see the module documentation"
)]
#![allow(
    clippy::similar_names,
    clippy::single_match_else,
    reason = "measurement prototype"
)]

use std::ffi::{CString, OsString};
use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

/// `clone3` refused the request in a way the migration path handles.
pub(super) enum Spawn {
    Started { pid: u32, pidfd: OwnedFd },
    Unsupported,
    Failed(std::io::Error),
}

#[repr(C)]
#[derive(Default)]
struct CloneArgs {
    flags: u64,
    pidfd: u64,
    child_tid: u64,
    parent_tid: u64,
    exit_signal: u64,
    stack: u64,
    stack_size: u64,
    tls: u64,
    set_tid: u64,
    set_tid_size: u64,
    cgroup: u64,
}

const CLONE_PIDFD: u64 = 0x1000;
const CLONE_INTO_CGROUP: u64 = 0x2_0000_0000;

fn cstring(bytes: &[u8]) -> std::io::Result<CString> {
    CString::new(bytes).map_err(std::io::Error::other)
}

/// Start `program` as `name` with `args` and this process's environment in
/// the cgroup `leaf`, with `stdout` and `stderr` as its standard output and
/// error and this process's standard input. The child's error pipe reports
/// an `execve` failure.
#[allow(clippy::too_many_lines, reason = "prototype")]
pub(super) fn spawn(
    program: &Path,
    name: &str,
    args: &[OsString],
    extra_env: &[(OsString, OsString)],
    leaf: &Path,
    stdout: BorrowedFd<'_>,
    stderr: BorrowedFd<'_>,
) -> Spawn {
    let prepared = (|| -> std::io::Result<_> {
        let path = cstring(program.as_os_str().as_bytes())?;
        let mut argv = vec![cstring(name.as_bytes())?];
        for arg in args {
            argv.push(cstring(arg.as_bytes())?);
        }
        let mut envp = Vec::new();
        for (key, value) in std::env::vars_os().chain(extra_env.iter().cloned()) {
            let mut entry = key.as_bytes().to_vec();
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            envp.push(cstring(&entry)?);
        }
        let cgroup = rustix::fs::open(
            leaf,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )?;
        let (error_read, error_write) = std::io::pipe()?;
        Ok((path, argv, envp, cgroup, error_read, error_write))
    })();
    let (path, argv, envp, cgroup, mut error_read, error_write) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return Spawn::Failed(error),
    };
    let mut argv_ptrs: Vec<*const libc::c_char> = argv.iter().map(|arg| arg.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let mut envp_ptrs: Vec<*const libc::c_char> = envp.iter().map(|entry| entry.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());
    let stdout_fd = stdout.as_raw_fd();
    let stderr_fd = stderr.as_raw_fd();
    let error_fd = error_write.as_raw_fd();
    let mut pidfd: libc::c_int = -1;
    let args = CloneArgs {
        flags: CLONE_PIDFD | CLONE_INTO_CGROUP,
        pidfd: std::ptr::addr_of_mut!(pidfd) as u64,
        exit_signal: libc::SIGCHLD as u64,
        cgroup: u64::try_from(cgroup.as_raw_fd()).unwrap_or(0),
        ..CloneArgs::default()
    };
    let empty: libc::sigset_t = unsafe { std::mem::zeroed() };
    let path_ptr = path.as_ptr();
    let argv_ptr = argv_ptrs.as_ptr();
    let envp_ptr = envp_ptrs.as_ptr();
    // SAFETY (prototype argument): without CLONE_VM the child has a private
    // copy of the address space and a single thread. Between the clone and
    // `execve` or `exit_group` it touches only the prebuilt buffers above
    // and makes raw system calls; it allocates nothing and takes no lock,
    // so a lock held by another parent thread at the clone cannot deadlock
    // it.
    let result = unsafe {
        libc::syscall(
            libc::SYS_clone3,
            std::ptr::addr_of!(args),
            std::mem::size_of::<CloneArgs>(),
        )
    };
    if result == 0 {
        unsafe {
            // Standard output and error, without close-on-exec (dup2 clears it;
            // a descriptor already in place keeps it, so it is cleared here).
            for (from, to) in [(stdout_fd, 1), (stderr_fd, 2)] {
                if from == to {
                    libc::syscall(libc::SYS_fcntl, to, libc::F_SETFD, 0);
                } else if libc::syscall(libc::SYS_dup2, from, to) < 0 {
                    child_fail(error_fd);
                }
            }
            // What std's spawn does: an empty signal mask and SIGPIPE back to
            // its default (Rust programs ignore it).
            libc::syscall(
                libc::SYS_rt_sigprocmask,
                libc::SIG_SETMASK,
                std::ptr::addr_of!(empty),
                std::ptr::null_mut::<libc::sigset_t>(),
                8_usize,
            );
            let default = KernelSigaction::default();
            libc::syscall(
                libc::SYS_rt_sigaction,
                libc::SIGPIPE,
                std::ptr::addr_of!(default),
                std::ptr::null_mut::<KernelSigaction>(),
                8_usize,
            );
            libc::syscall(libc::SYS_execve, path_ptr, argv_ptr, envp_ptr);
            child_fail(error_fd);
        }
    }
    drop(error_write);
    if result < 0 {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOSYS | libc::EINVAL | libc::EPERM | libc::EOPNOTSUPP) => {
                Spawn::Unsupported
            }
            _ => Spawn::Failed(error),
        };
    }
    // SAFETY: CLONE_PIDFD stored a new descriptor this process owns.
    let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
    let pid = u32::try_from(result).unwrap_or(0);
    let mut errno = [0_u8; 4];
    match std::io::Read::read(&mut error_read, &mut errno) {
        Ok(0) => Spawn::Started { pid, pidfd },
        _ => {
            let _ = rustix::process::waitid(
                rustix::process::WaitId::PidFd(pidfd.as_fd_borrowed()),
                rustix::process::WaitIdOptions::EXITED,
            );
            Spawn::Failed(std::io::Error::from_raw_os_error(i32::from_ne_bytes(errno)))
        }
    }
}

trait Borrow {
    fn as_fd_borrowed(&self) -> BorrowedFd<'_>;
}

impl Borrow for OwnedFd {
    fn as_fd_borrowed(&self) -> BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(self)
    }
}

/// The kernel's `struct sigaction` on x86-64 with a default handler.
#[repr(C)]
#[derive(Default)]
struct KernelSigaction {
    handler: usize,
    flags: u64,
    restorer: usize,
    mask: u64,
}

/// Report `errno` on the error pipe and exit, with raw system calls only.
unsafe fn child_fail(error_fd: libc::c_int) -> ! {
    let errno = unsafe { *libc::__errno_location() };
    let bytes = errno.to_ne_bytes();
    unsafe {
        libc::syscall(libc::SYS_write, error_fd, bytes.as_ptr(), bytes.len());
        libc::syscall(libc::SYS_exit_group, 127);
    }
    #[allow(clippy::empty_loop, reason = "exit_group does not return")]
    loop {}
}

/// The tool, started by [`spawn`]: this process's child, watched by pidfd.
pub(super) struct Cloned {
    pub(super) pid: u32,
    pub(super) pidfd: OwnedFd,
}

impl Cloned {
    pub(super) fn try_wait(&self) -> std::io::Result<Option<std::process::ExitStatus>> {
        use std::os::unix::process::ExitStatusExt as _;
        let status = rustix::process::waitid(
            rustix::process::WaitId::PidFd(self.pidfd.as_fd_borrowed()),
            rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOHANG,
        )?;
        Ok(status.and_then(|status| {
            if let Some(code) = status.exit_status() {
                Some(std::process::ExitStatus::from_raw((code & 0xff) << 8))
            } else {
                let signal = status.terminating_signal()?;
                let core = if status.dumped() { 0x80 } else { 0 };
                Some(std::process::ExitStatus::from_raw(signal | core))
            }
        }))
    }

    pub(super) fn kill(&self) {
        let _ = rustix::process::pidfd_send_signal(&self.pidfd, rustix::process::Signal::KILL);
    }
}
