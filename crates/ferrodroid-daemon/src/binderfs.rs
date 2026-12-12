use anyhow::{Context, Result};
use nix::mount::{MsFlags, mount};
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

use crate::overlayfs::{detach_mount, remove_empty_mount_point};

const BINDERFS_MAX_NAME: usize = 255;

/// Matches Linux `<linux/android/binderfs.h>` `struct binderfs_device`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BinderfsDevice {
    pub name: [u8; BINDERFS_MAX_NAME + 1],
    pub major: u32,
    pub minor: u32,
}

// #define BINDER_CTL_ADD _IOWR('b', 1, struct binderfs_device)
nix::ioctl_readwrite!(binder_ctl_add, b'b', 1, BinderfsDevice);

/// Standard Android binder nodes needed inside every isolated container instance.
pub const ANDROID_BINDER_DEVICES: &[&str] = &["binder", "hwbinder", "vndbinder"];

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct BinderAllocation {
    pub mount_point: PathBuf,
    pub devices: Vec<(String, u32, u32)>,
}

/// Mounts a fresh private `binderfs` instance and allocates isolated `binder`, `hwbinder`,
/// and `vndbinder` character devices via `BINDER_CTL_ADD`.
/// Works seamlessly with Linux's Rust binder driver (`CONFIG_ANDROID_BINDER_IPC_RUST=y`).
///
/// On failure after the mount succeeded, the fresh binderfs instance is unmounted again so
/// the caller never has to track a half-initialized mount.
pub fn setup_instance_binderfs(mount_point: &Path) -> Result<BinderAllocation> {
    // Clean up any leftover mount from a previous aborted start. The caller guarantees that no
    // live container of this instance owns the mount point.
    detach_mount(mount_point).context("failed to clear leftover binderfs mount")?;
    std::fs::create_dir_all(mount_point).with_context(|| {
        format!(
            "failed to create binderfs mount point {}",
            mount_point.display()
        )
    })?;

    mount(
        Some("binder"),
        mount_point,
        Some("binder"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some("max=16"),
    )
    .with_context(|| format!("failed to mount binderfs at {}", mount_point.display()))?;

    match allocate_devices(mount_point) {
        Ok(devices) => Ok(BinderAllocation {
            mount_point: mount_point.to_path_buf(),
            devices,
        }),
        Err(err) => {
            if let Err(undo) = detach_mount(mount_point) {
                warn!(%undo, "could not roll back binderfs mount after allocation failure");
            }
            Err(err)
        }
    }
}

fn allocate_devices(mount_point: &Path) -> Result<Vec<(String, u32, u32)>> {
    let control_path = mount_point.join("binder-control");
    let control_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&control_path)
        .with_context(|| format!("failed to open {}", control_path.display()))?;

    let mut allocated = Vec::new();
    for &dev_name in ANDROID_BINDER_DEVICES {
        let node_path = mount_point.join(dev_name);
        let mut req = BinderfsDevice {
            name: [0u8; BINDERFS_MAX_NAME + 1],
            major: 0,
            minor: 0,
        };
        let bytes = dev_name.as_bytes();
        req.name[..bytes.len()].copy_from_slice(bytes);

        // SAFETY: `control_file` is an open binder-control fd and `req` matches the kernel ABI.
        // Kernels with `CONFIG_ANDROID_BINDER_DEVICES="binder,hwbinder,vndbinder"` (e.g. Rust binder)
        // auto-create the default nodes on mount, returning EEXIST here — which is completely fine.
        let ioctl_res = unsafe { binder_ctl_add(control_file.as_raw_fd(), &mut req) };
        match ioctl_res {
            Ok(_) => {}
            Err(nix::errno::Errno::EEXIST) if node_path.exists() => {
                info!(
                    device = dev_name,
                    path = %node_path.display(),
                    "binderfs node already pre-created by kernel"
                );
            }
            Err(err) => {
                return Err(err).with_context(|| format!("BINDER_CTL_ADD failed for `{dev_name}`"));
            }
        }

        // Make device accessible to Android UIDs inside the container.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&node_path, std::fs::Permissions::from_mode(0o666));
        }

        info!(
            device = dev_name,
            major = req.major,
            minor = req.minor,
            path = %node_path.display(),
            "ready isolated binderfs node"
        );
        allocated.push((dev_name.to_string(), req.major, req.minor));
    }
    Ok(allocated)
}

/// Idempotent: a binderfs that is already gone counts as torn down. Removes the empty
/// mount-point directory afterwards.
pub fn teardown_instance_binderfs(mount_point: &Path) -> Result<()> {
    detach_mount(mount_point)?;
    remove_empty_mount_point(mount_point);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binderfs_device_matches_linux_kernel_abi() {
        // Linux <linux/android/binderfs.h>: char name[256] + __u32 major + __u32 minor = 264 bytes.
        assert_eq!(std::mem::size_of::<BinderfsDevice>(), 264);
    }
}
