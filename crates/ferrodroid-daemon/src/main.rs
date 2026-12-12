mod access;
mod binderfs;
mod cgroups;
mod container;
mod net;
mod overlayfs;
mod props;
mod server;
mod socket;
mod validate;

use anyhow::Result;
use clap::Parser;
use ferrodroid_core::FerroPaths;
use std::path::PathBuf;
use std::process::ExitCode;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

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
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err:?}");
            exit_code_for(&err)
        }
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
mod tests {
    use super::*;
    use crate::socket::tests::TestDir;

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
