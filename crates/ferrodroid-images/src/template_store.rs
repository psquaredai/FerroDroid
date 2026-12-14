mod installation;
use crate::game_profile::{self, GameProfile, game_profiles};
use crate::instance_store::{
    InstanceStore, StagingDir, copy_tree_reflink, crashpoint, lock_dir, sanitize_name, sync_dir,
    sync_filesystem, unique_suffix, validate_id, write_file_atomic,
};
use anyhow::{Context, Result, bail};
use ferrodroid_core::FerroPaths;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Maximum length of an Android package name accepted by `rebase_instance`.
const MAX_PACKAGE_LEN: usize = 255;

/// Hidden directories in an instance directory that hold paths a rebase already committed to
/// deleting. Only shadowed copies and caches are ever moved there.
const REBASE_TRASH_PREFIX: &str = ".rebase-trash-";

/// Hidden name of a previous template version that was moved aside while it is replaced.
fn backup_prefix(id: &str) -> String {
    format!(".{id}.old-")
}

/// Hidden name of a previous template version that a newer or deleted template superseded.
/// Retired versions are kept on disk for the user but are never restored automatically.
fn retired_name(id: &str) -> String {
    format!(".{id}.retired-{}", unique_suffix())
}

/// Metadata describing a reusable Read-Only `/data` Game-Template (e.g. "epic7-base").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateManifest {
    pub name: String,
    pub description: String,
    pub source_instance: String,
    pub base_image: String,
    pub sanitized_identity: bool,
    /// Present only on fresh APK-only layers. An old capture is never inferred
    /// to be a clean installation from its name or sanitization flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer_sha256: Option<String>,
    /// Set from the staged APK, independent of the user-chosen template name.
    #[serde(default)]
    pub game_packages: Vec<String>,
    pub data_base: PathBuf,
}

