//! The wgpu side: adapter and device, two pipelines (instanced SDF shapes, tessellated meshes),
//! one multisampled offscreen target, readback.
//!
//! The renderer knows nothing about documents (see [`crate::scene`]); it draws a [`Scene`] into a
//! 4× multisampled `Rgba8Unorm` target, resolves it to a single-sample texture with **premultiplied**
//! blending (`One` / `OneMinusSrcAlpha`), then reads the pixels back row by row (every row padded to
//! wgpu's 256-byte copy alignment).
//!
//! Why multisampled: tessellated paths have no analytic coverage to compute in the shader, so the
//! samples are the coverage. The SDF shapes keep their own `fwidth` coverage; their quads are drawn a
//! few pixels larger than the shape so rasterization never clips the antialiased edge (otherwise a
//! pixel at the box's border would get coverage × samples instead of coverage).
//!
//! A scene that lists an unsupported feature is refused here, not drawn "best effort": the caller
//! (canvas or export) then renders the same frame with `figcraft-render` on the CPU.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use bytemuck::{Pod, Zeroable};
use figcraft_color::BlendMode;
use figcraft_doc::{Document, NodeId};
use figcraft_geom::Affine;

use crate::doc_scene;
use crate::scene::{BlurGradient, Clip, GlassNode, Item, MaterialNode, MaterialProgram, MeshNode, Paint, Rgba, Scene, ShapeKind, ShapeNode, Unsupported, Viewport};

/// Samples per pixel the target uses. Tessellated geometry gets its coverage from these.
const SAMPLES: u32 = 4;

/// Offscreen layer memory cap for one frame. Group, mask, shadow and progressive buffers are
/// full-frame MSAA/resolve/ping-pong textures; twenty 4K shadow cards would otherwise ask the
/// device for several GiB before the first draw. Past this total the frame falls back to the CPU.
const MAX_OFFSCREEN_BYTES: u64 = 512 * 1024 * 1024;

/// A tent radius widens the fragment loop (`2r + 1` taps per axis), so this cap keeps a stray radius
/// from turning into tens of billions of texture reads. Larger blurs stay on the CPU.
const MAX_BLUR_SIGMA: f32 = 128.0;

/// Renderer shader names. The `.wgsl` files in `src/shaders/` are the single source of truth;
/// there is no embedded copy anymore, so an edit to a file shows up without rebuilding the crate.
/// Packaging stages exactly this list next to the executable.
pub const RENDERER_SHADERS: [&str; 16] = [
    "shape.wgsl",
    "mesh.wgsl",
    "blur.wgsl",
    "blur_compute.wgsl",
    "rect_blur.wgsl",
    "shadow.wgsl",
    "inner.wgsl",
    "backdrop.wgsl",
    "glass.wgsl",
    "noise.wgsl",
    "texture.wgsl",
    "progressive.wgsl",
    "composite.wgsl",
    "mask.wgsl",
    "blend.wgsl",
    "resample.wgsl",
];

/// Where to look for renderer `.wgsl` files, in order: `$MONET_SHADER_DIR`, the working
/// directory's `assets/shaders` (the documented folder), the packaged app's
/// `Contents/Resources/assets/shaders`, the folder next to the executable (and its repository
/// ancestor), then the crate's own `src/shaders` for a development checkout.
fn shader_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = std::env::var_os("MONET_SHADER_DIR") {
        let p = std::path::PathBuf::from(dir);
        if !p.as_os_str().is_empty() {
            dirs.push(p);
        }
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    dirs.push(cwd.join("assets").join("shaders"));
    if let Ok(exe) = std::env::current_exe() {
        // The packaged macOS app keeps the shaders under Contents/Resources, two levels above
        // Contents/MacOS where the executable sits.
        if let Some(resources) = exe.parent().and_then(|macos| macos.parent()) {
            dirs.push(resources.join("Resources").join("assets").join("shaders"));
            dirs.push(resources.join("assets").join("shaders"));
        }
        if let Some(parent) = exe.parent() {
            dirs.push(parent.join("assets").join("shaders"));
            dirs.push(parent.join("../../../assets/shaders"));
        }
    }
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    dirs.push(manifest.join("src").join("shaders"));
    dirs.push(manifest.join("../../assets/shaders"));
    dirs
}

/// Read one renderer shader from disk. `None` when no existing candidate holds the file; the
/// caller treats that like an unusable adapter and renders the frame on the CPU instead.
fn wgsl(name: &str) -> Option<String> {
    let mut tried: Vec<std::path::PathBuf> = Vec::new();
    for dir in shader_dirs() {
        if !dir.is_dir() {
            continue;
        }
        let p = dir.join(name);
        if let Ok(text) = std::fs::read_to_string(&p) {
            return Some(text);
        }
        tried.push(p);
    }
    eprintln!("[gpu] shader {name} not found in: {}", tried.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("; "));
    None
}

/// How many of a shadow's blur passes to record (one per axis). A diagnostic only:
/// `MONET_SHADOW_BLUR_PASSES=0` renders the unblurred silhouette, which is wrong to look at but
/// isolates the blur's GPU time from the silhouette and composite passes around it.
fn shadow_blur_passes() -> usize {
    std::env::var("MONET_SHADOW_BLUR_PASSES").ok().and_then(|v| v.parse().ok()).unwrap_or(2).min(2)
}

/// Why a frame did not render on the GPU.
#[derive(Clone, Debug, PartialEq)]
pub enum RenderError {
    /// The frame uses features this milestone cannot draw; the CPU must take it.
    Unsupported(Vec<Unsupported>),
    /// The frame has no drawable size.
    Size(String),
    /// The device was lost or a submission failed.
    Device(String),
    /// The caller asked to stop, checked between tiles.
    Cancelled,
}

/// How many tiles of a tiled export have finished.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExportProgress {
    pub done: u32,
    pub total: u32,
}

/// A tiled export's stop button and progress bar.
///
/// The token is sampled between tiles, before the next build and render; a tile already on the
/// GPU finishes first. Cancelling drops the renderer's frame-sized textures before returning.
#[derive(Default)]
pub struct ExportControl<'a> {
    pub cancel: Option<&'a AtomicBool>,
    pub progress: Option<&'a mut dyn FnMut(ExportProgress)>,
}

impl ExportControl<'_> {
    fn is_cancelled(&self) -> bool {
        self.cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(items) => {
                let features: Vec<&str> = items.iter().map(|u| u.feature).collect();
                write!(f, "GPU cannot draw this frame: {}", features.join(", "))
            }
            Self::Size(s) | Self::Device(s) => f.write_str(s),
            Self::Cancelled => f.write_str("the export was cancelled"),
        }
    }
}

impl std::error::Error for RenderError {}

/// The SDF instance as the shader sees it. Every member is 16-byte aligned, no padding.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct GpuInstance {
    m: [f32; 4],
    off: [f32; 4],
    size: [f32; 4],
    radii: [f32; 4],
    params: [f32; 4],
    p0: [f32; 4],
    p1: [f32; 4],
    clip: [f32; 4],
    clip_radii: [f32; 4],
    stop_pos: [f32; 8],
    stop_col: [[f32; 4]; 6],
}

impl GpuInstance {
    fn of(node: &ShapeNode) -> Self {
        let (shape_kind, radii, params) = match node.shape {
            ShapeKind::RoundedRect { radii } => (0.0, radii, [0.0; 4]),
            ShapeKind::Ellipse => (1.0, [0.0; 4], [0.0; 4]),
            ShapeKind::Polygon { count } => (2.0, [0.0; 4], [count as f32, 0.0, 0.0, 0.0]),
            ShapeKind::Star { count, inner_ratio } => (3.0, [0.0; 4], [count as f32, inner_ratio, 0.0, 0.0]),
        };
        let mut stop_pos = [0.0f32; 8];
        let mut stop_col = [[0.0f32; 4]; 6];
        let mut p0 = [0.0f32; 4];
        let mut p1 = [0.0f32; 4];
        let (paint_kind, stop_count) = match &node.paint {
            Paint::Solid(c) => {
                stop_col[0] = c.premultiplied();
                (0.0, 1.0)
            }
            Paint::Gradient { kind, from, to, width, stops } => {
                let kind_code = match kind {
                    crate::scene::GradientKind::Linear => 1.0,
                    crate::scene::GradientKind::Radial => 2.0,
                    crate::scene::GradientKind::Angular => 3.0,
                    crate::scene::GradientKind::Diamond => 4.0,
                };
                for (i, s) in stops.iter().enumerate().take(6) {
                    stop_pos[i] = s.at;
                    stop_col[i] = s.color.premultiplied();
                }
                p0 = [from[0], from[1], to[0], to[1]];
                p1 = [width[0], width[1], 0.0, 0.0];
                (kind_code, stops.len().min(6) as f32)
            }
        };
        Self {
            m: [node.mat[0], node.mat[1], node.mat[2], node.mat[3]],
            off: [node.mat[4], node.mat[5], node.opacity, shape_kind],
            size: [node.size[0], node.size[1], paint_kind, stop_count],
            radii,
            params,
            p0,
            p1,
            clip: node.clip.0,
            clip_radii: node.clip.1,
            stop_pos,
            stop_col,
        }
    }
}

/// A tessellated vertex: device pixels, node-local pixels for a gradient, the paint record index,
/// device-pixel clip and its corner radii.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct GpuMeshVertex {
    pos: [f32; 2],
    local: [f32; 2],
    paint: u32,
    clip: [f32; 4],
    clip_radii: [f32; 4],
}

/// The paint a mesh evaluates: the same layout as an SDF instance's paint fields, but with no
/// matrix or shape parameters. One record per mesh draw; the fragment shader indexes it per vertex.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct GpuMeshPaint {
    size: [f32; 4],
    p0: [f32; 4],
    p1: [f32; 4],
    stop_pos: [f32; 8],
    stop_col: [[f32; 4]; 6],
}

impl GpuMeshPaint {
    fn zeroed() -> Self {
        Self { size: [0.0; 4], p0: [0.0; 4], p1: [0.0; 4], stop_pos: [0.0; 8], stop_col: [[0.0; 4]; 6] }
    }

    fn from_mesh(mesh: &MeshNode) -> Self {
        let opacity = mesh.opacity.clamp(0.0, 1.0);
        let mut out = Self::zeroed();
        let mut stop_col = [[0.0; 4]; 6];
        let (kind, stop_count) = match mesh.paint.as_ref() {
            None => {
                let c = mesh.color.premultiplied();
                stop_col[0] = [c[0] * opacity, c[1] * opacity, c[2] * opacity, c[3] * opacity];
                (0.0, 1.0)
            }
            Some(Paint::Solid(c)) => {
                let p = c.premultiplied();
                stop_col[0] = [p[0] * opacity, p[1] * opacity, p[2] * opacity, p[3] * opacity];
                (0.0, 1.0)
            }
            Some(Paint::Gradient { kind, from, to, width, stops }) => {
                let kind_code = match kind {
                    crate::scene::GradientKind::Linear => 1.0,
                    crate::scene::GradientKind::Radial => 2.0,
                    crate::scene::GradientKind::Angular => 3.0,
                    crate::scene::GradientKind::Diamond => 4.0,
                };
                for (i, s) in stops.iter().enumerate().take(6) {
                    out.stop_pos[i] = s.at;
                    let p = s.color.premultiplied();
                    stop_col[i] = [p[0] * opacity, p[1] * opacity, p[2] * opacity, p[3] * opacity];
                }
                out.p0 = [from[0], from[1], to[0], to[1]];
                out.p1 = [width[0], width[1], 0.0, 0.0];
                (kind_code, stops.len().min(6) as f32)
            }
        };
        out.size = [mesh.size[0], mesh.size[1], kind, stop_count];
        out.stop_col = stop_col;
        out
    }
}

/// What one draw in the pass does, in painter's order.
enum Cmd {
    /// Instances `first .. first + count` of the instance buffer.
    Shapes { first: u32, count: u32 },
    /// Indices `first .. first + count` of the shared index buffer.
    Mesh { first: u32, count: u32 },
    /// Blurred drop shadow `n` (index into the frame's shadow plans).
    Shadow(usize),
    /// A blurred backdrop: instance `first` of the instance buffer, blurred with `sigma` device pixels,
    /// drawn in the box's place before the node's own content.
    Backdrop { first: u32, sigma: f32 },
    /// Glass pane `n` (index into the frame's glass plans), drawn after the frame is copied and blurred.
    Glass(usize),
    /// Mono grain over instance `n` of the frame's noise plans.
    Noise(usize),
    /// Rough-edge texture over instance `n` of the frame's texture plans.
    Texture(usize),
    /// Progressive layer blur `n` (index into the frame's progressive plans).
    Progressive(usize),
    /// A group layer `n` (index into the frame's group plans).
    Group(usize),
    /// A mask run `n` (index into the frame's mask plans): content sampled through mask coverage.
    Mask(usize),
    /// External material `n` (index into the frame's material items).
    Material(usize),
    /// External material `n` reading the isolated content layer `content` (a group plan).
    MaterialContent { material: usize, content: usize },
}

/// One shadow to draw: its silhouette (one instance), the blur radius in device pixels, the tint and
/// whether it is an inner shadow (masked by the shape's own coverage) or a drop shadow. The
/// silhouette is rendered into an offscreen target, blurred by one tent pass per axis (across, then
/// down, exactly as `figcraft_render::fx::blur`), then drawn as a textured quad.
struct ShadowPlan {
    first: u32,
    count: u32,
    /// The same shape at zero offset, for an inner shadow's mask or a drop shadow that hides
    /// behind its caster (empty otherwise).
    cover_first: u32,
    cover_count: u32,
    /// Blur sigma in the shadow target's pixels (the device sigma divided by `scale`).
    sigma: f32,
    color: Rgba,
    /// Layer blurs may repaint a two-stop radial gradient; shadows are a flat tint.
    gradient: Option<BlurGradient>,
    /// The silhouette already carries the layer's own gradient colours (a blurred gradient), so the
    /// fragment returns the sampled premultiplied colour instead of tinting a white mask.
    caster_color: bool,
    clip: Clip,
    inner: bool,
    /// The cover texture masks the tint: keep it (inner) or subtract it (drop, `show_behind` false).
    cover: bool,
    /// Device-space destination of the blurred texture: x, y, width, height.
    bounds: [f32; 4],
    /// The shadow textures' pixel size for `bounds`.
    target: [u32; 2],
    /// Device pixels per shadow-target pixel; >1 for a blur too wide for a full-resolution pass.
    scale: f32,
}

/// The device-space bounding box of one shadow instance (its local box, the linear transform and
/// the translation in `off`).
fn instance_box(inst: &GpuInstance) -> [f32; 4] {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (x, y) in [(0.0, 0.0), (inst.size[0], 0.0), (0.0, inst.size[1]), (inst.size[0], inst.size[1])] {
        let px = inst.m[0] * x + inst.m[2] * y + inst.off[0];
        let py = inst.m[1] * x + inst.m[3] * y + inst.off[1];
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    [min_x, min_y, max_x, max_y]
}

/// Remap one instance from frame device pixels into a shadow target whose origin is `origin` and
/// whose pixels are `scale` device pixels wide.
fn remap_shadow_instance(inst: &mut GpuInstance, origin: [f32; 2], scale: f32) {
    let inv = 1.0 / scale;
    for k in 0..4 {
        inst.m[k] *= inv;
    }
    inst.off[0] = (inst.off[0] - origin[0]) * inv;
    inst.off[1] = (inst.off[1] - origin[1]) * inv;
    if inst.clip[2] >= 0.0 {
        inst.clip[0] = (inst.clip[0] - origin[0]) * inv;
        inst.clip[1] = (inst.clip[1] - origin[1]) * inv;
        inst.clip[2] *= inv;
        inst.clip[3] *= inv;
        for r in &mut inst.clip_radii {
            *r *= inv;
        }
    }
}

/// Give every shadow a bounded target. The old full-frame five-texture target made ten shadows
/// cost hundreds of MiB even when each caster was a small card. A kernel wider than the frame is
/// rendered at a coarser target scale (sigma stays at most `MAX_BLUR_SIGMA` target pixels), which is
/// the GPU equivalent of the CPU's low-resolution frost: the blur is smooth, the memory is bounded.
fn prepare_shadow_plans(plans: &mut [ShadowPlan], instances: &mut [GpuInstance], cover: &mut [GpuInstance], window: [i32; 2], whole: [u32; 2]) {
    for plan in plans.iter_mut() {
        let mut box_ = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
        for inst in &instances[plan.first as usize..(plan.first + plan.count) as usize] {
            let b = instance_box(inst);
            box_[0] = box_[0].min(b[0]);
            box_[1] = box_[1].min(b[1]);
            box_[2] = box_[2].max(b[2]);
            box_[3] = box_[3].max(b[3]);
        }
        if plan.cover_count > 0 {
            for inst in &cover[plan.cover_first as usize..(plan.cover_first + plan.cover_count) as usize] {
                let b = instance_box(inst);
                box_[0] = box_[0].min(b[0]);
                box_[1] = box_[1].min(b[1]);
                box_[2] = box_[2].max(b[2]);
                box_[3] = box_[3].max(b[3]);
            }
        }
        if !box_[0].is_finite() {
            box_ = [0.0, 0.0, 1.0, 1.0];
        }
        // The tent reads its radius outward: `2 sigma` in frame pixels, at any target scale.
        let reach = 2.0 * plan.sigma.max(0.0) + 1.0;
        // The support may run past the *tile* — a shadow crossing a tile edge has to be built from
        // the shape, not from the tile's pixels — but never past the *frame*: that is where the
        // whole-frame render stops too, and a tile that reached further would draw a better shadow
        // than the frame it is a piece of, which is exactly the seam this is meant to remove.
        let (lo_x, lo_y) = (-(window[0] as f32), -(window[1] as f32));
        let (hi_x, hi_y) = (whole[0] as f32 - window[0] as f32, whole[1] as f32 - window[1] as f32);
        let mut x0 = (box_[0] - reach).floor().max(lo_x);
        let mut y0 = (box_[1] - reach).floor().max(lo_y);
        let mut x1 = (box_[2] + reach).ceil().min(hi_x);
        let mut y1 = (box_[3] + reach).ceil().min(hi_y);
        if !plan.clip.is_none() {
            let c = plan.clip.0;
            x0 = x0.max(c[0].floor());
            y0 = y0.max(c[1].floor());
            x1 = x1.min((c[0] + c[2]).ceil());
            y1 = y1.min((c[1] + c[3]).ceil());
        }
        if !(x1 > x0 && y1 > y0) {
            x0 = 0.0;
            y0 = 0.0;
            x1 = 1.0;
            y1 = 1.0;
        }
        let (bw, bh) = (x1 - x0, y1 - y0);
        let sigma = plan.sigma.max(0.0);
        let mut scale = if sigma > MAX_BLUR_SIGMA { (sigma / MAX_BLUR_SIGMA).ceil() } else { 1.0 };
        // A shadow is low-frequency by construction, so its offscreen chain does not need full
        // resolution: half scale is a quarter of the pixels for both the caster pass and the blur,
        // and the composite's bilinear tap puts it back. The tent is sharper than the box chain it
        // replaced, and at sigma 10 the half-scale tap costs up to five levels on a gradient
        // shadow's faint tail, over the parity contract — so half scale starts at sigma 16 (radius
        // 32) and the target stays bounded to 2048 pixels on either axis.
        if sigma >= 16.0 && scale < 2.0 {
            scale = 2.0;
        }
        // A normal shadow is bounded to its caster; at extreme zoom a caster can itself cover the
        // frame. Keep the target at most 2048 pixels on either axis.
        scale = scale.max((bw / 2048.0).ceil()).max((bh / 2048.0).ceil()).max(1.0);
        // Put the target's origin on its own texel grid. At half scale a target that starts at an
        // odd device pixel samples halfway between the whole frame's texels, which moves a shadow's
        // edge by a pixel (and up to 30 levels at a cover cut) just because it was rendered in a
        // tile. Snapping costs at most one texel of margin.
        let (sx, sy) = ((x0 / scale).floor() * scale, (y0 / scale).floor() * scale);
        if sx != x0 || sy != y0 {
            x0 = sx;
            y0 = sy;
        }
        let (bw, bh) = (x1 - x0, y1 - y0);
        let tw = ((bw / scale).ceil() as u32).max(1);
        let th = ((bh / scale).ceil() as u32).max(1);
        let origin = [x0, y0];
        for inst in &mut instances[plan.first as usize..(plan.first + plan.count) as usize] {
            remap_shadow_instance(inst, origin, scale);
        }
        if plan.cover_count > 0 {
            for inst in &mut cover[plan.cover_first as usize..(plan.cover_first + plan.cover_count) as usize] {
                remap_shadow_instance(inst, origin, scale);
            }
        }
        plan.bounds = [x0, y0, bw, bh];
        plan.target = [tw, th];
        plan.scale = scale;
        plan.sigma = sigma / scale;
        if std::env::var_os("MONET_SHADOW_DEBUG").is_some() {
            eprintln!(
                "SHADOW sigma={sigma:.2} scale={scale:.2} bounds=({x0:.0},{y0:.0},{bw:.0},{bh:.0}) target={tw}x{th} inner={} cover={}",
                plan.inner, plan.cover
            );
        }
    }
}

///
/// The textures and bind groups one shadow needs for a frame.
///
/// The raw textures and buffers are kept alongside the views and bind groups that reference them so
/// each frame's resources live and die together (a bind group keeps its view alive, but saying so
/// explicitly is clearer than relying on it).
#[allow(dead_code)]
struct ShadowResources {
    globals_bind: wgpu::BindGroup,
    silhouette_msaa: wgpu::Texture,
    silhouette_msaa_view: wgpu::TextureView,
    silhouette: wgpu::Texture,
    silhouette_view: wgpu::TextureView,
    ping: wgpu::Texture,
    ping_view: wgpu::TextureView,
    pong: wgpu::Texture,
    pong_view: wgpu::TextureView,
    /// The shape at zero offset, sampled as an inner shadow's mask.
    cover_msaa: Option<wgpu::Texture>,
    cover_msaa_view: Option<wgpu::TextureView>,
    cover_view: Option<wgpu::TextureView>,
    cover: Option<wgpu::Texture>,
    /// Two passes: inputs are silhouette → ping, outputs ping → pong.
    blur_binds: Vec<wgpu::BindGroup>,
    /// The same two passes for the compute prefix-sum blur. A small radius is cheaper in the
    /// fragment loop (no dispatch, no shared-memory scan), so the frame picks per shadow.
    blur_compute_binds: Vec<wgpu::BindGroup>,
    /// Kept alive for the bind groups' uniform buffers.
    blur_params: Vec<wgpu::Buffer>,
    /// The final blurred texture + tint + clip (drop shadow).
    draw_bind: wgpu::BindGroup,
    /// The blurred texture + shape mask + tint + clip (inner shadow).
    inner_bind: Option<wgpu::BindGroup>,
    tint: wgpu::Buffer,
}

/// One mono grain layer: the instance that masks it, the CPU's cell hash seed and size, the share of
/// cells drawn, and the grain colour/alpha over the fill.
struct NoisePlan {
    first: u32,
    seed: u32,
    density: f32,
    fill_alpha: f32,
    mode: u32,
    opacity: f32,
    cell: [f32; 2],
    color: Rgba,
    secondary: Rgba,
}

/// Uniforms for [`NoisePlan`]; 64 bytes, every vec4/vec2 at its natural alignment.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct NoiseParams {
    seed: u32,
    density: f32,
    fill_alpha: f32,
    mode: u32,
    cell: [f32; 2],
    opacity: f32,
    _pad1: f32,
    color: [f32; 4],
    secondary: [f32; 4],
}

