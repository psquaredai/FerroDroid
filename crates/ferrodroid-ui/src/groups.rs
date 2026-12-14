use crate::bridge::UiSnapshot;
use anyhow::{Context, Result, ensure};
use ferrodroid_core::{InstanceConfig, InstanceState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub type Members = BTreeSet<String>;

/// Membership is independent of the checkboxes used for an individual launch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Groups {
    pub saved: BTreeMap<String, Members>,
    pub active: Option<String>,
    pub selected: Members,
    #[serde(default)]
    pub separate_windows: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub quick: Members,
}

impl Groups {
    pub fn load(root: &Path) -> Result<Option<Self>> {
        let path = root.join("launcher-groups.toml");
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let groups: Self = toml::from_str(&raw).context("Invalid launcher-groups.toml")?;
                ensure!(
                    groups
                        .active
                        .as_ref()
                        .is_none_or(|name| groups.saved.contains_key(name)),
                    "Unknown active group in launcher-groups.toml"
                );
                Ok(Some(groups))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("Cannot open {}", path.display())),
        }
    }

    pub fn store(&self, root: &Path) -> Result<()> {
        let data = toml::to_string_pretty(self)?;
        fs::create_dir_all(root)?;
        let tmp = root.join(format!(".launcher-groups.{}.tmp", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        let result = file
            .write_all(data.as_bytes())
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&tmp, root.join("launcher-groups.toml")));
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result.context("Cannot save launcher-groups.toml")
    }

    pub fn choose(&mut self, name: &str) {
        if let Some(ids) = self.saved.get(name) {
            self.active = Some(name.to_owned());
            self.quick.clear();
            self.selected.clone_from(ids);
        }
    }

    pub fn edit(&mut self, original: Option<&str>, name: &str, members: Members) -> Result<()> {
        let name = name.trim();
        ensure!(
            !name.is_empty() && name.chars().count() <= 48,
            "Choose a name with 1 to 48 characters."
        );
        ensure!(!members.is_empty(), "Choose at least one instance.");
        ensure!(
            Some(name) == original || !self.saved.contains_key(name),
            "This group name is already in use."
        );
        if let Some(old) = original {
            self.saved.remove(old);
        }
        self.saved.insert(name.into(), members);
        self.choose(name);
        Ok(())
    }

    pub fn visible(&self) -> Members {
        let mut ids = self.selected.clone();
        if let Some(saved) = self.active.as_ref().and_then(|name| self.saved.get(name)) {
            ids.extend(saved.iter().cloned());
        } else {
            ids.extend(self.quick.iter().cloned());
        }
        ids
    }

    pub fn quick_select(&mut self, instances: &[InstanceConfig], count: usize) {
        self.active = None;
        self.selected = instances
            .iter()
            .filter(|i| i.data_template.is_some())
            .chain(instances.iter().filter(|i| i.data_template.is_none()))
            .take(count)
            .map(|i| i.id.clone())
            .collect();
        self.quick.clone_from(&self.selected);
    }
}

pub struct GroupEditor {
    pub original: Option<String>,
    pub name: String,
    pub members: Members,
    pub error: Option<String>,
    pub confirm_remove: bool,
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub enum NextAction {
    StartEngine,
    Retry,
    Select,
    Launch(Vec<String>),
    Display,
    Recover,
    Manage,
}

impl NextAction {
    pub fn label(&self) -> String {
        match self {
            Self::StartEngine => "Start engine".into(),
            Self::Retry => "Retry status".into(),
            Self::Select => "Select instances".into(),
            Self::Launch(ids) => format!("Launch {}", ids.len()),
            Self::Display => "Show display".into(),
            Self::Recover => "Display help".into(),
            Self::Manage => "Manage guests".into(),
        }
    }
}

pub struct Selection {
    pub summary: String,
    pub template: Option<String>,
    pub action: NextAction,
}

impl Selection {
    pub fn new(snap: &UiSnapshot, ids: &Members) -> Self {
        let selected: Vec<_> = snap
            .instances
            .iter()
            .filter(|i| ids.contains(&i.id))
            .collect();
        let count = selected.len();
        let template = selected
            .first()
            .and_then(|first| first.data_template.as_ref())
            .filter(|t| selected.iter().all(|i| i.data_template.as_ref() == Some(t)))
            .cloned();
        let label = template.as_deref().unwrap_or_else(|| {
            if selected.iter().all(|i| i.data_template.is_none()) {
                "Standalone"
            } else {
                "Multiple templates"
            }
        });
        let resolution = match selected.first() {
            Some(first)
                if selected.iter().all(|i| {
                    (i.display.width, i.display.height)
                        == (first.display.width, first.display.height)
                }) =>
            {
                format!("{}p", first.display.height)
            }
            _ => "Mixed resolutions".into(),
        };
        let summary = if count == 0 {
            "Choose instances to launch together".into()
        } else {
            let noun = if count == 1 { "instance" } else { "instances" };
            format!("{count} {noun}    /    {label}    /    {resolution}")
        };
        let launchable: Vec<_> = selected
            .iter()
            .filter(|i| snap.can_start(&i.id))
            .map(|i| i.id.clone())
            .collect();
        let action = if count == 0 {
            NextAction::Select
        } else if !snap.daemon_online {
            NextAction::StartEngine
        } else if !snap.status_available {
            NextAction::Retry
        } else if !launchable.is_empty() {
            NextAction::Launch(launchable)
        } else if selected.iter().all(|i| {
            snap.live_status
                .get(&i.id)
                .is_some_and(|s| s.state == InstanceState::Running)
        }) {
            if selected.iter().all(|i| snap.display_online_for(&i.id)) {
                NextAction::Display
            } else {
                NextAction::Recover
            }
        } else {
            NextAction::Manage
        };
        Self {
            summary,
            template,
            action,
        }
    }
}
