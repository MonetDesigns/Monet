//! Adapts the GPU scene renderer to `figcraft-pipeline`'s backend-neutral contract.
//!
//! P2 deliberately does not fall back inside the backend: a frame the GPU scene cannot express
//! returns [`figcraft_pipeline::RenderError::Unsupported`] and the caller chooses the CPU. This keeps
//! "GPU almost right" from silently becoming the default.

use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use figcraft_pipeline::{
    ImageData, RenderBackend, RenderError as PipelineError, RenderOutput, RenderRequest, RenderScope, RenderStats, TileImage, TileKey, TilePlan, TilePolicy,
};

use crate::doc_scene::Materials;
use crate::scene::Viewport;
use crate::tile_cache::TileCache;

/// The canvas creates a backend per frame (`GpuBackend::shared`), so the tile cache has to outlive
/// one backend. Tests/export use `Owned` and do not touch this global.
#[cfg(feature = "wgpu")]
static SHARED_TILE_CACHE: OnceLock<Mutex<TileCache>> = OnceLock::new();

#[cfg(feature = "wgpu")]
fn shared_tile_cache() -> &'static Mutex<TileCache> {
    SHARED_TILE_CACHE.get_or_init(|| Mutex::new(TileCache::new(32)))
}

/// Where the backend's device lives. `Owned` is the test/export path (one adapter per backend);
/// `Shared` is the UI path, so the canvas frame uses the same process-wide renderer as the rest of
/// the app instead of creating a second adapter on every frame.
#[cfg(feature = "wgpu")]
enum RendererSlot {
    Owned(crate::render::Renderer),
    Shared(&'static Mutex<crate::render::Renderer>),
}

/// The wgpu backend used by the canvas and export once the caller selects GPU.
#[cfg(feature = "wgpu")]
pub struct GpuBackend {
    renderer: RendererSlot,
    cache: Option<&'static Mutex<TileCache>>,
}

#[cfg(feature = "wgpu")]
impl GpuBackend {
    /// `None` when this machine has no usable adapter. The caller then keeps the CPU path.
    pub fn new() -> Option<Self> {
        crate::render::Renderer::new().map(|renderer| Self { renderer: RendererSlot::Owned(renderer), cache: None })
    }

    /// A backend over the process-wide renderer. The UI's canvas uses this so it does not create a
    /// second device; it is cheap enough to construct per frame (it only borrows the global lock).
    pub fn shared() -> Option<Self> {
        crate::render::global().map(|renderer| Self { renderer: RendererSlot::Shared(renderer), cache: Some(shared_tile_cache()) })
    }

    fn draw(&mut self, scene: &crate::scene::Scene) -> Result<Vec<u8>, crate::render::RenderError> {
        match &mut self.renderer {
            RendererSlot::Owned(renderer) => renderer.render(scene),
            RendererSlot::Shared(renderer) => {
                let mut renderer = renderer.lock().map_err(|_| crate::render::RenderError::Device("the global GPU renderer lock is poisoned".into()))?;
                renderer.render(scene)
            }
        }
    }

    fn draw_batch(&mut self, scenes: &[&crate::scene::Scene]) -> Result<Vec<Vec<u8>>, crate::render::RenderError> {
        match &mut self.renderer {
            RendererSlot::Owned(renderer) => renderer.render_batch(scenes),
            RendererSlot::Shared(renderer) => {
                let mut renderer = renderer.lock().map_err(|_| crate::render::RenderError::Device("the global GPU renderer lock is poisoned".into()))?;
                renderer.render_batch(scenes)
            }
        }
    }

    fn viewport(request: &RenderRequest) -> Viewport {
        Viewport { origin: request.view.origin, scale: request.view.scale, width: request.view.width, height: request.view.height }
    }