/// One progressive layer blur: the box's instance, the CPU's level radii and the ramp endpoints.
struct ProgressivePlan {
    first: u32,
    levels: Vec<f32>,
    s0: f32,
    s1: f32,
    start: [f32; 2],
    end: [f32; 2],
    color: Rgba,
}

/// Uniforms for [`ProgressivePlan`]: 80 bytes, levels as two `vec4`s.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct ProgressiveParams {
    start: [f32; 2],
    end: [f32; 2],
    s0: f32,
    s1: f32,
    level_count: u32,
    /// Device pixels per chain texel; 1 when the levels are the size of the frame.
    divisor: f32,
    levels: [[f32; 4]; 2],
    color: [f32; 4],
}

/// A progressive blur's offscreen chain: one silhouette, one shared ping, and one eight-layer
/// texture holding each level's final blur. The two tent passes per level write into the shared ping
/// on even passes and into that level's layer on odd passes.
#[allow(dead_code)]
struct ProgressiveResources {
    silhouette_msaa: wgpu::Texture,
    silhouette_msaa_view: wgpu::TextureView,
    silhouette: wgpu::Texture,
    silhouette_view: wgpu::TextureView,
    /// The halvings that seed the chain when a level is wider than the scan; empty at divisor 1.
    seeds: Vec<SeedPass>,
    ping: wgpu::Texture,
    ping_view: wgpu::TextureView,
    levels: wgpu::Texture,
    level_views: Vec<wgpu::TextureView>,
    blur_binds: Vec<Vec<wgpu::BindGroup>>,
    blur_params: Vec<wgpu::Buffer>,
    bind: wgpu::BindGroup,
    params: wgpu::Buffer,
}

/// One rough-edge texture layer: the instance that masks it, the CPU's cell hash seed, the scatter
/// radius in device pixels, the shape clip flag, and the fill whose pixels are scattered.
struct TexturePlan {
    first: u32,
    seed: u32,
    radius: f32,
    clip_to_shape: bool,
    cell: [f32; 2],
    fill: Rgba,
}

/// Uniforms for [`TexturePlan`]; same 48-byte layout as [`NoiseParams`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct TextureParams {
    seed: u32,
    radius: f32,
    clip_to_shape: u32,
    _pad0: u32,
    cell: [f32; 2],
    _pad1: [f32; 2],
    color: [f32; 4],
}

/// One offscreen group: its own draw list (which may contain nested groups, already prepared) and
/// the alpha applied when its resolved layer is composited into the parent.
struct GroupPlan {
    cmds: Vec<Cmd>,
    opacity: f32,
    blend: BlendMode,
    bounds: [f32; 4],
}

impl GroupPlan {
    /// Only flat draw batches can use a group-bounds target today. Effects, backdrop, masks and
    /// nested groups still need the frame coordinate space until R3's tile executor moves every
    /// pass to tile-local coordinates.
    fn can_use_bounds(&self) -> bool {
        !self.cmds.is_empty() && !needs_blend(self.blend) && self.cmds.iter().all(|cmd| matches!(cmd, Cmd::Shapes { .. } | Cmd::Mesh { .. }))
    }
}

/// Snap a group's content bounds to whole target pixels and clamp it to the frame. `None` means
/// the caller must keep the full-frame target (empty group, or bounds too large for the device).
fn group_target_rect(bounds: [f32; 4], frame: (u32, u32), max_side: u32) -> Option<([f32; 4], u32, u32)> {
    if !bounds.iter().all(|v| v.is_finite()) || bounds[2] <= 0.0 || bounds[3] <= 0.0 {
        return None;
    }
    let x0 = bounds[0].max(0.0).floor();
    let y0 = bounds[1].max(0.0).floor();
    let x1 = (bounds[0] + bounds[2]).min(frame.0 as f32).ceil();
    let y1 = (bounds[1] + bounds[3]).min(frame.1 as f32).ceil();
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let width = (x1 - x0) as u32;
    let height = (y1 - y0) as u32;
    if width == 0 || height == 0 || width > max_side || height > max_side {
        return None;
    }
    Some(([x0, y0, width as f32, height as f32], width, height))
}

/// One mask run: the content layer's commands, the mask layer's commands, and how the mask's
/// pixels become coverage.
struct MaskPlan {
    content: Vec<Cmd>,
    mask: Vec<Cmd>,
    kind: crate::scene::MaskKind,
    aa: crate::scene::MaskAa,
}

/// Everything the frame needs while walking the item tree: GPU instances, mesh geometry, effect
/// plans and the command streams for the frame and each nested group.
#[derive(Default)]
struct CommandList {
    instances: Vec<GpuInstance>,
    shadow_instances: Vec<GpuInstance>,
    cover_instances: Vec<GpuInstance>,
    shadow_plans: Vec<ShadowPlan>,
    noise_plans: Vec<NoisePlan>,
    texture_plans: Vec<TexturePlan>,
    progressive_plans: Vec<ProgressivePlan>,
    verts: Vec<GpuMeshVertex>,
    indices: Vec<u32>,
    mesh_paints: Vec<GpuMeshPaint>,
    groups: Vec<GroupPlan>,
    masks: Vec<MaskPlan>,
    glasses: Vec<GlassNode>,
    materials: Vec<MaterialNode>,
}

impl CommandList {
    fn build(&mut self, items: &[Item]) -> Vec<Cmd> {
        let mut cmds: Vec<Cmd> = Vec::new();
        // A nested build (a group layer or a mask layer) starts after every instance its parent
        // already queued. Starting at 0 would replay the parent's shapes inside the layer.
        let mut batch = self.instances.len();
        for item in items {
            match item {
                Item::Material(material) => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                        batch = self.instances.len();
                    }
                    cmds.push(Cmd::Material(self.materials.len()));
                    self.materials.push(material.clone());
                }
                Item::MaterialContent { material, content } => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                    }
                    let index = self.groups.len();
                    self.groups.push(GroupPlan {
                        cmds: Vec::new(),
                        opacity: 1.0,
                        blend: BlendMode::Normal,
                        bounds: content.bounds,
                    });
                    let inner = self.build(&content.items);
                    self.groups[index].cmds = inner;
                    let material_index = self.materials.len();
                    self.materials.push(material.clone());
                    // The content's instances belong to the isolated layer only; the parent must
                    // not batch them again into its own shape run.
                    batch = self.instances.len();
                    cmds.push(Cmd::MaterialContent { material: material_index, content: index });
                }
                Item::Shape(shape) => self.instances.push(GpuInstance::of(shape)),
                Item::Mesh(mesh) => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                        batch = self.instances.len();
                    }
                    let paint_index = self.mesh_paints.len() as u32;
                    self.mesh_paints.push(GpuMeshPaint::from_mesh(mesh));
                    let base = self.verts.len() as u32;
                    let local = mesh.local_verts.as_deref();
                    self.verts.extend(mesh.verts.iter().enumerate().map(|(i, p)| GpuMeshVertex {
                        pos: *p,
                        local: local.and_then(|v| v.get(i)).copied().unwrap_or([0.0, 0.0]),
                        paint: paint_index,
                        clip: mesh.clip.0,
                        clip_radii: mesh.clip.1,
                    }));
                    let first = self.indices.len() as u32;
                    self.indices.extend(mesh.indices.iter().map(|i| i + base));
                    cmds.push(Cmd::Mesh { first, count: mesh.indices.len() as u32 });
                }
                Item::Shadow(shadow) => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                        batch = self.instances.len();
                    }
                    // The silhouette is the child's own outline, before any ancestor clip crops
                    // the composited layer. The clip stays on the final draw only.
                    let caster = ShapeNode {
                        mat: shadow.mat,
                        size: shadow.size,
                        shape: shadow.shape,
                        paint: Paint::Solid(Rgba::new(1.0, 1.0, 1.0, 1.0)),
                        clip: Clip::NONE,
                        opacity: 1.0,
                    };
                    let mut offset_caster = caster.clone();
                    offset_caster.mat[4] += shadow.offset[0];
                    offset_caster.mat[5] += shadow.offset[1];
                    let first = self.shadow_instances.len() as u32;
                    self.shadow_instances.push(GpuInstance::of(&offset_caster));
                    let (cover_first, cover_count) = if shadow.cover {
                        let first = self.cover_instances.len() as u32;
                        self.cover_instances.push(GpuInstance::of(&caster));
                        (first, 1)
                    } else {
                        (0, 0)
                    };
                    cmds.push(Cmd::Shadow(self.shadow_plans.len()));
                    self.shadow_plans.push(ShadowPlan {
                        first,
                        count: 1,
                        cover_first,
                        cover_count,
                        sigma: shadow.sigma,
                        color: shadow.color,
                        gradient: None,
                        caster_color: false,
                        clip: shadow.clip,
                        inner: shadow.inner,
                        cover: shadow.cover,
                        bounds: [0.0; 4],
                        target: [0, 0],
                        scale: 1.0,
                    });
                }
                Item::Blur(blur) => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                        batch = self.instances.len();
                    }
                    let caster = ShapeNode {
                        mat: blur.mat,
                        size: blur.size,
                        shape: blur.shape,
                        paint: if blur.gradient.is_some() { blur.paint.clone() } else { Paint::Solid(Rgba::new(1.0, 1.0, 1.0, 1.0)) },
                        clip: blur.clip,
                        opacity: if blur.gradient.is_some() { blur.opacity } else { 1.0 },
                    };
                    let first = self.shadow_instances.len() as u32;
                    self.shadow_instances.push(GpuInstance::of(&caster));
                    cmds.push(Cmd::Shadow(self.shadow_plans.len()));
                    self.shadow_plans.push(ShadowPlan {
                        first,
                        count: 1,
                        cover_first: 0,
                        cover_count: 0,
                        sigma: blur.sigma,
                        color: blur.color,
                        gradient: blur.gradient,
                        caster_color: blur.gradient.is_some(),
                        clip: blur.clip,
                        inner: false,
                        cover: false,
                        bounds: [0.0; 4],
                        target: [0, 0],
                        scale: 1.0,
                    });
                }
                Item::ProgressiveBlur(blur) => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                        batch = self.instances.len();
                    }
                    let caster = ShapeNode {
                        mat: blur.mat,
                        size: blur.size,
                        shape: blur.shape,
                        paint: Paint::Solid(Rgba::new(1.0, 1.0, 1.0, 1.0)),
                        clip: blur.clip,
                        opacity: 1.0,
                    };
                    let first = self.shadow_instances.len() as u32;
                    self.shadow_instances.push(GpuInstance::of(&caster));
                    cmds.push(Cmd::Progressive(self.progressive_plans.len()));
                    self.progressive_plans.push(ProgressivePlan {
                        first,
                        levels: blur.levels.clone(),
                        s0: blur.s0,
                        s1: blur.s1,
                        start: blur.start,
                        end: blur.end,
                        color: blur.color,
                    });
                }
                Item::Glass(glass) => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                    }
                    batch = self.instances.len();
                    cmds.push(Cmd::Glass(self.glasses.len()));
                    self.glasses.push(glass.clone());
                }
                Item::Backdrop(backdrop) => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                    }
                    let caster = ShapeNode {
                        mat: backdrop.mat,
                        size: backdrop.size,
                        shape: backdrop.shape,
                        paint: Paint::Solid(Rgba::new(1.0, 1.0, 1.0, 1.0)),
                        clip: backdrop.clip,
                        opacity: 1.0,
                    };
                    let first = self.instances.len() as u32;
                    let mut inst = GpuInstance::of(&caster);
                    // A backdrop's sampling pass reads the chain at one texel per `divisor` device
                    // pixels. The box's shape fields (`params` holds a polygon's counts) are unused
                    // for a rounded box, so the chain's step travels there.
                    inst.params = [1.0 / backdrop_divisor(backdrop.sigma) as f32, 0.0, 0.0, 0.0];
                    self.instances.push(inst);
                    batch = self.instances.len();
                    cmds.push(Cmd::Backdrop { first, sigma: backdrop.sigma });
                }
                Item::Noise(noise) => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                    }
                    let caster = ShapeNode {
                        mat: noise.mat,
                        size: noise.size,
                        shape: noise.shape,
                        paint: Paint::Solid(Rgba::new(1.0, 1.0, 1.0, 1.0)),
                        clip: noise.clip,
                        opacity: 1.0,
                    };
                    let first = self.instances.len() as u32;
                    self.instances.push(GpuInstance::of(&caster));
                    batch = self.instances.len();
                    cmds.push(Cmd::Noise(self.noise_plans.len()));
                    self.noise_plans.push(NoisePlan {
                        first,
                        seed: noise.seed,
                        density: noise.density,
                        fill_alpha: noise.fill_alpha,
                        mode: match noise.mode {
                            crate::scene::GrainMode::Mono => 0,
                            crate::scene::GrainMode::Duo => 1,
                            crate::scene::GrainMode::Multi => 2,
                        },
                        opacity: noise.opacity,
                        cell: noise.cell,
                        color: noise.color,
                        secondary: noise.secondary,
                    });
                }
                Item::Texture(texture) => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                    }
                    let caster = ShapeNode {
                        mat: texture.mat,
                        size: texture.size,
                        shape: texture.shape,
                        paint: Paint::Solid(Rgba::new(1.0, 1.0, 1.0, 1.0)),
                        clip: texture.clip,
                        opacity: 1.0,
                    };
                    let first = self.instances.len() as u32;
                    self.instances.push(GpuInstance::of(&caster));
                    batch = self.instances.len();
                    cmds.push(Cmd::Texture(self.texture_plans.len()));
                    self.texture_plans.push(TexturePlan {
                        first,
                        seed: texture.seed,
                        radius: texture.radius,
                        clip_to_shape: texture.clip_to_shape,
                        cell: texture.cell,
                        fill: texture.fill,
                    });
                }
                Item::Mask(mask) => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                    }
                    let index = self.masks.len();
                    self.masks.push(MaskPlan { content: Vec::new(), mask: Vec::new(), kind: mask.kind, aa: mask.aa });
                    let content = self.build(&mask.content);
                    let mask_cmds = self.build(&mask.mask);
                    self.masks[index].content = content;
                    self.masks[index].mask = mask_cmds;
                    batch = self.instances.len();
                    cmds.push(Cmd::Mask(index));
                }
                Item::Group(group) => {
                    if self.instances.len() > batch {
                        cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
                    }
                    let index = self.groups.len();
                    let opacity = group.opacity.clamp(0.0, 1.0);
                    self.groups.push(GroupPlan { cmds: Vec::new(), opacity, blend: group.blend, bounds: group.bounds });
                    let inner = self.build(&group.items);
                    self.groups[index].cmds = inner;
                    // The children's instances belong to the group layer only; the parent must not
                    // batch them again into its own shape run.
                    batch = self.instances.len();
                    cmds.push(Cmd::Group(index));
                }
            }
        }
        if self.instances.len() > batch {
            cmds.push(Cmd::Shapes { first: batch as u32, count: (self.instances.len() - batch) as u32 });
        }
        cmds
    }
}

