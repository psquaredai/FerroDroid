use std::path::{Path, PathBuf};

/// Central path layout for FerroDroid images, per-instance overlays, and runtime sockets.
#[derive(Debug, Clone)]
pub struct FerroPaths {
    pub data_root: PathBuf,
    pub runtime_dir: PathBuf,
}

impl FerroPaths {
    pub fn discover() -> Self {
        let data_root = std::env::var_os("FERRODROID_DATA")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("XDG_DATA_HOME").map(|p| PathBuf::from(p).join("ferrodroid"))
            })
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/ferrodroid"))
            })
            .unwrap_or_else(|| PathBuf::from("/var/lib/ferrodroid"));

        let runtime_dir = std::env::var_os("FERRODROID_RUNTIME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/run/ferrodroid"));

        Self {
            data_root,
            runtime_dir,
        }
    }

    pub fn from_root(data_root: impl Into<PathBuf>, runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_root: data_root.into(),
            runtime_dir: runtime_dir.into(),
        }
    }

    pub fn images_dir(&self) -> PathBuf {
        self.data_root.join("images")
    }

    pub fn image_dir(&self, image_name: &str) -> PathBuf {
        self.images_dir().join(image_name)
    }

    pub fn overlays_dir(&self) -> PathBuf {
        self.data_root.join("overlays")
    }

    pub fn templates_dir(&self) -> PathBuf {
        self.data_root.join("templates")
    }

    pub fn template_dir(&self, template_name: &str) -> PathBuf {
        self.templates_dir().join(template_name)
    }

    pub fn template_manifest_path(&self, template_name: &str) -> PathBuf {
        self.template_dir(template_name).join("template.toml")
    }

    /// Read-Only lowerdir for a shared Game-Template `/data` partition.
    pub fn template_data_base(&self, template_name: &str) -> PathBuf {
        self.template_dir(template_name).join("data-base")
    }

    pub fn instances_dir(&self) -> PathBuf {
        self.data_root.join("instances")
    }

    pub fn instance_dir(&self, instance_id: &str) -> PathBuf {
        self.instances_dir().join(instance_id)
    }

    pub fn instance_config_path(&self, instance_id: &str) -> PathBuf {
        self.instance_dir(instance_id).join("instance.toml")
    }

    /// Standalone writable `/data` directory (used when `data_template` is `None`).
    pub fn instance_data_dir(&self, instance_id: &str) -> PathBuf {
        self.instance_dir(instance_id).join("data")
    }

    /// Per-instance OverlayFS upperdir for `/data` when derived from a `data_template`.
    pub fn instance_data_upper(&self, instance_id: &str) -> PathBuf {
        self.instance_dir(instance_id).join("data-upper")
    }

    /// Per-instance OverlayFS workdir for `/data` when derived from a `data_template`.
    pub fn instance_data_work(&self, instance_id: &str) -> PathBuf {
        self.instance_dir(instance_id).join("data-work")
    }

    /// Runtime mount target for merged OverlayFS `/data` (`data-base` + `data-upper`).
    pub fn instance_data_merged(&self, instance_id: &str) -> PathBuf {
        self.runtime_dir
            .join("instances")
            .join(instance_id)
            .join("data-merged")
    }

    pub fn instance_overlay_upper(&self, instance_id: &str) -> PathBuf {
        self.instance_dir(instance_id).join("overlay-upper")
    }

    pub fn instance_overlay_work(&self, instance_id: &str) -> PathBuf {
        self.instance_dir(instance_id).join("overlay-work")
    }

    pub fn instance_rootfs_mount(&self, instance_id: &str) -> PathBuf {
        self.runtime_dir
            .join("instances")
            .join(instance_id)
            .join("rootfs")
    }

    pub fn instance_binderfs_mount(&self, instance_id: &str) -> PathBuf {
        self.runtime_dir
            .join("instances")
            .join(instance_id)
            .join("binderfs")
    }

    pub fn daemon_socket(&self) -> PathBuf {
        self.runtime_dir.join("daemon.sock")
    }

    pub fn ensure_base_dirs(&self) -> std::io::Result<()> {
        for dir in [
            &self.data_root,
            &self.images_dir(),
            &self.overlays_dir(),
            &self.templates_dir(),
            &self.instances_dir(),
        ] {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }

    pub fn ensure_dir(path: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(path)
    }
}