    fn scene_at(request: &RenderRequest, viewport: Viewport, materials: &Materials) -> Result<crate::scene::Scene, PipelineError> {
        match &request.scope {
            RenderScope::Page(_) | RenderScope::Region(_) => {
                let mut scene = crate::doc_scene::build_with(&request.document, request.page, &viewport, materials);
                // `RenderRequest::background` is the frame's own backdrop, not the page colour.
                // The canvas keeps the page colour in the view layer (checker + colour + content),
                // so its request is transparent and the GPU must not bake the page colour in.
                scene.clear = request.background.map(crate::scene::Rgba::from_color).unwrap_or(crate::scene::Rgba::TRANSPARENT);
                Ok(scene)
            }
            RenderScope::Node(id) => Ok(crate::doc_scene::build_subtree_with(&request.document, *id, &viewport, materials)),
            RenderScope::Selection(_) => {
                Err(PipelineError::Unsupported("the GPU backend does not yet compose a multi-node selection in one frame".into()))
            }
        }
    }

    fn scene(request: &RenderRequest, materials: &Materials) -> Result<crate::scene::Scene, PipelineError> {
        Self::scene_at(request, Self::viewport(request), materials)
    }

    fn map_error(error: crate::render::RenderError) -> PipelineError {
        match error {
            crate::render::RenderError::Unsupported(items) => {
                let features: Vec<String> = items.iter().map(|item| format!("{}: {}", item.feature, item.detail)).collect();
                PipelineError::Unsupported(features.join(", "))
            }
            crate::render::RenderError::Size(message) => PipelineError::Backend(message),
            crate::render::RenderError::Device(message) => PipelineError::Backend(message),
            crate::render::RenderError::Cancelled => PipelineError::Backend("GPU render was cancelled".into()),
        }
    }