/// A background blur's chain: the resolved frame (in place of the shadow's silhouette), two ping-pong
/// textures, two tent passes, and the quad that shows the last pass through the box.
///
/// A sigma past the scan's limit blurs a chain of halvings instead: `seeds` average the frame down to
/// `chain`, and the tent runs there at `sigma / divisor`. The sampling passes divide their positions
/// by the chain's step (`scale`) instead of reading a frame-sized copy.
struct BackdropResources {
    _ping: wgpu::Texture,
    ping_view: wgpu::TextureView,
    _pong: wgpu::Texture,
    pong_view: wgpu::TextureView,
    /// Two passes: inputs are frame → ping, outputs ping → pong.
    blur_binds: Vec<wgpu::BindGroup>,
    /// The same two passes for the prefix-sum compute blur; a wide frost takes this path.
    blur_compute_binds: Vec<wgpu::BindGroup>,
    /// Kept alive for the bind groups' uniform buffers.
    _blur_params: Vec<wgpu::Buffer>,
    /// The final blurred texture, sampled at the node's box.
    draw_bind: wgpu::BindGroup,
    /// The size the tent passes run at: the frame's, unless the blur is too wide for it.
    chain: (u32, u32),
    /// How many device pixels one chain texel covers: 1 on the frame-sized path.
    scale: u32,
    /// The sigma the tent actually blurs with: `sigma / divisor`, so every later step reads one
    /// number instead of re-deriving the halvings.
    chain_sigma: f32,
    /// Halvings, in order, each a pass from the previous level (the first from the frame).
    seeds: Vec<SeedPass>,
}

/// One resample pass: the target to draw into and the bind group that reads the level above it.
struct SeedPass {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind: wgpu::BindGroup,
}

/// The frame under a material, with a full mip chain.
///
/// A material's blur is expressed in device pixels (`log2(radius)`), exactly like Figma's backdrop
/// shader, so the shader needs *mip levels*, not a single pre-blurred copy. Level 0 is the frame as
/// it stands; each later level is the 2×2 box average of the one above. The material samples this
/// with `textureSampleLevel`, so a 200 px blur costs one tap, not a 400-tap loop.
struct MaterialMips {
    _texture: wgpu::Texture,
    /// Mip 0 alone: what `sceneTex` reads, so existing materials keep a flat copy.
    flat: wgpu::TextureView,
    /// The whole chain: what `sceneMips` reads.
    all: wgpu::TextureView,
    /// One view per level, used as the render target of its resample pass.
    levels: Vec<wgpu::TextureView>,
    /// One resample bind per level: level 0 reads the frame, level `i` reads `levels[i - 1]`.
    binds: Vec<wgpu::BindGroup>,
}

/// What keeps a material draw's backdrop alive until submit: the blurred copy for materials that
/// do not read mips, or the mip chain for those that do.
enum MaterialKeep {
    Chain(BackdropResources),
    Mips(MaterialMips),
    Content(ContentKeep),
}

/// The temporary textures and parameter buffers behind an isolated layer blur. The bind group keeps
/// its own references, but the Rust-owned textures must outlive the submit too.
struct ContentKeep {
    _textures: Vec<wgpu::Texture>,
    _buffers: Vec<wgpu::Buffer>,
    _view: wgpu::TextureView,
    /// When the blur ran on a halved chain, this keeps the chain (and its params) alive until submit.
    _chain: Option<BackdropResources>,
}

/// How far below frame resolution a blur of `sigma` must run: the smallest power of two that brings
/// the sigma inside the shader's scan. A tent scales exactly with resolution, so a blur of `sigma`
/// on a frame halved `k` times is the same kernel as a blur of `sigma / k` there.
fn backdrop_divisor(sigma: f32) -> u32 {
    let mut divisor = 1;
    while sigma / divisor as f32 > MAX_BLUR_SIGMA && divisor < 4096 {
        divisor *= 2;
    }
    divisor
}

/// The tent radius (device pixels) for a blur of `sigma`: `2 sigma`, clamped to what the compute
/// shader's shared-memory scan holds. One pass per axis, exactly like `fx::tent_blur`.
fn tent_radius(sigma: f32) -> u32 {
    if !(sigma.is_finite() && sigma > 0.0) {
        return 0;
    }
    ((sigma * 2.0).round() as u32).min(MAX_BLUR_SIGMA as u32 * 2)
}

/// Wall-clock marks for one `render` call, printed when `MONET_PROFILE` is set.
///
/// Encoding a frame and executing it are different numbers: the shadow chain encodes in 0.3 ms and
/// then sits for 9 ms in `submit`, which means the GPU is the queue and the box-blur tap loop is the
/// work. Without the split it is tempting to "optimize" the encoder.
struct Profile {
    marks: Vec<(&'static str, std::time::Instant)>,
}

impl Profile {
    fn new() -> Self {
        Self { marks: vec![("start", std::time::Instant::now())] }
    }

    fn mark(&mut self, label: &'static str) {
        if std::env::var_os("MONET_PROFILE").is_some() {
            self.marks.push((label, std::time::Instant::now()));
        }
    }

    fn report(&self) {
        if std::env::var_os("MONET_PROFILE").is_none() {
            return;
        }
        let mut parts = Vec::new();
        for pair in self.marks.windows(2) {
            parts.push(format!("{}={:.2}", pair[0].0, (pair[1].1 - pair[0].1).as_secs_f64() * 1e3));
        }
        if let (Some(first), Some(last)) = (self.marks.first(), self.marks.last()) {
            parts.push(format!("total={:.2}", (last.1 - first.1).as_secs_f64() * 1e3));
        }
        eprintln!("PROFILE {}", parts.join(" "));
    }
}

/// One encoded frame waiting for the batch's single queue submit, plus the buffer its copy lands in.
struct Frame {
    encoder: wgpu::CommandEncoder,
    readback: wgpu::Buffer,
    width: u32,
    height: u32,
    padded: u32,
}

struct Target {
    width: u32,
    height: u32,
    /// The 4× attachment the pass draws into.
    /// Kept alive for the lifetime of `msaa_view` (a view keeps its texture alive, but holding both
    /// makes the intent explicit).
    #[allow(dead_code)]
    msaa: wgpu::Texture,
    msaa_view: wgpu::TextureView,
    /// The resolved single-sample image, the copy source.
    resolve: wgpu::Texture,
    view: wgpu::TextureView,
    /// A snapshot of the resolved frame for blend modes that need what is already under the layer.
    /// Allocated only for frames that contain a non-normal blend.
    under: Option<(wgpu::Texture, wgpu::TextureView)>,
    readback: wgpu::Buffer,
}

impl Target {
    fn under_view(&self) -> Option<&wgpu::TextureView> {
        self.under.as_ref().map(|(_, view)| view)
    }
}

/// An offscreen 4× MSAA layer for a group: the pass draws into `msaa_view`, resolves into
/// `view`, and the composite samples `view`.
struct GroupTarget {
    #[allow(dead_code)]
    msaa: wgpu::Texture,
    msaa_view: wgpu::TextureView,
    #[allow(dead_code)]
    resolve: wgpu::Texture,
    view: wgpu::TextureView,
}

/// A prepared group layer: its texture and one composite bind group (normal or blend).
struct GroupResources {
    _target: GroupTarget,
    /// The source-over composite for a normal layer; `None` for a blend, which uses `blend`.
    bind: Option<wgpu::BindGroup>,
    /// Present for a non-normal blend; the shader reads the frame snapshot under the layer.
    blend: Option<wgpu::BindGroup>,
}

/// A prepared mask run: the two resolved layers and the composite that multiplies content by
/// mask coverage.
struct MaskResources {
    _content: GroupTarget,
    _mask: GroupTarget,
    bind: wgpu::BindGroup,
}

/// Offscreen GPU renderer. One per process (the canvas and the exporter share it through
/// [`global`]), reused across frames.
pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    mesh_pipeline: wgpu::RenderPipeline,
    blur_pipeline: wgpu::RenderPipeline,
    /// Prefix-sum box blur for the shadow chain: O(1) per pixel instead of O(r).
    blur_compute: wgpu::ComputePipeline,
    shadow_pipeline: wgpu::RenderPipeline,
    inner_pipeline: wgpu::RenderPipeline,
    backdrop_pipeline: wgpu::RenderPipeline,
    glass_pipeline: wgpu::RenderPipeline,
    noise_pipeline: wgpu::RenderPipeline,
    texture_pipeline: wgpu::RenderPipeline,
    progressive_pipeline: wgpu::RenderPipeline,
    composite_pipeline: wgpu::RenderPipeline,
    mask_pipeline: wgpu::RenderPipeline,
    blend_pipeline: wgpu::RenderPipeline,
    /// Copies a texture onto a whole single-sample target, filtered: the halvings that bring a blur
    /// too wide for the scan down to a size the scan holds.
    resample_pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    /// Bilinear, clamped: a halving with it averages the 2x2 block under the texel, which is what a
    /// mip step is. `sampler` is nearest on purpose, so the two cannot share.
    linear_sampler: wgpu::Sampler,
    globals: wgpu::Buffer,
    globals_layout: wgpu::BindGroupLayout,
    bind_globals: wgpu::BindGroup,
    instances_layout: wgpu::BindGroupLayout,
    mesh_paints_layout: wgpu::BindGroupLayout,
    blur_layout: wgpu::BindGroupLayout,
    /// Layout for [`Renderer::blur_compute`]: source, storage destination, params.
    blur_compute_layout: wgpu::BindGroupLayout,
    shadow_layout: wgpu::BindGroupLayout,
    inner_layout: wgpu::BindGroupLayout,
    backdrop_layout: wgpu::BindGroupLayout,
    glass_layout: wgpu::BindGroupLayout,
    noise_layout: wgpu::BindGroupLayout,
    texture_layout: wgpu::BindGroupLayout,
    progressive_layout: wgpu::BindGroupLayout,
    composite_layout: wgpu::BindGroupLayout,
    mask_layout: wgpu::BindGroupLayout,
    blend_layout: wgpu::BindGroupLayout,
    resample_layout: wgpu::BindGroupLayout,
    /// Backdrop texture + sampler + the host block for an external material ([`Item::Material`]).
    material_layout: wgpu::BindGroupLayout,
    material_pipeline_layout: wgpu::PipelineLayout,
    /// Compiled material programs by key hash; a document that binds the same file twice compiles
    /// it once.
    material_pipelines: std::collections::HashMap<u64, wgpu::RenderPipeline>,
    instances: Option<(wgpu::Buffer, wgpu::BindGroup, u64)>,
    mesh_verts: Option<(wgpu::Buffer, u64)>,
    mesh_indices: Option<(wgpu::Buffer, u64)>,
    mesh_paints: Option<(wgpu::Buffer, wgpu::BindGroup, u64)>,
    target: Option<Target>,
    adapter: String,
    max_side: u32,
}

/// The mode code `blend.wgsl` switches on. Codes 2 and 9 stay unused so the separable table reads
/// in Figma menu order; the shader defaults to source for anything it does not know.
fn blend_code(mode: BlendMode) -> u32 {
    match mode {
        BlendMode::PassThrough | BlendMode::Normal => 0,
        BlendMode::PlusDarker => 1,
        BlendMode::Darken => 3,
        BlendMode::Multiply => 4,
        BlendMode::PlusLighter => 5,
        BlendMode::ColorBurn => 6,
        BlendMode::Lighten => 7,
        BlendMode::Screen => 8,
        BlendMode::ColorDodge => 10,
        BlendMode::Overlay => 11,
        BlendMode::SoftLight => 12,
        BlendMode::HardLight => 13,
        BlendMode::Difference => 14,
        BlendMode::Exclusion => 15,
        BlendMode::Hue => 16,
        BlendMode::Saturation => 17,
        BlendMode::Color => 18,
        BlendMode::Luminosity => 19,
    }
}

fn needs_blend(mode: BlendMode) -> bool {
    blend_code(mode) != 0
}

fn blend() -> Option<wgpu::BlendState> {
    Some(wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
    })
}

