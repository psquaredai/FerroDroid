//! Host access used by network setup and cleanup.
//!
//! Every side effect of [`super`] goes through [`NetHost`], so the setup, rollback and cleanup
//! logic can run against a simulated host in unprivileged tests.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};

/// Result of a finished host command.
#[derive(Debug, Clone, Default)]
pub(super) struct CmdOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub(super) trait NetHost {
    /// Runs a short-lived program and captures its output. `Err` means it could not be started.
    fn run(&mut self, program: &str, args: &[&str]) -> io::Result<CmdOutput>;

    /// Runs a program that daemonizes itself and reports whether it exited successfully.
    /// Its output is not captured, so a daemon keeping the inherited descriptors cannot block.
    fn start_daemon(&mut self, program: &str, args: &[&str]) -> io::Result<bool>;

    fn read_file(&mut self, path: &str) -> io::Result<String>;

    fn write_file(&mut self, path: &str, contents: &str) -> io::Result<()>;

    /// Sends SIGTERM to `pid` only while its command line satisfies `expected`. Returns
    /// `Ok(false)` when the process is gone, has a different command line or its identity
    /// cannot be pinned. A recycled PID never receives the signal.
    fn terminate_verified(&mut self, pid: u32, expected: &dyn Fn(&str) -> bool)
    -> io::Result<bool>;
}

/// The real host.
pub(super) struct SystemHost;

impl NetHost for SystemHost {
    fn run(&mut self, program: &str, args: &[&str]) -> io::Result<CmdOutput> {
        let output = Command::new(program)
            .args(args)
            // Setup and cleanup distinguish missing links/rules from command failures.
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()?;
        Ok(CmdOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn start_daemon(&mut self, program: &str, args: &[&str]) -> io::Result<bool> {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .status()
            .map(|status| status.success())
    }

    fn read_file(&mut self, path: &str) -> io::Result<String> {
        std::fs::read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    fn write_file(&mut self, path: &str, contents: &str) -> io::Result<()> {
        std::fs::write(path, contents)
    }

    fn terminate_verified(
        &mut self,
        pid: u32,
        expected: &dyn Fn(&str) -> bool,
    ) -> io::Result<bool> {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return Ok(false);
        };
        if raw_pid <= 0 {
            return Ok(false);
        }
        // SAFETY: pidfd_open takes no pointers; the return value is checked below.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0) };
        if fd < 0 {
            let err = io::Error::last_os_error();
            // Without a pidfd the identity cannot be pinned, so nothing is signalled.
            return match err.raw_os_error() {
                Some(libc::ESRCH) | Some(libc::ENOSYS) => Ok(false),
                _ => Err(err),
            };
        }
        let fd = i32::try_from(fd).map_err(|_| io::Error::other("pidfd out of range"))?;
        // SAFETY: `fd` is a freshly opened descriptor owned by nobody else.
        let pidfd = unsafe { OwnedFd::from_raw_fd(fd) };

        // The pidfd refers to the process alive at open time. If it exits and the PID is
        // reused before this read, the signal below fails with ESRCH instead of hitting the
        // new process.
        let cmdline = match std::fs::read(format!("/proc/{pid}/cmdline")) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        if !expected(&cmdline) {
            return Ok(false);
        }
        // SAFETY: valid pidfd, null siginfo and zero flags as documented for pidfd_send_signal.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                libc::SIGTERM,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                return Ok(false);
            }
            return Err(err);
        }
        Ok(true)
    }
}
