//! Downloads of Waydroid base images and ARM translation layers.
//!
//! # Trust model
//!
//! Nothing is extracted before its exact size and SHA-256 digest match a trusted value:
//!
//! * **Waydroid system and vendor zips.** The digest comes from the OTA channel metadata on
//!   `ota.waydro.id` (HTTPS), not from the download mirror. Upstream generates each entry
//!   with `append.py` in `github.com/waydroid/OTA`, which stores the SHA-256 of the zip as
//!   `id` and its byte size as `size`; the Waydroid client itself rejects a zip whose
//!   SHA-256 differs from `id` (`tools/helpers/images.py`). An entry without a valid
//!   64-digit hex `id` or a positive `size` is refused, never downloaded unverified.
//! * **ARM translation archives.** The GitHub archives are pinned by commit, size and
//!   SHA-256 (see [`LIBNDK_ANDROID13_SHA256`] and [`LIBHOUDINI_ANDROID13_SHA256`] for the
//!   provenance of each pin).
//!
//! Verified archives must also have the exact expected layout (see the `archive` module),
//! and the new files replace the installed ones in one atomic step (see the `publish`
//! module). A corrupt, truncated, interrupted or mismatched download, or a failed
//! extraction, leaves the installed image pair, its manifest and the installed overlays
//! unchanged.
//!
//! # Updating a pinned ARM archive
//!
//! 1. Choose the new commit in the upstream repository and build the archive URL
//!    `https://github.com/<owner>/<repo>/archive/<full commit id>.zip`.
//! 2. Download exactly that URL over HTTPS into a new, empty temporary directory and record
//!    its size (`stat -c %s`) and SHA-256 (`sha256sum`). Do not run anything from it.
//! 3. Confirm that these bytes are the upstream archive with a source that did not come
//!    from your own download, for example the MD5 that `casualsnek/waydroid_script` pins for
//!    the same URL in `stuff/houdini.py` or `stuff/ndk.py`, or by comparing the extracted
//!    tree with a `git` checkout of the same commit. A digest computed only from your own
//!    download is not independent verification.
//! 4. Update the URL, SHA-256, size and top-level directory (`<repo>-<commit>`) constants
//!    together and replace the provenance note with the new commit, date and cross-check.
//! 5. Run `cargo test -p ferrodroid-images` and install the overlay once on a test system.

use anyhow::{Context, Result, anyhow, bail};
use ferrodroid_core::FerroPaths;
use ferrodroid_core::validation::validate_name_component;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::archive;
use crate::artifact::{
    CurlFetcher, ExpectedArtifact, Fetcher, Sha256Digest, fetch_verified, require_https,
};
use crate::instance_store::sync_filesystem;
use crate::publish::{Layer, Retain, Transaction};
use crate::{ImageManifest, ImageStore};

pub const OTA_SYSTEM_GAPPS_URL: &str =
    "https://ota.waydro.id/system/lineage/waydroid_x86_64/GAPPS.json";
pub const OTA_SYSTEM_VANILLA_URL: &str =
    "https://ota.waydro.id/system/lineage/waydroid_x86_64/VANILLA.json";
pub const OTA_VENDOR_MAINLINE_URL: &str =
    "https://ota.waydro.id/vendor/waydroid_x86_64/MAINLINE.json";

/// Largest OTA zip accepted from metadata, so a bogus `size` cannot fill the disk.
const MAX_OTA_ZIP_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// File in an image directory that records where the image pair came from.
pub const IMAGE_SOURCE_FILE: &str = "image-source.toml";

/// Android 13 `libndk_translation` prebuilt archive.
pub const LIBNDK_ANDROID13_URL: &str = "https://github.com/supremegamers/vendor_google_proprietary_ndk_translation-prebuilt/archive/68734c52556d3d7a6db34c603dd9276915c29f2f.zip";

/// SHA-256 of [`LIBNDK_ANDROID13_URL`].
///
/// Provenance: downloaded over HTTPS on 2026-12-13 into a disposable directory. Its MD5
/// `0b2207c490fcb400aa5c87fcf0d52d38` matches the independent pin for the same URL in
/// `casualsnek/waydroid_script` (`stuff/ndk.py`, Android 13 entry, checked at commit
/// `4a50dabd97fcb632a608b1421105258862a5b994`).
pub const LIBNDK_ANDROID13_SHA256: &str =
    "a142d1586c9eafb5edf62277110f2128bc03066179a6783bcaa33ee322e1cbd0";

