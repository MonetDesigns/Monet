//! The GPU renderer's drawing IR.
//!
//! Deliberately plain data with **no wgpu and no `Document` inside**: the document front end
//! ([`crate::doc_scene`]) fills it, a test can fill it by hand, and the renderer only reads it. That
//! separation is what makes the CPU↔GPU diff honest — both sides start from the same `Document` and
//! meet again at pixels, never at this struct.
//!
//! Every node is a **filled shape**. A shape with three fills is three nodes, in Figma's order. Strokes,
//! text, paths, effects, masks and non-normal blending arrive as their own [`Item`] nodes; when a frame
//! uses a shape the CPU draws differently, [`crate::doc_scene`] records an [`Unsupported`] entry and the
//! renderer refuses the whole frame (the caller draws it on the CPU instead).

use figcraft_color::{BlendMode, Color};
use figcraft_doc::NodeId;
use figcraft_geom::Affine;

/// Most stops one gradient may carry in this milestone. The renderer packs them into the instance;
/// a gradient with more stops is a fallback, never a truncated gradient.
pub const MAX_STOPS: usize = 6;

/// Straight (non-premultiplied) sRGB + alpha, 0..=1 — the numbers a `figcraft_color::Color` holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Rgba {
    pub const TRANSPARENT: Self = Self { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };

    pub fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    pub fn from_color(c: Color) -> Self {
        Self { r: c.r, g: c.g, b: c.b, a: c.a }
    }

    /// The bytes the instance buffer holds for a stop: premultiplied, because a gradient is
    /// interpolated in premultiplied space (that is what the CPU's gradient shader does, and mixing
    /// straight colours would light up the transparent end of a fade).
    pub fn premultiplied(self) -> [f32; 4] {
        [self.r * self.a, self.g * self.a, self.b * self.a, self.a]
    }
}

/// The gradient kinds Figma offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GradientKind {
    Linear,
    Radial,
    Angular,
    Diamond,
}

/// One gradient stop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stop {
    /// 0..=1 along the gradient.
    pub at: f32,
    pub color: Rgba,
}

/// A fill.
#[derive(Clone, Debug, PartialEq)]
pub enum Paint {
    Solid(Rgba),
    /// The three Figma handles, in the shape's unit box (0..=1 on both axes): `from` is the start
    /// (the centre for radial/angular/diamond), `to` the end of the main axis, `width` the end of the
    /// secondary axis.
    Gradient {
        kind: GradientKind,
        from: [f32; 2],
        to: [f32; 2],
        width: [f32; 2],
        stops: Vec<Stop>,
    },
}

impl Paint {
    /// A gradient needs two stops to interpolate; one stop paints flat, none paints nothing.
    pub fn normalised(self) -> Option<Self> {
        match self {
            Self::Solid(c) if c.a <= 0.0 => None,
            Self::Solid(c) => Some(Self::Solid(c)),
            Self::Gradient { kind, from, to, width, mut stops } => {
                if stops.is_empty() {
                    return None;
                }
                if stops.len() == 1 {
                    let c = stops.remove(0).color;
                    return (c.a > 0.0).then_some(Self::Solid(c));
                }
                if stops.len() > MAX_STOPS {
                    return None;
                }
                Some(Self::Gradient { kind, from, to, width, stops })
            }
        }
    }
}

/// A device-pixel clip rectangle. `w < 0` means "no clip", the same sentinel the shader tests.
///
/// `radii` are the four corner radii in device pixels (top-left, top-right, bottom-right,
/// bottom-left), zero for a plain rectangle. Only SDF shapes and tessellated meshes read them; a
/// frame that puts another kind of item under a rounded clip is recorded as unsupported.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clip(pub [f32; 4], pub [f32; 4]);

impl Clip {
    pub const NONE: Self = Self([-1.0, -1.0, -1.0, -1.0], [0.0; 4]);

    pub fn is_none(self) -> bool {
        self.0[2] < 0.0
    }

    pub fn has_radii(self) -> bool {
        self.1.iter().any(|r| *r > 0.0)
    }

    pub fn rounded(rect: [f32; 4], radii: [f32; 4]) -> Self {
        Self(rect, radii)
    }

    /// The intersection of this clip and `rect` (`[x, y, w, h]`, device pixels). A rounded clip
    /// cannot be intersected with another rectangle by only moving its bounds, so callers that
    /// keep a rounded clip use [`Clip::intersect_rounded`] instead; this method is the plain-rect
    /// fast path and always returns square corners.
    pub fn intersect(self, rect: [f32; 4]) -> Self {
        if rect[2] <= 0.0 || rect[3] <= 0.0 {
            // An empty rectangle clips everything away; a zero-width clip still discards every
            // fragment, which is exactly "nothing of this subtree shows".
            return Self([rect[0], rect[1], 0.0, 0.0], [0.0; 4]);
        }
        if self.is_none() {
            return Self(rect, [0.0; 4]);
        }
        let x0 = self.0[0].max(rect[0]);
        let y0 = self.0[1].max(rect[1]);
        let x1 = (self.0[0] + self.0[2]).min(rect[0] + rect[2]);
        let y1 = (self.0[1] + self.0[3]).min(rect[1] + rect[3]);
        if x1 <= x0 || y1 <= y0 { Self([x0, y0, 0.0, 0.0], [0.0; 4]) } else { Self([x0, y0, x1 - x0, y1 - y0], [0.0; 4]) }
    }

    /// The exact intersection of a rounded clip with an axis-aligned plain rectangle.
    ///
    /// A rounded rectangle cut by a rectangle is still a rounded rectangle: a corner keeps its
    /// radius only when the cutter contains that corner's whole `r × r` square. If the cutter
    /// crosses any part of the corner arc, the intersection's corner is square, so the radius
    /// becomes zero. This is the one-rounded clip stack used by real documents; it avoids a second
    /// clip texture while remaining pixel-exact for nested `clip: true` frames.
    pub fn intersect_rounded(self, rect: [f32; 4]) -> Self {
        if rect[2] <= 0.0 || rect[3] <= 0.0 {
            return Self([rect[0], rect[1], 0.0, 0.0], [0.0; 4]);
        }
        if self.is_none() {
            return Self(rect, [0.0; 4]);
        }
        if !self.has_radii() {
            return self.intersect(rect);
        }
        let x0 = self.0[0].max(rect[0]);
        let y0 = self.0[1].max(rect[1]);
        let x1 = (self.0[0] + self.0[2]).min(rect[0] + rect[2]);
        let y1 = (self.0[1] + self.0[3]).min(rect[1] + rect[3]);
        if x1 <= x0 || y1 <= y0 {
            return Self([x0, y0, 0.0, 0.0], [0.0; 4]);
        }
        let (left, top, right, bottom) = (self.0[0], self.0[1], self.0[0] + self.0[2], self.0[1] + self.0[3]);
        let (cut_left, cut_top, cut_right, cut_bottom) = (rect[0], rect[1], rect[0] + rect[2], rect[1] + rect[3]);
        let r = self.1;
        let contains = |cx0: f32, cy0: f32, cx1: f32, cy1: f32| {
            cut_left <= cx0 && cut_top <= cy0 && cut_right >= cx1 && cut_bottom >= cy1
        };
        let mut radii = [0.0; 4];
        if contains(left, top, left + r[0], top + r[0]) {
            radii[0] = r[0];
        }
        if contains(right - r[1], top, right, top + r[1]) {
            radii[1] = r[1];
        }
        if contains(right - r[2], bottom - r[2], right, bottom) {
            radii[2] = r[2];
        }
        if contains(left, bottom - r[3], left + r[3], bottom) {
            radii[3] = r[3];
        }
        let limit = 0.5 * (x1 - x0).min(y1 - y0);
        let radii = radii.map(|radius| radius.clamp(0.0, limit));
        Self([x0, y0, x1 - x0, y1 - y0], radii)
    }

    /// Whether `rect` lies wholly inside this rounded clip's straight-edge interior, so clipping
    /// `rect` by this clip changes nothing. A rounded corner is excluded even if `rect` only
    /// overlaps the corner square: the conservative interior is the rect shrunk by the largest
    /// radius on each side. This is the common "capsule inside a rounded toggle" case.
    pub fn contains_plain_rect(self, rect: [f32; 4]) -> bool {
        if self.is_none() {
            return true;
        }
        if rect[2] < 0.0 {
            return false;
        }
        let (x0, y0, x1, y1) = (self.0[0], self.0[1], self.0[0] + self.0[2], self.0[1] + self.0[3]);
        let left = self.1[0].max(self.1[3]);
        let top = self.1[0].max(self.1[1]);
        let right = self.1[1].max(self.1[2]);
        let bottom = self.1[2].max(self.1[3]);
        rect[0] >= x0 + left && rect[1] >= y0 + top && rect[0] + rect[2] <= x1 - right && rect[1] + rect[3] <= y1 - bottom
    }

    /// Whether the whole of `other` is already inside this clip. Used to collapse two rounded clips
    /// only when one is strictly inside the other's straight-edge interior; partial overlaps still
    /// need a real clip stack and are rejected by the caller.
    pub fn contains_clip(self, other: Self) -> bool {
        self.contains_plain_rect(other.0)
    }
}

/// The shape a node's box is filled as.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShapeKind {
    /// A rectangle with independent corner radii, in document units (clamped to half the box by the
    /// front end).
    RoundedRect { radii: [f32; 4] },
    /// A full ellipse in the box.
    Ellipse,
    /// A regular polygon, point up, inscribed in the box's smaller side.
    Polygon { count: u32 },
    /// A regular star, point up, inscribed in the box's smaller side.
    Star { count: u32, inner_ratio: f32 },
}

/// One filled shape in device space.
#[derive(Clone, Debug, PartialEq)]
pub struct ShapeNode {
    /// Local → device pixels, row-major `[a, b, c, d, e, f]`: `x' = a*x + c*y + e`, `y' = b*x + d*y + f`.
    pub mat: [f32; 6],
    /// The shape's box in document units; the local space is `0..=w` × `0..=h`.
    pub size: [f32; 2],
    pub shape: ShapeKind,
    pub paint: Paint,
    pub clip: Clip,
    /// The node's opacity, 0..=1 (fills already fold their own paint opacity in).
    pub opacity: f32,
}

