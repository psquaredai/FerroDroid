use anyhow::{Context, Result, bail};
use ferrodroid_images::template_store::{TemplateManifest, guest_private_paths};
use nix::errno::Errno;
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use tracing::{info, warn};

/// Serializes the check-then-mount of shared base images so two concurrent starts never
/// stack a second loop mount over the same mount point.
static BASE_IMAGE_MOUNTS: Mutex<()> = Mutex::new(());

/// Lazily detaches the mount at `target`. A path that is missing or not a mount point
/// counts as already unmounted; every other failure is reported.
pub fn detach_mount(target: &Path) -> Result<()> {
    match umount2(target, MntFlags::MNT_DETACH) {
        Ok(()) => Ok(()),
        Err(errno) if is_not_mounted(errno) => Ok(()),
        Err(errno) => Err(errno).with_context(|| format!("failed to unmount {}", target.display())),
    }
}

/// `EINVAL`: not a mount point, `ENOENT`: path vanished.
pub fn is_not_mounted(errno: Errno) -> bool {
    matches!(errno, Errno::EINVAL | Errno::ENOENT)
}

/// Removes an empty mount-point directory. Never recursive: if something is still mounted
/// or the directory holds data, it stays untouched.
pub fn remove_empty_mount_point(dir: &Path) {
    if let Err(err) = std::fs::remove_dir(dir)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(%err, dir = %dir.display(), "mount point directory kept");
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct RootfsMount {
    pub merged_root: PathBuf,
    pub vendor_mount: PathBuf,
    pub system_loop_mount: PathBuf,
    pub vendor_loop_mount: PathBuf,
}

/// Composes an instance's Android root filesystem using:
/// 1. Read-only shared loop mount of `system.img` and `vendor.img` (shared across all instances for Page Cache deduplication!).
/// 2. Optional read-only `libndk_translation` overlay layer for ARM64/ARM32 games.
/// 3. Per-instance writable OverlayFS upper/work directories so each clone costs near-zero disk space.
pub fn mount_instance_rootfs(
    system_img: &Path,
    vendor_img: &Path,
    shared_mount_base: &Path,
    extra_lower_layers: &[PathBuf],
    upper_dir: &Path,
    work_dir: &Path,
    merged_root: &Path,
) -> Result<RootfsMount> {
    if !system_img.exists() {
        bail!("system image not found: {}", system_img.display());
    }
    if !vendor_img.exists() {
        bail!("vendor image not found: {}", vendor_img.display());
    }

    let system_loop_mount = shared_mount_base.join("system-ro");
    let vendor_loop_mount = shared_mount_base.join("vendor-ro");

    ensure_ro_image_mounted(system_img, &system_loop_mount)?;
    ensure_ro_image_mounted(vendor_img, &vendor_loop_mount)?;

    // Clean up any leftover mounts from a previous aborted start.
    let _ = unmount_instance_rootfs(merged_root);

    for dir in [upper_dir, work_dir, merged_root] {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create directory {}", dir.display()))?;
    }

    // Build OverlayFS lowerdir list (leftmost has highest priority).
    let mut lowers: Vec<String> = extra_lower_layers
        .iter()
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    lowers.push(system_loop_mount.to_string_lossy().into_owned());

    let overlay_opts = format!(
        "lowerdir={},upperdir={},workdir={},index=off,metacopy=off",
        lowers.join(":"),
        upper_dir.display(),
        work_dir.display()
    );

    mount(
        Some("overlay"),
        merged_root,
        Some("overlay"),
        MsFlags::empty(),
        Some(overlay_opts.as_str()),
    )
    .with_context(|| {
        format!(
            "failed to mount OverlayFS rootfs at {}",
            merged_root.display()
        )
    })?;

    // Bind-mount shared read-only vendor image into `<merged_root>/vendor`.
    let vendor_mount = merged_root.join("vendor");
    let vendor_bound = std::fs::create_dir_all(&vendor_mount)
        .with_context(|| format!("failed to create {}", vendor_mount.display()))
        .and_then(|()| {
            mount(
                Some(&vendor_loop_mount),
                &vendor_mount,
                None::<&str>,
                MsFlags::MS_BIND | MsFlags::MS_RDONLY,
                None::<&str>,
            )
            .with_context(|| format!("failed to bind-mount vendor at {}", vendor_mount.display()))
        });
    if let Err(err) = vendor_bound {
        // Roll back the overlay so a failed start leaves no mount behind.
        if let Err(undo) = detach_mount(merged_root) {
            warn!(%undo, "could not roll back rootfs overlay after vendor bind failure");
        }
        return Err(err);
    }

    info!(
        rootfs = %merged_root.display(),
        lower_layers = lowers.len(),
        "mounted shared OverlayFS Android rootfs"
    );

    Ok(RootfsMount {
        merged_root: merged_root.to_path_buf(),
        vendor_mount,
        system_loop_mount,
        vendor_loop_mount,
    })
}

/// Detaches `<merged_root>/vendor` and the overlay itself. Idempotent: unmounted or missing
/// paths succeed. The empty mount-point directory is removed afterwards.
pub fn unmount_instance_rootfs(merged_root: &Path) -> Result<()> {
    let vendor_mount = merged_root.join("vendor");
    let vendor = detach_mount(&vendor_mount);
    let overlay = detach_mount(merged_root);
    vendor?;
    overlay?;
    remove_empty_mount_point(merged_root);
    Ok(())
}

/// Older sanitized templates still contain per-game databases. Mask them
/// before first boot only. Never remove lower files or reset an existing guest.
fn prepare_guest(base: &Path, upper: &Path) -> Result<()> {
    if !upper.symlink_metadata()?.is_dir() {
        bail!("invalid data upper directory");
    }
    if fs::read_dir(upper)?.next().transpose()?.is_some()
        || !TemplateManifest::read_for_base(base)?.sanitized_identity
    {
        return Ok(());
    }
    let paths = guest_private_paths(base)?;
    if paths.is_empty() {
        return Ok(());
    }
    stage_private_layer(base, upper, &paths, |path| {
        // A 0:0 character device is OverlayFS's native whiteout. Android
        // can create its own package directory in its place at boot.
        use nix::sys::stat::{Mode, SFlag, mknod};
        mknod(path, SFlag::S_IFCHR, Mode::empty(), 0)?;
        Ok(())
    })
}

fn stage_private_layer(
    base: &Path,
    upper: &Path,
    paths: &[PathBuf],
    whiteout: impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    use std::os::unix::fs::fchown;
    let parent = upper.parent().context("missing upper parent")?;
    let stage = nix::unistd::mkdtemp(&parent.join(".new-guest-XXXXXX"))?;
    let result = (|| -> Result<()> {
        // Mirror only parent directories and their Android UID/GID and mode.
        // No APK, session data or resource payload is copied.
        for rel in paths {
            let mut sub = PathBuf::new();
            for component in rel.parent().context("missing package parent")?.components() {
                sub.push(component);
                let dst = stage.join(&sub);
                if dst.exists() {
                    continue;
                }
                let src = base.join(&sub).symlink_metadata()?;
                if !src.is_dir() {
                    bail!("invalid guest directory {}", sub.display());
                }
                fs::create_dir(&dst)?;
                let dir = fs::File::open(&dst)?;
                fchown(&dir, Some(src.uid()), Some(src.gid()))?;
                dir.set_permissions(fs::Permissions::from_mode(src.mode() & 0o7777))?;
            }
            whiteout(&stage.join(rel))?;
        }
        let meta = upper.symlink_metadata()?;
        let dir = fs::File::open(&stage)?;
        // rename replaces an empty directory only. A concurrent writer
        // makes publication fail without modifying its files.
        fs::rename(&stage, upper)?;
        fchown(&dir, Some(meta.uid()), Some(meta.gid()))?;
        dir.set_permissions(meta.permissions())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(stage);
    }
    result
}

/// Mounts a Game-Template layered `/data` partition via OverlayFS (`lowerdir=data-base`,
/// `upperdir=data-upper`, `workdir=data-work`) onto `merged_data`.
///
/// Mirrors Redroid's production `/data-base` + `/data-diff` design so multiple game instances
/// (e.g. 4x Epic Seven) share the exact same Read-Only multi-GB APKs & assets on disk and in the
/// Linux RAM Page Cache, while isolating per-account writes cleanly inside `upper_dir`.
pub fn mount_layered_data(
    data_base: &Path,
    upper_dir: &Path,
    work_dir: &Path,
    merged_data: &Path,
) -> Result<()> {
    if !data_base.exists() {
        bail!("template data-base not found: {}", data_base.display());
    }
    for dir in [upper_dir, work_dir, merged_data] {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create directory {}", dir.display()))?;
    }

    prepare_guest(data_base, upper_dir).context("preparing private Android guest data")?;
    let opts = format!(
        "lowerdir={},upperdir={},workdir={},index=off,metacopy=off",
        data_base.display(),
        upper_dir.display(),
        work_dir.display()
    );

    mount(
        Some("overlay"),
        merged_data,
        Some("overlay"),
        MsFlags::empty(),
        Some(opts.as_str()),
    )
    .with_context(|| {
        format!(
            "failed to mount layered /data OverlayFS at {}",
            merged_data.display()
        )
    })?;

    info!(
        data_base = %data_base.display(),
        upper = %upper_dir.display(),
        merged = %merged_data.display(),
        "mounted Game-Template layered /data OverlayFS"
    );
    Ok(())
}

/// Idempotent counterpart of `mount_layered_data`.
pub fn unmount_layered_data(merged_data: &Path) -> Result<()> {
    detach_mount(merged_data)?;
    remove_empty_mount_point(merged_data);
    Ok(())
}

/// Mounts an ext4/erofs Android image read-only via loop device if not already mounted.
/// Sharing the exact same read-only mount point across all instances ensures Linux keeps
/// identical `.so`/`.odex` pages in a single physical RAM page cache.
fn ensure_ro_image_mounted(img: &Path, mount_point: &Path) -> Result<()> {
    let _serialized = BASE_IMAGE_MOUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::fs::create_dir_all(mount_point)?;

    // Check `/proc/self/mounts` to avoid duplicate loop mounts.
    let mounts =
        std::fs::read_to_string("/proc/self/mounts").context("failed to read /proc/self/mounts")?;
    if mount_table_contains(&mounts, mount_point) {
        return Ok(());
    }

    let status = Command::new("mount")
        .args(["-o", "loop,ro,noload"])
        .arg(img)
        .arg(mount_point)
        .status()
        .with_context(|| format!("failed to invoke mount for {}", img.display()))?;

    if !status.success() {
        // Fallback without `noload` for filesystems like squashfs/erofs.
        let fallback = Command::new("mount")
            .args(["-o", "loop,ro"])
            .arg(img)
            .arg(mount_point)
            .status()
            .with_context(|| format!("fallback loop mount failed for {}", img.display()))?;
        if !fallback.success() {
            bail!(
                "could not loop-mount image {} at {}",
                img.display(),
                mount_point.display()
            );
        }
    }

    info!(image = %img.display(), mount = %mount_point.display(), "mounted shared RO base image");
    Ok(())
}

/// True if `/proc/mounts`-formatted `mounts` lists `target` as a mount point.
/// Decodes the kernel's octal escapes (`\040` for space, `\011`, `\012`, `\134`).
pub fn mount_table_contains(mounts: &str, target: &Path) -> bool {
    let target = target.to_string_lossy();
    mounts.lines().any(|line| {
        line.split_whitespace()
            .nth(1)
            .map(|field| unescape_mount_field(field) == target.as_ref())
            .unwrap_or(false)
    })
}

fn unescape_mount_field(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let value = (bytes[i + 1] - b'0') as u32 * 64
                + (bytes[i + 2] - b'0') as u32 * 8
                + (bytes[i + 3] - b'0') as u32;
            if let Ok(byte) = u8::try_from(value) {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_guests_only_mask_private_paths_on_the_first_boot() {
        let tmp = nix::unistd::mkdtemp(&std::env::temp_dir().join("fdfresh-XXXXXX")).unwrap();
        let base = tmp.join("data-base");
        let upper = tmp.join("data-upper");
        let package = Path::new("data/com.stove.epic7.google");
        let game = Path::new("media/0/Android/data/com.stove.epic7.google/files/gameres");
        fs::create_dir_all(base.join(package)).unwrap();
        fs::create_dir_all(base.join(game)).unwrap();
        fs::create_dir(&upper).unwrap();
        fs::write(base.join(package).join("prefs"), "base account").unwrap();
        fs::write(base.join(game).join("resource"), "shared").unwrap();
        let rel = guest_private_paths(&base).unwrap();
        assert_eq!(rel, [package]);
        let fail = stage_private_layer(&base, &upper, &rel, |_| bail!("no whiteouts"));
        assert!(fail.is_err());
        assert!(fs::read_dir(&upper).unwrap().next().is_none());
        stage_private_layer(&base, &upper, &rel, |p| Ok(fs::write(p, b"mask")?)).unwrap();
        assert_eq!(fs::read(upper.join(package)).unwrap(), b"mask");
        assert!(!upper.join(game).exists());
        fs::remove_file(upper.join(package)).unwrap();
        fs::create_dir(upper.join(package)).unwrap();
        fs::write(upper.join(package).join("prefs"), "new guest").unwrap();
        // Even with the manifest missing we must never reset a used layer.
        prepare_guest(&base, &upper).unwrap();
        assert_eq!(
            fs::read(upper.join(package).join("prefs")).unwrap(),
            b"new guest"
        );
        assert_eq!(
            fs::read(base.join(package).join("prefs")).unwrap(),
            b"base account"
        );
        assert_eq!(
            fs::read(base.join(game).join("resource")).unwrap(),
            b"shared"
        );
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn guest_preparation_preserves_an_upper_populated_during_staging() {
        let tmp = nix::unistd::mkdtemp(&std::env::temp_dir().join("fdrace-XXXXXX")).unwrap();
        let upper = tmp.join("data-upper");
        fs::create_dir(&upper).unwrap();
        let result = stage_private_layer(&tmp, &upper, &[PathBuf::from("mask")], |_| {
            fs::write(upper.join("progress"), b"keep")?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(upper.join("progress")).unwrap(), b"keep");
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn finds_mount_points_with_escaped_characters() {
        let table = "proc /proc proc rw 0 0\n\
                     /dev/loop3 /run/ferro\\040droid/base-images/x/system-ro ext4 ro 0 0\n";
        assert!(mount_table_contains(table, Path::new("/proc")));
        assert!(mount_table_contains(
            table,
            Path::new("/run/ferro droid/base-images/x/system-ro")
        ));
        assert!(!mount_table_contains(table, Path::new("/run/ferro")));
        assert!(!mount_table_contains(table, Path::new("/pro")));
    }

    #[test]
    fn unescapes_only_valid_octal_sequences() {
        assert_eq!(unescape_mount_field("a\\134b"), "a\\b");
        assert_eq!(unescape_mount_field("tail\\04"), "tail\\04");
        assert_eq!(unescape_mount_field("x\\999"), "x\\999");
    }

    #[test]
    fn treats_missing_mounts_as_unmounted() {
        assert!(is_not_mounted(Errno::EINVAL));
        assert!(is_not_mounted(Errno::ENOENT));
        assert!(!is_not_mounted(Errno::EBUSY));
        assert!(!is_not_mounted(Errno::EPERM));
    }

    #[test]
    fn removes_only_empty_mount_point_dirs() {
        let base = std::env::temp_dir().join(format!("ferrodroid-mp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("empty")).unwrap();
        std::fs::create_dir_all(base.join("full")).unwrap();
        std::fs::write(base.join("full/keep"), b"data").unwrap();
        remove_empty_mount_point(&base.join("empty"));
        remove_empty_mount_point(&base.join("full"));
        remove_empty_mount_point(&base.join("missing"));
        assert!(!base.join("empty").exists());
        assert!(base.join("full/keep").exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
