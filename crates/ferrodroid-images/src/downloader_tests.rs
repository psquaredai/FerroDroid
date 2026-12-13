//! Offline regression tests for verified downloads. A fake transport serves fixture zips
//! built in memory; nothing touches the network, a real guest or host configuration.

use crate::artifact::Fetcher;
use crate::downloader::{
    ImageChannel, LIBHOUDINI_ANDROID13, LIBNDK_ANDROID13, OTA_SYSTEM_GAPPS_URL,
    OTA_VENDOR_MAINLINE_URL, PinnedArchive, download_lineage_image_with, install_pinned_overlay,
    parse_latest_ota,
};
use crate::instance_store::test_support::{Fixture, arm_crash};
use crate::publish::test_hooks::inject;
use crate::publish::{Retain, TRANSACTIONS_DIR, Transaction};
use crate::test_zip::ZipBuilder;
use crate::{ImageManifest, ImageStore};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const IMAGE: &str = "lineage-test";

#[derive(Debug, Clone, Copy)]
enum Behavior {
    Serve,
    /// Flips one byte in the middle of the body.
    Corrupt,
    /// Ends successfully after this many bytes.
    Truncate(u64),
    /// Fails after writing this many bytes, like a dropped connection.
    Interrupt(u64),
}

#[derive(Default)]
struct FakeServer {
    metadata: RefCell<HashMap<String, String>>,
    files: RefCell<HashMap<String, Vec<u8>>>,
    behavior: RefCell<HashMap<String, Behavior>>,
    /// `(url, offset the transfer started at)` for every file download.
    downloads: RefCell<Vec<(String, u64)>>,
}

impl FakeServer {
    fn host(&self, url: &str, body: Vec<u8>) {
        self.files.borrow_mut().insert(url.to_string(), body);
    }

    fn body(&self, url: &str) -> Vec<u8> {
        self.files.borrow()[url].clone()
    }

    fn set_metadata(&self, url: &str, json: String) {
        self.metadata.borrow_mut().insert(url.to_string(), json);
    }

    fn set(&self, url: &str, behavior: Behavior) {
        self.behavior.borrow_mut().insert(url.to_string(), behavior);
    }

    fn downloads(&self) -> Vec<(String, u64)> {
        self.downloads.borrow().clone()
    }
}

impl Fetcher for FakeServer {
    fn fetch_metadata(&self, url: &str) -> Result<String> {
        self.metadata
            .borrow()
            .get(url)
            .cloned()
            .ok_or_else(|| anyhow!("404 for {url}"))
    }

    fn fetch_to_file(&self, url: &str, partial: &Path, max_len: u64) -> Result<()> {
        let mut body = self
            .files
            .borrow()
            .get(url)
            .cloned()
            .ok_or_else(|| anyhow!("404 for {url}"))?;
        let start = fs::metadata(partial).map(|m| m.len()).unwrap_or(0);
        self.downloads.borrow_mut().push((url.to_string(), start));
        let behavior = self
            .behavior
            .borrow()
            .get(url)
            .copied()
            .unwrap_or(Behavior::Serve);
        if let Behavior::Corrupt = behavior {
            let mid = body.len() / 2;
            body[mid] ^= 0xff;
        }
        let len = body.len() as u64;
        let end = match behavior {
            Behavior::Truncate(n) | Behavior::Interrupt(n) => n.min(len),
            Behavior::Serve | Behavior::Corrupt => len,
        }
        .min(max_len);
        let mut out = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(partial)?;
        if start < end {
            out.write_all(&body[start as usize..end as usize])?;
        }
        if let Behavior::Interrupt(_) = behavior {
            bail!("connection reset by peer (simulated)");
        }
        Ok(())
    }
}

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ---------------------------------------------------------------------------------------
// Waydroid image pair
// ---------------------------------------------------------------------------------------

fn sys_url(tag: &str) -> String {
    format!("https://mirror.example/{tag}/system.zip")
}

fn ven_url(tag: &str) -> String {
    format!("https://mirror.example/{tag}/vendor.zip")
}