/// A tessellated path in **device pixels** (the document transform is applied when the scene is
/// built, so the shader needs no matrix for these). Used for any fill or stroke the SDF shapes cannot
/// cover: vector networks, booleans, lines, and every stroke.
#[derive(Clone, Debug, PartialEq)]
pub struct MeshNode {
    pub verts: std::sync::Arc<[[f32; 2]]>,
    /// Triangles into `verts`; a non-empty list means at least one triangle.
    pub indices: std::sync::Arc<[u32]>,
    /// The paint, straight sRGB; the renderer premultiplies and folds `opacity` in.
    pub color: Rgba,
    /// A gradient paint evaluated per fragment; `None` paints `color` flat.
    /// A path with a gradient carries the gradient here, and its vertices in **node-local**
    /// coordinates in `local_verts` (the mesh shader evaluates the paint per fragment).
    pub paint: Option<Paint>,
    /// The same triangles as `verts`, before the device transform; present exactly when the paint
    /// is a gradient. The mesh shader needs these to find the gradient's unit box.
    pub local_verts: Option<std::sync::Arc<[[f32; 2]]>>,
    /// The node's box in document units; the gradient's `from`/`to`/`width` handles are expressed
    /// in that box, exactly like an SDF shape's.
    pub size: [f32; 2],
    /// The node's opacity, 0..=1.
    pub opacity: f32,
    pub clip: Clip,
}

impl MeshNode {
    /// A flat-coloured mesh: the legacy path for solid fills, strokes and merged rectangles.
    pub fn solid(verts: std::sync::Arc<[[f32; 2]]>, indices: std::sync::Arc<[u32]>, color: Rgba, opacity: f32, clip: Clip) -> Self {
        Self { verts, indices, color, paint: None, local_verts: None, size: [0.0, 0.0], opacity, clip }
    }

    /// A gradient-painted mesh. `local_verts` are the same vertices before the device transform,
    /// and `size` is the node box the gradient handles live in.
    pub fn painted(
        verts: std::sync::Arc<[[f32; 2]]>,
        indices: std::sync::Arc<[u32]>,
        paint: Paint,
        local_verts: std::sync::Arc<[[f32; 2]]>,
        size: [f32; 2],
        opacity: f32,
        clip: Clip,
    ) -> Self {
        let color = match &paint {
            Paint::Solid(c) => *c,
            Paint::Gradient { .. } => Rgba::new(0.0, 0.0, 0.0, 0.0),
        };
        Self { verts, indices, color, paint: Some(paint), local_verts: Some(local_verts), size, opacity, clip }
    }
}

/// A shadow cast by an SDF shape: the shape's silhouette, offset, blurred and tinted. A drop shadow
/// paints **before** the shape (it sits behind the node); an inner shadow paints **after** the fills
/// and is masked to the shape's own coverage.
///
/// Only shapes whose silhouette is exactly their box outline are eligible (a filled or empty
/// primitive with no stroke); anything else is recorded as unsupported, because the CPU blurs the
/// node's rendered pixels and a box would not be the same alpha.
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowNode {
    /// The caster's box in document units and local → device matrix, like [`ShapeNode`].
    pub mat: [f32; 6],
    pub size: [f32; 2],
    pub shape: ShapeKind,
    /// Offset in **device pixels** (the document offset times the node's device scale).
    pub offset: [f32; 2],
    /// Gaussian-equivalent blur radius in device pixels (the CPU's `radius / 2 * scale`).
    pub sigma: f32,
    /// The tint, straight sRGB (its alpha is the shadow's strength).
    pub color: Rgba,
    pub clip: Clip,
    /// Inside the shape (`InnerShadow`) rather than behind it (`DropShadow`).
    pub inner: bool,
    /// Mask the shadow's tint by the caster's coverage: true for an inner shadow (keep it), and
    /// for a drop shadow that does not show behind the caster (mask it out with `1 - cover`).
    pub cover: bool,
}

/// A two-stop radial gradient carried by a layer blur: the first colour is the inner stop, the
/// second is the outer stop. Centre and radius are device pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlurGradient {
    pub outer: Rgba,
    pub center: [f32; 2],
    pub radius: f32,
}

/// A glass pane: the backdrop under the node's rounded box, bent towards its core and lit at the rim.
/// The renderer blurs the frame under the node (the frost stand-in) and draws this into the frame at
/// the node's Z, before its fills, stroke and children.
#[derive(Clone, Debug, PartialEq)]
pub struct GlassNode {
    pub mat: [f32; 6],
    /// The pane's box in device pixels — the shader measures `frag` against `origin + size * 0.5`.
    pub size: [f32; 2],
    pub shape: ShapeKind,
    pub clip: Clip,
    /// Radius, depth, bevel and refraction in device pixels.
    pub shape_params: [f32; 4],
    /// Dispersion, splay, light angle in degrees, light intensity.
    pub light: [f32; 4],
    /// The box blur sigma used as the frost stand-in, in device pixels.
    pub frost_sigma: f32,
}

/// A layer blur of an SDF box: the box's coverage blurred by the CPU's box approximation and repainted
/// with the box's own fill. Painted in the box's place (the fill is not drawn sharp), before the node's
/// children and stroke, which a blurred layer would have included (this build only takes boxes whose
/// fills are the whole layer).
#[derive(Clone, Debug, PartialEq)]
pub struct LayerBlurNode {
    /// The box in document units and local → device matrix, like [`ShapeNode`].
    pub mat: [f32; 6],
    pub size: [f32; 2],
    pub shape: ShapeKind,
    /// Gaussian-equivalent blur radius in device pixels (the CPU's `radius / 2 * scale`).
    pub sigma: f32,
    /// The fill's inner colour (or its only colour), straight sRGB, its alpha already folded with the
    /// node's opacity.
    pub color: Rgba,
    /// The fill as the shape shader can paint it, used to blur a gradient's own colours rather than
    /// tinting a white silhouette with a per-pixel approximation.
    pub paint: Paint,
    /// The node's opacity, folded into the silhouette when [`Self::gradient`] is set.
    pub opacity: f32,
    /// A radial gradient's outer stop and device-space centre/radius. `None` means a solid tint.
    pub gradient: Option<BlurGradient>,
    pub clip: Clip,
}

/// A progressive layer blur: the box is blurred with a different sigma along a line in its own
/// bounds (`s0` at `start`, `s1` at `end`), the CPU's eight-level weighted mix.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressiveBlurNode {
    /// The box in document units and local → device matrix, like [`ShapeNode`].
    pub mat: [f32; 6],
    pub size: [f32; 2],
    pub shape: ShapeKind,
    /// The two endpoint sigmas in device pixels (the CPU's `radius / 2 * scale`).
    pub s0: f32,
    pub s1: f32,
    /// The ramp endpoints in device pixels, derived from the blur's unit-box points.
    pub start: [f32; 2],
    pub end: [f32; 2],
    /// The CPU's `levels(lo, hi)`; one entry for a degenerate ramp.
    pub levels: Vec<f32>,
    /// The fill, straight sRGB, its alpha already folded with the node's opacity.
    pub color: Rgba,
    pub clip: Clip,
}

/// A background blur: the backdrop under the box, blurred and shown through the box before the
/// node's own fills and children paint over it.
#[derive(Clone, Debug, PartialEq)]
pub struct BackdropNode {
    /// The box in document units and local → device matrix, like [`ShapeNode`].
    pub mat: [f32; 6],
    pub size: [f32; 2],
    pub shape: ShapeKind,
    /// Gaussian-equivalent blur radius in device pixels (the CPU's `radius / 2 * scale`).
    pub sigma: f32,
    pub clip: Clip,
}

/// Which colour rule the grains use: one colour, one of two by the hash's top bit, or a colour per
/// grain from three 16-bit hash fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrainMode {
    Mono,
    Duo,
    Multi,
}

/// A grain layer: `density` of the cells of `cell` (document units) show a colour over the node's
/// own fill, at the fill's alpha (the CPU's `grain::grains`).
#[derive(Clone, Debug, PartialEq)]
pub struct NoiseNode {
    pub mat: [f32; 6],
    pub size: [f32; 2],
    pub shape: ShapeKind,
    pub clip: Clip,
    /// The node id the CPU hashes cells with.
    pub seed: u32,
    pub density: f32,
    /// Cell size in document units (the CPU's twice the grain size).
    pub cell: [f32; 2],
    /// Mono and Duo: the grain colour, straight sRGB.
    pub color: Rgba,
    /// Duo: the other grains' colour, straight sRGB.
    pub secondary: Rgba,
    /// Multi: the grains' alpha; ignored by Mono and Duo.
    pub opacity: f32,
    pub mode: GrainMode,
    /// The fill's alpha (paint × node opacity): the layer alpha the grains ride on.
    pub fill_alpha: f32,
}

/// A texture layer: each destination pixel is replaced by the pixel of the node's own fill at a
/// hashed whole-pixel offset (the CPU's `grain::texture`), so edges turn rough and grainy.
#[derive(Clone, Debug, PartialEq)]
pub struct TextureNode {
    pub mat: [f32; 6],
    pub size: [f32; 2],
    pub shape: ShapeKind,
    pub clip: Clip,
    /// The node id the CPU hashes cells with (XOR 0x7E57).
    pub seed: u32,
    /// Scatter distance in device pixels (the CPU's `radius * scale`, clamped to 2048).
    pub radius: f32,
    /// The CPU's `clip_to_shape`: multiply the result by the layer alpha at the destination.
    pub clip_to_shape: bool,
    /// Cell size in document units (twice the texture size).
    pub cell: [f32; 2],
    /// The fill colour, straight sRGB; the shader premultiplies it by its own alpha and coverage.
    pub fill: Rgba,
}

/// A group whose children are composited into a bounded layer and then painted at `opacity`.
///
/// This is the painter's-order escape hatch for a group that cannot be flattened onto one leaf:
/// the children draw into a transparent target clipped to [`GroupNode::bounds`], and one composite
/// multiplies the layer alpha exactly once at the group's Z position. The layer content must not
/// read the backdrop (no background blur), because there is no document behind a group target.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupNode {
    pub items: Vec<Item>,
    /// The group's alpha, straight (not folded into the children).
    pub opacity: f32,
    /// How the resolved layer composits over the frame. `Normal`/`PassThrough` is plain
    /// source-over; the other modes read the frame under the layer and blend in `blend.wgsl`.
    pub blend: BlendMode,
    /// Device-pixel bounds of everything the group paints, including effect reach. The composite
    /// target is clipped to this box; it is not a full-frame isolation layer.
    pub bounds: [f32; 4],
}