/// Size in bytes of [`LIBNDK_ANDROID13_URL`].
pub const LIBNDK_ANDROID13_SIZE: u64 = 17_827_087;

/// Android 13 `libhoudini` prebuilt archive (recommended for ARM64 games like Epic Seven).
pub const LIBHOUDINI_ANDROID13_URL: &str = "https://github.com/supremegamers/vendor_intel_proprietary_houdini/archive/2f8f088671182e17e67321e098e8411a3972a628.zip";

/// SHA-256 of [`LIBHOUDINI_ANDROID13_URL`].
///
/// Provenance: downloaded over HTTPS on 2026-12-13 into a disposable directory. Its MD5
/// `37fe0899f1e4da7f9a724cca1c1ab1ea` matches the independent pin for the same URL in
/// `casualsnek/waydroid_script` (`stuff/houdini.py`, Android 13 entry, checked at commit
/// `4a50dabd97fcb632a608b1421105258862a5b994`).
pub const LIBHOUDINI_ANDROID13_SHA256: &str =
    "2e82cdc88ddc4d418f7fb861aeebb7c49c83a91b97f57da10510b5e1146a4ed5";

/// Size in bytes of [`LIBHOUDINI_ANDROID13_URL`].
pub const LIBHOUDINI_ANDROID13_SIZE: u64 = 75_152_963;

/// A translation-layer archive pinned by URL, size and digest, and the layout it must have.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PinnedArchive<'a> {
    pub label: &'a str,
    /// Directory below `<data_root>/overlays` that the daemon mounts.
    pub overlay_name: &'a str,
    pub url: &'a str,
    pub sha256: &'a str,
    pub size: u64,
    /// The only top-level directory of the archive (`<repo>-<commit>`).
    pub top_dir: &'a str,
    /// Directory inside `top_dir` that becomes `system/` of the overlay.
    pub payload_dir: &'a str,
    /// Staging directory used by earlier FerroDroid versions, removed when found.
    pub legacy_staging: &'a str,
}

pub(crate) const LIBNDK_ANDROID13: PinnedArchive<'static> = PinnedArchive {
    label: "libndk_translation",
    overlay_name: "libndk_translation",
    url: LIBNDK_ANDROID13_URL,
    sha256: LIBNDK_ANDROID13_SHA256,
    size: LIBNDK_ANDROID13_SIZE,
    top_dir: "vendor_google_proprietary_ndk_translation-prebuilt-68734c52556d3d7a6db34c603dd9276915c29f2f",
    payload_dir: "prebuilts",
    legacy_staging: ".libndk-staging",
};

pub(crate) const LIBHOUDINI_ANDROID13: PinnedArchive<'static> = PinnedArchive {
    label: "libhoudini",
    overlay_name: "libhoudini",
    url: LIBHOUDINI_ANDROID13_URL,
    sha256: LIBHOUDINI_ANDROID13_SHA256,
    size: LIBHOUDINI_ANDROID13_SIZE,
    top_dir: "vendor_intel_proprietary_houdini-2f8f088671182e17e67321e098e8411a3972a628",
    payload_dir: "prebuilts",
    legacy_staging: ".libhoudini-staging",
};

