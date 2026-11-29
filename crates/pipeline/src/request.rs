//! What the caller asks for, independent of how it is drawn.

use std::sync::Arc;

use figcraft_color::Color;
use figcraft_doc::{Document, NodeId};
use figcraft_geom::Rect;

use crate::error::RenderError;
use crate::tile::TilePolicy;

/// The largest single dimension a backend may allocate. Larger exports are split by the caller.
pub const MAX_DIMENSION: u32 = 16_384;
/// The largest pixel count a backend may allocate in one request.
pub const MAX_PIXELS: u64 = 64 * 1024 * 1024;

/// Why a frame is being drawn. It decides exactness and the effect reach, not the backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderMode {
    /// The interactive canvas. Effects may be clipped to the viewport plus a margin.
    Canvas,
    /// An exact export. Effects use their full document-space reach.
    Export,
    /// A thumbnail / hover preview. Exact, but small and usually material-free.
    Preview,
    /// A layer thumbnail. Exact and clipped to the layer bounds.
    Thumbnail,
    /// A pixel-comparison render used by tests and parity probes.
    Diff,
}

impl RenderMode {
    pub const fn is_canvas(self) -> bool {
        matches!(self, Self::Canvas)
    }

    pub const fn is_exact(self) -> bool {
        !matches!(self, Self::Canvas)
    }

    pub const fn uses_export_reach(self) -> bool {
        matches!(self, Self::Export | Self::Thumbnail | Self::Diff)
    }
}

/// Preview vs exact. Kept separate from [`RenderMode`] so tests can force an exact canvas frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    Preview,
    Exact,
}

impl Quality {
    pub const fn is_preview(self) -> bool {
        matches!(self, Self::Preview)
    }
}

/// What part of the page is being drawn.
#[derive(Clone, Debug, PartialEq)]
pub enum RenderScope {
    /// The whole page, cropped by [`RenderRequest::view`].
    Page(NodeId),
    /// One layer and its subtree, fitted by the constructor.
    Node(NodeId),
    /// A set of layers and their subtrees.
    Selection(Vec<NodeId>),
    /// A document-space rectangle, cropped by [`RenderRequest::view`].
    Region(Rect),
}

/// A document-space view and its device-pixel target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewSpec {
    /// Page coordinate shown at the top-left pixel.
    pub origin: (f64, f64),
    /// Device pixels per page unit.
    pub scale: f64,
    pub width: u32,
    pub height: u32,
}

impl ViewSpec {
    pub fn new(origin: (f64, f64), scale: f64, width: u32, height: u32) -> Self {
        Self { origin, scale, width, height }
    }

    pub fn validate(&self) -> Result<(), RenderError> {
        let finite_origin = self.origin.0.is_finite() && self.origin.1.is_finite();
        if self.width == 0 || self.height == 0 || !self.scale.is_finite() || self.scale <= 0.0 || !finite_origin {
            return Err(RenderError::InvalidView);
        }
        let pixels = u64::from(self.width) * u64::from(self.height);
        if self.width > MAX_DIMENSION || self.height > MAX_DIMENSION || pixels > MAX_PIXELS {
            return Err(RenderError::TooLarge { width: self.width, height: self.height });
        }
        Ok(())
    }

    /// The page-space rectangle this view covers.
    pub fn page_rect(&self) -> Rect {
        let s = self.scale.max(1e-9);
        Rect::new(self.origin.0, self.origin.1, self.origin.0 + f64::from(self.width) / s, self.origin.1 + f64::from(self.height) / s)
    }
}

/// Whether the material channel is allowed to produce the layer's pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaterialPolicy {
    /// Let the backend choose. The GPU backend may use the universal shader channel.
    #[default]
    Auto,
    /// Prefer a direct composite (opaque, normal, no effects, not a layer stage).
    Direct,
    /// Force an isolated layer even when a direct composite would be equivalent.
    Isolated,
    /// Do not run a material pass; the layer's normal paint is used.
    Disabled,
}

/// Editor chrome is never part of the content image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChromePolicy {
    /// Content only: canvas, export, preview and thumbnails.
    #[default]
    None,
    /// The caller will draw grid, selection and handles itself (the UI Painter path).
    Editor,
}

/// A complete, backend-neutral description of one frame.
#[derive(Clone, Debug)]
pub struct RenderRequest {
    pub document: Arc<Document>,
    pub page: NodeId,
    pub scope: RenderScope,
    pub view: ViewSpec,
    pub mode: RenderMode,
    pub quality: Quality,
    pub tiles: TilePolicy,
    pub materials: MaterialPolicy,
    pub chrome: ChromePolicy,
    /// `None` keeps the page transparent.
    pub background: Option<Color>,
    /// Layers the caller draws itself (the editor's dragged layers).
    pub skip: Vec<NodeId>,
    /// A caller-maintained document revision, used by tile/plan caches. `0` when unavailable.
    pub revision: u64,
}