/// One external `.wgsl` material, drawn **where the node is**.
///
/// The frame drawn so far is the shader's backdrop and the shader's own pixels land in the node's
/// quad — in the node's transform, at the node's place in the painter's order. Nothing is punched
/// out of the frame and nothing is re-composited afterwards: when this item runs, the frame already
/// holds exactly what lies under the node and not the node itself, which is the backdrop a material
/// wants.
#[derive(Clone, Debug, PartialEq)]
pub struct MaterialNode {
    /// Node-local device pixels → the frame (rotation included).
    pub mat: [f32; 6],
    /// The node's box in the matrix's local units — the same units `mat` consumes, so `mat * (size)`
    /// is the far corner in device pixels.
    pub size: [f32; 2],
    pub clip: Clip,
    /// Index into [`Scene::materials`].
    pub program: u32,
    /// 这份材质自己的控件值，**按 `@fx param` 的声明顺序**、每四个装一个 `vec4`，材质在
    /// `host.user0..user3` 里读。装的是界面上的原始值（滑杆读到的那个数），缩放（`v/100` 之类）
    /// 由材质自己写——item 契约不猜任何材质的量纲。
    pub user: [f32; 16],
    /// 这个材质会画出自己的框外多少（文档 px，四边等量）。Figma 的顶点阶段就是这么做的：
    /// `ROUNDED_RECTANGLE_BLUR` 把 quad 四边各外扩 `blurRadius` 才不会被框切掉。
    /// host 只负责把 quad 撑开，撑多少由材质自己声明（`// @fx expand u.blur …`）。
    pub expand: f32,
    /// 节点自己的圆角半径，文档单位，顺序 `[tl, tr, br, bl]`。材质拿到的是**节点形状**，
    /// 不只是外接框：背景模糊的覆盖、glass 的圆角边缘都不能再靠“矩形”猜。
    pub corners: [f32; 4],
}

/// One material program a scene draws. `source` is the material's own WGSL; the host adds the
/// preamble that hands it `uv`, the backdrop and its parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterialProgram {
    /// Stable identity, so the renderer compiles each file once (the path, today).
    pub key: String,
    pub source: String,
    /// 源码里是否读了 `sceneMips`。只有这种材质才需要每帧建一条 backdrop mip 链；
    /// 其余材质仍拿一张平的拷贝，不为一句话付整条链的代价。
    pub wants_mips: bool,
    /// 源码里是否读了 `contentMips`。这种材质读的是节点自己的内容层（Isolated），
    /// host 会先把它渲进离屏 target，再把这张图的 mip 链绑到 binding 3。
    pub wants_content: bool,
}

/// One thing to draw, in painter's order: an SDF shape, a tessellated path, a shadow, a layer blur,
/// a background blur, a mono grain layer, a texture layer or an external material.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Shape(ShapeNode),
    Mesh(MeshNode),
    Shadow(ShadowNode),
    Blur(LayerBlurNode),
    Glass(GlassNode),
    ProgressiveBlur(ProgressiveBlurNode),
    Backdrop(BackdropNode),
    Noise(NoiseNode),
    Texture(TextureNode),
    Group(GroupNode),
    Mask(MaskNode),
    Material(MaterialNode),
    /// A material whose shader reads the node's **own** rendered content (its fill, children and
    /// stroke) instead of the frame under it. The content is drawn into an offscreen layer first;
    /// the material then samples that layer with a mip chain. This is the Isolated channel.
    MaterialContent { material: MaterialNode, content: Box<GroupNode> },
}

impl Item {
    /// Device-pixel bounds this item can touch, including blur/shadow reach and clipped by its own
    /// clip. `None` means the item is entirely clipped away. These bounds size a group's composite
    /// target; a little extra is harmless, a missing pixel is not.
    pub fn bounds(&self) -> Option<[f32; 4]> {
        match self {
            Item::Shape(shape) => clipped(mapped_box(shape.mat, shape.size), shape.clip),
            Item::Mesh(mesh) => clipped(mesh_box(mesh), mesh.clip),
            Item::Shadow(shadow) => {
                let mut b = mapped_box(shadow.mat, shadow.size);
                b[0] += shadow.offset[0];
                b[1] += shadow.offset[1];
                inflate(b, shadow.sigma * 3.0 + 1.0).and_then(|b| clipped(b, shadow.clip))
            }
            Item::Blur(blur) => inflate(mapped_box(blur.mat, blur.size), blur.sigma * 3.0 + 1.0).and_then(|b| clipped(b, blur.clip)),
            Item::Glass(glass) => clipped(mapped_box(glass.mat, glass.size), glass.clip),
            Item::ProgressiveBlur(blur) => {
                inflate(mapped_box(blur.mat, blur.size), blur.s0.max(blur.s1) * 3.0 + 1.0).and_then(|b| clipped(b, blur.clip))
            }
            Item::Backdrop(backdrop) => clipped(mapped_box(backdrop.mat, backdrop.size), backdrop.clip),
            Item::Noise(noise) => clipped(mapped_box(noise.mat, noise.size), noise.clip),
            Item::Texture(texture) => clipped(mapped_box(texture.mat, texture.size), texture.clip),
            Item::Group(group) => {
                if group.bounds[2] <= 0.0 || group.bounds[3] <= 0.0 { None } else { Some(group.bounds) }
            }
            Item::Mask(mask) => union_optional(items_bounds(&mask.content), items_bounds(&mask.mask)),
            Item::Material(material) => clipped(mapped_box(material.mat, material.size), material.clip),
            Item::MaterialContent { material, .. } => clipped(mapped_box(material.mat, material.size), material.clip),
        }
    }
}

/// The union of all items' bounds. An empty item list has no bounds.
pub fn items_bounds(items: &[Item]) -> Option<[f32; 4]> {
    items.iter().filter_map(Item::bounds).reduce(union)
}

/// One item moved by `(-dx, -dy)` in device space, for [`Scene::cropped`]. Document-space fields
/// (box sizes, gradient handles, `local_verts`) are untouched; only things already in device pixels
/// move.
fn shifted(item: &Item, dx: f32, dy: f32) -> Item {
    let clip = |c: Clip| shifted_clip(c, dx, dy);
    match item {
        Item::Shape(s) => {
            let mut s = s.clone();
            s.mat[4] -= dx;
            s.mat[5] -= dy;
            s.clip = clip(s.clip);
            Item::Shape(s)
        }
        Item::Mesh(m) => {
            let mut m = m.clone();
            m.verts = m.verts.iter().map(|[x, y]| [x - dx, y - dy]).collect::<Vec<_>>().into();
            m.clip = clip(m.clip);
            Item::Mesh(m)
        }
        Item::Glass(g) => {
            let mut g = g.clone();
            g.mat[4] -= dx;
            g.mat[5] -= dy;
            g.clip = clip(g.clip);
            Item::Glass(g)
        }
        Item::Shadow(s) => {
            let mut s = s.clone();
            s.mat[4] -= dx;
            s.mat[5] -= dy;
            s.clip = clip(s.clip);
            Item::Shadow(s)
        }
        Item::Blur(b) => {
            let mut b = b.clone();
            b.mat[4] -= dx;
            b.mat[5] -= dy;
            b.clip = clip(b.clip);
            Item::Blur(b)
        }
        Item::ProgressiveBlur(b) => {
            let mut b = b.clone();
            b.mat[4] -= dx;
            b.mat[5] -= dy;
            b.start = [b.start[0] - dx, b.start[1] - dy];
            b.end = [b.end[0] - dx, b.end[1] - dy];
            b.clip = clip(b.clip);
            Item::ProgressiveBlur(b)
        }
        Item::Backdrop(b) => {
            let mut b = b.clone();
            b.mat[4] -= dx;
            b.mat[5] -= dy;
            b.clip = clip(b.clip);
            Item::Backdrop(b)
        }
        Item::Noise(n) => {
            let mut n = n.clone();
            n.mat[4] -= dx;
            n.mat[5] -= dy;
            n.clip = clip(n.clip);
            Item::Noise(n)
        }
        Item::Texture(t) => {
            let mut t = t.clone();
            t.mat[4] -= dx;
            t.mat[5] -= dy;
            t.clip = clip(t.clip);
            Item::Texture(t)
        }
        Item::Group(g) => {
            let mut g = g.clone();
            g.bounds = [g.bounds[0] - dx, g.bounds[1] - dy, g.bounds[2], g.bounds[3]];
            g.items = g.items.iter().map(|i| shifted(i, dx, dy)).collect();
            Item::Group(g)
        }
        Item::Mask(m) => {
            let mut m = m.clone();
            m.content = m.content.iter().map(|i| shifted(i, dx, dy)).collect();
            m.mask = m.mask.iter().map(|i| shifted(i, dx, dy)).collect();
            Item::Mask(m)
        }
        Item::Material(m) => {
            let mut m = m.clone();
            m.mat[4] -= dx;
            m.mat[5] -= dy;
            m.clip = clip(m.clip);
            Item::Material(m)
        }
        Item::MaterialContent { material, content } => {
            let mut material = material.clone();
            material.mat[4] -= dx;
            material.mat[5] -= dy;
            material.clip = clip(material.clip);
            let mut content = content.clone();
            content.bounds = [content.bounds[0] - dx, content.bounds[1] - dy, content.bounds[2], content.bounds[3]];
            content.items = content.items.iter().map(|i| shifted(i, dx, dy)).collect();
            Item::MaterialContent { material, content }
        }
    }
}

/// `Clip::NONE` is the sentinel `[-1, -1, -1, -1]`; subtracting from it would turn "no clip" into a
/// real rectangle far off screen.
fn shifted_clip(clip: Clip, dx: f32, dy: f32) -> Clip {
    if clip.is_none() {
        return clip;
    }
    Clip([clip.0[0] - dx, clip.0[1] - dy, clip.0[2], clip.0[3]], clip.1)
}

fn mapped_box(mat: [f32; 6], size: [f32; 2]) -> [f32; 4] {
    let corners = [[0.0, 0.0], [size[0], 0.0], [size[0], size[1],], [0.0, size[1]]];
    let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for [x, y] in corners {
        let px = mat[0] * x + mat[2] * y + mat[4];
        let py = mat[1] * x + mat[3] * y + mat[5];
        x0 = x0.min(px);
        y0 = y0.min(py);
        x1 = x1.max(px);
        y1 = y1.max(py);
    }
    [x0, y0, x1 - x0, y1 - y0]
}