impl PinnedArchive<'_> {
    pub(crate) fn artifact(&self) -> Result<ExpectedArtifact> {
        let sha256 = Sha256Digest::parse_hex(self.sha256)
            .with_context(|| format!("invalid pinned digest for {}", self.label))?;
        require_https(self.url)?;
        if self.size == 0 {
            bail!("invalid pinned size for {}", self.label);
        }
        Ok(ExpectedArtifact {
            url: self.url.to_string(),
            file_name: format!("{} archive", self.label),
            sha256,
            size: self.size,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageChannel {
    Gapps,
    Vanilla,
}

impl ImageChannel {
    fn system_ota_url(self) -> &'static str {
        match self {
            ImageChannel::Gapps => OTA_SYSTEM_GAPPS_URL,
            ImageChannel::Vanilla => OTA_SYSTEM_VANILLA_URL,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct OtaResponse {
    pub response: Vec<OtaBuild>,
}

/// One entry of a Waydroid OTA channel.
#[derive(Debug, Clone, Deserialize)]
pub struct OtaBuild {
    pub filename: String,
    pub url: String,
    #[serde(default)]
    pub version: String,
    /// Size of the zip in bytes. `0` (missing) makes the entry unusable.
    #[serde(default)]
    pub size: u64,
    /// SHA-256 of the zip as 64 hex digits. Missing or malformed makes the entry unusable.
    #[serde(default)]
    pub id: String,
    /// Build time (Unix seconds); the newest entry is selected.
    #[serde(default)]
    pub datetime: i64,
    /// `GAPPS`, `VANILLA` or `MAINLINE`.
    #[serde(default)]
    pub romtype: String,
}

/// Which half of the image pair an OTA entry provides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OtaPart {
    System(ImageChannel),
    Vendor,
}

impl OtaPart {
    fn label(self) -> &'static str {
        match self {
            OtaPart::System(_) => "system",
            OtaPart::Vendor => "vendor",
        }
    }

    /// The only file the zip may contain.
    fn member(self) -> &'static str {
        match self {
            OtaPart::System(_) => "system.img",
            OtaPart::Vendor => "vendor.img",
        }
    }

    fn romtype(self) -> &'static str {
        match self {
            OtaPart::System(ImageChannel::Gapps) => "GAPPS",
            OtaPart::System(ImageChannel::Vanilla) => "VANILLA",
            OtaPart::Vendor => "MAINLINE",
        }
    }
}

impl OtaBuild {
    /// Checks this entry against what `part` must look like and returns the artifact with
    /// the size and digest the OTA channel published for it.
    fn expected_artifact(&self, part: OtaPart) -> Result<ExpectedArtifact> {
        validate_name_component("OTA file name", &self.filename).map_err(|msg| anyhow!(msg))?;
        let romtype = part.romtype();
        if !self.filename.ends_with(&format!("-{}.zip", part.label()))
            || !self.filename.contains(&format!("-{romtype}-"))
        {
            bail!(
                "OTA file name `{}` is not a {romtype} {} zip",
                self.filename,
                part.label()
            );
        }
        if !self.romtype.is_empty() && self.romtype != romtype {
            bail!(
                "OTA entry has romtype `{}`, expected `{romtype}`",
                self.romtype
            );
        }
        require_https(&self.url)?;
        let sha256 = Sha256Digest::parse_hex(&self.id).context(
            "the OTA `id` field is not the SHA-256 digest Waydroid publishes for the zip; \
             refusing a download that cannot be verified",
        )?;
        if self.size == 0 || self.size > MAX_OTA_ZIP_BYTES {
            bail!("OTA entry lists an implausible size of {} bytes", self.size);
        }
        if self.version.len() > 32
            || !self
                .version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            bail!("OTA entry has an invalid version {:?}", self.version);
        }
        Ok(ExpectedArtifact {
            url: self.url.clone(),
            file_name: self.filename.clone(),
            sha256,
            size: self.size,
        })
    }
}

/// Parses an OTA channel and returns its newest entry (highest `datetime`; the first one
/// on ties, matching the newest-first order upstream writes).
pub fn parse_latest_ota(json: &str) -> Result<OtaBuild> {
    let parsed: OtaResponse =
        serde_json::from_str(json).context("failed to parse Waydroid OTA JSON")?;
    let mut newest: Option<OtaBuild> = None;
    for build in parsed.response {
        if newest.as_ref().is_none_or(|n| build.datetime > n.datetime) {
            newest = Some(build);
        }
    }
    newest.context("Waydroid OTA JSON returned an empty response list")
}

/// Provenance of an installed image pair, written next to `image.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ImageSource {
    pub system: SourceArtifact,
    pub vendor: SourceArtifact,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SourceArtifact {
    pub metadata_url: String,
    pub file_name: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub datetime: i64,
}