impl RenderRequest {
    pub fn canvas(document: Arc<Document>, page: NodeId, view: ViewSpec) -> Self {
        Self {
            document,
            page,
            scope: RenderScope::Page(page),
            view,
            mode: RenderMode::Canvas,
            quality: Quality::Preview,
            tiles: TilePolicy::Whole,
            materials: MaterialPolicy::Auto,
            chrome: ChromePolicy::Editor,
            background: None,
            skip: Vec::new(),
            revision: 0,
        }
    }

    pub fn export_page(document: Arc<Document>, page: NodeId, scale: f64) -> Result<Self, RenderError> {
        let bounds = document.page_content_bounds(page).ok_or(RenderError::EmptyScope)?;
        Self::export_region(document, page, bounds, scale, 0.0)
    }

    pub fn export_node(document: Arc<Document>, node: NodeId, scale: f64, padding: f64) -> Result<Self, RenderError> {
        let bounds = document.world_bounds(node).ok_or(RenderError::EmptyScope)?;
        let page = document.page_of(node).ok_or(RenderError::EmptyScope)?;
        let mut request = Self::export_region(document, page, bounds, scale, padding)?;
        request.scope = RenderScope::Node(node);
        Ok(request)
    }

    pub fn export_region(document: Arc<Document>, page: NodeId, bounds: Rect, scale: f64, padding: f64) -> Result<Self, RenderError> {
        if !bounds.width().is_finite() || !bounds.height().is_finite() || bounds.width() <= 0.0 || bounds.height() <= 0.0 {
            return Err(RenderError::EmptyScope);
        }
        let view = fitted_view(bounds, scale, padding);
        let mut req = Self::canvas(document, page, view);
        req.mode = RenderMode::Export;
        req.quality = Quality::Exact;
        req.scope = RenderScope::Region(bounds);
        req.chrome = ChromePolicy::None;
        req.validate()?;
        Ok(req)
    }

    pub fn preview_node(document: Arc<Document>, node: NodeId, max_dimension: u32) -> Result<Self, RenderError> {
        let bounds = document.world_bounds(node).ok_or(RenderError::EmptyScope)?;
        let page = document.page_of(node).ok_or(RenderError::EmptyScope)?;
        let scale = fit_scale(bounds, f64::from(max_dimension), 0.0);
        let view = fitted_view(bounds, scale, 0.0);
        let mut req = Self::canvas(document, page, view);
        req.mode = RenderMode::Preview;
        req.quality = Quality::Exact;
        req.scope = RenderScope::Node(node);
        req.chrome = ChromePolicy::None;
        req.materials = MaterialPolicy::Disabled;
        req.validate()?;
        Ok(req)
    }

    /// The `only` list a CPU renderer needs to restrict the page walk to this scope.
    pub fn only_layers(&self) -> Vec<NodeId> {
        match &self.scope {
            RenderScope::Page(_) | RenderScope::Region(_) => Vec::new(),
            RenderScope::Node(id) => vec![*id],
            RenderScope::Selection(ids) => ids.clone(),
        }
    }

    /// A stable key for a whole-frame cache. Backends may use it for their own surfaces.
    pub fn key(&self) -> RenderKey {
        RenderKey {
            revision: self.revision,
            page: self.page,
            scope: scope_key(&self.scope),
            origin: (self.view.origin.0.to_bits(), self.view.origin.1.to_bits()),
            scale: self.view.scale.to_bits(),
            width: self.view.width,
            height: self.view.height,
            mode: self.mode as u8,
            quality: self.quality as u8,
            materials: self.materials as u8,
            chrome: self.chrome as u8,
        }
    }
}

/// A hashable whole-frame identity. It deliberately does not contain the document itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RenderKey {
    pub revision: u64,
    pub page: NodeId,
    pub scope: u64,
    pub origin: (u64, u64),
    pub scale: u64,
    pub width: u32,
    pub height: u32,
    pub mode: u8,
    pub quality: u8,
    pub materials: u8,
    pub chrome: u8,
}

fn scope_key(scope: &RenderScope) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    match scope {
        RenderScope::Page(id) => (0u8, id.0).hash(&mut h),
        RenderScope::Node(id) => (1u8, id.0).hash(&mut h),
        RenderScope::Selection(ids) => {
            2u8.hash(&mut h);
            ids.hash(&mut h);
        }
        RenderScope::Region(r) => {
            3u8.hash(&mut h);
            (r.x0.to_bits(), r.y0.to_bits(), r.x1.to_bits(), r.y1.to_bits()).hash(&mut h);
        }
    }
    h.finish()
}

fn fit_scale(bounds: Rect, max_dimension: f64, padding: f64) -> f64 {
    let w = (bounds.width() + padding * 2.0).max(1.0);
    let h = (bounds.height() + padding * 2.0).max(1.0);
    (max_dimension / w.max(h)).min(1.0)
}

fn fitted_view(bounds: Rect, scale: f64, padding: f64) -> ViewSpec {
    let s = scale.max(1e-9);
    let width = ((bounds.width() + padding * 2.0) * s).ceil().max(1.0) as u32;
    let height = ((bounds.height() + padding * 2.0) * s).ceil().max(1.0) as u32;
    ViewSpec { origin: (bounds.x0 - padding, bounds.y0 - padding), scale: s, width: width.min(MAX_DIMENSION), height: height.min(MAX_DIMENSION) }
}