fn mesh_box(mesh: &MeshNode) -> [f32; 4] {
    let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for [x, y] in mesh.verts.iter().copied() {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    [x0, y0, x1 - x0, y1 - y0]
}

fn inflate(b: [f32; 4], by: f32) -> Option<[f32; 4]> {
    if b[2] <= 0.0 || b[3] <= 0.0 || !by.is_finite() {
        return None;
    }
    Some([b[0] - by, b[1] - by, b[2] + 2.0 * by, b[3] + 2.0 * by])
}

fn clipped(b: [f32; 4], clip: Clip) -> Option<[f32; 4]> {
    if clip.is_none() {
        return if b[2] > 0.0 && b[3] > 0.0 { Some(b) } else { None };
    }
    if clip.0[2] <= 0.0 || clip.0[3] <= 0.0 {
        return None;
    }
    let x0 = b[0].max(clip.0[0]);
    let y0 = b[1].max(clip.0[1]);
    let x1 = (b[0] + b[2]).min(clip.0[0] + clip.0[2]);
    let y1 = (b[1] + b[3]).min(clip.0[1] + clip.0[3]);
    if x1 <= x0 || y1 <= y0 { None } else { Some([x0, y0, x1 - x0, y1 - y0]) }
}

fn union(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let x0 = a[0].min(b[0]);
    let y0 = a[1].min(b[1]);
    let x1 = (a[0] + a[2]).max(b[0] + b[2]);
    let y1 = (a[1] + a[3]).max(b[1] + b[3]);
    [x0, y0, x1 - x0, y1 - y0]
}

fn union_optional(a: Option<[f32; 4]>, b: Option<[f32; 4]>) -> Option<[f32; 4]> {
    match (a, b) {
        (Some(a), Some(b)) => Some(union(a, b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

/// How a mask layer's pixels turn into coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaskKind {
    Alpha,
    Luminance,
}

/// AA policy for a mask run. `Aaa` keeps the rendered mask's fractional edge coverage; `Binary`
/// snaps it at 0.5, matching a hard mask whose edge is a shape, not a soft alpha ramp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaskAa {
    Aaa,
    Binary,
}

/// A mask run: the siblings after a mask node, clipped through the mask layer's alpha or
/// luminance. Both sides are already full scenes; the renderer draws each into its own layer and
/// composites the content through the mask once.
#[derive(Clone, Debug, PartialEq)]
pub struct MaskNode {
    pub content: Vec<Item>,
    pub mask: Vec<Item>,
    pub kind: MaskKind,
    pub aa: MaskAa,
}

/// The explicit painter's-order key. `order` is assigned once, in pre-order, and is never re-sorted:
/// tile culling, batching and caching must preserve it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ZKey {
    pub order: u64,
    pub depth: u16,
    /// Index within the parent list, for diagnostics only.
    pub child: u16,
}

/// One node in the painter's-order tree. A group is a `Composite` pass at its own `ZKey`, not a
/// scene-level isolation layer: its children stay in the same tree and execute in the same tile
/// command stream, then the group composites once at that Z (the Figma `COMPOSITE_TILE` model).
#[derive(Clone, Debug, PartialEq)]
pub struct PaintNode {
    pub z: ZKey,
    /// The enclosing composite/mask pass, if any. The tree is still the authority; this is the
    /// flattened back-pointer that lets cache and diagnostics walk provenance without re-searching
    /// nested `children` vectors. Root nodes have `None`.
    pub parent: Option<ZKey>,
    /// The document node that produced this draw/pass, when the front end recorded it. Hand-built
    /// test scenes may leave it `None`; `doc_scene` fills it so a pass can be traced back to the
    /// left-panel layer that owns it.
    pub source: Option<NodeId>,
    pub kind: PaintKind,
}

/// A leaf draw, or a tile-local composite/mask pass with its children. `Item::Group`/`Item::Mask`
/// never appear as leaves; they become `Composite`/`Mask` so the pass boundary is explicit.
#[derive(Clone, Debug, PartialEq)]
pub enum PaintKind {
    Draw(Item),
    Composite(CompositePlan),
    Mask(MaskPlan),
}

/// A group's composite pass: children paint into the current tile's composite target, then the
/// completed target is multiplied by `opacity` once and source-overed back at this `ZKey`.
#[derive(Clone, Debug, PartialEq)]
pub struct CompositePlan {
    pub opacity: f32,
    pub blend: BlendMode,
    pub children: Vec<PaintNode>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MaskPlan {
    pub kind: MaskKind,
    pub aa: MaskAa,
    pub content: Vec<PaintNode>,
    pub mask: Vec<PaintNode>,
}

#[derive(Default)]
struct PaintTreeBuilder {
    next_order: u64,
}

impl PaintTreeBuilder {
    fn next_key(&mut self, depth: u16, child: usize) -> ZKey {
        let order = self.next_order;
        self.next_order += 1;
        ZKey { order, depth, child: u16::try_from(child).unwrap_or(u16::MAX) }
    }

    fn build(&mut self, items: &[Item], sources: &[Option<NodeId>], depth: u16, parent: Option<ZKey>) -> Vec<PaintNode> {
        items
            .iter()
            .enumerate()
            .map(|(child, item)| {
                let z = self.next_key(depth, child);
                let source = sources.get(child).copied().flatten();
                let child_depth = depth.saturating_add(1);
                match item {
                    Item::Group(group) => {
                        let children = self.build(&group.items, &[], child_depth, Some(z));
                        PaintNode { z, parent, source, kind: PaintKind::Composite(CompositePlan { opacity: group.opacity, blend: group.blend, children }) }
                    }
                    Item::Mask(mask) => {
                        let content = self.build(&mask.content, &[], child_depth, Some(z));
                        let mask_items = self.build(&mask.mask, &[], child_depth, Some(z));
                        PaintNode { z, parent, source, kind: PaintKind::Mask(MaskPlan { kind: mask.kind, aa: mask.aa, content, mask: mask_items }) }
                    }
                    draw => PaintNode { z, parent, source, kind: PaintKind::Draw(draw.clone()) },
                }
            })
            .collect()
    }
}

fn items_from_paint_nodes(nodes: &[PaintNode]) -> Vec<Item> {
    nodes
        .iter()
        .map(|node| match &node.kind {
            PaintKind::Draw(item) => item.clone(),
            PaintKind::Composite(composite) => {
                Item::Group({
                    let items = items_from_paint_nodes(&composite.children);
                    let bounds = items_bounds(&items).unwrap_or([0.0, 0.0, 0.0, 0.0]);
                    GroupNode { items, opacity: composite.opacity, blend: composite.blend, bounds }
                })
            }
            PaintKind::Mask(mask) => {
                Item::Mask(MaskNode { content: items_from_paint_nodes(&mask.content), mask: items_from_paint_nodes(&mask.mask), kind: mask.kind, aa: mask.aa })
            }
        })
        .collect()
}

fn collect_z_keys(nodes: &[PaintNode], out: &mut Vec<ZKey>) {
    for node in nodes {
        out.push(node.z);
        match &node.kind {
            PaintKind::Draw(_) => {}
            PaintKind::Composite(composite) => collect_z_keys(&composite.children, out),
            PaintKind::Mask(mask) => {
                collect_z_keys(&mask.content, out);
                collect_z_keys(&mask.mask, out);
            }
        }
    }
}

/// A feature this milestone cannot draw. Its presence sends the **whole frame** to the CPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsupported {
    /// A short stable key, e.g. `"stroke"`, `"effect"`, `"text"`.
    pub feature: &'static str,
    /// Where and why, for the log and the tests.
    pub detail: String,
}

fn count_items(items: &[Item], pred: &dyn Fn(&Item) -> bool) -> usize {
    let mut count = 0;
    for item in items {
        if pred(item) {
            count += 1;
        }
        match item {
            Item::Group(group) => count += count_items(&group.items, pred),
            Item::MaterialContent { content, .. } => count += count_items(&content.items, pred),
            Item::Mask(mask) => {
                count += count_items(&mask.content, pred);
                count += count_items(&mask.mask, pred);
            }
            _ => {}
        }
    }
    count
}

/// A frame to draw: size, background, draw items and the list of things it cannot draw.
#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub width: u32,
    pub height: u32,
    /// The background, straight (non-premultiplied) sRGB.
    pub clear: Rgba,
    /// The old painter's-order list. Z0 keeps it as the authoritative adapter; the renderer still
    /// consumes it until the tile executor switches to `root`.
    pub items: Vec<Item>,
    /// One entry per `items` element: the document node that emitted it. The front end fills this
    /// while walking; hand-built scenes may leave entries `None`.
    pub(crate) item_nodes: Vec<Option<NodeId>>,
    /// The node the front end is currently emitting. `push_*` copies it into `item_nodes`.
    pub(crate) current_node: Option<NodeId>,
    /// The document Z order, carried explicitly: pre-order keys and composite/mask pass boundaries.
    /// `rebuild_paint_tree` fills this from `items`; tile/batch code must preserve it.
    pub root: Vec<PaintNode>,
    /// Non-zero when this scene is a **tile**: it carries that many pixels of its neighbours around
    /// the visible frame. Effects that read the frame's own pixels (backdrop, glass frost,
    /// progressive blur) may then reach that far past the tile edge; a shadow or a layer blur
    /// rebuilds its caster's silhouette instead, so it is bounded by [`Self::frame`].
    pub tile_bleed: u32,
    /// Where this scene's top-left pixel sits in the frame it was cropped from, in device pixels.
    /// Zero for a whole frame. A tile's shadows bound their targets to the frame through this, so a
    /// tile edge is never a reason for a shadow to stop — but the frame's own edge still is, exactly
    /// as it is in the whole-frame render.
    pub tile_window: [i32; 2],
    /// The size of the frame this scene is a window into; `(width, height)` for a whole frame.
    pub frame: [u32; 2],
    /// The external material programs this scene draws; [`Item::Material::program`] indexes it.
    pub materials: Vec<MaterialProgram>,
    unsupported: Vec<Unsupported>,
}

impl Scene {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            clear: Rgba::TRANSPARENT,
            items: Vec::new(),
            item_nodes: Vec::new(),
            current_node: None,
            root: Vec::new(),
            tile_bleed: 0,
            tile_window: [0, 0],
            frame: [width, height],
            materials: Vec::new(),
            unsupported: Vec::new(),
        }
    }

    pub fn with_clear(width: u32, height: u32, clear: Rgba) -> Self {
        Self {
            width,
            height,
            clear,
            items: Vec::new(),
            item_nodes: Vec::new(),
            current_node: None,
            root: Vec::new(),
            tile_bleed: 0,
            tile_window: [0, 0],
            frame: [width, height],
            materials: Vec::new(),
            unsupported: Vec::new(),
        }
    }

    /// Intern a material program, returning the index a [`Item::Material`] carries. One compiled
    /// pipeline per key, so a document that binds the same file twice pays for it once.
    pub fn material(&mut self, key: impl Into<String>, source: impl Into<String>) -> u32 {
        let key = key.into();
        if let Some(i) = self.materials.iter().position(|p| p.key == key) {
            return i as u32;
        }
        let source: String = source.into();
        self.materials.push(MaterialProgram {
            key,
            wants_mips: source.contains("sceneMips"),
            wants_content: source.contains("contentTex"),
            source,
        });
        (self.materials.len() - 1) as u32
    }

    /// Rebuild the explicit Z tree from `items`. The order is the document/layer-list order; no
    /// sorting happens here.
    pub fn rebuild_paint_tree(&mut self) {
        let mut builder = PaintTreeBuilder::default();
        self.root = builder.build(&self.items, &self.item_nodes, 0, None);
    }

    /// A view of this scene cropped to `width` × `height` at `(x, y)` in device pixels, with that
    /// corner moved to `(0, 0)`.
    ///
    /// The architecture builds a scene **once** per frame and lets tiles crop it; rebuilding the
    /// document per tile multiplied the build cost by the tile count and gave every tile its own
    /// node identities. Only device-space coordinates move: local boxes, gradient handles and mesh
    /// `local_verts` stay in document units and are not touched. Items whose bounds miss the crop
    /// entirely are dropped, because the target could not show them anyway.
    pub fn cropped(&self, x: u32, y: u32, width: u32, height: u32) -> Self {
        let dx = x as f32;
        let dy = y as f32;
        let (w, h) = (width as f32, height as f32);
        let mut out = Self {
            width,
            height,
            clear: self.clear,
            items: Vec::with_capacity(self.items.len()),
            item_nodes: Vec::with_capacity(self.item_nodes.len()),
            current_node: self.current_node,
            root: Vec::new(),
            tile_bleed: self.tile_bleed,
            tile_window: [self.tile_window[0] + x as i32, self.tile_window[1] + y as i32],
            frame: self.frame,
            materials: self.materials.clone(),
            unsupported: self.unsupported.clone(),
        };
        for (item, node) in self.items.iter().zip(&self.item_nodes) {
            let item = shifted(item, dx, dy);
            let Some(bounds) = item.bounds() else { continue };
            let visible = bounds[0] < w && bounds[1] < h && bounds[0] + bounds[2] > 0.0 && bounds[1] + bounds[3] > 0.0;
            if !visible {
                continue;
            }
            out.items.push(item);
            out.item_nodes.push(*node);
        }
        out.rebuild_paint_tree();
        out
    }

    /// The old `items` view, reconstructed from the Z tree. Z0 uses this to prove the adapter is a
    /// lossless round trip before the renderer switches over.
    pub fn items_from_paint_tree(&self) -> Vec<Item> {
        items_from_paint_nodes(&self.root)
    }

    /// Pre-order `ZKey`s; strictly increasing when the tree is valid.
    pub fn paint_order(&self) -> Vec<ZKey> {
        let mut out = Vec::new();
        collect_z_keys(&self.root, &mut out);
        out
    }

    /// Collapse a run of consecutive, same-paint, axis-aligned plain rectangles that **abut** along an
    /// edge. Two separate SDF rectangles each return partial coverage on the shared pixel; source-over
    /// then leaves `1 - (1-a)(1-b)` instead of full coverage, a one-pixel seam at fractional zoom.
    /// Painting the union once has no internal edge, matching the CPU's merged fill.
    ///
    /// A union that is still a rectangle stays an SDF shape. Anything else — an L, a cross, a frame
    /// with a hole, unequal spans — becomes one tessellated mesh so the internal edges disappear too.
    /// Rects join only through another rect of the same run; a gap, a positive-area overlap, a
    /// different paint, clip or opacity, or any item in between ends the run and keeps painter's
    /// order.
    pub fn merge_adjacent_plain_rectangles(&mut self) {
        const EPS: f32 = 1e-3;
        /// A compressed union grid is `cols * rows` cells. A staircase of thin rectangles can
        /// otherwise allocate hundreds of millions of cells; past this cap the run stays unmerged
        /// (the seam is preferable to an OOM).
        const MAX_UNION_CELLS: usize = 1 << 20;

        fn plain(shape: &ShapeNode) -> Option<([f32; 4], Rgba)> {
            let ShapeKind::RoundedRect { radii } = shape.shape else { return None };
            let Paint::Solid(color) = &shape.paint else { return None };
            if radii.iter().any(|r| *r > 0.0) || shape.opacity < 0.999 || color.a < 0.999 {
                return None;
            }
            // A shear is dropped when the union is rebuilt as an axis-aligned box. An absolute
            // epsilon is meaningless for tall boxes: 0.0008 on a 20,000px rectangle moves its
            // bottom edge by 16px. Bound the actual displacement over the whole box instead.
            let shear = shape.mat[1].abs() * shape.size[0] + shape.mat[2].abs() * shape.size[1];
            if shear > 0.5 {
                return None;
            }
            let (sx, sy) = (shape.mat[0], shape.mat[3]);
            if sx <= 0.0 || sy <= 0.0 {
                return None;
            }
            let rect = [shape.mat[4], shape.mat[5], shape.size[0] * sx, shape.size[1] * sy];
            (rect[2] > 0.0 && rect[3] > 0.0 && rect.iter().all(|v| v.is_finite())).then_some((rect, *color))
        }

        fn overlap(a: [f32; 4], b: [f32; 4]) -> (f32, f32) {
            let w = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
            let h = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
            (w, h)
        }

        /// Touches along one edge with a positive-length shared span. A corner-only touch does not
        /// count, and a positive-area overlap is rejected separately: compositing two translucent
        /// copies over each other must stay two paints.
        fn abuts(a: [f32; 4], b: [f32; 4]) -> bool {
            let (w, h) = overlap(a, b);
            let x_touch = (a[0] + a[2] - b[0]).abs() <= EPS || (b[0] + b[2] - a[0]).abs() <= EPS;
            let y_touch = (a[1] + a[3] - b[1]).abs() <= EPS || (b[1] + b[3] - a[1]).abs() <= EPS;
            (x_touch && h > EPS) || (y_touch && w > EPS)
        }

        fn overlaps(a: [f32; 4], b: [f32; 4]) -> bool {
            let (w, h) = overlap(a, b);
            w > EPS && h > EPS
        }

        fn edges(mut values: Vec<f32>) -> Vec<f32> {
            values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            values.dedup_by(|a, b| (*a - *b).abs() <= EPS);
            values
        }

        /// The rectilinear union on a compressed grid. `covered` is row-major over `xs × ys` cells.
        struct Union {
            xs: Vec<f32>,
            ys: Vec<f32>,
            covered: Vec<bool>,
        }

        impl Union {
            fn new(rects: &[[f32; 4]]) -> Option<Self> {
                let xs = edges(rects.iter().flat_map(|r| [r[0], r[0] + r[2]]).collect());
                let ys = edges(rects.iter().flat_map(|r| [r[1], r[1] + r[3]]).collect());
                let cols = xs.len().checked_sub(1)?;
                let rows = ys.len().checked_sub(1)?;
                // Both axes are compressed edge lists, so this is the exact allocation size; reject
                // before `vec![false; ...]` can overflow or exhaust memory.
                if cols.checked_mul(rows)? > MAX_UNION_CELLS {
                    return None;
                }
                let mut covered = vec![false; cols * rows];
                for r in rects {
                    // Every rect edge is in `xs`/`ys`; the cell range inside it is a contiguous slab.
                    let x0 = xs.partition_point(|v| *v < r[0] - EPS);
                    let x1 = (xs.partition_point(|v| *v <= r[0] + r[2] + EPS) - 1).min(cols);
                    let y0 = ys.partition_point(|v| *v < r[1] - EPS);
                    let y1 = (ys.partition_point(|v| *v <= r[1] + r[3] + EPS) - 1).min(rows);
                    for row in y0..y1 {
                        covered[row * cols + x0..row * cols + x1].fill(true);
                    }
                }
                Some(Self { xs, ys, covered })
            }

            fn is_rectangle(&self) -> bool {
                self.covered.iter().all(|c| *c)
            }

            /// One quad per horizontal run of covered cells; a hole stays uncovered.
            fn quads(&self) -> Vec<[f32; 4]> {
                let cols = self.xs.len() - 1;
                let mut quads = Vec::new();
                for row in 0..self.ys.len() - 1 {
                    let mut run: Option<usize> = None;
                    for col in 0..=cols {
                        let covered = col < cols && self.covered[row * cols + col];
                        match (run, covered) {
                            (None, true) => run = Some(col),
                            (Some(start), false) => {
                                quads.push([self.xs[start], self.ys[row], self.xs[col] - self.xs[start], self.ys[row + 1] - self.ys[row]]);
                                run = None;
                            }
                            _ => {}
                        }
                    }
                }
                quads
            }
        }

        fn mesh(quads: &[[f32; 4]], color: Rgba, opacity: f32, clip: Clip) -> MeshNode {
            let mut verts = Vec::with_capacity(quads.len() * 4);
            let mut indices = Vec::with_capacity(quads.len() * 6);
            for [x, y, w, h] in quads.iter().copied() {
                let base = verts.len() as u32;
                verts.extend_from_slice(&[[x, y], [x + w, y], [x + w, y + h], [x, y + h]]);
                indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
            }
            MeshNode::solid(std::sync::Arc::from(verts), std::sync::Arc::from(indices), color, opacity, clip)
        }

        let old = std::mem::take(&mut self.items);
        let old_nodes = std::mem::take(&mut self.item_nodes);
        let mut out = Vec::with_capacity(old.len());
        let mut out_nodes: Vec<Option<NodeId>> = Vec::with_capacity(old_nodes.len());
        let mut i = 0;
        while i < old.len() {
            let Item::Shape(seed) = &old[i] else {
                out.push(old[i].clone());
                out_nodes.push(old_nodes.get(i).copied().flatten());
                i += 1;
                continue;
            };
            let Some((seed_rect, seed_color)) = plain(seed) else {
                out.push(old[i].clone());
                out_nodes.push(old_nodes.get(i).copied().flatten());
                i += 1;
                continue;
            };
            let mut rects = vec![seed_rect];
            let mut j = i + 1;
            while j < old.len() {
                let Item::Shape(next) = &old[j] else { break };
                let Some((next_rect, _)) = plain(next) else { break };
                if seed.paint != next.paint || seed.clip != next.clip || seed.opacity != next.opacity {
                    break;
                }
                if rects.iter().any(|rect| overlaps(*rect, next_rect)) || !rects.iter().any(|rect| abuts(*rect, next_rect)) {
                    break;
                }
                rects.push(next_rect);
                j += 1;
            }
            if rects.len() == 1 {
                out.push(old[i].clone());
                out_nodes.push(old_nodes.get(i).copied().flatten());
            } else {
                let Some(union) = Union::new(&rects) else {
                    // Too many cells for one union: keep the individual rectangles, seams and all.
                    out.extend(old[i..j].iter().cloned());
                    out_nodes.extend_from_slice(&old_nodes[i..j]);
                    i = j;
                    continue;
                };
                let (x, y) = (union.xs[0], union.ys[0]);
                let w = union.xs[union.xs.len() - 1] - x;
                let h = union.ys[union.ys.len() - 1] - y;
                let source = old_nodes.get(i).copied().flatten();
                if union.is_rectangle() {
                    out.push(Item::Shape(ShapeNode {
                        mat: [1.0, 0.0, 0.0, 1.0, x, y],
                        size: [w, h],
                        shape: ShapeKind::RoundedRect { radii: [0.0; 4] },
                        paint: Paint::Solid(seed_color),
                        clip: seed.clip,
                        opacity: seed.opacity,
                    }));
                } else {
                    out.push(Item::Mesh(mesh(&union.quads(), seed_color, seed.opacity, seed.clip)));
                }
                out_nodes.push(source);
            }
            i = j;
        }
        self.items = out;
        self.item_nodes = out_nodes;
        self.rebuild_paint_tree();
    }

    fn push_item(&mut self, item: Item) {
        self.items.push(item);
        self.item_nodes.push(self.current_node);
    }

    pub fn push(&mut self, node: ShapeNode) {
        self.push_item(Item::Shape(node));
    }

    pub fn push_mesh(&mut self, mesh: MeshNode) {
        self.push_item(Item::Mesh(mesh));
    }

    pub fn push_shadow(&mut self, shadow: ShadowNode) {
        self.push_item(Item::Shadow(shadow));
    }

    /// A glass pane in the box's place (before the node's fills and children).
    pub fn push_glass(&mut self, glass: GlassNode) {
        self.push_item(Item::Glass(glass));
    }

    /// A blurred layer in the box's place.
    pub fn push_blur(&mut self, blur: LayerBlurNode) {
        self.push_item(Item::Blur(blur));
    }

    /// A progressive blurred layer in the box's place.
    pub fn push_progressive_blur(&mut self, blur: ProgressiveBlurNode) {
        if blur.levels.is_empty() || blur.levels.len() > 8 {
            self.unsupported("progressive-levels", format!("{} blur levels (the renderer holds 1..=8)", blur.levels.len()));
            return;
        }
        self.push_item(Item::ProgressiveBlur(blur));
    }

    /// A blurred backdrop under the box, painted before the node's own content.
    pub fn push_backdrop(&mut self, backdrop: BackdropNode) {
        self.push_item(Item::Backdrop(backdrop));
    }

    /// A mono grain layer over the node's fill.
    pub fn push_noise(&mut self, noise: NoiseNode) {
        self.push_item(Item::Noise(noise));
    }

    /// A rough-edge texture over the node's fill.
    pub fn push_texture(&mut self, texture: TextureNode) {
        self.push_item(Item::Texture(texture));
    }

    /// A group's children, composited once at `opacity`.
    pub fn push_group(&mut self, group: GroupNode) {
        self.push_item(Item::Group(group));
    }

    pub fn push_mask(&mut self, mask: MaskNode) {
        self.push_item(Item::Mask(mask));
    }

    /// An external material over the current node's box. The item remembers the node it belongs
    /// to, so a front end can tell exactly which nodes this frame already painted a material for.
    pub fn push_material(&mut self, material: MaterialNode) {
        self.push_item(Item::Material(material));
    }

    /// A material over the node's **own content**: the content items are rendered into an
    /// offscreen layer first, then the material samples that layer instead of the backdrop.
    pub fn push_material_content(&mut self, material: MaterialNode, content: GroupNode) {
        self.push_item(Item::MaterialContent { material, content: Box::new(content) });
    }

    /// The nodes this frame drew an **external** material item for, in paint order. A built-in
    /// isolated layer blur is not reported here; it is not a node binding the front end serves.
    pub fn material_nodes(&self) -> Vec<NodeId> {
        self.items
            .iter()
            .zip(&self.item_nodes)
            .filter(|(item, _)| matches!(item, Item::Material(_)))
            .filter_map(|(_, node)| *node)
            .collect()
    }

    /// Carry the reasons a nested group cannot draw into this frame's list.
    pub fn absorb_unsupported(&mut self, other: &[Unsupported]) {
        self.unsupported.extend_from_slice(other);
    }

    /// The SDF shapes, in draw order (tests and the log use this; the renderer walks `items`).
    pub fn shapes(&self) -> impl Iterator<Item = &ShapeNode> {
        fn collect<'a>(items: &'a [Item], out: &mut Vec<&'a ShapeNode>) {
            for item in items {
                match item {
                    Item::Shape(shape) => out.push(shape),
                    Item::Group(group) => collect(&group.items, out),
                    Item::Mask(mask) => {
                        collect(&mask.content, out);
                        collect(&mask.mask, out);
                    }
                    _ => {}
                }
            }
        }
        let mut out = Vec::new();
        collect(&self.items, &mut out);
        out.into_iter()
    }

    /// How many tessellated paths the frame carries.
    pub fn mesh_count(&self) -> usize {
        count_items(&self.items, &|item| matches!(item, Item::Mesh(_)))
    }

    /// How many drop/inner shadows the frame carries.
    pub fn shadow_count(&self) -> usize {
        count_items(&self.items, &|item| matches!(item, Item::Shadow(_)))
    }

    /// How many layer blurs the frame carries.
    pub fn blur_count(&self) -> usize {
        let old = count_items(&self.items, &|item| matches!(item, Item::Blur(_) | Item::ProgressiveBlur(_)));
        // A migrated layer blur is an isolated material now; keep counting it as a blur so reports
        // and tests that ask "how many layer blurs did this frame paint" do not go blind.
        let materials = &self.materials;
        old + count_items(&self.items, &|item| match item {
            Item::MaterialContent { material, .. } => materials
                .get(material.program as usize)
                .is_some_and(|program| program.source.contains("@fx id layer_blur")),
            _ => false,
        })
    }

    pub fn progressive_blur_count(&self) -> usize {
        count_items(&self.items, &|item| matches!(item, Item::ProgressiveBlur(_)))
    }

    /// How far past its node an isolated content material can paint, in device pixels. A tile crop
    /// must carry at least this much bleed or the content blur reads transparent beyond the crop.
    pub fn material_content_reach(&self) -> f32 {
        self.items
            .iter()
            .filter_map(|item| match item {
                Item::MaterialContent { material, .. } => {
                    let per_doc = (material.mat[0] * material.mat[0] + material.mat[1] * material.mat[1]).sqrt();
                    Some(material.expand.max(0.0) * per_doc)
                }
                _ => None,
            })
            .fold(0.0, f32::max)
    }

    pub fn backdrop_count(&self) -> usize {
        count_items(&self.items, &|item| matches!(item, Item::Backdrop(_)))
    }

    pub fn glass_count(&self) -> usize {
        count_items(&self.items, &|item| matches!(item, Item::Glass(_)))
    }

    pub fn noise_count(&self) -> usize {
        count_items(&self.items, &|item| matches!(item, Item::Noise(_)))
    }

    pub fn texture_count(&self) -> usize {
        count_items(&self.items, &|item| matches!(item, Item::Texture(_)))
    }

    pub fn group_count(&self) -> usize {
        count_items(&self.items, &|item| matches!(item, Item::Group(_)))
    }

    pub fn mask_count(&self) -> usize {
        count_items(&self.items, &|item| matches!(item, Item::Mask(_)))
    }

    /// Whether a mask run is nested inside a group composite. The renderer prepares group
    /// composites before mask passes, so such a mask would be skipped; callers must reject the frame
    /// (or prepare masks in dependency order) instead of drawing a silently empty group.
    pub fn has_mask_in_group(&self) -> bool {
        fn any(items: &[Item]) -> bool {
            items.iter().any(|item| match item {
                Item::Group(group) => any(&group.items),
                Item::Mask(_) => true,
                _ => false,
            })
        }
        fn nested(items: &[Item]) -> bool {
            items.iter().any(|item| match item {
                Item::Group(group) => any(&group.items) || nested(&group.items),
                Item::MaterialContent { content, .. } => any(&content.items) || nested(&content.items),
                Item::Mask(mask) => nested(&mask.content) || nested(&mask.mask),
                _ => false,
            })
        }
        nested(&self.items)
    }

    /// Whether the frame reads pixels outside its own bounds (blur, shadow, backdrop) or anchors
    /// a pattern to device coordinates (grain, texture). A tiled export would create seams or
    /// shifted patterns, so those frames are rendered whole and fall back to the CPU when they
    /// are larger than the device limit.
    pub fn has_tile_unsafe_effects(&self) -> bool {
        count_items(&self.items, &|item| {
            matches!(
                item,
                Item::Shadow(_) | Item::Blur(_) | Item::ProgressiveBlur(_) | Item::Backdrop(_) | Item::Noise(_) | Item::Texture(_) | Item::Material(_)
            )
        }) > 0
    }

    /// Why this frame cannot be drawn as tiles that overlap by `bleed` device pixels, if it cannot.
    ///
    /// A shadow or a layer blur builds its caster's silhouette itself, so it reads nothing outside
    /// the tile: a tile may lose the caster and still cast the shadow that lands in it. Noise and
    /// texture are procedural for the same reason. Backdrop, glass frost and progressive blur read
    /// the frame's own pixels up to `2 sigma + 1` around their box; a tile carries only `bleed` extra
    /// pixels, so a wider reach would read the neighbouring tile's content as if it were this one's.
    /// A material reads the *whole* frame under its node, so no bleed can bound it.
    /// Refusing with the needed bleed beats a seam the caller cannot see.
    pub fn tile_unsafe_reason(&self, bleed: u32) -> Option<String> {
        fn walk(items: &[Item], worst: &mut Option<(&'static str, f32)>) {
            for item in items {
                let entry = match item {
                    Item::Backdrop(node) => Some(("backdrop", node.sigma)),
                    Item::Glass(node) => Some(("glass-frost", node.frost_sigma)),
                    Item::ProgressiveBlur(node) => Some(("progressive-blur", node.s0.max(node.s1))),
                    // `f32::INFINITY` rather than a made-up reach: a material samples the backdrop
                    // at coordinates it chooses, so the frame edge is its only bound.
                    Item::Material(_) => Some(("material", f32::INFINITY)),
                    _ => None,
                };
                if let Some((feature, sigma)) = entry {
                    let reach = 2.0 * sigma.max(0.0) + 1.0;
                    if worst.is_none_or(|(_, seen)| reach > seen) {
                        *worst = Some((feature, reach));
                    }
                }
                match item {
                    Item::Group(group) => walk(&group.items, worst),
                    Item::MaterialContent { content, .. } => walk(&content.items, worst),
                    Item::Mask(mask) => {
                        walk(&mask.content, worst);
                        walk(&mask.mask, worst);
                    }
                    _ => {}
                }
            }
        }
        let mut worst = None;
        walk(&self.items, &mut worst);
        let (feature, reach) = worst?;
        if !reach.is_finite() {
            return Some(format!("{feature} reads the whole frame under its node, so no tile overlap can bound it"));
        }
        let needed = reach.ceil() as u32;
        (needed > bleed).then(|| format!("{feature} reads {needed} px around its box but tiles only overlap by {bleed}"))
    }

    /// Record a feature this frame uses that this milestone cannot draw.
    pub fn unsupported(&mut self, feature: &'static str, detail: impl Into<String>) {
        self.unsupported.push(Unsupported { feature, detail: detail.into() });
    }

    pub fn unsupported_features(&self) -> &[Unsupported] {
        &self.unsupported
    }

    /// Whether every feature in this frame is expressible (the renderer's precondition).
    pub fn is_supported(&self) -> bool {
        self.unsupported.is_empty()
    }

    /// The scene when it is fully expressible, else the reasons it is not.
    pub fn into_supported(self) -> Result<Self, Vec<Unsupported>> {
        if self.unsupported.is_empty() { Ok(self) } else { Err(self.unsupported) }
    }
}