impl SourceArtifact {
    fn new(metadata_url: &str, build: &OtaBuild, artifact: &ExpectedArtifact) -> Self {
        Self {
            metadata_url: metadata_url.to_string(),
            file_name: artifact.file_name.clone(),
            url: artifact.url.clone(),
            sha256: artifact.sha256.to_hex(),
            size: artifact.size,
            datetime: build.datetime,
        }
    }
}

/// Fetches the latest LineageOS x86_64 system + vendor zips listed on `ota.waydro.id`,
/// verifies both against the published size and SHA-256, extracts `system.img` and
/// `vendor.img` and registers the pair in `ImageStore`. An existing image of the same name
/// is replaced only once the new pair is complete.
pub fn download_lineage_image(
    paths: &FerroPaths,
    image_name: &str,
    channel: ImageChannel,
) -> Result<ImageManifest> {
    download_lineage_image_with(&CurlFetcher, paths, image_name, channel)
}

pub(crate) fn download_lineage_image_with(
    fetcher: &dyn Fetcher,
    paths: &FerroPaths,
    image_name: &str,
    channel: ImageChannel,
) -> Result<ImageManifest> {
    validate_name_component("image name", image_name).map_err(|msg| anyhow!(msg))?;
    paths.ensure_base_dirs()?;

    let layer = Layer::Image(image_name);
    layer.check(paths)?;
    let system_url = channel.system_ota_url();
    let (system_build, system) = latest_artifact(fetcher, system_url, OtaPart::System(channel))?;
    let (vendor_build, vendor) =
        latest_artifact(fetcher, OTA_VENDOR_MAINLINE_URL, OtaPart::Vendor)?;

    let tx = Transaction::begin(&paths.images_dir(), image_name, Retain::Nothing)?;
    tx.prune_downloads(&[system.cache_file_name(), vendor.cache_file_name()])?;
    let downloads = tx.downloads_dir()?;

    println!(
        "Downloading system image ({}, ~{} MiB)...",
        system.file_name,
        system.size / (1024 * 1024)
    );
    let system_zip = fetch_verified(fetcher, &system, &downloads)?;
    println!(
        "Downloading vendor image ({}, ~{} MiB)...",
        vendor.file_name,
        vendor.size / (1024 * 1024)
    );
    let vendor_zip = fetch_verified(fetcher, &vendor, &downloads)?;
    println!("Verified size and SHA-256 of both zips against the Waydroid OTA metadata.");

    let staging = tx.fresh_staging_dir()?;
    println!("Extracting system.img and vendor.img...");
    extract_ota_image(&system_zip, OtaPart::System(channel), &staging)?;
    extract_ota_image(&vendor_zip, OtaPart::Vendor, &staging)?;

    let target_dir = paths.image_dir(image_name);
    let android_version = if system_build.version.is_empty() {
        "13".to_string()
    } else {
        system_build.version.clone()
    };
    let manifest = ImageManifest {
        name: image_name.to_string(),
        android_version,
        arch: "x86_64".to_string(),
        has_gapps: channel == ImageChannel::Gapps,
        system_img: target_dir.join("system.img"),
        vendor_img: target_dir.join("vendor.img"),
    };
    write_new_file(
        &staging.join("image.toml"),
        &toml::to_string_pretty(&manifest)?,
    )?;
    let source = ImageSource {
        system: SourceArtifact::new(system_url, &system_build, &system),
        vendor: SourceArtifact::new(OTA_VENDOR_MAINLINE_URL, &vendor_build, &vendor),
    };
    write_new_file(
        &staging.join(IMAGE_SOURCE_FILE),
        &toml::to_string_pretty(&source)?,
    )?;
    sync_filesystem(&staging)?;
    layer.publish(paths, tx)?;
    println!(
        "Installed image `{image_name}` at {}.",
        target_dir.display()
    );

    ImageStore::new(paths.clone()).get_image(image_name)
}

fn latest_artifact(
    fetcher: &dyn Fetcher,
    url: &str,
    part: OtaPart,
) -> Result<(OtaBuild, ExpectedArtifact)> {
    println!(
        "Fetching latest {} OTA metadata from {url}...",
        part.label()
    );
    let json = fetcher.fetch_metadata(url)?;
    let build =
        parse_latest_ota(&json).with_context(|| format!("invalid OTA metadata from {url}"))?;
    let artifact = build
        .expected_artifact(part)
        .with_context(|| format!("refusing the latest {} entry of {url}", part.label()))?;
    Ok((build, artifact))
}

