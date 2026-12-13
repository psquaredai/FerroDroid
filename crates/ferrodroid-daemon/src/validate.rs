//! Validation of RPC requests at the daemon boundary.
//!
//! Every identifier that ends up in a path, cgroup name, hostname, network device or property
//! file is checked here, before the request reaches the container backend. Resource settings are
//! bounded so later arithmetic cannot overflow. The Wayland socket path from a start request is
//! resolved and must be a socket owned by the requesting user in a private directory.

use ferrodroid_core::{
    DaemonRequest,
    validation::{validate_instance_config, validate_instance_id},
};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

pub const MAX_EXEC_ARGS: usize = 256;
pub const MAX_EXEC_ARG_BYTES: usize = 32 * 1024;
pub const MAX_EXEC_TOTAL_BYTES: usize = 128 * 1024;
pub const MAX_WAYLAND_SOCKET_PATH_LEN: usize = 107;

type ValidationResult<T = ()> = Result<T, String>;

/// Validates a request from a peer with `peer_uid`. Returns the request to execute, with the
/// Wayland socket path replaced by its resolved form.
pub fn validate_request(req: DaemonRequest, peer_uid: u32) -> ValidationResult<DaemonRequest> {
    match req {
        DaemonRequest::Ping | DaemonRequest::Doctor | DaemonRequest::ListInstances => Ok(req),
        DaemonRequest::DiskUsage { ref layer } => {
            layer.validate()?;
            Ok(req)
        }
        DaemonRequest::StartInstance {
            config,
            wayland_socket,
        } => {
            validate_instance_config(&config)?;
            let wayland_socket = wayland_socket
                .map(|path| validate_wayland_socket(&path, peer_uid))
                .transpose()?;
            Ok(DaemonRequest::StartInstance {
                config,
                wayland_socket,
            })
        }
        DaemonRequest::StopInstance {
            ref instance_id, ..
        }
        | DaemonRequest::FreezeInstance { ref instance_id }
        | DaemonRequest::ThawInstance { ref instance_id }
        | DaemonRequest::GetStatus { ref instance_id } => {
            validate_instance_id(instance_id)?;
            Ok(req)
        }
        DaemonRequest::Exec {
            ref instance_id,
            ref args,
        } => {
            validate_instance_id(instance_id)?;
            validate_exec_args(args)?;
            Ok(req)
        }
    }
}

fn validate_exec_args(args: &[String]) -> ValidationResult {
    if args.is_empty() || args.len() > MAX_EXEC_ARGS {
        return Err(format!("exec needs 1 to {MAX_EXEC_ARGS} arguments"));
    }
    if args[0].is_empty() {
        return Err("exec command must not be empty".into());
    }
    let mut total = 0usize;
    for arg in args {
        if arg.len() > MAX_EXEC_ARG_BYTES {
            return Err(format!(
                "exec argument longer than {MAX_EXEC_ARG_BYTES} bytes"
            ));
        }
        if arg.contains('\0') {
            return Err("exec arguments must not contain NUL bytes".into());
        }
        total += arg.len();
    }
    if total > MAX_EXEC_TOTAL_BYTES {
        return Err(format!(
            "exec arguments exceed {MAX_EXEC_TOTAL_BYTES} bytes in total"
        ));
    }
    Ok(())
}