/// The document space → device pixel mapping a canvas or export asks for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    /// Document coordinate shown at the top-left pixel.
    pub origin: (f64, f64),
    /// Device pixels per document unit.
    pub scale: f64,
    pub width: u32,
    pub height: u32,
}

impl Viewport {
    /// The viewport a canvas render asks for: page origin, zoom and device-pixel size.
    pub fn from_view(view: &figcraft_render::View) -> Self {
        Self { origin: view.origin, scale: view.scale, width: view.width, height: view.height }
    }

    pub fn affine(&self) -> Affine {
        Affine::scale(self.scale) * Affine::translate((-self.origin.0, -self.origin.1))
    }

    /// The area this viewport shows, in document units.
    pub fn page_rect(&self) -> figcraft_geom::Rect {
        let s = self.scale.max(1e-9);
        figcraft_geom::Rect::new(self.origin.0, self.origin.1, self.origin.0 + f64::from(self.width) / s, self.origin.1 + f64::from(self.height) / s)
    }
}

/// An affine transform as the six floats the instance buffer carries.
pub fn matrix(affine: Affine) -> [f32; 6] {
    let [a, b, c, d, e, f] = affine.as_coeffs();
    [a as f32, b as f32, c as f32, d as f32, e as f32, f as f32]
}

/// How uniform the linear part is: a similarity (rotation + uniform scale + translation) maps a circle
/// to a circle, which is what the SDF's circular corner radii and round joins assume. A skew or a
/// non-uniform scale does not, so a rounded shape under one is a fallback.
pub fn is_similarity(m: [f32; 6]) -> bool {
    let (a, b, c, d) = (m[0], m[1], m[2], m[3]);
    let lx = (a * a + b * b).sqrt();
    let ly = (c * c + d * d).sqrt();
    let longest = lx.max(ly).max(1e-6);
    (lx - ly).abs() <= longest * 1e-3 && (a * c + b * d).abs() <= longest * longest * 1e-3
}

