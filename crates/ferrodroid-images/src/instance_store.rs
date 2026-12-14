use anyhow::{Context, Result, bail};
use ferrodroid_core::validation::{SLOT_RANGE, validate_instance_config};
use ferrodroid_core::{DevicePreset, FerroPaths, InstanceConfig};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Upper bound for stored instance and template identifiers.
const MAX_ID_LEN: usize = 128;

/// Manages persistent instance configurations (`instance.toml`) and fast cloning of deltas.
#[derive(Debug, Clone)]
pub struct InstanceStore {
    paths: FerroPaths,
}

impl InstanceStore {
    pub fn new(paths: FerroPaths) -> Self {
        Self { paths }
    }

    pub fn list(&self) -> Result<Vec<InstanceConfig>> {
        let dir = self.paths.instances_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut items = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            // Staging directories and anything that is not a valid stored ID are not instances.
            let Some(dir_name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_id(&dir_name).is_err() {
                continue;
            }
            let cfg_path = entry.path().join("instance.toml");
            if cfg_path.exists() {
                let raw = fs::read_to_string(&cfg_path)?;
                match toml::from_str::<InstanceConfig>(&raw) {
                    Ok(cfg) if cfg.id == dir_name => items.push(cfg),
                    Ok(cfg) => tracing::warn!(
                        "ignoring {}: stored id `{}` does not match its directory",
                        cfg_path.display(),
                        cfg.id
                    ),
                    Err(err) => {
                        tracing::warn!("ignoring invalid {}: {err}", cfg_path.display())
                    }
                }
            }
        }
        items.sort_by_key(|c| c.network.slot);
        Ok(items)
    }