impl Renderer {
    /// Build a device and the pipelines. `None` when the machine has no adapter that meets the limits
    /// (see [`crate::backend`]); the caller falls back to the CPU.
    pub fn new() -> Option<Self> {
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
            apply_limit_buckets: false,
        }))
        .ok()?;
        let info = adapter.get_info();
        let mut limits = wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits());
        limits.max_storage_buffers_per_shader_stage = adapter.limits().max_storage_buffers_per_shader_stage.min(8);
        limits.max_storage_buffer_binding_size = adapter.limits().max_storage_buffer_binding_size;

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("figcraft-gpu"),
            required_features: wgpu::Features::empty(),
            required_limits: limits,
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
        }))
        .ok()?;

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-shape"),
            source: wgpu::ShaderSource::Wgsl(wgsl("shape.wgsl")?.into()),
        });
        let mesh_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-mesh"),
            source: wgpu::ShaderSource::Wgsl(wgsl("mesh.wgsl")?.into()),
        });
        let blur_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-blur"),
            source: wgpu::ShaderSource::Wgsl(wgsl("blur.wgsl")?.into()),
        });
        let shadow_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-shadow"),
            source: wgpu::ShaderSource::Wgsl(wgsl("shadow.wgsl")?.into()),
        });
        let inner_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-inner-shadow"),
            source: wgpu::ShaderSource::Wgsl(wgsl("inner.wgsl")?.into()),
        });
        let backdrop_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-backdrop"),
            source: wgpu::ShaderSource::Wgsl(wgsl("backdrop.wgsl")?.into()),
        });
        let glass_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-glass"),
            source: wgpu::ShaderSource::Wgsl(wgsl("glass.wgsl")?.into()),
        });
        let noise_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-noise"),
            source: wgpu::ShaderSource::Wgsl(wgsl("noise.wgsl")?.into()),
        });
        let texture_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-texture"),
            source: wgpu::ShaderSource::Wgsl(wgsl("texture.wgsl")?.into()),
        });
        let progressive_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-progressive"),
            source: wgpu::ShaderSource::Wgsl(wgsl("progressive.wgsl")?.into()),
        });
        let composite_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-composite"),
            source: wgpu::ShaderSource::Wgsl(wgsl("composite.wgsl")?.into()),
        });
        let mask_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-mask"),
            source: wgpu::ShaderSource::Wgsl(wgsl("mask.wgsl")?.into()),
        });
        let blend_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-blend"),
            source: wgpu::ShaderSource::Wgsl(wgsl("blend.wgsl")?.into()),
        });
        let resample_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-resample"),
            source: wgpu::ShaderSource::Wgsl(wgsl("resample.wgsl")?.into()),
        });
        let blur_compute_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-blur-compute"),
            source: wgpu::ShaderSource::Wgsl(wgsl("blur_compute.wgsl")?.into()),
        });
        // Not a pipeline yet: this module is the ported reference of Figma's rounded-rectangle blur.
        // Loading it at startup means a missing or stale file surfaces here instead of rotting silently.
        let _rect_blur_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("figcraft-gpu-rect-blur"),
            source: wgpu::ShaderSource::Wgsl(wgsl("rect_blur.wgsl")?.into()),
        });

        let globals_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("globals"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                count: None,
            }],
        });
        let instances_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("instances"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let mesh_paints_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mesh paints"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let shadow_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("shadow"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let blur_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blur"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        // The compute blur reads the source, scans a whole 256-pixel segment in shared memory and
        // stores one byte quad per output pixel. Same integer bytes as the fragment version, but a
        // window sum is a prefix-sum difference, so the cost no longer grows with the radius.
        let blur_compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blur compute"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let inner_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("inner shadow"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let backdrop_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("backdrop"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let glass_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glass"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let noise_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("noise"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                count: None,
            }],
        });
        let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("texture"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                count: None,
            }],
        });
        let mut progressive_entries: Vec<wgpu::BindGroupLayoutEntry> = (0..8)
            .map(|i| wgpu::BindGroupLayoutEntry {
                binding: i,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            })
            .collect();
        progressive_entries.push(wgpu::BindGroupLayoutEntry {
            binding: 8,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
            count: None,
        });
        // The chain can be smaller than the frame, so the eight levels are read back through a
        // linear sampler (at full resolution that returns the texel the point read used to get).
        progressive_entries.push(wgpu::BindGroupLayoutEntry {
            binding: 9,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        });
        let progressive_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: Some("progressive"), entries: &progressive_entries });
        let shape_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("shape"),
            bind_group_layouts: &[Some(&globals_layout), Some(&instances_layout)],
            immediate_size: 0,
        });
        let mesh_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mesh"),
            bind_group_layouts: &[Some(&globals_layout), Some(&mesh_paints_layout)],
            immediate_size: 0,
        });
        let target_state =
            |_label: &str| wgpu::ColorTargetState { format: wgpu::TextureFormat::Rgba8Unorm, blend: blend(), write_mask: wgpu::ColorWrites::ALL };
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("shape"),
            layout: Some(&shape_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(target_state("shape"))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });

        let vertex_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<GpuMeshVertex>() as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &[
                wgpu::VertexAttribute { offset: 0, shader_location: 0, format: wgpu::VertexFormat::Float32x2 },
                wgpu::VertexAttribute { offset: 8, shader_location: 1, format: wgpu::VertexFormat::Float32x2 },
                wgpu::VertexAttribute { offset: 16, shader_location: 2, format: wgpu::VertexFormat::Uint32 },
                wgpu::VertexAttribute { offset: 20, shader_location: 3, format: wgpu::VertexFormat::Float32x4 },
                wgpu::VertexAttribute { offset: 36, shader_location: 4, format: wgpu::VertexFormat::Float32x4 },
            ],
        };
        let mesh_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("mesh"),
            layout: Some(&mesh_layout),
            vertex: wgpu::VertexState {
                module: &mesh_shader,
                entry_point: Some("vs"),
                buffers: &[Some(vertex_layout)],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &mesh_shader,
                entry_point: Some("fs"),
                targets: &[Some(target_state("mesh"))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });

        let blur_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("blur"),
            bind_group_layouts: &[Some(&blur_layout)],
            immediate_size: 0,
        });
        let shadow_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("shadow"),
            bind_group_layouts: &[Some(&globals_layout), Some(&shadow_layout)],
            immediate_size: 0,
        });
        let inner_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("inner shadow"),
            bind_group_layouts: &[Some(&globals_layout), Some(&inner_layout)],
            immediate_size: 0,
        });
        let backdrop_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("backdrop"),
            bind_group_layouts: &[Some(&backdrop_layout), Some(&instances_layout)],
            immediate_size: 0,
        });
        let glass_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("glass"),
            bind_group_layouts: &[Some(&glass_layout)],
            immediate_size: 0,
        });
        let noise_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("noise"),
            bind_group_layouts: &[Some(&noise_layout), Some(&instances_layout)],
            immediate_size: 0,
        });
        let texture_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("texture"),
            bind_group_layouts: &[Some(&texture_layout), Some(&instances_layout)],
            immediate_size: 0,
        });
        let progressive_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("progressive"),
            bind_group_layouts: &[Some(&progressive_layout), Some(&instances_layout)],
            immediate_size: 0,
        });
        let composite_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("composite"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let composite_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("composite"),
            bind_group_layouts: &[Some(&globals_layout), Some(&composite_layout)],
            immediate_size: 0,
        });
        let resample_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("resample"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let resample_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("resample"),
            bind_group_layouts: &[Some(&resample_layout)],
            immediate_size: 0,
        });
        // External materials: the frame so far, a sampler, the host block (the quad's four corners
        // in device pixels + the frame size), and the same frame with a mip chain. Every material
        // shares this one shape; what differs is only its fragment stage.
        let material_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("material"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let material_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("material"),
            bind_group_layouts: &[Some(&material_layout)],
            immediate_size: 0,
        });
        let mask_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mask"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let mask_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mask"),
            bind_group_layouts: &[Some(&globals_layout), Some(&mask_layout)],
            immediate_size: 0,
        });
        let blend_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blend"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let blend_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("blend"),
            bind_group_layouts: &[Some(&blend_layout)],
            immediate_size: 0,
        });
        let single_state = |b: Option<wgpu::BlendState>| wgpu::ColorTargetState {
            format: wgpu::TextureFormat::Rgba8Unorm,
            blend: b,
            write_mask: wgpu::ColorWrites::ALL,
        };
        let blur_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("blur"),
            layout: Some(&blur_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &blur_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &blur_shader,
                entry_point: Some("fs"),
                targets: &[Some(single_state(None))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: 1, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let blur_compute_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("blur compute"),
            bind_group_layouts: &[Some(&blur_compute_layout)],
            immediate_size: 0,
        });
        let blur_compute = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("blur compute"),
            layout: Some(&blur_compute_pipeline_layout),
            module: &blur_compute_shader,
            entry_point: Some("main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        let shadow_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("shadow"),
            layout: Some(&shadow_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shadow_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shadow_shader,
                entry_point: Some("fs"),
                targets: &[Some(single_state(blend()))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            // The main pass draws into the 4× target; a full-screen quad covers every sample with the
            // same blurred alpha, so multisampling changes nothing here.
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let inner_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("inner shadow"),
            layout: Some(&inner_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &inner_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &inner_shader,
                entry_point: Some("fs"),
                targets: &[Some(single_state(blend()))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let backdrop_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("backdrop"),
            layout: Some(&backdrop_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &backdrop_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &backdrop_shader,
                entry_point: Some("fs"),
                targets: &[Some(single_state(blend()))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let glass_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("glass"),
            layout: Some(&glass_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &glass_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &glass_shader,
                entry_point: Some("fs"),
                targets: &[Some(single_state(blend()))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let noise_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("noise"),
            layout: Some(&noise_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &noise_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &noise_shader,
                entry_point: Some("fs"),
                targets: &[Some(single_state(blend()))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let texture_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("texture"),
            layout: Some(&texture_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &texture_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &texture_shader,
                entry_point: Some("fs"),
                targets: &[Some(single_state(blend()))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let progressive_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("progressive"),
            layout: Some(&progressive_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &progressive_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &progressive_shader,
                entry_point: Some("fs"),
                targets: &[Some(single_state(blend()))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let composite_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("composite"),
            layout: Some(&composite_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &composite_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &composite_shader,
                entry_point: Some("fs"),
                targets: &[Some(single_state(blend()))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let resample_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("resample"),
            layout: Some(&resample_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &resample_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &resample_shader,
                entry_point: Some("fs"),
                targets: &[Some(single_state(None))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            // The chain is single-sample: an MSAA target would average again on resolve.
            multisample: wgpu::MultisampleState { count: 1, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let mask_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("mask"),
            layout: Some(&mask_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &mask_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &mask_shader,
                entry_point: Some("fs"),
                targets: &[Some(single_state(blend()))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let blend_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("blend"),
            layout: Some(&blend_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &blend_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &blend_shader,
                entry_point: Some("fs"),
                // The shader already includes the destination; replace the frame.
                targets: &[Some(single_state(None))],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, mask: !0, alpha_to_coverage_enabled: false },
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("shadow"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("resample"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let globals = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_globals = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("globals"),
            layout: &globals_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: globals.as_entire_binding() }],
        });

        let max_side = device.limits().max_texture_dimension_2d;
        Some(Self {
            device,
            queue,
            pipeline,
            mesh_pipeline,
            blur_pipeline,
            blur_compute,
            shadow_pipeline,
            inner_pipeline,
            backdrop_pipeline,
            glass_pipeline,
            noise_pipeline,
            texture_pipeline,
            progressive_pipeline,
            composite_pipeline,
            mask_pipeline,
            blend_pipeline,
            resample_pipeline,
            sampler,
            linear_sampler,
            globals,
            globals_layout,
            bind_globals,
            instances_layout,
            mesh_paints_layout,
            blur_layout,
            blur_compute_layout,
            shadow_layout,
            inner_layout,
            backdrop_layout,
            glass_layout,
            noise_layout,
            texture_layout,
            progressive_layout,
            composite_layout,
            mask_layout,
            blend_layout,
            resample_layout,
            material_layout,
            material_pipeline_layout,
            material_pipelines: std::collections::HashMap::new(),
            instances: None,
            mesh_verts: None,
            mesh_indices: None,
            mesh_paints: None,
            target: None,
            adapter: format!("{} ({:?})", info.name, info.backend),
            max_side,
        })
    }

    /// The adapter this renderer draws on, for the preferences row and logs.
    pub fn adapter(&self) -> &str {
        &self.adapter
    }

    /// One shadow's offscreen targets, blur bind groups and draw bind group for this frame.
    fn shadow_resources(&self, _width: u32, _height: u32, plan: &ShadowPlan) -> Option<ShadowResources> {
        use wgpu::TextureUsages as U;
        let [width, height] = plan.target;
        let size = wgpu::Extent3d { width, height, depth_or_array_layers: 1 };
        let globals_bind = self.globals_bind(width as f32, height as f32, [0.0, 0.0]);
        let texture = |label: &str, samples: u32, usage: U| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size,
                mip_level_count: 1,
                sample_count: samples,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage,
                view_formats: &[],
            })
        };
        let silhouette_msaa = texture("shadow-msaa", SAMPLES, U::RENDER_ATTACHMENT);
        let silhouette_msaa_view = silhouette_msaa.create_view(&wgpu::TextureViewDescriptor::default());
        let silhouette = texture("shadow-silhouette", 1, U::RENDER_ATTACHMENT | U::TEXTURE_BINDING);
        let silhouette_view = silhouette.create_view(&wgpu::TextureViewDescriptor::default());
        let ping = texture("shadow-ping", 1, U::RENDER_ATTACHMENT | U::TEXTURE_BINDING | U::STORAGE_BINDING);
        let ping_view = ping.create_view(&wgpu::TextureViewDescriptor::default());
        let pong = texture("shadow-pong", 1, U::RENDER_ATTACHMENT | U::TEXTURE_BINDING | U::STORAGE_BINDING);
        let pong_view = pong.create_view(&wgpu::TextureViewDescriptor::default());

        // An inner shadow masks by the shape's coverage; a drop shadow that hides behind its
        // caster masks by the inverse. Both need the shape at zero offset.
        let (cover_msaa, cover) = if plan.cover {
            let msaa = texture("inner-cover-msaa", SAMPLES, U::RENDER_ATTACHMENT);
            let resolve = texture("inner-cover", 1, U::RENDER_ATTACHMENT | U::TEXTURE_BINDING);
            (Some(msaa), Some(resolve))
        } else {
            (None, None)
        };

        let radius = tent_radius(plan.sigma);
        let mut blur_binds = Vec::with_capacity(2);
        let mut blur_compute_binds = Vec::with_capacity(2);
        let mut blur_params = Vec::with_capacity(2);
        let inputs: [&wgpu::TextureView; 2] = [&silhouette_view, &ping_view];
        let outputs: [&wgpu::TextureView; 2] = [&ping_view, &pong_view];
        for (i, (input, output)) in inputs.iter().zip(outputs.iter()).enumerate() {
            // The CPU inverts the silhouette's alpha before blurring it (`fx::invert_alpha`), so the
            // first pass reads 255 - byte and the second blurs those bytes.
            let invert = i32::from(plan.inner && i == 0);
            let params = [radius as i32, i32::from(i == 0), invert, 0];
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("blur params"),
                size: 16,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&params));
            let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("blur compute"),
                layout: &self.blur_compute_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(input) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(output) },
                    wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
                ],
            });
            let frag = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("blur"),
                layout: &self.blur_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(input) },
                    wgpu::BindGroupEntry { binding: 1, resource: buffer.as_entire_binding() },
                ],
            });
            blur_params.push(buffer);
            blur_binds.push(frag);
            blur_compute_binds.push(bind);
        }

        let tint = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("shadow tint"),
            size: 96,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        // mode: 0 = multiply by cover (inner), 1 = multiply by 1 - cover (drop behind the caster).
        let mode = if plan.inner { 0.0f32 } else { 1.0 };
        let outer = plan.gradient.map_or(plan.color, |g| g.outer);
        let grad = if plan.caster_color {
            [0.0, 0.0, 1.0, 2.0]
        } else {
            plan.gradient.map_or([0.0; 4], |g| [g.center[0], g.center[1], g.radius.max(1e-6), 1.0])
        };
        let tint_values = [
            plan.color.r,
            plan.color.g,
            plan.color.b,
            plan.color.a,
            plan.clip.0[0],
            plan.clip.0[1],
            plan.clip.0[2],
            plan.clip.0[3],
            mode,
            0.0,
            0.0,
            0.0,
            outer.r,
            outer.g,
            outer.b,
            outer.a,
            grad[0],
            grad[1],
            grad[2],
            grad[3],
            // Where the target lands in the frame: the composite maps its own pixels into it instead
            // of moving a viewport there, because a tile's support starts at negative coordinates
            // and some backends refuse a viewport that begins left of the target.
            plan.bounds[0],
            plan.bounds[1],
            plan.target[0] as f32 * plan.scale,
            plan.target[1] as f32 * plan.scale,
        ];
        self.queue.write_buffer(&tint, 0, bytemuck::cast_slice(&tint_values));
        let draw_bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("shadow draw"),
            layout: &self.shadow_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&pong_view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: tint.as_entire_binding() },
            ],
        });
        let cover_view = cover.as_ref().map(|t| t.create_view(&wgpu::TextureViewDescriptor::default()));
        let cover_msaa_view = cover_msaa.as_ref().map(|t| t.create_view(&wgpu::TextureViewDescriptor::default()));
        let inner_bind = cover_view.as_ref().map(|view| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("inner shadow"),
                layout: &self.inner_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&pong_view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(view) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                    wgpu::BindGroupEntry { binding: 3, resource: tint.as_entire_binding() },
                ],
            })
        });

        Some(ShadowResources {
            globals_bind,
            silhouette_msaa,
            silhouette_msaa_view,
            silhouette,
            silhouette_view,
            ping,
            ping_view,
            pong,
            pong_view,
            cover_msaa,
            cover_msaa_view,
            cover_view,
            cover,
            blur_binds,
            blur_compute_binds,
            blur_params,
            draw_bind,
            inner_bind,
            tint,
        })
    }

    /// One grain layer's uniforms. There is nothing offscreen: the shader hashes and masks in place.
    fn noise_resources(&self, plan: &NoisePlan) -> (wgpu::Buffer, wgpu::BindGroup) {
        let params = NoiseParams {
            seed: plan.seed,
            density: plan.density,
            fill_alpha: plan.fill_alpha,
            mode: plan.mode,
            cell: plan.cell,
            opacity: plan.opacity,
            _pad1: 0.0,
            color: [plan.color.r, plan.color.g, plan.color.b, plan.color.a],
            secondary: [plan.secondary.r, plan.secondary.g, plan.secondary.b, plan.secondary.a],
        };
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("noise params"),
            size: std::mem::size_of::<NoiseParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&buffer, 0, bytemuck::bytes_of(&params));
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("noise"),
            layout: &self.noise_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() }],
        });
        (buffer, bind)
    }

    /// One texture layer's uniforms. Nothing offscreen: the shader reads the fill at the moved pixel.
    fn texture_resources(&self, plan: &TexturePlan) -> (wgpu::Buffer, wgpu::BindGroup) {
        let params = TextureParams {
            seed: plan.seed,
            radius: plan.radius,
            clip_to_shape: u32::from(plan.clip_to_shape),
            _pad0: 0,
            cell: plan.cell,
            _pad1: [0.0; 2],
            color: [plan.fill.r, plan.fill.g, plan.fill.b, plan.fill.a],
        };
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("texture params"),
            size: std::mem::size_of::<TextureParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&buffer, 0, bytemuck::bytes_of(&params));
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("texture"),
            layout: &self.texture_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() }],
        });
        (buffer, bind)
    }

    /// A progressive blur's silhouette, shared ping and per-level blur targets. Each level gets one
    /// tent pass per axis; the first writes the shared ping, the second its own layer of `levels`.
    fn progressive_resources(&self, width: u32, height: u32, plan: &ProgressivePlan) -> Option<ProgressiveResources> {
        if plan.levels.is_empty() || plan.levels.len() > 8 {
            return None;
        }
        use wgpu::TextureUsages as U;
        let texture = |label: &str, (w, h): (u32, u32), samples: u32, usage: U| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: samples,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage,
                view_formats: &[],
            })
        };
        // The silhouette keeps frame resolution: the shape rasteriser works in device pixels. What
        // scales is the blur below it — the same 2^k chain a background blur rides when its sigma
        // is past the scan, because a tent scales exactly with resolution and a progressive level's
        // sigma is just a sigma.
        let divisor = backdrop_divisor(plan.s0.max(plan.s1));
        let halvings = divisor.trailing_zeros() as usize;
        let mut sizes = vec![(width.max(1), height.max(1))];
        for _ in 0..halvings {
            let (w, h) = *sizes.last().expect("the frame is level zero");
            if w <= 1 || h <= 1 {
                break;
            }
            sizes.push(((w / 2).max(1), (h / 2).max(1)));
        }
        let chain = *sizes.last().expect("the frame is level zero");
        if sizes.len() > 3 {
            sizes.truncate(3);
            sizes.push(chain);
        }
        let silhouette_msaa = texture("progressive-msaa", (width, height), SAMPLES, U::RENDER_ATTACHMENT);
        let silhouette_msaa_view = silhouette_msaa.create_view(&wgpu::TextureViewDescriptor::default());
        let silhouette = texture("progressive-silhouette", (width, height), 1, U::RENDER_ATTACHMENT | U::TEXTURE_BINDING);
        let silhouette_view = silhouette.create_view(&wgpu::TextureViewDescriptor::default());
        let mut seeds: Vec<SeedPass> = Vec::new();
        for level in sizes.iter().skip(1) {
            let t = texture("progressive-half", *level, 1, U::RENDER_ATTACHMENT | U::TEXTURE_BINDING);
            let view = t.create_view(&wgpu::TextureViewDescriptor::default());
            let above = match seeds.last() {
                Some(prev) => &prev.view,
                None => &silhouette_view,
            };
            let bind = self.resample_bind(above);
            seeds.push(SeedPass { _texture: t, view, bind });
        }
        let source = seeds.last().map(|s| s.view.clone()).unwrap_or_else(|| silhouette_view.clone());
        let ping = texture("progressive-ping", chain, 1, U::RENDER_ATTACHMENT | U::TEXTURE_BINDING);
        let ping_view = ping.create_view(&wgpu::TextureViewDescriptor::default());
        let levels = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("progressive-levels"),
            size: wgpu::Extent3d { width: chain.0, height: chain.1, depth_or_array_layers: 8 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: U::RENDER_ATTACHMENT | U::TEXTURE_BINDING,
            view_formats: &[],
        });
        let level_views: Vec<wgpu::TextureView> = (0..8)
            .map(|i| {
                levels.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("progressive-level"),
                    format: None,
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    usage: None,
                    aspect: wgpu::TextureAspect::All,
                    base_mip_level: 0,
                    mip_level_count: None,
                    base_array_layer: i,
                    array_layer_count: Some(1),
                })
            })
            .collect();
        let mut blur_binds = Vec::with_capacity(plan.levels.len());
        let mut blur_params = Vec::with_capacity(plan.levels.len() * 2);
        for sigma in plan.levels.iter() {
            let radius = tent_radius(sigma / divisor as f32);
            let inputs: [&wgpu::TextureView; 2] = [&source, &ping_view];
            let mut binds = Vec::with_capacity(2);
            for (i, input) in inputs.iter().enumerate() {
                let params = [radius as i32, i32::from(i == 0), 0, 0];
                let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("progressive blur params"),
                    size: 16,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&params));
                let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("progressive blur"),
                    layout: &self.blur_layout,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(input) },
                        wgpu::BindGroupEntry { binding: 1, resource: buffer.as_entire_binding() },
                    ],
                });
                blur_params.push(buffer);
                binds.push(bind);
            }
            blur_binds.push(binds);
        }

        let mut levels_flat = [[0.0f32; 4]; 2];
        for (i, v) in plan.levels.iter().take(8).enumerate() {
            levels_flat[i / 4][i % 4] = *v;
        }
        let params = ProgressiveParams {
            start: plan.start,
            end: plan.end,
            s0: plan.s0,
            s1: plan.s1,
            level_count: plan.levels.len() as u32,
            divisor: divisor as f32,
            levels: levels_flat,
            color: [plan.color.r, plan.color.g, plan.color.b, plan.color.a],
        };
        let params_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("progressive params"),
            size: std::mem::size_of::<ProgressiveParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&params_buffer, 0, bytemuck::bytes_of(&params));
        let mut entries: Vec<wgpu::BindGroupEntry> = (0..8)
            .map(|i| wgpu::BindGroupEntry {
                binding: i as u32,
                resource: wgpu::BindingResource::TextureView(&level_views[i.min(plan.levels.len().saturating_sub(1))]),
            })
            .collect();
        entries.push(wgpu::BindGroupEntry { binding: 8, resource: params_buffer.as_entire_binding() });
        entries.push(wgpu::BindGroupEntry { binding: 9, resource: wgpu::BindingResource::Sampler(&self.linear_sampler) });
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("progressive"),
            layout: &self.progressive_layout,
            entries: &entries,
        });

        Some(ProgressiveResources {
            silhouette_msaa,
            silhouette_msaa_view,
            silhouette,
            silhouette_view,
            seeds,
            ping,
            ping_view,
            levels,
            level_views,
            blur_binds,
            blur_params,
            bind,
            params: params_buffer,
        })
    }

    /// The blur chain for one background blur: the resolved frame as the source, then one tent pass
    /// per axis — at frame resolution, or on a chain of halvings when the sigma is past the scan.
    fn backdrop_resources(&self, width: u32, height: u32, sigma: f32, source: &wgpu::TextureView) -> Option<BackdropResources> {
        use wgpu::TextureUsages as U;
        let texture = |label: &str, (w, h): (u32, u32)| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: U::RENDER_ATTACHMENT | U::TEXTURE_BINDING | U::STORAGE_BINDING,
                view_formats: &[],
            })
        };

        // Halve until the tent fits the scan. A sigma of 0, or a frame already down to a pixel,
        // stays where it is: the scan clamps the radius, and a kernel wider than a one-pixel chain
        // is the same flat average either way.
        let divisor = backdrop_divisor(sigma);
        let halvings = divisor.trailing_zeros() as usize;
        let mut levels = vec![(width, height)];
        for _ in 0..halvings {
            let (w, h) = *levels.last().expect("the frame is level zero");
            if w <= 1 || h <= 1 {
                break;
            }
            levels.push(((w / 2).max(1), (h / 2).max(1)));
        }
        // A halving is a true 2x2 box average. Beyond two of them the intermediate levels stop
        // paying for themselves — the tent that follows is wider than a hundred texels either way —
        // so the last step jumps straight from the quarter-resolution level to the chain. On a frame
        // this large each skipped level is a full-width pass.
        let chain = *levels.last().expect("the frame is level zero");
        if levels.len() > 3 {
            levels.truncate(3);
            levels.push(chain);
        }

        let ping = texture("backdrop-ping", chain);
        let ping_view = ping.create_view(&wgpu::TextureViewDescriptor::default());
        let pong = texture("backdrop-pong", chain);
        let pong_view = pong.create_view(&wgpu::TextureViewDescriptor::default());

        // The halvings, each reading the level above it. The first reads the frame.
        let mut seeds: Vec<SeedPass> = Vec::new();
        for level in levels.iter().skip(1) {
            let t = texture("backdrop-half", *level);
            let view = t.create_view(&wgpu::TextureViewDescriptor::default());
            let above = match seeds.last() {
                Some(prev) => &prev.view,
                None => source,
            };
            let bind = self.resample_bind(above);
            seeds.push(SeedPass { _texture: t, view, bind });
        }

        // The tent reads the smallest level; with no halvings that is the frame itself.
        let chain_source = match seeds.last() {
            Some(seed) => &seed.view,
            None => source,
        };
        let radius = tent_radius(sigma / divisor.max(1) as f32);
        let mut blur_binds = Vec::with_capacity(2);
        let mut blur_compute_binds = Vec::with_capacity(2);
        let mut blur_params = Vec::with_capacity(2);
        let inputs: [&wgpu::TextureView; 2] = [chain_source, &ping_view];
        let outputs: [&wgpu::TextureView; 2] = [&ping_view, &pong_view];
        for (i, (input, output)) in inputs.iter().zip(outputs.iter()).enumerate() {
            let params = [radius as i32, i32::from(i == 0), 0, 0];
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("backdrop blur params"),
                size: 16,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&params));
            let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("backdrop blur"),
                layout: &self.blur_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(input) },
                    wgpu::BindGroupEntry { binding: 1, resource: buffer.as_entire_binding() },
                ],
            });
            let compute = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("backdrop blur compute"),
                layout: &self.blur_compute_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(input) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(output) },
                    wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
                ],
            });
            blur_binds.push(bind);
            blur_compute_binds.push(compute);
            blur_params.push(buffer);
        }

        // No resolve: the sampling pass divides its device position by the chain's step
        // (`backdrop.wgsl`), and the glass reads the chain by uv, so neither needs a frame-sized
        // copy. On a 3 Mpix frame that copy was the whole cost of a wide blur.
        let draw_bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("backdrop draw"),
            layout: &self.backdrop_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&pong_view) }],
        });
        Some(BackdropResources {
            _ping: ping,
            ping_view,
            _pong: pong,
            pong_view,
            blur_binds,
            blur_compute_binds,
            _blur_params: blur_params,
            draw_bind,
            chain,
            scale: divisor,
            chain_sigma: sigma / divisor.max(1) as f32,
            seeds,
        })
    }

    /// One group for a resample pass: the level above, read through the bilinear sampler. The pass
    /// covers the whole target, so the destination needs no uniform.
    fn resample_bind(&self, source: &wgpu::TextureView) -> wgpu::BindGroup {
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("resample"),
            layout: &self.resample_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(source) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.linear_sampler) },
            ],
        })
    }

    /// Record a backdrop chain: the halvings, the tent on the last level, then the resample back to
    /// the frame when the chain ran small. Both the backdrop and the glass frost go through here, so
    /// they cannot disagree about which level the tent reads.
    fn encode_backdrop_chain(&self, encoder: &mut wgpu::CommandEncoder, res: &BackdropResources, label: &str) {
        for seed in &res.seeds {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(label),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &seed.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.resample_pipeline);
            pass.set_bind_group(0, &seed.bind, &[]);
            pass.draw(0..3, 0..1);
        }

        let (cw, ch) = res.chain;
        let compute = res.chain_sigma > 24.0;
        for k in 0..res.blur_binds.len() {
            if compute {
                let Some(blur_bind) = res.blur_compute_binds.get(k) else { break };
                let (gx, gy) = if k == 0 { (cw.div_ceil(256), ch) } else { (ch.div_ceil(256), cw) };
                let mut blur_pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some(label), timestamp_writes: None });
                blur_pass.set_pipeline(&self.blur_compute);
                blur_pass.set_bind_group(0, blur_bind, &[]);
                blur_pass.dispatch_workgroups(gx, gy, 1);
            } else {
                let Some(blur_bind) = res.blur_binds.get(k) else { break };
                let view = if k % 2 == 0 { &res.ping_view } else { &res.pong_view };
                let mut blur_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some(label),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                blur_pass.set_pipeline(&self.blur_pipeline);
                blur_pass.set_bind_group(0, blur_bind, &[]);
                blur_pass.draw(0..3, 0..1);
            }
        }
    }

    /// The frame under a material with a full mip chain: level 0 is a copy of `source`, each later
    /// level is the 2×2 box average of the one above.
    /// Run the CPU's separable tent over an isolated content layer: horizontal then vertical, the
    /// same `blur.wgsl` the shadow path uses. Radius is already in device pixels.
    fn blur_content(&self, encoder: &mut wgpu::CommandEncoder, source: &wgpu::TextureView, width: u32, height: u32, radius: u32) -> Option<(wgpu::TextureView, ContentKeep)> {
        use wgpu::TextureUsages as U;
        // A radius past two full-resolution passes is expensive at large zoom (a 25600% field asks
        // for a 15360 px radius, i.e. sixty cascaded passes). Blur a halved chain instead: the tent
        // scales exactly with resolution, so `sigma / 2^k` on a `2^k`-smaller frame is the same
        // operator. The material upsamples it with one bilinear tap.
        if radius > 4 * MAX_BLUR_SIGMA as u32 {
            if let Some(res) = self.backdrop_resources(width, height, radius as f32 * 0.5, source) {
                self.encode_backdrop_chain(encoder, &res, "layer-blur chain");
                let view = res.pong_view.clone();
                let keep = ContentKeep { _textures: Vec::new(), _buffers: Vec::new(), _view: view.clone(), _chain: Some(res) };
                return Some((view, keep));
            }
        }
        let size = wgpu::Extent3d { width: width.max(1), height: height.max(1), depth_or_array_layers: 1 };
        let make = |label: &'static str| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: U::RENDER_ATTACHMENT | U::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let ping = make("layer-blur-ping");
        let pong = make("layer-blur-pong");
        let ping_view = ping.create_view(&wgpu::TextureViewDescriptor::default());
        let pong_view = pong.create_view(&wgpu::TextureViewDescriptor::default());
        let mut buffers = Vec::with_capacity(2);
        // 半径超过一趟扫描的上限时，**不要钳**：把同一个核拆成 `passes` 趟级联，
        // 每趟半径 `step = ceil(radius / passes) ≤ 256`。两个三角核卷起来仍是三角核，
        // 支撑宽度相加，所以级联的总模糊量就是原半径，只是核更圆一点。
        // （钳位的后果是：2048 px 的模糊只剩 256 px 软边、里面是清晰的——即「一块糊一块不糊」。）
        let passes = radius.div_ceil(256).max(1);
        let step = radius.div_ceil(passes);
        let mut chain: Vec<(&wgpu::TextureView, &wgpu::TextureView)> = Vec::with_capacity(passes as usize * 2);
        chain.push((source, &ping_view));
        chain.push((&ping_view, &pong_view));
        for _ in 1..passes {
            chain.push((&pong_view, &ping_view));
            chain.push((&ping_view, &pong_view));
        }
        for (i, (input, output)) in chain.into_iter().enumerate() {
            let params = [step as i32, i32::from(i % 2 == 0), 0, 0];
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("layer-blur params"),
                size: 16,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&params));
            let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("layer-blur"),
                layout: &self.blur_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(input) },
                    wgpu::BindGroupEntry { binding: 1, resource: buffer.as_entire_binding() },
                ],
            });
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("layer-blur pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: output,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.blur_pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
            buffers.push(buffer);
        }
        let view = pong_view.clone();
        Some((view, ContentKeep { _textures: vec![ping, pong], _buffers: buffers, _view: pong_view, _chain: None }))
    }

    fn material_mips(&self, width: u32, height: u32, source: &wgpu::TextureView) -> MaterialMips {
        use wgpu::TextureUsages as U;
        let side = width.max(height).max(1);
        // `floor(log2(side)) + 1`: the deepest chain the texture can hold, ending at 1×1.
        let count = 32 - side.leading_zeros();
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("material backdrop mips"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: count,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: U::RENDER_ATTACHMENT | U::TEXTURE_BINDING,
            view_formats: &[],
        });
        let mut levels = Vec::with_capacity(count as usize);
        for level in 0..count {
            levels.push(texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("material backdrop mip"),
                format: None,
                dimension: Some(wgpu::TextureViewDimension::D2),
                usage: None,
                aspect: wgpu::TextureAspect::All,
                base_mip_level: level,
                mip_level_count: Some(1),
                base_array_layer: 0,
                array_layer_count: None,
            }));
        }
        let mut binds = Vec::with_capacity(count as usize);
        for i in 0..levels.len() {
            let above = if i == 0 { source } else { &levels[i - 1] };
            binds.push(self.resample_bind(above));
        }
        let flat = levels[0].clone();
        let all = texture.create_view(&wgpu::TextureViewDescriptor::default());
        MaterialMips { _texture: texture, flat, all, levels, binds }
    }

    /// Record the mip chain: one resample pass per level, each reading the level above. The first
    /// pass reads the frame; a pass never reads its own target, so the barrier between passes is
    /// the only synchronization needed.
    fn encode_material_mips(&self, encoder: &mut wgpu::CommandEncoder, res: &MaterialMips, label: &str) {
        for (level, bind) in res.levels.iter().zip(&res.binds) {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(label),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: level,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.resample_pipeline);
            pass.set_bind_group(0, bind, &[]);
            pass.draw(0..3, 0..1);
        }
    }

    /// The WGSL a material file is compiled as: the host's half of the contract, then the file.
    ///
    /// The host owns the quad. The node's four corners arrive in device pixels with their uv, so a
    /// rotated or scaled node's material follows the node exactly, and a material cannot disagree
    /// with the shape it is attached to. `sceneTex` is the frame **under** the node: this item has
    /// not been drawn yet, so the node is not in its own backdrop and nothing has to be cut out.
    /// `sceneMips` is the same frame with a full mip chain, for a blur whose kernel cannot fit the
    /// scan; it costs nothing unless the material's source names it.
    ///
    /// A material supplies only its fragment stage:
    /// `@fragment fn entry(uv: vec2<f32>, px: vec2<f32>) -> @location(0) vec4<f32>` — either
    /// varying may be omitted, `uv` runs 0..1 over the node's box, `px` is the device pixel. Output
    /// is **premultiplied** alpha, the frame's format.
    const MATERIAL_PREAMBLE: &'static str = r#"// ---- host contract (Monet) ----
