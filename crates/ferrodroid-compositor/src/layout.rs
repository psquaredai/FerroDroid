use ferrodroid_core::LayoutMode;
use ferrodroid_input::NormalizedPoint;

/// Screen rectangle inside the host compositor window assigned to an Android surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TileRect {
    pub index: usize,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub is_focused: bool,
}

impl TileRect {
    /// Returns the aspect-ratio-preserving sub-rectangle (e.g. 1280x720) centered inside this tile,
    /// along with the uniform render scale factor.
    pub fn fitted(&self, surface_w: i32, surface_h: i32) -> (TileRect, f64) {
        let scale = ((self.width as f64 / surface_w.max(1) as f64)
            .min(self.height as f64 / surface_h.max(1) as f64))
        .max(0.1);
        let drawn_w = (surface_w as f64 * scale) as i32;
        let drawn_h = (surface_h as f64 * scale) as i32;
        let rect = TileRect {
            index: self.index,
            x: self.x + (self.width - drawn_w) / 2,
            y: self.y + (self.height - drawn_h) / 2,
            width: drawn_w,
            height: drawn_h,
            is_focused: self.is_focused,
        };
        (rect, scale)
    }

    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x as f64
            && py >= self.y as f64
            && px <= (self.x + self.width) as f64
            && py <= (self.y + self.height) as f64
    }

    pub fn to_normalized(&self, px: f64, py: f64) -> NormalizedPoint {
        let nx = if self.width > 0 {
            (px - self.x as f64) / (self.width as f64)
        } else {
            0.0
        };
        let ny = if self.height > 0 {
            (py - self.y as f64) / (self.height as f64)
        } else {
            0.0
        };
        NormalizedPoint::new(nx, ny)
    }
}

/// Computes live-switchable layouts between:
/// - `LayoutMode::MultiGrid`: tiles all active Android surfaces cleanly in an `N`-grid.
/// - `LayoutMode::SingleWindows`: focuses one surface full-viewport (or dedicated per-instance window).
#[derive(Debug, Clone)]
pub struct LayoutEngine {
    pub mode: LayoutMode,
    pub focused_index: usize,
    pub padding: i32,
}

impl Default for LayoutEngine {
    fn default() -> Self {
        Self {
            mode: LayoutMode::MultiGrid,
            focused_index: 0,
            padding: 8,
        }
    }
}

impl LayoutEngine {
    pub fn toggle_mode(&mut self) -> LayoutMode {
        self.mode = match self.mode {
            LayoutMode::MultiGrid => LayoutMode::SingleWindows,
            LayoutMode::SingleWindows => LayoutMode::MultiGrid,
        };
        self.mode
    }

    pub fn compute_tiles(&self, surface_count: usize, host_w: i32, host_h: i32) -> Vec<TileRect> {
        if surface_count == 0 || host_w <= 0 || host_h <= 0 {
            return Vec::new();
        }

        let focused = self.focused_index.min(surface_count - 1);

        match self.mode {
            LayoutMode::SingleWindows => {
                vec![TileRect {
                    index: focused,
                    x: 0,
                    y: 0,
                    width: host_w,
                    height: host_h,
                    is_focused: true,
                }]
            }
            LayoutMode::MultiGrid => {
                let cols = (surface_count as f64).sqrt().ceil() as i32;
                let rows = ((surface_count as i32) + cols - 1) / cols;
                let pad = self.padding;

                let cell_w = ((host_w - pad * (cols + 1)) / cols).max(64);
                let cell_h = ((host_h - pad * (rows + 1)) / rows).max(64);

                let mut tiles = Vec::with_capacity(surface_count);
                for idx in 0..surface_count {
                    let col = (idx as i32) % cols;
                    let row = (idx as i32) / cols;
                    let x = pad + col * (cell_w + pad);
                    let y = pad + row * (cell_h + pad);
                    tiles.push(TileRect {
                        index: idx,
                        x,
                        y,
                        width: cell_w,
                        height: cell_h,
                        is_focused: idx == focused,
                    });
                }
                tiles
            }
        }
    }

    /// Legacy hit test assuming every surface uses [`DEFAULT_SURFACE_SIZE`].
    ///
    /// Prefer [`LayoutEngine::hit_test_sized`] which honours the real surface geometry.
    pub fn hit_test(
        &self,
        surface_count: usize,
        host_w: i32,
        host_h: i32,
        px: f64,
        py: f64,
    ) -> Option<(usize, NormalizedPoint)> {
        let sizes = vec![DEFAULT_SURFACE_SIZE; surface_count];
        self.hit_test_sized(&sizes, host_w, host_h, px, py)
    }

    /// Legacy variant of [`LayoutEngine::tile_normalized_sized`] assuming
    /// [`DEFAULT_SURFACE_SIZE`] for every surface.
    pub fn tile_normalized(
        &self,
        surface_count: usize,
        host_w: i32,
        host_h: i32,
        tile_idx: usize,
        px: f64,
        py: f64,
    ) -> Option<NormalizedPoint> {
        let sizes = vec![DEFAULT_SURFACE_SIZE; surface_count];
        self.tile_normalized_sized(&sizes, host_w, host_h, tile_idx, px, py)
    }

