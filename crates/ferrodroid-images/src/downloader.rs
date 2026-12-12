use anyhow::{Context, Result, bail};
use ferrodroid_core::FerroPaths;
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{ImageManifest, ImageStore};

pub const OTA_SYSTEM_GAPPS_URL: &str =
    "https://ota.waydro.id/system/lineage/waydroid_x86_64/GAPPS.json";
pub const OTA_SYSTEM_VANILLA_URL: &str =
    "https://ota.waydro.id/system/lineage/waydroid_x86_64/VANILLA.json";
pub const OTA_VENDOR_MAINLINE_URL: &str =
    "https://ota.waydro.id/vendor/waydroid_x86_64/MAINLINE.json";

/// Android 13 `libndk_translation` prebuilt archive.
pub const LIBNDK_ANDROID13_URL: &str = "https://github.com/supremegamers/vendor_google_proprietary_ndk_translation-prebuilt/archive/68734c52556d3d7a6db34c603dd9276915c29f2f.zip";

/// Android 13 `libhoudini` prebuilt archive (recommended for ARM64 games like Epic Seven).
pub const LIBHOUDINI_ANDROID13_URL: &str = "https://github.com/supremegamers/vendor_intel_proprietary_houdini/archive/2f8f088671182e17e67321e098e8411a3972a628.zip";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageChannel {
    Gapps,
    Vanilla,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OtaResponse {
    pub response: Vec<OtaBuild>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OtaBuild {
    pub filename: String,
    pub url: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub size: u64,
}

pub fn parse_latest_ota(json: &str) -> Result<OtaBuild> {
    let parsed: OtaResponse =
        serde_json::from_str(json).context("failed to parse Waydroid OTA JSON")?;
    parsed
        .response
        .into_iter()
        .next()
        .context("Waydroid OTA JSON returned an empty response list")
}

/// Fetches the latest LineageOS x86_64 system + vendor zips from `ota.waydro.id`,
/// extracts `system.img` and `vendor.img`, and registers the image in `ImageStore`.
pub fn download_lineage_image(
    paths: &FerroPaths,
    image_name: &str,
    channel: ImageChannel,
) -> Result<ImageManifest> {
    paths.ensure_base_dirs()?;
    let system_ota_url = match channel {
        ImageChannel::Gapps => OTA_SYSTEM_GAPPS_URL,
        ImageChannel::Vanilla => OTA_SYSTEM_VANILLA_URL,
    };

    println!("Fetching latest system OTA metadata from {system_ota_url}...");
    let sys_json = curl_fetch_string(system_ota_url)?;
    let sys_build = parse_latest_ota(&sys_json)?;

    println!("Fetching latest vendor OTA metadata from {OTA_VENDOR_MAINLINE_URL}...");
    let ven_json = curl_fetch_string(OTA_VENDOR_MAINLINE_URL)?;
    let ven_build = parse_latest_ota(&ven_json)?;

    let target_dir = paths.image_dir(image_name);
    let cache_dir = target_dir.join(".download");
    fs::create_dir_all(&cache_dir)?;

    let sys_zip = cache_dir.join(&sys_build.filename);
    let ven_zip = cache_dir.join(&ven_build.filename);

    println!(
        "Downloading system image ({}, ~{} MiB)...",
        sys_build.filename,
        sys_build.size / (1024 * 1024)
    );
    curl_download_file(&sys_build.url, &sys_zip)?;

    println!(
        "Downloading vendor image ({}, ~{} MiB)...",
        ven_build.filename,
        ven_build.size / (1024 * 1024)
    );
    curl_download_file(&ven_build.url, &ven_zip)?;

    println!(
        "Extracting system.img and vendor.img into {}...",
        target_dir.display()
    );
    unzip_file(&sys_zip, &target_dir)?;
    unzip_file(&ven_zip, &target_dir)?;

    // Clean up downloaded zips to save disk space.
    let _ = fs::remove_dir_all(&cache_dir);

    let system_img = target_dir.join("system.img");
    let vendor_img = target_dir.join("vendor.img");
    if !system_img.exists() || !vendor_img.exists() {
        bail!(
            "extraction succeeded but system.img or vendor.img missing in {}",
            target_dir.display()
        );
    }

    let store = ImageStore::new(paths.clone());
    let android_ver = if sys_build.version.is_empty() {
        "13".to_string()
    } else {
        sys_build.version
    };

    let manifest = ImageManifest {
        name: image_name.to_string(),
        android_version: android_ver,
        arch: "x86_64".to_string(),
        has_gapps: channel == ImageChannel::Gapps,
        system_img,
        vendor_img,
    };

    let raw = toml::to_string_pretty(&manifest)?;
    fs::write(target_dir.join("image.toml"), raw)?;
    // Verify readable via ImageStore
    store.get_image(image_name)
}

/// Downloads and installs Android 13 `libndk_translation` (ARM64 + ARM32 binary translation)
/// as a clean Read-Only OverlayFS layer under `<data_root>/overlays/libndk_translation`.
pub fn install_libndk_overlay(paths: &FerroPaths) -> Result<PathBuf> {
    paths.ensure_base_dirs()?;
    let overlay_root = paths.overlays_dir().join("libndk_translation");
    let staging = paths.overlays_dir().join(".libndk-staging");
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;

    let archive = staging.join("libndk.zip");
    println!("Downloading Android 13 libndk_translation (ARM64/ARM32)...");
    curl_download_file(LIBNDK_ANDROID13_URL, &archive)?;

    println!("Extracting libndk_translation overlay...");
    unzip_file(&archive, &staging)?;

    // Locate the extracted `prebuilts` directory inside the GitHub archive folder.
    let prebuilts_dir = find_dir_named(&staging, "prebuilts")
        .context("could not locate `prebuilts/` directory inside libndk_translation archive")?;

    let _ = fs::remove_dir_all(&overlay_root);
    let system_overlay_dir = overlay_root.join("system");
    fs::create_dir_all(&system_overlay_dir)?;

    let status = Command::new("cp")
        .args(["-a", "."])
        .current_dir(&prebuilts_dir)
        .arg(&system_overlay_dir)
        .status()
        .context("failed to copy libndk prebuilts into overlay")?;
    if !status.success() {
        bail!("copying libndk prebuilts failed");
    }

    let _ = fs::remove_dir_all(&staging);
    Ok(overlay_root)
}

/// Downloads and installs Android 13 `libhoudini` (ARM64 + ARM32 binary translation)
/// as a clean Read-Only OverlayFS layer under `<data_root>/overlays/libhoudini`.
///
/// Intentionally omits any `binfmt_misc` init scripts because Android APKs run in-process
/// via Zygote (`ro.dalvik.vm.native.bridge=libhoudini.so`) without touching host kernel tables.
pub fn install_libhoudini_overlay(paths: &FerroPaths) -> Result<PathBuf> {
    paths.ensure_base_dirs()?;
    let overlay_root = paths.overlays_dir().join("libhoudini");
    let staging = paths.overlays_dir().join(".libhoudini-staging");
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;

    let archive = staging.join("libhoudini.zip");
    println!("Downloading Android 13 libhoudini (ARM64/ARM32)...");
    curl_download_file(LIBHOUDINI_ANDROID13_URL, &archive)?;

    println!("Extracting libhoudini overlay...");
    unzip_file(&archive, &staging)?;

    let prebuilts_dir = find_dir_named(&staging, "prebuilts")
        .context("could not locate `prebuilts/` directory inside libhoudini archive")?;

    let _ = fs::remove_dir_all(&overlay_root);
    let system_overlay_dir = overlay_root.join("system");
    fs::create_dir_all(&system_overlay_dir)?;

    let status = Command::new("cp")
        .args(["-a", "."])
        .current_dir(&prebuilts_dir)
        .arg(&system_overlay_dir)
        .status()
        .context("failed to copy libhoudini prebuilts into overlay")?;
    if !status.success() {
        bail!("copying libhoudini prebuilts failed");
    }

    // Ensure world-readable permissions so Android UIDs inside containers can load libhoudini.so.
    let _ = Command::new("chmod")
        .args(["-R", "a+rX"])
        .arg(&overlay_root)
        .status();

    let _ = fs::remove_dir_all(&staging);
    Ok(overlay_root)
}

fn find_dir_named(root: &Path, target_name: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name() == target_name {
                return Some(path);
            }
            if let Some(found) = find_dir_named(&path, target_name) {
                return Some(found);
            }
        }
    }
    None
}

