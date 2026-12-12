pub mod downloader;
pub mod instance_store;
pub mod template_store;

use anyhow::{Context, Result, bail};
use ferrodroid_core::FerroPaths;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub use downloader::{
    ImageChannel, download_lineage_image, install_libhoudini_overlay, install_libndk_overlay,
};
pub use instance_store::InstanceStore;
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
        if !system_src.exists() {
            bail!("system image does not exist: {}", system_src.display());
        }
        if !vendor_src.exists() {
            bail!("vendor image does not exist: {}", vendor_src.display());
        }

        let target_dir = self.paths.image_dir(name);
        fs::create_dir_all(&target_dir)?;

        let system_dst = target_dir.join("system.img");
        let vendor_dst = target_dir.join("vendor.img");

        place_image_file(system_src, &system_dst, symlink)?;
        place_image_file(vendor_src, &vendor_dst, symlink)?;

        let manifest = ImageManifest {
            name: name.to_string(),
            android_version: android_version.to_string(),
            arch: "x86_64".to_string(),
            has_gapps,
            system_img: system_dst,
            vendor_img: vendor_dst,
        };

        let raw = toml::to_string_pretty(&manifest)?;
        fs::write(target_dir.join("image.toml"), raw)?;
        Ok(manifest)
    }
}

fn place_image_file(src: &Path, dst: &Path, symlink: bool) -> Result<()> {
    if dst.exists() || dst.symlink_metadata().is_ok() {
        fs::remove_file(dst)?;
    }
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