fn extract_ota_image(zip: &Path, part: OtaPart, staging: &Path) -> Result<()> {
    let entries = archive::read_entries(zip)?;
    let entry = archive::require_single_file(&entries, part.member())
        .with_context(|| format!("unexpected layout of the {} zip", part.label()))?;
    archive::extract_member(zip, entry, &staging.join(part.member()))
}

fn write_new_file(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    file.write_all(contents.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))
}

/// Downloads and installs Android 13 `libndk_translation` (ARM64 + ARM32 binary translation)
/// as a clean Read-Only OverlayFS layer under `<data_root>/overlays/libndk_translation`.
pub fn install_libndk_overlay(paths: &FerroPaths) -> Result<PathBuf> {
    install_pinned_overlay(&CurlFetcher, paths, &LIBNDK_ANDROID13)
}

/// Downloads and installs Android 13 `libhoudini` (ARM64 + ARM32 binary translation)
/// as a clean Read-Only OverlayFS layer under `<data_root>/overlays/libhoudini`.
///
/// Intentionally omits any `binfmt_misc` init scripts because Android APKs run in-process
/// via Zygote (`ro.dalvik.vm.native.bridge=libhoudini.so`) without touching host kernel tables.
pub fn install_libhoudini_overlay(paths: &FerroPaths) -> Result<PathBuf> {
    install_pinned_overlay(&CurlFetcher, paths, &LIBHOUDINI_ANDROID13)
}

/// Verifies the pinned archive, extracts it and publishes `<top_dir>/<payload_dir>` as
/// `system/` of the overlay. The replaced overlay is kept until the next install because
/// running guests may still use it as a lower layer.
pub(crate) fn install_pinned_overlay(
    fetcher: &dyn Fetcher,
    paths: &FerroPaths,
    pin: &PinnedArchive<'_>,
) -> Result<PathBuf> {
    paths.ensure_base_dirs()?;
    let layer = Layer::Translation(pin.overlay_name);
    layer.check(paths)?;
    let artifact = pin.artifact()?;
    let overlays = paths.overlays_dir();
    remove_legacy_staging(&overlays.join(pin.legacy_staging));

    let tx = Transaction::begin(&overlays, pin.overlay_name, Retain::Previous)?;
    tx.prune_downloads(&[artifact.cache_file_name()])?;
    println!("Downloading Android 13 {} (ARM64/ARM32)...", pin.label);
    let archive_path = fetch_verified(fetcher, &artifact, &tx.downloads_dir()?)?;
    println!(
        "Verified size and SHA-256 of the pinned {} archive.",
        pin.label
    );

    let entries = archive::read_entries(&archive_path)?;
    archive::require_tree(&entries, pin.top_dir, pin.payload_dir)
        .with_context(|| format!("unexpected layout of the {} archive", pin.label))?;
    let extract = tx.fresh_extract_dir()?;
    println!("Extracting {} overlay...", pin.label);
    archive::extract_tree(&archive_path, &entries, &extract)?;

    let staging = tx.fresh_staging_dir()?;
    let payload = extract.join(pin.top_dir).join(pin.payload_dir);
    fs::rename(&payload, staging.join("system"))
        .with_context(|| format!("failed to stage {}", payload.display()))?;
    // Keep everything world-readable so Android UIDs inside containers can load the libraries.
    archive::normalize_modes(&staging)?;
    sync_filesystem(&staging)?;
    layer.publish(paths, tx)?;
    Ok(overlays.join(pin.overlay_name))
}

/// Removes the staging directory of earlier versions, which extracted in place.
fn remove_legacy_staging(dir: &Path) {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        let removed = if meta.is_dir() {
            fs::remove_dir_all(dir)
        } else {
            fs::remove_file(dir)
        };
        if let Err(err) = removed {
            tracing::warn!("failed to remove old staging {}: {err}", dir.display());
        }
    }
}