    /// The real entry: one `RenderRequest` plus the front end's loaded material sources. `render`
    /// is the same call with an empty material set, kept for the backend-neutral trait.
    pub fn render_with_materials(&mut self, request: &RenderRequest, materials: &Materials) -> Result<RenderOutput, PipelineError> {
        request.validate()?;
        let revision = if request.revision == 0 { request.document.revision() } else { request.revision };
        // The document-anchored grid is what lets the shared cache reuse a tile after a pan. The
        // owned backend (tests / export) keeps the target grid: an anchored boundary can land at an
        // arbitrary target pixel, and a frame-reading effect (glass) can differ by one LSB there.
        let plan = if self.cache.is_some() {
            TilePlan::new_anchored(
                request.view.width,
                request.view.height,
                request.tiles,
                revision,
                request.page,
                scope_tag(&request.scope),
                request.view.scale,
                request.view.origin,
                u8::from(request.quality == figcraft_pipeline::Quality::Exact),
                material_tag(request.materials),
            )?
        } else {
            TilePlan::new(
                request.view.width,
                request.view.height,
                request.tiles,
                revision,
                request.page,
                scope_tag(&request.scope),
                request.view.scale,
                u8::from(request.quality == figcraft_pipeline::Quality::Exact),
                material_tag(request.materials),
            )?
        };
        if let TilePolicy::Tiled(_) = request.tiles {
            return self.render_tiles(request, plan, materials);
        }

        let build_started = Instant::now();
        let scene = Self::scene(request, materials)?;
        let build = build_started.elapsed();
        if !scene.is_supported() {
            let features: Vec<String> = scene.unsupported_features().iter().map(|item| format!("{}: {}", item.feature, item.detail)).collect();
            return Err(PipelineError::Unsupported(features.join(", ")));
        }
        let render_started = Instant::now();
        let pixels = self.draw(&scene).map_err(Self::map_error)?;
        let render = render_started.elapsed();
        let image = ImageData::premultiplied_rgba8(scene.width, scene.height, pixels)?;
        let stats = RenderStats { build, render, tiles_total: 1, tiles_drawn: 1, submits: 1, ..RenderStats::default() };
        Ok(RenderOutput::whole(image, stats))
    }
}

#[cfg(feature = "wgpu")]
impl RenderBackend for GpuBackend {
    fn render(&mut self, request: &RenderRequest) -> Result<RenderOutput, PipelineError> {
        self.render_with_materials(request, &Materials::default())
    }
}

#[cfg(feature = "wgpu")]
impl GpuBackend {
    /// R3.1/R3.2's first executor: the plan decides the grid, the document is built **once** for the
    /// frame, and each tile crops that scene (shifted so its top-left is the origin) before it is
    /// rendered and cropped back into the full image. Building per tile multiplied the document walk,
    /// the node identities and the scene's unsupported list by the tile count; cropping keeps one
    /// build per request, which is the architecture's rule.
    ///
    /// The tiles are correct at canvas quality; exact effects whose reach exceeds the configured
    /// bleed still need R3's tile-local target stack.
    fn render_tiles(&mut self, request: &RenderRequest, plan: TilePlan, materials: &Materials) -> Result<RenderOutput, PipelineError> {
        let full_started = Instant::now();
        let full = Self::scene(request, materials)?;
        let full_build = full_started.elapsed();
        if !full.is_supported() {
            let features: Vec<String> = full.unsupported_features().iter().map(|item| format!("{}: {}", item.feature, item.detail)).collect();
            return Err(PipelineError::Unsupported(features.join(", ")));
        }
        // Shadows and layer blurs build their own silhouettes, so they tile; the effects that read
        // the frame's pixels are allowed exactly as far as the overlap reaches.
        if let Some(reason) = full.tile_unsafe_reason(plan.bleed) {
            return Err(PipelineError::Unsupported(format!("tiled-effect: {reason}")));
        }
        let mut stats = RenderStats { build: full_build, tiles_total: plan.tiles.len() as u32, ..RenderStats::default() };
        // An isolated layer blur blurs a content crop; a crop only as wide as the configured bleed
        // would fade to transparent inside the blur's own reach at a tile edge. Give every crop the
        // extra margin its strongest content material needs.
        let content_reach = full.material_content_reach().ceil() as u32;
        let bleed = plan.bleed.saturating_add(content_reach);
        // A target-grid plan (`new_anchored` fell back because the viewport origin is not whole
        // device pixels) keys tiles by their target cell, not by document position. Reusing such a
        // tile after the viewport moves would paint another page area at the same cell, which is
        // exactly the duplicated/ghosted content seen at fractional zooms. Only document-anchored
        // plans may use the cache.
        let cache = if plan.anchored { self.cache } else { None };
        let mut cached: Vec<Option<Vec<u8>>> = Vec::with_capacity(plan.tiles.len());
        for key in &plan.tiles {
            let hit = cache.and_then(|cache| cache.lock().ok().and_then(|mut cache| cache.get(key, bleed, &request.document)));
            cached.push(hit);
        }
        stats.tiles_cached = cached.iter().filter(|hit| hit.is_some()).count() as u32;
        let mut image = vec![0u8; (plan.width as usize) * (plan.height as usize) * 4];
        let mut tiles = Vec::with_capacity(plan.tiles.len());

        // Every miss is a crop of the one scene. The crops are encoded together and submitted once:
        // a submit per tile paid a fence wait per tile and made the queue the unit of cost.
        let mut crops = Vec::with_capacity(plan.tiles.len() - stats.tiles_cached as usize);
        for (index, key) in plan.tiles.iter().enumerate() {
            if cached[index].is_some() {
                continue;
            }
            let rect = key.rect(plan.width, plan.height);
            if rect.width == 0 || rect.height == 0 {
                continue;
            }
            let ex0 = rect.x.saturating_sub(bleed);
            let ey0 = rect.y.saturating_sub(bleed);
            let ex1 = (rect.x + rect.width + bleed).min(plan.width);
            let ey1 = (rect.y + rect.height + bleed).min(plan.height);
            let (ew, eh) = (ex1 - ex0, ey1 - ey0);
            let mut scene = full.cropped(ex0, ey0, ew, eh);
            // `cropped` records where the tile sits in the frame; the tile's own bleed says how far
            // a frame-reading effect may reach past its edge.
            scene.tile_bleed = bleed;
            crops.push((*key, rect, ex0, ey0, ew, eh, scene));
        }
        for (_, _, _, _, _, _, scene) in &crops {
            if !scene.is_supported() {
                let features: Vec<String> = scene.unsupported_features().iter().map(|item| format!("{}: {}", item.feature, item.detail)).collect();
                return Err(PipelineError::Unsupported(features.join(", ")));
            }
        }
        let render_started = Instant::now();
        let scenes: Vec<&crate::scene::Scene> = crops.iter().map(|crop| &crop.6).collect();
        let rendered = if scenes.is_empty() { Vec::new() } else { self.draw_batch(&scenes).map_err(Self::map_error)? };
        stats.render = render_started.elapsed();
        stats.submits = u32::from(!scenes.is_empty());
        stats.tiles_drawn = crops.len() as u32;

        let mut rendered = rendered.into_iter();
        for (index, key) in plan.tiles.iter().enumerate() {
            let rect = key.rect(plan.width, plan.height);
            let tile_data = if let Some(data) = cached[index].take() {
                data
            } else {
                let pixels = rendered.next().ok_or_else(|| PipelineError::Backend("a tile render result is missing".into()))?;
                let (_, _, ex0, ey0, ew, _eh, _) = *crops.iter().find(|crop| crop.0 == *key).ok_or_else(|| PipelineError::Backend("a tile crop is missing".into()))?;
                let crop_x = (rect.x - ex0) as usize;
                let crop_y = (rect.y - ey0) as usize;
                let mut tile_data = vec![0u8; (rect.width as usize) * (rect.height as usize) * 4];
                for row in 0..rect.height as usize {
                    let src = ((crop_y + row) * ew as usize + crop_x) * 4;
                    let dst = row * rect.width as usize * 4;
                    tile_data[dst..dst + rect.width as usize * 4].copy_from_slice(&pixels[src..src + rect.width as usize * 4]);
                }
                if let Some(cache) = cache {
                    if let Ok(mut cache) = cache.lock() {
                        cache.insert(key, bleed, &request.document, tile_data.clone());
                    }
                }
                tile_data
            };
            let tile_image = ImageData::premultiplied_rgba8(rect.width, rect.height, tile_data)?;
            for row in 0..rect.height as usize {
                let src = row * rect.width as usize * 4;
                let dst = ((rect.y as usize + row) * plan.width as usize + rect.x as usize) * 4;
                image[dst..dst + rect.width as usize * 4].copy_from_slice(&tile_image.data[src..src + rect.width as usize * 4]);
            }
            tiles.push(TileImage { key: *key, image: tile_image });
        }
        let image = ImageData::premultiplied_rgba8(plan.width, plan.height, image)?;
        Ok(RenderOutput {
            image,
            tiles,
            stats,
            warnings: if plan.bleed == 0 { vec!["tiles have no bleed; effects that read outside a tile may seam".into()] } else { Vec::new() },
        })
    }
}

#[cfg(feature = "wgpu")]
fn scope_tag(scope: &RenderScope) -> u64 {
    match scope {
        RenderScope::Page(id) => id.0,
        RenderScope::Node(id) => id.0 ^ 0x9E37_79B9_7F4A_7C15,
        RenderScope::Selection(ids) => ids.iter().fold(0xC2B2_AE3D_27D4_EB4F, |h, id| h.rotate_left(7) ^ id.0),
        RenderScope::Region(rect) => {
            rect.x0.to_bits() ^ rect.y0.to_bits().rotate_left(13) ^ rect.x1.to_bits().rotate_left(29) ^ rect.y1.to_bits().rotate_left(47)
        }
    }
}

#[cfg(feature = "wgpu")]
fn material_tag(policy: figcraft_pipeline::MaterialPolicy) -> u8 {
    match policy {
        figcraft_pipeline::MaterialPolicy::Auto => 1,
        figcraft_pipeline::MaterialPolicy::Direct => 2,
        figcraft_pipeline::MaterialPolicy::Isolated => 3,
        figcraft_pipeline::MaterialPolicy::Disabled => 0,
    }
}
