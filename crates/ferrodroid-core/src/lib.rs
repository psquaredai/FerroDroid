pub mod backend;
pub mod config;
pub mod doctor;
#[cfg(target_os = "linux")]
pub mod guard;
pub mod paths;
pub mod protocol;
#[cfg(target_os = "linux")]
pub mod storage;
pub mod validation;
#[cfg(unix)]
pub mod wayland;

pub use backend::{BackendKind, EmulatorBackend, InstanceMetrics, InstanceState, InstanceStatus};
pub use config::{
    DevicePreset, DeviceProfile, DisplayConfig, EcoModeConfig, InstanceConfig, LayoutMode,
    NetworkConfig, ResourceLimits,
};
pub use doctor::{CheckStatus, DiagnosticReport, HostCheck};
pub use paths::FerroPaths;
pub use protocol::{DaemonRequest, DaemonResponse};
