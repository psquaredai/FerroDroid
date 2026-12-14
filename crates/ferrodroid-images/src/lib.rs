mod archive;
mod artifact;
pub mod downloader;
#[cfg(test)]
mod downloader_tests;
pub mod game_profile;
pub mod instance_store;
mod publish;
pub mod template_store;
#[cfg(test)]
mod test_zip;

use anyhow::{Context, Result, bail};
use ferrodroid_core::FerroPaths;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Standalone Android instance reserved for Google Play credentials.
pub const PLAY_STORE: &str = "play-store";

pub use downloader::{
    ImageChannel, download_lineage_image, install_libhoudini_overlay, install_libndk_overlay,
};
pub use instance_store::InstanceStore;
pub use publish::lock_guest_layers;
pub use template_store::{RebaseSummary, TemplateManifest, TemplateStore};

/// Recommended Waydroid / LineageOS 20 (Android 13 x86_64 GAPPS) image channels for mobile gaming.
pub const LINEAGE_20_SYSTEM_URL: &str =
    "https://sourceforge.net/projects/waydroid/files/images/system/lineage/waydroid_x86_64/";
pub const LINEAGE_20_VENDOR_URL: &str =
    "https://sourceforge.net/projects/waydroid/files/images/vendor/waydroid_x86_64/";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageManifest {
    pub name: String,
    pub android_version: String,
    pub arch: String,
    pub has_gapps: bool,
    pub system_img: PathBuf,
    pub vendor_img: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ImageStore {
    paths: FerroPaths,
}

impl ImageStore {
    pub fn new(paths: FerroPaths) -> Self {
        Self { paths }
    }

    pub fn list_images(&self) -> Result<Vec<ImageManifest>> {
        let images_dir = self.paths.images_dir();
        if !images_dir.exists() {
            return Ok(Vec::new());
        }

        let mut results = Vec::new();
        for entry in fs::read_dir(&images_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let manifest_path = entry.path().join("image.toml");
            if manifest_path.exists() {
                let raw = fs::read_to_string(&manifest_path)?;
                if let Ok(manifest) = toml::from_str::<ImageManifest>(&raw) {
                    results.push(manifest);
                }
            }
        }
        results.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(results)
    }

    pub fn get_image(&self, name: &str) -> Result<ImageManifest> {
        let manifest_path = self.paths.image_dir(name).join("image.toml");
        if !manifest_path.exists() {
            bail!(
                "image `{name}` is not registered at {}",
                manifest_path.display()
            );
        }
        let raw = fs::read_to_string(&manifest_path)
            .with_context(|| format!("failed to read {}", manifest_path.display()))?;
        toml::from_str(&raw)
            .with_context(|| format!("invalid image manifest {}", manifest_path.display()))
    }

    /// Registers a local `system.img` and `vendor.img` pair into the FerroDroid image store
    /// (either copying or symlinking them so no gigabytes are wasted).
    pub fn import_local_image(
        &self,
        name: &str,
        system_src: &Path,
        vendor_src: &Path,
        android_version: &str,
        has_gapps: bool,
        symlink: bool,
    ) -> Result<ImageManifest> {
        use publish::{Layer, Retain, Transaction};
        ferrodroid_core::validation::validate_name_component("image name", name)
            .map_err(anyhow::Error::msg)?;
        self.paths.ensure_base_dirs()?;
        let target_dir = self.paths.image_dir(name);
        let layer = Layer::Image(name);
        layer.check(&self.paths)?;
        for src in [system_src, vendor_src] {
            if !src.is_file() || fs::metadata(src)?.len() == 0 {
                bail!("expected a non-empty image file at {}", src.display());
            }
            if symlink
                && target_dir.exists()
                && fs::canonicalize(src)?.starts_with(fs::canonicalize(&target_dir)?)
            {
                bail!("cannot link to an image inside the directory being replaced");
            }
        }
        let tx = Transaction::begin(&self.paths.images_dir(), name, Retain::Nothing)?;
        let staging = tx.fresh_staging_dir()?;
        place_image_file(system_src, &staging.join("system.img"), symlink)?;
        place_image_file(vendor_src, &staging.join("vendor.img"), symlink)?;

        let manifest = ImageManifest {
            name: name.to_string(),
            android_version: android_version.to_string(),
            arch: "x86_64".to_string(),
            has_gapps,
            system_img: target_dir.join("system.img"),
            vendor_img: target_dir.join("vendor.img"),
        };

        let raw = toml::to_string_pretty(&manifest)?;
        fs::write(staging.join("image.toml"), raw)?;
        instance_store::sync_filesystem(&staging)?;
        layer.publish(&self.paths, tx)?;
        Ok(manifest)
    }
}

fn place_image_file(src: &Path, dst: &Path, symlink: bool) -> Result<()> {
    let abs_src = fs::canonicalize(src)
        .with_context(|| format!("failed to canonicalize {}", src.display()))?;
    if symlink {
        #[cfg(unix)]
        std::os::unix::fs::symlink(&abs_src, dst).with_context(|| {
            format!(
                "failed to symlink {} -> {}",
                abs_src.display(),
                dst.display()
            )
        })?;
    } else {
        fs::copy(&abs_src, dst).with_context(|| {
            format!("failed to copy {} -> {}", abs_src.display(), dst.display())
        })?;
    }
    Ok(())
}
