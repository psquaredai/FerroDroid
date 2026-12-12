//! Instance settings accepted both by storage and by the daemon.
use crate::InstanceConfig;
type ValidationResult<T = ()> = Result<T, String>;

/// Maximum length of an instance ID (also used as hostname and cgroup name).
pub const MAX_INSTANCE_ID_LEN: usize = 64;
/// Maximum length of image and template names.
pub const MAX_NAME_COMPONENT_LEN: usize = 128;
/// Maximum length of the display name.
pub const MAX_DISPLAY_NAME_LEN: usize = 128;
/// Network slots handed out by the instance store.
pub const SLOT_RANGE: std::ops::RangeInclusive<u16> = 1..=249;
/// Upper bound for memory limits (1 TiB in MiB).
pub const MAX_MEMORY_MB: u64 = 1024 * 1024;
/// Upper bound for the CPU quota (1024 cores).
pub const MAX_CPU_QUOTA_PERCENT: u32 = 100 * 1024;
pub const DISPLAY_SIZE_RANGE: std::ops::RangeInclusive<u32> = 64..=8192;
pub const DPI_RANGE: std::ops::RangeInclusive<u32> = 72..=1000;
pub const FPS_RANGE: std::ops::RangeInclusive<u32> = 1..=360;
pub const MAX_BACKGROUND_FPS: u32 = 360;
pub const MAX_EXTRA_PROPS: usize = 256;
pub const MAX_PROP_KEY_LEN: usize = 256;
pub const MAX_PROP_VALUE_LEN: usize = 1024;
pub const MAX_DEVICE_FIELD_LEN: usize = 64;
pub const MAX_PROXY_URL_LEN: usize = 2048;
/// Instance IDs: ASCII letters, digits, `-` and `_`, not starting with `-`.
pub fn validate_instance_id(id: &str) -> ValidationResult {
    if id.is_empty() || id.len() > MAX_INSTANCE_ID_LEN {
        return Err(format!(
            "invalid instance id: must be 1 to {MAX_INSTANCE_ID_LEN} characters"
        ));
    }
    if id.starts_with('-')
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "invalid instance id {id:?}: use ASCII letters, digits, `-` and `_`, not starting with `-`"
        ));
    }
    Ok(())
}

/// Image and template names: a single path component of ASCII letters, digits, `.`, `-`, `_`.
pub fn validate_name_component(kind: &str, name: &str) -> ValidationResult {
    if name.is_empty() || name.len() > MAX_NAME_COMPONENT_LEN {
        return Err(format!(
            "invalid {kind}: must be 1 to {MAX_NAME_COMPONENT_LEN} characters"
        ));
    }
    if name.starts_with(['.', '-'])
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(format!(
            "invalid {kind} {name:?}: use ASCII letters, digits, `.`, `-` and `_`, not starting with `.` or `-`"
        ));
    }
    Ok(())
}

