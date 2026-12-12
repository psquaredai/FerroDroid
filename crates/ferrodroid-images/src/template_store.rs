use crate::instance_store::{
    InstanceStore, StagingDir, copy_tree_reflink, sanitize_name, unique_suffix, validate_id,
};
use anyhow::{Context, Result, bail};
use ferrodroid_core::FerroPaths;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Maximum length of an Android package name accepted by `rebase_instance`.
const MAX_PACKAGE_LEN: usize = 255;

/// Metadata describing a reusable Read-Only `/data` Game-Template (e.g. "epic7-base").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateManifest {
    pub name: String,
    pub description: String,
    pub source_instance: String,
    pub base_image: String,
    pub sanitized_identity: bool,
    pub data_base: PathBuf,
}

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

/// Return only existing private roots. Never descend into a linked ancestor.
pub fn guest_private_paths(base: &Path) -> Result<Vec<&'static Path>> {
    let mut paths = Vec::new();
    for rel in EPIC7_PRIVATE.iter().map(Path::new) {
        // Some Android images alias user/0 to data. Its target is already
        // handled above. Do not follow the link into the host filesystem.
        if rel.starts_with("user/0")
            && ancestors_are_real_dirs(base, Path::new("user/0"))?
            && fs::read_link(base.join("user/0"))
                .is_ok_and(|to| to == Path::new("/data/data") || to == Path::new("../data"))
        {
            continue;
        }
        if !ancestors_are_real_dirs(base, rel)? {
            bail!("unsafe parent of guest data {}", rel.display());
        }
        match base.join(rel).symlink_metadata() {
            Ok(meta) if meta.is_dir() || meta.is_file() => paths.push(rel),
            Ok(_) => bail!("unsafe guest data {}", rel.display()),
            Err(err) if err.kind() == ErrorKind::NotFound => (),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(paths)
}

impl TemplateManifest {
    pub fn read_for_base(base: &Path) -> Result<Self> {
        let parent = base.parent().context("missing template directory")?;
        let id = parent
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid template name")?;
        validate_id(id)?;
        Self::read_checked(&parent.join("template.toml"), id)
    }

    fn read_checked(path: &Path, id: &str) -> Result<Self> {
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
            if manifest_path.exists() {
                let raw = fs::read_to_string(&manifest_path)?;
                match toml::from_str::<TemplateManifest>(&raw) {
                    Ok(m) if m.name == dir_name => out.push(m),
                    Ok(m) => tracing::warn!(
                        "ignoring {}: stored name `{}` does not match its directory",
                        manifest_path.display(),
                        m.name
                    ),
                    Err(err) => {
                        tracing::warn!("ignoring invalid {}: {err}", manifest_path.display())
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    pub fn get(&self, name: &str) -> Result<TemplateManifest> {
        let id = sanitize_name(name)?;
        let path = self.paths.template_manifest_path(&id);
        if !path.exists() {
            bail!("game template `{id}` does not exist");
        }
        TemplateManifest::read_checked(&path, &id)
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
    /// and only published after the copy and identity sanitization succeeded. With
    /// `overwrite`, the previous template is moved aside and restored if publishing fails, so
    /// a failed capture never loses the existing template.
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

        let staging = StagingDir::create(&self.paths.templates_dir(), &tpl_id)?;
        let staged_data_base = self.relocate(
            &tpl_id,
            &self.paths.template_data_base(&tpl_id),
            staging.path(),
        )?;
        fs::create_dir_all(&staged_data_base)
            .with_context(|| format!("failed to create {}", staged_data_base.display()))?;
        copy_tree_reflink(&src_data, &staged_data_base).with_context(|| {
            format!("capturing template `{tpl_id}` failed; nothing was published")
        })?;

        if sanitize_identity {
            sanitize_template_identity(&staged_data_base).with_context(|| {
                format!(
                    "identity sanitization of template `{tpl_id}` failed; nothing was published"
                )
            })?;
        }

        let manifest = TemplateManifest {
            name: tpl_id.clone(),
            description: description.to_string(),
            source_instance: source_instance_id.to_string(),
            base_image: base_image.to_string(),
            sanitized_identity: sanitize_identity,
            data_base: self.paths.template_data_base(&tpl_id),
        };
        let raw = toml::to_string_pretty(&manifest)?;
        let staged_manifest = self.relocate(
            &tpl_id,
            &self.paths.template_manifest_path(&tpl_id),
            staging.path(),
        )?;
        fs::write(&staged_manifest, raw)
            .with_context(|| format!("failed to write {}", staged_manifest.display()))?;

        if replace_existing {
            let backup = self
                .paths
                .templates_dir()
                .join(format!(".{tpl_id}.old-{}", unique_suffix()));
            replace_dir(staging, &tpl_dir, &backup)?;
        } else {
            staging.publish(&tpl_dir)?;
        }
        Ok(manifest)
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        let id = sanitize_name(name)?;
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
        fs::remove_dir_all(&dir)
            .with_context(|| format!("failed to delete template {}", dir.display()))
    }

    /// After patching a master Game-Template (e.g. a big Epic Seven update), derived instances
    /// may have older shadowed copies of APKs or heavy assets sitting in their `data-upper`.
    ///
    /// `rebase_instance` surgically removes shadowed APK/OBB/asset files for the specified
    /// package names from `data-upper` so the instance immediately sees the fresh `data-base`
    /// patch, while **preserving** `/data/data/<pkg>/shared_prefs` & `databases` (account logins!).
    ///
    /// All package names are validated before anything is removed. Package directories are
    /// matched exactly (`<pkg>` or `<pkg>-<suffix>`), never by prefix, and removal never
    /// follows a symlink out of `data-upper`.
    pub fn rebase_instance(
        &self,
        instance_id: &str,
        package_names: &[String],
    ) -> Result<RebaseSummary> {
        validate_id(instance_id)?;
        let packages = validate_package_names(package_names)?;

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

        let mut summary = RebaseSummary::default();

        for pkg in &packages {
            // 1. Heavy external OBB & downloaded asset files in `/data/media/0/Android/...`,
            //    plus internal app code_cache / cache (never touches shared_prefs or databases!)
            // Epic Seven keeps config.db (or an OverlayFS mask hiding the
            // template copy) beside gameres. Never expose the old profile by
            // removing its whole files directory during an asset update.
            let mut assets = PathBuf::from("media/0/Android/data")
                .join(pkg)
                .join("files");
            if pkg == "com.stove.epic7.google" {
                assets.push("gameres");
            }
            let direct_targets = [
                PathBuf::from("media/0/Android/obb").join(pkg),
                assets,
                PathBuf::from("media/0/Android/data")
                    .join(pkg)
                    .join("cache"),
                PathBuf::from("data").join(pkg).join("cache"),
                PathBuf::from("data").join(pkg).join("code_cache"),
                PathBuf::from("user/0").join(pkg).join("cache"),
                PathBuf::from("user/0").join(pkg).join("code_cache"),
            ];

            for rel in direct_targets {
                remove_contained(&upper, &rel, &mut summary)?;
            }

            // 2. Shadowed APK/ART directories in `/data/app/~~<rand>/<pkg>-<rand>/` or `/data/app/<pkg>-...`
            let app_dir = upper.join("app");
            if app_dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                remove_matching_app_dirs(&app_dir, pkg, &mut summary, true)?;
            }
        }

        Ok(summary)
    }

    /// Rejects capture sources that do not exist or are derived from a template.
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
/// published.
fn replace_dir(staging: StagingDir, target: &Path, backup: &Path) -> Result<()> {
    fs::rename(target, backup).with_context(|| {
        format!(
            "failed to move existing {} aside; it was left unchanged",
            target.display()
        )
    })?;
    match staging.publish(target) {
        Ok(()) => {
            if let Err(err) = fs::remove_dir_all(backup) {
                tracing::warn!(
                    "replaced {}, but failed to remove the previous version at {}: {err}",
                    target.display(),
                    backup.display()
                );
            }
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
fn validate_package_name(pkg: &str) -> Result<()> {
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

/// Removes `base/rel` if present, without following symlinks out of `base`.
fn remove_contained(base: &Path, rel: &Path, summary: &mut RebaseSummary) -> Result<()> {
    if !ancestors_are_real_dirs(base, rel)? {
        tracing::warn!(
            "skipping {}: a parent directory is a symlink",
            base.join(rel).display()
        );
        return Ok(());
    }
    let target = base.join(rel);
    let meta = match target.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", target.display()));
        }
    };
    let bytes = dir_size(&target);
    if meta.is_dir() {
        fs::remove_dir_all(&target)
    } else {
        fs::remove_file(&target)
    }
    .with_context(|| format!("failed to remove shadowed path {}", target.display()))?;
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

/// Removes `<pkg>` / `<pkg>-<suffix>` directories in `app_dir`. Android 11+ wraps them in one
/// level of `~~<hash>` directories, which is searched when `descend` is set. Symlinks are
/// never followed or removed as matches.
fn remove_matching_app_dirs(
    app_dir: &Path,
    pkg: &str,
    summary: &mut RebaseSummary,
    descend: bool,
) -> Result<()> {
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
            let bytes = dir_size(&path);
            fs::remove_dir_all(&path)
                .with_context(|| format!("failed to remove shadowed path {}", path.display()))?;
            summary.reclaimed_bytes += bytes;
            summary.removed_paths.push(path);
        } else if descend && name.starts_with("~~") {
            // Android 11+ randomized wrapper directory: `/data/app/~~<hash>/<pkg>-<hash>`
            remove_matching_app_dirs(&path, pkg, summary, false)?;
        }
    }
    Ok(())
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
    use crate::instance_store::test_support::{Fixture, leftovers, make_unreadable};
    use ferrodroid_core::{DevicePreset, InstanceConfig};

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
        master(&fx, "e7-master", "v1");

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
        let upper = paths.instance_data_upper("e7-1");
        let files = upper.join("media/0/Android/data").join(PKG).join("files");
        fs::create_dir_all(files.join("gameres")).unwrap();
        fs::write(files.join("config.db"), b"guest").unwrap();
        fs::write(
            upper
                .join("media/0/Android/data")
                .join(PKG)
                .join("files/gameres/old.pack"),
            vec![1u8; 2048],
        )
        .unwrap();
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
        assert!(!files.join("gameres").exists());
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
        let upper = fx.paths.instance_data_upper("e7-1");
        let pkg = "com.example.game";
        let keep = [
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
            "media/0/Android/data/com.example.game/files",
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
        assert_eq!(summary.removed_paths.len(), remove.len());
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
        let upper = fx.paths.instance_data_upper("e7-1");
        fs::create_dir_all(&upper).unwrap();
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
}
