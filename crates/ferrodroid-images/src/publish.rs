//! Crash-safe replacement of a published directory (a base image or a translation overlay).
//!
//! Everything happens on the filesystem of the target, below a hidden work area that no
//! reader looks at:
//!
//! ```text
//! <parent>/<name>/                          published tree (read by the daemon and stores)
//! <parent>/.transactions/<name>/            work area, locked with flock while in use
//! <parent>/.transactions/<name>/downloads/  verified or resumable downloads
//! <parent>/.transactions/<name>/extract/    raw archive contents
//! <parent>/.transactions/<name>/staging/    the complete new tree
//! <parent>/.transactions/<name>/previous/   the replaced tree
//! <parent>/.transactions/<name>/discard/    a tree being deleted
//! ```
//!
//! The new tree is built completely in `staging`, flushed to disk and then swapped with the
//! published one by `renameat2(RENAME_EXCHANGE)`. Where the filesystem lacks that call, the
//! old tree is renamed to `previous` first and renamed back if publishing fails; a crash in
//! between leaves `previous` complete and [`Transaction::begin`] restores it. `previous` only
//! ever receives a complete published tree and is removed by first renaming it to
//! `discard`, so a half-deleted tree is never restored.

use anyhow::{Context, Result, anyhow, bail};
use ferrodroid_core::validation::validate_name_component;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::instance_store::{crashpoint, sync_dir};

/// Hidden directory next to the published trees. Image and template names cannot start
/// with `.`, so it never collides with a real entry.
pub(crate) const TRANSACTIONS_DIR: &str = ".transactions";
const DOWNLOADS: &str = "downloads";
const EXTRACT: &str = "extract";
const STAGING: &str = "staging";
const PREVIOUS: &str = "previous";
const DISCARD: &str = "discard";

/// Keep image lookup and both loop mounts in one generation. A writer only needs
/// exclusive access during the final mount check and exchange, never during a download.
pub fn lock_guest_layers(paths: &ferrodroid_core::FerroPaths) -> Result<fs::File> {
    let lock = fs::File::open(&paths.data_root)?;
    lock.try_lock_shared().context(
        "an image, template or translation layer is being updated, retry starting the guest",
    )?;
    Ok(lock)
}