/// Paths are derived from reviewed package names, never from the template manifest.
fn private_path(base: &Path, rel: PathBuf, paths: &mut Vec<PathBuf>) -> Result<()> {
    // Android may alias user/0 to data, which we already process separately.
    if rel.starts_with("user/0")
        && ancestors_are_real_dirs(base, Path::new("user/0"))?
        && fs::read_link(base.join("user/0"))
            .is_ok_and(|to| to == Path::new("/data/data") || to == Path::new("../data"))
    {
        return Ok(());
    }
    if !ancestors_are_real_dirs(base, &rel)? {
        bail!("unsafe parent of guest data {}", rel.display());
    }
    match base.join(&rel).symlink_metadata() {
        Ok(meta) if meta.is_dir() || meta.is_file() => paths.push(rel),
        Ok(_) => bail!("unsafe guest data {}", rel.display()),
        Err(err) if err.kind() == ErrorKind::NotFound => (),
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

fn collect_private_assets(
    base: &Path,
    game: &GameProfile,
    root: &Path,
    rel: &Path,
    paths: &mut Vec<PathBuf>,
) -> Result<()> {
    for entry in fs::read_dir(base.join(root).join(rel))? {
        let entry = entry?;
        let child = rel.join(entry.file_name());
        let kind = entry.file_type()?;
        if !kind.is_dir() && !kind.is_file() {
            bail!("unsafe {} data {}", game.name, child.display());
        }
        if !game.is_asset(&child, kind.is_dir()) {
            paths.push(root.join(child));
        } else if kind.is_dir() {
            collect_private_assets(base, game, root, &child, paths)?;
        }
    }
    Ok(())
}

/// Used both on the unpublished copy and for first-boot masks on older templates.
pub fn guest_private_paths(base: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for game in game_profiles() {
        for parent in ["data", "user/0", "user_de/0", "media/0/Android/media"] {
            private_path(base, Path::new(parent).join(&game.package), &mut paths)?;
        }
        let external = game.external();
        if let Some(private) = &game.private_external {
            for rel in private {
                private_path(base, external.join(rel), &mut paths)?;
            }
        } else if game.shared.is_empty() {
            private_path(base, external, &mut paths)?;
        } else {
            if !ancestors_are_real_dirs(base, &external)? {
                bail!("unsafe parent of {} data", game.name);
            }
            if let Some(meta) = contained_meta(base, &external)? {
                if !meta.is_dir() {
                    bail!("unsafe {} data directory", game.name);
                }
                collect_private_assets(base, game, &external, Path::new(""), &mut paths)?;
            }
        }
    }
    Ok(paths)
}

impl TemplateManifest {
    pub fn games(&self) -> impl Iterator<Item = &'static GameProfile> + '_ {
        game_profiles()
            .iter()
            .filter(|g| self.game_packages.contains(&g.package))
    }

    pub fn single_game(&self) -> Option<&'static GameProfile> {
        let mut games = self.games();
        let first = games.next()?;
        games.next().is_none().then_some(first)
    }

    pub fn read_for_base(base: &Path) -> Result<Self> {
        let parent = base.parent().context("missing template directory")?;
        let id = parent
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid template name")?;
        validate_id(id)?;
        Self::read_checked(&parent.join("template.toml"), id)
    }

    /// Reads a manifest that must be a regular file, never a symlink.
    fn read_checked(path: &Path, id: &str) -> Result<Self> {
        let meta = path
            .symlink_metadata()
            .with_context(|| format!("failed to read {}", path.display()))?;
        if !meta.is_file() {
            bail!(
                "template manifest {} is not a regular file; refusing to follow it",
                path.display()
            );
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let manifest: TemplateManifest = toml::from_str(&raw)
            .with_context(|| format!("invalid template manifest {}", path.display()))?;
        if manifest.name != id {
            bail!(
                "template manifest {} stores name `{}` instead of `{id}`",
                path.display(),
                manifest.name
            );
        }
        if let Some(hash) = &manifest.installer_sha256
            && (hash.len() != 64
                || !hash.bytes().all(|b| b.is_ascii_hexdigit())
                || !manifest.sanitized_identity
                || manifest.game_packages.len() != 1
                || validate_id(&manifest.source_instance).is_err())
        {
            bail!("Invalid installation manifest for `{id}`");
        }
        Ok(manifest)
    }
}

#[derive(Debug, Clone, Default)]
pub struct RebaseSummary {
    pub removed_paths: Vec<PathBuf>,
    pub reclaimed_bytes: u64,
}

/// Files inside `/data` that tie a captured template to one specific device/account identity.
/// Stripping these when capturing a Game-Template ensures every spawned instance gets its own
/// unique Android SSAID and clean account login while keeping all APKs & GBs of game assets intact.
const IDENTITY_RELATIVE_PATHS: &[&str] = &[
    "system/users/0/settings_ssaid.xml",
    "system_ce/0/accounts_ce.db",
    "system_ce/0/accounts_ce.db-journal",
    "system_ce/0/accounts_ce.db-wal",
    "system_ce/0/accounts_ce.db-shm",
    "system_de/0/accounts_de.db",
    "system_de/0/accounts_de.db-journal",
    "system_de/0/accounts_de.db-wal",
    "system_de/0/accounts_de.db-shm",
    "misc/adb/adb_keys",
    "property/persistent_properties",
];

#[derive(Debug, Clone)]
pub struct TemplateStore {
    paths: FerroPaths,
}

impl TemplateStore {
    pub fn new(paths: FerroPaths) -> Self {
        Self { paths }
    }

    pub fn list(&self) -> Result<Vec<TemplateManifest>> {
        let dir = self.paths.templates_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        // Restore templates whose update was interrupted. Listing must still work for users
        // who cannot write the templates directory, so failures are only logged.
        match self.lock() {
            Ok(_lock) => self.recover_all_locked(),
            Err(err) => tracing::warn!("cannot check templates for interrupted updates: {err:#}"),
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            // Skips hidden staging/backup directories and anything that is not a valid ID.
            let Some(dir_name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_id(&dir_name).is_err() {
                continue;
            }
            let manifest_path = entry.path().join("template.toml");
            if manifest_path.symlink_metadata().is_ok() {
                let base = entry.path().join("data-base");
                match TemplateManifest::read_checked(&manifest_path, &dir_name) {
                    // A linked data-base is never used; a missing one stays listed so the
                    // broken template can still be found and deleted.
                    Ok(_) if base.symlink_metadata().is_ok_and(|m| !m.is_dir()) => {
                        tracing::warn!(
                            "ignoring template `{dir_name}`: {} is not a real directory",
                            base.display()
                        )
                    }
                    Ok(mut m) => {
                        // Older manifests (including has_raid) predate game_packages.
                        // Inspect the actual APK tree, never the serialized data_base path.
                        if m.game_packages.is_empty()
                            && base.symlink_metadata().is_ok_and(|m| m.is_dir())
                        {
                            m.game_packages = installed_games(&base).unwrap_or_default();
                        }
                        out.push(m)
                    }
                    Err(err) => tracing::warn!("ignoring template `{dir_name}`: {err:#}"),
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Returns the manifest of a usable template: a real directory with a regular manifest
    /// and a real `data-base` directory. An interrupted update is restored first.
    pub fn get(&self, name: &str) -> Result<TemplateManifest> {
        let id = sanitize_name(name)?;
        let _lock = self.lock()?;
        self.recover_locked(&id)?;
        self.validated_layout(&id)
    }

    /// Runs `action` with the template's `data-base` directory while holding the template
    /// lock, so no capture, recovery, deletion or rebase can publish, move or remove the
    /// template until `action` returns.
    ///
    /// Before `action` runs, an interrupted update is restored and the layout is validated:
    /// the template directory and `data-base` must be real directories and `template.toml` a
    /// regular file naming this template. The path handed to `action` is always the
    /// canonical layout path below the templates directory; the `data_base` stored in the
    /// manifest is never trusted.
    ///
    /// `action` must not call other `TemplateStore` methods: the lock is not reentrant and
    /// such a call would wait forever.
    pub fn with_data_base<T>(
        &self,
        id: &str,
        action: impl FnOnce(&Path) -> Result<T>,
    ) -> Result<T> {
        let id = sanitize_name(id)?;
        let _lock = self.lock()?;
        self.recover_locked(&id)?;
        self.validated_layout(&id)?;
        action(&self.paths.template_data_base(&id))
    }

    /// Requires the template lock.
    fn validated_layout(&self, id: &str) -> Result<TemplateManifest> {
        let dir = self.paths.template_dir(id);
        match dir.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => bail!(
                "template path {} is not a real directory; refusing to use it",
                dir.display()
            ),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                bail!("game template `{id}` does not exist")
            }
            Err(err) => {
                return Err(err).with_context(|| format!("failed to inspect {}", dir.display()));
            }
        }
        let manifest = TemplateManifest::read_checked(&self.paths.template_manifest_path(id), id)?;
        let base = self.paths.template_data_base(id);
        match base.symlink_metadata() {
            Ok(meta) if meta.is_dir() => Ok(manifest),
            Ok(_) => bail!(
                "data-base of template `{id}` at {} is not a real directory; refusing to use it",
                base.display()
            ),
            Err(err) => Err(err).with_context(|| {
                format!(
                    "template `{id}` has no usable data-base directory at {}",
                    base.display()
                )
            }),
        }
    }

    /// Captures a stopped instance's `/data` directory into a reusable Read-Only Game-Template.
    ///
    /// Typical workflow (e.g. Epic Seven):
    /// 1. Boot a standalone setup instance (`e7-master`), install Epic Seven, let it finish
    ///    downloading all 8 GB of in-game assets up to the login screen, then stop `e7-master`.
    /// 2. Run `ferrodroid template capture epic7-base --from e7-master`.
    /// 3. Spawn 4+ instances with `--template epic7-base`: all 4 share the single 8 GB `data-base`
    ///    via OverlayFS (disk + Linux RAM Page Cache!) and only store tiny per-account diffs.
    ///
    /// Only standalone instances can be captured: an instance derived from a template keeps
    /// just its delta in `data-upper`, and merged capture is not supported yet.
    ///
    /// The template is assembled in a hidden staging directory on the templates filesystem
    /// and only published after the copy and identity sanitization succeeded and the copy was
    /// flushed to disk. With `overwrite`, the previous template is moved aside and restored if
    /// publishing fails, so a failed capture never loses the existing template. If the
    /// process dies between moving the old version aside and publishing the new one, the next
    /// [`TemplateStore::get`], [`TemplateStore::list`] or capture restores the old version.
    ///
    /// `sanitize_identity` is the default. Passing `false` is the explicit opt-in that keeps
    /// the source's accounts in the template, so every guest without its own copy sees them.
    pub fn capture_from_instance(
        &self,
        template_name: &str,
        source_instance_id: &str,
        base_image: &str,
        description: &str,
        sanitize_identity: bool,
        overwrite: bool,
    ) -> Result<TemplateManifest> {
        let tpl_id = sanitize_name(template_name)?;
        validate_id(source_instance_id)?;
        if source_instance_id == crate::PLAY_STORE {
            bail!("Use Game library to import APKs. Capturing play-store would copy private data.");
        }
        self.ensure_standalone_source(source_instance_id)?;

        let src_data = self.paths.instance_data_dir(source_instance_id);
        match src_data.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            _ => bail!(
                "source instance `{source_instance_id}` has no standalone /data directory at {}",
                src_data.display()
            ),
        }

        let tpl_dir = self.paths.template_dir(&tpl_id);
        {
            // An interrupted earlier update must not look like a missing template, or this
            // capture would publish next to the orphaned previous version.
            let _lock = self.lock()?;
            self.recover_locked(&tpl_id)?;
        }
        let replace_existing = match tpl_dir.symlink_metadata() {
            Ok(_) if !overwrite => {
                bail!("template `{tpl_id}` already exists (pass --overwrite to update it)");
            }
            Ok(meta) if !meta.is_dir() => bail!(
                "template path {} is not a real directory; refusing to replace it",
                tpl_dir.display()
            ),
            Ok(_) => true,
            Err(err) if err.kind() == ErrorKind::NotFound => false,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to inspect {}", tpl_dir.display()));
            }
        };

        let mut manifest = TemplateManifest {
            name: tpl_id.clone(),
            description: description.to_string(),
            source_instance: source_instance_id.to_string(),
            base_image: base_image.to_string(),
            sanitized_identity: sanitize_identity,
            installer_sha256: None,
            game_packages: vec![],
            data_base: self.paths.template_data_base(&tpl_id),
        };
        let staging = self.stage_capture(&mut manifest)?;
        let _lock = self.lock()?;
        if replace_existing {
            if self.validated_layout(&tpl_id)?.installer_sha256.is_some() {
                bail!("Update this installation through Game library.");
            }
            match tpl_dir.symlink_metadata() {
                Ok(meta) if meta.is_dir() => {}
                _ => bail!(
                    "template {} changed during the capture; nothing was published",
                    tpl_dir.display()
                ),
            }
            let backup = self.paths.templates_dir().join(format!(
                "{}{}",
                backup_prefix(&tpl_id),
                unique_suffix()
            ));
            replace_dir(staging, &tpl_dir, &backup)?;
        } else {
            staging.publish(&tpl_dir)?;
            sync_dir(&self.paths.templates_dir());
        }
        Ok(manifest)
    }

    fn stage_capture(&self, manifest: &mut TemplateManifest) -> Result<StagingDir> {
        let tpl_id = &manifest.name;
        let src_data = self.paths.instance_data_dir(&manifest.source_instance);
        let staging = StagingDir::create(&self.paths.templates_dir(), tpl_id)?;
        let staged_data_base = self.relocate(
            tpl_id,
            &self.paths.template_data_base(tpl_id),
            staging.path(),
        )?;
        fs::create_dir_all(&staged_data_base)
            .with_context(|| format!("failed to create {}", staged_data_base.display()))?;
        copy_tree_reflink(&src_data, &staged_data_base).with_context(|| {
            format!("capturing template `{tpl_id}` failed; nothing was published")
        })?;

        if manifest.sanitized_identity {
            sanitize_template_identity(&staged_data_base).with_context(|| {
                format!(
                    "identity sanitization of template `{tpl_id}` failed; nothing was published"
                )
            })?;
        }

        manifest.game_packages = installed_games(&staged_data_base)?;
        let raw = toml::to_string_pretty(manifest)?;
        let staged_manifest = self.relocate(
            tpl_id,
            &self.paths.template_manifest_path(tpl_id),
            staging.path(),
        )?;
        write_file_atomic(&staged_manifest, raw.as_bytes())?;
        sync_filesystem(staging.path()).with_context(|| {
            format!("capturing template `{tpl_id}` failed; nothing was published")
        })?;
        if crashpoint("capture-staged") {
            std::mem::forget(staging);
            bail!("injected crash after staging template `{tpl_id}`");
        }

        Ok(staging)
    }

    /// Restores template `name` if an update was interrupted after the previous version was
    /// moved aside and before the new version was published. Returns whether it restored
    /// anything. Nothing is deleted: when several complete previous versions exist, or one
    /// cannot be read, the choice is left to the user. If the template is present, versions
    /// left behind by an earlier update are retired so they can never be restored.
    pub fn recover_interrupted(&self, name: &str) -> Result<bool> {
        let id = sanitize_name(name)?;
        let _lock = self.lock()?;
        self.recover_locked(&id)
    }

    /// Serializes publication, replacement, recovery, deletion and rebases of templates
    /// across threads and processes.
    fn lock(&self) -> Result<fs::File> {
        lock_dir(&self.paths.templates_dir())
    }

    /// Requires the template lock.
    fn recover_locked(&self, id: &str) -> Result<bool> {
        let target = self.paths.template_dir(id);
        match target.symlink_metadata() {
            Ok(_) => {
                // A moved-aside version next to a valid template was superseded by it (a
                // crash after publishing the new version). Retire it so that deleting the
                // live template later can never resurrect it.
                if self.validated_layout(id).is_ok()
                    && let Err(err) = self.retire_backups(id)
                {
                    tracing::warn!("{err:#}");
                }
                return Ok(false);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("failed to inspect {}", target.display()));
            }
        }
        let candidates = self.complete_backups(id)?;
        match candidates.as_slice() {
            [] => Ok(false),
            [only] => {
                fs::rename(only, &target).with_context(|| {
                    format!(
                        "template `{id}` is missing after an interrupted update; restoring {} failed",
                        only.display()
                    )
                })?;
                sync_dir(&self.paths.templates_dir());
                tracing::warn!(
                    "restored template `{id}` from {} after an interrupted update",
                    only.display()
                );
                Ok(true)
            }
            many => bail!(
                "template `{id}` is missing after an interrupted update and {} previous versions \
                 exist ({}); rename the one to keep to {}. Nothing was changed.",
                many.len(),
                many.iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                target.display()
            ),
        }
    }

    /// Requires the template lock. Recovers every template that has a moved-aside version
    /// but no live directory, and retires superseded versions next to a valid template.
    /// Failures are logged; nothing is deleted.
    fn recover_all_locked(&self) {
        let dir = self.paths.templates_dir();
        let Ok(entries) = fs::read_dir(&dir) else {
            return;
        };
        let mut ids: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_owned))
            .filter_map(|n| {
                let (id, _) = n.strip_prefix('.')?.split_once(".old-")?;
                validate_id(id).ok().map(|()| id.to_string())
            })
            .collect();
        ids.sort();
        ids.dedup();
        for id in ids {
            if let Err(err) = self.recover_locked(&id) {
                tracing::warn!("{err:#}");
            }
        }
    }

    /// Requires the template lock. Every moved-aside version of `id`, complete or not.
    /// Symlinks are never returned.
    fn backups(&self, id: &str) -> Result<Vec<PathBuf>> {
        let dir = self.paths.templates_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", dir.display()));
            }
        };
        let prefix = backup_prefix(id);
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("failed to read {}", dir.display()))?;
            if !entry.file_name().to_string_lossy().starts_with(&prefix) {
                continue;
            }
            let file_type = entry
                .file_type()
                .with_context(|| format!("failed to inspect {}", entry.path().display()))?;
            if file_type.is_dir() {
                out.push(entry.path());
            } else {
                tracing::warn!(
                    "ignoring {}: a previous template version must be a real directory",
                    entry.path().display()
                );
            }
        }
        out.sort();
        Ok(out)
    }

    /// Requires the template lock. Renames every moved-aside version of `id` to a retired
    /// name. The data stays on disk for the user, but recovery never restores it.
    fn retire_backups(&self, id: &str) -> Result<()> {
        let dir = self.paths.templates_dir();
        let mut retired = false;
        for backup in self.backups(id)? {
            let to = dir.join(retired_name(id));
            fs::rename(&backup, &to).with_context(|| {
                format!(
                    "failed to retire the previous version {} of template `{id}`",
                    backup.display()
                )
            })?;
            tracing::warn!(
                "retired superseded version of template `{id}` to {}; remove it when no longer needed",
                to.display()
            );
            retired = true;
        }
        if retired {
            sync_dir(&dir);
        }
        Ok(())
    }

    /// Requires the template lock. Moved-aside versions of `id` that still have a real
    /// `data-base` directory and a regular manifest naming `id`. A version whose removal
    /// started has no manifest any more and is never restored. A version that cannot be
    /// inspected or read is an error, not a missing candidate.
    fn complete_backups(&self, id: &str) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for path in self.backups(id)? {
            let base = path.join("data-base");
            match base.symlink_metadata() {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    tracing::warn!(
                        "ignoring {}: its data-base is not a real directory",
                        path.display()
                    );
                    continue;
                }
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed to inspect {}", base.display()));
                }
            }
            let manifest = path.join("template.toml");
            match manifest.symlink_metadata() {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => {
                    tracing::warn!(
                        "ignoring {}: its manifest is not a regular file",
                        path.display()
                    );
                    continue;
                }
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed to inspect {}", manifest.display()));
                }
            }
            TemplateManifest::read_checked(&manifest, id).with_context(|| {
                format!(
                    "cannot tell whether {} is a complete previous version of template `{id}`; \
                     nothing was changed",
                    path.display()
                )
            })?;
            out.push(path);
        }
        Ok(out)
    }

    /// Deletes a template that no instance uses. Derived guests keep only their delta in
    /// `data-upper` and cannot boot without the template, so a template with dependents is
    /// refused even if the caller skipped its own check. Previous versions left behind by
    /// interrupted updates are retired first, so the deleted template can never be restored
    /// from them. The directory is renamed to a hidden name before its files are removed,
    /// so an interrupted removal never leaves a partial template in use.
    pub fn delete(&self, name: &str) -> Result<()> {
        let id = sanitize_name(name)?;
        let lock = self.lock()?;
        self.recover_locked(&id)?;
        let dir = self.paths.template_dir(&id);
        let meta = match dir.symlink_metadata() {
            Ok(meta) => meta,
            Err(_) => bail!("template `{id}` does not exist"),
        };
        if !meta.is_dir() {
            bail!(
                "template path {} is not a real directory; refusing to delete it",
                dir.display()
            );
        }
        let dependents = ferrodroid_core::guard::template_dependents(&self.paths, &id)
            .with_context(|| format!("cannot delete template `{id}`"))?;
        if !dependents.is_empty() {
            bail!(
                "cannot delete template `{id}`: it is used by {}. Delete those instances \
                 first. Nothing was changed.",
                dependents
                    .iter()
                    .map(|d| format!("`{d}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        self.retire_backups(&id)
            .with_context(|| format!("cannot delete template `{id}`; it was left in place"))?;
        let doomed = self
            .paths
            .templates_dir()
            .join(format!(".{id}.deleting-{}", unique_suffix()));
        fs::rename(&dir, &doomed).with_context(|| {
            format!(
                "failed to delete template {}; it was left unchanged",
                dir.display()
            )
        })?;
        sync_dir(&self.paths.templates_dir());
        drop(lock);
        fs::remove_dir_all(&doomed).with_context(|| {
            format!(
                "template `{id}` was removed, but deleting its files at {} failed",
                doomed.display()
            )
        })
    }

    /// After patching a master Game-Template (e.g. a big Epic Seven update), derived instances
    /// may have older shadowed copies of APKs or heavy assets sitting in their `data-upper`.
    ///
    /// `rebase_instance` removes shadowed APK/OBB/asset copies for the specified package names
    /// from `data-upper` so the instance immediately sees the fresh `data-base` patch, while
    /// **preserving** the guest's own data, sign-ins and saves:
    ///
    /// * The instance must be derived from a template that is present and valid (an
    ///   interrupted template update is restored first). Otherwise nothing is removed. The
    ///   template lock is held throughout, so the template cannot be replaced or deleted
    ///   while its guests are pruned against it.
    /// * A guest APK directory is only removed when the template ships the package with a
    ///   real, non-empty `base.apk`. A guest-only app is never removed, because Android would
    ///   otherwise drop the app together with its data.
    /// * In OBB, RAID assets and Epic Seven `gameres` directories, a guest file is only removed when the
    ///   template has a regular file at the same path, and a non-empty guest file is never
    ///   replaced by an empty one. Guest-only files, symlinks and OverlayFS whiteouts stay;
    ///   a directory is removed only once it is empty and the template has it too.
    /// * App data (`/data/data/<pkg>` apart from caches) and generic
    ///   `Android/data/<pkg>/files` directories, which can hold saves or sign-ins, are never
    ///   touched.
    /// * Every path is moved into a hidden trash directory of the instance first and deleted
    ///   afterwards, so an interruption never leaves a half-removed directory. If that move
    ///   is impossible (for example `data-upper` on its own filesystem), the rebase stops
    ///   instead of deleting in place. The next rebase of the instance empties leftover trash.
    ///
    /// All package names are validated before anything is removed. Package directories are
    /// matched exactly (`<pkg>` or `<pkg>-<suffix>`), never by prefix, and removal never
    /// follows a symlink out of `data-upper` or into the template.
    pub fn rebase_instance(
        &self,
        instance_id: &str,
        package_names: &[String],
    ) -> Result<RebaseSummary> {
        validate_id(instance_id)?;
        let packages = validate_package_names(package_names)?;

        let cfg = InstanceStore::new(self.paths.clone())
            .load(instance_id)
            .with_context(|| format!("cannot rebase instance `{instance_id}`"))?;
        let Some(template) = cfg.data_template.as_deref() else {
            bail!(
                "instance `{instance_id}` does not use a Game-Template, so there is nothing to rebase"
            );
        };
        let upper = self.paths.instance_data_upper(instance_id);
        match upper.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => bail!(
                "data-upper of instance `{instance_id}` at {} is not a real directory",
                upper.display()
            ),
            Err(_) => bail!(
                "instance `{instance_id}` has no data-upper directory at {} (is it using a template?)",
                upper.display()
            ),
        }

        self.with_data_base(template, |lower| {
            self.rebase_files(instance_id, &upper, lower, &packages)
        })
        .with_context(|| format!("rebasing `{instance_id}` onto template `{template}` failed"))
    }

    /// The caller holds the template lock and has validated the upper and package names.
    fn rebase_files(
        &self,
        instance_id: &str,
        upper: &Path,
        lower: &Path,
        packages: &[String],
    ) -> Result<RebaseSummary> {
        let mut summary = RebaseSummary::default();
        let instance_dir = self.paths.instance_dir(instance_id);
        purge_rebase_trash(&instance_dir, &mut summary);
        let mut trash = Trash::new(instance_dir);
        let result = (|| -> Result<()> {
            for pkg in packages {
                // Only prune downloads explicitly shared by this package.
                let obb = PathBuf::from("media/0/Android/obb").join(pkg);
                prune_replaced(upper, lower, &obb, None, &mut trash, &mut summary)?;
                if let Some(game) = game_profile::by_package(pkg).filter(|g| !g.shared.is_empty()) {
                    let root = game.external();
                    prune_replaced(
                        upper,
                        lower,
                        &root,
                        Some((game, &root)),
                        &mut trash,
                        &mut summary,
                    )?;
                }

                // 2. Caches are regenerated by Android and never hold sign-ins.
                let caches = [
                    PathBuf::from("media/0/Android/data")
                        .join(pkg)
                        .join("cache"),
                    PathBuf::from("data").join(pkg).join("cache"),
                    PathBuf::from("data").join(pkg).join("code_cache"),
                    PathBuf::from("user/0").join(pkg).join("cache"),
                    PathBuf::from("user/0").join(pkg).join("code_cache"),
                ];
                for rel in caches {
                    remove_contained(upper, &rel, &mut trash, &mut summary)?;
                }

                // 3. Shadowed APK/ART directories in `/data/app/~~<rand>/<pkg>-<rand>/`
                //    or `/data/app/<pkg>-...`, only if the template ships the package.
                let app_dir = upper.join("app");
                if app_dir.symlink_metadata().is_ok_and(|m| m.is_dir())
                    && template_has_app(lower, pkg)?
                {
                    for path in matching_app_dirs(&app_dir, pkg, true)? {
                        let bytes = dir_size(&path);
                        trash.discard(&path)?;
                        summary.reclaimed_bytes += bytes;
                        summary.removed_paths.push(path);
                    }
                }
            }
            Ok(())
        })();
        trash.finish();
        result.map(|()| summary)
    }

    /// Refresh the original sanitized template and every dependent profile in one pass.
    /// An optional explicit profile list pins the set shown in the launcher's confirmation.
    pub fn update_game(
        &self,
        socket: &Path,
        name: &str,
        source: &str,
        package: &str,
        expected_profiles: &[String],
    ) -> Result<usize> {
        use ferrodroid_core::guard;
        validate_id(name)?;
        validate_id(source)?;
        validate_package_name(package)?;
        // Standalone boots do not take the template lock. Hold the daemon's guest
        // layer lock exclusively so the source cannot boot during the copy.
        let layers = fs::File::open(&self.paths.data_root)?;
        layers.try_lock().context(
            "A guest is starting or an update is already in progress. Try again shortly.",
        )?;
        let _instances = lock_dir(&self.paths.instances_dir())?;
        let _templates = self.lock()?;
        self.recover_locked(name)?;
        let mut manifest = self.validated_layout(name)?;
        if source == crate::PLAY_STORE || manifest.installer_sha256.is_some() {
            bail!("Use Game library to update APKs without capturing play-store.");
        }
        if manifest.source_instance != source || !manifest.sanitized_identity {
            bail!("Use the original standalone source of an identity-cleaned template.");
        }
        let instances = InstanceStore::new(self.paths.clone());
        let check_directory = |id: &str| -> Result<()> {
            validate_id(id)?;
            if !self.paths.instance_dir(id).symlink_metadata()?.is_dir() {
                bail!("Invalid instance directory for `{id}`.");
            }
            Ok(())
        };
        check_directory(source)?;
        let src = instances.load(source)?;
        if src.image_name != manifest.base_image || src.data_template.is_some() {
            bail!("Source `{source}` must be standalone and use the original Android image.");
        }
        let profiles = guard::template_dependents(&self.paths, name)?;
        if profiles.is_empty() {
            bail!("No profiles use `{name}`.");
        }
        if !expected_profiles.is_empty() {
            let mut expected = expected_profiles.to_vec();
            expected.sort();
            if profiles != expected {
                bail!("Profiles changed. Review the current list and try again.");
            }
        }
        for id in &profiles {
            check_directory(id)?;
            let cfg = instances.load(id)?;
            if cfg.data_template.as_deref() != Some(name)
                || cfg.image_name != manifest.base_image
                || !self
                    .paths
                    .instance_data_upper(id)
                    .symlink_metadata()?
                    .is_dir()
            {
                bail!("Profile `{id}` has incompatible storage or Android image.");
            }
        }
        let check_stopped = || guard::guard_capture(&self.paths, socket, &src, name, true);
        check_stopped()?;
        // Never trust an absolute path read from a manifest.
        manifest.data_base = self.paths.template_data_base(name);
        if !template_has_app(&manifest.data_base, package)? {
            bail!("Package `{package}` is missing from the original template.");
        }
        let staging = self.stage_capture(&mut manifest)?;
        let staged = self.relocate(name, &manifest.data_base, staging.path())?;
        if !template_has_app(&staged, package)? {
            bail!("Package `{package}` is missing from `{source}`. Nothing was published.");
        }
        if let Some(game) = game_profile::by_package(package) {
            for required in &game.required_on_update {
                let assets = game.external().join(required);
                if !contained_meta(&staged, &assets)?.is_some_and(|m| m.is_dir())
                    || fs::read_dir(staged.join(&assets))?
                        .next()
                        .transpose()?
                        .is_none()
                {
                    bail!(
                        "{} resources are missing. Finish downloading in `{source}` first.",
                        game.name
                    );
                }
            }
        }
        // The copy can take minutes. Recheck before publication. The template lock also
        // prevents a dependent guest mounting the base between publication and rebase.
        check_stopped()?;
        let backup =
            self.paths
                .templates_dir()
                .join(format!("{}{}", backup_prefix(name), unique_suffix()));
        replace_dir(staging, &self.paths.template_dir(name), &backup)?;
        let packages = [package.to_owned()];
        for (index, id) in profiles.iter().enumerate() {
            self.rebase_files(id, &self.paths.instance_data_upper(id), &manifest.data_base, &packages)
                .with_context(|| format!("Template updated, {index}/{} profiles finished. Failed at `{id}`. Keep profiles stopped and retry after fixing the error.", profiles.len()))?;
        }
        Ok(profiles.len())
    }

    fn ensure_standalone_source(&self, source_instance_id: &str) -> Result<()> {
        let cfg = InstanceStore::new(self.paths.clone())
            .load(source_instance_id)
            .with_context(|| format!("cannot capture from instance `{source_instance_id}`"))?;
        if let Some(template) = cfg.data_template {
            bail!(
                "instance `{source_instance_id}` is derived from template `{template}`; capturing \
                 derived instances is not supported yet (capture a standalone instance instead)"
            );
        }
        Ok(())
    }

    /// Maps a path of the template layout of `id` into the directory `root`.
    fn relocate(&self, id: &str, path: &Path, root: &Path) -> Result<PathBuf> {
        let rel = path
            .strip_prefix(self.paths.template_dir(id))
            .with_context(|| format!("{} is outside the template layout", path.display()))?;
        Ok(root.join(rel))
    }
}

/// Replaces the existing directory `target` with `staging` without losing data: the old
/// directory is first renamed to `backup`, and renamed back if the staged tree cannot be
/// published. A crash in between leaves `backup` complete, which
/// [`TemplateStore::recover_interrupted`] restores. The caller holds the template lock.
fn replace_dir(staging: StagingDir, target: &Path, backup: &Path) -> Result<()> {
    let parent = target.parent().unwrap_or(Path::new("."));
    fs::rename(target, backup).with_context(|| {
        format!(
            "failed to move existing {} aside; it was left unchanged",
            target.display()
        )
    })?;
    sync_dir(parent);
    if crashpoint("template-moved-aside") {
        std::mem::forget(staging);
        bail!("injected crash after moving {} aside", target.display());
    }
    match staging.publish(target) {
        Ok(()) => {
            sync_dir(parent);
            if crashpoint("template-published") {
                bail!("injected crash after publishing {}", target.display());
            }
            discard_backup(target, backup);
            Ok(())
        }
        Err(publish_err) => match fs::rename(backup, target) {
            Ok(()) => Err(publish_err.context(format!(
                "replacing {} failed; the previous version was restored",
                target.display()
            ))),
            Err(restore_err) => Err(publish_err.context(format!(
                "replacing {} failed and restoring the previous version also failed ({restore_err}); \
                 it is preserved at {}",
                target.display(),
                backup.display()
            ))),
        },
    }
}

/// Removes a replaced template version. Its manifest goes first, so a removal that is
/// interrupted halfway can never be mistaken for a complete version and restored.
fn discard_backup(target: &Path, backup: &Path) {
    match fs::remove_file(backup.join("template.toml")) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(
                "replaced {}, but the previous version at {} could not be removed: {err}",
                target.display(),
                backup.display()
            );
            return;
        }
    }
    if let Err(err) = fs::remove_dir_all(backup) {
        tracing::warn!(
            "replaced {}, but failed to remove the previous version at {}: {err}",
            target.display(),
            backup.display()
        );
    }
}

