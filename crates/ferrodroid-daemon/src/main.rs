mod access;
mod admission;
mod binderfs;
mod cgroups;
mod container;
mod net;
mod overlayfs;
mod overload;
mod props;
mod recovery;
mod server;
mod socket;
mod validate;

use anyhow::Result;
use clap::Parser;
use ferrodroid_core::FerroPaths;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use tracing::{Metadata, info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Debug, Parser)]
#[command(
    name = "ferrodroidd",
    about = "Privileged Linux container daemon for FerroDroid"
)]
struct Args {
    /// Override data root directory (images, overlays, instance deltas).
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Override runtime directory (mount points, daemon.sock).
    #[arg(long)]
    runtime_dir: Option<PathBuf>,

    /// Explicit Unix socket path (defaults to <runtime_dir>/daemon.sock). Its directory must
    /// only be writable by root (or by the daemon's own user when running unprivileged).
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Accept the listening Unix socket on stdin from systemd (StandardInput=socket).
    #[arg(long, requires = "allow_user")]
    systemd_socket: bool,

    /// Desktop user (name or UID) that may control the daemon besides root. For root-owned
    /// service configuration. Without it, the user who ran pkexec or sudo is allowed; when
    /// neither applies, only root.
    #[arg(long, value_name = "USER|UID")]
    allow_user: Option<String>,
}

#[tokio::main]
async fn main() -> ExitCode {
    log_subscriber(
        io::stdout,
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
    )
    .init();

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            // `eprintln!` would panic if stderr is gone as well.
            let _ = writeln!(io::stderr(), "Error: {err:?}");
            exit_code_for(&err)
        }
    }
}

/// Builds the daemon's log subscriber. Log output may disappear at any time: the launcher
/// that spawned the daemon exits, journald restarts or a terminal closes. Writes then fail
/// with `EPIPE`, and tracing's own error report would panic once stderr is gone too, in the
/// middle of a start or stop. Every write therefore goes through [`LossyWriter`] and
/// internal error reports are off: a lost log line is dropped, never propagated.
pub(crate) fn log_subscriber<M>(
    make_writer: M,
    filter: EnvFilter,
) -> impl tracing::Subscriber + Send + Sync + 'static
where
    M: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(Lossy(make_writer))
        .log_internal_errors(false)
        .finish()
}

/// Makes writers whose failures are ignored.
struct Lossy<M>(M);

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for Lossy<M> {
    type Writer = LossyWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        LossyWriter(self.0.make_writer())
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Self::Writer {
        LossyWriter(self.0.make_writer_for(meta))
    }
}

/// A writer that reports every write as complete, whether or not the output still exists.
pub(crate) struct LossyWriter<W>(W);

impl<W: Write> Write for LossyWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = self.0.write_all(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = self.0.flush();
        Ok(())
    }
}

/// A competing start exits with a dedicated status so systemd does not restart it.
fn exit_code_for(err: &anyhow::Error) -> ExitCode {
    if err.downcast_ref::<socket::AlreadyRunning>().is_some() {
        ExitCode::from(socket::EXIT_ALREADY_RUNNING)
    } else {
        ExitCode::FAILURE
    }
}