struct HostBlock {
    c0: vec4<f32>,      // top-left: xy = device px, zw = uv
    c1: vec4<f32>,      // top-right
    c2: vec4<f32>,      // bottom-right
    c3: vec4<f32>,      // bottom-left
    params: vec4<f32>,  // xy = node size in device px, zw = 1 / frame size
    user0: vec4<f32>,   // the material's own controls, in `@fx param` declaration order
    user1: vec4<f32>,
    user2: vec4<f32>,
    user3: vec4<f32>,
    metrics: vec4<f32>, // x = device px per document unit, y = its reciprocal, zw = 0
    corners: vec4<f32>, // the node's own radii [tl, tr, br, bl] in document units
};

@group(0) @binding(0) var sceneTex: texture_2d<f32>;
@group(0) @binding(1) var sceneSamp: sampler;
@group(0) @binding(2) var<uniform> host: HostBlock;
@group(0) @binding(3) var sceneMips: texture_2d<f32>;

struct HostOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) px: vec2<f32>,
};

@vertex
fn vs_host(@builtin(vertex_index) index: u32) -> HostOut {
    var order = array<u32, 6>(0u, 1u, 2u, 0u, 2u, 3u);
    let corner = order[index];
    var c: vec4<f32> = host.c0;
    if (corner == 1u) {
        c = host.c1;
    } else if (corner == 2u) {
        c = host.c2;
    } else if (corner == 3u) {
        c = host.c3;
    }
    var out: HostOut;
    out.position = vec4<f32>(c.x * host.params.z * 2.0 - 1.0, 1.0 - c.y * host.params.w * 2.0, 0.0, 1.0);
    out.uv = c.zw;
    out.px = c.xy;
    return out;
}
// ---- material ----
"#;

    /// Compile one material program, or say why it cannot run here.
    ///
    /// The interface is read from the source, not assumed: the fragment entry point comes from
    /// [`crate::manifest::reflect`], and a material that declares bindings of its own is refused by
    /// name instead of being given a guessed binding table. The refusal is explicit — the node does
    /// not paint at all — because a half-drawn material is worse than a missing one.
    fn material_pipeline(&mut self, program: &MaterialProgram) -> Result<wgpu::RenderPipeline, String> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        program.key.hash(&mut hasher);
        program.source.hash(&mut hasher);
        let key = hasher.finish();
        if let Some(pipeline) = self.material_pipelines.get(&key) {
            return Ok(pipeline.clone());
        }

        // Binding 3 is either the backdrop's mip chain or the isolated content's chain. Both are
        // the same texture shape; only the name the shader reads differs.
        let preamble = if program.wants_content {
            Self::MATERIAL_PREAMBLE.replace("var sceneMips", "var contentTex")
        } else {
            Self::MATERIAL_PREAMBLE.to_string()
        };
        let composed = format!("{preamble}{}", program.source);
        let manifest = crate::manifest::reflect(&composed).map_err(|err| err.to_string())?;
        if let Some(extra) = manifest.bindings.iter().find(|b| b.group != 0 || b.binding > 3) {
            return Err(format!(
                "declares its own binding `{}` (@group({}) @binding({})); this build only provides sceneTex, sceneSamp, host and sceneMips (or contentTex for isolated materials)",
                extra.name, extra.group, extra.binding
            ));
        }

        let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(&program.key),
            source: wgpu::ShaderSource::Wgsl(composed.into()),
        });
        let pipeline = self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(&program.key),
            layout: Some(&self.material_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_host"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some(&manifest.entry),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: blend(),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState { count: SAMPLES, ..Default::default() },
            multiview_mask: None,
            cache: None,
        });
        self.material_pipelines.insert(key, pipeline.clone());
        Ok(pipeline)
    }

    /// The host block and bind group for one material draw: the node's four corners in device
    /// pixels (with their uv), the node's size, the frame's reciprocal size and the node's own
    /// corner radii. `flat` is the frame under the node; `mips` is the same frame with a full mip
    /// chain (the same view twice when the material never asked for it).
    fn material_bind(&self, width: u32, height: u32, plan: &MaterialNode, flat: &wgpu::TextureView, mips: &wgpu::TextureView) -> (wgpu::Buffer, wgpu::BindGroup) {
        let [a, b, c, d, tx, ty] = plan.mat;
        let (sw, sh) = (plan.size[0], plan.size[1]);
        let corner = |x: f32, y: f32| [a * x + c * y + tx, b * x + d * y + ty];
        let (dw, dh) = (sw * (a * a + b * b).sqrt(), sh * (c * c + d * d).sqrt());
        // 文档单位 ↔ 设备像素：`size` 是矩阵的局部单位（= 文档单位），`dw/dh` 是它在屏幕上
        // 落成的设备像素。材质（噪声、网格、阴影核）按文档尺寸谈“一个单元多大”，不按屏幕。
        let per_doc = if sw > 1e-6 { dw / sw } else { 1.0 };
        // 材质会画出框外多少：Figma 在顶点阶段按 `blurRadius` 外扩 quad，这里同理——`expand`
        // 是文档 px，换成设备像素后沿两条本地轴各撑开一圈，`c0..c3` 就是外扩后的四角。
        // `expand` 是文档 px，`corner()` 吃的也是文档单位（矩阵自带缩放）；这里再乘一次 `per_doc`
        // 会让外扩量随缩放一起放大，影子就随缩放往左上跑。
        let e = plan.expand.max(0.0);
        let (tl, tr) = (corner(-e, -e), corner(sw + e, -e));
        let (br, bl) = (corner(sw + e, sh + e), corner(-e, sh + e));
        let values: [f32; 44] = [
            tl[0], tl[1], 0.0, 0.0, //
            tr[0], tr[1], 1.0, 0.0, //
            br[0], br[1], 1.0, 1.0, //
            bl[0], bl[1], 0.0, 1.0, //
            dw, dh, 1.0 / width.max(1) as f32, 1.0 / height.max(1) as f32,
            plan.user[0], plan.user[1], plan.user[2], plan.user[3],
            plan.user[4], plan.user[5], plan.user[6], plan.user[7],
            plan.user[8], plan.user[9], plan.user[10], plan.user[11],
            plan.user[12], plan.user[13], plan.user[14], plan.user[15],
            per_doc, 1.0 / per_doc.max(1e-6), plan.expand.max(0.0), 0.0,
            plan.corners[0], plan.corners[1], plan.corners[2], plan.corners[3],
        ];
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("material host"),
            size: values.len() as u64 * 4,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&values));
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("material"),
            layout: &self.material_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(flat) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.linear_sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(mips) },
            ],
        });
        (buffer, bind)
    }

    /// The uniform and bind group for one glass pane over an already-blurred backdrop.
    fn glass_bind(&self, width: u32, height: u32, plan: &GlassNode, backdrop: &wgpu::TextureView, smooth: bool) -> (wgpu::Buffer, wgpu::BindGroup) {
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glass params"),
            size: 64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let values = [
            width as f32,
            height as f32,
            plan.mat[4],
            plan.mat[5],
            plan.size[0],
            plan.size[1],
            0.0,
            0.0,
            plan.shape_params[0],
            plan.shape_params[1],
            plan.shape_params[2],
            plan.shape_params[3],
            plan.light[0],
            plan.light[1],
            plan.light[2],
            plan.light[3],
        ];
        self.queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&values));
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("glass"),
            layout: &self.glass_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(backdrop) },
                // A halved chain is upsampled bilinearly; the frame-sized one is sampled texel for
                // texel, where nearest and linear agree.
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(if smooth { &self.linear_sampler } else { &self.sampler }),
                },
                wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
            ],
        });
        (buffer, bind)
    }

    /// Size the frame targets once per size, and attach the blend snapshot only when a blend needs
    /// it. A frame without a blend also releases the snapshot, so a mixed export does not retain a
    /// full-size texture between blended frames.
    fn ensure_target(&mut self, w: u32, h: u32, needs_under: bool) -> Result<(), RenderError> {
        let unpadded = w * 4;
        let padded = unpadded.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        if self.target.as_ref().is_none_or(|t| t.width != w || t.height != h) {
            let size = wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 };
            let msaa = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("target-msaa"),
                size,
                mip_level_count: 1,
                sample_count: SAMPLES,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            let msaa_view = msaa.create_view(&wgpu::TextureViewDescriptor::default());
            let resolve = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("target"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = resolve.create_view(&wgpu::TextureViewDescriptor::default());
            let under = if needs_under { Some(self.make_under(w, h)) } else { None };
            let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("readback"),
                size: u64::from(padded) * u64::from(h),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            self.target = Some(Target { width: w, height: h, msaa, msaa_view, resolve, view, under, readback });
            return Ok(());
        }
        if !needs_under {
            if let Some(target) = self.target.as_mut() {
                target.under = None;
            }
            return Ok(());
        }
        if self.target.as_ref().and_then(Target::under_view).is_none() {
            let under = Some(self.make_under(w, h));
            if let Some(target) = self.target.as_mut() {
                target.under = under;
            }
        }
        Ok(())
    }

    /// The frame snapshot a non-normal blend reads under its layer. Created lazily so frames
    /// without a blend do not pay for another full-size texture.
    fn make_under(&self, width: u32, height: u32) -> (wgpu::Texture, wgpu::TextureView) {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("target-under"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        (texture, view)
    }

    /// A full-frame 4× MSAA layer for a group. Resolve is sampleable by the composite pass.
    fn group_target(&self, width: u32, height: u32) -> Option<GroupTarget> {
        use wgpu::TextureUsages as U;
        let size = wgpu::Extent3d { width, height, depth_or_array_layers: 1 };
        let msaa = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("group-msaa"),
            size,
            mip_level_count: 1,
            sample_count: SAMPLES,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: U::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let msaa_view = msaa.create_view(&wgpu::TextureViewDescriptor::default());
        let resolve = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("group-resolve"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: U::RENDER_ATTACHMENT | U::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = resolve.create_view(&wgpu::TextureViewDescriptor::default());
        Some(GroupTarget { msaa, msaa_view, resolve, view })
    }

    /// The globals bind group for a group target: its size in pixels and the device-space origin
    /// of the target's top-left pixel. Top-level frames use origin `(0, 0)`.
    fn globals_bind(&self, width: f32, height: f32, origin: [f32; 2]) -> wgpu::BindGroup {
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("group-globals"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&[width, height, origin[0], origin[1]]));
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("group-globals"),
            layout: &self.globals_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() }],
        })
    }

    /// The composite bind group for one resolved layer.
    fn group_bind(&self, view: &wgpu::TextureView, opacity: f32, dest: [f32; 4]) -> Option<wgpu::BindGroup> {
        let opacity = opacity.clamp(0.0, 1.0);
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("group-opacity"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&[opacity, 0.0, 0.0, 0.0, dest[0], dest[1], dest[2], dest[3]]));
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("group-composite"),
            layout: &self.composite_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
            ],
        });
        Some(bind)
    }

    /// The bind group that blends a resolved layer over a frame snapshot.
    fn blend_bind(&self, layer: &wgpu::TextureView, under: &wgpu::TextureView, opacity: f32, mode: BlendMode) -> Option<wgpu::BindGroup> {
        let opacity = opacity.clamp(0.0, 1.0);
        let params = [opacity, blend_code(mode) as f32, 0.0, 0.0];
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("blend-params"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&params));
        Some(self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("blend"),
            layout: &self.blend_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(under) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(layer) },
                wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
            ],
        }))
    }

    /// The bind group that multiplies the content layer by the mask layer's coverage.
    fn mask_bind(
        &self,
        content: &wgpu::TextureView,
        mask: &wgpu::TextureView,
        kind: crate::scene::MaskKind,
        aa: crate::scene::MaskAa,
    ) -> Option<wgpu::BindGroup> {
        let kind = if kind == crate::scene::MaskKind::Luminance { 1.0f32 } else { 0.0 };
        let binary = if aa == crate::scene::MaskAa::Binary { 1.0f32 } else { 0.0 };
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("mask-kind"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&[kind, binary, 0.0, 0.0]));
        Some(self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("mask-composite"),
            layout: &self.mask_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(content) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(mask) },
                wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
            ],
        }))
    }

    /// Draw one group's commands into its offscreen layer. Backdrops never appear here (the scene
    /// builder rejects them inside a layer), so this is a straightforward painter's-order pass.
    #[allow(clippy::too_many_arguments)]
    fn draw_group(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &GroupTarget,
        cmds: &[Cmd],
        shadow_plans: &[ShadowPlan],
        shadow_resources: &[ShadowResources],
        noise_plans: &[NoisePlan],
        progressive_plans: &[ProgressivePlan],
        progressive_resources: &[ProgressiveResources],
        texture_plans: &[TexturePlan],
        noise_binds: &[(wgpu::Buffer, wgpu::BindGroup)],
        texture_binds: &[(wgpu::Buffer, wgpu::BindGroup)],
        groups: &[Option<GroupResources>],
        masks: &[Option<MaskResources>],
        globals: &wgpu::BindGroup,
        bind: &wgpu::BindGroup,
        shadow_bind: Option<&wgpu::BindGroup>,
        mesh_paint_bind: &wgpu::BindGroup,
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("group layer"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &target.msaa_view,
                depth_slice: None,
                resolve_target: Some(&target.view),
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        let mut bound_shapes = false;
        let mut bound_mesh = false;
        for cmd in cmds {
            match *cmd {
                Cmd::Shapes { first, count } => {
                    if !bound_shapes {
                        pass.set_pipeline(&self.pipeline);
                        pass.set_bind_group(0, globals, &[]);
                        pass.set_bind_group(1, bind, &[]);
                        bound_shapes = true;
                        bound_mesh = false;
                    }
                    pass.draw(0..6, first..first + count);
                }
                // A material inside a group layer would read a layer that has no document behind
                // it; the scene builder refuses that shape, and a hand-built scene gets nothing.
                Cmd::Glass(_) | Cmd::Material(_) | Cmd::MaterialContent { .. } => {}
                Cmd::Mesh { first, count } => {
                    let (Some((vb, _)), Some((ib, _))) = (self.mesh_verts.as_ref(), self.mesh_indices.as_ref()) else {
                        continue;
                    };
                    if !bound_mesh {
                        pass.set_pipeline(&self.mesh_pipeline);
                        pass.set_bind_group(0, globals, &[]);
                        pass.set_bind_group(1, mesh_paint_bind, &[]);
                        pass.set_vertex_buffer(0, vb.slice(..));
                        pass.set_index_buffer(ib.slice(..), wgpu::IndexFormat::Uint32);
                        bound_mesh = true;
                        bound_shapes = false;
                    }
                    pass.draw_indexed(first..first + count, 0, 0..1);
                }
                Cmd::Shadow(index) => {
                    let Some(res) = shadow_resources.get(index) else {
                        continue;
                    };
                    let Some(plan) = shadow_plans.get(index) else {
                        continue;
                    };
                    if plan.cover {
                        let Some(inner_bind) = res.inner_bind.as_ref() else {
                            continue;
                        };
                        pass.set_pipeline(&self.inner_pipeline);
                        pass.set_bind_group(0, globals, &[]);
                        pass.set_bind_group(1, inner_bind, &[]);
                    } else {
                        pass.set_pipeline(&self.shadow_pipeline);
                        pass.set_bind_group(0, globals, &[]);
                        pass.set_bind_group(1, &res.draw_bind, &[]);
                    }
                    pass.draw(0..3, 0..1);
                    bound_shapes = false;
                    bound_mesh = false;
                }
                Cmd::Backdrop { .. } => {}
                Cmd::Noise(index) => {
                    let Some((_, bind_group)) = noise_binds.get(index) else {
                        continue;
                    };
                    let Some(plan) = noise_plans.get(index) else {
                        continue;
                    };
                    pass.set_pipeline(&self.noise_pipeline);
                    pass.set_bind_group(0, bind_group, &[]);
                    pass.set_bind_group(1, bind, &[]);
                    pass.draw(0..3, plan.first..plan.first + 1);
                    bound_shapes = false;
                    bound_mesh = false;
                }
                Cmd::Texture(index) => {
                    let Some((_, bind_group)) = texture_binds.get(index) else {
                        continue;
                    };
                    let Some(plan) = texture_plans.get(index) else {
                        continue;
                    };
                    pass.set_pipeline(&self.texture_pipeline);
                    pass.set_bind_group(0, bind_group, &[]);
                    pass.set_bind_group(1, bind, &[]);
                    pass.draw(0..3, plan.first..plan.first + 1);
                    bound_shapes = false;
                    bound_mesh = false;
                }
                Cmd::Progressive(index) => {
                    let Some(res) = progressive_resources.get(index) else {
                        continue;
                    };
                    let Some(plan) = progressive_plans.get(index) else {
                        continue;
                    };
                    let Some(shadow_bind) = shadow_bind else {
                        continue;
                    };
                    pass.set_pipeline(&self.progressive_pipeline);
                    pass.set_bind_group(0, &res.bind, &[]);
                    pass.set_bind_group(1, shadow_bind, &[]);
                    pass.draw(0..3, plan.first..plan.first + 1);
                    bound_shapes = false;
                    bound_mesh = false;
                }
                Cmd::Group(index) => {
                    let Some(res) = groups.get(index).and_then(Option::as_ref) else {
                        continue;
                    };
                    let Some(bind) = res.bind.as_ref() else {
                        continue;
                    };
                    pass.set_pipeline(&self.composite_pipeline);
                    pass.set_bind_group(0, globals, &[]);
                    pass.set_bind_group(1, bind, &[]);
                    pass.draw(0..6, 0..1);
                    bound_shapes = false;
                    bound_mesh = false;
                }
                Cmd::Mask(index) => {
                    let Some(res) = masks.get(index).and_then(Option::as_ref) else {
                        continue;
                    };
                    pass.set_pipeline(&self.mask_pipeline);
                    pass.set_bind_group(0, globals, &[]);
                    pass.set_bind_group(1, &res.bind, &[]);
                    pass.draw(0..3, 0..1);
                    bound_shapes = false;
                    bound_mesh = false;
                }
            }
        }
    }

    /// The largest square texture this device can allocate.
    pub fn max_side(&self) -> u32 {
        self.max_side
    }

    /// Draw `doc` at `viewport`, splitting into tiles no larger than this device allows.
    pub fn render_document(&mut self, doc: &Document, id: NodeId, viewport: &Viewport) -> Result<Vec<u8>, RenderError> {
        self.render_document_tiled(doc, id, viewport, self.max_side)
    }

    /// [`render_document`](Self::render_document) with the front end's item-contract materials.
    /// Materials draw where their node sits, exactly like a canvas frame; a material the scene
    /// cannot serve makes `build_subtree_with` mark the scene unsupported, so the caller keeps the
    /// CPU path instead of getting a half-drawn export.
    pub fn render_document_with_materials(
        &mut self,
        doc: &Document,
        id: NodeId,
        viewport: &Viewport,
        materials: &doc_scene::Materials,
    ) -> Result<Vec<u8>, RenderError> {
        self.render_document_tiled_with_materials(doc, id, viewport, self.max_side, materials)
    }

    /// Draw `doc` at `viewport`, splitting it into tiles no larger than `max_side`. Frames whose
    /// effects read across tile bounds are refused so the CPU keeps them: tiling a blurred or
    /// grained frame would leave seams or shifted patterns.
    pub fn render_document_tiled(&mut self, doc: &Document, id: NodeId, viewport: &Viewport, max_side: u32) -> Result<Vec<u8>, RenderError> {
        self.render_document_tiled_with(doc, id, viewport, max_side, ExportControl::default())
    }

    /// [`render_document_tiled`](Self::render_document_tiled) with materials.
    pub fn render_document_tiled_with_materials(
        &mut self,
        doc: &Document,
        id: NodeId,
        viewport: &Viewport,
        max_side: u32,
        materials: &doc_scene::Materials,
    ) -> Result<Vec<u8>, RenderError> {
        self.render_roots_tiled_impl(doc, &[id], viewport, max_side, ExportControl::default(), Some(materials))
    }

    /// Draw several root subtrees (a selection, bottom to top) into one frame, with the front end's
    /// item-contract materials. Used by a raster export of a multi-layer selection.
    pub fn render_selection_with_materials(
        &mut self,
        doc: &Document,
        ids: &[NodeId],
        viewport: &Viewport,
        materials: &doc_scene::Materials,
    ) -> Result<Vec<u8>, RenderError> {
        self.render_roots_tiled_impl(doc, ids, viewport, self.max_side, ExportControl::default(), Some(materials))
    }

    /// [`render_document_tiled`](Self::render_document_tiled) with a cancel token and progress
    /// callback. The token is sampled before each tile; cancelling drops the frame textures and
    /// returns [`RenderError::Cancelled`].
    pub fn render_document_tiled_with(
        &mut self,
        doc: &Document,
        id: NodeId,
        viewport: &Viewport,
        max_side: u32,
        control: ExportControl<'_>,
    ) -> Result<Vec<u8>, RenderError> {
        self.render_roots_tiled_impl(doc, &[id], viewport, max_side, control, None)
    }

    fn render_roots_tiled_impl(
        &mut self,
        doc: &Document,
        ids: &[NodeId],
        viewport: &Viewport,
        max_side: u32,
        mut control: ExportControl<'_>,
        materials: Option<&doc_scene::Materials>,
    ) -> Result<Vec<u8>, RenderError> {
        if ids.is_empty() {
            return Err(RenderError::Size("the frame has no roots".into()));
        }
        let (w, h) = (viewport.width, viewport.height);
        if w == 0 || h == 0 {
            return Err(RenderError::Size("the frame has no drawable size".into()));
        }
        if viewport.scale <= 0.0 {
            return Err(RenderError::Size("the viewport has no positive scale".into()));
        }
        let max = max_side.max(1);
        let cols = w.div_ceil(max);
        let rows = h.div_ceil(max);
        let total = cols.saturating_mul(rows);
        let report = |control: &mut ExportControl<'_>, done: u32| {
            if let Some(cb) = control.progress.as_mut() {
                cb(ExportProgress { done, total });
            }
        };
        let cancel = |this: &mut Self, control: &ExportControl<'_>| {
            if control.is_cancelled() {
                // The exporter is stopping; do not hold a frame-sized MSAA/resolve/readback set.
                this.target = None;
                Some(RenderError::Cancelled)
            } else {
                None
            }
        };
        report(&mut control, 0);
        if let Some(err) = cancel(self, &control) {
            return Err(err);
        }

        let build = |view: &Viewport| {
            if let [id] = ids {
                match materials {
                    Some(materials) => doc_scene::build_subtree_with(doc, *id, view, materials),
                    None => doc_scene::build_subtree(doc, *id, view),
                }
            } else {
                match materials {
                    Some(materials) => doc_scene::build_selection_with(doc, ids, view, materials),
                    None => doc_scene::build_selection(doc, ids, view),
                }
            }
        };
        let full = build(viewport);
        if !full.is_supported() {
            return Err(RenderError::Unsupported(full.unsupported_features().to_vec()));
        }
        if w <= max && h <= max {
            let pixels = self.render(&full)?;
            report(&mut control, 1);
            return Ok(pixels);
        }
        if full.has_tile_unsafe_effects() {
            return Err(RenderError::Unsupported(vec![Unsupported {
                feature: "tiled-effect",
                detail: format!("{w}×{h} needs tiles but its effects read across tile bounds"),
            }]));
        }

        let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
        let mut done = 0u32;
        for y in (0..h).step_by(max as usize) {
            for x in (0..w).step_by(max as usize) {
                if let Some(err) = cancel(self, &control) {
                    return Err(err);
                }
                let tw = max.min(w - x);
                let th = max.min(h - y);
                let tile = Viewport {
                    origin: (viewport.origin.0 + f64::from(x) / viewport.scale, viewport.origin.1 + f64::from(y) / viewport.scale),
                    scale: viewport.scale,
                    width: tw,
                    height: th,
                };
                let scene = build(&tile);
                if !scene.is_supported() {
                    return Err(RenderError::Unsupported(scene.unsupported_features().to_vec()));
                }
                let pixels = self.render(&scene)?;
                let dst_stride = (w as usize) * 4;
                let src_stride = (tw as usize) * 4;
                for row in 0..th as usize {
                    let dst = (y as usize + row) * dst_stride + (x as usize) * 4;
                    out[dst..dst + src_stride].copy_from_slice(&pixels[row * src_stride..(row + 1) * src_stride]);
                }
                done += 1;
                report(&mut control, done);
            }
        }
        Ok(out)
    }

    /// Draw `scene` and read it back as premultiplied RGBA8, `width * height * 4` bytes.
    pub fn render(&mut self, scene: &Scene) -> Result<Vec<u8>, RenderError> {
        let mut out = self.render_batch(&[scene])?;
        Ok(out.pop().expect("render draws exactly one frame"))
    }

    /// Draw every scene and read them all back, with **one** queue submit: tiles are frames of the
    /// same picture, and submitting each one separately paid a fence wait and a queue round trip per
    /// tile. The command buffers are submitted in order, so a tile may reuse the frame target — its
    /// copy is recorded before the next tile's first pass.
    pub fn render_batch(&mut self, scenes: &[&Scene]) -> Result<Vec<Vec<u8>>, RenderError> {
        if scenes.is_empty() {
            return Ok(Vec::new());
        }
        let mut frames = Vec::with_capacity(scenes.len());
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        for scene in scenes {
            if let Err(error) = self.encode_frame(scene, &mut frames) {
                let _ = pollster::block_on(scope.pop());
                return Err(error);
            }
        }
        self.submit_frames(frames, scope)
    }

    /// Encode one scene into its own command buffer and append it to `frames`. Nothing is submitted
    /// here: [`Self::submit_frames`] owns the single submit and the readback of the whole batch.
    fn encode_frame(&mut self, scene: &Scene, frames: &mut Vec<Frame>) -> Result<(), RenderError> {
        if !scene.is_supported() {
            return Err(RenderError::Unsupported(scene.unsupported_features().to_vec()));
        }
        let (w, h) = (scene.width, scene.height);
        if w == 0 || h == 0 {
            return Err(RenderError::Size("the frame has no drawable size".into()));
        }
        if w > self.max_side || h > self.max_side {
            return Err(RenderError::Size(format!("{w}×{h} is past the device's {}-pixel side", self.max_side)));
        }

        // A batch is one submit for many frames, and `queue.write_buffer` takes effect at submit
        // time — so a shared buffer written once per frame would hold the *last* frame's data when
        // the first one draws. A batch therefore gives each frame its own globals, instance and mesh
        // buffers; a single frame keeps reusing the cached ones.
        let batch = !frames.is_empty();
        let globals = [w as f32, h as f32, 0.0, 0.0];
        let bind_globals = if batch {
            self.globals_bind(w as f32, h as f32, [0.0, 0.0])
        } else {
            self.queue.write_buffer(&self.globals, 0, bytemuck::cast_slice(&globals));
            self.bind_globals.clone()
        };

        let mut list = CommandList::default();
        let cmds = list.build(&scene.items);
        let CommandList {
            instances,
            mut shadow_instances,
            mut cover_instances,
            mut shadow_plans,
            noise_plans,
            texture_plans,
            progressive_plans,
            verts,
            indices,
            mesh_paints: mesh_paint_records,
            groups,
            masks,
            glasses,
            materials,
        } = list;

        prepare_shadow_plans(&mut shadow_plans, &mut shadow_instances, &mut cover_instances, scene.tile_window, scene.frame);

        let unsupported = |feature: &'static str, detail: String| RenderError::Unsupported(vec![crate::scene::Unsupported { feature, detail }]);

        // A mask inside a group layer would be prepared after the group is already drawn: the
        // group's mask bind is missing, `draw_group` skips it, and the frame silently loses that
        // content. The scene builder rejects this shape, but `Scene` is public IR, so the
        // renderer refuses it too instead of returning a wrong frame.
        if scene.has_mask_in_group() {
            return Err(unsupported("group-mask", "a mask is nested inside a group layer".into()));
        }

        // Level count indexes the eight progressive textures; one past the end would panic (or
        // silently drop) in the draw loop. The builder rejects it, and this is the last boundary.
        if progressive_plans.iter().any(|plan| plan.levels.is_empty() || plan.levels.len() > 8) {
            return Err(unsupported("progressive-levels", "a progressive blur has more than eight levels".into()));
        }

        // Blur sigma is a shader loop bound. Validate at the renderer boundary too, because a
        // hand-built `Scene` does not go through the document front end. A progressive level past
        // the bound is not refused: its chain rides the 2^k halvings, so only the shadow pass (which
        // has no chain of its own) is still bounded here.
        let bad_blur = shadow_plans.iter().any(|plan| !plan.sigma.is_finite() || plan.sigma > MAX_BLUR_SIGMA)
            || progressive_plans.iter().any(|plan| !plan.s0.is_finite() || !plan.s1.is_finite());
        if bad_blur {
            return Err(unsupported("blur-radius", "a blur radius is past the GPU work limit".into()));
        }

        // Estimate all full-frame offscreen layers before the first texture is allocated. A single
        // 4K mask is two RGBA8 MSAA+resolve layers (~330 MiB); twenty shadows are multiple GiB.
        // Failing here lets the caller fall back to the CPU instead of hitting a device OOM.
        let layer_bytes = u64::from(w) * u64::from(h) * 4;
        let fixed_layers = (groups.len() as u64) * 5 + (masks.len() as u64) * 10 + (progressive_plans.len() as u64) * 13;
        let shadow_bytes: u64 = shadow_plans.iter().map(|plan| u64::from(plan.target[0]) * u64::from(plan.target[1]) * 4 * 9).sum();
        let offscreen = layer_bytes.saturating_mul(fixed_layers).saturating_add(shadow_bytes);
        if offscreen > MAX_OFFSCREEN_BYTES {
            return Err(unsupported(
                "offscreen-memory",
                format!("{offscreen} bytes of offscreen layers for {w}×{h} exceeds the {MAX_OFFSCREEN_BYTES}-byte cap"),
            ));
        }

        // Size the frame targets before the instance buffer borrows `self` for the rest of the run.
        let needs_under = groups.iter().any(|group| needs_blend(group.blend));
        self.ensure_target(w, h, needs_under)?;

        // The instance buffer (at least one record: an empty storage binding is not allowed everywhere).
        let bytes: Vec<u8> =
            if instances.is_empty() { bytemuck::bytes_of(&GpuInstance::zeroed()).to_vec() } else { bytemuck::cast_slice(&instances).to_vec() };
        let need = bytes.len() as u64;
        let (owned, bind) = if batch {
            let size = need.next_power_of_two().max(256);
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("instances (batch)"),
                size,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.queue.write_buffer(&buffer, 0, &bytes);
            let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("instances (batch)"),
                layout: &self.instances_layout,
                entries: &[wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() }],
            });
            (buffer, bind)
        } else {
            if self.instances.as_ref().is_none_or(|(_, _, cap)| *cap < need) {
                let size = need.next_power_of_two().max(256);
                let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("instances"),
                    size,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("instances"),
                    layout: &self.instances_layout,
                    entries: &[wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() }],
                });
                self.instances = Some((buffer, bind, size));
            }
            let Some((buffer, bind, _)) = self.instances.as_ref() else {
                return Err(RenderError::Device("the instance buffer was not created".into()));
            };
            self.queue.write_buffer(buffer, 0, &bytes);
            (buffer.clone(), bind.clone())
        };
        // A batch's buffer is not cached on the renderer, so hold it here: the bind group keeps the
        // GPU resource alive on its own, but saying so explicitly beats relying on it.
        let _owned = owned;
        let bind = &bind;

        // Shadow silhouettes get their own instance buffer; the main one holds the frame's shapes.
        let shadow_bind: Option<(wgpu::Buffer, wgpu::BindGroup)> = if shadow_plans.is_empty() && progressive_plans.is_empty() {
            None
        } else {
            let bytes: Vec<u8> = bytemuck::cast_slice(&shadow_instances).to_vec();
            let size = (bytes.len() as u64).next_power_of_two().max(256);
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("shadow instances"),
                size,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.queue.write_buffer(&buffer, 0, &bytes);
            let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("shadow instances"),
                layout: &self.instances_layout,
                entries: &[wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() }],
            });
            Some((buffer, bind))
        };
        // Inner shadows also draw the same shape at zero offset into their mask target.
        let cover_bind: Option<(wgpu::Buffer, wgpu::BindGroup)> = if cover_instances.is_empty() {
            None
        } else {
            let bytes: Vec<u8> = bytemuck::cast_slice(&cover_instances).to_vec();
            let size = (bytes.len() as u64).next_power_of_two().max(256);
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("cover instances"),
                size,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.queue.write_buffer(&buffer, 0, &bytes);
            let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("cover instances"),
                layout: &self.instances_layout,
                entries: &[wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() }],
            });
            Some((buffer, bind))
        };
        let shadow_resources: Vec<ShadowResources> = shadow_plans
            .iter()
            .map(|plan| self.shadow_resources(w, h, plan))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| RenderError::Device("the shadow targets were not created".into()))?;
        let progressive_resources: Vec<ProgressiveResources> = progressive_plans
            .iter()
            .map(|plan| self.progressive_resources(w, h, plan))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| RenderError::Device("the progressive blur targets were not created".into()))?;
        let noise_binds: Vec<(wgpu::Buffer, wgpu::BindGroup)> = noise_plans.iter().map(|plan| self.noise_resources(plan)).collect();
        let texture_binds: Vec<(wgpu::Buffer, wgpu::BindGroup)> = texture_plans.iter().map(|plan| self.texture_resources(plan)).collect();

        // Mesh buffers: one vertex buffer and one index buffer for the whole frame (fresh ones per
        // frame in a batch, like the instance buffer above).
        let mesh_verts: Option<wgpu::Buffer> = if verts.is_empty() {
            None
        } else {
            let bytes = bytemuck::cast_slice(&verts).to_vec();
            let need = bytes.len() as u64;
            let size = need.next_power_of_two().max(256);
            let buffer = if batch {
                self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("mesh vertices (batch)"),
                    size,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                })
            } else {
                if self.mesh_verts.as_ref().is_none_or(|(_, cap)| *cap < need) {
                    let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("mesh vertices"),
                        size,
                        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    self.mesh_verts = Some((buffer, size));
                }
                let Some((buffer, _)) = self.mesh_verts.as_ref() else {
                    return Err(RenderError::Device("the mesh vertex buffer was not created".into()));
                };
                buffer.clone()
            };
            self.queue.write_buffer(&buffer, 0, &bytes);
            Some(buffer)
        };
        let mesh_indices: Option<wgpu::Buffer> = if indices.is_empty() {
            None
        } else {
            let bytes = bytemuck::cast_slice(&indices).to_vec();
            let need = bytes.len() as u64;
            let size = need.next_power_of_two().max(256);
            let buffer = if batch {
                self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("mesh indices (batch)"),
                    size,
                    usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                })
            } else {
                if self.mesh_indices.as_ref().is_none_or(|(_, cap)| *cap < need) {
                    let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("mesh indices"),
                        size,
                        usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    self.mesh_indices = Some((buffer, size));
                }
                let Some((buffer, _)) = self.mesh_indices.as_ref() else {
                    return Err(RenderError::Device("the mesh index buffer was not created".into()));
                };
                buffer.clone()
            };
            self.queue.write_buffer(&buffer, 0, &bytes);
            Some(buffer)
        };

        // Mesh paint records: one storage record per mesh draw, shared by the whole frame. At
        // least one record because an empty storage binding is not portable.
        let paint_bytes: Vec<u8> = if mesh_paint_records.is_empty() {
            bytemuck::bytes_of(&GpuMeshPaint::zeroed()).to_vec()
        } else {
            bytemuck::cast_slice(&mesh_paint_records).to_vec()
        };
        let paint_need = paint_bytes.len() as u64;
        let mesh_paint_bind: wgpu::BindGroup = if batch {
            let size = paint_need.next_power_of_two().max(256);
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("mesh paints (batch)"),
                size,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.queue.write_buffer(&buffer, 0, &paint_bytes);
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("mesh paints (batch)"),
                layout: &self.mesh_paints_layout,
                entries: &[wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() }],
            })
        } else {
            if self.mesh_paints.as_ref().is_none_or(|(_, _, cap)| *cap < paint_need) {
                let size = paint_need.next_power_of_two().max(256);
                let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("mesh paints"),
                    size,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("mesh paints"),
                    layout: &self.mesh_paints_layout,
                    entries: &[wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() }],
                });
                self.mesh_paints = Some((buffer, bind, size));
            }
            let Some((buffer, bind, _)) = self.mesh_paints.as_ref() else {
                return Err(RenderError::Device("the mesh paint buffer was not created".into()));
            };
            self.queue.write_buffer(buffer, 0, &paint_bytes);
            bind.clone()
        };
        let mesh_paint_bind = &mesh_paint_bind;

        // Compile this frame's material programs before the target view is borrowed. A program that
        // cannot run here keeps its slot and says once why; its item then paints nothing, which is
        // the explicit `Unsupported` the plan asks for — not a hole with something else behind it.
        let mut material_pipelines: Vec<Option<wgpu::RenderPipeline>> = Vec::with_capacity(scene.materials.len());
        for program in &scene.materials {
            match self.material_pipeline(program) {
                Ok(pipeline) => material_pipelines.push(Some(pipeline)),
                Err(err) => {
                    if std::env::var_os("FIGCRAFT_RENDER_LOG").is_some() {
                        eprintln!("[material] {}: {err}", program.key);
                    }
                    material_pipelines.push(None);
                }
            }
        }

        let unpadded = w * 4;
        let padded = unpadded.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let Some(target) = self.target.as_ref() else {
            return Err(RenderError::Device("the render target was not created".into()));
        };
        // The first frame of a batch reuses the frame's own readback buffer; every later frame needs
        // its own, because all the copies are recorded before the batch's single submit runs them.
        let readback = if frames.is_empty() {
            target.readback.clone()
        } else {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("readback (batch)"),
                size: u64::from(padded) * u64::from(h),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            })
        };

        let clear = scene.clear;
        let mut profile = Profile::new();
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frame") });
        profile.mark("resources");

        // Shadows first: each silhouette into its own target, then one tent pass per axis (the CPU's blur).
        if let Some((_, bind_shadow)) = shadow_bind.as_ref() {
            for (plan, res) in shadow_plans.iter().zip(&shadow_resources) {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("shadow silhouette"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &res.silhouette_msaa_view,
                        depth_slice: None,
                        resolve_target: Some(&res.silhouette_view),
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &res.globals_bind, &[]);
                pass.set_bind_group(1, bind_shadow, &[]);
                pass.draw(0..6, plan.first..plan.first + plan.count);
                drop(pass);

                if plan.inner
                    && let Some((_, bind_cover)) = cover_bind.as_ref()
                    && let (Some(cover_msaa_view), Some(cover_view)) = (res.cover_msaa_view.as_ref(), res.cover_view.as_ref())
                {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("inner cover"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: cover_msaa_view,
                            depth_slice: None,
                            resolve_target: Some(cover_view),
                            ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(0, &res.globals_bind, &[]);
                    pass.set_bind_group(1, bind_cover, &[]);
                    pass.draw(0..6, plan.cover_first..plan.cover_first + plan.cover_count);
                }
            }
            let blur_passes = shadow_blur_passes();
            for (plan, res) in shadow_plans.iter().zip(&shadow_resources) {
                // One dispatch per pass: a pass writes a texture the next one reads, so they cannot
                // share a pass's usage scope. The workgroup grid follows the blur axis.
                let tw = res.silhouette.width();
                let th = res.silhouette.height();
                // A short kernel is cheaper in the fragment loop: the compute pass pays a dispatch
                // and a shared-memory scan whatever the radius.
                let compute = plan.sigma > 24.0;
                for k in 0..blur_passes.min(2) {
                    if compute {
                        let Some(blur_bind) = res.blur_compute_binds.get(k) else { break };
                        let (gx, gy) = if k == 0 { (tw.div_ceil(256), th) } else { (th.div_ceil(256), tw) };
                        let mut pass =
                            encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("shadow blur"), timestamp_writes: None });
                        pass.set_pipeline(&self.blur_compute);
                        pass.set_bind_group(0, blur_bind, &[]);
                        pass.dispatch_workgroups(gx, gy, 1);
                    } else {
                        let Some(blur_bind) = res.blur_binds.get(k) else { break };
                        let view = if k % 2 == 0 { &res.ping_view } else { &res.pong_view };
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("shadow blur"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        pass.set_pipeline(&self.blur_pipeline);
                        pass.set_bind_group(0, blur_bind, &[]);
                        pass.draw(0..3, 0..1);
                    }
                }
            }
            // Progressive silhouettes: one per node, then each level's two tent passes. The first
            // pass writes the shared ping; every odd pass writes that level's layer.
            for (plan, res) in progressive_plans.iter().zip(&progressive_resources) {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("progressive silhouette"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &res.silhouette_msaa_view,
                        depth_slice: None,
                        resolve_target: Some(&res.silhouette_view),
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &bind_globals, &[]);
                pass.set_bind_group(1, bind_shadow, &[]);
                pass.draw(0..6, plan.first..plan.first + 1);
                drop(pass);
                // The halvings that bring the silhouette down to the chain's resolution.
                for seed in &res.seeds {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("progressive half"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &seed.view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(&self.resample_pipeline);
                    pass.set_bind_group(0, &seed.bind, &[]);
                    pass.draw(0..3, 0..1);
                }
                for (level, binds) in res.blur_binds.iter().enumerate() {
                    for (k, blur_bind) in binds.iter().enumerate() {
                        let view = if k % 2 == 0 { &res.ping_view } else { &res.level_views[level] };
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("progressive blur"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        pass.set_pipeline(&self.blur_pipeline);
                        pass.set_bind_group(0, blur_bind, &[]);
                        pass.draw(0..3, 0..1);
                    }
                }
            }
        }

        profile.mark("offscreen");
        // Group layers are self-contained (no backdrop), so they can all be drawn before the
        // frame pass. Nested groups were appended after their parent, so reverse order prepares
        // children first. Groups never contain a mask (the scene builder refuses that), so the
        // mask resource list stays empty while groups are drawn.
        let mut group_resources: Vec<Option<GroupResources>> = (0..groups.len()).map(|_| None).collect();
        let mut mask_resources: Vec<Option<MaskResources>> = (0..masks.len()).map(|_| None).collect();
        for index in (0..groups.len()).rev() {
            let plan = &groups[index];
            let bounds = if plan.can_use_bounds() { group_target_rect(plan.bounds, (w, h), self.max_side) } else { None };
            let (target_w, target_h, dst, target_origin) = match bounds {
                Some((dst, width, height)) => (width, height, dst, [dst[0], dst[1]]),
                None => (w, h, [0.0, 0.0, w as f32, h as f32], [0.0, 0.0]),
            };
            let Some(layer_target) = self.group_target(target_w, target_h) else {
                return Err(RenderError::Device("the group layer could not be created".into()));
            };
            let group_globals = self.globals_bind(target_w as f32, target_h as f32, target_origin);
            let blend_mode = needs_blend(plan.blend);
            let composite_bind = if blend_mode {
                None
            } else {
                let Some(bind) = self.group_bind(&layer_target.view, plan.opacity, dst) else {
                    return Err(RenderError::Device("the group composite bind group could not be created".into()));
                };
                Some(bind)
            };
            let blend = if blend_mode {
                let Some(under_view) = target.under_view() else {
                    return Err(RenderError::Device("the blend frame snapshot was not created".into()));
                };
                self.blend_bind(&layer_target.view, under_view, plan.opacity, plan.blend)
            } else {
                None
            };
            if blend_mode && blend.is_none() {
                return Err(RenderError::Device("the group blend bind group could not be created".into()));
            }
            self.draw_group(
                &mut encoder,
                &layer_target,
                &plan.cmds,
                &shadow_plans,
                &shadow_resources,
                &noise_plans,
                &progressive_plans,
                &progressive_resources,
                &texture_plans,
                &noise_binds,
                &texture_binds,
                &group_resources,
                &mask_resources,
                &group_globals,
                bind,
                shadow_bind.as_ref().map(|(_, bind)| bind),
                mesh_paint_bind,
            );
            group_resources[index] = Some(GroupResources { _target: layer_target, bind: composite_bind, blend });
        }

        // Mask runs need two layers. Nested masks were appended after their parent too, so build
        // them in reverse; groups inside either layer were already prepared above.
        for index in (0..masks.len()).rev() {
            let plan = &masks[index];
            let Some(content_target) = self.group_target(w, h) else {
                return Err(RenderError::Device("the mask content layer could not be created".into()));
            };
            let Some(mask_target) = self.group_target(w, h) else {
                return Err(RenderError::Device("the mask coverage layer could not be created".into()));
            };
            for (target, cmds) in [(&content_target, &plan.content), (&mask_target, &plan.mask)] {
                self.draw_group(
                    &mut encoder,
                    target,
                    cmds,
                    &shadow_plans,
                    &shadow_resources,
                    &noise_plans,
                    &progressive_plans,
                    &progressive_resources,
                    &texture_plans,
                    &noise_binds,
                    &texture_binds,
                    &group_resources,
                    &mask_resources,
                    &bind_globals,
                    bind,
                    shadow_bind.as_ref().map(|(_, bind)| bind),
                    mesh_paint_bind,
                );
            }
            let Some(bind) = self.mask_bind(&content_target.view, &mask_target.view, plan.kind, plan.aa) else {
                return Err(RenderError::Device("the mask bind group could not be created".into()));
            };
            mask_resources[index] = Some(MaskResources { _content: content_target, _mask: mask_target, bind });
        }

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.msaa_view,
                    depth_slice: None,
                    resolve_target: Some(&target.view),
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(clear.r * clear.a),
                            g: f64::from(clear.g * clear.a),
                            b: f64::from(clear.b * clear.a),
                            a: f64::from(clear.a),
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut bound_shapes = false;
            let mut bound_mesh = false;
            let mut backdrops: Vec<BackdropResources> = Vec::new();
            let mut glass_binds: Vec<(BackdropResources, wgpu::Buffer, wgpu::BindGroup)> = Vec::new();
            let mut material_binds: Vec<(MaterialKeep, wgpu::Buffer, wgpu::BindGroup)> = Vec::new();
            for cmd in &cmds {
                if let Cmd::Glass(index) = *cmd {
                    let plan = glasses.get(index).cloned();
                    let Some(plan) = plan else {
                        continue;
                    };
                    let frost = plan.frost_sigma.max(0.1);
                    let Some(res) = self.backdrop_resources(w, h, frost, &target.view) else {
                        continue;
                    };
                    drop(pass);
                    self.encode_backdrop_chain(&mut encoder, &res, "glass frost");
                    let (glass_uniform, glass_draw) = self.glass_bind(w, h, &plan, &res.pong_view, res.scale > 1);
                    pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("frame (glass)"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &target.msaa_view,
                            depth_slice: None,
                            resolve_target: Some(&target.view),
                            ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(&self.glass_pipeline);
                    pass.set_bind_group(0, &glass_draw, &[]);
                    pass.draw(0..3, 0..1);
                    glass_binds.push((res, glass_uniform, glass_draw));
                    bound_shapes = false;
                    bound_mesh = false;
                    continue;
                }
                if let Cmd::MaterialContent { material, content } = *cmd {
                    let Some(plan) = materials.get(material) else {
                        continue;
                    };
                    let Some(pipeline) = material_pipelines.get(plan.program as usize).and_then(Option::as_ref) else {
                        continue;
                    };
                    let Some(content_target) = group_resources.get(content).and_then(Option::as_ref) else {
                        continue;
                    };
                    // This material reads the node's own rendered content, not the frame under it.
                    // The content layer was drawn before the frame pass; run the CPU's separable
                    // tent over it (radius = document blur × device pixels per document unit) before
                    // the material samples it.
                    let per_doc = (plan.mat[0] * plan.mat[0] + plan.mat[1] * plan.mat[1]).sqrt();
                    // `u.blur` is the document blur radius; the CPU's sigma is radius / 2 and the
                    // tent pass takes `2 sigma`, so the pass radius is the radius in device pixels.
                    // 这里**不能**用 `tent_radius`（它把半径钳在 256）：大缩放下半径上千像素，
                    // 钳住就变成「一块糊、一块清晰」。交给 `blur_content` 按 256 一趟拆级联。
                    let radius = (plan.user[0] * per_doc).max(0.0).round() as u32;
                    let content_view = content_target._target.view.clone();
                    drop(pass);
                    let (view, keep) = if radius == 0 {
                        (content_view.clone(), ContentKeep { _textures: Vec::new(), _buffers: Vec::new(), _view: content_view, _chain: None })
                    } else if let Some((view, keep)) = self.blur_content(&mut encoder, &content_view, w, h, radius) {
                        (view.clone(), keep)
                    } else {
                        (content_view.clone(), ContentKeep { _textures: Vec::new(), _buffers: Vec::new(), _view: content_view, _chain: None })
                    };
                    let (uniform, draw) = self.material_bind(w, h, plan, &view, &view);
                    pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("frame (material content)"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &target.msaa_view,
                            depth_slice: None,
                            resolve_target: Some(&target.view),
                            ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, &draw, &[]);
                    if !plan.clip.is_none() {
                        let [x, y, cw, ch] = plan.clip.0;
                        let (x, y) = (x.max(0.0).round() as u32, y.max(0.0).round() as u32);
                        let cw = (cw.round().max(0.0) as u32).min(w.saturating_sub(x));
                        let ch = (ch.round().max(0.0) as u32).min(h.saturating_sub(y));
                        if cw > 0 && ch > 0 {
                            pass.set_scissor_rect(x, y, cw, ch);
                        }
                    }
                    pass.draw(0..6, 0..1);
                    material_binds.push((MaterialKeep::Content(keep), uniform, draw));
                    bound_shapes = false;
                    bound_mesh = false;
                    continue;
                }
                if let Cmd::Material(index) = *cmd {
                    let Some(plan) = materials.get(index) else {
                        continue;
                    };
                    let Some(pipeline) = material_pipelines.get(plan.program as usize).and_then(Option::as_ref) else {
                        continue;
                    };
                    // The frame so far is the backdrop: this item is not in it, because it is being
                    // drawn right now. That is what makes the whole "cut a hole and composite it
                    // back" step unnecessary — the backdrop a material reads is the one it should
                    // read, and text or a shadow under this node was never removed.
                    //
                    // A material that names `sceneMips` gets the frame with a full mip chain, so a
                    // wide blur is one `textureSampleLevel`, not a tap loop. Everything else keeps
                    // the flat copy it has always read and pays nothing for the chain.
                    let wants_mips = scene.materials.get(plan.program as usize).map_or(false, |program| program.wants_mips);
                    let keep = if wants_mips {
                        let res = self.material_mips(w, h, &target.view);
                        drop(pass);
                        self.encode_material_mips(&mut encoder, &res, "material backdrop mips");
                        MaterialKeep::Mips(res)
                    } else {
                        let Some(res) = self.backdrop_resources(w, h, 0.0, &target.view) else {
                            continue;
                        };
                        drop(pass);
                        self.encode_backdrop_chain(&mut encoder, &res, "material backdrop");
                        MaterialKeep::Chain(res)
                    };
                    let (flat, mips) = match &keep {
                        MaterialKeep::Chain(res) => (&res.pong_view, &res.pong_view),
                        MaterialKeep::Mips(res) => (&res.flat, &res.all),
                        MaterialKeep::Content(_) => unreachable!("the content material has its own branch"),
                    };
                    let (uniform, draw) = self.material_bind(w, h, plan, flat, mips);
                    pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("frame (material)"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &target.msaa_view,
                            depth_slice: None,
                            resolve_target: Some(&target.view),
                            ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, &draw, &[]);
                    // A material inside a clipping container (an auto layout frame clips its
                    // children) is cropped by a scissor on the same quad. The backdrop it reads is
                    // still the whole frame — everything under the node is there — so the only
                    // difference from a true clip is content the container hides being sampled.
                    let scissor = plan.clip;
                    if !scissor.is_none() {
                        let [x, y, cw, ch] = scissor.0;
                        let (x, y) = (x.max(0.0).round() as u32, y.max(0.0).round() as u32);
                        let cw = (cw.round().max(0.0) as u32).min(w.saturating_sub(x));
                        let ch = (ch.round().max(0.0) as u32).min(h.saturating_sub(y));
                        if cw > 0 && ch > 0 {
                            pass.set_scissor_rect(x, y, cw, ch);
                        }
                    }
                    pass.draw(0..6, 0..1);
                    pass.set_scissor_rect(0, 0, w, h);
                    material_binds.push((keep, uniform, draw));
                    bound_shapes = false;
                    bound_mesh = false;
                    continue;
                }
                if let Cmd::Backdrop { first, sigma } = *cmd {
                    // The blur reads what has been drawn so far: close this segment (which resolves
                    // the MSAA target), blur the resolve into a backdrop chain, then resume the pass
                    // over the same samples and show it through the box. A sigma past the scan's
                    // limit is not a special case here: the chain halves until the tent fits.
                    drop(pass);
                    if let Some(res) = self.backdrop_resources(w, h, sigma, &target.view) {
                        self.encode_backdrop_chain(&mut encoder, &res, "backdrop blur");
                        backdrops.push(res);
                    }
                    pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("frame (resumed)"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &target.msaa_view,
                            depth_slice: None,
                            resolve_target: Some(&target.view),
                            ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    if let Some(res) = backdrops.last() {
                        pass.set_pipeline(&self.backdrop_pipeline);
                        pass.set_bind_group(0, &res.draw_bind, &[]);
                        pass.set_bind_group(1, bind, &[]);
                        pass.draw(0..3, first..first + 1);
                    }
                    bound_shapes = false;
                    bound_mesh = false;
                    continue;
                }
                match *cmd {
                    Cmd::Shapes { first, count } => {
                        if !bound_shapes {
                            pass.set_pipeline(&self.pipeline);
                            pass.set_bind_group(0, &bind_globals, &[]);
                            pass.set_bind_group(1, bind, &[]);
                            bound_shapes = true;
                            // A pipeline switch drops the other side's state: the next mesh draw
                            // must bind its own pipeline and buffers again.
                            bound_mesh = false;
                        }
                        pass.draw(0..6, first..first + count);
                    }
                    // Handled above, because it splits the pass.
                    Cmd::Glass(_) | Cmd::Material(_) | Cmd::MaterialContent { .. } => {}
                    Cmd::Mesh { first, count } => {
                        let (Some(vb), Some(ib)) = (mesh_verts.as_ref(), mesh_indices.as_ref()) else {
                            continue;
                        };
                        if !bound_mesh {
                            pass.set_pipeline(&self.mesh_pipeline);
                            pass.set_bind_group(0, &bind_globals, &[]);
                            pass.set_bind_group(1, mesh_paint_bind, &[]);
                            pass.set_vertex_buffer(0, vb.slice(..));
                            pass.set_index_buffer(ib.slice(..), wgpu::IndexFormat::Uint32);
                            bound_mesh = true;
                            bound_shapes = false;
                        }
                        pass.draw_indexed(first..first + count, 0, 0..1);
                    }
                    Cmd::Shadow(index) => {
                        let Some(res) = shadow_resources.get(index) else {
                            continue;
                        };
                        let Some(plan) = shadow_plans.get(index) else {
                            continue;
                        };
                        if plan.cover {
                            let Some(inner_bind) = res.inner_bind.as_ref() else {
                                continue;
                            };
                            pass.set_pipeline(&self.inner_pipeline);
                            pass.set_bind_group(0, &bind_globals, &[]);
                            pass.set_bind_group(1, inner_bind, &[]);
                        } else {
                            pass.set_pipeline(&self.shadow_pipeline);
                            pass.set_bind_group(0, &bind_globals, &[]);
                            pass.set_bind_group(1, &res.draw_bind, &[]);
                        }
                        // The target is `ceil(bounds / scale)` texels and the tint carries where it
                        // lands, so the quad is drawn over the whole frame and the shader maps its
                        // own pixels — a viewport at a negative origin is not portable.
                        pass.draw(0..3, 0..1);
                        bound_shapes = false;
                        bound_mesh = false;
                    }
                    // Handled above, because it splits the pass.
                    Cmd::Backdrop { .. } => {}
                    Cmd::Noise(index) => {
                        let Some((_, noise_bind)) = noise_binds.get(index) else {
                            continue;
                        };
                        let Some(plan) = noise_plans.get(index) else {
                            continue;
                        };
                        pass.set_pipeline(&self.noise_pipeline);
                        pass.set_bind_group(0, noise_bind, &[]);
                        pass.set_bind_group(1, bind, &[]);
                        pass.draw(0..3, plan.first..plan.first + 1);
                        bound_shapes = false;
                        bound_mesh = false;
                    }
                    Cmd::Texture(index) => {
                        let Some((_, texture_bind)) = texture_binds.get(index) else {
                            continue;
                        };
                        let Some(plan) = texture_plans.get(index) else {
                            continue;
                        };
                        pass.set_pipeline(&self.texture_pipeline);
                        pass.set_bind_group(0, texture_bind, &[]);
                        pass.set_bind_group(1, bind, &[]);
                        pass.draw(0..3, plan.first..plan.first + 1);
                        bound_shapes = false;
                        bound_mesh = false;
                    }
                    Cmd::Progressive(index) => {
                        let Some(res) = progressive_resources.get(index) else {
                            continue;
                        };
                        let Some(plan) = progressive_plans.get(index) else {
                            continue;
                        };
                        let Some((_, shadow_bind)) = shadow_bind.as_ref() else {
                            continue;
                        };
                        pass.set_pipeline(&self.progressive_pipeline);
                        pass.set_bind_group(0, &res.bind, &[]);
                        pass.set_bind_group(1, shadow_bind, &[]);
                        pass.draw(0..3, plan.first..plan.first + 1);
                        bound_shapes = false;
                        bound_mesh = false;
                    }
                    Cmd::Group(index) => {
                        let Some(res) = group_resources.get(index).and_then(Option::as_ref) else {
                            continue;
                        };
                        if let Some(blend_bind) = &res.blend {
                            // A blend needs what is already under the layer. Close the pass so
                            // the MSAA target resolves, copy that frame to the snapshot, then
                            // resume over the same samples; the shader replaces every pixel with
                            // the composited result, so no BlendState is needed.
                            drop(pass);
                            let Some((under, _)) = target.under.as_ref() else {
                                return Err(RenderError::Device("the blend frame snapshot was not created".into()));
                            };
                            encoder.copy_texture_to_texture(
                                wgpu::TexelCopyTextureInfo {
                                    texture: &target.resolve,
                                    mip_level: 0,
                                    origin: wgpu::Origin3d::ZERO,
                                    aspect: wgpu::TextureAspect::All,
                                },
                                wgpu::TexelCopyTextureInfo {
                                    texture: under,
                                    mip_level: 0,
                                    origin: wgpu::Origin3d::ZERO,
                                    aspect: wgpu::TextureAspect::All,
                                },
                                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                            );
                            pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                label: Some("frame (blend)"),
                                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                    view: &target.msaa_view,
                                    depth_slice: None,
                                    resolve_target: Some(&target.view),
                                    ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                                })],
                                depth_stencil_attachment: None,
                                timestamp_writes: None,
                                occlusion_query_set: None,
                                multiview_mask: None,
                            });
                            pass.set_pipeline(&self.blend_pipeline);
                            pass.set_bind_group(0, blend_bind, &[]);
                            pass.draw(0..3, 0..1);
                        } else {
                            let Some(bind) = res.bind.as_ref() else {
                                continue;
                            };
                            pass.set_pipeline(&self.composite_pipeline);
                            pass.set_bind_group(0, &bind_globals, &[]);
                            pass.set_bind_group(1, bind, &[]);
                            pass.draw(0..6, 0..1);
                        }
                        bound_shapes = false;
                        bound_mesh = false;
                    }
                    Cmd::Mask(index) => {
                        let Some(res) = mask_resources.get(index).and_then(Option::as_ref) else {
                            continue;
                        };
                        pass.set_pipeline(&self.mask_pipeline);
                        pass.set_bind_group(0, &bind_globals, &[]);
                        pass.set_bind_group(1, &res.bind, &[]);
                        pass.draw(0..3, 0..1);
                        bound_shapes = false;
                        bound_mesh = false;
                    }
                }
            }
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: &target.resolve, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded), rows_per_image: Some(h) },
            },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        profile.mark("encode");
        profile.report();
        frames.push(Frame { encoder, readback, width: w, height: h, padded });
        Ok(())
    }

    /// The batch's one submit, then one poll and one row-by-row copy per frame back into tight RGBA8.
    fn submit_frames(&mut self, frames: Vec<Frame>, scope: wgpu::ErrorScopeGuard) -> Result<Vec<Vec<u8>>, RenderError> {
        let mut commands = Vec::with_capacity(frames.len());
        let mut tails = Vec::with_capacity(frames.len());
        for Frame { encoder, readback, width, height, padded } in frames {
            commands.push(encoder.finish());
            tails.push((readback, width, height, padded));
        }
        let mut profile = Profile::new();
        self.queue.submit(commands);
        profile.mark("submit");

        if let Some(error) = pollster::block_on(scope.pop()) {
            return Err(RenderError::Device(format!("the GPU rejected the frame: {error}")));
        }

        // Start every map before waiting: one fence covers the whole batch.
        let mut channels = Vec::with_capacity(tails.len());
        for (readback, ..) in &tails {
            let (tx, rx) = std::sync::mpsc::channel();
            readback.slice(..).map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
            channels.push(rx);
        }
        let _ = self.device.poll(wgpu::PollType::Wait { submission_index: None, timeout: None });
        profile.mark("readback");

        let mut out = Vec::with_capacity(tails.len());
        for ((readback, w, h, padded), rx) in tails.into_iter().zip(channels) {
            let mapped = rx.recv().ok().and_then(Result::ok);
            if mapped.is_none() {
                return Err(RenderError::Device("the frame could not be read back".into()));
            }
            let slice = readback.slice(..);
            let Ok(view) = slice.get_mapped_range() else {
                return Err(RenderError::Device("the read-back buffer could not be mapped".into()));
            };
            let unpadded = w * 4;
            let mut pixels = Vec::with_capacity((unpadded * h) as usize);
            for row in 0..h {
                let start = (row * padded) as usize;
                pixels.extend_from_slice(&view[start..start + unpadded as usize]);
            }
            drop(view);
            readback.unmap();
            out.push(pixels);
        }
        profile.mark("copy");
        profile.report();
        Ok(out)
    }
}

