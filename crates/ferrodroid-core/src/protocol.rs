use serde::{Deserialize, Serialize};

use crate::backend::InstanceStatus;
use crate::config::InstanceConfig;
use crate::doctor::DiagnosticReport;

/// Stable prefix for a start refusal that also applies to the remaining batch.
/// Preserve the existing text-only Error response for older clients.
pub const LOW_HOST_MEMORY: &str = "Low host memory.";

/// Line-delimited JSON RPC requests sent from unprivileged `ferrodroid` / `ferrodroid-ui`
/// to privileged `ferrodroidd` over Unix domain socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum DaemonRequest {
    Ping,
    Doctor,
    ListInstances,
    StartInstance {
        config: InstanceConfig,
        /// Optional host-side nested Wayland socket path created by the unprivileged compositor.
        wayland_socket: Option<String>,
    },
    StopInstance {
        instance_id: String,
        force: bool,
    },
    FreezeInstance {
        instance_id: String,
    },
    ThawInstance {
        instance_id: String,
    },
    GetStatus {
        instance_id: String,
    },
    Exec {
        instance_id: String,
        args: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DaemonResponse {
    Pong {
        version: String,
        pid: u32,
        euid: u32,
    },
    Doctor {
        report: DiagnosticReport,
    },
    InstanceStatus {
        instance: InstanceStatus,
    },
    InstanceList {
        instances: Vec<InstanceStatus>,
    },
    ExecOutput {
        exit_code: i32,
        stdout: String,
        stderr: String,
    },
    Ok {
        message: String,
    },
    Error {
        message: String,
    },
}
