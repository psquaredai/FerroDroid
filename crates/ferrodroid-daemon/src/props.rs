use anyhow::{Context, Result};
use ferrodroid_core::InstanceConfig;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Auto-detects the host GPU Vulkan driver name for Android Mesa (`radeon` for AMD,
/// `intel` for Intel, `pastel` software fallback for unsupported GPUs).
fn detect_host_vulkan_driver() -> &'static str {
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.starts_with("card") || name_str.contains('-') {
                continue;
            }
            let vendor_path = entry.path().join("device/vendor");
            if let Ok(vendor) = std::fs::read_to_string(vendor_path) {
                match vendor.trim() {
                    "0x1002" => return "radeon",
                    "0x8086" => return "intel",
                    _ => {}
                }
            }
        }
    }
    "pastel"
}

/// Auto-detects the host user's UID & GID from the Wayland socket (fallback 1000:1000).
fn detect_host_uid_gid(wayland_socket: Option<&str>) -> (u32, u32) {
    if let Some(sock) = wayland_socket
        && let Ok(meta) = std::fs::metadata(sock)
    {
        return (meta.uid(), meta.gid());
    }
    (1000, 1000)
}

/// Auto-detects the host IANA timezone (e.g. `Europe/Vienna`, `America/New_York`, fallback `UTC`).
fn detect_host_timezone() -> String {
    if let Ok(tz) = std::fs::read_to_string("/etc/timezone") {
        let trimmed = tz.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(target) = std::fs::read_link("/etc/localtime") {
        let s = target.to_string_lossy();
        if let Some(pos) = s.find("zoneinfo/") {
            let tz = &s[pos + "zoneinfo/".len()..];
            if !tz.is_empty() {
                return tz.to_string();
            }
        }
    }
    "UTC".to_string()
}

/// Generates Android container properties (`ferrodroid.prop` / `waydroid_base.prop`)
/// configuring Mesa/minigbm GPU acceleration, Wayland HWComposer, device spoofing,
/// ARM64 Native Bridge (`libhoudini` / `libndk_translation`), and display geometry.
pub fn build_android_props(
    config: &InstanceConfig,
    wayland_socket: Option<&str>,
    has_pulse_socket: bool,
    houdini: bool,
) -> BTreeMap<String, String> {
    let mut props = BTreeMap::new();
    let has_wayland_socket = wayland_socket.is_some();
    let (host_uid, host_gid) = detect_host_uid_gid(wayland_socket);
    let vulkan_driver = detect_host_vulkan_driver();
    let host_tz = detect_host_timezone();

    // Graphics stack: Mesa on /dev/dri/renderD128 + minigbm_gbm_mesa (Allocator 4.0) + Wayland HWComposer.
    props.insert("sys.use_memfd".into(), "true".into());
    props.insert("ro.hardware.gralloc".into(), "minigbm_gbm_mesa".into());
    props.insert("ro.hardware.egl".into(), "mesa".into());
    props.insert("ro.hardware.vulkan".into(), vulkan_driver.into());
    // Report OpenGL ES 3.2 (0x00030002 = 196610) so PackageManager & Google Play Store
    // expose `reqGlEsVersion=0x30002` instead of `0x0` (required by all modern 3D games).
    props.insert("ro.opengles.version".into(), "196610".into());
    props.insert(
        "ro.hardware.hwcomposer".into(),
        if has_wayland_socket {
            "waydroid".into()
        } else {
            "default".into()
        },
    );
    // Without pulse/native the Waydroid HAL retries every PCM write for
    // ~1 second. Use Android's clocked null output so A/V playback advances.
    // The primary module is looked up separately. Setting only the generic
    // audio property still allows ro.board.platform=waydroid to win.
    let audio = config
        .extra_props
        .get("ro.hardware.audio")
        .map(String::as_str)
        .unwrap_or(if has_pulse_socket {
            "waydroid"
        } else {
            "default"
        });
    props.insert("ro.hardware.audio".into(), audio.into());
    props.insert("ro.hardware.audio.primary".into(), audio.into());
    props.insert(
        "waydroid.pulse_runtime_path".into(),
        "/run/xdg/pulse".into(),
    );
    props.insert("gralloc.gbm.device".into(), "/dev/dri/renderD128".into());
    props.insert("waydroid.xdg_runtime_dir".into(), "/run/xdg".into());
    props.insert("waydroid.wayland_display".into(), "wayland-0".into());
    props.insert("waydroid.active_apps".into(), "Waydroid".into());
    props.insert("waydroid.host.data_path".into(), "/data".into());
    props.insert("waydroid.host.uid".into(), host_uid.to_string());
    props.insert("waydroid.host.gid".into(), host_gid.to_string());
    props.insert("waydroid.stub_sensors_hal".into(), "1".into());
    props.insert("persist.waydroid.cursor_force_shm".into(), "true".into());
    props.insert("debug.stagefright.ccodec".into(), "0".into());

    // Display geometry & refresh rate
    props.insert(
        "waydroid.display_width".into(),
        config.display.width.to_string(),
    );
    props.insert(
        "waydroid.display_height".into(),
        config.display.height.to_string(),
    );
    props.insert(
        "persist.waydroid.width".into(),
        config.display.width.to_string(),
    );
    props.insert(
        "persist.waydroid.height".into(),
        config.display.height.to_string(),
    );
    props.insert("ro.sf.lcd_density".into(), config.display.dpi.to_string());

    // Device identity spoofing (helps games unlock 90/120 FPS presets & keeps instances distinct)
    props.insert(
        "ro.product.manufacturer".into(),
        config.device.manufacturer.clone(),
    );
    props.insert("ro.product.brand".into(), config.device.brand.clone());
    props.insert("ro.product.model".into(), config.device.model.clone());
    props.insert("ro.product.device".into(), config.device.device.clone());
    props.insert("ro.product.name".into(), config.device.product.clone());
    props.insert("ro.serialno".into(), config.device.serial.clone());
    props.insert("ro.boot.serialno".into(), config.device.serial.clone());

    // Low-RAM & multi-instance resource tuning
    if config.resources.low_ram_mode {
        props.insert("ro.config.low_ram".into(), "true".into());
    }
    props.insert("debug.sf.nobootanimation".into(), "1".into());
    props.insert("persist.sys.timezone".into(), host_tz);

    // ADB over TCP inside the instance network namespace
    props.insert("service.adb.tcp.port".into(), "5555".into());
    props.insert("persist.sys.usb.config".into(), "adb".into());

    // Match the selected overlay when CLI instances have no explicit bridge.
    if config.enable_arm_translation {
        props.insert(
            "ro.dalvik.vm.native.bridge".into(),
            if houdini {
                "libhoudini.so"
            } else {
                "libndk_translation.so"
            }
            .into(),
        );
        props.insert("ro.enable.native.bridge.exec".into(), "1".into());
        props.insert("ro.enable.native.bridge.exec64".into(), "1".into());
        // Required by `/system/etc/init/ndk_translation.rc` to register binfmt_misc ARM/ARM64 handlers!
        props.insert("ro.dalvik.vm.isa.arm".into(), "x86".into());
        props.insert("ro.dalvik.vm.isa.arm.features".into(), "default".into());
        props.insert("ro.dalvik.vm.isa.arm.variant".into(), "x86_64".into());
        props.insert("ro.dalvik.vm.isa.arm64".into(), "x86_64".into());
        props.insert("ro.dalvik.vm.isa.arm64.features".into(), "default".into());
        props.insert("ro.dalvik.vm.isa.arm64.variant".into(), "x86_64".into());
        props.insert(
            "ro.product.cpu.abilist".into(),
            "x86_64,x86,arm64-v8a,armeabi-v7a,armeabi".into(),
        );
        props.insert(
            "ro.product.cpu.abilist32".into(),
            "x86,armeabi-v7a,armeabi".into(),
        );
        props.insert("ro.product.cpu.abilist64".into(), "x86_64,arm64-v8a".into());
        props.insert(
            "ro.vendor.product.cpu.abilist".into(),
            "x86_64,x86,arm64-v8a,armeabi-v7a,armeabi".into(),
        );
        props.insert(
            "ro.vendor.product.cpu.abilist32".into(),
            "x86,armeabi-v7a,armeabi".into(),
        );
        props.insert(
            "ro.vendor.product.cpu.abilist64".into(),
            "x86_64,arm64-v8a".into(),
        );
        props.insert(
            "ro.system.product.cpu.abilist".into(),
            "x86_64,x86,arm64-v8a,armeabi-v7a,armeabi".into(),
        );
        props.insert(
            "ro.system.product.cpu.abilist32".into(),
            "x86,armeabi-v7a,armeabi".into(),
        );
        props.insert(
            "ro.system.product.cpu.abilist64".into(),
            "x86_64,arm64-v8a".into(),
        );
        props.insert("ro.ndk_translation.version".into(), "0.2.3".into());
    }

    // User-supplied overrides win last
    for (k, v) in &config.extra_props {
        props.insert(k.clone(), v.clone());
    }

    props
}

pub fn write_props_file(path: &Path, props: &BTreeMap<String, String>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut content = String::from("# Auto-generated by ferrodroidd\n");
    for (k, v) in props {
        content.push_str(&format!("{k}={v}\n"));
    }
    std::fs::write(path, content)
        .with_context(|| format!("failed to write props file {}", path.display()))
}
