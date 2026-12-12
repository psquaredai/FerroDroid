use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// UI window layout mode — switchable at runtime without restarting instances.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    /// Each Android instance is rendered in its own independent desktop window.
    SingleWindows,
    /// All active instances are tiled inside a unified command-center grid.
    #[default]
    MultiGrid,
}

/// Curated gaming-friendly device identity presets to unlock high FPS / graphics tiers in games.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DevicePreset {
    #[default]
    RogPhone8,
    GalaxyS24Ultra,
    Pixel8Pro,
    OnePlus12,
    Custom,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceProfile {
    pub preset: DevicePreset,
    pub manufacturer: String,
    pub brand: String,
    pub model: String,
    pub device: String,
    pub product: String,
    /// Unique per-instance serial number (ro.serialno).
    pub serial: String,
    /// Unique per-instance 16-hex Android ID.
    pub android_id: String,
    /// Unique per-instance virtual Wi-Fi / Ethernet MAC address.
    pub mac_address: String,
}

impl DeviceProfile {
    pub fn from_preset(preset: DevicePreset) -> Self {
        let id = Uuid::new_v4();
        let bytes = id.as_bytes();
        let serial = format!(
            "FD{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]
        );
        let android_id = format!(
            "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13]
        );
        // Locally administered unicast MAC (02:fd:...)
        let mac_address = format!(
            "02:fd:{:02x}:{:02x}:{:02x}:{:02x}",
            bytes[12], bytes[13], bytes[14], bytes[15]
        );

        let (manufacturer, brand, model, device, product) = match preset {
            DevicePreset::RogPhone8 => ("asus", "asus", "ASUS_AI2401", "AI2401", "WW_AI2401"),
            DevicePreset::GalaxyS24Ultra => ("samsung", "samsung", "SM-S928B", "e3q", "e3qxxx"),
            DevicePreset::Pixel8Pro => ("Google", "google", "Pixel 8 Pro", "husky", "husky"),
            DevicePreset::OnePlus12 => ("OnePlus", "OnePlus", "CPH2581", "OP5929L1", "CPH2581"),
            DevicePreset::Custom => ("FerroDroid", "ferrodroid", "FerroPhone", "ferro", "ferro"),
        };

        Self {
            preset,
            manufacturer: manufacturer.to_string(),
            brand: brand.to_string(),
            model: model.to_string(),
            device: device.to_string(),
            product: product.to_string(),
            serial,
            android_id,
            mac_address,
        }
    }

    /// Generate fresh unique identifiers when cloning an instance.
    pub fn regenerate_identity(&mut self) {
        let fresh = Self::from_preset(self.preset);
        self.serial = fresh.serial;
        self.android_id = fresh.android_id;
        self.mac_address = fresh.mac_address;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayConfig {
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    /// Active target refresh rate when focused (e.g. 60, 120, 144).
    pub target_fps: u32,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        // 720p landscape default for mobile gaming — crisp yet light on VRAM/fillrate for multi-instance.
        Self {
            width: 1280,
            height: 720,
            dpi: 240,
            target_fps: 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceLimits {
    /// Soft memory target (cgroup memory.high) in MiB.
    pub memory_high_mb: u64,
    /// Hard memory ceiling (cgroup memory.max) in MiB.
    pub memory_max_mb: u64,
    /// Maximum CPU quota in percentage of a single core (e.g. 200 = 2 full cores, 0 = unlimited).
    pub cpu_quota_percent: u32,
    /// Android low-RAM hint (ro.config.low_ram).
    pub low_ram_mode: bool,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            memory_high_mb: 2048,
            memory_max_mb: 3072,
            cpu_quota_percent: 200,
            low_ram_mode: false,
        }
    }
}

/// BlueStacks-style Eco-Mode settings for keeping many background windows ultra-cheap.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EcoModeConfig {
    pub enabled: bool,
    /// FPS cap via Wayland frame-callback throttling when instance is not focused.
    pub background_fps: u32,
    /// Automatically mute instance audio when unfocused.
    pub mute_when_unfocused: bool,
    /// Automatically cgroup-freeze instance when minimized/hidden.
    pub freeze_when_hidden: bool,
}

impl Default for EcoModeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            background_fps: 10,
            mute_when_unfocused: true,
            freeze_when_hidden: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkConfig {
    /// Deterministic instance slot index (1..250) used for IP (10.177.0.<slot+1>) and ADB port (5555+<slot>).
    pub slot: u16,
    /// Optional per-instance SOCKS5/HTTP proxy URL (e.g. "socks5://127.0.0.1:1080").
    pub proxy_url: Option<String>,
}

impl NetworkConfig {
    pub fn ip_address(&self) -> String {
        let host_octet = (self.slot % 250) + 2;
        format!("10.177.0.{host_octet}")
    }

    pub fn adb_port(&self) -> u16 {
        5555 + self.slot
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceConfig {
    pub id: String,
    pub name: String,
    /// Name of the registered base image (e.g. "lineage-20-gapps-x86_64").
    pub image_name: String,
    /// Optional shared Read-Only `/data` Game-Template (e.g. "epic7-base").
    /// When set, `/data` is mounted as OverlayFS (`lowerdir=templates/<name>/data-base`,
    /// `upperdir=instances/<id>/data-upper`) so gigabytes of game assets & APKs are stored
    /// and cached in RAM only ONCE across all instances.
    #[serde(default)]
    pub data_template: Option<String>,
    /// Enable ARM64/ARM32 translation overlay (libndk_translation).
    pub enable_arm_translation: bool,
    pub device: DeviceProfile,
    pub display: DisplayConfig,
    pub resources: ResourceLimits,
    pub eco_mode: EcoModeConfig,
    pub network: NetworkConfig,
    /// Extra Android system properties injected at boot.
    #[serde(default)]
    pub extra_props: std::collections::BTreeMap<String, String>,
}

impl InstanceConfig {
    pub fn new(
        name: impl Into<String>,
        image_name: impl Into<String>,
        slot: u16,
        preset: DevicePreset,
    ) -> Self {
        let name = name.into();
        let id = sanitize_id(&name);
        Self {
            id,
            name,
            image_name: image_name.into(),
            data_template: None,
            enable_arm_translation: true,
            device: DeviceProfile::from_preset(preset),
            display: DisplayConfig::default(),
            resources: ResourceLimits::default(),
            eco_mode: EcoModeConfig::default(),
            network: NetworkConfig {
                slot,
                proxy_url: None,
            },
            extra_props: std::collections::BTreeMap::new(),
        }
    }
}

pub fn sanitize_id(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_whitespace() {
            out.push('-');
        }
    }
    if out.is_empty() {
        format!("inst-{}", &Uuid::new_v4().simple().to_string()[..8])
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_presets_and_network_slots() {
        let mut a = InstanceConfig::new("Game 1", "lineage-20", 1, DevicePreset::RogPhone8);
        assert_eq!(a.id, "game-1");
        assert_eq!(a.device.model, "ASUS_AI2401");
        assert_eq!(a.network.ip_address(), "10.177.0.3");
        assert_eq!(a.network.adb_port(), 5556);

        let old_serial = a.device.serial.clone();
        let old_mac = a.device.mac_address.clone();
        a.device.regenerate_identity();
        assert_ne!(a.device.serial, old_serial);
        assert_ne!(a.device.mac_address, old_mac);
    }
}