fn ota_entry(file_name: &str, url: &str, body: &[u8], datetime: i64, romtype: &str) -> Value {
    json!({
        "datetime": datetime,
        "filename": file_name,
        "id": sha_hex(body),
        "romtype": romtype,
        "size": body.len(),
        "url": url,
        "version": "20.0",
    })
}

fn ota(entries: Vec<Value>) -> String {
    json!({ "response": entries }).to_string()
}

fn system_entry(tag: &str, zip: &[u8]) -> Value {
    ota_entry(
        &format!("lineage-20.0-{tag}-GAPPS-waydroid_x86_64-system.zip"),
        &sys_url(tag),
        zip,
        100,
        "GAPPS",
    )
}

fn vendor_entry(tag: &str, zip: &[u8]) -> Value {
    ota_entry(
        &format!("lineage-20.0-{tag}-MAINLINE-waydroid_x86_64-vendor.zip"),
        &ven_url(tag),
        zip,
        100,
        "MAINLINE",
    )
}

/// Publishes the given zips as generation `tag` with matching metadata.
fn serve_zips(server: &FakeServer, tag: &str, system_zip: Vec<u8>, vendor_zip: Vec<u8>) {
    server.set_metadata(
        OTA_SYSTEM_GAPPS_URL,
        ota(vec![system_entry(tag, &system_zip)]),
    );
    server.set_metadata(
        OTA_VENDOR_MAINLINE_URL,
        ota(vec![vendor_entry(tag, &vendor_zip)]),
    );
    server.host(&sys_url(tag), system_zip);
    server.host(&ven_url(tag), vendor_zip);
}

/// Publishes a well-formed generation `tag` and returns the image contents.
fn serve_generation(server: &FakeServer, tag: &str) -> (Vec<u8>, Vec<u8>) {
    let system = format!("system-image-{tag}").into_bytes();
    let vendor = format!("vendor-image-{tag}").into_bytes();
    serve_zips(
        server,
        tag,
        ZipBuilder::new().file("system.img", &system).build(),
        ZipBuilder::new().file("vendor.img", &vendor).build(),
    );
    (system, vendor)
}

fn download(fx: &Fixture, server: &FakeServer) -> Result<ImageManifest> {
    download_lineage_image_with(server, &fx.paths, IMAGE, ImageChannel::Gapps)
}

fn image_work(fx: &Fixture) -> PathBuf {
    fx.paths.images_dir().join(TRANSACTIONS_DIR).join(IMAGE)
}

fn assert_installed(fx: &Fixture, system: &[u8], vendor: &[u8]) {
    let manifest = ImageStore::new(fx.paths.clone()).get_image(IMAGE).unwrap();
    let dir = fx.paths.image_dir(IMAGE);
    assert_eq!(manifest.system_img, dir.join("system.img"));
    assert_eq!(manifest.vendor_img, dir.join("vendor.img"));
    assert_eq!(fs::read(&manifest.system_img).unwrap(), system);
    assert_eq!(fs::read(&manifest.vendor_img).unwrap(), vendor);
}

/// No staged, extracted or half-deleted tree is left behind, and only the image and the
/// hidden work area exist in the images directory.
fn assert_no_partial_state(fx: &Fixture) {
    let work = image_work(fx);
    for leftover in ["staging", "extract", "discard"] {
        assert!(
            !work.join(leftover).exists(),
            "{leftover} left behind in {}",
            work.display()
        );
    }
    let mut names: Vec<String> = fs::read_dir(fx.paths.images_dir())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec![TRANSACTIONS_DIR.to_string(), IMAGE.to_string()]);
}

fn install_v1(fx: &Fixture, server: &FakeServer) -> (Vec<u8>, Vec<u8>) {
    let v1 = serve_generation(server, "v1");
    download(fx, server).unwrap();
    assert_installed(fx, &v1.0, &v1.1);
    v1
}