    pub fn load(&self, id: &str) -> Result<InstanceConfig> {
        validate_id(id)?;
        let path = self.paths.instance_config_path(id);
        if !path.exists() {
            bail!("instance `{id}` does not exist");
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cfg: InstanceConfig = toml::from_str(&raw)
            .with_context(|| format!("invalid instance config {}", path.display()))?;
        if cfg.id != id {
            bail!(
                "instance config {} stores id `{}` instead of `{id}`",
                path.display(),
                cfg.id
            );
        }
        Ok(cfg)
    }

    pub fn save(&self, config: &InstanceConfig) -> Result<()> {
        validate_instance_config(config).map_err(anyhow::Error::msg)?;
        let _lock = self.lock_instances()?;
        if self
            .list()?
            .iter()
            .any(|other| other.network.slot == config.network.slot && other.id != config.id)
        {
            bail!("network slot {} is already in use", config.network.slot);
        }
        let dir = self.paths.instance_dir(&config.id);
        if dir.symlink_metadata().is_ok_and(|meta| !meta.is_dir()) {
            bail!("instance path {} is not a real directory", dir.display());
        }
        self.write_instance_layout(config, &dir)
    }

    pub fn next_free_slot(&self) -> Result<u16> {
        let used: std::collections::HashSet<u16> =
            self.list()?.into_iter().map(|c| c.network.slot).collect();
        for slot in SLOT_RANGE {
            if !used.contains(&slot) {
                return Ok(slot);
            }
        }
        bail!("no free network slots available (max 249 instances)")
    }

    pub fn create(
        &self,
        name: &str,
        image_name: &str,
        preset: DevicePreset,
    ) -> Result<InstanceConfig> {
        self.create_configured(name, image_name, preset, |_| {})
    }

    /// Apply client settings before publishing the instance. The store assigns the slot
    /// after customization, while holding the same lock used by clone and save.
    pub fn create_configured(
        &self,
        name: &str,
        image_name: &str,
        preset: DevicePreset,
        configure: impl FnOnce(&mut InstanceConfig),
    ) -> Result<InstanceConfig> {
        let mut config = InstanceConfig::new(name, image_name, 0, preset);
        configure(&mut config);
        let _lock = self.lock_instances()?;
        config.network.slot = self.next_free_slot()?;
        validate_instance_config(&config).map_err(anyhow::Error::msg)?;
        let target_dir = self.paths.instance_dir(&config.id);
        if target_dir.symlink_metadata().is_ok() {
            bail!("instance `{}` already exists", config.id);
        }
        let staging = StagingDir::create(&self.paths.instances_dir(), &config.id)?;
        self.write_instance_layout(&config, staging.path())?;
        staging.publish(&target_dir)?;
        Ok(config)
    }

    /// Clones an existing instance's config + OverlayFS upper delta + `/data` directory,
    /// while assigning a fresh unique network slot and regenerated device identity
    /// (new Serial, Android ID, and MAC address).
    ///
    /// The clone is assembled in a hidden staging directory next to the instances and only
    /// published (renamed into place) after every layer copied successfully. On any failure
    /// the staging directory is removed and neither the source nor an existing target changes.
    /// The network slot is chosen under the store lock right before publication, after the
    /// (possibly long) copy, so concurrent creates and clones get distinct persisted slots.
    pub fn clone_instance(&self, source_id: &str, new_name: &str) -> Result<InstanceConfig> {
        if source_id == crate::PLAY_STORE || sanitize_name(new_name)? == crate::PLAY_STORE {
            bail!("The dedicated Play Store cannot be cloned or used as a clone target.");
        }
        let mut cloned = self.load(source_id)?;
        let new_id = sanitize_name(new_name)?;
        let target_dir = self.paths.instance_dir(&new_id);
        if target_dir.symlink_metadata().is_ok() {
            bail!("target instance `{new_id}` already exists");
        }

        cloned.id = new_id.clone();
        cloned.name = new_name.to_string();
        cloned.device.regenerate_identity();
        validate_instance_config(&cloned).map_err(anyhow::Error::msg)?;

        let staging = StagingDir::create(&self.paths.instances_dir(), &new_id)?;
        let stage = |p: PathBuf| self.relocate(&new_id, &p, staging.path());

        // Copy OverlayFS upper layer & /data (or template `data-upper` delta) via reflink.
        copy_tree_reflink(
            &self.paths.instance_overlay_upper(source_id),
            &stage(self.paths.instance_overlay_upper(&new_id))?,
        )?;
        if cloned.data_template.is_some() {
            copy_tree_reflink(
                &self.paths.instance_data_upper(source_id),
                &stage(self.paths.instance_data_upper(&new_id))?,
            )?;
        } else {
            copy_tree_reflink(
                &self.paths.instance_data_dir(source_id),
                &stage(self.paths.instance_data_dir(&new_id))?,
            )?;
        }

        // Config is written last so a half-copied staging tree never looks like an instance.
        let _lock = self.lock_instances()?;
        if target_dir.symlink_metadata().is_ok() {
            bail!("target instance `{new_id}` already exists");
        }
        cloned.network.slot = self.next_free_slot()?;
        self.write_instance_layout(&cloned, staging.path())?;
        staging.publish(&target_dir)?;
        Ok(cloned)
    }

    /// Deletes an instance. The directory is first renamed to a hidden name, so an
    /// interrupted or failed removal never leaves a half-deleted instance that still lists
    /// or boots with part of its private data.
    pub fn delete(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        let dir = self.paths.instance_dir(id);
        let meta = match dir.symlink_metadata() {
            Ok(meta) => meta,
            Err(_) => bail!("instance `{id}` does not exist"),
        };
        if !meta.is_dir() {
            bail!(
                "instance path {} is not a real directory; refusing to delete it",
                dir.display()
            );
        }
        let doomed = {
            let _lock = self.lock_instances()?;
            let doomed = self
                .paths
                .instances_dir()
                .join(format!(".{id}.deleting-{}", unique_suffix()));
            fs::rename(&dir, &doomed).with_context(|| {
                format!(
                    "failed to remove instance directory {}; it was left unchanged",
                    dir.display()
                )
            })?;
            sync_dir(&self.paths.instances_dir());
            doomed
        };
        fs::remove_dir_all(&doomed).with_context(|| {
            format!(
                "instance `{id}` was removed, but deleting its files at {} failed",
                doomed.display()
            )
        })
    }

    /// Takes an exclusive advisory lock (`flock`) on the instances directory. It serializes
    /// slot selection and publication across threads and processes and is released when the
    /// returned handle is dropped.
    fn lock_instances(&self) -> Result<fs::File> {
        lock_dir(&self.paths.instances_dir())
    }

    /// Maps a path of the instance layout of `id` into the directory `root`.
    fn relocate(&self, id: &str, path: &Path, root: &Path) -> Result<PathBuf> {
        let rel = path
            .strip_prefix(self.paths.instance_dir(id))
            .with_context(|| format!("{} is outside the instance layout", path.display()))?;
        Ok(root.join(rel))
    }

    /// Creates the full on-disk instance layout for `config` inside `root` and writes
    /// `instance.toml` last.
    fn write_instance_layout(&self, config: &InstanceConfig, root: &Path) -> Result<()> {
        let id = &config.id;
        fs::create_dir_all(root).with_context(|| format!("failed to create {}", root.display()))?;
        for dir in [
            self.paths.instance_data_dir(id),
            self.paths.instance_data_upper(id),
            self.paths.instance_data_work(id),
            self.paths.instance_overlay_upper(id),
            self.paths.instance_overlay_work(id),
        ] {
            let dir = self.relocate(id, &dir, root)?;
            fs::create_dir_all(&dir)
                .with_context(|| format!("failed to create {}", dir.display()))?;
        }

        let raw = toml::to_string_pretty(config)?;
        let cfg_path = self.relocate(id, &self.paths.instance_config_path(id), root)?;
        write_file_atomic(&cfg_path, raw.as_bytes())
    }
}

/// Replaces `path` with `contents` via a synced temporary file in the same directory and a
/// rename, so readers see either the old or the new file, never a partial write.
pub(crate) fn write_file_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    let file_name = path
        .file_name()
        .with_context(|| format!("{} has no file name", path.display()))?
        .to_string_lossy();
    let tmp = parent.join(format!(".{file_name}.tmp-{}", unique_suffix()));
    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("failed to create {}", tmp.display()))?;
        file.write_all(contents)
            .and_then(|()| file.sync_all())
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("failed to replace {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
        return result;
    }
    // Persist the rename itself; failure here does not undo the completed replacement.
    if let Err(err) = fs::File::open(parent).and_then(|dir| dir.sync_all()) {
        tracing::warn!("failed to sync directory {}: {err}", parent.display());
    }
    Ok(())
}

