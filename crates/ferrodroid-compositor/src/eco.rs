use smithay::reexports::wayland_server::backend::ObjectId;
use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

/// Controls Wayland `wl_surface.frame` callback pacing per Android instance.
///
/// Focused instance receives callbacks at `focused_fps` (e.g. 60/120 FPS).
/// Background callbacks alone cannot pace Android's independent vsync clock.
/// The guest_fps worker also applies an Android-side limit for background apps.
///
/// State is keyed by the full Wayland object identity ([`ObjectId`] by default), never by the bare
/// numeric protocol id: every client allocates its own protocol ids, so two Android instances
/// routinely share the same number for different surfaces.
#[derive(Debug)]
pub struct EcoThrottler<K = ObjectId> {
    pub eco_enabled: bool,
    pub focused_fps: u32,
    pub eco_background_fps: u32,
    last_sent: HashMap<K, Instant>,
    frame_counts: HashMap<K, (Instant, u32, f32)>,
}

impl<K: Hash + Eq + Clone> EcoThrottler<K> {
    pub fn new(eco_enabled: bool, focused_fps: u32, eco_background_fps: u32) -> Self {
        Self {
            eco_enabled,
            focused_fps: focused_fps.max(1),
            eco_background_fps: eco_background_fps.max(1),
            last_sent: HashMap::new(),
            frame_counts: HashMap::new(),
        }
    }

    pub fn target_interval(&self, is_focused: bool) -> Duration {
        let fps = if is_focused || !self.eco_enabled {
            self.focused_fps
        } else {
            self.eco_background_fps
        };
        Duration::from_secs_f64(1.0 / (fps.max(1) as f64))
    }

    /// Returns `true` if a Wayland frame callback should be sent to `surface_key` at `now`.
    pub fn should_send_frame(&mut self, surface_key: &K, is_focused: bool, now: Instant) -> bool {
        let interval = self.target_interval(is_focused);
        let due = match self.last_sent.get(surface_key) {
            None => true,
            Some(&prev) => now.saturating_duration_since(prev) >= interval,
        };

        if due {
            self.last_sent.insert(surface_key.clone(), now);
            self.record_frame(surface_key, now);
        }
        due
    }

    fn record_frame(&mut self, surface_key: &K, now: Instant) {
        let entry = self
            .frame_counts
            .entry(surface_key.clone())
            .or_insert((now, 0, 0.0));
        entry.1 += 1;
        let elapsed = now.saturating_duration_since(entry.0);
        if elapsed >= Duration::from_secs(1) {
            entry.2 = (entry.1 as f32) / elapsed.as_secs_f32();
            entry.0 = now;
            entry.1 = 0;
        }
    }

    pub fn measured_fps(&self, surface_key: &K) -> f32 {
        self.frame_counts
            .get(surface_key)
            .map(|(_, _, fps)| *fps)
            .unwrap_or(0.0)
    }

    pub fn remove(&mut self, surface_key: &K) {
        self.last_sent.remove(surface_key);
        self.frame_counts.remove(surface_key);
    }

    /// Drops pacing state of every surface for which `is_live` returns `false`
    /// (destroyed surfaces and surfaces of disconnected clients).
    pub fn retain_live(&mut self, mut is_live: impl FnMut(&K) -> bool) {
        self.last_sent.retain(|key, _| is_live(key));
        self.frame_counts.retain(|key, _| is_live(key));
    }

    /// Number of surfaces that currently have pacing state.
    pub fn tracked_surfaces(&self) -> usize {
        self.last_sent.len().max(self.frame_counts.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eco_throttler_paces_unfocused_surfaces() {
        let mut throttler = EcoThrottler::new(true, 60, 10);
        let t0 = Instant::now();

        // First frame always sent immediately.
        assert!(throttler.should_send_frame(&1u32, false, t0));
        // 50ms later (< 100ms for 10 FPS) -> throttled.
        assert!(!throttler.should_send_frame(&1, false, t0 + Duration::from_millis(50)));
        // 105ms later -> allowed.
        assert!(throttler.should_send_frame(&1, false, t0 + Duration::from_millis(105)));

        // Focused surface at 60 FPS (~16.6ms interval) is NOT throttled at 20ms.
        assert!(throttler.should_send_frame(&2, true, t0));
        assert!(throttler.should_send_frame(&2, true, t0 + Duration::from_millis(20)));
    }

    #[test]
    fn retain_live_evicts_stale_surfaces() {
        let mut throttler: EcoThrottler<u32> = EcoThrottler::new(true, 60, 10);
        let t0 = Instant::now();
        for key in 1..=3 {
            assert!(throttler.should_send_frame(&key, false, t0));
        }
        assert_eq!(throttler.tracked_surfaces(), 3);

        throttler.retain_live(|key| *key == 2);
        assert_eq!(throttler.tracked_surfaces(), 1);
        assert_eq!(throttler.measured_fps(&1), 0.0);
        // A re-used key starts fresh instead of inheriting the old pacing deadline.
        assert!(throttler.should_send_frame(&1, false, t0 + Duration::from_millis(1)));
        assert!(!throttler.should_send_frame(&2, false, t0 + Duration::from_millis(1)));

        throttler.remove(&1);
        throttler.remove(&2);
        assert_eq!(throttler.tracked_surfaces(), 0);
    }
}