/// The process-wide renderer, created once. `None` when the machine has no usable adapter — the
/// caller then draws on the CPU and the preference row says why.
pub fn global() -> Option<&'static Mutex<Renderer>> {
    static GLOBAL: OnceLock<Option<Mutex<Renderer>>> = OnceLock::new();
    GLOBAL.get_or_init(|| Renderer::new().map(Mutex::new)).as_ref()
}

/// Draw one frame on the GPU when `effective()` says so; `None` means "draw it on the CPU".
///
/// The scene's own unsupported list, a missing adapter, a lost device and any readback failure all
/// come back as `None`: the canvas then takes its usual path, never an empty or half-drawn frame.
pub fn render_if_gpu(scene: &Scene) -> Option<Vec<u8>> {
    if !crate::prefs::effective().is_gpu() || !scene.is_supported() {
        return None;
    }
    let global = global()?;
    let mut renderer = global.lock().ok()?;
    renderer.render(scene).ok()
}

/// A document subtree at `viewport`, tiled when it is larger than the device's texture limit.
/// `None` when the user chose the CPU, no adapter exists, the frame is unsupported, or an effect
/// reads across tile bounds.
pub fn render_document_if_gpu(doc: &Document, id: NodeId, viewport: &Viewport) -> Option<Vec<u8>> {
    if !crate::prefs::effective().is_gpu() {
        return None;
    }
    let global = global()?;
    let mut renderer = global.lock().ok()?;
    renderer.render_document(doc, id, viewport).ok()
}