pub(crate) enum Layer<'a> {
    Image(&'a str),
    Translation(&'a str),
}

impl Layer<'_> {
    fn check_mounts(&self, paths: &ferrodroid_core::FerroPaths, table: &str) -> Result<()> {
        let (roots, advice) = match *self {
            Self::Image(name) => (
                vec![
                    paths.image_dir(name),
                    paths.runtime_dir.join("base-images").join(name),
                ],
                "The base image is still mounted. Use a new image name or stop all guests and retry after reboot.",
            ),
            Self::Translation(name) => (
                vec![
                    paths.overlays_dir().join(name),
                    paths.overlays_dir().join(TRANSACTIONS_DIR).join(name),
                ],
                "The translation layer is still mounted. Stop the guests using it and retry.",
            ),
        };
        if table.is_empty() {
            bail!("Cannot check mounted layers. Nothing was replaced.");
        }
        if !ferrodroid_core::guard::mounts_referencing(table, &roots).is_empty() {
            bail!("{advice}");
        }
        Ok(())
    }

    pub(crate) fn check(&self, paths: &ferrodroid_core::FerroPaths) -> Result<()> {
        let table =
            fs::read_to_string("/proc/self/mountinfo").context("cannot check mounted layers")?;
        self.check_mounts(paths, &table)?;
        if let Self::Image(name) = *self {
            let dir = paths.image_dir(name);
            if dir.try_exists()? {
                if !fs::symlink_metadata(&dir)?.is_dir() {
                    bail!("Image target must be a directory, not a link.");
                }
                // A directory exchange would discard unrelated local files.
                for entry in fs::read_dir(&dir)? {
                    let entry = entry?;
                    let allowed = matches!(
                        entry.file_name().to_str(),
                        Some(
                            "image.toml"
                                | "system.img"
                                | "vendor.img"
                                | crate::downloader::IMAGE_SOURCE_FILE
                        )
                    );
                    if !allowed || entry.file_type()?.is_dir() {
                        bail!(
                            "The image directory contains other files. Use a new image name to preserve them."
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn publish(
        &self,
        paths: &ferrodroid_core::FerroPaths,
        tx: Transaction,
    ) -> Result<()> {
        let lock = fs::File::open(&paths.data_root)?;
        lock.try_lock().context("a guest is mounting its layers or another publish is in progress, retry the installation")?;
        self.check(paths)?;
        tx.publish()
    }
}

#[cfg(test)]
mod mount_tests {
    use super::*;
    #[test]
    fn loop_mounts_and_overlay_lowers_block_only_affected_layers() {
        let paths = ferrodroid_core::FerroPaths::from_root("/data", "/run/fd");
        let table = "10 1 0:1 / /run/fd/base-images/android/system-ro ro - ext4 /dev/loop1 ro\n11 1 0:2 / /rootfs rw - overlay overlay rw,lowerdir=/data/overlays/libhoudini:/ro\n";
        assert!(Layer::Image("android").check_mounts(&paths, table).is_err());
        assert!(Layer::Image("android2").check_mounts(&paths, table).is_ok());
        assert!(
            Layer::Translation("libhoudini")
                .check_mounts(&paths, table)
                .is_err()
        );
        assert!(
            Layer::Translation("libndk_translation")
                .check_mounts(&paths, table)
                .is_ok()
        );
    }
}

/// What happens to the replaced tree after a successful publish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retain {
    /// Delete it (image files stay usable for running loop mounts after unlinking).
    Nothing,
    /// Keep it until the next publish, because running guests may still use it as an
    /// OverlayFS lower layer, which must not change underneath them.
    Previous,
}

/// An exclusive update of `<parent>/<name>`. Dropping it releases the lock; unfinished
/// work is cleaned up by the next [`Transaction::begin`].
pub(crate) struct Transaction {
    target: PathBuf,
    work: PathBuf,
    retain: Retain,
    _lock: fs::File,
}

impl Transaction {
    /// Locks the work area of `name`, restores a tree that an interrupted publish moved
    /// aside and removes leftovers of interrupted runs (except resumable downloads).
    pub(crate) fn begin(parent: &Path, name: &str, retain: Retain) -> Result<Self> {
        validate_name_component("name", name).map_err(|msg| anyhow!(msg))?;
        let root = parent.join(TRANSACTIONS_DIR);
        let work = root.join(name);
        for dir in [&root, &work] {
            match fs::create_dir(dir) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(err).with_context(|| format!("failed to create {}", dir.display()));
                }
            }
            if !fs::symlink_metadata(dir)?.is_dir() {
                bail!("{} must be a real directory, not a link", dir.display());
            }
        }
        let lock =
            fs::File::open(&work).with_context(|| format!("failed to open {}", work.display()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                bail!("another download or install of `{name}` is already running")
            }
            Err(fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("failed to lock {}", work.display()));
            }
        }
        let tx = Self {
            target: parent.join(name),
            work,
            retain,
            _lock: lock,
        };
        tx.recover()?;
        Ok(tx)
    }

    fn recover(&self) -> Result<()> {
        let previous = self.work.join(PREVIOUS);
        if !exists(&self.target)? && exists(&previous)? {
            fs::rename(&previous, &self.target).with_context(|| {
                format!(
                    "failed to restore {} from {} after an interrupted update",
                    self.target.display(),
                    previous.display()
                )
            })?;
            sync_dir(self.parent());
            tracing::warn!(
                "restored {} after an interrupted update",
                self.target.display()
            );
            println!(
                "Restored the previous {} after an interrupted update.",
                self.target.display()
            );
        }
        for leftover in [DISCARD, STAGING, EXTRACT] {
            remove_tree(&self.work.join(leftover))?;
        }
        if self.retain == Retain::Nothing {
            self.discard(&previous)?;
        }
        Ok(())
    }

    /// Cache directory for downloads; files in it survive failed attempts for resuming.
    pub(crate) fn downloads_dir(&self) -> Result<PathBuf> {
        let dir = self.work.join(DOWNLOADS);
        fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
        Ok(dir)
    }

    /// Deletes cached downloads other than `keep` (stale builds that will never resume).
    pub(crate) fn prune_downloads(&self, keep: &[String]) -> Result<()> {
        let dir = self.downloads_dir()?;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if keep.iter().any(|k| name.to_str() == Some(k.as_str())) {
                continue;
            }
            remove_tree(&entry.path())?;
        }
        Ok(())
    }

    /// A new, empty directory for raw archive contents.
    pub(crate) fn fresh_extract_dir(&self) -> Result<PathBuf> {
        self.fresh_dir(EXTRACT)
    }

    /// A new, empty directory that becomes the published tree.
    pub(crate) fn fresh_staging_dir(&self) -> Result<PathBuf> {
        self.fresh_dir(STAGING)
    }

    fn fresh_dir(&self, label: &str) -> Result<PathBuf> {
        let dir = self.work.join(label);
        remove_tree(&dir)?;
        fs::create_dir(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
        Ok(dir)
    }

    fn parent(&self) -> &Path {
        self.target.parent().unwrap_or(Path::new("."))
    }

    /// Moves `dir` out of the way atomically, then deletes it.
    fn discard(&self, dir: &Path) -> Result<()> {
        if !exists(dir)? {
            return Ok(());
        }
        let discard = self.work.join(DISCARD);
        remove_tree(&discard)?;
        fs::rename(dir, &discard)
            .with_context(|| format!("failed to move {} aside", dir.display()))?;
        remove_tree(&discard)
    }

    /// Replaces the published tree with the staged one. On error the previously published
    /// tree is in place (or, after a crash, restored by the next `begin`).
    pub(crate) fn publish(self) -> Result<()> {
        let staging = self.work.join(STAGING);
        let previous = self.work.join(PREVIOUS);
        if !fs::symlink_metadata(&staging)?.is_dir() {
            bail!("staged tree {} is missing", staging.display());
        }
        // An older retained generation is no longer needed once a new one is published.
        self.discard(&previous)?;

        if !exists(&self.target)? {
            fs::rename(&staging, &self.target).with_context(|| {
                format!(
                    "failed to publish {} as {}",
                    staging.display(),
                    self.target.display()
                )
            })?;
            sync_dir(self.parent());
        } else if exchange(&staging, &self.target).with_context(|| {
            format!(
                "failed to swap {} into place; the installed version was left unchanged",
                self.target.display()
            )
        })? {
            sync_dir(self.parent());
            sync_dir(&self.work);
            if crashpoint("publish-exchanged") {
                bail!("injected crash after swapping {}", self.target.display());
            }
            if let Err(err) = fs::rename(&staging, &previous) {
                tracing::warn!(
                    "published {}, but the replaced version in {} could not be moved: {err}",
                    self.target.display(),
                    staging.display()
                );
            }
        } else {
            fs::rename(&self.target, &previous).with_context(|| {
                format!(
                    "failed to move the installed {} aside; it was left unchanged",
                    self.target.display()
                )
            })?;
            sync_dir(self.parent());
            sync_dir(&self.work);
            if crashpoint("publish-moved-aside") {
                bail!(
                    "injected crash after moving {} aside",
                    self.target.display()
                );
            }
            let published = if test_hooks::injected("publish-rename-fails") {
                Err(std::io::Error::other("injected publish failure"))
            } else {
                fs::rename(&staging, &self.target)
            };
            if let Err(err) = published {
                return match fs::rename(&previous, &self.target) {
                    Ok(()) => {
                        sync_dir(self.parent());
                        Err(anyhow!(err).context(format!(
                            "publishing {} failed; the previous version was restored",
                            self.target.display()
                        )))
                    }
                    Err(restore_err) => Err(anyhow!(err).context(format!(
                        "publishing {} failed and restoring the previous version also failed \
                         ({restore_err}); it is preserved at {} and restored by the next \
                         download or install",
                        self.target.display(),
                        previous.display()
                    ))),
                };
            }
            sync_dir(self.parent());
        }

        if crashpoint("publish-done") {
            bail!("injected crash after publishing {}", self.target.display());
        }
        if self.retain == Retain::Nothing
            && let Err(err) = self.discard(&previous)
        {
            tracing::warn!(
                "published {}, but cleanup failed: {err:#}",
                self.target.display()
            );
        }
        for leftover in [DOWNLOADS, EXTRACT, STAGING] {
            if let Err(err) = remove_tree(&self.work.join(leftover)) {
                tracing::warn!(
                    "published {}, but cleanup failed: {err:#}",
                    self.target.display()
                );
            }
        }
        Ok(())
    }
}

impl Drop for Transaction {
    /// Removes unfinished work (a staged tree can be gigabytes) but keeps resumable
    /// downloads and the retained previous tree.
    fn drop(&mut self) {
        for leftover in [STAGING, EXTRACT, DISCARD] {
            if let Err(err) = remove_tree(&self.work.join(leftover)) {
                tracing::warn!("{err:#}");
            }
        }
    }
}

/// Atomically exchanges two paths. Returns `Ok(false)` when the filesystem or platform does
/// not support it.
fn exchange(a: &Path, b: &Path) -> Result<bool> {
    if test_hooks::injected("no-exchange") {
        return Ok(false);
    }
    exchange_paths(a, b)
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn exchange_paths(a: &Path, b: &Path) -> Result<bool> {
    use nix::errno::Errno;
    use nix::fcntl::{RenameFlags, renameat2};
    match renameat2(None, a, None, b, RenameFlags::RENAME_EXCHANGE) {
        Ok(()) => Ok(true),
        Err(Errno::EINVAL | Errno::ENOSYS | Errno::EOPNOTSUPP) => Ok(false),
        Err(errno) => Err(std::io::Error::from(errno).into()),
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn exchange_paths(_a: &Path, _b: &Path) -> Result<bool> {
    Ok(false)
}

/// `true` when something (including a dangling symlink) exists at `path`.
fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

fn remove_tree(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    };
    let removed = if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    removed.with_context(|| format!("failed to remove {}", path.display()))
}

/// Failure injection for tests; always inactive in normal builds.
pub(crate) mod test_hooks {
    #[cfg(test)]
    thread_local! {
        static ACTIVE: std::cell::RefCell<Vec<&'static str>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    #[cfg(test)]
    pub(crate) fn injected(name: &str) -> bool {
        ACTIVE.with(|active| active.borrow().contains(&name))
    }

    #[cfg(not(test))]
    pub(crate) fn injected(_name: &str) -> bool {
        false
    }

    /// Activates `name` on this thread until the guard is dropped.
    #[cfg(test)]
    pub(crate) fn inject(name: &'static str) -> InjectGuard {
        ACTIVE.with(|active| active.borrow_mut().push(name));
        InjectGuard(name)
    }

    #[cfg(test)]
    pub(crate) struct InjectGuard(&'static str);

    #[cfg(test)]
    impl Drop for InjectGuard {
        fn drop(&mut self) {
            ACTIVE.with(|active| active.borrow_mut().retain(|n| *n != self.0));
        }
    }
}