fn validate_text(kind: &str, value: &str, max: usize, allow_empty: bool) -> ValidationResult {
    if (!allow_empty && value.is_empty()) || value.len() > max {
        let min = usize::from(!allow_empty);
        return Err(format!("invalid {kind}: must be {min} to {max} bytes"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!(
            "invalid {kind}: control characters are not allowed"
        ));
    }
    Ok(())
}

pub fn validate_instance_config(config: &InstanceConfig) -> ValidationResult {
    validate_instance_id(&config.id)?;
    validate_text("instance name", &config.name, MAX_DISPLAY_NAME_LEN, false)?;
    validate_name_component("image name", &config.image_name)?;
    if let Some(template) = &config.data_template {
        validate_name_component("data template", template)?;
    }

    let device = &config.device;
    for (kind, value) in [
        ("device manufacturer", &device.manufacturer),
        ("device brand", &device.brand),
        ("device model", &device.model),
        ("device name", &device.device),
        ("device product", &device.product),
    ] {
        validate_text(kind, value, MAX_DEVICE_FIELD_LEN, false)?;
    }
    if device.serial.is_empty()
        || device.serial.len() > 32
        || !device.serial.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err("invalid device serial: use 1 to 32 ASCII letters or digits".into());
    }
    if device.android_id.len() != 16 || !device.android_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid android id: expected 16 hexadecimal digits".into());
    }
    validate_mac(&device.mac_address)?;

    let display = &config.display;
    if !DISPLAY_SIZE_RANGE.contains(&display.width) || !DISPLAY_SIZE_RANGE.contains(&display.height)
    {
        return Err(format!(
            "invalid display size {}x{}: each side must be within {}..={}",
            display.width,
            display.height,
            DISPLAY_SIZE_RANGE.start(),
            DISPLAY_SIZE_RANGE.end()
        ));
    }
    if !DPI_RANGE.contains(&display.dpi) {
        return Err(format!(
            "invalid display dpi {}: must be within {}..={}",
            display.dpi,
            DPI_RANGE.start(),
            DPI_RANGE.end()
        ));
    }
    if !FPS_RANGE.contains(&display.target_fps) {
        return Err(format!(
            "invalid target fps {}: must be within {}..={}",
            display.target_fps,
            FPS_RANGE.start(),
            FPS_RANGE.end()
        ));
    }

    let res = &config.resources;
    if res.memory_high_mb > MAX_MEMORY_MB || res.memory_max_mb > MAX_MEMORY_MB {
        return Err(format!(
            "invalid memory limit: at most {MAX_MEMORY_MB} MiB (0 means no limit)"
        ));
    }
    if res.memory_high_mb > 0 && res.memory_max_mb > 0 && res.memory_high_mb > res.memory_max_mb {
        return Err(format!(
            "invalid memory limits: soft limit {} MiB exceeds hard limit {} MiB",
            res.memory_high_mb, res.memory_max_mb
        ));
    }
    if res.cpu_quota_percent > MAX_CPU_QUOTA_PERCENT {
        return Err(format!(
            "invalid cpu quota {}%: at most {MAX_CPU_QUOTA_PERCENT}% (0 means no limit)",
            res.cpu_quota_percent
        ));
    }
    if config.eco_mode.background_fps > MAX_BACKGROUND_FPS {
        return Err(format!(
            "invalid background fps {}: at most {MAX_BACKGROUND_FPS}",
            config.eco_mode.background_fps
        ));
    }

    if !SLOT_RANGE.contains(&config.network.slot) {
        return Err(format!(
            "invalid network slot {}: must be within {}..={}",
            config.network.slot,
            SLOT_RANGE.start(),
            SLOT_RANGE.end()
        ));
    }
    if let Some(proxy) = &config.network.proxy_url {
        validate_proxy_url(proxy)?;
    }

    if config.extra_props.len() > MAX_EXTRA_PROPS {
        return Err(format!(
            "too many extra properties: at most {MAX_EXTRA_PROPS}"
        ));
    }
    for (key, value) in &config.extra_props {
        validate_prop(key, value)?;
    }
    Ok(())
}

fn validate_mac(mac: &str) -> ValidationResult {
    let octets: Vec<&str> = mac.split(':').collect();
    let well_formed = octets.len() == 6
        && octets
            .iter()
            .all(|o| o.len() == 2 && o.bytes().all(|b| b.is_ascii_hexdigit()));
    if !well_formed {
        return Err(format!(
            "invalid MAC address {mac:?}: expected xx:xx:xx:xx:xx:xx"
        ));
    }
    let first = u8::from_str_radix(octets[0], 16).map_err(|e| e.to_string())?;
    if first & 1 != 0 {
        return Err(format!(
            "invalid MAC address {mac:?}: must be a unicast address"
        ));
    }
    if octets.iter().all(|o| *o == "00") {
        return Err("invalid MAC address: must not be all zeros".into());
    }
    Ok(())
}

fn validate_proxy_url(url: &str) -> ValidationResult {
    validate_text("proxy url", url, MAX_PROXY_URL_LEN, false)?;
    if url.contains(char::is_whitespace) {
        return Err("invalid proxy url: whitespace is not allowed".into());
    }
    const SCHEMES: [&str; 5] = [
        "http://",
        "https://",
        "socks4://",
        "socks5://",
        "socks5h://",
    ];
    let lower = url.to_ascii_lowercase();
    if !SCHEMES
        .iter()
        .any(|s| lower.starts_with(s) && lower.len() > s.len())
    {
        return Err("invalid proxy url: use http, https, socks4, socks5 or socks5h".into());
    }
    Ok(())
}

/// Property names follow Android's rules; values must stay on one line of the props file.
fn validate_prop(key: &str, value: &str) -> ValidationResult {
    if key.is_empty()
        || key.len() > MAX_PROP_KEY_LEN
        || key.starts_with('.')
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'@'))
    {
        return Err(format!(
            "invalid property name {key:?}: use ASCII letters, digits, `.`, `_`, `-`, `:` and `@`"
        ));
    }
    if value.len() > MAX_PROP_VALUE_LEN || value.chars().any(char::is_control) {
        return Err(format!(
            "invalid value for property {key:?}: at most {MAX_PROP_VALUE_LEN} bytes without control characters"
        ));
    }
    Ok(())
}