/// Takes an exclusive advisory lock (`flock`) on `dir`, creating it first. The lock is
/// released when the returned handle is dropped or the process exits.
pub(crate) fn lock_dir(dir: &Path) -> Result<fs::File> {
    fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    if !dir.symlink_metadata()?.is_dir() {
        bail!(
            "refusing to lock a linked storage directory {}",
            dir.display()
        );
    }
    let handle =
        fs::File::open(dir).with_context(|| format!("failed to open {}", dir.display()))?;
    handle
        .lock()
        .with_context(|| format!("failed to lock {}", dir.display()))?;
    Ok(handle)
}

/// Persists renames inside `dir`. A failure is logged: the rename itself already happened.
pub(crate) fn sync_dir(dir: &Path) {
    if let Err(err) = fs::File::open(dir).and_then(|handle| handle.sync_all()) {
        tracing::warn!("failed to sync directory {}: {err}", dir.display());
    }
}

/// Flushes the whole filesystem that contains `path` (`sync -f`, i.e. `syncfs`). Used before
/// a freshly copied tree replaces the previous version, so a power loss cannot leave a
/// published but truncated copy behind.
pub(crate) fn sync_filesystem(path: &Path) -> Result<()> {
    let status = std::process::Command::new("sync")
        .arg("-f")
        .arg("--")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .status()
        .context("failed to invoke `sync -f`")?;
    if !status.success() {
        bail!("flushing {} to disk failed ({status})", path.display());
    }
    Ok(())
}

/// Returns `true` when a test armed the named crash point on the current thread. The caller
/// then stops immediately, without any cleanup, to leave the on-disk state of a killed
/// process behind. Always `false` outside tests.
#[cfg(test)]
pub(crate) fn crashpoint(name: &str) -> bool {
    test_support::CRASH_AT.with(|armed| armed.borrow().as_deref() == Some(name))
}

#[cfg(not(test))]
pub(crate) fn crashpoint(_name: &str) -> bool {
    false
}

/// Validates an identifier that is used as a single directory name below the data root
/// (instance IDs, template IDs). Only `[A-Za-z0-9_-]` is accepted, so the value can never
/// contain path separators, `.`/`..` or hidden staging prefixes.
pub(crate) fn validate_id(id: &str) -> Result<()> {
    if id.is_empty() {
        bail!("identifier must not be empty");
    }
    if id.len() > MAX_ID_LEN {
        bail!("identifier `{id}` is longer than {MAX_ID_LEN} characters");
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("invalid identifier `{id}`: only ASCII letters, digits, `-` and `_` are allowed");
    }
    Ok(())
}