#[test]
fn valid_download_installs_verified_pair_and_records_source() {
    let fx = Fixture::new("dl-valid");
    let server = FakeServer::default();
    let (system, vendor) = serve_generation(&server, "v1");

    let manifest = download(&fx, &server).unwrap();

    assert_eq!(manifest.name, IMAGE);
    assert_eq!(manifest.android_version, "20.0");
    assert!(manifest.has_gapps);
    assert_installed(&fx, &system, &vendor);
    let source: toml::Value = toml::from_str(
        &fs::read_to_string(
            fx.paths
                .image_dir(IMAGE)
                .join(crate::downloader::IMAGE_SOURCE_FILE),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        source["system"]["sha256"].as_str().unwrap(),
        sha_hex(&server.body(&sys_url("v1")))
    );
    assert_eq!(
        source["vendor"]["sha256"].as_str().unwrap(),
        sha_hex(&server.body(&ven_url("v1")))
    );
    assert_eq!(
        source["system"]["metadata_url"].as_str().unwrap(),
        OTA_SYSTEM_GAPPS_URL
    );
    assert_no_partial_state(&fx);
    assert!(
        !image_work(&fx).join("downloads").exists(),
        "verified zips are deleted after publishing"
    );
    assert_eq!(
        ImageStore::new(fx.paths.clone())
            .list_images()
            .unwrap()
            .len(),
        1,
        "the hidden work area is never listed as an image"
    );
}

#[test]
fn update_replaces_the_pair_and_removes_the_old_one() {
    let fx = Fixture::new("dl-update");
    let server = FakeServer::default();
    install_v1(&fx, &server);
    let (system, vendor) = serve_generation(&server, "v2");

    download(&fx, &server).unwrap();

    assert_installed(&fx, &system, &vendor);
    assert_no_partial_state(&fx);
    assert!(!image_work(&fx).join("previous").exists());
}

#[test]
fn corrupt_download_is_deleted_and_keeps_the_installed_pair() {
    let fx = Fixture::new("dl-corrupt");
    let server = FakeServer::default();
    let (system, vendor) = install_v1(&fx, &server);
    serve_generation(&server, "v2");
    server.set(&sys_url("v2"), Behavior::Corrupt);

    let err = format!("{:#}", download(&fx, &server).unwrap_err());

    assert!(err.contains("SHA-256 mismatch"), "{err}");
    assert_installed(&fx, &system, &vendor);
    assert_no_partial_state(&fx);
    let cached = image_work(&fx).join("downloads").join(format!(
        "{}.download",
        sha_hex(&server.body(&sys_url("v2")))
    ));
    assert!(
        !cached.exists(),
        "a corrupt download must not stay resumable"
    );
    assert!(
        server
            .downloads()
            .iter()
            .all(|(url, _)| *url != ven_url("v2")),
        "nothing else is fetched after a failed verification"
    );
}

#[test]
fn truncated_download_is_rejected_before_extraction() {
    let fx = Fixture::new("dl-truncated");
    let server = FakeServer::default();
    let (system, vendor) = install_v1(&fx, &server);
    serve_generation(&server, "v2");
    server.set(&ven_url("v2"), Behavior::Truncate(10));

    let err = format!("{:#}", download(&fx, &server).unwrap_err());

    assert!(err.contains("size mismatch"), "{err}");
    assert_installed(&fx, &system, &vendor);
    assert_no_partial_state(&fx);
}

#[test]
fn interrupted_download_resumes_and_keeps_the_installed_pair_meanwhile() {
    let fx = Fixture::new("dl-interrupted");
    let server = FakeServer::default();
    let (old_system, old_vendor) = install_v1(&fx, &server);
    let (system, vendor) = serve_generation(&server, "v2");
    let zip_len = server.body(&sys_url("v2")).len() as u64;
    let half = zip_len / 2;
    server.set(&sys_url("v2"), Behavior::Interrupt(half));

    let err = format!("{:#}", download(&fx, &server).unwrap_err());

    assert!(err.contains("interrupted"), "{err}");
    assert_installed(&fx, &old_system, &old_vendor);
    assert_no_partial_state(&fx);
    let partial = image_work(&fx).join("downloads").join(format!(
        "{}.download",
        sha_hex(&server.body(&sys_url("v2")))
    ));
    assert_eq!(fs::metadata(&partial).unwrap().len(), half);

    server.set(&sys_url("v2"), Behavior::Serve);
    download(&fx, &server).unwrap();

    assert_installed(&fx, &system, &vendor);
    let resumed: Vec<u64> = server
        .downloads()
        .iter()
        .filter(|(url, _)| *url == sys_url("v2"))
        .map(|(_, start)| *start)
        .collect();
    assert_eq!(
        resumed,
        vec![0, half],
        "the second attempt resumes the prefix"
    );
}

#[test]
fn digest_that_does_not_match_the_metadata_is_rejected() {
    let fx = Fixture::new("dl-mismatch");
    let server = FakeServer::default();
    let (system, vendor) = install_v1(&fx, &server);
    serve_generation(&server, "v2");
    // Same size, different published digest: the mirror serves other bytes than the
    // channel announced.
    let real = sha_hex(&server.body(&ven_url("v2")));
    let tampered =
        server.metadata.borrow()[OTA_VENDOR_MAINLINE_URL].replace(&real, &"0".repeat(64));
    server.set_metadata(OTA_VENDOR_MAINLINE_URL, tampered);

    let err = format!("{:#}", download(&fx, &server).unwrap_err());

    assert!(err.contains("SHA-256 mismatch"), "{err}");
    assert_installed(&fx, &system, &vendor);
    assert_no_partial_state(&fx);
}

#[test]
fn untrusted_metadata_is_refused_before_any_download() {
    let fx = Fixture::new("dl-metadata");
    let server = FakeServer::default();
    let (system, vendor) = install_v1(&fx, &server);
    let before = server.downloads().len();
    let zip = ZipBuilder::new().file("system.img", b"new").build();
    let vendor_zip = ZipBuilder::new().file("vendor.img", b"new").build();
    serve_zips(&server, "v2", zip.clone(), vendor_zip);

    type Mutation = (&'static str, fn(&mut Value));
    let mutations: [Mutation; 13] = [
        ("short id", |e: &mut Value| e["id"] = json!("abc123")),
        ("missing id", |e: &mut Value| {
            e.as_object_mut().unwrap().remove("id");
        }),
        ("non-hex id", |e: &mut Value| {
            e["id"] = json!("z".repeat(64))
        }),
        ("missing size", |e: &mut Value| {
            e.as_object_mut().unwrap().remove("size");
        }),
        ("zero size", |e: &mut Value| e["size"] = json!(0)),
        ("huge size", |e: &mut Value| e["size"] = json!(u64::MAX)),
        ("plain http", |e: &mut Value| {
            e["url"] = json!("http://mirror.example/v2/system.zip")
        }),
        ("file url", |e: &mut Value| {
            e["url"] = json!("file:///etc/passwd")
        }),
        ("path in name", |e: &mut Value| {
            e["filename"] = json!("../lineage-20.0-v2-GAPPS-waydroid_x86_64-system.zip")
        }),
        ("other channel", |e: &mut Value| {
            e["filename"] = json!("lineage-20.0-v2-VANILLA-waydroid_x86_64-system.zip")
        }),
        ("vendor zip as system", |e: &mut Value| {
            e["filename"] = json!("lineage-20.0-v2-GAPPS-waydroid_x86_64-vendor.zip")
        }),
        ("romtype", |e: &mut Value| e["romtype"] = json!("VANILLA")),
        ("version", |e: &mut Value| {
            e["version"] = json!("20.0\n[evil]")
        }),
    ];
    for (label, mutate) in mutations {
        let mut entry = system_entry("v2", &zip);
        mutate(&mut entry);
        server.set_metadata(OTA_SYSTEM_GAPPS_URL, ota(vec![entry]));

        let result = download(&fx, &server);

        assert!(result.is_err(), "{label} was accepted");
        assert_eq!(
            server.downloads().len(),
            before,
            "{label} started a download"
        );
        assert_installed(&fx, &system, &vendor);
    }
}

#[test]
fn newest_ota_entry_is_selected() {
    let fx = Fixture::new("dl-newest");
    let server = FakeServer::default();
    let (system, vendor) = serve_generation(&server, "v3");
    let old = ZipBuilder::new().file("system.img", b"old").build();
    server.host(&sys_url("v1"), old.clone());
    let newest = server.body(&sys_url("v3"));
    let mut older = system_entry("v1", &old);
    older["datetime"] = json!(50);
    server.set_metadata(
        OTA_SYSTEM_GAPPS_URL,
        ota(vec![older, system_entry("v3", &newest)]),
    );

    download(&fx, &server).unwrap();

    assert_installed(&fx, &system, &vendor);
}

#[test]
fn archive_layout_violations_are_rejected_even_with_matching_digests() {
    let fx = Fixture::new("dl-layout");
    let server = FakeServer::default();
    let (system, vendor) = install_v1(&fx, &server);
    let vendor_zip = ZipBuilder::new().file("vendor.img", b"vendor-new").build();
    let bad_system_zips = [
        (
            "extra entry",
            ZipBuilder::new()
                .file("system.img", b"x")
                .file("vendor.img", b"y")
                .build(),
        ),
        (
            "traversal",
            ZipBuilder::new().file("../system.img", b"x").build(),
        ),
        (
            "absolute",
            ZipBuilder::new().file("/system.img", b"x").build(),
        ),
        (
            "symlink",
            ZipBuilder::new()
                .symlink("system.img", "/etc/shadow")
                .build(),
        ),
        ("directory", ZipBuilder::new().dir("system.img/").build()),
        (
            "wrong name",
            ZipBuilder::new().file("System.img", b"x").build(),
        ),
        (
            "nested",
            ZipBuilder::new().file("images/system.img", b"x").build(),
        ),
        ("empty archive", ZipBuilder::new().build()),
        ("not a zip", b"definitely not a zip archive".to_vec()),
    ];
    for (label, zip) in bad_system_zips {
        serve_zips(&server, "v2", zip, vendor_zip.clone());

        let result = download(&fx, &server);

        assert!(result.is_err(), "{label} was accepted");
        assert_installed(&fx, &system, &vendor);
        assert_no_partial_state(&fx);
        assert!(!fx.paths.data_root.join("system.img").exists());
    }
}

#[test]
fn extraction_failure_keeps_the_installed_pair() {
    let fx = Fixture::new("dl-extract");
    let server = FakeServer::default();
    let (system, vendor) = install_v1(&fx, &server);
    // The zip matches its published digest, but its stored CRC is wrong, so `unzip`
    // fails while the system image is already extracted.
    serve_zips(
        &server,
        "v2",
        ZipBuilder::new().file("system.img", b"system-new").build(),
        ZipBuilder::new()
            .file_with_bad_crc("vendor.img", b"vendor-new")
            .build(),
    );

    let err = format!("{:#}", download(&fx, &server).unwrap_err());

    assert!(err.contains("vendor.img"), "{err}");
    assert_installed(&fx, &system, &vendor);
    assert_no_partial_state(&fx);
}

#[test]
fn publish_failure_restores_the_installed_pair() {
    let fx = Fixture::new("dl-publish-fail");
    let server = FakeServer::default();
    let (system, vendor) = install_v1(&fx, &server);
    serve_generation(&server, "v2");
    let _no_exchange = inject("no-exchange");
    let _fail = inject("publish-rename-fails");

    let err = format!("{:#}", download(&fx, &server).unwrap_err());

    assert!(err.contains("previous version was restored"), "{err}");
    assert_installed(&fx, &system, &vendor);
    assert_no_partial_state(&fx);
}

#[test]
fn crash_after_moving_the_pair_aside_is_rolled_back_by_the_next_run() {
    let fx = Fixture::new("dl-crash-aside");
    let server = FakeServer::default();
    let (system, vendor) = install_v1(&fx, &server);
    serve_generation(&server, "v2");
    {
        let _no_exchange = inject("no-exchange");
        let _crash = arm_crash("publish-moved-aside");
        assert!(download(&fx, &server).is_err());
    }
    // The state of a process killed between the two renames.
    assert!(!fx.paths.image_dir(IMAGE).exists());
    assert!(image_work(&fx).join("previous").join("image.toml").exists());

    // The next run restores the pair before it does anything else, even if it fails.
    serve_generation(&server, "v3");
    server.set(&sys_url("v3"), Behavior::Interrupt(5));
    assert!(download(&fx, &server).is_err());

    assert_installed(&fx, &system, &vendor);
    assert_no_partial_state(&fx);
}

#[test]
fn crash_after_the_swap_keeps_the_new_pair() {
    let fx = Fixture::new("dl-crash-swap");
    let server = FakeServer::default();
    install_v1(&fx, &server);
    let (system, vendor) = serve_generation(&server, "v2");
    {
        let _crash = arm_crash("publish-exchanged");
        // Without RENAME_EXCHANGE support the crash point is not reached and the fallback
        // publishes normally; both outcomes must leave the new pair installed.
        let _ = download(&fx, &server);
    }
    assert_installed(&fx, &system, &vendor);

    // The next run cleans up whatever the interrupted run left in its work area.
    let tx = Transaction::begin(&fx.paths.images_dir(), IMAGE, Retain::Nothing).unwrap();
    drop(tx);
    assert_installed(&fx, &system, &vendor);
    assert_no_partial_state(&fx);
    assert!(!image_work(&fx).join("previous").exists());
}

#[test]
fn concurrent_update_of_the_same_image_is_refused() {
    let fx = Fixture::new("dl-locked");
    let server = FakeServer::default();
    let (system, vendor) = install_v1(&fx, &server);
    serve_generation(&server, "v2");
    let _held = Transaction::begin(&fx.paths.images_dir(), IMAGE, Retain::Nothing).unwrap();

    let err = format!("{:#}", download(&fx, &server).unwrap_err());

    assert!(err.contains("already running"), "{err}");
    assert_installed(&fx, &system, &vendor);
}

#[test]
fn invalid_image_names_are_refused() {
    let fx = Fixture::new("dl-name");
    let server = FakeServer::default();
    serve_generation(&server, "v1");
    for name in ["", "../escape", ".transactions", "a/b", "-x"] {
        assert!(
            download_lineage_image_with(&server, &fx.paths, name, ImageChannel::Gapps).is_err(),
            "{name:?} was accepted"
        );
    }
    assert!(server.downloads().is_empty());
}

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
    assert_eq!(build.id, "abc123");
    assert!(parse_latest_ota(r#"{"response": []}"#).is_err());
}

#[test]
fn latest_ota_entry_is_the_newest_by_datetime() {
    let entry = |name: &str, datetime: i64| json!({ "datetime": datetime, "filename": name, "url": "https://x/y", "size": 1 });
    let entries = [entry("a", 1), entry("c", 3), entry("b", 2), entry("d", 3)];
    let json = json!({ "response": entries }).to_string();
    assert_eq!(parse_latest_ota(&json).unwrap().filename, "c");
}

// ---------------------------------------------------------------------------------------
// ARM translation overlays
// ---------------------------------------------------------------------------------------

const OVERLAY: &str = "testtrans";
const TOP: &str = "repo-0123456789abcdef";

fn overlay_zip(tag: &str) -> Vec<u8> {
    ZipBuilder::new()
        .dos_dir(&format!("{TOP}/"))
        .dos_file(&format!("{TOP}/README.md"), b"readme")
        .dos_dir(&format!("{TOP}/prebuilts/"))
        .dos_dir(&format!("{TOP}/prebuilts/lib/"))
        .dos_file(&format!("{TOP}/prebuilts/lib/libtrans.so"), tag.as_bytes())
        .exec_file(&format!("{TOP}/prebuilts/bin/trans"), b"#!trans")
        .build()
}

/// Installs `zip` as if it were the pinned archive.
fn install_overlay(fx: &Fixture, server: &FakeServer, zip: Vec<u8>) -> Result<PathBuf> {
    install_overlay_with(fx, server, zip, None)
}

fn install_overlay_with(
    fx: &Fixture,
    server: &FakeServer,
    zip: Vec<u8>,
    behavior: Option<Behavior>,
) -> Result<PathBuf> {
    let sha = sha_hex(&zip);
    let size = zip.len() as u64;
    let url = format!("https://archive.example/{sha}.zip");
    server.host(&url, zip);
    if let Some(behavior) = behavior {
        server.set(&url, behavior);
    }
    let pin = PinnedArchive {
        label: OVERLAY,
        overlay_name: OVERLAY,
        url: &url,
        sha256: &sha,
        size,
        top_dir: TOP,
        payload_dir: "prebuilts",
        legacy_staging: ".testtrans-staging",
    };
    install_pinned_overlay(server, &fx.paths, &pin)
}

fn overlay_root(fx: &Fixture) -> PathBuf {
    fx.paths.overlays_dir().join(OVERLAY)
}

fn installed_lib(fx: &Fixture) -> Vec<u8> {
    fs::read(overlay_root(fx).join("system/lib/libtrans.so")).unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[test]
fn pinned_overlay_installs_only_the_payload_as_system() {
    let fx = Fixture::new("ov-valid");
    let server = FakeServer::default();
    let legacy = fx.paths.overlays_dir().join(".testtrans-staging");
    fs::create_dir_all(legacy.join("junk")).unwrap();

    let root = install_overlay(&fx, &server, overlay_zip("v1")).unwrap();

    assert_eq!(root, overlay_root(&fx));
    assert_eq!(installed_lib(&fx), b"v1");
    let top: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        top,
        vec!["system".to_string()],
        "only system/ becomes a lower layer"
    );
    assert!(!root.join("system/README.md").exists());
    assert_eq!(mode(&root.join("system")), 0o755);
    assert_eq!(mode(&root.join("system/lib")), 0o755);
    assert_eq!(mode(&root.join("system/lib/libtrans.so")), 0o644);
    assert_eq!(mode(&root.join("system/bin/trans")), 0o755);
    assert!(
        !legacy.exists(),
        "the old in-place staging directory is removed"
    );
    let work = fx.paths.overlays_dir().join(TRANSACTIONS_DIR).join(OVERLAY);
    for leftover in ["staging", "extract", "downloads", "discard"] {
        assert!(!work.join(leftover).exists(), "{leftover} left behind");
    }
}

#[test]
fn corrupt_or_truncated_overlay_keeps_the_installed_overlay() {
    let fx = Fixture::new("ov-corrupt");
    let server = FakeServer::default();
    install_overlay(&fx, &server, overlay_zip("v1")).unwrap();

    let corrupt = install_overlay_with(&fx, &server, overlay_zip("v2"), Some(Behavior::Corrupt));
    let err = format!("{:#}", corrupt.unwrap_err());
    assert!(err.contains("SHA-256 mismatch"), "{err}");
    assert_eq!(installed_lib(&fx), b"v1");

    let truncated =
        install_overlay_with(&fx, &server, overlay_zip("v3"), Some(Behavior::Truncate(7)));
    let err = format!("{:#}", truncated.unwrap_err());
    assert!(err.contains("size mismatch"), "{err}");
    assert_eq!(installed_lib(&fx), b"v1");

    let interrupted = install_overlay_with(
        &fx,
        &server,
        overlay_zip("v4"),
        Some(Behavior::Interrupt(9)),
    );
    assert!(interrupted.is_err());
    assert_eq!(installed_lib(&fx), b"v1");
}

#[test]
fn overlay_archive_escapes_are_rejected_even_with_matching_digests() {
    let fx = Fixture::new("ov-escape");
    let server = FakeServer::default();
    install_overlay(&fx, &server, overlay_zip("v1")).unwrap();
    let payload = format!("{TOP}/prebuilts/lib/libtrans.so");
    let bad = [
        (
            "second top-level directory",
            ZipBuilder::new()
                .file(&payload, b"x")
                .file("other/evil", b"x")
                .build(),
        ),
        (
            "traversal",
            ZipBuilder::new()
                .file(&payload, b"x")
                .file(&format!("{TOP}/../../evil"), b"x")
                .build(),
        ),
        (
            "symlink",
            ZipBuilder::new()
                .file(&payload, b"x")
                .symlink(&format!("{TOP}/prebuilts/lib/link"), "/etc")
                .build(),
        ),
        (
            "no payload",
            ZipBuilder::new()
                .file(&format!("{TOP}/README.md"), b"x")
                .build(),
        ),
        (
            "wrong top-level directory",
            ZipBuilder::new()
                .file("repo-other/prebuilts/lib/libtrans.so", b"x")
                .build(),
        ),
    ];
    for (label, zip) in bad {
        assert!(
            install_overlay(&fx, &server, zip).is_err(),
            "{label} was accepted"
        );
        assert_eq!(installed_lib(&fx), b"v1", "{label} changed the overlay");
        assert!(!fx.paths.data_root.join("evil").exists());
        assert!(!fx.paths.overlays_dir().join("evil").exists());
    }
}

#[test]
fn overlay_extraction_failure_keeps_the_installed_overlay() {
    let fx = Fixture::new("ov-extract");
    let server = FakeServer::default();
    install_overlay(&fx, &server, overlay_zip("v1")).unwrap();
    let zip = ZipBuilder::new()
        .file(&format!("{TOP}/prebuilts/lib/a.so"), b"a")
        .file_with_bad_crc(&format!("{TOP}/prebuilts/lib/libtrans.so"), b"v2")
        .build();

    assert!(install_overlay(&fx, &server, zip).is_err());
    assert_eq!(installed_lib(&fx), b"v1");
    assert!(!overlay_root(&fx).join("system/lib/a.so").exists());
}

#[test]
fn overlay_update_keeps_exactly_one_previous_generation() {
    let fx = Fixture::new("ov-generations");
    let server = FakeServer::default();
    let work = fx.paths.overlays_dir().join(TRANSACTIONS_DIR).join(OVERLAY);
    install_overlay(&fx, &server, overlay_zip("v1")).unwrap();
    install_overlay(&fx, &server, overlay_zip("v2")).unwrap();
    assert_eq!(installed_lib(&fx), b"v2");
    assert_eq!(
        fs::read(work.join("previous/system/lib/libtrans.so")).unwrap(),
        b"v1",
        "running guests may still use the replaced overlay"
    );

    install_overlay(&fx, &server, overlay_zip("v3")).unwrap();

    assert_eq!(installed_lib(&fx), b"v3");
    assert_eq!(
        fs::read(work.join("previous/system/lib/libtrans.so")).unwrap(),
        b"v2"
    );
}

#[test]
fn pinned_archives_are_well_formed() {
    for pin in [&LIBNDK_ANDROID13, &LIBHOUDINI_ANDROID13] {
        let artifact = pin.artifact().unwrap();
        assert!(
            artifact
                .url
                .starts_with("https://github.com/supremegamers/")
        );
        let commit = pin
            .url
            .rsplit('/')
            .next()
            .and_then(|file| file.strip_suffix(".zip"))
            .unwrap();
        assert_eq!(commit.len(), 40);
        assert!(commit.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(pin.top_dir.ends_with(&format!("-{commit}")));
        assert_eq!(pin.payload_dir, "prebuilts");
        assert!(pin.size > 1024 * 1024);
    }
}

#[test]
fn mounting_a_guest_prevents_a_mid_boot_pair_swap() {
    let fx = Fixture::new("dl-boot");
    let server = FakeServer::default();
    let old = install_v1(&fx, &server);
    let lock = crate::lock_guest_layers(&fx.paths).unwrap();
    serve_generation(&server, "v2");
    let err = download(&fx, &server).unwrap_err().to_string();
    assert!(err.contains("mounting"), "{err}");
    assert_installed(&fx, &old.0, &old.1);
    drop(lock);
    download(&fx, &server).unwrap();
}

#[test]
fn local_import_preserves_other_files_and_refuses_self_links() {
    let fx = Fixture::new("local-pair");
    let server = FakeServer::default();
    let old = install_v1(&fx, &server);
    let store = ImageStore::new(fx.paths.clone());
    let img = store.get_image(IMAGE).unwrap();
    let import =
        |link| store.import_local_image(IMAGE, &img.system_img, &img.vendor_img, "13", true, link);
    assert!(import(true).is_err());
    let extra = fx.paths.image_dir(IMAGE).join("personal.txt");
    fs::write(&extra, "keep").unwrap();
    assert!(import(false).is_err());
    assert_eq!(fs::read_to_string(&extra).unwrap(), "keep");
    assert_installed(&fx, &old.0, &old.1);
    fs::remove_file(extra).unwrap();
    import(false).unwrap();
    assert_eq!(fs::read(img.vendor_img).unwrap(), old.1);
}