async fn run() -> Result<()> {
    let args = Args::parse();
    let euid = nix::unistd::geteuid().as_raw();
    let explicit_uid = args
        .allow_user
        .as_deref()
        .map(access::resolve_user_arg)
        .transpose()?;
    let pkexec_uid = std::env::var_os("PKEXEC_UID");
    let sudo_uid = std::env::var_os("SUDO_UID");
    let policy = access::resolve_policy(access::AccessInputs {
        euid,
        explicit_uid,
        pkexec_uid: pkexec_uid.as_deref(),
        sudo_uid: sudo_uid.as_deref(),
    })?;
    let default_paths = FerroPaths::discover();
    let paths = FerroPaths::from_root(
        args.data_dir.unwrap_or(default_paths.data_root),
        args.runtime_dir.unwrap_or(default_paths.runtime_dir),
    );
    // With socket activation, the installer creates the data directories as the
    // desktop user. Don't populate a missing or unmounted home as root.
    if !args.systemd_socket {
        paths.ensure_base_dirs()?;
    }

    let socket = args.socket.unwrap_or_else(|| paths.daemon_socket());

    if euid != 0 {
        warn!(
            "ferrodroidd is running unprivileged — Ping/Doctor will work, but starting containers requires root/CAP_SYS_ADMIN"
        );
    }

    info!(
        data_root = %paths.data_root.display(),
        runtime_dir = %paths.runtime_dir.display(),
        socket = %socket.display(),
        client_uid = policy.client_uid(),
        access_source = %policy.source(),
        "starting ferrodroidd"
    );
    if euid == 0 && policy.client_uid() == 0 {
        warn!(
            "no desktop user configured (--allow-user, pkexec or sudo); only root can use the daemon socket"
        );
    }

    let bound = if args.systemd_socket {
        socket::from_systemd(&socket, euid, policy.client_uid())?
    } else {
        socket::bind_daemon_socket(&socket, euid, policy.client_uid())?
    };
    server::run_rpc_server(bound, paths, policy).await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::socket::tests::TestDir;
    use std::sync::Arc;

    /// A pipe whose read end is closed, like stdout after the launcher or journald went away.
    pub(crate) fn closed_log_pipe() -> Arc<std::fs::File> {
        let (read_end, write_end) = nix::unistd::pipe().unwrap();
        drop(read_end);
        let sink = std::fs::File::from(write_end);
        let err = (&sink).write(b"probe").unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::BrokenPipe,
            "fixture must be closed"
        );
        Arc::new(sink)
    }

    const CLOSED_STREAMS_CHILD: &str = "FERRODROID_TEST_CLOSED_STREAMS";

    /// Runs itself again in a child process whose stdout and stderr have lost their reader,
    /// as when the launcher that spawned the daemon exits. Logging must neither fail nor
    /// panic there.
    #[test]
    fn logging_survives_closed_stdout_and_stderr() {
        if std::env::var_os(CLOSED_STREAMS_CHILD).is_some() {
            let (read_end, write_end) = nix::unistd::pipe().unwrap();
            drop(read_end);
            for fd in [1, 2] {
                nix::unistd::dup2(std::os::fd::AsRawFd::as_raw_fd(&write_end), fd).unwrap();
            }
            let subscriber = log_subscriber(io::stdout, EnvFilter::new("trace"));
            tracing::subscriber::with_default(subscriber, || {
                for attempt in 0..3 {
                    info!(attempt, "starting instance");
                    warn!(attempt, "rolling back");
                }
            });
            let _ = writeln!(io::stderr(), "Error: final report");
            // Exit before the test harness reports to the closed stdout.
            std::process::exit(0);
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::logging_survives_closed_stdout_and_stderr",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CLOSED_STREAMS_CHILD, "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "child logging failed: {status}");
    }

    #[test]
    fn closed_log_stream_is_ignored() {
        let sink = closed_log_pipe();
        let subscriber = log_subscriber(Arc::clone(&sink), EnvFilter::new("trace"));
        tracing::subscriber::with_default(subscriber, || {
            info!(instance = "g1", "written to a closed pipe");
            warn!(err = "x", "written again");
            tracing::error!("and once more");
        });

        let mut writer = LossyWriter(&*sink);
        assert_eq!(writer.write(b"lost line\n").unwrap(), 10);
        writer.flush().unwrap();
    }

    #[test]
    fn competing_start_maps_to_no_restart_exit_status() {
        let dir = TestDir::new("exit");
        let path = dir.0.join("d.sock");
        let euid = nix::unistd::geteuid().as_raw();
        let _first = socket::bind_daemon_socket(&path, euid, euid).unwrap();
        let err = socket::bind_daemon_socket(&path, euid, euid).unwrap_err();
        assert_eq!(
            exit_code_for(&err),
            ExitCode::from(socket::EXIT_ALREADY_RUNNING)
        );
        assert_eq!(
            exit_code_for(&anyhow::anyhow!("other failure")),
            ExitCode::FAILURE
        );
    }
}