/// [`render_document_if_gpu`] with the item-contract materials the front end loaded. This is the
/// export path's way into the same scene the canvas uses: no second material runtime, no
/// whole-page runner.
pub fn render_document_if_gpu_with_materials(
    doc: &Document,
    id: NodeId,
    viewport: &Viewport,
    materials: &doc_scene::Materials,
) -> Option<Vec<u8>> {
    if !crate::prefs::effective().is_gpu() {
        return None;
    }
    let global = global()?;
    let mut renderer = global.lock().ok()?;
    renderer.render_document_with_materials(doc, id, viewport, materials).ok()
}

/// [`render_document_if_gpu_with_materials`] for a multi-layer selection.
pub fn render_selection_if_gpu_with_materials(
    doc: &Document,
    ids: &[NodeId],
    viewport: &Viewport,
    materials: &doc_scene::Materials,
) -> Option<Vec<u8>> {
    if !crate::prefs::effective().is_gpu() {
        return None;
    }
    let global = global()?;
    let mut renderer = global.lock().ok()?;
    renderer.render_selection_with_materials(doc, ids, viewport, materials).ok()
}

/// A document-space matrix as the affine helper `scene` expects, for callers that build scenes.
pub fn affine_of(m: [f32; 6]) -> Affine {
    Affine::new([f64::from(m[0]), f64::from(m[1]), f64::from(m[2]), f64::from(m[3]), f64::from(m[4]), f64::from(m[5])])
}