/// Validates every package name before any destructive operation. Blank entries are ignored
/// and duplicates are collapsed.
fn validate_package_names(package_names: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for raw in package_names {
        let pkg = raw.trim();
        if pkg.is_empty() {
            continue;
        }
        validate_package_name(pkg)?;
        if !out.iter().any(|p| p == pkg) {
            out.push(pkg.to_string());
        }
    }
    Ok(out)
}

/// Accepts Java-style Android package names: dot-separated segments, each starting with an
/// ASCII letter followed by ASCII letters, digits or `_`.
pub fn validate_package_name(pkg: &str) -> Result<()> {
    if pkg.len() > MAX_PACKAGE_LEN {
        bail!("package name `{pkg}` is longer than {MAX_PACKAGE_LEN} characters");
    }
    let valid = pkg.split('.').all(|seg| {
        let mut chars = seg.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    });
    if !valid {
        bail!("invalid Android package name `{pkg}`");
    }
    Ok(())
}

/// Returns `Ok(false)` when an existing ancestor of `base/rel` (below `base`) is a symlink, so
/// following `rel` could leave `base`. Missing ancestors are fine: nothing exists to remove.
fn ancestors_are_real_dirs(base: &Path, rel: &Path) -> Result<bool> {
    let Some(parent) = rel.parent() else {
        return Ok(true);
    };
    let mut current = base.to_path_buf();
    for component in parent.components() {
        current.push(component);
        match current.symlink_metadata() {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => return Ok(false),
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(true),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to inspect {}", current.display()));
            }
        }
    }
    Ok(true)
}

/// Metadata of `base/rel` reached without following a symlink, or `None` if it is missing
/// or behind a symlinked or non-directory ancestor.
fn contained_meta(base: &Path, rel: &Path) -> Result<Option<fs::Metadata>> {
    if !ancestors_are_real_dirs(base, rel)? {
        return Ok(None);
    }
    let path = base.join(rel);
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

/// Removes guest copies below `upper/rel` that the template replaces. A regular guest file
/// goes only when `lower` has a regular file at the same path that is not an empty stand-in
/// for a non-empty guest file. Guest-only entries, symlinks and whiteouts stay. A directory
/// is removed only after it became empty and only when the template has that directory.
fn prune_replaced(
    upper: &Path,
    lower: &Path,
    rel: &Path,
    assets: Option<(&GameProfile, &Path)>,
    trash: &mut Trash,
    summary: &mut RebaseSummary,
) -> Result<()> {
    let Some(guest) = contained_meta(upper, rel)? else {
        return Ok(());
    };
    let Some(template) = contained_meta(lower, rel)? else {
        return Ok(());
    };
    if let Some((game, root)) = assets
        && rel != root
        && !game.is_asset(rel.strip_prefix(root)?, guest.is_dir())
    {
        return Ok(());
    }
    let path = upper.join(rel);
    if guest.is_file() {
        if template.is_file() && (template.len() > 0 || guest.len() == 0) {
            trash.discard(&path)?;
            summary.reclaimed_bytes += guest.len();
            summary.removed_paths.push(path);
        }
        return Ok(());
    }
    if !guest.is_dir() || !template.is_dir() {
        return Ok(());
    }
    let mut names = Vec::new();
    for entry in
        fs::read_dir(&path).with_context(|| format!("failed to read {}", path.display()))?
    {
        names.push(
            entry
                .with_context(|| format!("failed to read {}", path.display()))?
                .file_name(),
        );
    }
    names.sort();
    for name in names {
        prune_replaced(upper, lower, &rel.join(name), assets, trash, summary)?;
    }
    let empty = fs::read_dir(&path)
        .with_context(|| format!("failed to read {}", path.display()))?
        .next()
        .is_none();
    if empty && !assets.is_some_and(|(_, root)| rel == root) {
        trash.discard(&path)?;
        summary.removed_paths.push(path);
    }
    Ok(())
}

/// Paths a rebase committed to deleting. They are renamed into a hidden directory next to
/// `data-upper` first, so each one disappears atomically from the guest's view.
struct Trash {
    instance_dir: PathBuf,
    dir: Option<PathBuf>,
    count: usize,
    crashed: bool,
}

impl Trash {
    fn new(instance_dir: PathBuf) -> Self {
        Self {
            instance_dir,
            dir: None,
            count: 0,
            crashed: false,
        }
    }

    fn discard(&mut self, path: &Path) -> Result<()> {
        let dir = match &self.dir {
            Some(dir) => dir.clone(),
            None => {
                let dir = self
                    .instance_dir
                    .join(format!("{REBASE_TRASH_PREFIX}{}", unique_suffix()));
                fs::create_dir(&dir)
                    .with_context(|| format!("failed to create {}", dir.display()))?;
                self.dir = Some(dir.clone());
                dir
            }
        };
        let dest = dir.join(self.count.to_string());
        self.count += 1;
        // Deleting in place could leave a half-removed directory behind, so a path that
        // cannot be moved atomically (for example across filesystems) stops the rebase.
        fs::rename(path, &dest).with_context(|| {
            format!(
                "failed to move shadowed path {} aside; it was left in place and the rebase stopped",
                path.display()
            )
        })?;
        if crashpoint("rebase-moved") {
            self.crashed = true;
            bail!("injected crash after moving {} aside", path.display());
        }
        Ok(())
    }

    fn finish(self) {
        if self.crashed {
            return;
        }
        if let Some(dir) = self.dir
            && let Err(err) = fs::remove_dir_all(&dir)
        {
            tracing::warn!(
                "rebase finished, but its trash {} could not be removed: {err}",
                dir.display()
            );
        }
    }
}

/// Empties trash left behind by an interrupted rebase of the instance.
fn purge_rebase_trash(instance_dir: &Path, summary: &mut RebaseSummary) {
    let Ok(entries) = fs::read_dir(instance_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let is_trash = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(REBASE_TRASH_PREFIX));
        if !is_trash || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let path = entry.path();
        let bytes = dir_size(&path);
        match fs::remove_dir_all(&path) {
            Ok(()) => summary.reclaimed_bytes += bytes,
            Err(err) => tracing::warn!("failed to empty {}: {err}", path.display()),
        }
    }
}

