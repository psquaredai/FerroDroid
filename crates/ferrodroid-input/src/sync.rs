use std::collections::BTreeSet;

/// BlueStacks-style Multi-Instance Synchronizer:
/// Mirrors normalized touch/key inputs from one active Master instance to all selected Slaves.
#[derive(Debug, Clone, Default)]
pub struct MultiInstanceSync {
    pub enabled: bool,
    pub master_id: Option<String>,
    pub slave_ids: BTreeSet<String>,
}

impl MultiInstanceSync {
    pub fn set_master(&mut self, id: impl Into<String>) {
        let id = id.into();
        self.slave_ids.remove(&id);
        self.master_id = Some(id);
    }

    pub fn toggle_slave(&mut self, id: &str) {
        if self.master_id.as_deref() == Some(id) {
            return;
        }
        if !self.slave_ids.remove(id) {
            self.slave_ids.insert(id.to_string());
        }
    }

    /// Returns all instance IDs that should receive an input event originating on `source_id`.
    pub fn target_instances<'a>(&'a self, source_id: &'a str) -> Vec<&'a str> {
        let mut targets = vec![source_id];
        if self.enabled && self.master_id.as_deref() == Some(source_id) {
            for slave in &self.slave_ids {
                targets.push(slave.as_str());
            }
        }
        targets
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_broadcasts_from_master_to_slaves_only() {
        let mut sync = MultiInstanceSync::default();
        sync.set_master("game-1");
        sync.toggle_slave("game-2");
        sync.toggle_slave("game-3");
        sync.enabled = true;

        assert_eq!(
            sync.target_instances("game-1"),
            vec!["game-1", "game-2", "game-3"]
        );
        assert_eq!(sync.target_instances("game-2"), vec!["game-2"]);
    }
}
