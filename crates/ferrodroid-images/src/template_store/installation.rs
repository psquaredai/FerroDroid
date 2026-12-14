//! Start from an empty lower layer. Android installs this immutable set of
//! APKs into each guest's own writable layer. Never stage a copy of /data.
use super::*;
use anyhow::ensure;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

impl TemplateStore {
    /// The caller opens the exact base and split files returned by Android.
    /// No source paths, metadata, extra files or directory trees are copied.
    pub fn publish_installation(
        &self,
        game: &GameProfile,
        source: &ferrodroid_core::InstanceConfig,
        apks: Vec<fs::File>,
        expected_revision: Option<&str>,
    ) -> Result<bool> {
        let id = format!("{}-clean", game.id);
        validate_id(&id)?;
        validate_id(&source.id)?;
        ensure!(source.data_template.is_none(), "Choose a standalone source");
        ensure!(!apks.is_empty(), "Missing game installer");
        let staging = StagingDir::create(&self.paths.templates_dir(), &id)?;
        let base = staging.path().join("data-base");
        let installers = base.join("ferrodroid-apks");
        fs::create_dir_all(&installers)?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0u8; 128 * 1024];
        for (i, mut apk) in apks.into_iter().enumerate() {
            let meta = apk.metadata()?;
            ensure!(meta.is_file() && meta.len() > 0, "Empty or invalid APK");
            hash.update(meta.len().to_le_bytes());
            let mut out = fs::File::create_new(installers.join(format!("{i:04}.apk")))?;
            let mut size = 0;
            loop {
                let n = apk.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                hash.update(&buffer[..n]);
                out.write_all(&buffer[..n])?;
                size += n as u64;
            }
            ensure!(
                size == meta.len() && apk.metadata()?.modified()? == meta.modified()?,
                "Game changed during import. Finish updating in Google Play and retry."
            );
        }
        let digest = format!("{:x}", hash.finalize());
        let manifest = TemplateManifest {
            name: id.clone(),
            source_instance: source.id.clone(),
            base_image: source.image_name.clone(),
            sanitized_identity: true,
            game_packages: vec![game.package.clone()],
            installer_sha256: Some(digest.clone()),
            description: "APK installer only. Each player downloads game data separately.".into(),
            data_base: self.paths.template_data_base(&id),
        };
        write_file_atomic(
            &staging.path().join("template.toml"),
            toml::to_string_pretty(&manifest)?.as_bytes(),
        )?;
        sync_filesystem(staging.path())?;

        // Match the lock order of update_game. Keep slow APK reads outside
        // the locks and recheck both the version and guest state before swap.
        let layers = fs::File::open(&self.paths.data_root)?;
        layers
            .try_lock()
            .context("A guest is starting. Retry the import.")?;
        let _instances = lock_dir(&self.paths.instances_dir())?;
        let _templates = self.lock()?;
        self.recover_locked(&id)?;
        let target = self.paths.template_dir(&id);
        if let Some(expected) = expected_revision {
            let current = self.validated_layout(&id)?;
            ensure!(
                current.installer_sha256.as_deref() == Some(expected)
                    && current.game_packages == manifest.game_packages
                    && current.base_image == source.image_name,
                "Installation changed. Refresh the library before updating."
            );
            if expected == digest {
                return Ok(false);
            }
            ferrodroid_core::guard::guard_library_publish(&self.paths, &id)?;
            let backup = self.paths.templates_dir().join(format!(
                "{}{}",
                backup_prefix(&id),
                unique_suffix()
            ));
            replace_dir(staging, &target, &backup)?;
        } else {
            ensure!(
                ferrodroid_core::guard::template_dependents(&self.paths, &id)?.is_empty(),
                "Existing profiles still reference `{id}`."
            );
            ferrodroid_core::guard::guard_library_publish(&self.paths, &id)?;
            staging.publish(&target)?;
            sync_dir(&self.paths.templates_dir());
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance_store::test_support::Fixture;
    use ferrodroid_core::DevicePreset;

    #[test]
    fn only_installers_are_shared_and_updates_leave_players_untouched() {
        let fx = Fixture::new("library");
        let _daemon = fx.idle_daemon();
        let store = InstanceStore::new(fx.paths.clone());
        let templates = TemplateStore::new(fx.paths.clone());
        let game = game_profiles().iter().find(|g| g.id == "raid").unwrap();
        let source = store
            .create(crate::PLAY_STORE, "image", DevicePreset::Pixel8Pro)
            .unwrap();
        let data = fx.paths.instance_data_dir(crate::PLAY_STORE);
        fs::write(data.join("credentials"), "private").unwrap();
        fs::write(data.join("base.apk"), "base").unwrap();
        fs::write(data.join("split.apk"), "split").unwrap();
        let install = |old: Option<&str>| {
            templates.publish_installation(
                game,
                &source,
                vec![
                    fs::File::open(data.join("base.apk")).unwrap(),
                    fs::File::open(data.join("split.apk")).unwrap(),
                ],
                old,
            )
        };
        assert!(install(None).unwrap());
        let tpl = templates.get("raid-clean").unwrap();
        let hash = tpl.installer_sha256.as_deref();
        assert_eq!(tpl.single_game().unwrap().id, "raid");
        assert_eq!(fs::read_dir(&tpl.data_base).unwrap().count(), 1);
        let files = tpl.data_base.join("ferrodroid-apks");
        assert_eq!(fs::read_dir(&files).unwrap().count(), 2);
        assert_eq!(fs::read(files.join("0000.apk")).unwrap(), b"base");
        assert_eq!(fs::read(files.join("0001.apk")).unwrap(), b"split");
        assert!(install(None).is_err());
        assert!(!install(hash).unwrap());
        assert!(store.clone_instance(crate::PLAY_STORE, "leak").is_err());
        for cleaned in [true, false] {
            assert!(
                templates
                    .capture_from_instance("leak", crate::PLAY_STORE, "image", "", cleaned, false)
                    .is_err()
            );
        }
        let profile = store
            .create_configured("player", "image", DevicePreset::Pixel8Pro, |c| {
                c.data_template = Some(tpl.name.clone())
            })
            .unwrap();
        let save = fx.paths.instance_data_upper(&profile.id).join("player.db");
        fs::write(&save, "unchanged").unwrap();
        fs::write(data.join("base.apk"), "").unwrap();
        assert!(install(hash).is_err());
        assert_eq!(fs::read(files.join("0000.apk")).unwrap(), b"base");
        fs::write(data.join("base.apk"), "v2").unwrap();
        assert!(install(hash).unwrap());
        assert!(install(hash).is_err());
        assert_eq!(fs::read(files.join("0000.apk")).unwrap(), b"v2");
        assert_eq!(fs::read(&save).unwrap(), b"unchanged");
        assert_eq!(fs::read(data.join("credentials")).unwrap(), b"private");
        store
            .create("other", "image", DevicePreset::Pixel8Pro)
            .unwrap();
        assert!(
            templates
                .capture_from_instance("raid-clean", "other", "image", "", false, true)
                .is_err()
        );
        assert_eq!(fs::read(files.join("0000.apk")).unwrap(), b"v2");
    }
}
