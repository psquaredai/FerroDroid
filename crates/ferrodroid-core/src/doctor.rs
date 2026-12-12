use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticReport {
    pub kernel_release: String,
    pub total_ram_mb: u64,
    pub available_ram_mb: u64,
    pub cpu_threads: usize,
    pub checks: Vec<HostCheck>,
}

impl DiagnosticReport {
    pub fn collect() -> Self {
        let kernel_release = fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string());

        let (total_ram_mb, available_ram_mb) = parse_meminfo();
        let cpu_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        let filesystems = fs::read_to_string("/proc/filesystems").unwrap_or_default();
        let has_binderfs = filesystems
            .lines()
            .any(|l| l.split_whitespace().last() == Some("binder"));
        let has_overlayfs = filesystems
            .lines()
            .any(|l| l.split_whitespace().last() == Some("overlay"));

        let mut checks = Vec::new();

        checks.push(HostCheck {
            name: "Kernel BinderFS (Multi-Instance Android IPC)".to_string(),
            status: if has_binderfs { CheckStatus::Pass } else { CheckStatus::Fail },
            detail: if has_binderfs {
                "binder filesystem available in /proc/filesystems (supports isolated per-instance binderfs)".to_string()
            } else {
                "binder filesystem missing — enable CONFIG_ANDROID_BINDERFS or CONFIG_ANDROID_BINDER_IPC_RUST".to_string()
            },
        });

        checks.push(HostCheck {
            name: "Kernel OverlayFS (Shared Base Image)".to_string(),
            status: if has_overlayfs {
                CheckStatus::Pass
            } else {
                CheckStatus::Fail
            },
            detail: if has_overlayfs {
                "overlay filesystem available (zero-copy base image sharing enabled)".to_string()
            } else {
                "overlay module not loaded — run `modprobe overlay`".to_string()
            },
        });

        let cgroup_v2 = Path::new("/sys/fs/cgroup/cgroup.controllers").exists();
        checks.push(HostCheck {
            name: "cgroups v2 (RAM/CPU Limits & Instant Freeze)".to_string(),
            status: if cgroup_v2 {
                CheckStatus::Pass
            } else {
                CheckStatus::Warn
            },
            detail: if cgroup_v2 {
                "Unified cgroups v2 hierarchy detected at /sys/fs/cgroup".to_string()
            } else {
                "cgroups v2 not mounted at /sys/fs/cgroup — resource limits & freeze unavailable"
                    .to_string()
            },
        });

        let has_render_node = Path::new("/dev/dri/renderD128").exists();
        checks.push(HostCheck {
            name: "GPU Render Node (Zero-Copy DMA-BUF)".to_string(),
            status: if has_render_node {
                CheckStatus::Pass
            } else {
                CheckStatus::Fail
            },
            detail: if has_render_node {
                "/dev/dri/renderD128 accessible for hardware Vulkan/GLES rendering".to_string()
            } else {
                "/dev/dri/renderD128 missing — hardware GPU acceleration unavailable".to_string()
            },
        });

        let has_psi = Path::new("/proc/pressure/memory").exists();
        checks.push(HostCheck {
            name: "Kernel PSI (Android lmkd Memory Pressure)".to_string(),
            status: if has_psi {
                CheckStatus::Pass
            } else {
                CheckStatus::Warn
            },
            detail: if has_psi {
                "/proc/pressure/memory present".to_string()
            } else {
                "PSI disabled — Android lmkd will fall back to basic pressure metrics".to_string()
            },
        });

        let has_ksm = Path::new("/sys/kernel/mm/ksm/run").exists();
        let ksm_active = fs::read_to_string("/sys/kernel/mm/ksm/run")
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        checks.push(HostCheck {
            name: "KSM (Kernel Samepage Merging)".to_string(),
            status: if has_ksm { CheckStatus::Pass } else { CheckStatus::Warn },
            detail: if ksm_active {
                "KSM available and active (automatic RAM deduplication across instances)".to_string()
            } else if has_ksm {
                "KSM available in kernel (currently idle; daemon can enable for multi-instance RAM savings)".to_string()
            } else {
                "KSM not compiled in kernel (optional optimization)".to_string()
            },
        });

        let has_kvm = Path::new("/dev/kvm").exists();
        checks.push(HostCheck {
            name: "KVM Hardware Virtualization (Future VM Backend)".to_string(),
            status: if has_kvm {
                CheckStatus::Pass
            } else {
                CheckStatus::Warn
            },
            detail: if has_kvm {
                "/dev/kvm available for optional future crosvm/MicroVM backend".to_string()
            } else {
                "/dev/kvm unavailable (not required for Linux Container backend)".to_string()
            },
        });

        let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
        checks.push(HostCheck {
            name: "Host Wayland Session".to_string(),
            status: if wayland_display.is_some() {
                CheckStatus::Pass
            } else {
                CheckStatus::Warn
            },
            detail: match wayland_display {
                Some(disp) => format!("WAYLAND_DISPLAY={disp}"),
                None => "WAYLAND_DISPLAY not set (running headless or under X11)".to_string(),
            },
        });

        Self {
            kernel_release,
            total_ram_mb,
            available_ram_mb,
            cpu_threads,
            checks,
        }
    }

    pub fn is_ready_for_containers(&self) -> bool {
        !self.checks.iter().any(|c| c.status == CheckStatus::Fail)
    }
}

fn parse_meminfo() -> (u64, u64) {
    let content = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let mut total_kb = 0u64;
    let mut avail_kb = 0u64;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        }
    }
    (total_kb / 1024, avail_kb / 1024)
}