/// Turns a user-supplied display name into a validated ID. Unlike
/// [`ferrodroid_core::config::sanitize_id`], a name without any usable character is an error
/// instead of silently becoming a random ID.
pub(crate) fn sanitize_name(name: &str) -> Result<String> {
    if !name.chars().any(|c| c.is_ascii_alphanumeric()) {
        bail!("name `{name}` must contain at least one ASCII letter or digit");
    }
    let id = ferrodroid_core::config::sanitize_id(name);
    validate_id(&id)?;
    Ok(id)
}

/// A hidden directory on the same filesystem as its final destination. It is removed on drop
/// unless it was published.
pub(crate) struct StagingDir {
    path: PathBuf,
    published: bool,
}

impl StagingDir {
    pub(crate) fn create(parent: &Path, id: &str) -> Result<Self> {
        validate_id(id)?;
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        let path = parent.join(format!(".{id}.staging-{}", unique_suffix()));
        fs::create_dir(&path)
            .with_context(|| format!("failed to create staging dir {}", path.display()))?;
        Ok(Self {
            path,
            published: false,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Atomically moves the staging directory to `target`, which must not exist yet.
    pub(crate) fn publish(mut self, target: &Path) -> Result<()> {
        if target.symlink_metadata().is_ok() {
            bail!(
                "{} appeared while staging; not replacing it",
                target.display()
            );
        }
        fs::rename(&self.path, target).with_context(|| {
            format!(
                "failed to publish {} as {}",
                self.path.display(),
                target.display()
            )
        })?;
        self.published = true;
        Ok(())
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if !self.published
            && let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                "failed to remove staging directory {}: {err}",
                self.path.display()
            );
        }
    }
}

pub(crate) fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{seq}", std::process::id())
}