    /// Computes the letterboxed on-screen rectangle and render scale of every visible surface.
    ///
    /// `surface_sizes[i]` is the logical `(width, height)` of surface `i`. The returned
    /// rectangles are the single source of truth for rendering, focus borders, pointer
    /// hit-testing, touch mapping and synchronized gestures.
    pub fn fitted_tiles(
        &self,
        surface_sizes: &[SurfaceSize],
        host_w: i32,
        host_h: i32,
    ) -> Vec<(TileRect, f64)> {
        self.compute_tiles(surface_sizes.len(), host_w, host_h)
            .into_iter()
            .map(|tile| {
                let (w, h) = sanitize_size(surface_sizes[tile.index]);
                tile.fitted(w, h)
            })
            .collect()
    }

    /// Finds the surface under `(px, py)` using each surface's actual geometry.
    ///
    /// Points in the letterbox bars around a fitted surface do not hit anything.
    pub fn hit_test_sized(
        &self,
        surface_sizes: &[SurfaceSize],
        host_w: i32,
        host_h: i32,
        px: f64,
        py: f64,
    ) -> Option<(usize, NormalizedPoint)> {
        self.fitted_tiles(surface_sizes, host_w, host_h)
            .into_iter()
            .find(|(fitted, _)| fitted.contains(px, py))
            .map(|(fitted, _)| (fitted.index, fitted.to_normalized(px, py)))
    }

    /// Maps `(px, py)` into clamped normalized `[0..1]` coordinates for a specific tile using
    /// its actual surface geometry (keeps active drags smooth past the tile border).
    pub fn tile_normalized_sized(
        &self,
        surface_sizes: &[SurfaceSize],
        host_w: i32,
        host_h: i32,
        tile_idx: usize,
        px: f64,
        py: f64,
    ) -> Option<NormalizedPoint> {
        self.fitted_tiles(surface_sizes, host_w, host_h)
            .into_iter()
            .find(|(fitted, _)| fitted.index == tile_idx)
            .map(|(fitted, _)| fitted.to_normalized(px, py))
    }
}

/// Logical `(width, height)` of an Android surface.
pub type SurfaceSize = (i32, i32);

/// Geometry assumed until a surface has committed a buffer (matches the advertised `wl_output`).
pub const DEFAULT_SURFACE_SIZE: SurfaceSize = (1280, 720);

/// Replaces degenerate sizes with [`DEFAULT_SURFACE_SIZE`] so scaling never divides by zero.
pub fn sanitize_size(size: SurfaceSize) -> SurfaceSize {
    if size.0 > 0 && size.1 > 0 {
        size
    } else {
        DEFAULT_SURFACE_SIZE
    }
}

/// Maps a normalized point onto surface-local logical coordinates of a surface with `size`.
///
/// The result stays strictly inside the surface so the right and bottom edges still hit it.
pub fn normalized_to_surface(size: SurfaceSize, norm: NormalizedPoint) -> (f64, f64) {
    let (w, h) = sanitize_size(size);
    let (x, y) = norm.to_surface_coords(w as f64, h as f64);
    let max_x = (w as f64 - EDGE_EPSILON).max(0.0);
    let max_y = (h as f64 - EDGE_EPSILON).max(0.0);
    (x.clamp(0.0, max_x), y.clamp(0.0, max_y))
}

