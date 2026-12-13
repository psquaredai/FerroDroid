//! Disk accounting is independent of the status poll and the render thread.
use crate::{UiSnapshot, groups::Members};
use ferrodroid_core::{DaemonRequest, DaemonResponse, FerroPaths, protocol::DiskLayer, storage};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct DiskSnapshot {
    sizes: BTreeMap<DiskLayer, Option<u64>>,
    engine: Option<u32>,
    measured: Option<Instant>,
    pub scanning: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Breakdown {
    pub shared: u64,
    pub profiles: u64,
}

pub fn size(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64)
    } else if bytes >= 1 << 20 {
        format!("{:.0} MiB", bytes as f64 / (1u64 << 20) as f64)
    } else if bytes == 0 {
        "0 B".into()
    } else {
        format!("{} KiB", bytes.div_ceil(1024))
    }
}

impl DiskSnapshot {
    fn label(&self, layer: DiskLayer) -> String {
        match self.sizes.get(&layer) {
            Some(Some(bytes)) => size(*bytes),
            None if self.scanning => "…".into(),
            _ => "—".into(),
        }
    }

    pub fn profile(&self, id: &str) -> String {
        self.label(DiskLayer::Instance(id.into()))
    }

    pub fn template(&self, name: &str) -> String {
        self.label(DiskLayer::Template(name.into()))
    }

    pub fn total(&self, snap: &UiSnapshot, ids: &Members) -> Option<Breakdown> {
        let mut totals = Breakdown::default();
        let mut seen = BTreeSet::new();
        let mut found = 0;
        for inst in snap.instances.iter().filter(|i| ids.contains(&i.id)) {
            found += 1;
            let bytes = self
                .sizes
                .get(&DiskLayer::Instance(inst.id.clone()))
                .copied()
                .flatten()?;
            totals.profiles = totals.profiles.checked_add(bytes)?;
            if let Some(name) = &inst.data_template
                && seen.insert(name)
            {
                let bytes = self
                    .sizes
                    .get(&DiskLayer::Template(name.clone()))
                    .copied()
                    .flatten()?;
                totals.shared = totals.shared.checked_add(bytes)?;
            }
        }
        (found == ids.len()).then_some(totals)
    }
}

fn read_size(paths: &FerroPaths, layer: &DiskLayer, online: bool) -> Option<u64> {
    layer.validate().ok()?;
    // The launcher and system service may be configured with different data roots.
    let path = match layer {
        DiskLayer::Instance(id) => paths.instance_dir(id),
        DiskLayer::Template(name) => paths.template_data_base(name),
    };
    if online
        && let Ok(DaemonResponse::DiskUsage {
            bytes,
            device,
            inode,
        }) = crate::bridge::send_daemon_request(
            &paths.daemon_socket(),
            &DaemonRequest::DiskUsage {
                layer: layer.clone(),
            },
        )
        && let Ok(meta) = path.symlink_metadata()
        && (meta.dev(), meta.ino()) == (device, inode)
    {
        return Some(bytes);
    }
    // Older engines and offline use. Refuse partial totals for root-only Android trees.
    storage::measure(paths, layer).ok().map(|u| u.bytes)
}

pub fn schedule(
    paths: &FerroPaths,
    state: &Arc<Mutex<UiSnapshot>>,
    ctx: &egui::Context,
    force: bool,
) {
    let Ok(mut snap) = state.lock() else { return };
    if snap.disk.scanning || snap.last_refresh.is_none() {
        return;
    }
    let engine = snap.daemon_pid;
    let mut layers = BTreeSet::new();
    for inst in &snap.instances {
        layers.insert(DiskLayer::Instance(inst.id.clone()));
        if let Some(name) = &inst.data_template {
            layers.insert(DiskLayer::Template(name.clone()));
        }
    }
    layers.extend(
        snap.templates
            .iter()
            .map(|t| DiskLayer::Template(t.name.clone())),
    );
    if !force
        && snap.disk.engine == engine
        && layers.iter().eq(snap.disk.sizes.keys())
        && snap
            .disk
            .measured
            .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
    {
        return;
    }
    snap.disk.scanning = true;
    drop(snap);
    let paths = paths.clone();
    let state = Arc::clone(state);
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let mut sizes = BTreeMap::new();
        for layer in layers {
            let bytes = read_size(&paths, &layer, engine.is_some());
            sizes.insert(layer, bytes);
        }
        if let Ok(mut snap) = state.lock() {
            snap.disk = DiskSnapshot {
                sizes,
                engine,
                measured: Some(Instant::now()),
                scanning: false,
            };
        }
        ctx.request_repaint();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrodroid_core::{DevicePreset, InstanceConfig};

    #[test]
    fn counts_templates_once_and_tracks_the_current_selection() {
        let mut snap = UiSnapshot::default();
        for (i, tpl) in [Some("a"), Some("a"), Some("b"), None]
            .into_iter()
            .enumerate()
        {
            let id = format!("p{i}");
            let mut cfg =
                InstanceConfig::new(id.clone(), "test", i as u16 + 1, DevicePreset::Pixel8Pro);
            cfg.data_template = tpl.map(String::from);
            snap.instances.push(cfg);
            snap.disk.sizes.insert(DiskLayer::Instance(id), Some(10));
        }
        let mut ids = ["p0", "p1", "p2", "p3"].map(String::from).into();
        assert_eq!(snap.disk.total(&snap, &ids), None);
        snap.disk
            .sizes
            .insert(DiskLayer::Template("a".into()), Some(90));
        snap.disk
            .sizes
            .insert(DiskLayer::Template("b".into()), Some(100));
        assert_eq!(
            snap.disk.total(&snap, &ids),
            Some(Breakdown {
                shared: 190,
                profiles: 40
            })
        );
        ids.remove("p2");
        assert_eq!(
            snap.disk.total(&snap, &ids),
            Some(Breakdown {
                shared: 90,
                profiles: 30
            })
        );
        ids.insert("missing".into());
        assert_eq!(snap.disk.total(&snap, &ids), None);
        assert_eq!(size(10_233_622_528), "9.53 GiB");
        assert_eq!(size(917_057_536), "875 MiB");
    }
}