/// Removes `base/rel` if present, without following symlinks out of `base`.
fn remove_contained(
    base: &Path,
    rel: &Path,
    trash: &mut Trash,
    summary: &mut RebaseSummary,
) -> Result<()> {
    if !ancestors_are_real_dirs(base, rel)? {
        tracing::warn!(
            "skipping {}: a parent directory is a symlink",
            base.join(rel).display()
        );
        return Ok(());
    }
    let target = base.join(rel);
    match target.symlink_metadata() {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", target.display()));
        }
    }
    let bytes = dir_size(&target);
    trash.discard(&target)?;
    summary.reclaimed_bytes += bytes;
    summary.removed_paths.push(target);
    Ok(())
}

/// Common per-app session/auth token filenames inside `/data/data/<pkg>/shared_prefs/`
/// and `/data/data/<pkg>/files/` that would cause multiple cloned game instances to collide
/// on the same guest/SDK login session if left inside a shared Game-Template.
const APP_SESSION_PREF_NAMES: &[&str] = &[
    "com.stove.auth.xml",
    "game.xml",
    "com.google.android.gms.appid.xml",
    "pref-singular-id.xml",
    "pref_persisted_asid.xml",
];

/// Removes identity files from a staged template. Every failure is collected and reported;
/// a partially sanitized template must never be published as sanitized.
fn sanitize_template_identity(data_base: &Path) -> Result<()> {
    let mut failures = Vec::new();

    // This is the unpublished staging copy, never the source or a running guest.
    for rel in guest_private_paths(data_base)? {
        let path = data_base.join(rel);
        if path.symlink_metadata()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }

    for rel in IDENTITY_RELATIVE_PATHS {
        remove_identity_file(data_base, Path::new(rel), &mut failures);
    }

    // Sanitize per-app auth/install tokens inside `data/data/<pkg>/` while keeping
    // all heavy game assets (`/data/media/0/Android/data`, `/data/app`, OBBs) intact.
    let app_data_root = data_base.join("data");
    let scan_apps = match app_data_root.symlink_metadata() {
        Ok(meta) if meta.is_dir() => true,
        Ok(_) => {
            failures.push(format!(
                "{} is not a real directory; per-app tokens were not checked",
                app_data_root.display()
            ));
            false
        }
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(err) => {
            failures.push(format!("{}: {err}", app_data_root.display()));
            false
        }
    };
    if scan_apps {
        match fs::read_dir(&app_data_root) {
            Ok(pkgs) => {
                for pkg in pkgs {
                    let pkg = match pkg {
                        Ok(pkg) => pkg,
                        Err(err) => {
                            failures.push(format!("{}: {err}", app_data_root.display()));
                            continue;
                        }
                    };
                    match pkg.file_type() {
                        Ok(ft) if ft.is_dir() => {}
                        Ok(_) => continue,
                        Err(err) => {
                            failures.push(format!("{}: {err}", pkg.path().display()));
                            continue;
                        }
                    }
                    let pkg_rel = Path::new("data").join(pkg.file_name());
                    for name in APP_SESSION_PREF_NAMES {
                        remove_identity_file(
                            data_base,
                            &pkg_rel.join("shared_prefs").join(name),
                            &mut failures,
                        );
                    }
                    sanitize_installation_ids(data_base, &pkg_rel.join("files"), &mut failures);
                }
            }
            Err(err) => failures.push(format!("{}: {err}", app_data_root.display())),
        }
    }

    if !failures.is_empty() {
        bail!("could not remove identity data: {}", failures.join("; "));
    }
    Ok(())
}

fn sanitize_installation_ids(data_base: &Path, files_rel: &Path, failures: &mut Vec<String>) {
    let files_dir = data_base.join(files_rel);
    match ancestors_are_real_dirs(data_base, &files_rel.join("x")) {
        Ok(true) => {}
        Ok(false) => {
            failures.push(format!(
                "{} is behind a symlink; refusing to follow it",
                files_dir.display()
            ));
            return;
        }
        Err(err) => {
            failures.push(format!("{err:#}"));
            return;
        }
    }
    let entries = match fs::read_dir(&files_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return,
        Err(err) => {
            failures.push(format!("{}: {err}", files_dir.display()));
            return;
        }
    };
    for entry in entries {
        match entry {
            Ok(f) => {
                let fname = f.file_name().to_string_lossy().into_owned();
                if fname.starts_with("PersistedInstallation.") && fname.ends_with(".json") {
                    remove_identity_file(data_base, &files_rel.join(f.file_name()), failures);
                }
            }
            Err(err) => failures.push(format!("{}: {err}", files_dir.display())),
        }
    }
}

/// Removes `base/rel` if it exists. Missing files are fine; anything else that prevents the
/// removal (a directory in its place, a symlinked parent, permissions) is recorded.
fn remove_identity_file(base: &Path, rel: &Path, failures: &mut Vec<String>) {
    let path = base.join(rel);
    match ancestors_are_real_dirs(base, rel) {
        Ok(true) => {}
        Ok(false) => {
            failures.push(format!(
                "{} is behind a symlink or non-directory; refusing to follow it",
                path.display()
            ));
            return;
        }
        Err(err) => {
            failures.push(format!("{err:#}"));
            return;
        }
    }
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => failures.push(format!("{}: {err}", path.display())),
    }
}

/// Finds `<pkg>` / `<pkg>-<suffix>` directories in `app_dir`. Android 11+ wraps them in one
/// level of `~~<hash>` directories, which is searched when `descend` is set. Symlinks are
/// never followed or returned as matches.
fn matching_app_dirs(app_dir: &Path, pkg: &str, descend: bool) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let entries =
        fs::read_dir(app_dir).with_context(|| format!("failed to read {}", app_dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if app_dir_matches(&name, pkg) {
            out.push(path);
        } else if descend && name.starts_with("~~") {
            // Android 11+ randomized wrapper directory: `/data/app/~~<hash>/<pkg>-<hash>`
            out.extend(matching_app_dirs(&path, pkg, false)?);
        }
    }
    out.sort();
    Ok(out)
}

/// Used as a hint by the launcher and checked independently during capture.
pub fn installed_games(data: &Path) -> Result<Vec<String>> {
    let mut installed = Vec::new();
    for game in game_profiles() {
        if template_has_app(data, &game.package)? {
            installed.push(game.package.clone());
        }
    }
    Ok(installed)
}

/// Whether the template's `data-base` ships `pkg` with a real, non-empty `base.apk`. A
/// directory that is merely named like the package does not count.
fn template_has_app(lower: &Path, pkg: &str) -> Result<bool> {
    let app_dir = lower.join("app");
    if !app_dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Ok(false);
    }
    for dir in matching_app_dirs(&app_dir, pkg, true)? {
        let apk = dir.join("base.apk");
        match apk.symlink_metadata() {
            Ok(meta) if meta.is_file() && meta.len() > 0 => return Ok(true),
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("failed to inspect {}", apk.display()));
            }
        }
    }
    Ok(false)
}

/// Package names cannot contain `-`, so `<pkg>-` unambiguously separates the package from
/// Android's random install suffix (`com.foo-…` never matches `com.foo.bar` or `com.foo2`).
fn app_dir_matches(dir_name: &str, pkg: &str) -> bool {
    dir_name == pkg
        || dir_name
            .strip_prefix(pkg)
            .is_some_and(|rest| rest.starts_with('-'))
}

fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            total += dir_size(&entry.path());
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance_store::test_support::{Fixture, arm_crash, leftovers, make_unreadable};
    use ferrodroid_core::{DevicePreset, InstanceConfig};
    use std::collections::BTreeMap;

    /// Paths relative to Android /data. Epic Seven's patched resources live in
    /// media/0/Android/data/…/files/gameres, outside these private directories.
    const EPIC7_PRIVATE: &[&str] = &[
        "data/com.stove.epic7.google",
        "user/0/com.stove.epic7.google",
        "user_de/0/com.stove.epic7.google",
        "media/0/Android/data/com.stove.epic7.google/files/config.db",
        "media/0/Android/data/com.stove.epic7.google/files/config.db-journal",
        "media/0/Android/data/com.stove.epic7.google/files/config.db-shm",
        "media/0/Android/data/com.stove.epic7.google/files/config.db-wal",
    ];

    const RAID_PACKAGE: &str = "com.plarium.raidlegends";
    const RAID_EXTERNAL: &str = "media/0/Android/data/com.plarium.raidlegends";
    const PKG: &str = "com.stove.epic7.google";

    /// Creates a standalone source instance with game assets and an identity file.
    fn master(fx: &Fixture, id: &str, marker: &str) -> PathBuf {
        let store = InstanceStore::new(fx.paths.clone());
        if store.load(id).is_err() {
            store
                .create(id, "lineage-20", DevicePreset::RogPhone8)
                .unwrap();
        }
        let data = fx.paths.instance_data_dir(id);
        let assets = data.join("media/0/Android/data").join(PKG).join("files");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("data.pack"), marker).unwrap();
        fs::create_dir_all(data.join("system/users/0")).unwrap();
        fs::write(
            data.join("system/users/0/settings_ssaid.xml"),
            "<ssaid>old</ssaid>",
        )
        .unwrap();
        data
    }

    fn capture(store: &TemplateStore, src: &str, overwrite: bool) -> Result<TemplateManifest> {
        store.capture_from_instance(
            "epic7-base",
            src,
            "lineage-20-gapps-x86_64",
            "Epic Seven patched assets",
            true,
            overwrite,
        )
    }

    /// Creates an instance derived from `template` and returns its `data-upper`.
    fn guest(fx: &Fixture, id: &str, template: &str) -> PathBuf {
        InstanceStore::new(fx.paths.clone())
            .create_configured(id, "lineage-20", DevicePreset::RogPhone8, |cfg| {
                cfg.data_template = Some(template.into());
            })
            .unwrap();
        fx.paths.instance_data_upper(id)
    }

    /// Publishes a template directly, with a file `f` in each of `dirs`.
    fn fake_template(fx: &Fixture, name: &str, dirs: &[&str]) -> PathBuf {
        let base = fx.paths.template_data_base(name);
        fs::create_dir_all(&base).unwrap();
        for rel in dirs {
            fs::create_dir_all(base.join(rel)).unwrap();
            fs::write(base.join(rel).join("f"), "template").unwrap();
        }
        let manifest = TemplateManifest {
            name: name.into(),
            description: String::new(),
            source_instance: "master".into(),
            base_image: "lineage-20".into(),
            sanitized_identity: true,
            installer_sha256: None,
            game_packages: vec![],
            data_base: base.clone(),
        };
        fs::write(
            fx.paths.template_manifest_path(name),
            toml::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        base
    }

    fn put(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    /// Every regular file below `dir` with its contents.
    fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                let ft = entry.file_type().unwrap();
                if ft.is_dir() {
                    walk(root, &path, out);
                } else if ft.is_file() {
                    let rel = path.strip_prefix(root).unwrap().to_path_buf();
                    out.insert(rel, fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    /// What a guest sees at `rel` through OverlayFS: its own copy, else the template's.
    fn merged(fx: &Fixture, guest: &str, rel: &str) -> Option<String> {
        let own = fx.paths.instance_data_upper(guest).join(rel);
        if own.symlink_metadata().is_ok() {
            return fs::read_to_string(own).ok();
        }
        fs::read_to_string(fx.paths.template_data_base("epic7-base").join(rel)).ok()
    }

    fn template_pack(fx: &Fixture) -> String {
        fs::read_to_string(
            fx.paths
                .template_data_base("epic7-base")
                .join("media/0/Android/data")
                .join(PKG)
                .join("files/data.pack"),
        )
        .unwrap()
    }

    #[test]
    fn summoners_war_capture_is_conservative_and_detects_real_apks() {
        let fx = Fixture::new("sw-clean");
        let store = TemplateStore::new(fx.paths.clone());
        let src = master(&fx, "setup", "v1");
        let pkg = "com.com2us.smon.normal.freefull.google.kr.android.common";
        put(&src, &format!("app/~~one/{pkg}.other-A/base.apk"), "other");
        assert!(installed_games(&src).unwrap().is_empty());
        let apk = format!("app/~~one/{pkg}-A/base.apk");
        let split = format!("app/~~one/{pkg}-A/split_config.arm64_v8a.apk");
        let obb = format!("media/0/Android/obb/{pkg}/main.obb");
        for file in [&apk, &split, &obb] {
            put(&src, file, "keep");
        }
        let private = [
            format!("data/{pkg}/shared_prefs/player.xml"),
            format!("user/0/{pkg}/files/login"),
            format!("user_de/0/{pkg}/databases/save.db"),
            format!("media/0/Android/data/{pkg}/files/unknown.db"),
            format!("media/0/Android/media/{pkg}/unknown"),
        ];
        for file in &private {
            put(&src, file, "private");
        }
        let clean = store
            .capture_from_instance("my-custom-name", "setup", "lineage-20", "", true, false)
            .unwrap();
        assert_eq!(clean.single_game().unwrap().id, "summoners-war");
        for file in [&apk, &split, &obb] {
            assert!(clean.data_base.join(file).exists());
        }
        for file in &private {
            assert!(src.join(file).exists());
            assert!(!clean.data_base.join(file).exists());
        }
        let upper = guest(&fx, "player", &clean.name);
        for file in &private {
            put(&upper, file, "own");
        }
        store.rebase_instance("player", &[pkg.to_string()]).unwrap();
        for file in &private {
            assert!(upper.join(file).exists());
        }
    }

    #[test]
    fn legacy_manifest_resolves_installed_games_without_guessing_from_name() {
        let fx = Fixture::new("legacy-games");
        let store = TemplateStore::new(fx.paths.clone());
        let base = fake_template(&fx, "custom", &["app"]);
        let file = fx.paths.template_manifest_path("custom");
        let raw = fs::read_to_string(&file)
            .unwrap()
            .replace("game_packages = []", "has_raid = true");
        fs::write(&file, &raw).unwrap();
        put(&base, &format!("app/{RAID_PACKAGE}-aa/base.apk"), "apk");
        assert_eq!(store.list().unwrap()[0].single_game().unwrap().id, "raid");
        put(&base, &format!("app/{PKG}-aa/base.apk"), "apk");
        let games = store.list().unwrap();
        assert_eq!(games[0].games().count(), 2);
        assert!(games[0].single_game().is_none());
        assert_eq!(fs::read_to_string(file).unwrap(), raw);
    }

    #[test]
    fn raid_capture_shares_downloads_only_and_rebase_keeps_each_login() {
        let fx = Fixture::new("raid-clean");
        let store = TemplateStore::new(fx.paths.clone());
        let src = master(&fx, "source", "original");
        let apk = "app/~~h/com.plarium.raidlegends-A/base.apk";
        let files = format!("{RAID_EXTERNAL}/files");
        let bundle = format!("{files}/UnityCache/Shared/Hero/0000000000000000ecdb1c0000000000");
        let assets = [
            apk.to_owned(),
            format!("{bundle}/__data"),
            format!("{bundle}/__info"),
            format!("{files}/UnityCache/Shared/__info"),
            format!("{files}/12.00.0_1_Music.pck"),
            format!("{files}/bundle_manifest.data"),
            format!("{files}/bundle_manifest_hash.dat"),
            format!("{files}/bundle_cdn.dat"),
            format!("{files}/static-data/12.00.0/428ee16a35bd1d10a3929b287fa8d0fb"),
            format!("media/0/Android/obb/{RAID_PACKAGE}/main.obb"),
        ];
        let private = [
            format!("data/{RAID_PACKAGE}/shared_prefs/{RAID_PACKAGE}.v2.playerprefs.xml"),
            format!("user/0/{RAID_PACKAGE}/app_webview/Default/Cookies"),
            format!("user_de/0/{RAID_PACKAGE}/databases/login.db"),
            format!("media/0/Android/media/{RAID_PACKAGE}/private"),
            format!("{files}/dynamic-data/DeeplinkCache"),
            format!("{files}/workers-serialization/serialization"),
            format!("{files}/UnityCache/Temp/tmp"),
            format!("{bundle}/credentials"),
            format!("{files}/unknown.json"),
            format!("{RAID_EXTERNAL}/session"),
        ];
        for rel in &private {
            put(&src, rel, "login");
        }
        for rel in &assets {
            put(&src, rel, "download");
        }
        put(&src, "data/com.plarium.raidlegends.test/save", "other");
        let before = snapshot(&src);
        let clean = store
            .capture_from_instance("my-game", "source", "lineage-20", "", true, false)
            .unwrap();
        assert_eq!(clean.game_packages, [RAID_PACKAGE]);
        assert_eq!(store.get("my-game").unwrap().game_packages, [RAID_PACKAGE]);
        assert!(guest_private_paths(&clean.data_base).unwrap().is_empty());
        assert_eq!(snapshot(&src), before);
        assert!(
            clean
                .data_base
                .join("data/com.plarium.raidlegends.test/save")
                .exists()
        );
        let raw = store
            .capture_from_instance("raw", "source", "lineage-20", "", false, false)
            .unwrap();
        let masks = guest_private_paths(&raw.data_base).unwrap();
        for rel in &private {
            assert!(!clean.data_base.join(rel).exists(), "{rel}");
            assert!(raw.data_base.join(rel).exists());
            assert!(masks.iter().any(|m| Path::new(rel).starts_with(m)));
        }
        for id in ["one", "two"] {
            let upper = guest(&fx, id, "my-game");
            for rel in &private {
                put(&upper, rel, id);
            }
            for rel in &assets {
                assert_eq!(
                    fs::read_to_string(clean.data_base.join(rel)).unwrap(),
                    "download"
                );
                put(&upper, rel, "old");
            }
            put(&upper, &format!("{files}/unique.pck"), "extra");
            store.rebase_instance(id, &[RAID_PACKAGE.into()]).unwrap();
            for rel in &assets {
                assert!(!upper.join(rel).exists(), "{rel}");
            }
            for rel in &private {
                assert_eq!(fs::read_to_string(upper.join(rel)).unwrap(), id);
            }
            assert!(upper.join(&files).join("unique.pck").exists());
        }
    }

    #[test]
    fn raid_capture_rejects_linked_asset_directories_before_publication() {
        let fx = Fixture::new("raid-link");
        let src = master(&fx, "source", "original");
        let files = src.join(RAID_EXTERNAL).join("files");
        fs::create_dir_all(&files).unwrap();
        let victim = fx.paths.data_root.join("untouched");
        fs::create_dir_all(&victim).unwrap();
        put(&victim, "login", "original");
        std::os::unix::fs::symlink(&victim, files.join("UnityCache")).unwrap();
        let store = TemplateStore::new(fx.paths.clone());
        assert!(
            store
                .capture_from_instance("raid", "source", "lineage-20", "", true, false)
                .is_err()
        );
        assert!(!fx.paths.template_dir("raid").exists());
        assert_eq!(
            fs::read_to_string(victim.join("login")).unwrap(),
            "original"
        );
    }

    #[test]
    fn epic7_capture_strips_private_state_but_shares_patched_assets() {
        let fx = Fixture::new("e7-fresh");
        let src = master(&fx, "source", "game");
        let resources =
            Path::new("media/0/Android/data/com.stove.epic7.google/files/gameres/chunks");
        fs::create_dir_all(src.join(resources)).unwrap();
        fs::write(src.join(resources).join("asset"), b"shared").unwrap();
        for &rel in EPIC7_PRIVATE {
            let path = src.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if rel.contains("config.db") {
                fs::write(path, b"secret").unwrap();
            } else {
                fs::create_dir_all(&path).unwrap();
                fs::write(path.join("profile"), b"secret").unwrap();
            }
        }
        let store = TemplateStore::new(fx.paths.clone());
        let base = capture(&store, "source", false).unwrap().data_base;
        assert!(guest_private_paths(&base).unwrap().is_empty());
        assert_eq!(
            guest_private_paths(&src).unwrap().len(),
            EPIC7_PRIVATE.len()
        );
        assert_eq!(
            fs::read(base.join(resources).join("asset")).unwrap(),
            b"shared"
        );
        let raw = store
            .capture_from_instance("raw", "source", "lineage-20", "", false, false)
            .unwrap();
        assert_eq!(
            guest_private_paths(&raw.data_base).unwrap().len(),
            EPIC7_PRIVATE.len()
        );
    }

    #[test]
    fn android_owner_alias_is_not_followed() {
        let fx = Fixture::new("owner-alias");
        let src = master(&fx, "owner", "game");
        fs::create_dir_all(src.join("user")).unwrap();
        fs::create_dir_all(src.join("data").join(PKG)).unwrap();
        std::os::unix::fs::symlink("/data/data", src.join("user/0")).unwrap();
        assert_eq!(
            guest_private_paths(&src).unwrap(),
            [Path::new("data/com.stove.epic7.google")]
        );
    }

    #[test]
    fn epic7_capture_rejects_linked_private_roots() {
        let fx = Fixture::new("e7-links");
        let src = master(&fx, "source", "game");
        let victim = src.join("keep");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("keep"), "original").unwrap();
        std::os::unix::fs::symlink(&victim, src.join("user_de")).unwrap();
        assert!(capture(&TemplateStore::new(fx.paths.clone()), "source", false).is_err());
        assert_eq!(fs::read(victim.join("keep")).unwrap(), b"original");
    }

    #[test]
    fn capture_sanitizes_identity_and_rebase_preserves_account_logins() {
        let fx = Fixture::new("tpl-basic");
        let paths = &fx.paths;
        let src = master(&fx, "e7-master", "v1");
        put(
            &src,
            "media/0/Android/data/com.stove.epic7.google/files/gameres/new.pack",
            "v1",
        );

        let store = TemplateStore::new(paths.clone());
        let manifest = capture(&store, "e7-master", false).unwrap();
        assert_eq!(manifest.data_base, paths.template_data_base("epic7-base"));

        // Identity XML must be stripped from template; game asset must stay intact.
        assert!(
            !manifest
                .data_base
                .join("system/users/0/settings_ssaid.xml")
                .exists()
        );
        assert_eq!(template_pack(&fx), "v1");
        assert_eq!(store.get("epic7-base").unwrap().name, "epic7-base");
        assert_eq!(store.list().unwrap().len(), 1);
        assert!(leftovers(&paths.templates_dir()).is_empty());
        // The source instance itself is never sanitized.
        assert!(
            paths
                .instance_data_dir("e7-master")
                .join("system/users/0/settings_ssaid.xml")
                .exists()
        );

        // Simulate a derived instance `e7-1` that shadowed assets + saved its account login prefs.
        let upper = guest(&fx, "e7-1", "epic7-base");
        let files = upper.join("media/0/Android/data").join(PKG).join("files");
        fs::create_dir_all(files.join("gameres")).unwrap();
        fs::write(files.join("config.db"), b"guest").unwrap();
        // A stale copy of a template asset and a resource only this guest has.
        fs::write(files.join("gameres/new.pack"), vec![1u8; 2048]).unwrap();
        fs::write(files.join("gameres/guest-only.pack"), b"mine").unwrap();
        fs::create_dir_all(upper.join("data").join(PKG).join("shared_prefs")).unwrap();
        fs::write(
            upper
                .join("data")
                .join(PKG)
                .join("shared_prefs/account_token.xml"),
            "token=account1",
        )
        .unwrap();

        let summary = store.rebase_instance("e7-1", &[PKG.to_string()]).unwrap();
        assert_eq!(summary.reclaimed_bytes, 2048);
        assert!(!files.join("gameres/new.pack").exists());
        assert_eq!(
            fs::read(files.join("gameres/guest-only.pack")).unwrap(),
            b"mine"
        );
        assert_eq!(fs::read(files.join("config.db")).unwrap(), b"guest");
        // Account login MUST be preserved!
        assert!(
            upper
                .join("data")
                .join(PKG)
                .join("shared_prefs/account_token.xml")
                .exists()
        );
    }

    #[test]
    fn overwrite_replaces_template_without_leftovers() {
        let fx = Fixture::new("tpl-overwrite");
        let store = TemplateStore::new(fx.paths.clone());
        master(&fx, "e7-master", "v1");
        capture(&store, "e7-master", false).unwrap();

        // Without overwrite the existing template is kept.
        master(&fx, "e7-master", "v2");
        assert!(capture(&store, "e7-master", false).is_err());
        assert_eq!(template_pack(&fx), "v1");

        capture(&store, "e7-master", true).unwrap();
        assert_eq!(template_pack(&fx), "v2");
        assert!(leftovers(&fx.paths.templates_dir()).is_empty());
    }

    #[test]
    fn failed_copy_keeps_existing_template_and_manifest() {
        let fx = Fixture::new("tpl-copy-fail");
        let store = TemplateStore::new(fx.paths.clone());
        let data = master(&fx, "e7-master", "v1");
        let old = capture(&store, "e7-master", false).unwrap();
        let old_manifest =
            fs::read_to_string(fx.paths.template_manifest_path("epic7-base")).unwrap();

        master(&fx, "e7-master", "v2");
        let blocked = data
            .join("media/0/Android/data")
            .join(PKG)
            .join("files/data.pack");
        if !make_unreadable(&blocked) {
            eprintln!("skipping: running with privileges that bypass file permissions");
            return;
        }

        let err = capture(&store, "e7-master", true).unwrap_err();
        assert!(
            format!("{err:#}").contains("nothing was published"),
            "{err:#}"
        );
        assert_eq!(template_pack(&fx), "v1");
        assert_eq!(
            fs::read_to_string(fx.paths.template_manifest_path("epic7-base")).unwrap(),
            old_manifest
        );
        assert_eq!(store.get("epic7-base").unwrap().data_base, old.data_base);
        assert!(leftovers(&fx.paths.templates_dir()).is_empty());
    }

    #[test]
    fn failed_first_capture_publishes_nothing() {
        let fx = Fixture::new("tpl-first-fail");
        let store = TemplateStore::new(fx.paths.clone());
        let data = master(&fx, "e7-master", "v1");
        let blocked = data
            .join("media/0/Android/data")
            .join(PKG)
            .join("files/data.pack");
        if !make_unreadable(&blocked) {
            eprintln!("skipping: running with privileges that bypass file permissions");
            return;
        }
        assert!(capture(&store, "e7-master", false).is_err());
        assert!(
            fx.paths
                .template_dir("epic7-base")
                .symlink_metadata()
                .is_err()
        );
        assert!(store.list().unwrap().is_empty());
        assert!(leftovers(&fx.paths.templates_dir()).is_empty());
    }

    #[test]
    fn failed_sanitization_is_reported_and_keeps_existing_template() {
        let fx = Fixture::new("tpl-sanitize-fail");
        let store = TemplateStore::new(fx.paths.clone());
        let data = master(&fx, "e7-master", "v1");
        capture(&store, "e7-master", false).unwrap();
        let old_manifest =
            fs::read_to_string(fx.paths.template_manifest_path("epic7-base")).unwrap();

        // An identity path that cannot be removed as a file: sanitization must fail loudly.
        master(&fx, "e7-master", "v2");
        let accounts = data.join("system_ce/0/accounts_ce.db");
        fs::create_dir_all(&accounts).unwrap();
        fs::write(accounts.join("inner"), "account").unwrap();

        let err = capture(&store, "e7-master", true).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("identity sanitization"), "{msg}");
        assert!(msg.contains("accounts_ce.db"), "{msg}");
        assert_eq!(template_pack(&fx), "v1");
        assert_eq!(
            fs::read_to_string(fx.paths.template_manifest_path("epic7-base")).unwrap(),
            old_manifest
        );
        assert!(leftovers(&fx.paths.templates_dir()).is_empty());
    }

    #[test]
    fn sanitization_refuses_to_follow_symlinks_out_of_the_template() {
        let fx = Fixture::new("tpl-sanitize-link");
        let outside = fx.root.join("outside/users/0");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("settings_ssaid.xml"), "host file").unwrap();
        let base = fx.root.join("staged");
        fs::create_dir_all(&base).unwrap();
        std::os::unix::fs::symlink(fx.root.join("outside"), base.join("system")).unwrap();

        let err = sanitize_template_identity(&base).unwrap_err();
        assert!(format!("{err:#}").contains("symlink"), "{err:#}");
        assert!(outside.join("settings_ssaid.xml").exists());
    }

    #[test]
    fn failed_publish_restores_previous_template() {
        let fx = Fixture::new("tpl-swap-fail");
        let target = fx.paths.template_dir("epic7-base");
        fs::create_dir_all(target.join("data-base")).unwrap();
        fs::write(target.join("template.toml"), "old manifest").unwrap();
        let staging = StagingDir::create(&fx.paths.templates_dir(), "epic7-base").unwrap();
        // Make the publish step fail by removing the staged tree underneath it.
        fs::remove_dir_all(staging.path()).unwrap();
        let backup = fx.paths.templates_dir().join(".epic7-base.old-test");

        let err = replace_dir(staging, &target, &backup).unwrap_err();
        assert!(
            format!("{err:#}").contains("previous version was restored"),
            "{err:#}"
        );
        assert_eq!(
            fs::read_to_string(target.join("template.toml")).unwrap(),
            "old manifest"
        );
        assert!(target.join("data-base").is_dir());
        assert!(leftovers(&fx.paths.templates_dir()).is_empty());
    }

    #[test]
    fn capture_rejects_derived_instances() {
        let fx = Fixture::new("tpl-derived");
        let instances = InstanceStore::new(fx.paths.clone());
        let store = TemplateStore::new(fx.paths.clone());
        master(&fx, "e7-master", "v1");
        capture(&store, "e7-master", false).unwrap();

        let mut derived = InstanceConfig::new("e7-1", "lineage-20", 2, DevicePreset::RogPhone8);
        derived.data_template = Some("epic7-base".into());
        instances.save(&derived).unwrap();
        // Even if it carries a standalone-looking /data directory.
        fs::write(fx.paths.instance_data_dir("e7-1").join("stray"), "x").unwrap();

        let err = store
            .capture_from_instance("other", "e7-1", "img", "", true, false)
            .unwrap_err();
        assert!(format!("{err:#}").contains("derived"), "{err:#}");
        let err = capture(&store, "e7-1", true).unwrap_err();
        assert!(format!("{err:#}").contains("derived"), "{err:#}");
        assert!(fx.paths.template_dir("other").symlink_metadata().is_err());
        assert_eq!(template_pack(&fx), "v1");

        // Unknown or invalid sources are rejected too.
        assert!(capture(&store, "missing", false).is_err());
        assert!(capture(&store, "../e7-master", false).is_err());
    }

    #[test]
    fn invalid_template_names_are_rejected() {
        let fx = Fixture::new("tpl-names");
        let store = TemplateStore::new(fx.paths.clone());
        master(&fx, "e7-master", "v1");
        assert!(
            store
                .capture_from_instance("///", "e7-master", "img", "", true, false)
                .is_err()
        );
        assert!(store.get("").is_err());
        assert!(store.delete("..").is_err());
        // `../evil` sanitizes to the plain id `evil`, which stays inside templates/.
        store
            .capture_from_instance("../evil", "e7-master", "img", "", true, false)
            .unwrap();
        assert!(fx.paths.template_dir("evil").is_dir());
        assert!(!fx.paths.data_root.join("evil").exists());
    }

    #[test]
    fn rebase_matches_package_names_exactly() {
        let fx = Fixture::new("tpl-rebase-exact");
        let store = TemplateStore::new(fx.paths.clone());
        fake_template(
            &fx,
            "game-base",
            &[
                "app/~~t/com.example.game-NEW",
                "media/0/Android/obb/com.example.game",
                "media/0/Android/data/com.example.game/files",
            ],
        );
        put(
            &fx.paths.template_data_base("game-base"),
            "app/~~t/com.example.game-NEW/base.apk",
            "apk",
        );
        let upper = guest(&fx, "e7-1", "game-base");
        let pkg = "com.example.game";
        let keep = [
            // Generic `files` may hold saves or sign-ins and is never removed.
            "media/0/Android/data/com.example.game/files",
            "app/com.example.game2-AAAA",
            "app/com.example.game.beta-BBBB",
            "app/com.example.gamex",
            "app/~~h1/com.example.game2-CCCC",
            "media/0/Android/obb/com.example.game2",
            "media/0/Android/data/com.example.game2/files",
            "data/com.example.game2/cache",
            "data/com.example.game/shared_prefs",
            "data/com.example.game/databases",
        ];
        let remove = [
            "app/com.example.game-A-b_c==",
            "app/~~h1/com.example.game-DDDD",
            "app/~~h2/com.example.game",
            "media/0/Android/obb/com.example.game",
            "data/com.example.game/cache",
        ];
        for rel in keep.iter().chain(remove.iter()) {
            fs::create_dir_all(upper.join(rel)).unwrap();
            fs::write(upper.join(rel).join("f"), "1234").unwrap();
        }
        // Nested wrappers are not searched beyond Android's single `~~` level.
        fs::create_dir_all(upper.join("app/~~h1/~~deep/com.example.game-X")).unwrap();

        let summary = store
            .rebase_instance(
                "e7-1",
                &[format!("  {pkg} "), String::new(), pkg.to_string()],
            )
            .unwrap();
        for rel in keep {
            assert!(upper.join(rel).join("f").exists(), "{rel} must be kept");
        }
        for rel in remove {
            assert!(!upper.join(rel).exists(), "{rel} must be removed");
        }
        assert!(upper.join("app/~~h1/~~deep/com.example.game-X").exists());
        assert_eq!(summary.reclaimed_bytes, 4 * remove.len() as u64);
    }

    #[test]
    fn rebase_validates_all_packages_before_removing_anything() {
        let fx = Fixture::new("tpl-rebase-invalid");
        let store = TemplateStore::new(fx.paths.clone());
        let upper = fx.paths.instance_data_upper("e7-1");
        let obb = upper.join("media/0/Android/obb/com.example.game");
        fs::create_dir_all(&obb).unwrap();

        for bad in [
            "../..",
            "com/example",
            "com..example",
            ".com",
            "1com.example",
            "com.ex-ample",
            "*",
        ] {
            let err = store
                .rebase_instance("e7-1", &["com.example.game".to_string(), bad.to_string()])
                .unwrap_err();
            assert!(format!("{err:#}").contains("package"), "{bad}: {err:#}");
            assert!(obb.exists(), "nothing may be removed for `{bad}`");
        }
        assert!(store.rebase_instance("../e7-1", &[]).is_err());
        assert!(store.rebase_instance("missing", &[]).is_err());
    }

    #[test]
    fn rebase_does_not_follow_symlinks_out_of_data_upper() {
        let fx = Fixture::new("tpl-rebase-link");
        let store = TemplateStore::new(fx.paths.clone());
        fake_template(
            &fx,
            "game-base",
            &[
                "app/com.example.game-T",
                "media/0/Android/obb/com.example.game",
            ],
        );
        let upper = guest(&fx, "e7-1", "game-base");
        let outside = fx.root.join("outside");
        fs::create_dir_all(outside.join("0/Android/obb/com.example.game")).unwrap();
        fs::write(outside.join("0/Android/obb/com.example.game/main.obb"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, upper.join("media")).unwrap();
        fs::create_dir_all(upper.join("app")).unwrap();
        fs::create_dir_all(outside.join("apk")).unwrap();
        std::os::unix::fs::symlink(outside.join("apk"), upper.join("app/com.example.game-Z"))
            .unwrap();

        let summary = store
            .rebase_instance("e7-1", &["com.example.game".to_string()])
            .unwrap();
        assert!(summary.removed_paths.is_empty());
        assert!(
            outside
                .join("0/Android/obb/com.example.game/main.obb")
                .exists()
        );
        assert!(outside.join("apk").is_dir());
    }

    #[test]
    fn app_dir_matching_is_exact() {
        assert!(app_dir_matches("com.foo", "com.foo"));
        assert!(app_dir_matches("com.foo-abc==", "com.foo"));
        assert!(!app_dir_matches("com.foo2-abc", "com.foo"));
        assert!(!app_dir_matches("com.foo.bar-abc", "com.foo"));
        assert!(!app_dir_matches("com.fo", "com.foo"));
    }

    const AUTH: &str = "data/com.stove.epic7.google/shared_prefs/com.stove.auth.xml";
    const SAVE: &str = "data/com.stove.epic7.google/databases/save.db";
    const CONFIG: &str = "media/0/Android/data/com.stove.epic7.google/files/config.db";
    const ACCOUNTS: &str = "system_ce/0/accounts_ce.db";
    const SSAID: &str = "system/users/0/settings_ssaid.xml";
    const CHUNK: &str = "media/0/Android/data/com.stove.epic7.google/files/gameres/chunk";
    const OBB: &str = "media/0/Android/obb/com.stove.epic7.google/main.obb";

    /// Signs a synthetic guest in: account, game session, save and device identity.
    fn sign_in(upper: &Path, who: &str) {
        for rel in [AUTH, SAVE, CONFIG, ACCOUNTS, SSAID] {
            put(upper, rel, &format!("{who}:{rel}"));
        }
        put(upper, "data/com.stove.epic7.google/cache/tmp", "cache");
    }

    fn assert_signed_in(fx: &Fixture, guest: &str) {
        for rel in [AUTH, SAVE, CONFIG, ACCOUNTS, SSAID] {
            assert_eq!(
                merged(fx, guest, rel).as_deref(),
                Some(format!("{guest}:{rel}").as_str()),
                "{guest} lost {rel}"
            );
        }
    }

    #[test]
    fn update_game_refreshes_all_profiles_and_preserves_private_data() {
        let fx = Fixture::new("tpl-update-game");
        let _daemon = fx.idle_daemon();
        let store = TemplateStore::new(fx.paths.clone());
        let src = master(&fx, "master", "v1");
        let apk = "app/~~h/com.stove.epic7.google-A/base.apk";
        put(&src, apk, "apk-v1");
        put(&src, CHUNK, "v1");
        store
            .capture_from_instance(
                "epic7-base",
                "master",
                "lineage-20",
                "keep this",
                true,
                false,
            )
            .unwrap();
        let profiles = ["g1", "g2", "g3", "g4"].map(String::from);
        for id in &profiles {
            let upper = guest(&fx, id, "epic7-base");
            sign_in(&upper, id);
            put(&upper, CHUNK, "stale");
            put(&upper, apk, "old-apk");
            put(&upper, OBB, "old-obb");
        }
        let other = guest(&fx, "other", "other-base");
        put(&other, CHUNK, "unrelated");
        put(&src, apk, "apk-v2");
        put(&src, CHUNK, "v2");
        put(&src, OBB, "obb-v2");
        put(&src, AUTH, "source");
        let update = |ids: &[String]| {
            store.update_game(&fx.paths.daemon_socket(), "epic7-base", "master", PKG, ids)
        };
        assert!(update(&profiles[..3]).is_err());
        assert_eq!(update(&profiles).unwrap(), 4);
        for id in &profiles {
            assert_signed_in(&fx, id);
            assert_eq!(merged(&fx, id, CHUNK).as_deref(), Some("v2"));
            assert_eq!(merged(&fx, id, apk).as_deref(), Some("apk-v2"));
            assert_eq!(merged(&fx, id, OBB).as_deref(), Some("obb-v2"));
        }
        assert_eq!(fs::read_to_string(other.join(CHUNK)).unwrap(), "unrelated");
        let updated = store.get("epic7-base").unwrap();
        assert_eq!(updated.description, "keep this");
        assert!(!updated.data_base.join(AUTH).exists());
    }

    #[test]
    fn update_game_refuses_incomplete_sources_and_retries_interrupted_refresh() {
        let fx = Fixture::new("tpl-update-checks");
        let _daemon = fx.idle_daemon();
        let store = TemplateStore::new(fx.paths.clone());
        let src = master(&fx, "master", "v1");
        let apk = "app/com.stove.epic7.google-A/base.apk";
        put(&src, apk, "v1");
        put(&src, CHUNK, "v1");
        let old = store
            .capture_from_instance("epic7-base", "master", "lineage-20", "", true, false)
            .unwrap();
        let upper = guest(&fx, "g1", "epic7-base");
        sign_in(&upper, "g1");
        put(&upper, CHUNK, "stale");
        let before = snapshot(&upper);
        let update =
            |pkg| store.update_game(&fx.paths.daemon_socket(), "epic7-base", "master", pkg, &[]);
        put(&src, CHUNK, "v2");
        assert!(update("../bad").is_err());
        {
            let _boot = crate::lock_guest_layers(&fx.paths).unwrap();
            assert!(
                update(PKG)
                    .unwrap_err()
                    .to_string()
                    .contains("guest is starting")
            );
        }
        assert!(update("com.example.absent").is_err());
        fs::remove_file(src.join(apk)).unwrap();
        assert!(update(PKG).is_err());
        put(&src, apk, "v2");
        fs::remove_file(src.join(CHUNK)).unwrap();
        assert!(update(PKG).is_err());
        assert_eq!(fs::read_to_string(old.data_base.join(CHUNK)).unwrap(), "v1");
        assert_eq!(snapshot(&upper), before);
        put(&src, CHUNK, "v2");
        {
            let _armed = arm_crash("rebase-moved");
            let err = update(PKG).unwrap_err();
            assert!(err.to_string().contains("0/1"), "{err:#}");
        }
        assert_signed_in(&fx, "g1");
        assert_eq!(update(PKG).unwrap(), 1);
        assert_signed_in(&fx, "g1");
        assert_eq!(merged(&fx, "g1", CHUNK).as_deref(), Some("v2"));
    }

    fn crash_capture(store: &TemplateStore, point: &str) -> String {
        let _armed = arm_crash(point);
        let err = capture(store, "e7-master", true).unwrap_err();
        format!("{err:#}")
    }

    /// Roadmap blocker: capture a pre-login template, sign two guests in separately, patch
    /// the game, interrupt the update at every stage, finish it and rebase both guests.
    #[test]
    fn guest_profiles_survive_interrupted_and_completed_template_update() {
        let fx = Fixture::new("tpl-guest-update");
        let store = TemplateStore::new(fx.paths.clone());
        let instances = InstanceStore::new(fx.paths.clone());

        // Pre-login master: game assets and APK, a device identity, no account yet.
        let src = master(&fx, "e7-master", "v1");
        put(&src, CHUNK, "v1");
        put(&src, OBB, "obb-v1");
        put(&src, "app/~~h1/com.stove.epic7.google-A/base.apk", "apk-v1");
        put(
            &src,
            "data/com.stove.epic7.google/shared_prefs/first_run.xml",
            "master",
        );
        let v1 = capture(&store, "e7-master", false).unwrap();
        assert!(guest_private_paths(&v1.data_base).unwrap().is_empty());
        assert!(!v1.data_base.join(SSAID).exists());

        let g1 = guest(&fx, "guest-1", "epic7-base");
        let g2 = guest(&fx, "guest-2", "epic7-base");
        sign_in(&g1, "guest-1");
        sign_in(&g2, "guest-2");
        // guest-1 downloaded a patch itself and updated the app on its own.
        put(&g1, CHUNK, "v1-guest-patch");
        put(
            &g1,
            "app/~~g1/com.stove.epic7.google-G1/base.apk",
            "apk-guest",
        );
        // guest-2 installed an app and an OBB that the template does not ship.
        put(&g2, "app/~~n/com.example.notes-N/base.apk", "notes");
        put(&g2, "data/com.example.notes/databases/notes.db", "my notes");
        put(
            &g2,
            "media/0/Android/obb/com.example.notes/main.obb",
            "notes-obb",
        );
        let before = [snapshot(&g1), snapshot(&g2)];

        // Patch the game on the master.
        master(&fx, "e7-master", "v2");
        put(&src, CHUNK, "v2");
        put(&src, OBB, "obb-v2");
        fs::remove_dir_all(src.join("app/~~h1")).unwrap();
        put(&src, "app/~~h2/com.stove.epic7.google-B/base.apk", "apk-v2");

        // Interrupted before the swap and between moving v1 aside and publishing v2.
        for point in ["capture-staged", "template-moved-aside"] {
            let msg = crash_capture(&store, point);
            assert!(msg.contains("injected crash"), "{msg}");
            // The old template is restored on first use and stays bootable.
            let tpl = store.get("epic7-base").unwrap();
            assert_eq!(
                TemplateManifest::read_for_base(&tpl.data_base)
                    .unwrap()
                    .name,
                tpl.name
            );
            assert_eq!(template_pack(&fx), "v1");
            assert_eq!(store.list().unwrap().len(), 1);
            assert!(
                leftovers(&fx.paths.templates_dir())
                    .iter()
                    .all(|n| n.contains(".staging-")),
                "{:?}",
                leftovers(&fx.paths.templates_dir())
            );
            assert_eq!([snapshot(&g1), snapshot(&g2)], before);
            assert_eq!(merged(&fx, "guest-2", CHUNK).as_deref(), Some("v1"));
        }

        // Both guests are still signed in after the interrupted updates.
        assert_signed_in(&fx, "guest-1");
        assert_signed_in(&fx, "guest-2");

        // Complete the update, then rebase both guests.
        let v2 = capture(&store, "e7-master", true).unwrap();
        assert_eq!(template_pack(&fx), "v2");
        assert!(guest_private_paths(&v2.data_base).unwrap().is_empty());
        for rel in [ACCOUNTS, SSAID] {
            assert!(
                !v2.data_base.join(rel).exists(),
                "{rel} leaked into the template"
            );
        }
        let pkgs = [PKG.to_string(), "com.example.notes".to_string()];
        for id in ["guest-1", "guest-2"] {
            store.rebase_instance(id, &pkgs).unwrap();
        }

        // Patched assets come from the new template.
        for id in ["guest-1", "guest-2"] {
            assert_eq!(merged(&fx, id, CHUNK).as_deref(), Some("v2"));
            assert_eq!(merged(&fx, id, OBB).as_deref(), Some("obb-v2"));
            assert!(
                !fx.paths
                    .instance_data_upper(id)
                    .join("data/com.stove.epic7.google/cache")
                    .exists()
            );
            assert!(leftovers(&fx.paths.instance_dir(id)).is_empty());
        }
        assert!(!g1.join("app/~~g1/com.stove.epic7.google-G1").exists());
        // Sign-ins, saves and identities stay private to each guest.
        assert_signed_in(&fx, "guest-1");
        assert_signed_in(&fx, "guest-2");
        assert_ne!(merged(&fx, "guest-1", AUTH), merged(&fx, "guest-2", AUTH));
        // Guest-only apps and their assets are not removed.
        for rel in [
            "app/~~n/com.example.notes-N/base.apk",
            "data/com.example.notes/databases/notes.db",
            "media/0/Android/obb/com.example.notes/main.obb",
        ] {
            assert_eq!(fs::read(g2.join(rel)).unwrap(), before[1][Path::new(rel)]);
        }
        assert_eq!(instances.list().unwrap().len(), 3);
        assert!(leftovers(&fx.paths.instances_dir()).is_empty());
    }

    #[test]
    fn keeping_accounts_in_a_template_stays_an_explicit_opt_in() {
        let fx = Fixture::new("tpl-keep-accounts");
        let store = TemplateStore::new(fx.paths.clone());
        let src = master(&fx, "e7-master", "v1");
        sign_in(&src, "master");
        let sanitized = capture(&store, "e7-master", false).unwrap();
        assert!(sanitized.sanitized_identity);
        assert!(!sanitized.data_base.join(ACCOUNTS).exists());
        assert!(!sanitized.data_base.join(AUTH).exists());

        let kept = store
            .capture_from_instance("shared-login", "e7-master", "img", "", false, false)
            .unwrap();
        assert!(!kept.sanitized_identity);
        for rel in [ACCOUNTS, AUTH, SSAID] {
            assert_eq!(
                fs::read_to_string(kept.data_base.join(rel)).unwrap(),
                format!("master:{rel}")
            );
        }
    }

    #[test]
    fn crash_after_publish_keeps_new_template_and_never_restores_partial_versions() {
        let fx = Fixture::new("tpl-crash-published");
        let store = TemplateStore::new(fx.paths.clone());
        master(&fx, "e7-master", "v1");
        capture(&store, "e7-master", false).unwrap();
        master(&fx, "e7-master", "v2");
        crash_capture(&store, "template-published");
        assert_eq!(template_pack(&fx), "v2");
        let stale = leftovers(&fx.paths.templates_dir());
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert!(stale[0].starts_with(".epic7-base.old-"), "{stale:?}");
        // The next use retires the superseded v1 without deleting it.
        assert_eq!(store.get("epic7-base").unwrap().name, "epic7-base");
        let retired = leftovers(&fx.paths.templates_dir());
        assert_eq!(retired.len(), 1, "{retired:?}");
        assert!(
            retired[0].starts_with(".epic7-base.retired-"),
            "{retired:?}"
        );
        let retired = fx.paths.templates_dir().join(&retired[0]);
        assert!(retired.join("template.toml").is_file());

        // Losing the live template later must not bring v1 back.
        fs::remove_dir_all(fx.paths.template_dir("epic7-base")).unwrap();
        assert!(store.get("epic7-base").is_err());
        assert!(store.list().unwrap().is_empty());

        // A removal that already dropped the manifest must never come back as the template.
        let partial = fx.paths.templates_dir().join(".epic7-base.old-partial");
        fs::create_dir_all(partial.join("data-base")).unwrap();
        assert!(!store.recover_interrupted("epic7-base").unwrap());
        assert!(store.list().unwrap().is_empty());
        // Nothing was cleaned up behind the user's back either.
        assert!(partial.join("data-base").is_dir());
        assert!(retired.join("data-base").is_dir());
    }

    #[test]
    fn ambiguous_previous_versions_are_left_for_the_user() {
        let fx = Fixture::new("tpl-ambiguous");
        let store = TemplateStore::new(fx.paths.clone());
        fake_template(&fx, "epic7-base", &["app"]);
        let dir = fx.paths.template_dir("epic7-base");
        let first = fx.paths.templates_dir().join(".epic7-base.old-1");
        let second = fx.paths.templates_dir().join(".epic7-base.old-2");
        copy_tree_reflink(&dir, &first).unwrap();
        fs::rename(&dir, &second).unwrap();

        let err = store.get("epic7-base").unwrap_err();
        assert!(
            format!("{err:#}").contains("2 previous versions"),
            "{err:#}"
        );
        assert!(store.list().unwrap().is_empty());
        assert!(first.join("template.toml").exists());
        assert!(second.join("template.toml").exists());
        assert!(dir.symlink_metadata().is_err());
    }

    #[test]
    fn interrupted_rebase_keeps_private_data_and_the_next_rebase_finishes() {
        let fx = Fixture::new("tpl-rebase-crash");
        let store = TemplateStore::new(fx.paths.clone());
        fake_template(
            &fx,
            "epic7-base",
            &[
                "media/0/Android/data/com.stove.epic7.google/files/gameres",
                "media/0/Android/obb/com.stove.epic7.google",
                "app/~~t/com.stove.epic7.google-T",
            ],
        );
        let base = fx.paths.template_data_base("epic7-base");
        put(&base, CHUNK, "new");
        put(&base, OBB, "new");
        put(&base, "app/~~t/com.stove.epic7.google-T/base.apk", "apk");
        let upper = guest(&fx, "guest-1", "epic7-base");
        sign_in(&upper, "guest-1");
        put(&upper, CHUNK, "old");
        put(&upper, OBB, "old");
        put(&upper, "app/~~g/com.stove.epic7.google-G/base.apk", "old");

        {
            let _armed = arm_crash("rebase-moved");
            let err = store.rebase_instance("guest-1", &[PKG.to_string()]);
            assert!(format!("{:#}", err.unwrap_err()).contains("injected crash"));
        }
        // The guest's view never shows a half-removed directory or a lost sign-in.
        assert_signed_in(&fx, "guest-1");
        let trash = leftovers(&fx.paths.instance_dir("guest-1"));
        assert_eq!(trash.len(), 1, "{trash:?}");
        assert!(trash[0].starts_with(REBASE_TRASH_PREFIX));
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(
            InstanceStore::new(fx.paths.clone()).list().unwrap().len(),
            1
        );

        let summary = store
            .rebase_instance("guest-1", &[PKG.to_string()])
            .unwrap();
        assert!(summary.reclaimed_bytes > 0);
        assert!(leftovers(&fx.paths.instance_dir("guest-1")).is_empty());
        for rel in [CHUNK, OBB, "app/~~g/com.stove.epic7.google-G/base.apk"] {
            assert!(!upper.join(rel).exists(), "{rel} must be removed");
        }
        assert_signed_in(&fx, "guest-1");
    }

    #[test]
    fn rebase_refuses_standalone_guests_and_missing_templates() {
        let fx = Fixture::new("tpl-rebase-refuse");
        let store = TemplateStore::new(fx.paths.clone());
        let instances = InstanceStore::new(fx.paths.clone());
        let solo = instances
            .create("solo", "lineage-20", DevicePreset::RogPhone8)
            .unwrap();
        let err = store
            .rebase_instance(&solo.id, &[PKG.to_string()])
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("does not use a Game-Template"),
            "{err:#}"
        );

        // The template is gone (and no previous version exists): nothing may be removed.
        let upper = guest(&fx, "orphan", "epic7-base");
        sign_in(&upper, "orphan");
        put(&upper, CHUNK, "only copy");
        put(
            &upper,
            "app/~~g/com.stove.epic7.google-G/base.apk",
            "only copy",
        );
        let before = snapshot(&upper);
        let err = store
            .rebase_instance("orphan", &[PKG.to_string()])
            .unwrap_err();
        assert!(format!("{err:#}").contains("does not exist"), "{err:#}");
        assert_eq!(snapshot(&upper), before);
    }

    #[test]
    fn delete_refuses_templates_in_use() {
        let fx = Fixture::new("tpl-delete-in-use");
        let store = TemplateStore::new(fx.paths.clone());
        let instances = InstanceStore::new(fx.paths.clone());
        fake_template(&fx, "epic7-base", &["app"]);
        guest(&fx, "guest-1", "epic7-base");

        let err = store.delete("epic7-base").unwrap_err();
        assert!(format!("{err:#}").contains("`guest-1`"), "{err:#}");
        assert!(
            fx.paths
                .template_data_base("epic7-base")
                .join("app/f")
                .exists()
        );

        instances.delete("guest-1").unwrap();
        store.delete("epic7-base").unwrap();
        assert!(
            fx.paths
                .template_dir("epic7-base")
                .symlink_metadata()
                .is_err()
        );
        assert!(leftovers(&fx.paths.templates_dir()).is_empty());
        assert!(leftovers(&fx.paths.instances_dir()).is_empty());
    }

    #[test]
    fn deleting_the_live_template_never_resurrects_a_previous_version() {
        let fx = Fixture::new("tpl-delete-resurrect");
        let store = TemplateStore::new(fx.paths.clone());
        master(&fx, "e7-master", "v1");
        capture(&store, "e7-master", false).unwrap();
        master(&fx, "e7-master", "v2");
        crash_capture(&store, "template-published");
        // The complete v1 is still lying next to the live v2 when the user deletes it.
        assert!(leftovers(&fx.paths.templates_dir())[0].starts_with(".epic7-base.old-"));

        store.delete("epic7-base").unwrap();
        assert!(store.get("epic7-base").is_err());
        assert!(store.list().unwrap().is_empty());
        assert!(!store.recover_interrupted("epic7-base").unwrap());
        assert!(
            fx.paths
                .template_dir("epic7-base")
                .symlink_metadata()
                .is_err()
        );
        // v1 is preserved for the user under a name that is never restored.
        let left = leftovers(&fx.paths.templates_dir());
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].starts_with(".epic7-base.retired-"), "{left:?}");
        let pack = fx
            .paths
            .templates_dir()
            .join(&left[0])
            .join("data-base/media/0/Android/data")
            .join(PKG)
            .join("files/data.pack");
        assert_eq!(fs::read_to_string(pack).unwrap(), "v1");

        // A new capture under the same name starts clean.
        capture(&store, "e7-master", false).unwrap();
        assert_eq!(template_pack(&fx), "v2");
    }

    #[test]
    fn cross_device_rebase_keeps_the_original_file() {
        use std::os::unix::fs::MetadataExt;
        let fx = Fixture::new("trash-device");
        let shm = Path::new("/dev/shm");
        if !shm.is_dir()
            || fs::metadata(shm).unwrap().dev() == fs::metadata(&fx.root).unwrap().dev()
        {
            return; // No second filesystem on this test host.
        }
        let Ok(dest) = StagingDir::create(shm, "ferrodroid-test") else {
            return; // Some CI containers mount /dev/shm read-only.
        };
        let path = fx.root.join("asset.obb");
        fs::write(&path, "original").unwrap();
        let mut trash = Trash::new(dest.path().to_owned());
        let err = trash.discard(&path).unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            ErrorKind::CrossesDevices
        );
        trash.finish();
        assert_eq!(fs::read_to_string(path).unwrap(), "original");
    }

    #[test]
    fn recovery_refuses_a_linked_templates_root() {
        let fx = Fixture::new("linked-templates");
        fake_template(&fx, "base", &["app"]);
        let dir = fx.paths.templates_dir();
        fs::rename(dir.join("base"), dir.join(".base.old-1")).unwrap();
        let elsewhere = fx.root.join("elsewhere");
        fs::rename(&dir, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
        let store = TemplateStore::new(fx.paths.clone());
        assert!(store.with_data_base("base", |_| Ok(())).is_err());
        assert!(elsewhere.join(".base.old-1/data-base/app/f").is_file());
        assert!(!elsewhere.join("base").exists());
    }

    #[test]
    fn symlinked_templates_and_previous_versions_are_never_followed() {
        let fx = Fixture::new("tpl-links");
        let store = TemplateStore::new(fx.paths.clone());
        let elsewhere = fx.root.join("elsewhere");
        fake_template(&fx, "real", &["app"]);
        copy_tree_reflink(&fx.paths.template_dir("real"), &elsewhere).unwrap();
        let manifest = fs::read_to_string(fx.paths.template_manifest_path("real")).unwrap();
        let named = |id: &str| manifest.replace("\"real\"", &format!("\"{id}\""));

        // A symlinked template directory.
        fs::write(elsewhere.join("template.toml"), named("linked-dir")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, fx.paths.template_dir("linked-dir")).unwrap();
        // A real directory whose data-base is a symlink.
        let linked_base = fx.paths.template_dir("linked-base");
        fs::create_dir_all(&linked_base).unwrap();
        fs::write(linked_base.join("template.toml"), named("linked-base")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("data-base"), linked_base.join("data-base"))
            .unwrap();
        // A real directory whose manifest is a symlink.
        let linked_manifest = fx.paths.template_dir("linked-manifest");
        fs::create_dir_all(linked_manifest.join("data-base")).unwrap();
        let outside_manifest = fx.root.join("manifest.toml");
        fs::write(&outside_manifest, named("linked-manifest")).unwrap();
        std::os::unix::fs::symlink(&outside_manifest, linked_manifest.join("template.toml"))
            .unwrap();
        for id in ["linked-dir", "linked-base", "linked-manifest"] {
            assert!(store.get(id).is_err(), "{id} must be rejected");
            assert!(
                store.with_data_base(id, |_| Ok(())).is_err(),
                "{id} must be rejected"
            );
        }
        let names: Vec<_> = store.list().unwrap().into_iter().map(|m| m.name).collect();
        assert_eq!(names, ["real"]);

        // Missing templates are not restored from symlinked previous versions or bases.
        fs::write(elsewhere.join("template.toml"), named("gone")).unwrap();
        let backup_link = fx.paths.templates_dir().join(".gone.old-link");
        std::os::unix::fs::symlink(&elsewhere, &backup_link).unwrap();
        let backup_base = fx.paths.templates_dir().join(".gone.old-base");
        fs::create_dir_all(&backup_base).unwrap();
        fs::write(backup_base.join("template.toml"), named("gone")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("data-base"), backup_base.join("data-base"))
            .unwrap();
        assert!(!store.recover_interrupted("gone").unwrap());
        assert!(store.get("gone").is_err());
        assert!(fx.paths.template_dir("gone").symlink_metadata().is_err());
        assert!(
            backup_link
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(elsewhere.join("data-base/app/f").exists());
    }

    #[test]
    fn unreadable_previous_versions_are_an_error_not_a_missing_candidate() {
        let fx = Fixture::new("tpl-unreadable-backup");
        let store = TemplateStore::new(fx.paths.clone());
        fake_template(&fx, "epic7-base", &["app"]);
        let dir = fx.paths.template_dir("epic7-base");
        let readable = fx.paths.templates_dir().join(".epic7-base.old-1");
        let unreadable = fx.paths.templates_dir().join(".epic7-base.old-2");
        copy_tree_reflink(&dir, &readable).unwrap();
        fs::rename(&dir, &unreadable).unwrap();
        if !make_unreadable(&unreadable.join("template.toml")) {
            eprintln!("skipping: running with privileges that bypass file permissions");
            return;
        }
        // Guessing `.old-1` could restore the wrong profile set.
        let err = store.get("epic7-base").unwrap_err();
        assert!(format!("{err:#}").contains("cannot tell"), "{err:#}");
        assert!(dir.symlink_metadata().is_err());
        assert!(readable.join("template.toml").is_file());
        assert!(unreadable.join("data-base/app/f").exists());
    }

    #[test]
    fn rebase_needs_a_real_replacement_before_removing_guest_payloads() {
        let fx = Fixture::new("tpl-rebase-replacement");
        let store = TemplateStore::new(fx.paths.clone());
        let pkg = "com.example.game";
        let obb = "media/0/Android/obb/com.example.game";
        let base = fake_template(&fx, "game-base", &[]);
        // Only empty or look-alike stand-ins in the template.
        fs::create_dir_all(base.join("app/~~t/com.example.game-EMPTY")).unwrap();
        fs::create_dir_all(base.join("app/~~u/com.example.game-LINK")).unwrap();
        std::os::unix::fs::symlink(
            fx.root.join("apk"),
            base.join("app/~~u/com.example.game-LINK/base.apk"),
        )
        .unwrap();
        put(&fx.root, "apk", "outside");
        fs::create_dir_all(base.join("app/~~v/com.example.game-ZERO")).unwrap();
        fs::write(base.join("app/~~v/com.example.game-ZERO/base.apk"), "").unwrap();
        fs::create_dir_all(base.join(obb)).unwrap();
        put(&base, &format!("{obb}/empty.obb"), "");

        let upper = guest(&fx, "guest-1", "game-base");
        let guest_apk = "app/~~g/com.example.game-G/base.apk";
        put(&upper, guest_apk, "guest apk");
        put(&upper, &format!("{obb}/main.obb"), "guest-only obb");
        put(&upper, &format!("{obb}/empty.obb"), "guest data");
        let before = snapshot(&upper);
        store
            .rebase_instance("guest-1", &[pkg.to_string()])
            .unwrap();
        assert_eq!(snapshot(&upper), before);

        // A real APK and real OBB files replace only the matching guest copies.
        put(
            &base,
            "app/~~w/com.example.game-REAL/base.apk",
            "template apk",
        );
        put(&base, &format!("{obb}/main.obb"), "template obb");
        put(&upper, &format!("{obb}/patch.obb"), "guest-only patch");
        let summary = store
            .rebase_instance("guest-1", &[pkg.to_string()])
            .unwrap();
        assert!(!upper.join("app/~~g/com.example.game-G").exists());
        assert!(!upper.join(format!("{obb}/main.obb")).exists());
        assert_eq!(
            fs::read_to_string(upper.join(format!("{obb}/patch.obb"))).unwrap(),
            "guest-only patch"
        );
        assert_eq!(
            fs::read_to_string(upper.join(format!("{obb}/empty.obb"))).unwrap(),
            "guest data"
        );
        assert_eq!(summary.reclaimed_bytes, 9 + 14);
        // Whiteout-like and symlinked guest entries are never removed.
        let link = upper.join(format!("{obb}/link.obb"));
        std::os::unix::fs::symlink("/nowhere", &link).unwrap();
        put(&base, &format!("{obb}/link.obb"), "template");
        store
            .rebase_instance("guest-1", &[pkg.to_string()])
            .unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    }

    #[test]
    fn with_data_base_validates_and_serializes_template_changes() {
        let fx = Fixture::new("tpl-with-base");
        let store = TemplateStore::new(fx.paths.clone());
        let base = fake_template(&fx, "epic7-base", &["app"]);
        // A manifest pointing elsewhere is never trusted.
        let manifest_path = fx.paths.template_manifest_path("epic7-base");
        let raw = fs::read_to_string(&manifest_path).unwrap();
        let forged = raw.replace(&base.display().to_string(), "/etc");
        assert_ne!(raw, forged);
        fs::write(&manifest_path, forged).unwrap();
        let seen = store
            .with_data_base("epic7-base", |p| Ok(p.to_path_buf()))
            .unwrap();
        assert_eq!(seen, base);

        // An interrupted update is restored before the callback runs.
        let dir = fx.paths.template_dir("epic7-base");
        let backup = fx.paths.templates_dir().join(".epic7-base.old-1");
        fs::rename(&dir, &backup).unwrap();
        store
            .with_data_base("epic7-base", |p| {
                assert!(p.join("app/f").exists());
                Ok(())
            })
            .unwrap();
        assert!(backup.symlink_metadata().is_err());

        // Deletion waits until the callback returns.
        let deleted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        store
            .with_data_base("epic7-base", |p| {
                let paths = fx.paths.clone();
                let flag = deleted.clone();
                let worker = std::thread::spawn(move || {
                    TemplateStore::new(paths).delete("epic7-base").unwrap();
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                });
                std::thread::sleep(std::time::Duration::from_millis(200));
                assert!(!deleted.load(std::sync::atomic::Ordering::SeqCst));
                assert!(p.join("app/f").exists());
                // Hand the worker over to the outer scope through the result.
                Ok(worker)
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(deleted.load(std::sync::atomic::Ordering::SeqCst));
        assert!(dir.symlink_metadata().is_err());
        assert!(store.with_data_base("epic7-base", |_| Ok(())).is_err());
    }
}
