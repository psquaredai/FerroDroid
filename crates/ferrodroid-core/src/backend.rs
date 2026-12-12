use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::config::InstanceConfig;

/// Supported virtualization / containerization backends.
/// Keeping this behind a clean trait allows adding a cross-platform crosvm/KVM/WHPX/HVF
/// backend later without touching the UI, keymapper, or multi-instance orchestrator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    /// Linux shared-kernel container (Namespaces + OverlayFS + multi-instance binderfs + DMA-BUF).
    LinuxContainer,
    /// Future cross-platform microVM backend (crosvm / rust-vmm + rutabaga_gfx).
    CrosvmMicroVm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    Stopped,
    Starting,
    Running,
    Frozen,
    Stopping,
    Failed,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstanceMetrics {
    pub memory_current_bytes: u64,
    pub cpu_usage_usec: u64,
    pub pid: Option<u32>,
    pub current_fps: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceStatus {
    pub id: String,
    pub name: String,
    pub backend: BackendKind,
    pub state: InstanceState,
    /// Present when a previous engine session left a guest this daemon cannot control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
    pub ip_address: String,
    pub adb_port: u16,
    pub wayland_socket: Option<String>,
    pub metrics: InstanceMetrics,
}

#[async_trait]
pub trait EmulatorBackend: Send + Sync {
    fn kind(&self) -> BackendKind;

    async fn start(
        &self,
        config: &InstanceConfig,
        wayland_socket: Option<&str>,
    ) -> anyhow::Result<InstanceStatus>;

    async fn stop(&self, instance_id: &str, force: bool) -> anyhow::Result<()>;

    async fn freeze(&self, instance_id: &str) -> anyhow::Result<()>;

    async fn thaw(&self, instance_id: &str) -> anyhow::Result<()>;

    async fn status(&self, instance_id: &str) -> anyhow::Result<InstanceStatus>;

    async fn list_statuses(&self) -> anyhow::Result<Vec<InstanceStatus>>;
}
