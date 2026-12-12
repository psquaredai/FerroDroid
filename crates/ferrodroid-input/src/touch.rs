use crate::keymap::{KeyBinding, KeymapProfile};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizedPoint {
    pub x: f64,
    pub y: f64,
}

impl NormalizedPoint {
    pub fn new(x: f64, y: f64) -> Self {
        Self {
            x: x.clamp(0.0, 1.0),
            y: y.clamp(0.0, 1.0),
        }
    }

    pub fn to_surface_coords(self, width: f64, height: f64) -> (f64, f64) {
        (self.x * width, self.y * height)
    }
}

/// Low-level multi-touch event emitted toward the compositor (`wl_touch`) or future VM backend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TouchEvent {
    Down { slot: i32, pos: NormalizedPoint },
    Motion { slot: i32, pos: NormalizedPoint },
    Up { slot: i32 },
}

/// Allocates stable multi-touch finger IDs (0..=15) so WASD, multiple skill keys,
/// and mouse-as-touch never collide on the same Android finger slot.
#[derive(Debug, Default)]
pub struct TouchSlotAllocator {
    in_use: HashSet<i32>,
}

impl TouchSlotAllocator {
    pub fn acquire(&mut self) -> Option<i32> {
        (0..16).find(|&slot| self.in_use.insert(slot))
    }

    pub fn release(&mut self, slot: i32) {
        self.in_use.remove(&slot);
    }
}

/// Translates desktop keyboard + mouse events into native multi-touch streams using a `KeymapProfile`.
#[derive(Debug)]
pub struct VirtualInputEngine {
    pub enabled: bool,
    pub profile: KeymapProfile,
    slots: TouchSlotAllocator,
    /// Active touch slot per pressed keybinding.
    active_key_slots: HashMap<String, i32>,
    /// Active touch slot for the virtual WASD joystick (if any direction key is held).
    wasd_slot: Option<i32>,
    wasd_held: HashSet<String>,
    /// Dedicated slot for primary mouse button -> touch translation.
    mouse_slot: Option<i32>,
}

impl VirtualInputEngine {
    pub fn new(profile: KeymapProfile) -> Self {
        Self {
            enabled: true,
            profile,
            slots: TouchSlotAllocator::default(),
            active_key_slots: HashMap::new(),
            wasd_slot: None,
            wasd_held: HashSet::new(),
            mouse_slot: None,
        }
    }

    /// Translate host mouse button/drag inside an Android viewport into native touch events.
    pub fn handle_mouse_down(&mut self, pos: NormalizedPoint) -> Vec<TouchEvent> {
        if let Some(slot) = self.mouse_slot {
            return vec![TouchEvent::Motion { slot, pos }];
        }
        if let Some(slot) = self.slots.acquire() {
            self.mouse_slot = Some(slot);
            vec![TouchEvent::Down { slot, pos }]
        } else {
            Vec::new()
        }
    }

    pub fn handle_mouse_move(&mut self, pos: NormalizedPoint) -> Vec<TouchEvent> {
        if let Some(slot) = self.mouse_slot {
            vec![TouchEvent::Motion { slot, pos }]
        } else {
            Vec::new()
        }
    }

    pub fn handle_mouse_up(&mut self) -> Vec<TouchEvent> {
        if let Some(slot) = self.mouse_slot.take() {
            self.slots.release(slot);
            vec![TouchEvent::Up { slot }]
        } else {
            Vec::new()
        }
    }

