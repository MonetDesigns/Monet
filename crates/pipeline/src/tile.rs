//! Tile geometry and cache identity. The executor lives in the backend; this is only the plan.

use figcraft_doc::NodeId;

use crate::error::RenderError;

/// How a request is split.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TilePolicy {
    /// One image. Canvas currently uses this until the tile executor lands.
    #[default]
    Whole,
    Tiled(TileConfig),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileConfig {
    /// Tile edge in device pixels. Must be at least 64.
    pub side: u32,
    /// Extra pixels on each edge for filters/materials that read outside the tile.
    pub bleed: u32,
    /// Hard cap, so a bad zoom cannot allocate thousands of tiles.
    pub max_tiles: u32,
}

impl Default for TileConfig {
    fn default() -> Self {
        Self { side: 512, bleed: 32, max_tiles: 4096 }
    }
}

impl TilePolicy {
    pub fn config(self) -> Option<TileConfig> {
        match self {
            Self::Whole => None,
            Self::Tiled(c) => Some(c),
        }
    }

    pub fn validate(self, width: u32, height: u32) -> Result<(), RenderError> {
        let Some(c) = self.config() else {
            return Ok(());
        };
        if c.side < 64 || c.bleed > c.side {
            return Err(RenderError::Backend(format!("invalid tile config: side={} bleed={}", c.side, c.bleed)));
        }
        let cols = width.div_ceil(c.side);
        let rows = height.div_ceil(c.side);
        let wanted = cols.saturating_mul(rows);
        if wanted > c.max_tiles {
            return Err(RenderError::TooManyTiles { wanted, limit: c.max_tiles });
        }
        Ok(())
    }
}

/// Identity of one tile in a cache. Includes everything that changes its pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub revision: u64,
    pub page: NodeId,
    /// A hash of the request scope (page/node/selection/region).
    pub scope: u64,
    /// Visible target-origin in device pixels.
    pub x: u32,
    pub y: u32,
    /// The tile edge before clipping at the target's right/bottom edge.
    pub side: u32,
    /// Visible size after clipping at the target's right/bottom edge.
    pub clip_w: u32,
    pub clip_h: u32,
    /// Document-space tile coordinate. This is the cache identity: it does not move when the
    /// viewport pans, unlike `x`/`y`, which are only where the tile lands this frame.
    pub doc_x: i32,
    pub doc_y: i32,
    /// `f64::to_bits` of the device-pixels-per-document-unit scale.
    pub scale: u64,
    pub quality: u8,
    pub materials: u8,
}

impl TileKey {
    /// The tile's rectangle in the full target, clipped at the right/bottom edge.
    pub fn rect(&self, target_width: u32, target_height: u32) -> TileRect {
        let x = self.x.min(target_width);
        let y = self.y.min(target_height);
        TileRect { x, y, width: self.clip_w.min(target_width.saturating_sub(x)), height: self.clip_h.min(target_height.saturating_sub(y)) }
    }

