use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Normalized `[0.0, 1.0]` screen position so keymaps work at any resolution,
/// single-window scale, or Multi-Grid tile size.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NormalizedPos {
    pub x: f64,
    pub y: f64,
}

impl NormalizedPos {
    pub fn new(x: f64, y: f64) -> Self {
        Self {
            x: x.clamp(0.0, 1.0),
            y: y.clamp(0.0, 1.0),
        }
    }
}

/// Virtual analog joystick (e.g. WASD movement in mobile ARPGs / MOBAs / shooters).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasdStick {
    pub center: NormalizedPos,
    /// Drag radius in normalized screen coordinates (e.g. 0.08).
    pub radius: f64,
    pub up_key: String,
    pub down_key: String,
    pub left_key: String,
    pub right_key: String,
}

impl Default for WasdStick {
    fn default() -> Self {
        Self {
            center: NormalizedPos::new(0.16, 0.76),
            radius: 0.09,
            up_key: "w".into(),
            down_key: "s".into(),
            left_key: "a".into(),
            right_key: "d".into(),
        }
    }
}

/// Individual keyboard -> touch mapping rule.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KeyBinding {
    /// Press & hold a single touch spot (skills, attack, jump, interact).
    TapSpot { label: String, pos: NormalizedPos },
    /// Quick swipe from `start` to `end` (dodge roll, camera flick, menu swipe).
    Swipe {
        label: String,
        start: NormalizedPos,
        end: NormalizedPos,
    },
}

/// Complete BlueStacks-style keymapping profile (serializable to TOML per game).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeymapProfile {
    pub name: String,
    pub package_name: Option<String>,
    pub wasd_stick: Option<WasdStick>,
    /// Key name (lowercase, e.g. `"space"`, `"q"`, `"e"`, `"1"`) -> touch action.
    #[serde(default)]
    pub bindings: BTreeMap<String, KeyBinding>,
}

impl KeymapProfile {
    /// Handy default ARPG / Gacha mobile game preset (WASD + Space attack + Q/E/R skills).
    pub fn default_action_rpg() -> Self {
        let mut bindings = BTreeMap::new();
        bindings.insert(
            "space".into(),
            KeyBinding::TapSpot {
                label: "Attack".into(),
                pos: NormalizedPos::new(0.87, 0.80),
            },
        );
        bindings.insert(
            "q".into(),
            KeyBinding::TapSpot {
                label: "Skill 1".into(),
                pos: NormalizedPos::new(0.76, 0.84),
            },
        );
        bindings.insert(
            "e".into(),
            KeyBinding::TapSpot {
                label: "Skill 2".into(),
                pos: NormalizedPos::new(0.79, 0.67),
            },
        );
        bindings.insert(
            "r".into(),
            KeyBinding::TapSpot {
                label: "Ultimate".into(),
                pos: NormalizedPos::new(0.89, 0.62),
            },
        );
        bindings.insert(
            "shift".into(),
            KeyBinding::TapSpot {
                label: "Dodge".into(),
                pos: NormalizedPos::new(0.70, 0.88),
            },
        );

        Self {
            name: "Action RPG Default".into(),
            package_name: None,
            wasd_stick: Some(WasdStick::default()),
            bindings,
        }
    }
}