    /// Translate a key press/release into touch events if mapped in the active `KeymapProfile`.
    /// Returns `Some(events)` when consumed by the keymapper, or `None` to pass raw keyboard input through.
    pub fn handle_key(&mut self, key_name: &str, pressed: bool) -> Option<Vec<TouchEvent>> {
        if !self.enabled {
            return None;
        }
        let key = key_name.to_ascii_lowercase();

        // 1. Check virtual WASD joystick first.
        if let Some(stick) = self.profile.wasd_stick.clone() {
            let is_stick_key = key == stick.up_key
                || key == stick.down_key
                || key == stick.left_key
                || key == stick.right_key;
            if is_stick_key {
                if pressed {
                    self.wasd_held.insert(key);
                } else {
                    self.wasd_held.remove(&key);
                }
                return Some(self.update_wasd_stick(&stick));
            }
        }

        // 2. Check regular key bindings.
        let binding = self.profile.bindings.get(&key)?.clone();
        match binding {
            KeyBinding::TapSpot { pos, .. } => {
                if pressed {
                    if self.active_key_slots.contains_key(&key) {
                        return Some(Vec::new()); // ignore key repeat
                    }
                    let slot = self.slots.acquire()?;
                    self.active_key_slots.insert(key, slot);
                    Some(vec![TouchEvent::Down {
                        slot,
                        pos: NormalizedPoint::new(pos.x, pos.y),
                    }])
                } else if let Some(slot) = self.active_key_slots.remove(&key) {
                    self.slots.release(slot);
                    Some(vec![TouchEvent::Up { slot }])
                } else {
                    Some(Vec::new())
                }
            }
            KeyBinding::Swipe { start, end, .. } => {
                if pressed {
                    let slot = self.slots.acquire()?;
                    self.slots.release(slot);
                    Some(vec![
                        TouchEvent::Down {
                            slot,
                            pos: NormalizedPoint::new(start.x, start.y),
                        },
                        TouchEvent::Motion {
                            slot,
                            pos: NormalizedPoint::new(end.x, end.y),
                        },
                        TouchEvent::Up { slot },
                    ])
                } else {
                    Some(Vec::new())
                }
            }
        }
    }

    fn update_wasd_stick(&mut self, stick: &crate::keymap::WasdStick) -> Vec<TouchEvent> {
        let mut dx = 0.0f64;
        let mut dy = 0.0f64;
        if self.wasd_held.contains(&stick.left_key) {
            dx -= 1.0;
        }
        if self.wasd_held.contains(&stick.right_key) {
            dx += 1.0;
        }
        if self.wasd_held.contains(&stick.up_key) {
            dy -= 1.0;
        }
        if self.wasd_held.contains(&stick.down_key) {
            dy += 1.0;
        }

        if dx == 0.0 && dy == 0.0 {
            if let Some(slot) = self.wasd_slot.take() {
                self.slots.release(slot);
                return vec![TouchEvent::Up { slot }];
            }
            return Vec::new();
        }

        // Normalize diagonal vectors so diagonal movement isn't faster than cardinal movement.
        let len = (dx * dx + dy * dy).sqrt();
        let target = NormalizedPoint::new(
            stick.center.x + (dx / len) * stick.radius,
            stick.center.y + (dy / len) * stick.radius,
        );

        if let Some(slot) = self.wasd_slot {
            vec![TouchEvent::Motion { slot, pos: target }]
        } else if let Some(slot) = self.slots.acquire() {
            self.wasd_slot = Some(slot);
            // Touch down at stick center first, then drag to direction (expected by Unity/Unreal sticks).
            vec![
                TouchEvent::Down {
                    slot,
                    pos: NormalizedPoint::new(stick.center.x, stick.center.y),
                },
                TouchEvent::Motion { slot, pos: target },
            ]
        } else {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasd_and_skill_use_distinct_multitouch_slots() {
        let mut engine = VirtualInputEngine::new(KeymapProfile::default_action_rpg());

        let ev_w = engine.handle_key("w", true).unwrap();
        assert_eq!(ev_w.len(), 2); // Down at center + Motion up

        let ev_space = engine.handle_key("space", true).unwrap();
        assert_eq!(ev_space.len(), 1);

        let w_slot = match ev_w[0] {
            TouchEvent::Down { slot, .. } => slot,
            _ => panic!("expected Down"),
        };
        let space_slot = match ev_space[0] {
            TouchEvent::Down { slot, .. } => slot,
            _ => panic!("expected Down"),
        };
        assert_ne!(w_slot, space_slot);

        // Release W while Space is still held.
        let ev_w_up = engine.handle_key("w", false).unwrap();
        assert_eq!(ev_w_up, vec![TouchEvent::Up { slot: w_slot }]);
    }
}