const EDGE_EPSILON: f64 = 0.001;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_and_single_layout_switching() {
        let mut engine = LayoutEngine::default();
        let grid_tiles = engine.compute_tiles(4, 1600, 900);
        assert_eq!(grid_tiles.len(), 4);
        assert!(grid_tiles[0].is_focused);
        assert!(!grid_tiles[3].is_focused);

        // Hit-test bottom-right tile (index 3)
        let (hit_idx, norm) = engine.hit_test(4, 1600, 900, 1200.0, 700.0).unwrap();
        assert_eq!(hit_idx, 3);
        assert!(norm.x > 0.2 && norm.x < 0.8);

        // Switch live to SingleWindows mode
        engine.focused_index = 3;
        assert_eq!(engine.toggle_mode(), LayoutMode::SingleWindows);
        let single_tiles = engine.compute_tiles(4, 1600, 900);
        assert_eq!(single_tiles.len(), 1);
        assert_eq!(single_tiles[0].index, 3);
        assert_eq!(single_tiles[0].width, 1600);
        assert_eq!(single_tiles[0].height, 900);
    }

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn landscape_surface_is_pillarboxed_in_wide_host() {
        let engine = LayoutEngine {
            mode: LayoutMode::SingleWindows,
            ..Default::default()
        };
        // 2000x720 host, 1280x720 surface -> scale 1.0, 360px bars left and right.
        let tiles = engine.fitted_tiles(&[(1280, 720)], 2000, 720);
        let (fitted, scale) = tiles[0];
        assert!(approx(scale, 1.0));
        assert_eq!(
            (fitted.x, fitted.y, fitted.width, fitted.height),
            (360, 0, 1280, 720)
        );

        assert!(
            engine
                .hit_test_sized(&[(1280, 720)], 2000, 720, 100.0, 360.0)
                .is_none()
        );
        let (idx, norm) = engine
            .hit_test_sized(&[(1280, 720)], 2000, 720, 360.0 + 640.0, 360.0)
            .unwrap();
        assert_eq!(idx, 0);
        assert!(approx(norm.x, 0.5) && approx(norm.y, 0.5));
    }

    #[test]
    fn portrait_surface_is_letterboxed_and_maps_to_real_geometry() {
        let engine = LayoutEngine {
            mode: LayoutMode::SingleWindows,
            ..Default::default()
        };
        // Portrait 720x1280 surface in a 1280x720 host: scale 0.5625, drawn 405x720 centered.
        let sizes = [(720, 1280)];
        let (fitted, scale) = engine.fitted_tiles(&sizes, 1280, 720)[0];
        assert!(approx(scale, 0.5625));
        assert_eq!((fitted.width, fitted.height), (405, 720));
        assert_eq!(fitted.x, (1280 - 405) / 2);

        // The old fixed 1280x720 assumption would accept this point in the bar; real geometry rejects it.
        assert!(
            engine
                .hit_test_sized(&sizes, 1280, 720, 100.0, 360.0)
                .is_none()
        );
        assert!(engine.hit_test(1, 1280, 720, 100.0, 360.0).is_some());

        // Bottom-right corner of the drawn surface maps to the bottom-right of the portrait surface.
        let px = (fitted.x + fitted.width) as f64;
        let py = fitted.height as f64;
        let (_, norm) = engine.hit_test_sized(&sizes, 1280, 720, px, py).unwrap();
        let (sx, sy) = normalized_to_surface(sizes[0], norm);
        assert!(sx < 720.0 && sx > 719.0);
        assert!(sy < 1280.0 && sy > 1279.0);
    }

    #[test]
    fn mixed_resolutions_share_one_grid_consistently() {
        let engine = LayoutEngine::default();
        let sizes = [(1280, 720), (720, 1280), (1920, 1080), (1080, 2400)];
        let (host_w, host_h) = (1600, 900);
        let fitted = engine.fitted_tiles(&sizes, host_w, host_h);
        assert_eq!(fitted.len(), 4);

        for (tile, scale) in &fitted {
            let (w, h) = sizes[tile.index];
            // Aspect ratio of each drawn rectangle follows its own surface, not a global default.
            let drawn_ratio = tile.width as f64 / tile.height as f64;
            let surface_ratio = w as f64 / h as f64;
            assert!(
                (drawn_ratio - surface_ratio).abs() < 0.02,
                "tile {}",
                tile.index
            );
            assert!(approx(tile.width as f64, (w as f64 * scale).trunc()));

            // The centre of every drawn rectangle hits its own surface at (0.5, 0.5).
            let cx = tile.x as f64 + tile.width as f64 / 2.0;
            let cy = tile.y as f64 + tile.height as f64 / 2.0;
            let (idx, norm) = engine
                .hit_test_sized(&sizes, host_w, host_h, cx, cy)
                .unwrap();
            assert_eq!(idx, tile.index);
            assert!((norm.x - 0.5).abs() < 0.01 && (norm.y - 0.5).abs() < 0.01);
            let (sx, sy) = normalized_to_surface((w, h), norm);
            assert!((sx - w as f64 / 2.0).abs() < w as f64 * 0.01);
            assert!((sy - h as f64 / 2.0).abs() < h as f64 * 0.01);
        }

        // Drags that leave a tile stay clamped to that tile's own surface.
        let norm = engine
            .tile_normalized_sized(&sizes, host_w, host_h, 1, -500.0, 5000.0)
            .unwrap();
        assert!(approx(norm.x, 0.0) && approx(norm.y, 1.0));
        assert!(
            engine
                .tile_normalized_sized(&sizes, host_w, host_h, 9, 0.0, 0.0)
                .is_none()
        );
    }

    #[test]
    fn degenerate_sizes_fall_back_to_default_geometry() {
        assert_eq!(sanitize_size((0, 720)), DEFAULT_SURFACE_SIZE);
        assert_eq!(sanitize_size((-1, -1)), DEFAULT_SURFACE_SIZE);
        assert_eq!(sanitize_size((600, 1000)), (600, 1000));
        let engine = LayoutEngine::default();
        assert_eq!(
            engine.fitted_tiles(&[(0, 0)], 1296, 736),
            engine.fitted_tiles(&[DEFAULT_SURFACE_SIZE], 1296, 736)
        );
        let (x, y) = normalized_to_surface((0, 0), NormalizedPoint::new(1.0, 1.0));
        assert!(x < 1280.0 && y < 720.0);
    }
}
