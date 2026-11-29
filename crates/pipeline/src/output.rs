//! What a backend returns: pixels, tile provenance and timing.

use std::time::Duration;

use crate::error::RenderError;
use crate::tile::TileKey;

/// Pixel layout of an [`ImageData`] buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Four bytes per pixel, red first.
    Rgba8,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        4
    }
}

/// A finished image. `premultiplied` describes the byte values, not the colour space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageData {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub premultiplied: bool,
    pub data: Vec<u8>,
}

impl ImageData {
    pub fn new(width: u32, height: u32, format: PixelFormat, premultiplied: bool, data: Vec<u8>) -> Result<Self, RenderError> {
        let expected = (u64::from(width) * u64::from(height) * format.bytes_per_pixel() as u64) as usize;
        if width == 0 || height == 0 || data.len() != expected {
            return Err(RenderError::Backend(format!("image buffer has {} bytes, expected {expected}", data.len())));
        }
        Ok(Self { width, height, format, premultiplied, data })
    }

    /// Four-byte RGBA, already premultiplied (the CPU renderer's native layout).
    pub fn premultiplied_rgba8(width: u32, height: u32, data: Vec<u8>) -> Result<Self, RenderError> {
        Self::new(width, height, PixelFormat::Rgba8, true, data)
    }
}

/// One tile produced by the tiled executor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileImage {
    pub key: TileKey,
    pub image: ImageData,
}

/// Where the frame's time went. A backend fills only the fields it can measure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    /// `Document → Scene` / command-list construction.
    pub build: Duration,
    /// GPU or CPU raster work, excluding readback.
    pub render: Duration,
    /// Device→host copy, if any.
    pub readback: Duration,
    pub tiles_total: u32,
    pub tiles_drawn: u32,
    pub tiles_cached: u32,
    /// Encoder submissions. The target is 1 for a canvas frame.
    pub submits: u32,
    pub readback_bytes: u64,
    /// Material passes that actually ran (not requested).
    pub material_passes: u32,
    /// Layers that had to be isolated because their composite was not associative.
    pub isolated_layers: u32,
}

impl RenderStats {
    pub fn add(&mut self, other: &Self) {
        self.build += other.build;
        self.render += other.render;
        self.readback += other.readback;
        self.tiles_total += other.tiles_total;
        self.tiles_drawn += other.tiles_drawn;
        self.tiles_cached += other.tiles_cached;
        self.submits += other.submits;
        self.readback_bytes += other.readback_bytes;
        self.material_passes += other.material_passes;
        self.isolated_layers += other.isolated_layers;
    }
}

/// A complete frame. `tiles` is empty for a whole-frame backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderOutput {
    pub image: ImageData,
    pub tiles: Vec<TileImage>,
    pub stats: RenderStats,
    /// Non-fatal issues: a shader that fell back, a cache that could not be used, etc.
    pub warnings: Vec<String>,
}

impl RenderOutput {
    pub fn whole(image: ImageData, stats: RenderStats) -> Self {
        Self { image, tiles: Vec::new(), stats, warnings: Vec::new() }
    }
}