/// Copies the contents of `src` into `dst` with `cp -a --reflink=auto`.
///
/// Every source layer is required: a missing `src`, a `src` that is not a real directory
/// (for example a symlink) and any failure of `cp` are errors. Both paths are made absolute
/// first, because `cp` runs inside `src` and would otherwise resolve a relative `dst` there.
pub(crate) fn copy_tree_reflink(src: &Path, dst: &Path) -> Result<()> {
    let meta = match src.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!("required source layer {} does not exist", src.display());
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", src.display()));
        }
    };
    if !meta.is_dir() {
        bail!(
            "copy source {} is not a real directory; refusing to follow it",
            src.display()
        );
    }
    fs::create_dir_all(dst).with_context(|| format!("failed to create {}", dst.display()))?;
    let src_abs =
        std::path::absolute(src).with_context(|| format!("failed to resolve {}", src.display()))?;
    let dst_abs =
        std::path::absolute(dst).with_context(|| format!("failed to resolve {}", dst.display()))?;
    let output = std::process::Command::new("cp")
        .args(["-a", "--reflink=auto", "--", "."])
        .arg(&dst_abs)
        .current_dir(&src_abs)
        .stdin(std::process::Stdio::null())
        .output()
        .context("failed to invoke `cp -a --reflink=auto`")?;
    if !output.status.success() {
        bail!(
            "copying {} to {} failed ({}): {}",
            src.display(),
            dst.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::unique_suffix;
    use ferrodroid_core::FerroPaths;
    use std::cell::RefCell;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    thread_local! {
        pub(super) static CRASH_AT: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    /// Arms the crash point `name` on this thread until the returned guard is dropped.
    pub(crate) fn arm_crash(name: &str) -> CrashGuard {
        CRASH_AT.with(|armed| *armed.borrow_mut() = Some(name.to_string()));
        CrashGuard
    }

    pub(crate) struct CrashGuard;

    impl Drop for CrashGuard {
        fn drop(&mut self) {
            CRASH_AT.with(|armed| *armed.borrow_mut() = None);
        }
    }

    /// Temporary data/runtime root that is removed on drop.
    pub(crate) struct Fixture {
        pub(crate) root: PathBuf,
        pub(crate) paths: FerroPaths,
    }

    impl Fixture {
        pub(crate) fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("ferrodroid-{tag}-{}", unique_suffix()));
            let paths = FerroPaths::from_root(root.join("data"), root.join("run"));
            paths.ensure_base_dirs().unwrap();
            Self { root, paths }
        }
    }

    /// Keep publication tests independent of real guests on the developer's host.
    pub(crate) struct IdleDaemon(PathBuf, Option<std::thread::JoinHandle<()>>);

    impl Fixture {
        pub(crate) fn idle_daemon(&self) -> IdleDaemon {
            use std::io::{BufRead, BufReader, Write};
            use std::os::unix::net::UnixListener;
            let path = self.paths.daemon_socket();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let listener = UnixListener::bind(&path).unwrap();
            let thread = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let mut request = String::new();
                    if BufReader::new(&stream).read_line(&mut request).unwrap() == 0 {
                        break;
                    }
                    assert!(matches!(
                        serde_json::from_str(&request).unwrap(),
                        ferrodroid_core::DaemonRequest::ListInstances
                    ));
                    let response =
                        ferrodroid_core::DaemonResponse::InstanceList { instances: vec![] };
                    writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
                }
            });
            IdleDaemon(path, Some(thread))
        }
    }

    impl Drop for IdleDaemon {
        fn drop(&mut self) {
            drop(std::os::unix::net::UnixStream::connect(&self.0));
            let _ = self.1.take().unwrap().join();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // Restore permissions changed by failure simulations so cleanup succeeds.
            restore_permissions(&self.root);
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn restore_permissions(path: &Path) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        let mode = if meta.is_dir() { 0o755 } else { 0o644 };
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
        if meta.is_dir()
            && let Ok(entries) = fs::read_dir(path)
        {
            for entry in entries.flatten() {
                restore_permissions(&entry.path());
            }
        }
    }

    /// Makes `file` unreadable so `cp` fails on it. Returns `false` when the current user can
    /// still read it (e.g. root), in which case the failure cannot be simulated.
    pub(crate) fn make_unreadable(file: &Path) -> bool {
        fs::set_permissions(file, fs::Permissions::from_mode(0o000)).unwrap();
        fs::read(file).is_err()
    }

    /// Hidden staging/backup entries left in `dir`.
    pub(crate) fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Fixture, leftovers, make_unreadable};
    use super::*;

    fn store_with_source(fx: &Fixture) -> (InstanceStore, InstanceConfig) {
        let store = InstanceStore::new(fx.paths.clone());
        let src = store
            .create("Source", "lineage-20", DevicePreset::RogPhone8)
            .unwrap();
        let data = fx.paths.instance_data_dir(&src.id);
        fs::create_dir_all(data.join("data/com.example.game")).unwrap();
        fs::write(data.join("data/com.example.game/save.db"), "progress").unwrap();
        fs::write(
            fx.paths.instance_overlay_upper(&src.id).join("build.prop"),
            "ro.x=1",
        )
        .unwrap();
        (store, src)
    }

    #[test]
    fn validate_id_rejects_path_traversal_and_separators() {
        for bad in [
            "", ".", "..", "../etc", "a/b", "a\\b", ".hidden", "a b", "a\0b", "é",
        ] {
            assert!(validate_id(bad).is_err(), "`{bad}` must be rejected");
        }
        assert!(validate_id(&"a".repeat(MAX_ID_LEN + 1)).is_err());
        for good in ["game-1", "e7_master", "A1"] {
            validate_id(good).unwrap();
        }
        assert!(sanitize_name("!!!").is_err());
        assert!(sanitize_name("   ").is_err());
        assert_eq!(sanitize_name("Game 2").unwrap(), "game-2");
    }

    #[test]
    fn store_rejects_invalid_ids_before_touching_the_filesystem() {
        let fx = Fixture::new("inst-ids");
        let store = InstanceStore::new(fx.paths.clone());
        // A sibling directory that a traversal ID would hit.
        let victim = fx.paths.data_root.join("victim");
        fs::create_dir_all(&victim).unwrap();

        assert!(store.delete("../victim").is_err());
        assert!(store.load("../victim").is_err());
        assert!(store.clone_instance("../victim", "x").is_err());
        let mut cfg = InstanceConfig::new("ok", "img", 1, DevicePreset::RogPhone8);
        cfg.id = "../escape".into();
        assert!(store.save(&cfg).is_err());
        assert!(victim.exists());
        assert!(!fx.paths.data_root.join("escape").exists());
    }

    #[test]
    fn load_and_list_reject_mismatched_stored_ids() {
        let fx = Fixture::new("inst-mismatch");
        let store = InstanceStore::new(fx.paths.clone());
        let cfg = store
            .create("Real", "img", DevicePreset::RogPhone8)
            .unwrap();
        // Hand-edited config that claims another (traversing) id.
        let mut forged = cfg.clone();
        forged.id = "../other".into();
        fs::write(
            fx.paths.instance_config_path(&cfg.id),
            toml::to_string_pretty(&forged).unwrap(),
        )
        .unwrap();
        assert!(store.load(&cfg.id).is_err());
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn clone_copies_layers_and_publishes_atomically() {
        let fx = Fixture::new("inst-clone");
        let (store, src) = store_with_source(&fx);

        let cloned = store.clone_instance(&src.id, "Copy 1").unwrap();
        assert_eq!(cloned.id, "copy-1");
        assert_ne!(cloned.network.slot, src.network.slot);
        assert_eq!(
            fs::read_to_string(
                fx.paths
                    .instance_data_dir("copy-1")
                    .join("data/com.example.game/save.db")
            )
            .unwrap(),
            "progress"
        );
        assert!(
            fx.paths
                .instance_overlay_upper("copy-1")
                .join("build.prop")
                .exists()
        );
        assert!(fx.paths.instance_data_work("copy-1").is_dir());
        assert_eq!(store.load("copy-1").unwrap().id, "copy-1");
        assert!(leftovers(&fx.paths.instances_dir()).is_empty());
    }

    #[test]
    fn failed_clone_copy_leaves_no_partial_instance() {
        let fx = Fixture::new("inst-clone-fail");
        let (store, src) = store_with_source(&fx);
        let secret = fx
            .paths
            .instance_data_dir(&src.id)
            .join("data/com.example.game/save.db");
        if !make_unreadable(&secret) {
            eprintln!("skipping: running with privileges that bypass file permissions");
            return;
        }

        let err = store.clone_instance(&src.id, "Broken").unwrap_err();
        assert!(format!("{err:#}").contains("failed"), "{err:#}");
        assert!(fx.paths.instance_dir("broken").symlink_metadata().is_err());
        assert!(leftovers(&fx.paths.instances_dir()).is_empty());
        // Source is untouched and the failed clone does not show up.
        let ids: Vec<_> = store.list().unwrap().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![src.id.clone()]);
        assert_eq!(store.load(&src.id).unwrap().network.slot, src.network.slot);
    }

    #[test]
    fn clone_refuses_existing_target() {
        let fx = Fixture::new("inst-clone-exists");
        let (store, src) = store_with_source(&fx);
        let other = store
            .create("Taken", "img", DevicePreset::RogPhone8)
            .unwrap();
        fs::write(fx.paths.instance_data_dir(&other.id).join("keep"), "mine").unwrap();

        assert!(store.clone_instance(&src.id, "Taken").is_err());
        assert_eq!(
            fs::read_to_string(fx.paths.instance_data_dir(&other.id).join("keep")).unwrap(),
            "mine"
        );
        assert_eq!(
            store.load(&other.id).unwrap().network.slot,
            other.network.slot
        );
        assert!(leftovers(&fx.paths.instances_dir()).is_empty());
    }

    #[test]
    fn delete_refuses_symlinked_instance_dir() {
        let fx = Fixture::new("inst-del-link");
        let store = InstanceStore::new(fx.paths.clone());
        let outside = fx.root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, fx.paths.instance_dir("linked")).unwrap();

        assert!(store.delete("linked").is_err());
        assert!(outside.join("keep").exists());
    }

    #[test]
    fn failed_delete_never_leaves_a_half_deleted_instance_visible() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new("inst-del-partial");
        let (store, src) = store_with_source(&fx);
        let keep = store
            .create("Keep", "img", DevicePreset::RogPhone8)
            .unwrap();
        // A directory whose entries cannot be removed makes `remove_dir_all` fail halfway.
        let locked = fx
            .paths
            .instance_data_dir(&src.id)
            .join("data/com.example.game");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let result = store.delete(&src.id);
        if fs::remove_file(locked.join("save.db")).is_ok() {
            eprintln!("skipping: privileges bypass directory permissions");
            return;
        }
        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("deleting its files"), "{err:#}");
        // The instance is gone as a whole; the other guest is untouched.
        assert!(store.load(&src.id).is_err());
        let ids: Vec<_> = store.list().unwrap().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![keep.id.clone()]);
        assert!(
            fx.paths
                .instance_dir(&keep.id)
                .join("instance.toml")
                .exists()
        );
    }

    #[test]
    fn copy_tree_reflink_reports_failures() {
        let fx = Fixture::new("inst-copy");
        let src = fx.root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("f"), "x").unwrap();
        let link = fx.root.join("link");
        std::os::unix::fs::symlink(&src, &link).unwrap();

        // A missing source layer is an error, not an empty copy.
        let err = copy_tree_reflink(&fx.root.join("missing"), &fx.root.join("dst0")).unwrap_err();
        assert!(format!("{err:#}").contains("does not exist"), "{err:#}");
        // Symlinked source is refused.
        assert!(copy_tree_reflink(&link, &fx.root.join("dst1")).is_err());
        // Regular copy works.
        copy_tree_reflink(&src, &fx.root.join("dst2")).unwrap();
        assert!(fx.root.join("dst2/f").exists());
        // Unreadable content fails instead of being silently ignored.
        if make_unreadable(&src.join("f")) {
            assert!(copy_tree_reflink(&src, &fx.root.join("dst3")).is_err());
        }
    }

    /// Same location as `abs`, expressed relative to the current working directory without
    /// changing it (tests run in parallel threads of one process).
    fn relative_to_cwd(abs: &Path) -> PathBuf {
        let cwd = std::env::current_dir().unwrap();
        let mut rel = PathBuf::new();
        for _ in cwd.components().skip(1) {
            rel.push("..");
        }
        rel.push(abs.strip_prefix("/").unwrap());
        assert!(rel.is_relative());
        rel
    }

    fn assert_unique_slots(store: &InstanceStore, expected: usize) {
        let items = store.list().unwrap();
        assert_eq!(items.len(), expected);
        let mut slots: Vec<u16> = items.iter().map(|c| c.network.slot).collect();
        slots.sort_unstable();
        slots.dedup();
        assert_eq!(slots.len(), expected, "persisted slots must be unique");
    }

    #[test]
    fn concurrent_creates_persist_unique_slots() {
        let fx = Fixture::new("inst-race-create");
        let workers = 12;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(workers));
        let handles: Vec<_> = (0..workers)
            .map(|i| {
                let paths = fx.paths.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let store = InstanceStore::new(paths);
                    barrier.wait();
                    store.create(&format!("Race {i}"), "img", DevicePreset::RogPhone8)
                })
            })
            .collect();
        let created: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().unwrap().unwrap())
            .collect();

        let store = InstanceStore::new(fx.paths.clone());
        assert_unique_slots(&store, workers);
        for cfg in created {
            assert_eq!(store.load(&cfg.id).unwrap().network.slot, cfg.network.slot);
        }
        assert!(leftovers(&fx.paths.instances_dir()).is_empty());
    }

    #[test]
    fn concurrent_create_of_same_name_succeeds_once() {
        let fx = Fixture::new("inst-race-same");
        let workers = 6;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(workers));
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let paths = fx.paths.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let store = InstanceStore::new(paths);
                    barrier.wait();
                    store.create("Same", "img", DevicePreset::RogPhone8)
                })
            })
            .collect();
        let ok = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(Result::is_ok)
            .count();
        assert_eq!(ok, 1);
        assert_unique_slots(&InstanceStore::new(fx.paths.clone()), 1);
    }

    #[test]
    fn concurrent_clones_and_creates_persist_unique_slots() {
        let fx = Fixture::new("inst-race-clone");
        let (store, src) = store_with_source(&fx);
        let clones = 8;
        let creates = 4;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(clones + creates));
        let mut handles = Vec::new();
        for i in 0..clones {
            let paths = fx.paths.clone();
            let barrier = barrier.clone();
            let src_id = src.id.clone();
            handles.push(std::thread::spawn(move || {
                let store = InstanceStore::new(paths);
                barrier.wait();
                store.clone_instance(&src_id, &format!("Clone {i}"))
            }));
        }
        for i in 0..creates {
            let paths = fx.paths.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let store = InstanceStore::new(paths);
                barrier.wait();
                store.create(&format!("Fresh {i}"), "img", DevicePreset::RogPhone8)
            }));
        }
        for h in handles {
            h.join().unwrap().unwrap();
        }

        assert_unique_slots(&store, 1 + clones + creates);
        for i in 0..clones {
            let id = format!("clone-{i}");
            assert_eq!(
                fs::read_to_string(
                    fx.paths
                        .instance_data_dir(&id)
                        .join("data/com.example.game/save.db")
                )
                .unwrap(),
                "progress"
            );
        }
        assert!(leftovers(&fx.paths.instances_dir()).is_empty());
    }

    #[test]
    fn clone_fails_when_a_required_layer_is_missing() {
        let fx = Fixture::new("inst-missing-layer");
        let (store, src) = store_with_source(&fx);
        fs::remove_dir_all(fx.paths.instance_data_dir(&src.id)).unwrap();

        let err = store.clone_instance(&src.id, "No Data").unwrap_err();
        assert!(format!("{err:#}").contains("does not exist"), "{err:#}");
        assert!(fx.paths.instance_dir("no-data").symlink_metadata().is_err());

        // A derived instance needs its data-upper delta.
        let mut derived = InstanceConfig::new("Derived", "img", 7, DevicePreset::RogPhone8);
        derived.data_template = Some("tpl".into());
        store.save(&derived).unwrap();
        fs::remove_dir_all(fx.paths.instance_data_upper(&derived.id)).unwrap();
        assert!(store.clone_instance(&derived.id, "No Upper").is_err());
        assert!(
            fx.paths
                .instance_dir("no-upper")
                .symlink_metadata()
                .is_err()
        );

        // A missing overlay layer fails as well.
        fs::remove_dir_all(fx.paths.instance_overlay_upper(&derived.id)).unwrap();
        assert!(store.clone_instance(&derived.id, "No Overlay").is_err());
        assert!(leftovers(&fx.paths.instances_dir()).is_empty());
    }

    #[test]
    fn clone_works_with_relative_data_root() {
        let fx = Fixture::new("inst-relative");
        let rel_root = relative_to_cwd(&fx.root);
        let paths = FerroPaths::from_root(rel_root.join("data"), rel_root.join("run"));
        let store = InstanceStore::new(paths.clone());
        let src = store
            .create("Source", "lineage-20", DevicePreset::RogPhone8)
            .unwrap();
        let data = paths.instance_data_dir(&src.id);
        fs::write(data.join("save.db"), "progress").unwrap();

        let cloned = store.clone_instance(&src.id, "Rel Copy").unwrap();
        // The copy lands in the real target, not below the source (where `cp` runs).
        assert_eq!(
            fs::read_to_string(fx.paths.instance_data_dir(&cloned.id).join("save.db")).unwrap(),
            "progress"
        );
        let src_entries: Vec<_> = fs::read_dir(fx.paths.instance_data_dir(&src.id))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(src_entries, vec![std::ffi::OsString::from("save.db")]);

        // Direct relative copy as used by template capture.
        let rel_dst = rel_root.join("copied");
        copy_tree_reflink(&data, &rel_dst).unwrap();
        assert!(fx.root.join("copied/save.db").exists());
    }

    #[test]
    fn invalid_settings_never_publish_a_default_instance_or_replace_a_valid_config() {
        let fx = Fixture::new("inst-invalid");
        let (store, src) = store_with_source(&fx);
        let create = |width| {
            store.create_configured("Target", "img", DevicePreset::RogPhone8, |cfg| {
                cfg.display.width = width;
            })
        };
        assert!(create(0).is_err());
        assert!(!fx.paths.instance_dir("target").exists());
        assert!(
            store
                .create(&"x".repeat(65), "img", DevicePreset::RogPhone8)
                .is_err()
        );
        let mut target = create(1920).unwrap();
        assert_eq!(store.load("target").unwrap().display.width, 1920);
        target.network.slot = src.network.slot;
        assert!(store.save(&target).is_err());
        assert_ne!(store.load("target").unwrap().network.slot, src.network.slot);
        assert!(leftovers(&fx.paths.instances_dir()).is_empty());
    }

    #[test]
    fn save_replaces_config_atomically() {
        let fx = Fixture::new("inst-atomic-save");
        let store = InstanceStore::new(fx.paths.clone());
        let mut cfg = store
            .create("Atomic", "img", DevicePreset::RogPhone8)
            .unwrap();
        cfg.name = "Renamed".into();
        store.save(&cfg).unwrap();
        assert_eq!(store.load(&cfg.id).unwrap().name, "Renamed");
        // No temporary files remain next to the config.
        let stray: Vec<_> = fs::read_dir(fx.paths.instance_dir(&cfg.id))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(stray.is_empty(), "{stray:?}");

        // A failed write leaves the previous config intact.
        let dir = fx.paths.instance_dir(&cfg.id);
        let cfg_path = fx.paths.instance_config_path(&cfg.id);
        let before = fs::read_to_string(&cfg_path).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let mut changed = cfg.clone();
        changed.name = "Lost".into();
        let result = store.save(&changed);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        if result.is_err() {
            assert_eq!(fs::read_to_string(&cfg_path).unwrap(), before);
        } else {
            eprintln!("skipping: privileges bypass directory permissions");
        }
    }
}