/// Resolves the host Wayland socket and checks that the requesting user may hand it over.
///
/// The resolved path must be a socket in a directory that is owned by the socket's owner (or
/// root) and not writable by group or others, as `$XDG_RUNTIME_DIR` is. A non-root peer must own
/// the socket. Returns the resolved path, which is what the container mounts.
pub fn validate_wayland_socket(raw: &str, peer_uid: u32) -> ValidationResult<String> {
    let path = Path::new(raw);
    if raw.is_empty() || raw.len() > MAX_WAYLAND_SOCKET_PATH_LEN || raw.contains('\0') {
        return Err(format!(
            "invalid wayland socket path: must be 1 to {MAX_WAYLAND_SOCKET_PATH_LEN} bytes"
        ));
    }
    if !path.is_absolute() || crate::socket::has_dot_segments(path) {
        return Err(format!(
            "invalid wayland socket path {raw:?}: must be absolute without `.` or `..`"
        ));
    }
    let resolved = path
        .canonicalize()
        .map_err(|e| format!("wayland socket {raw:?} is not accessible: {e}"))?;
    let meta = std::fs::symlink_metadata(&resolved)
        .map_err(|e| format!("wayland socket {raw:?} is not accessible: {e}"))?;
    if !meta.file_type().is_socket() {
        return Err(format!("wayland socket {raw:?} is not a Unix socket"));
    }
    if peer_uid != 0 && meta.uid() != peer_uid {
        return Err(format!(
            "wayland socket {raw:?} is not owned by the requesting user"
        ));
    }
    let parent = resolved
        .parent()
        .ok_or_else(|| format!("wayland socket {raw:?} has no parent directory"))?;
    let parent_meta = std::fs::symlink_metadata(parent)
        .map_err(|e| format!("cannot inspect wayland socket directory: {e}"))?;
    if parent_meta.uid() != meta.uid() && parent_meta.uid() != 0 {
        return Err(format!(
            "wayland socket directory {} is not owned by the socket owner",
            parent.display()
        ));
    }
    if parent_meta.mode() & 0o022 != 0 {
        return Err(format!(
            "wayland socket directory {} is writable by other users",
            parent.display()
        ));
    }
    let resolved = resolved
        .into_os_string()
        .into_string()
        .map_err(|_| "wayland socket path is not valid UTF-8".to_string())?;
    if resolved.len() > MAX_WAYLAND_SOCKET_PATH_LEN {
        return Err("resolved wayland socket path is too long".into());
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::tests::TestDir;
    use ferrodroid_core::{
        DevicePreset, InstanceConfig,
        validation::{MAX_EXTRA_PROPS, MAX_MEMORY_MB},
    };
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    fn valid_config() -> InstanceConfig {
        InstanceConfig::new(
            "Game 1",
            "lineage-20-gapps-x86_64",
            1,
            DevicePreset::RogPhone8,
        )
    }

    fn uid() -> u32 {
        nix::unistd::geteuid().as_raw()
    }

    fn start(config: InstanceConfig) -> DaemonRequest {
        DaemonRequest::StartInstance {
            config,
            wayland_socket: None,
        }
    }

    #[test]
    fn accepts_default_configs_for_all_presets() {
        for preset in [
            DevicePreset::RogPhone8,
            DevicePreset::GalaxyS24Ultra,
            DevicePreset::Pixel8Pro,
            DevicePreset::OnePlus12,
            DevicePreset::Custom,
        ] {
            let mut config = InstanceConfig::new("My Game", "lineage-20.0_x86", 249, preset);
            config.data_template = Some("epic7-base".into());
            config.network.proxy_url = Some("socks5://127.0.0.1:1080".into());
            config
                .extra_props
                .insert("ro.dalvik.vm.native.bridge".into(), "libhoudini.so".into());
            validate_instance_config(&config).unwrap();
        }
        assert!(validate_request(DaemonRequest::Ping, 1000).is_ok());
        assert!(validate_request(DaemonRequest::ListInstances, 1000).is_ok());
    }

    #[test]
    fn rejects_unsafe_identifiers() {
        for id in [
            "",
            "../etc",
            "a/b",
            "-x",
            "a b",
            "a.b",
            "ü",
            &"x".repeat(65),
        ] {
            assert!(validate_instance_id(id).is_err(), "id {id:?}");
            let req = DaemonRequest::GetStatus {
                instance_id: id.to_string(),
            };
            assert!(validate_request(req, 1000).is_err());
            let req = DaemonRequest::StopInstance {
                instance_id: id.to_string(),
                force: true,
            };
            assert!(validate_request(req, 1000).is_err());
        }
        for id in ["game-1", "inst-1a2b3c4d", "A_b-9"] {
            assert!(validate_instance_id(id).is_ok(), "id {id:?}");
        }

        for name in [
            "",
            ".",
            "..",
            "../x",
            "a/b",
            ".hidden",
            "-x",
            "a\nb",
            &"y".repeat(129),
        ] {
            let mut config = valid_config();
            config.image_name = name.to_string();
            assert!(
                validate_request(start(config), 1000).is_err(),
                "image {name:?}"
            );
            let mut config = valid_config();
            config.data_template = Some(name.to_string());
            assert!(
                validate_request(start(config), 1000).is_err(),
                "template {name:?}"
            );
        }

        let mut config = valid_config();
        config.id = "../../escape".into();
        assert!(validate_request(start(config), 1000).is_err());
    }

    #[test]
    fn rejects_property_injection() {
        let mut config = valid_config();
        config.device.model = "Pixel\nro.debuggable=1".into();
        assert!(validate_instance_config(&config).is_err());

        let mut config = valid_config();
        config
            .extra_props
            .insert("ro.x".into(), "1\nro.secure=0".into());
        assert!(validate_instance_config(&config).is_err());

        let mut config = valid_config();
        config.extra_props.insert("ro.x=1".into(), "1".into());
        assert!(validate_instance_config(&config).is_err());

        let mut config = valid_config();
        for i in 0..=MAX_EXTRA_PROPS {
            config.extra_props.insert(format!("p.{i}"), "v".into());
        }
        assert!(validate_instance_config(&config).is_err());

        let mut config = valid_config();
        config.name = "bad\u{7}name".into();
        assert!(validate_instance_config(&config).is_err());
    }

    #[test]
    fn rejects_bad_identity_fields() {
        let cases: [fn(&mut InstanceConfig); 7] = [
            |c| c.device.serial = "FD 12".into(),
            |c| c.device.serial = String::new(),
            |c| c.device.android_id = "xyz".into(),
            |c| c.device.mac_address = "02:fd:00:00:00".into(),
            |c| c.device.mac_address = "03:fd:00:00:00:01".into(),
            |c| c.device.mac_address = "00:00:00:00:00:00".into(),
            |c| c.device.mac_address = "02;fd;00;00;00;01".into(),
        ];
        for case in cases {
            let mut config = valid_config();
            case(&mut config);
            assert!(validate_instance_config(&config).is_err());
        }
    }

    #[test]
    fn rejects_out_of_range_resources() {
        let cases: [fn(&mut InstanceConfig); 13] = [
            |c| c.display.width = 0,
            |c| c.display.height = 100_000,
            |c| c.display.dpi = 10,
            |c| c.display.target_fps = 0,
            |c| c.display.target_fps = 1000,
            |c| c.resources.memory_max_mb = u64::MAX,
            |c| c.resources.memory_high_mb = MAX_MEMORY_MB + 1,
            |c| {
                c.resources.memory_high_mb = 4096;
                c.resources.memory_max_mb = 1024;
            },
            |c| c.resources.cpu_quota_percent = u32::MAX,
            |c| c.eco_mode.background_fps = 10_000,
            |c| c.network.slot = 0,
            |c| c.network.slot = 250,
            |c| c.network.proxy_url = Some("file:///etc/passwd".into()),
        ];
        for case in cases {
            let mut config = valid_config();
            case(&mut config);
            assert!(validate_instance_config(&config).is_err());
        }

        // Zero still means "no limit".
        let mut config = valid_config();
        config.resources.memory_high_mb = 0;
        config.resources.memory_max_mb = 0;
        config.resources.cpu_quota_percent = 0;
        validate_instance_config(&config).unwrap();
    }

    #[test]
    fn bounds_exec_arguments() {
        let exec = |args: Vec<String>| DaemonRequest::Exec {
            instance_id: "game-1".into(),
            args,
        };
        assert!(validate_request(exec(vec!["getprop".into()]), 1000).is_ok());
        assert!(validate_request(exec(vec![]), 1000).is_err());
        assert!(validate_request(exec(vec![String::new()]), 1000).is_err());
        assert!(validate_request(exec(vec!["a\0b".into()]), 1000).is_err());
        assert!(validate_request(exec(vec!["x".into(); MAX_EXEC_ARGS + 1]), 1000).is_err());
        assert!(validate_request(exec(vec!["x".repeat(MAX_EXEC_ARG_BYTES + 1)]), 1000).is_err());
        let big = vec!["x".repeat(MAX_EXEC_ARG_BYTES); 5];
        assert!(validate_request(exec(big), 1000).is_err());
    }

    #[test]
    fn wayland_socket_must_belong_to_peer() {
        let dir = TestDir::new("wl");
        let sock = dir.0.join("wl-0");
        let _listener = UnixListener::bind(&sock).unwrap();
        let raw = sock.to_str().unwrap();

        let resolved = validate_wayland_socket(raw, uid()).unwrap();
        assert_eq!(Path::new(&resolved), sock.canonicalize().unwrap());
        // Root may pass any user's socket.
        assert!(validate_wayland_socket(raw, 0).is_ok());
        // Another user may not.
        if uid() != 0 {
            assert!(validate_wayland_socket(raw, uid() + 1).is_err());
        }

        // Symlinks are resolved before checking, so the target counts.
        let link = dir.0.join("link");
        std::os::unix::fs::symlink(&sock, &link).unwrap();
        assert_eq!(
            validate_wayland_socket(link.to_str().unwrap(), uid()).unwrap(),
            resolved
        );
        let passwd = dir.0.join("passwd-link");
        std::os::unix::fs::symlink("/etc/passwd", &passwd).unwrap();
        assert!(validate_wayland_socket(passwd.to_str().unwrap(), uid()).is_err());
        assert!(validate_wayland_socket(passwd.to_str().unwrap(), 0).is_err());

        let file = dir.0.join("plain");
        std::fs::write(&file, b"").unwrap();
        assert!(validate_wayland_socket(file.to_str().unwrap(), uid()).is_err());

        for bad in [
            "",
            "relative/wl-0",
            "/run/user/1000/../0/wl-0",
            "/run/./user/wl-0",
            "/missing/wl-0",
        ] {
            assert!(validate_wayland_socket(bad, uid()).is_err(), "{bad:?}");
        }

        // Request-level: the resolved path replaces the raw one.
        let req = DaemonRequest::StartInstance {
            config: valid_config(),
            wayland_socket: Some(link.to_str().unwrap().to_string()),
        };
        match validate_request(req, uid()).unwrap() {
            DaemonRequest::StartInstance { wayland_socket, .. } => {
                assert_eq!(wayland_socket.as_deref(), Some(resolved.as_str()));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn wayland_socket_directory_must_be_private() {
        let dir = TestDir::new("wlshared");
        let shared = dir.0.join("shared");
        std::fs::create_dir(&shared).unwrap();
        let sock = shared.join("wl-0");
        let _listener = UnixListener::bind(&sock).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(validate_wayland_socket(sock.to_str().unwrap(), uid()).is_err());
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(validate_wayland_socket(sock.to_str().unwrap(), uid()).is_ok());
    }
}