/// Whether a frame may use composite/mask passes at all: this milestone draws one flat pass, so a
/// group opacity, another blend mode, or a mask is a fallback.
pub fn flat_compositing(node_opacity: f32, blend: BlendMode, mask: bool) -> bool {
    node_opacity >= 0.999 && matches!(blend, BlendMode::Normal | BlendMode::PassThrough) && !mask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_one_stop_gradient_is_a_solid_and_none_is_nothing() {
        let g = Paint::Gradient {
            kind: GradientKind::Linear,
            from: [0.0, 0.0],
            to: [1.0, 0.0],
            width: [0.0, 1.0],
            stops: vec![Stop { at: 0.5, color: Rgba::new(1.0, 0.0, 0.0, 1.0) }],
        };
        assert!(matches!(g.normalised(), Some(Paint::Solid(c)) if c.r == 1.0));
        let empty = Paint::Gradient { kind: GradientKind::Radial, from: [0.5, 0.5], to: [0.5, 1.0], width: [1.0, 0.5], stops: vec![] };
        assert!(empty.normalised().is_none());
    }

    #[test]
    fn clips_intersect_and_an_empty_one_stays_empty() {
        let a = Clip([0.0, 0.0, 10.0, 10.0], [0.0; 4]);
        let b = a.intersect([5.0, 2.0, 20.0, 20.0]);
        assert_eq!(b.0, [5.0, 2.0, 5.0, 8.0]);
        let empty = a.intersect([20.0, 20.0, 5.0, 5.0]);
        assert_eq!(empty.0[2], 0.0);
    }

    #[test]
    fn a_rect_cut_out_of_a_rounded_clip_keeps_only_the_corners_whose_arc_square_fits() {
        let rounded = Clip::rounded([0.0, 0.0, 100.0, 100.0], [20.0; 4]);
        let cut = rounded.intersect_rounded([0.0, 0.0, 50.0, 100.0]);
        assert_eq!(cut.0, [0.0, 0.0, 50.0, 100.0]);
        assert_eq!(cut.1, [20.0, 0.0, 0.0, 20.0], "left corners keep their arcs; the right side is a straight cut");

        let inside = rounded.intersect_rounded([10.0, 10.0, 20.0, 20.0]);
        assert_eq!(inside.0, [10.0, 10.0, 20.0, 20.0]);
        assert_eq!(inside.1, [0.0; 4], "a rectangle wholly inside the rounded shape is a plain rect");
    }

    #[test]
    fn similarities_are_told_apart_from_skews_and_squashes() {
        assert!(is_similarity(matrix(Affine::rotate(0.4) * Affine::scale(3.0))));
        assert!(!is_similarity(matrix(Affine::scale_non_uniform(2.0, 1.0))));
    }

    #[test]
    fn a_scene_with_an_unsupported_feature_refuses_to_render() {
        let mut s = Scene::new(4, 4);
        s.unsupported("text", "a text layer");
        assert!(!s.is_supported());
        assert_eq!(s.into_supported().unwrap_err()[0].feature, "text");
    }

    fn plain(x: f32, y: f32, w: f32, h: f32, paint: Paint) -> ShapeNode {
        ShapeNode {
            mat: [1.0, 0.0, 0.0, 1.0, x, y],
            size: [w, h],
            shape: ShapeKind::RoundedRect { radii: [0.0; 4] },
            paint,
            clip: Clip::NONE,
            opacity: 1.0,
        }
    }

    /// A tile is a crop of one built scene: device-space numbers move by the crop's corner, document
    /// space numbers do not, and the no-clip sentinel survives.
    #[test]
    fn a_cropped_scene_moves_device_coordinates_only() {
        let mut scene = Scene::with_clear(200, 160, Rgba::new(1.0, 1.0, 1.0, 1.0));
        let mut shape = plain(100.0, 50.0, 20.0, 10.0, Paint::Solid(Rgba::new(0.0, 0.0, 0.0, 1.0)));
        shape.clip = Clip([90.0, 40.0, 40.0, 30.0], [3.0, 4.0, 5.0, 6.0]);
        scene.push(shape);
        let mut plain_shape = plain(120.0, 60.0, 8.0, 8.0, Paint::Solid(Rgba::new(0.0, 1.0, 0.0, 1.0)));
        plain_shape.clip = Clip::NONE;
        scene.push(plain_shape);

        let tile = scene.cropped(96, 48, 64, 64);
        assert_eq!((tile.width, tile.height), (64, 64));
        assert_eq!(tile.clear, scene.clear);
        assert_eq!(tile.items.len(), 2);
        let Item::Shape(first) = &tile.items[0] else { panic!("shape") };
        assert_eq!([first.mat[4], first.mat[5]], [4.0, 2.0], "device coords move by the crop corner");
        assert_eq!(first.size, [20.0, 10.0], "the box is in document units and stays");
        // A real clip moves with the geometry; its extents and radii do not change.
        assert_eq!(first.clip.0, [-6.0, -8.0, 40.0, 30.0]);
        assert_eq!(first.clip.1, [3.0, 4.0, 5.0, 6.0]);
        let Item::Shape(second) = &tile.items[1] else { panic!("shape") };
        assert!(second.clip.is_none(), "the sentinel must not become an off-screen rectangle");
        assert_eq!([second.mat[4], second.mat[5]], [24.0, 12.0]);
    }

    /// A tile only keeps what it could show; everything else is dropped before it reaches a draw call.
    #[test]
    fn a_cropped_scene_drops_items_that_miss_it() {
        let mut scene = Scene::new(200, 200);
        scene.push(plain(10.0, 10.0, 20.0, 20.0, Paint::Solid(Rgba::new(0.0, 0.0, 0.0, 1.0))));
        scene.push(plain(150.0, 150.0, 20.0, 20.0, Paint::Solid(Rgba::new(0.0, 0.0, 0.0, 1.0))));
        // Straddles the crop's right edge: half of it still paints.
        scene.push(plain(60.0, 4.0, 20.0, 20.0, Paint::Solid(Rgba::new(0.0, 0.0, 0.0, 1.0))));

        let tile = scene.cropped(0, 0, 64, 64);
        assert_eq!(tile.items.len(), 2);
        let kept: Vec<f32> = tile
            .items
            .iter()
            .map(|item| match item {
                Item::Shape(s) => s.mat[4],
                _ => panic!("shape"),
            })
            .collect();
        assert_eq!(kept, [10.0, 60.0]);
    }

    /// Groups and masks own their children, so cropping shifts them recursively.
    #[test]
    fn a_cropped_group_moves_its_bounds_and_children() {
        let mut scene = Scene::new(200, 200);
        scene.push_group(GroupNode {
            items: vec![Item::Shape(plain(30.0, 30.0, 10.0, 10.0, Paint::Solid(Rgba::new(0.0, 0.0, 0.0, 1.0))))],
            opacity: 0.5,
            blend: BlendMode::Normal,
            bounds: [30.0, 30.0, 10.0, 10.0],
        });
        let tile = scene.cropped(20, 24, 64, 64);
        let Item::Group(group) = &tile.items[0] else { panic!("group") };
        assert_eq!(group.bounds, [10.0, 6.0, 10.0, 10.0]);
        let Item::Shape(child) = &group.items[0] else { panic!("child") };
        assert_eq!([child.mat[4], child.mat[5]], [10.0, 6.0]);
    }

    #[test]
    fn paint_tree_round_trips_items_and_keeps_composite_boundaries() {
        let green = Paint::Solid(Rgba::new(0.2, 0.6, 0.4, 1.0));
        let mut s = Scene::new(100, 100);
        s.push(plain(0.0, 0.0, 10.0, 10.0, green.clone()));
        let group = GroupNode {
            items: vec![
                Item::Shape(plain(20.0, 20.0, 10.0, 10.0, green.clone())),
                Item::Mask(MaskNode {
                    content: vec![Item::Shape(plain(30.0, 30.0, 10.0, 10.0, green.clone()))],
                    mask: vec![Item::Shape(plain(32.0, 32.0, 4.0, 4.0, green.clone()))],
                    kind: MaskKind::Alpha,
                    aa: MaskAa::Aaa,
                }),
            ],
            opacity: 0.5,
            blend: BlendMode::Multiply,
            bounds: [20.0, 20.0, 20.0, 20.0],
        };
        s.push_group(group);
        s.rebuild_paint_tree();

        // The Z tree is a lossless adapter: the old `items` view comes back byte-for-byte equal.
        assert_eq!(s.items_from_paint_tree(), s.items);

        let order = s.paint_order();
        assert_eq!(order.len(), 6, "draw + group + child draw + mask + content + mask");
        assert_eq!(order.iter().map(|z| z.order).collect::<Vec<_>>(), (0..6).collect::<Vec<_>>());
        assert!(order.windows(2).all(|pair| pair[0].order < pair[1].order));

        // The tree is the authority: the group is a composite pass at its Z, and the mask is a
        // nested pass inside it. There is no separate layer table to fall out of sync.
        let PaintKind::Composite(group_node) = &s.root[1].kind else { panic!("root[1] must be the group composite") };
        assert!((group_node.opacity - 0.5).abs() < 1e-4);
        assert_eq!(group_node.blend, BlendMode::Multiply);
        let PaintKind::Mask(mask_node) = &group_node.children[1].kind else { panic!("the group's second child is the mask") };
        assert_eq!(mask_node.kind, MaskKind::Alpha);
        assert_eq!(group_node.children[1].z.order, 3, "the mask sits inside the group, after its sibling draw");
        assert_eq!(s.root[0].parent, None, "a root draw has no parent");
        assert_eq!(s.root[1].parent, None, "the root group is not inside another pass");
        assert_eq!(group_node.children[0].parent, Some(s.root[1].z), "a group child points at its composite pass");
        assert_eq!(group_node.children[1].parent, Some(s.root[1].z), "the nested mask points at the same composite pass");
        assert_eq!(mask_node.content[0].parent, Some(group_node.children[1].z), "mask content points at the mask pass");
        assert_eq!(mask_node.mask[0].parent, Some(group_node.children[1].z), "mask coverage points at the mask pass");
        assert_eq!(mask_node.content[0].z.depth, 2, "parent does not replace the explicit Z depth");
    }

    #[test]
    fn merging_keeps_the_first_rectangle_s_document_id() {
        let green = Paint::Solid(Rgba::new(0.2, 0.6, 0.4, 1.0));
        let mut s = Scene::new(100, 100);
        s.current_node = Some(NodeId(7));
        s.push(plain(0.0, 0.0, 10.0, 10.0, green.clone()));
        s.current_node = Some(NodeId(8));
        s.push(plain(10.0, 0.0, 10.0, 10.0, green));
        s.merge_adjacent_plain_rectangles();
        assert_eq!(s.root.len(), 1, "the two abutting rectangles are one union");
        assert_eq!(s.root[0].source, Some(NodeId(7)), "the merge keeps the run's first owner");
    }

    #[test]
    fn abutting_same_paint_rectangles_merge_along_their_edge() {
        let green = Paint::Solid(Rgba::new(0.2, 0.6, 0.4, 1.0));
        let mut s = Scene::new(100, 100);
        s.push(plain(10.0, 20.0, 30.0, 40.0, green.clone()));
        s.push(plain(40.0, 20.0, 20.0, 40.0, green));
        s.merge_adjacent_plain_rectangles();
        assert_eq!(s.items.len(), 1);
        let Item::Shape(merged) = &s.items[0] else { panic!("one shape, got {:?}", s.items[0]) };
        assert_eq!((merged.mat[4], merged.mat[5]), (10.0, 20.0));
        assert_eq!(merged.size, [50.0, 40.0]);
    }

    #[test]
    fn unequal_spans_merge_into_one_mesh() {
        let green = Paint::Solid(Rgba::new(0.2, 0.6, 0.4, 1.0));
        let mut s = Scene::new(100, 100);
        s.push(plain(10.0, 20.0, 30.0, 40.0, green.clone()));
        s.push(plain(40.0, 20.0, 20.0, 30.0, green));
        s.merge_adjacent_plain_rectangles();
        assert_eq!(s.items.len(), 1);
        let Item::Mesh(mesh) = &s.items[0] else { panic!("one mesh, got {:?}", s.items[0]) };
        assert!(mesh.indices.len() >= 12, "the L is at least two quads");
    }

    #[test]
    fn only_plain_paint_merges() {
        let green = Paint::Solid(Rgba::new(0.2, 0.6, 0.4, 1.0));
        let gradient = Paint::Gradient {
            kind: GradientKind::Linear,
            from: [0.0, 0.0],
            to: [1.0, 0.0],
            width: [0.0, 1.0],
            stops: vec![Stop { at: 0.0, color: Rgba::new(0.0, 0.0, 0.0, 1.0) }, Stop { at: 1.0, color: Rgba::new(1.0, 1.0, 1.0, 1.0) }],
        };
        let mut gradient_edge = Scene::new(100, 100);
        gradient_edge.push(plain(10.0, 20.0, 30.0, 40.0, gradient.clone()));
        gradient_edge.push(plain(40.0, 20.0, 30.0, 40.0, gradient));
        gradient_edge.merge_adjacent_plain_rectangles();
        assert_eq!(gradient_edge.items.len(), 2);

        let mut clipped = Scene::new(100, 100);
        clipped.push(plain(10.0, 20.0, 30.0, 40.0, green.clone()));
        let mut other = plain(40.0, 20.0, 30.0, 40.0, green);
        other.clip = Clip([10.0, 10.0, 50.0, 50.0], [0.0; 4]);
        clipped.push(other);
        clipped.merge_adjacent_plain_rectangles();
        assert_eq!(clipped.items.len(), 2);
    }

    #[test]
    fn a_gap_keeps_two_rectangles() {
        let green = Paint::Solid(Rgba::new(0.2, 0.6, 0.4, 1.0));
        let mut s = Scene::new(100, 100);
        s.push(plain(10.0, 20.0, 20.0, 40.0, green.clone()));
        s.push(plain(40.0, 20.0, 20.0, 40.0, green));
        s.merge_adjacent_plain_rectangles();
        assert_eq!(s.items.len(), 2);
    }

    #[test]
    fn overlapping_same_paint_rectangles_stay_separate() {
        let green = Paint::Solid(Rgba::new(0.2, 0.6, 0.4, 0.5));
        let mut s = Scene::new(100, 100);
        s.push(plain(10.0, 20.0, 30.0, 40.0, green.clone()));
        s.push(plain(30.0, 20.0, 30.0, 40.0, green));
        s.merge_adjacent_plain_rectangles();
        assert_eq!(s.items.len(), 2, "two translucent fills overlap and must compose, not become one");
    }

    #[test]
    fn stacked_same_paint_rectangles_merge_too() {
        let green = Paint::Solid(Rgba::new(0.2, 0.6, 0.4, 1.0));
        let mut s = Scene::new(100, 100);
        s.push(plain(10.0, 20.0, 30.0, 40.0, green.clone()));
        s.push(plain(10.0, 60.0, 30.0, 20.0, green));
        s.merge_adjacent_plain_rectangles();
        assert_eq!(s.items.len(), 1);
        let Item::Shape(merged) = &s.items[0] else { panic!("one shape, got {:?}", s.items[0]) };
        assert_eq!(merged.size, [30.0, 60.0]);
    }

    #[test]
    fn too_many_progressive_levels_are_rejected_before_the_index_loop() {
        let mut s = Scene::new(100, 100);
        s.push_progressive_blur(ProgressiveBlurNode {
            mat: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            size: [10.0, 10.0],
            shape: ShapeKind::RoundedRect { radii: [0.0; 4] },
            s0: 1.0,
            s1: 2.0,
            start: [0.0, 0.0],
            end: [0.0, 1.0],
            levels: vec![1.0; 9],
            color: Rgba::new(1.0, 1.0, 1.0, 1.0),
            clip: Clip::NONE,
        });
        assert!(!s.is_supported());
        assert!(s.unsupported_features().iter().any(|u| u.feature == "progressive-levels"));
    }

    #[test]
    fn a_tall_sheared_rectangle_does_not_merge() {
        let green = Paint::Solid(Rgba::new(0.2, 0.6, 0.4, 1.0));
        let mut s = Scene::new(100, 20000);
        let mut a = plain(10.0, 0.0, 30.0, 20000.0, green.clone());
        // 0.0008 * 20,000 px is a 16px displacement: the union would silently drop it.
        a.mat[2] = 0.0008;
        let mut b = plain(40.0, 0.0, 20.0, 20000.0, green);
        b.mat[2] = 0.0008;
        s.push(a);
        s.push(b);
        s.merge_adjacent_plain_rectangles();
        assert_eq!(s.items.len(), 2, "a visible shear must not become an axis-aligned union");
    }

    #[test]
    fn translucent_paint_does_not_merge() {
        let translucent = Paint::Solid(Rgba::new(0.2, 0.6, 0.4, 0.5));
        let mut s = Scene::new(100, 100);
        s.push(plain(10.0, 20.0, 30.0, 40.0, translucent.clone()));
        s.push(plain(40.0, 20.0, 20.0, 40.0, translucent));
        s.merge_adjacent_plain_rectangles();
        assert_eq!(s.items.len(), 2, "the CPU only merges opaque adjacent fills");
    }

    #[test]
    fn a_mask_inside_a_group_is_reported() {
        let mut mask_scene = Scene::new(20, 20);
        mask_scene.push_mask(MaskNode { content: Vec::new(), mask: Vec::new(), kind: MaskKind::Alpha, aa: MaskAa::Aaa });
        let mut s = Scene::new(20, 20);
        s.push_group(GroupNode { items: mask_scene.items, opacity: 1.0, blend: BlendMode::Normal, bounds: [0.0; 4] });
        assert!(s.has_mask_in_group(), "the renderer must reject a mask it would prepare too late");
    }
}