fn curl_fetch_string(url: &str) -> Result<String> {
    let output = Command::new("curl")
        .args(["-fsSL", url])
        .output()
        .with_context(|| format!("failed to run curl for {url}"))?;
    if !output.status.success() {
        bail!(
            "curl failed for {url}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8(output.stdout).context("non-UTF8 response from OTA endpoint")
}

fn curl_download_file(url: &str, dest: &Path) -> Result<()> {
    let status = Command::new("curl")
        .args(["-fL", "-C", "-", "--progress-bar", "-o"])
        .arg(dest)
        .arg(url)
        .status()
        .with_context(|| format!("failed to invoke curl for {url}"))?;
    if !status.success() {
        bail!("download failed for {url}");
    }
    Ok(())
}

fn unzip_file(zip_path: &Path, dest_dir: &Path) -> Result<()> {
    let status = Command::new("unzip")
        .args(["-o", "-q"])
        .arg(zip_path)
        .arg("-d")
        .arg(dest_dir)
        .status()
        .with_context(|| format!("failed to invoke unzip on {}", zip_path.display()))?;
    if !status.success() {
        bail!("unzip failed for {}", zip_path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_waydroid_ota_json_payload() {
        let sample = r#"{
            "response": [
                {
                    "datetime": 1730000000,
                    "filename": "lineage-20.0-20250101-GAPPS-waydroid_x86_64-system.zip",
                    "id": "abc123",
                    "size": 1073741824,
                    "url": "https://sourceforge.net/projects/waydroid/files/images/system/lineage/waydroid_x86_64/lineage-20.0-20250101-GAPPS-waydroid_x86_64-system.zip/download",
                    "version": "20.0"
                }
            ]
        }"#;

        let build = parse_latest_ota(sample).unwrap();
        assert!(build.filename.contains("GAPPS-waydroid_x86_64"));
        assert_eq!(build.version, "20.0");
        assert_eq!(build.size, 1073741824);
    }
}
