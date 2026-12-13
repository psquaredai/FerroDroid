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
    /// Guest RAM in bytes. `coverage.memory_source` says how it was measured.
    pub memory_current_bytes: u64,
    /// CPU time of the instance cgroup only. It misses guest processes outside that cgroup;
    /// see `coverage.cgroup_complete` and `coverage.guest_cpu_usec`.
    pub cpu_usage_usec: u64,
    pub pid: Option<u32>,
    pub current_fps: f32,
    /// How much of the guest the figures above, the resource limits and the freezer cover.
    /// Absent for guests that are not running and from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Box<ResourceCoverage>>,
    /// A daemon decision for this running generation. Older daemons omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protection: Option<Box<ProtectionStatus>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectionState {
    /// Monitoring cannot currently tell whether the guest is overloaded.
    Unavailable,
    Warning,
    Paused,
    PauseFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectionStatus {
    pub state: ProtectionState,
    /// A short, user-facing explanation of the observation and action taken.
    pub message: String,
}

/// Where `InstanceMetrics::memory_current_bytes` comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySource {
    /// Proportional set size summed over every process in the guest PID namespace.
    GuestPss,
    /// `memory.current` of the instance cgroup; misses guest processes outside it.
    InstanceCgroup,
    /// No figure could be read.
    #[default]
    Unavailable,
}

/// Coverage of a running guest by its instance cgroup. Android `init` may move processes
/// into cgroups of its own; CPU time, `cpu.max`, `memory.max` and the freezer act only on
/// processes inside the instance cgroup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceCoverage {
    /// Live processes found in the guest PID namespace by the status scan.
    pub guest_processes: u32,
    /// Guest processes inside the instance cgroup or one of its children.
    pub in_instance_cgroup: u32,
    /// Guest processes in cgroups outside the instance cgroup.
    pub outside_instance_cgroup: u32,
    /// Guest processes whose cgroup could not be read; their coverage is unknown.
    pub unreadable_processes: u32,
    /// The most common outside cgroups (at most three), for diagnosis.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outside_cgroups: Vec<String>,
    /// Every guest process is inside the instance cgroup, so `cpu_usage_usec`, the limits
    /// and the freezer cover the whole guest.
    pub cgroup_complete: bool,
    pub memory_source: MemorySource,
    /// `memory_current_bytes` includes every guest process.
    pub memory_complete: bool,
    /// CPU time of all live guest processes plus children they reaped, from `/proc`. Covers
    /// processes outside the instance cgroup; approximate, 10 ms resolution, and it can step
    /// back briefly when a process exits before its parent reaps it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_cpu_usec: Option<u64>,
    /// The instance cgroup is frozen, but guest processes outside it may keep running.
    pub partially_frozen: bool,
    /// Limits read back from the instance cgroup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits: Option<LimitReadback>,
    /// One sentence per gap, ready to show in CLI and UI. Empty when coverage is complete.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Resource limits as the kernel reports them for the instance cgroup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LimitReadback {
    /// `cpu.max` in percent of one core. `None`: unlimited, or unreadable (see `mismatches`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_quota_percent: Option<u32>,
    /// `memory.high` in MiB. `None`: unlimited, or unreadable (see `mismatches`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_high_mb: Option<u64>,
    /// `memory.max` in MiB. `None`: unlimited, or unreadable (see `mismatches`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_max_mb: Option<u64>,
    /// `pids.max`: the guest's task budget (threads count). `None`: unlimited, or
    /// unreadable (see `mismatches`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pids_max: Option<u64>,
    /// Live tasks in the entire guest cgroup, including threads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pids_current: Option<u64>,
    /// One sentence per limit that differs from the configuration or cannot be read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mismatches: Vec<String>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protection_is_optional_and_round_trips() {
        let metrics = InstanceMetrics {
            protection: Some(Box::new(ProtectionStatus {
                state: ProtectionState::PauseFailed,
                message: "Incomplete process coverage".into(),
            })),
            ..Default::default()
        };
        let json = serde_json::to_value(&metrics).unwrap();
        assert_eq!(json["protection"]["state"], "pause_failed");
        let decoded: InstanceMetrics = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.protection, metrics.protection);
    }

    #[test]
    fn metrics_without_coverage_keep_the_old_wire_format() {
        let old = r#"{"memory_current_bytes":5,"cpu_usage_usec":6,"pid":null,"current_fps":0.0}"#;
        let metrics: InstanceMetrics = serde_json::from_str(old).unwrap();
        assert!(metrics.coverage.is_none());
        assert_eq!(serde_json::to_string(&metrics).unwrap(), old);
    }

    #[test]
    fn coverage_round_trips_and_tolerates_missing_fields() {
        let coverage = ResourceCoverage {
            guest_processes: 3,
            in_instance_cgroup: 1,
            outside_instance_cgroup: 2,
            outside_cgroups: vec!["/uid_1000/pid_7".into()],
            memory_source: MemorySource::GuestPss,
            memory_complete: true,
            guest_cpu_usec: Some(10_000),
            limits: Some(LimitReadback {
                cpu_quota_percent: Some(200),
                ..LimitReadback::default()
            }),
            warnings: vec!["gap".into()],
            ..ResourceCoverage::default()
        };
        let text = serde_json::to_string(&coverage).unwrap();
        assert!(text.contains(r#""memory_source":"guest_pss""#), "{text}");
        assert_eq!(
            serde_json::from_str::<ResourceCoverage>(&text).unwrap(),
            coverage
        );
        let sparse: ResourceCoverage = serde_json::from_str(r#"{"guest_processes":4}"#).unwrap();
        assert_eq!(sparse.guest_processes, 4);
        assert_eq!(sparse.memory_source, MemorySource::Unavailable);
        assert!(!sparse.cgroup_complete);
    }
}