    /// Whether this tile is a complete `side × side` tile, i.e. safe to cache as a whole. Partial
    /// tiles at the viewport edge are rendered each frame; caching them would only store a crop
    /// whose content changes with the edge position.
    pub fn is_full(&self) -> bool {
        self.clip_w == self.side && self.clip_h == self.side
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The deterministic tile grid for one request. The backend may render these in any order.
#[derive(Clone, Debug, PartialEq)]
pub struct TilePlan {
    pub width: u32,
    pub height: u32,
    pub side: u32,
    pub bleed: u32,
    pub cols: u32,
    pub rows: u32,
    /// Document-space origin of the viewport this plan was built for. `new_anchored` uses it to
    /// turn a stable document tile coordinate into this frame's target rectangle.
    pub origin: (f64, f64),
    /// True when `tiles[*].doc_x/doc_y` are document-space tile indices rather than target cells.
    pub anchored: bool,
    pub tiles: Vec<TileKey>,
}

impl TilePlan {
    /// Build a plan from a request's target and cache identity.
    pub fn new(
        width: u32,
        height: u32,
        policy: TilePolicy,
        revision: u64,
        page: NodeId,
        scope: u64,
        scale: f64,
        quality: u8,
        materials: u8,
    ) -> Result<Self, RenderError> {
        policy.validate(width, height)?;
        match policy {
            TilePolicy::Whole => Ok(Self {
                width,
                height,
                side: width.max(height).max(1),
                bleed: 0,
                cols: 1,
                rows: 1,
                origin: (0.0, 0.0),
                anchored: false,
                tiles: vec![TileKey {
                    revision,
                    page,
                    scope,
                    x: 0,
                    y: 0,
                    side: width.max(height).max(1),
                    clip_w: width,
                    clip_h: height,
                    doc_x: 0,
                    doc_y: 0,
                    scale: scale.to_bits(),
                    quality,
                    materials,
                }],
            }),
            TilePolicy::Tiled(c) => {
                let cols = width.div_ceil(c.side);
                let rows = height.div_ceil(c.side);
                let mut tiles = Vec::with_capacity((cols * rows) as usize);
                for row in 0..rows {
                    for col in 0..cols {
                        let x = col * c.side;
                        let y = row * c.side;
                        tiles.push(TileKey {
                            revision,
                            page,
                            scope,
                            x,
                            y,
                            side: c.side,
                            clip_w: c.side.min(width.saturating_sub(x)),
                            clip_h: c.side.min(height.saturating_sub(y)),
                            doc_x: col as i32,
                            doc_y: row as i32,
                            scale: scale.to_bits(),
                            quality,
                            materials,
                        });
                    }
                }
                Ok(Self { width, height, side: c.side, bleed: c.bleed, cols, rows, origin: (0.0, 0.0), anchored: false, tiles })
            }
        }
    }

    /// Build a **document-anchored** tile plan. Tile coordinates are `floor(document / tile_doc)`,
    /// so panning the viewport does not change them; only the target `x`/`y` where the tile lands
    /// changes. That is what makes a tile reusable across a pan.
    pub fn new_anchored(
        width: u32,
        height: u32,
        policy: TilePolicy,
        revision: u64,
        page: NodeId,
        scope: u64,
        scale: f64,
        origin: (f64, f64),
        quality: u8,
        materials: u8,
    ) -> Result<Self, RenderError> {
        let Some(c) = policy.config() else {
            let mut plan = Self::new(width, height, policy, revision, page, scope, scale, quality, materials)?;
            plan.origin = origin;
            return Ok(plan);
        };
        policy.validate(width, height)?;
        let s = scale.max(1e-9);
        let tile_doc = f64::from(c.side) / s;
        // A document-anchored grid only lands on integer device pixels when the viewport origin is
        // an integer number of device pixels. Otherwise a tile boundary falls between pixels and an
        // integer crop cannot reproduce the whole-frame subpixel phase; fall back to the target grid
        // (correct, just not reusable across a pan).
        let device_origin = (origin.0 * s, origin.1 * s);
        if (device_origin.0 - device_origin.0.round()).abs() > 1e-6 || (device_origin.1 - device_origin.1.round()).abs() > 1e-6 {
            return Self::new(width, height, policy, revision, page, scope, scale, quality, materials);
        }
        let page_rect = [origin.0, origin.1, origin.0 + f64::from(width) / s, origin.1 + f64::from(height) / s];
        if !page_rect.iter().all(|v| v.is_finite()) {
            return Self::new(width, height, policy, revision, page, scope, scale, quality, materials);
        }
        let x0 = (page_rect[0] / tile_doc).floor();
        let y0 = (page_rect[1] / tile_doc).floor();
        let x1 = (page_rect[2] / tile_doc).ceil() - 1.0;
        let y1 = (page_rect[3] / tile_doc).ceil() - 1.0;
        if x0 < f64::from(i32::MIN) || x1 > f64::from(i32::MAX) || y0 < f64::from(i32::MIN) || y1 > f64::from(i32::MAX) {
            return Self::new(width, height, policy, revision, page, scope, scale, quality, materials);
        }
        let (x0, y0, x1, y1) = (x0 as i32, y0 as i32, x1 as i32, y1 as i32);
        let cols = (i64::from(x1) - i64::from(x0) + 1).max(1) as u32;
        let rows = (i64::from(y1) - i64::from(y0) + 1).max(1) as u32;
        if u64::from(cols) * u64::from(rows) > u64::from(c.max_tiles) {
            return Err(RenderError::TooManyTiles { wanted: cols.saturating_mul(rows), limit: c.max_tiles });
        }
        let mut tiles = Vec::with_capacity((cols * rows) as usize);
        for y in y0..=y1 {
            for x in x0..=x1 {
                let tx = ((f64::from(x) * tile_doc - origin.0) * s).round();
                let ty = ((f64::from(y) * tile_doc - origin.1) * s).round();
                // The right/bottom edge is the *next* tile boundary, rounded the same way, so
                // adjacent tiles always meet: rounding each tile independently leaves a one-pixel
                // gap when a boundary falls mid-pixel.
                let tr = ((f64::from(x + 1) * tile_doc - origin.0) * s).round();
                let tb = ((f64::from(y + 1) * tile_doc - origin.1) * s).round();
                if !tx.is_finite() || !ty.is_finite() || !tr.is_finite() || !tb.is_finite() {
                    continue;
                }
                let vx = tx.max(0.0) as u32;
                let vy = ty.max(0.0) as u32;
                let right = tr.min(f64::from(width)).max(0.0) as u32;
                let bottom = tb.min(f64::from(height)).max(0.0) as u32;
                if right <= vx || bottom <= vy {
                    continue;
                }
                tiles.push(TileKey {
                    revision,
                    page,
                    scope,
                    x: vx,
                    y: vy,
                    side: c.side,
                    clip_w: right - vx,
                    clip_h: bottom - vy,
                    doc_x: x,
                    doc_y: y,
                    scale: scale.to_bits(),
                    quality,
                    materials,
                });
            }
        }
        if tiles.is_empty() {
            return Self::new(width, height, policy, revision, page, scope, scale, quality, materials);
        }
        Ok(Self { width, height, side: c.side, bleed: c.bleed, cols, rows, origin, anchored: true, tiles })
    }

    pub fn is_whole_frame(&self) -> bool {
        self.cols == 1 && self.rows == 1
    }
}