#[cfg(test)]
mod tests {
    use super::{RENDERER_SHADERS, backdrop_divisor, group_target_rect, tent_radius, wgsl};

    #[test]
    fn group_bounds_snap_to_whole_pixels_and_clamp_to_the_frame() {
        let (rect, w, h) = group_target_rect([10.3, 20.7, 100.2, 50.1], (200, 200), 4096).expect("bounded");
        assert_eq!(rect, [10.0, 20.0, 101.0, 51.0]);
        assert_eq!((w, h), (101, 51));

        let (rect, w, h) = group_target_rect([-20.0, -10.0, 100.0, 100.0], (200, 200), 4096).expect("clamped");
        assert_eq!(rect, [0.0, 0.0, 80.0, 90.0]);
        assert_eq!((w, h), (80, 90));

        assert!(group_target_rect([0.0, 0.0, 0.0, 10.0], (200, 200), 4096).is_none());
    }

    #[test]
    fn a_sigma_becomes_a_tent_radius_of_twice_itself() {
        // The same rule as `fx::tent_blur`: the kernel's half width is `2 sigma`, rounded.
        assert_eq!(tent_radius(0.0), 0);
        assert_eq!(tent_radius(-3.0), 0);
        assert_eq!(tent_radius(f32::NAN), 0);
        assert_eq!(tent_radius(1.0), 2);
        assert_eq!(tent_radius(5.0), 10);
        assert_eq!(tent_radius(5.2), 10);
        assert_eq!(tent_radius(10.0), 20);
        // Wider than the compute shader's scan holds: clamped, and such frames never reach here.
        assert_eq!(tent_radius(1_000.0), 256);
    }

    #[test]
    fn a_sigma_past_the_scan_halves_until_it_fits() {
        // At or below the shader's limit the chain runs on the frame, so every existing frame keeps
        // its exact path. Past it the divisor is the smallest power of two that fits.
        assert_eq!(backdrop_divisor(0.0), 1);
        assert_eq!(backdrop_divisor(f32::NAN), 1);
        assert_eq!(backdrop_divisor(128.0), 1);
        assert_eq!(backdrop_divisor(128.5), 2);
        assert_eq!(backdrop_divisor(256.0), 2);
        assert_eq!(backdrop_divisor(257.0), 4);
        assert_eq!(backdrop_divisor(4_000.0), 32);
        assert_eq!(backdrop_divisor(4_096.0), 32);
        assert_eq!(backdrop_divisor(4_096.1), 64);
    }

    #[test]
    fn every_renderer_shader_is_a_file_in_the_source_tree() {
        // The crate embeds no copy: each name must exist next to the source so a development
        // checkout resolves it, and packaging copies this same list next to the executable.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("shaders");
        for name in RENDERER_SHADERS {
            assert!(dir.join(name).is_file(), "{name} missing from {dir}", dir = dir.display());
            assert!(wgsl(name).is_some(), "loader could not resolve {name}");
        }
    }
}
