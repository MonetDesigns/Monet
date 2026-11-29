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
    pub x: u32,
    pub y: u32,
    pub side: u32,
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
        TileRect { x, y, width: self.side.min(target_width.saturating_sub(x)), height: self.side.min(target_height.saturating_sub(y)) }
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TilePlan {
    pub width: u32,
    pub height: u32,
    pub side: u32,
    pub bleed: u32,
    pub cols: u32,
    pub rows: u32,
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
                tiles: vec![TileKey {
                    revision,
                    page,
                    scope,
                    x: 0,
                    y: 0,
                    side: width.max(height).max(1),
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
                        tiles.push(TileKey {
                            revision,
                            page,
                            scope,
                            x: col * c.side,
                            y: row * c.side,
                            side: c.side,
                            scale: scale.to_bits(),
                            quality,
                            materials,
                        });
                    }
                }
                Ok(Self { width, height, side: c.side, bleed: c.bleed, cols, rows, tiles })
            }
        }
    }

    pub fn is_whole_frame(&self) -> bool {
        self.cols == 1 && self.rows == 1
    }
}
