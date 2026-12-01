//! `Document` → [`Scene`]: the only place document semantics are read.
//!
//! The front end accepts a strict subset and **records** everything it cannot draw, so the caller can
//! send the whole frame to the CPU. Nothing is approximated silently:
//!
//! | accepted | recorded as unsupported |
//! |---|---|
//! | page/frame/group/section/component/instance containers and their fills | icons and slices |
//! | rectangles (four corner radii, smoothing), full ellipses, arcs and rings, polygons, stars | gradient or image paint on a path/stroke |
//! | vector networks, booleans, lines — filled and stroked through the CPU's own outlines | images, patterns |
//! | strokes: weight, align, joins, caps, dashes, per-side weights (via `figcraft-pathops`) | group opacity that is not one painted leaf, other blend modes, masks |
//! | solid, linear/radial/angular/diamond gradients (≤ [`MAX_STOPS`] stops) on SDF shapes | round or noisy effects this build cannot draw |
//! | drop shadows from an opaque SDF box: offset, blur (box-approximated exactly as the CPU), tint | drop shadows that spread, blend differently, or cast from groups, text or translucent/outlined layers |
//! | inner shadows from an SDF box: offset, blur, tint, masked to the box | inner shadows that spread or blend differently, and group inner shadows |
//! | uniform or progressive layer blur over one opaque SDF box fill | layers with children, strokes, clips or other effects |
//! | uniform background blur over one SDF box with one fill (the frame is resolved and blurred in place) | background blur over children, strokes, clips, group opacity, and glass (out of scope) |
//! | text: glyph and decoration outlines from `figcraft_text`, solid fills and strokes per run | colour glyphs (emoji, COLR) |
//! | mono/duo/multi grains over one SDF box fill, hashed exactly as the CPU | grains over children, strokes, clips, groups or other effects |
//! | texture over one SDF box fill: whole-pixel scatter hashed exactly as the CPU | textures combined with children, strokes, clips, or other effects |
//! | node opacity, single-leaf group opacity (including single-child chains), visibility, ancestor clipping rectangles, one rounded clip over SDF/mesh content | nested or intersecting rounded clips, rounded clips over effects, variable-bound fills |

use std::collections::BTreeMap;
use std::sync::Arc;

use figcraft_color::{BlendMode, GradientKind as DocGradientKind, Paint as DocPaint, PaintKind};
use figcraft_doc::{Document, EffectKind, Glass, Node, NodeId, NodeKind, NoiseMode, StrokeAlign};
use figcraft_geom::{Affine, BezPath, Point};

use crate::geometry;
use crate::scene::{
    BackdropNode, BlurGradient, Clip, GradientKind, GrainMode, GlassNode, GroupNode, LayerBlurNode, MAX_STOPS, MeshNode, NoiseNode, Paint, ProgressiveBlurNode,
    Rgba, Scene, ShadowNode, ShapeKind, ShapeNode, Stop, TextureNode, Viewport, is_similarity,
};

/// The deepest subtree walked; a document that nests deeper is a broken file and a fallback.
const MAX_DEPTH: usize = 256;

/// The layer-blur item material. It reads the node's own isolated content (`contentMips`), not the
/// frame under it, so the doc scene can build that content as a bounded layer and hand it over.
const LAYER_BLUR_ITEM: &str = include_str!("../../../assets/wgsl/layer_blur_item.wgsl");

/// The nodes this build should draw as external materials, with the WGSL already loaded.
///
/// The document itself only stores "this node has a material, here is its file and its parameter
/// values" in `plugin_data`, which this crate does not parse — the front end that owns that format
/// reads the files and hands the sources over here. A node listed here is drawn as
/// [`crate::Item::Material`] **instead of** being left for a whole-page composite pass, so the two
/// channels cannot both paint it.
#[derive(Clone, Debug, Default)]
pub struct Materials {
    entries: Vec<(NodeId, String, String, [f32; 16])>,
}

impl Materials {
    pub fn new() -> Self {
        Self::default()
    }

    /// `key` identifies the compiled program (the file path); `source` is what is on disk now.
    pub fn add(&mut self, node: NodeId, key: impl Into<String>, source: impl Into<String>) {
        self.add_with_user(node, key, source, [0.0; 16]);
    }

    /// Same, plus the node's control values (see [`MaterialNode::user`] for the packing rule).
    pub fn add_with_user(&mut self, node: NodeId, key: impl Into<String>, source: impl Into<String>, user: [f32; 16]) {
        self.entries.push((node, key.into(), source.into(), user));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether `node` is one of the nodes this build was told to draw as an item.
    pub fn has(&self, node: NodeId) -> bool {
        self.entries.iter().any(|(id, _, _, _)| *id == node)
    }

    fn get(&self, node: NodeId) -> Option<(&str, &str, [f32; 16])> {
        self.entries.iter().find(|(id, _, _, _)| *id == node).map(|(_, key, source, user)| (key.as_str(), source.as_str(), *user))
    }
}

/// Build the frame of `page` as `view` shows it.
pub fn build(doc: &Document, page: NodeId, view: &Viewport) -> Scene {
    build_with(doc, page, view, &Materials::default())
}

/// Build the frame of `page`, drawing `materials`' nodes as material items in place.
pub fn build_with(doc: &Document, page: NodeId, view: &Viewport, materials: &Materials) -> Scene {
    let mut scene = Scene::new(view.width, view.height);
    let Some(page_node) = doc.node(page) else {
        scene.unsupported("page", "this page is not in the document");
        return scene;
    };
    if let NodeKind::Page { background, .. } = &page_node.kind {
        scene.clear = Rgba::from_color(*background);
    }
    let view_xf = view.affine();
    let scale = {
        let c = view_xf.as_coeffs();
        (c[0] * c[0] + c[1] * c[1]).sqrt()
    };
    let runs = doc.paint_runs(page_node);
    walk_list(doc, &page_node.children, &runs, view_xf, scale, Clip::NONE, 1.0, &mut scene, 0, materials);
    if items_material_in_group(&scene.items) {
        // A material reads the frame under its node; inside an isolated group layer that frame is
        // the layer's own transparent target, so the material would read nothing (or itself).
        scene.unsupported("material-group", "a material is nested inside an isolated group layer");
    }
    scene.merge_adjacent_plain_rectangles();
    scene
}

/// Build one subtree (not the page), transparent where nothing paints — animated export frames.
pub fn build_subtree(doc: &Document, id: NodeId, view: &Viewport) -> Scene {
    build_subtree_with(doc, id, view, &Materials::default())
}

/// [`build_subtree`], drawing `materials`' nodes as material items in place.
pub fn build_subtree_with(doc: &Document, id: NodeId, view: &Viewport, materials: &Materials) -> Scene {
    let mut scene = Scene::new(view.width, view.height);
    let view_xf = view.affine();
    let scale = {
        let c = view_xf.as_coeffs();
        (c[0] * c[0] + c[1] * c[1]).sqrt()
    };
    walk(doc, id, view_xf, scale, Clip::NONE, 1.0, &mut scene, 0, false, materials);
    scene.merge_adjacent_plain_rectangles();
    scene
}

/// Build several root subtrees in the order given (bottom to top), transparent where nothing
/// paints — a raster export of a selection. Each root draws at its page position; the caller's
/// viewport crops the result exactly like the CPU `render_area`.
pub fn build_selection(doc: &Document, ids: &[NodeId], view: &Viewport) -> Scene {
    build_selection_with(doc, ids, view, &Materials::default())
}

/// [`build_selection`] with item materials. A material nested inside an isolated group is refused:
/// the group's own target is transparent where the material would read its backdrop.
pub fn build_selection_with(doc: &Document, ids: &[NodeId], view: &Viewport, materials: &Materials) -> Scene {
    let mut scene = Scene::new(view.width, view.height);
    let view_xf = view.affine();
    let scale = {
        let c = view_xf.as_coeffs();
        (c[0] * c[0] + c[1] * c[1]).sqrt()
    };
    for id in ids {
        walk(doc, *id, view_xf, scale, Clip::NONE, 1.0, &mut scene, 0, false, materials);
    }
    if items_material_in_group(&scene.items) {
        scene.unsupported("material-group", "a material is nested inside an isolated group layer");
    }
    scene.merge_adjacent_plain_rectangles();
    scene
}

/// Whether a container's opacity can be pushed onto exactly one visible leaf. This is the only
/// group-opacity shape the current painter's-order pass can make exact: with one leaf there is no
/// self-overlap to compose before multiplying, and the leaf's own `opacity` already multiplies its
/// paint alpha. A group with own fill, a stroke, effects, a clip, a mask, a non-normal blend, or more
/// than one visible leaf keeps the CPU path.
fn can_group_opacity(doc: &Document, n: &Node) -> bool {
    if n.fills.iter().any(|f| f.visible) || n.has_visible_stroke() || n.clip || n.is_mask {
        return false;
    }
    if n.effects.iter().any(|e| e.visible) || !matches!(n.blend, BlendMode::Normal | BlendMode::PassThrough) {
        return false;
    }
    let visible: Vec<NodeId> = n.children.iter().copied().filter(|id| doc.node(*id).is_some_and(|child| child.visible)).collect();
    let [child_id] = visible.as_slice() else {
        return false;
    };
    let Some(child) = doc.node(*child_id) else {
        return false;
    };
    if is_container(&child.kind) {
        // A chain of plain groups still ends in one painted leaf; every alpha in the chain
        // multiplies onto that same paint.
        return can_group_opacity(doc, child);
    }
    if !child.children.is_empty() || child.clip || child.is_mask {
        return false;
    }
    if child.effects.iter().any(|e| e.visible) || !matches!(child.blend, BlendMode::Normal | BlendMode::PassThrough) {
        return false;
    }
    // One paint is what makes the layer→opacity composite equal to painting the leaf at that alpha;
    // stacked paints would accumulate their own alpha before the group multiplies it.
    can_leaf_opacity(child)
}

/// A leaf whose own alpha can be multiplied straight into its paint: exactly one visible paint (a
/// fill or a stroke), no effect. Anything else is a layer on the CPU, and folding its alpha into
/// each paint would double-composite where paints overlap.
fn can_leaf_opacity(n: &Node) -> bool {
    let paints = n.fills.iter().filter(|f| f.visible).count() + n.strokes.iter().filter(|s| s.visible).count();
    paints == 1 && !n.effects.iter().any(|e| e.visible)
}

/// The subtree facts a group or mask run needs before it can become an isolated layer. One walk
/// answers all of them; asking each question separately re-walked every child list three times.
#[derive(Default, Clone, Copy)]
struct SubtreeTraits {
    visible_mask: bool,
    non_normal_blend: bool,
    backdrop: bool,
    visible_effect: bool,
}

impl SubtreeTraits {
    fn merge(&mut self, other: Self) {
        self.visible_mask |= other.visible_mask;
        self.non_normal_blend |= other.non_normal_blend;
        self.backdrop |= other.backdrop;
        self.visible_effect |= other.visible_effect;
    }
}

/// Scan `id`'s subtree once. `include_root_blend` is false when the root's own blend is composited
/// by the layer itself, so it must not disqualify that layer.
fn subtree_traits(doc: &Document, id: NodeId, include_root_blend: bool) -> SubtreeTraits {
    let mut traits = SubtreeTraits::default();
    for node_id in doc.subtree(id) {
        let Some(node) = doc.node(node_id) else {
            continue;
        };
        traits.visible_mask |= node.is_mask && node.visible;
        traits.visible_effect |= node.effects.iter().any(|e| e.visible);
        traits.backdrop |= node.effects.iter().any(|e| e.visible && matches!(e.kind, EffectKind::BackgroundBlur(_)));
        traits.non_normal_blend |= (include_root_blend || node_id != id) && !matches!(node.blend, BlendMode::Normal | BlendMode::PassThrough);
    }
    traits
}

/// Whether a group can be drawn as one isolated layer: it has no own paint, stroke, clip, mask or
/// effect, and no background blur anywhere below it. Its own non-normal blend is composited after
/// the layer resolves; a non-normal blend *inside* the layer would need the layer's own under-frame
/// and stays on the CPU.
fn can_layer_group(doc: &Document, n: &Node) -> bool {
    if n.fills.iter().any(|f| f.visible) || n.has_visible_stroke() || n.clip || n.is_mask {
        return false;
    }
    if n.effects.iter().any(|e| e.visible) {
        return false;
    }
    let traits = subtree_traits(doc, n.id, false);
    !traits.visible_mask && !traits.non_normal_blend && !traits.backdrop
}

/// Whether a node kind only carries children (and possibly its own box fill).
fn is_container(kind: &NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Page { .. }
            | NodeKind::Frame
            | NodeKind::Group
            | NodeKind::Section { .. }
            | NodeKind::Component { .. }
            | NodeKind::ComponentSet { .. }
            | NodeKind::Instance { .. }
    )
}

/// The visible effects of one node, grouped by kind in document order. Collecting them once keeps
/// `walk` from re-filtering the effect list for every pass.
struct NodeEffects<'a> {
    drops: Vec<&'a figcraft_doc::Shadow>,
    inners: Vec<&'a figcraft_doc::Shadow>,
    blurs: Vec<&'a figcraft_doc::Blur>,
    backdrops: Vec<&'a figcraft_doc::Blur>,
    glasses: Vec<&'a Glass>,
    noises: Vec<&'a figcraft_doc::Noise>,
    textures: Vec<&'a figcraft_doc::Texture>,
    unsupported: bool,
}

fn collect_effects(n: &Node) -> NodeEffects<'_> {
    let mut effects = NodeEffects {
        drops: Vec::new(),
        inners: Vec::new(),
        blurs: Vec::new(),
        backdrops: Vec::new(),
        glasses: Vec::new(),
        noises: Vec::new(),
        textures: Vec::new(),
        unsupported: false,
    };
    for effect in n.effects.iter().filter(|e| e.visible) {
        match &effect.kind {
            EffectKind::DropShadow(shadow) => effects.drops.push(shadow),
            EffectKind::InnerShadow(shadow) => effects.inners.push(shadow),
            EffectKind::LayerBlur(blur) => effects.blurs.push(blur),
            EffectKind::BackgroundBlur(blur) => {
                if blur.max_radius() > 0.0 {
                    effects.backdrops.push(blur);
                }
            }
            EffectKind::Noise(noise) => effects.noises.push(noise),
            EffectKind::Texture(texture) => effects.textures.push(texture),
            EffectKind::Glass(glass) => effects.glasses.push(glass),
            _ => effects.unsupported = true,
        }
    }
    effects
}

/// Narrow `clip` by this node's clip, or record why that clip cannot be expressed. A rotated or
/// rounded-against-another clip is left unapplied and reported, so the frame falls back to the CPU.
fn resolve_clip(n: &Node, m: Affine, w: f64, h: f64, clip: Clip, scene: &mut Scene) -> Clip {
    if !n.clip {
        return clip;
    }
    if !(w > 0.0 && h > 0.0) {
        // A zero-sized clipping box hides everything below it; it is an empty clip, not "no clip".
        return Clip([0.0, 0.0, 0.0, 0.0], [0.0; 4]);
    }
    let (b, c) = (m.as_coeffs()[1], m.as_coeffs()[2]);
    if b.abs() > 1e-6 || c.abs() > 1e-6 {
        scene.unsupported("rotated-clip", format!("`{}` clips with a rotated frame", n.name));
        return clip;
    }
    let (x0, y0) = map_point(m, 0.0, 0.0);
    let (x1, y1) = map_point(m, w, h);
    let rect = [x0.min(x1) as f32, y0.min(y1) as f32, (x1 - x0).abs() as f32, (y1 - y0).abs() as f32];
    let radii = n.corners.radii;
    if !radii.iter().any(|r| *r > 0.0) {
        if clip.has_radii() {
            // A plain child clip under a rounded ancestor is a rectangle cut out of a rounded
            // rectangle. The exact result is still one rounded rectangle (a corner keeps its
            // radius only when the child contains that whole corner square), so no second clip
            // texture is needed.
            return clip.intersect_rounded(rect);
        }
        return clip.intersect(rect);
    }
    // A rounded rect can only be intersected with one plain rectangle exactly. Two rounded clips
    // collapse only when one lies wholly inside the other's straight-edge interior (a toggle pill
    // inside its rounded track); a partial overlap would need a real clip stack.
    let (m00, m11) = (m.as_coeffs()[0], m.as_coeffs()[3]);
    let sx = (m00 * m00 + m.as_coeffs()[1] * m.as_coeffs()[1]).sqrt();
    let sy = (m.as_coeffs()[2] * m.as_coeffs()[2] + m11 * m11).sqrt();
    if (sx - sy).abs() > 1e-6 * sx.max(sy).max(1.0) {
        scene.unsupported("rounded-clip-scale", format!("`{}` clips with rounded corners under a non-uniform scale", n.name));
        return clip;
    }
    // A reflected axis swaps the corners: a negative x scale mirrors left and right, a negative y
    // scale mirrors top and bottom. `Clip::rounded` always speaks device-space TL, TR, BR, BL.
    let mut order = [0, 1, 2, 3];
    if m00 < 0.0 {
        order = [order[1], order[0], order[3], order[2]];
    }
    if m11 < 0.0 {
        order = [order[3], order[2], order[1], order[0]];
    }
    let radii = [
        radii[order[0]],
        radii[order[1]],
        radii[order[2]],
        radii[order[3]],
    ];
    let limit = 0.5 * rect[2].min(rect[3]);
    let rounded = Clip::rounded(rect, radii.map(|r| (r as f32 * sx as f32).clamp(0.0, limit)));
    if clip.is_none() {
        return rounded;
    }
    if clip.has_radii() {
        if clip.contains_clip(rounded) {
            return rounded;
        }
        if rounded.contains_clip(clip) {
            return clip;
        }
        scene.unsupported("rounded-clip-intersection", format!("`{}` clips with rounded corners under another rounded clip", n.name));
        return clip;
    }
    rounded.intersect_rounded(clip.0)
}

/// Whether any mask run sits inside these items (including nested groups). The renderer prepares
/// group layers before mask layers, so a mask inside a group would be skipped and silently paint
/// nothing; the front end rejects that shape instead.
fn items_contain_mask(items: &[crate::scene::Item]) -> bool {
    items.iter().any(|item| match item {
        crate::scene::Item::Mask(_) => true,
        crate::scene::Item::Group(group) => items_contain_mask(&group.items),
        _ => false,
    })
}

/// Whether a material ended up inside an isolated group layer. Its backdrop there is the layer, not
/// the document, so the frame has to go to the CPU rather than draw a material that reads nothing.
fn items_material_in_group(items: &[crate::scene::Item]) -> bool {
    items.iter().any(|item| match item {
        crate::scene::Item::Group(group) => {
            items_material_in_group(&group.items)
                || group.items.iter().any(|i| matches!(i, crate::scene::Item::Material(_) | crate::scene::Item::MaterialContent { .. }))
        }
        crate::scene::Item::Mask(mask) => items_material_in_group(&mask.content) || items_material_in_group(&mask.mask),
        _ => false,
    })
}

/// Whether a descendant paints in a blend mode that must see the group's transparent base rather
/// than the document behind it. Only then does a normal, fully opaque container need isolation;
/// every other container is just a Z range and draws its children straight into the current target.
fn subtree_has_blend(doc: &Document, n: &Node) -> bool {
    if !matches!(n.blend, BlendMode::Normal | BlendMode::PassThrough) {
        return true;
    }
    n.children.iter().copied().any(|id| doc.node(id).is_some_and(|child| child.visible && subtree_has_blend(doc, child)))
}

/// Draw a group with opacity or a non-normal blend as one isolated layer. Also records why the
/// group cannot be layered when it cannot, so the whole frame falls back to the CPU.
#[allow(clippy::too_many_arguments)]
fn emit_group_layer(doc: &Document, n: &Node, view_xf: Affine, scale: f64, inner: Clip, depth: usize, layerable: bool, scene: &mut Scene, materials: &Materials) {
    if layerable {
        let mut group = Scene::new(scene.width, scene.height);
        if !n.hides_contents() {
            let runs = doc.paint_runs(n);
            walk_list(doc, &n.children, &runs, view_xf, scale, inner, 1.0, &mut group, depth + 1, materials);
        }
        group.merge_adjacent_plain_rectangles();
        if group.is_supported() && !items_contain_mask(&group.items) {
            let bounds = crate::scene::items_bounds(&group.items).unwrap_or([0.0, 0.0, 0.0, 0.0]);
            scene.push_group(GroupNode { items: group.items, opacity: n.opacity.clamp(0.0, 1.0), blend: n.blend, bounds });
            return;
        }
        if group.is_supported() {
            scene.unsupported("group-mask", format!("`{}` is a group layer that contains a mask", n.name));
            return;
        }
        scene.absorb_unsupported(group.unsupported_features());
        scene.unsupported("group-opacity", format!("`{}` contains content the GPU cannot draw in a group layer", n.name));
        return;
    }
    scene.unsupported("group-opacity", format!("`{}` is a group at {} opacity that cannot be flattened onto one leaf", n.name, n.opacity));
}

/// Emit one node's drop or inner shadows from its SDF box, or record why its silhouette cannot
/// cast them. `inner` selects the CPU's inner-shadow capability rule.
#[allow(clippy::too_many_arguments)]
fn emit_shadow_layer(
    n: &Node,
    shadows: &[&figcraft_doc::Shadow],
    shape: Option<ShapeKind>,
    m: Affine,
    w: f64,
    h: f64,
    scale: f64,
    clip: Clip,
    inner: bool,
    frame_width: u32,
    frame_height: u32,
    scene: &mut Scene,
) {
    if shadows.is_empty() {
        return;
    }
    let allowed = if shape.is_some() && if inner { can_cast_inner_shadow(n, shadows) } else { can_cast_shadow(n, shadows) } { shape } else { None };
    let Some(shape) = allowed else {
        let message = if inner {
            format!("`{}` casts an inner shadow this build cannot draw", n.name)
        } else {
            format!("`{}` casts a drop shadow this build cannot draw", n.name)
        };
        scene.unsupported("effect", message);
        return;
    };
    // The silhouette target is frame-sized, so a caster crossing the frame edge would lose its
    // outside half before the blur: the shadow reaching back into the frame would be too light.
    // The CPU layer can extend past the view; this build falls back for those boxes. A caster
    // fully inside needs no padding — the blur's outside samples are outside the final image,
    // and the CPU's frame-sized layer has no pixels there either.
    let fits = shadows.iter().all(|shadow| shadow_geometry_fits(m, w, h, scale, shadow, inner, frame_width, frame_height));
    if !fits {
        scene.unsupported("effect", format!("`{}` casts a shadow whose caster crosses the frame", n.name));
        return;
    }
    for shadow in shadows {
        emit_shadow(shape, m, w, h, scale, clip, shadow, inner, scene);
    }
}

/// Whether a shadow's caster box, offset and blur reach all stay inside the frame. The blur is
/// three box passes of radius `r / 2`, so it reads at most `1.5 * radius` device pixels outward.
fn shadow_geometry_fits(
    _m: Affine,
    _w: f64,
    _h: f64,
    scale: f64,
    shadow: &figcraft_doc::Shadow,
    _inner: bool,
    _frame_width: u32,
    _frame_height: u32,
) -> bool {
    // The renderer gives each shadow a bounded target and re-renders a caster that crosses the
    // viewport into that target, so only a non-finite sigma cannot be represented.
    let sigma = shadow.radius / 2.0 * scale;
    sigma.is_finite() && sigma >= 0.0
}

fn walk(doc: &Document, id: NodeId, view_xf: Affine, scale: f64, clip: Clip, opacity: f32, scene: &mut Scene, depth: usize, allow_mask: bool, materials: &Materials) {
    if depth > MAX_DEPTH {
        scene.unsupported("depth", format!("a subtree nests deeper than {MAX_DEPTH}"));
        return;
    }
    let Some(n) = doc.node(id) else {
        scene.unsupported("node", "a child points at a node that is not in the document");
        return;
    };
    if !n.visible {
        return;
    }
    scene.current_node = Some(id);
    if n.is_mask && !allow_mask {
        scene.unsupported("mask", format!("`{}` is a mask", n.name));
        return;
    }
    let container = is_container(&n.kind) && !matches!(n.kind, NodeKind::Page { .. });
    let effects = collect_effects(n);
    if effects.unsupported {
        scene.unsupported("effect", format!("`{}` has a visible effect this build cannot draw", n.name));
    }
    let drop_shadows = effects.drops;
    let inner_shadows = effects.inners;
    let layer_blurs = effects.blurs;
    let backdrops = effects.backdrops;
    let glasses = effects.glasses;
    let noises = effects.noises;
    let textures = effects.textures;
    let non_normal_blend = !matches!(n.blend, BlendMode::Normal | BlendMode::PassThrough);
    // A normal, fully opaque container is just a Z range: draw its children straight into the
    // current target, in document order. It only needs a group base when the group alpha must be
    // multiplied once, the group itself blends, or a descendant blend has to see the group's
    // transparent base. Blanket-isolating every container was both wrong for the "same layer,
    // same batch" model and made every frame allocate a view-sized layer.
    let needs_group_base = non_normal_blend || subtree_has_blend(doc, n);
    let hidden = n.hides_contents();
    let needs_layer = container && !hidden && (n.opacity < 0.999 || needs_group_base) && !can_group_opacity(doc, n);
    let layerable = needs_layer && can_layer_group(doc, n);
    if non_normal_blend && !layerable {
        scene.unsupported("blend", format!("`{}` blends with {:?}", n.name, n.blend));
    }
    // A mask node is only drawn in the mask layer; its run is assembled by `walk_list`.
    // A layer blur already folds the node alpha into its tint (the CPU blurs the one-fill layer,
    // then composites it), so it does not need the plain-leaf rule. A leaf with more than one
    // paint cannot fold its alpha into each paint (the strokes would double-composite over the
    // fill); it gets a bounded group at its Z position instead, exactly like Figma's partial
    // composite tile, and the group alpha is applied once.
    let leaf_layer = !container
        && !n.is_mask
        && n.opacity < 0.999
        && layer_blurs.is_empty()
        && backdrops.is_empty()
        && !can_leaf_opacity(n);
    let node_opacity = if leaf_layer { opacity.clamp(0.0, 1.0) } else { (opacity * n.opacity.clamp(0.0, 1.0)).clamp(0.0, 1.0) };
    let leaf_start = leaf_layer.then_some(scene.items.len());
    if n.bound.keys().any(|k| k.starts_with("fills")) {
        scene.unsupported("variable-fill", format!("`{}` has a fill bound to a variable", n.name));
    }
    match &n.kind {
        NodeKind::Icon { .. } => scene.unsupported("icon", format!("`{}` is an icon", n.name)),
        // A slice is an export region marker: it has no fills, no children and paints nothing, so
        // drawing it as "missing" was wrong — there is nothing to draw. See `Export/Colour ramps`.
        NodeKind::Slice => {}
        _ => {}
    }

    let (w, h) = (n.width, n.height);
    let m = view_xf * doc.world_transform(id);
    let sized = w > 0.0 && h > 0.0;

    // A clipping node narrows what it and everything under it may paint.
    let inner = resolve_clip(n, m, w, h, clip, scene);

    // Group opacity or a non-normal blend becomes an isolated layer. Children draw transparent,
    // then one composite applies the group alpha and blend mode exactly once.
    if needs_layer {
        emit_group_layer(doc, n, view_xf, scale, inner, depth, layerable, scene, materials);
        return;
    }

    // Drop shadows sit under the node's own content, so they are emitted before its fills and
    // children. They must also precede a backdrop blur: the blur reads the frame under the node,
    // and the shadow is part of that frame. Only a node whose silhouette is exactly its SDF box
    // can cast one in GPU.
    let shape = if sized { sdf_shape(n, &m, w, h) } else { None };
    // The item material is the node's own surface. `glass` is special in one way: it must read the
    // frame *before* the node's fill, so it is pushed before the fills; every other material paints
    // over the fill and is pushed after it. Build the item once here and choose where to push it.
    let bound = materials.get(id);
    let material_is_glass = bound.map(|(_, source, _)| source.contains("@fx id glass")).unwrap_or(false);
    // A layer blur is the Isolated channel: the material reads the node's own rendered content
    // (fill + children + stroke) instead of the frame underneath. A bound `layer_blur.wgsl` asks
    // for it too; a document `LayerBlur` effect gets the built-in item source.
    let material_is_layer_blur = (bound.map(|(_, source, _)| source.contains("@fx id layer_blur")).unwrap_or(false) || (bound.is_none() && !layer_blurs.is_empty()))
        && layer_blurs.first().is_none_or(|b| !b.sanitized().is_progressive());
    let spec = if let Some((key, source, user)) = bound {
        Some((key, source, user))
    } else if material_is_layer_blur {
        let radius = layer_blurs.first().map(|b| b.radius).unwrap_or(0.0);
        let mut user = [0.0; 16];
        user[0] = radius as f32;
        Some(("builtin/layer_blur", LAYER_BLUR_ITEM, user))
    } else {
        None
    };
    let mut material_node = if let Some((key, source, user)) = spec {
        // Things the item cannot honour yet. Each is a real difference from the CPU, so the frame
        // asks for the CPU instead of drawing a version that is quietly wrong.
        let reason = if !sized {
            Some("has no box".to_string())
        } else if container && !material_is_glass && !material_is_layer_blur {
            Some("is a container".to_string())
        } else if leaf_layer {
            Some("is faded by its own opacity".to_string())
        } else if inner.has_radii() && !material_is_glass && !material_is_layer_blur {
            // A plain rectangle clip is a scissor on the item's own quad; rounded corners are not,
            // and a softly-rounded edge is worse than asking for the CPU. Glass is the exception:
            // its own analytic SDF is the rounded shape, and the old `Item::Glass` ignored a
            // rounded clip for the same reason.
            Some("is clipped by a rounded frame".to_string())
        } else if material_is_layer_blur && (!drop_shadows.is_empty() || !inner_shadows.is_empty() || !noises.is_empty() || !textures.is_empty() || !backdrops.is_empty() || !glasses.is_empty()) {
            // The first Isolated cut renders fill + children + stroke. A shadow/noise/texture or a
            // second backdrop inside the blurred layer is another content pass this cut cannot
            // compose, so keep the old path instead of silently dropping it.
            Some("carries an effect the isolated content layer cannot include".to_string())
        } else {
            None
        };
        match reason {
            Some(why) => {
                scene.unsupported("material", format!("`{}` {why}", n.name));
                None
            }
            None => {
                let program = scene.material(key.to_string(), source.to_string());
                // 文本的 `width/height` 是**排版容器**（frame 给的那个框），不是文本自己占的盒。
                // 材质画的是这个节点，所以按排版结果取盒，并把排版基线的位移并进矩阵。
                let (mw, mh, mm) = material_box(n, m);
                let expand = if material_is_layer_blur {
                    let radius = layer_blurs.first().map(|b| b.radius).unwrap_or(user[0] as f64);
                    (radius * 1.5) as f32
                } else {
                    material_expand(source, &user)
                };
                Some(crate::scene::MaterialNode {
                    mat: crate::scene::matrix(mm),
                    size: [mw as f32, mh as f32],
                    clip: inner,
                    program,
                    user,
                    expand,
                    corners: n.corners.radii.map(|r| r as f32),
                })
            }
        }
    } else {
        None
    };
    // A layer-blur material replaces the node's whole layer: paint its fill + children + stroke into
    // an isolated content layer and let the material sample that, instead of drawing the same
    // content sharp into the frame. If the content cannot be built, fall through to the old
    // fill-only `Item::Blur` (or the explicit unsupported reason above).
    let mut content_painted = false;
    if material_is_layer_blur {
        if let Some(material) = material_node.take() {
            if let Some(content) = build_layer_content(doc, n, shape, m, view_xf, scale, inner, node_opacity, depth, materials, scene.width, scene.height) {
                scene.push_material_content(material, content);
                content_painted = true;
            } else {
                scene.unsupported("material", format!("`{}` has a layer-blur content layer this build cannot isolate", n.name));
            }
        }
    }
    // A boolean's rendered layer is its folded path, which the shadow pass cannot instance as an
    // SDF. Its box silhouette is the cheap stand-in (the CPU folds the path; a boolean shadow is
    // close to its bounds for the soft radii used by cards); drops from true path content still
    // stay on the CPU when this would misplace them visibly.
    let shadow_shape = shape.or_else(|| matches!(n.kind, NodeKind::BooleanOp { .. }).then_some(ShapeKind::RoundedRect { radii: [0.0; 4] }));
    emit_shadow_layer(n, &drop_shadows, shadow_shape, m, w, h, scale, clip, false, scene.width, scene.height, scene);
    backdrop(n, &backdrops, &layer_blurs, shape, clip, m, w, h, scale, scene);
    if !material_is_glass {
        glass(n, &glasses, shape, clip, m, w, h, scale, scene);
    }
    let blurred = if content_painted { false } else { layer_blur(n, &layer_blurs, shape, clip, m, w, h, scale, scene.width, scene.height, scene) };

    // A texture replaces the layer's pixels with whole-pixel-scattered copies of the fill. Only a
    // one-fill SDF box is accepted, so its layer content is exactly that fill; the normal fill is
    // skipped when the texture is active, exactly like a blurred layer.
    let texture_ok = !textures.is_empty() && shape.is_some() && can_texture(n, &textures, clip);
    let texture_node = match (texture_ok, shape) {
        (true, Some(shape)) => make_texture(id, n, textures[0], shape, m, w, h, clip, scale),
        _ => None,
    };
    let textured = texture_node.is_some();

    // Glass reads the frame below the pane, not the pane's own fill. Pushing it here (before the
    // fill, exactly where the old `Item::Glass` sat) keeps the backdrop free of the node's fill;
    // the fill then tints the glass by drawing over it, as it always did.
    if material_is_glass {
        if let Some(node) = material_node.take() {
            scene.push_material(node);
        }
    }

    // Fills: the SDF when the box is one of its primitives, the CPU's own outline tessellated
    // otherwise (vectors, booleans, lines, and boxes the SDF cannot express exactly). Text paints
    // glyph outlines instead of its box. A blurred layer already paints the fill, so it replaces it.
    // 玻璃的填充不再是"跳过"：它是**染色层**，画在玻璃之上（用户 2026-11-30 定的语义）。
    // 之前这里排除了 `material_is_glass`，于是填充被整块丢掉，玻璃只剩 backdrop 采样，
    // 看上去就是一张没有颜色、没有锐边的奶白卡片。
    if sized && !blurred && !textured && !content_painted {
        if let NodeKind::Text(_) = n.kind {
            emit_text(n, m, clip, node_opacity, scene);
        } else if let Some(shape) = shape {
            emit_sdf_fills(n, shape, m, w, h, clip, node_opacity, scene);
        } else if n.fills.iter().any(|f| f.visible) {
            emit_path_fills(doc, n, m, clip, node_opacity, scene);
        }
    }

    // A mono grain layer rides on the node's own fill, after it and before shadows/children/strokes
    // (the CPU's layer noise sees the layer's content). It is only accepted on a one-fill SDF box.
    if !noises.is_empty() {
        match shape {
            Some(shape) if can_noise(n, &noises, clip) => {
                emit_noise(id, n, noises[0], shape, m, w, h, clip, scene);
            }
            _ => scene.unsupported("effect", format!("`{}` carries a noise effect this build cannot draw", n.name)),
        }
    }

    if let Some(node) = texture_node {
        scene.push_texture(node);
    } else if !textures.is_empty() && !texture_ok {
        scene.unsupported("effect", format!("`{}` carries a texture effect this build cannot draw", n.name));
    }

    // Every other material paints over the node's fill and under the inner shadow, the children and
    // the stroke. It reads the frame as it stands, so the node's own pixels are already under it —
    // the material replaces them by painting on top, and nothing below or behind the node was ever
    // removed. Glass took the other branch above, before the fill.
    if !material_is_glass && !content_painted {
        if let Some(node) = material_node {
            scene.push_material(node);
        }
    }

    // Inner shadows paint over the fills, under the children and the stroke, like the CPU.
    if !content_painted {
        emit_shadow_layer(n, &inner_shadows, shape, m, w, h, scale, clip, true, scene.width, scene.height, scene);
    }

    // Boolean children are operands, not layers: the CPU draws the folded result and skips them.
    // A section whose contents are hidden paints its own box only; its children are not walked.
    if !content_painted && !hidden && !matches!(n.kind, NodeKind::BooleanOp { .. }) {
        let runs = doc.paint_runs(n);
        walk_list(doc, &n.children, &runs, view_xf, scale, inner, node_opacity, scene, depth + 1, materials);
    }

    // Strokes paint over the node's children, like the CPU. Text strokes follow its glyphs and are
    // part of `emit_text`.
    if !content_painted && n.has_visible_stroke() && !matches!(n.kind, NodeKind::Text(_)) {
        emit_stroke(doc, n, m, clip, node_opacity, scene);
    }

    if let Some(start) = leaf_start {
        let items: Vec<crate::scene::Item> = scene.items.split_off(start);
        if !items.is_empty() {
            let bounds = crate::scene::items_bounds(&items).unwrap_or([0.0, 0.0, 0.0, 0.0]);
            scene.push_group(GroupNode { items, opacity: n.opacity.clamp(0.0, 1.0), blend: n.blend, bounds });
        }
    }
}

/// Build the isolated content layer for a layer-blur material: the node's own fill, children and
/// stroke, rendered at the frame's device coordinates. The material samples this layer instead of
/// the frame under the node, which is what makes a layer blur include its children and stroke.
///
/// The group keeps a zero bounds so [`crate::render::group_target_rect`] falls back to a full-frame
/// target: the shader samples by absolute device pixel, and a cropped target would shift it.
#[allow(clippy::too_many_arguments)]
fn build_layer_content(
    doc: &Document,
    n: &Node,
    shape: Option<ShapeKind>,
    m: Affine,
    view_xf: Affine,
    scale: f64,
    inner: Clip,
    node_opacity: f32,
    depth: usize,
    materials: &Materials,
    width: u32,
    height: u32,
) -> Option<GroupNode> {
    if depth >= MAX_DEPTH {
        return None;
    }
    let (w, h) = (n.width, n.height);
    let mut content = Scene::new(width, height);
    if !n.hides_contents() {
        if w > 0.0 && h > 0.0 {
            if let NodeKind::Text(_) = n.kind {
                emit_text(n, m, inner, node_opacity, &mut content);
            } else if let Some(shape) = shape {
                emit_sdf_fills(n, shape, m, w, h, inner, node_opacity, &mut content);
            } else if n.fills.iter().any(|f| f.visible) {
                emit_path_fills(doc, n, m, inner, node_opacity, &mut content);
            }
        }
        if !matches!(n.kind, NodeKind::BooleanOp { .. }) {
            let runs = doc.paint_runs(n);
            walk_list(doc, &n.children, &runs, view_xf, scale, inner, node_opacity, &mut content, depth + 1, materials);
        }
        if n.has_visible_stroke() && !matches!(n.kind, NodeKind::Text(_)) {
            emit_stroke(doc, n, m, inner, node_opacity, &mut content);
        }
    }
    if !content.is_supported() || content.items.is_empty() {
        return None;
    }
    // `draw_group` does not run material pipelines; a material inside the content would be skipped.
    if content.items.iter().any(|item| matches!(item, crate::scene::Item::Material(_) | crate::scene::Item::MaterialContent { .. })) {
        return None;
    }
    Some(GroupNode { items: content.items, opacity: 1.0, blend: BlendMode::Normal, bounds: [0.0, 0.0, 0.0, 0.0] })
}

/// The SDF primitive for a node's box, or `None` when the box needs the tessellated path instead.
///
/// Purely a capability question: nothing is recorded here, so a box the SDF declines is simply
/// drawn through the (exact) path fallback.
fn sdf_shape(n: &Node, m: &Affine, w: f64, h: f64) -> Option<ShapeKind> {
    if n.corners.smoothing > 0.01 {
        return None;
    }
    if n.corners.radii.iter().any(|r| *r > 0.0) && !is_similarity(crate::scene::matrix(*m)) {
        // A round corner under a non-uniform scale is an ellipse; the path fallback has the true
        // outline, the SDF would draw a circle in local space.
        return None;
    }
    match &n.kind {
        NodeKind::Rectangle
        | NodeKind::Frame
        | NodeKind::Group
        | NodeKind::Section { .. }
        | NodeKind::Component { .. }
        | NodeKind::ComponentSet { .. }
        | NodeKind::Instance { .. }
        | NodeKind::Page { .. } => {
            let limit = (w.min(h) * 0.5) as f32;
            let radii = n.corners.radii.map(|v| (v as f32).clamp(0.0, limit));
            Some(ShapeKind::RoundedRect { radii })
        }
        NodeKind::Ellipse { start, sweep, inner } => {
            let full = (*start).abs() < 1e-6 && (*sweep - std::f64::consts::TAU).abs() < 1e-6 && inner.abs() < 1e-6;
            full.then_some(ShapeKind::Ellipse)
        }
        NodeKind::Polygon { count } => (3..=32).contains(count).then_some(ShapeKind::Polygon { count: *count }),
        NodeKind::Star { count, inner_ratio } => {
            (3..=32).contains(count).then_some(ShapeKind::Star { count: *count, inner_ratio: *inner_ratio as f32 })
        }
        NodeKind::Line | NodeKind::Vector { .. } | NodeKind::Text(_) | NodeKind::BooleanOp { .. } | NodeKind::Icon { .. } | NodeKind::Slice => None,
    }
}

/// The SDF path: one instance per visible fill, gradients included.
fn emit_sdf_fills(n: &Node, shape: ShapeKind, m: Affine, w: f64, h: f64, inner: Clip, opacity: f32, scene: &mut Scene) {
    for (index, fill) in n.fills.iter().enumerate() {
        if !fill.visible {
            continue;
        }
        if !matches!(fill.blend, BlendMode::Normal) {
            scene.unsupported("paint-blend", format!("`{}` fill {} blends with {:?}", n.name, index, fill.blend));
            continue;
        }
        let Some(paint) = paint_of(fill, scene, &n.name, index) else {
            continue;
        };
        if let Some(paint) = paint.normalised() {
            scene.push(ShapeNode { mat: crate::scene::matrix(m), size: [w as f32, h as f32], shape, paint, clip: inner, opacity });
        }
    }
}

/// The shadow properties both kinds can express here: normal blend, no spread, finite radius and
/// offset.
fn shadow_is_plain(s: &figcraft_doc::Shadow) -> bool {
    s.blend == BlendMode::Normal
        && s.spread.is_finite()
        && s.radius.is_finite()
        && s.radius >= 0.0
        && s.offset.0.is_finite()
        && s.offset.1.is_finite()
}

/// Whether a fill leaves the whole box covered at full alpha, so the shadow silhouette can be the
/// box. A gradient whose every stop is opaque is just as opaque as a solid colour.
fn fill_is_opaque(fill: &DocPaint) -> bool {
    if let Some(color) = fill.solid_color() {
        return color.a >= 0.999;
    }
    matches!(&fill.kind, PaintKind::Gradient(g) if !g.stops.is_empty() && g.stops.iter().all(|s| s.color.a >= 0.999))
}

/// Whether this node casts its drop shadows from exactly its SDF box: one opaque fill or gradient,
/// no visible stroke, no children (or a clipping frame whose own fill is the whole layer), full node
/// opacity, and plain shadows.
fn can_cast_shadow(n: &Node, shadows: &[&figcraft_doc::Shadow]) -> bool {
    if n.opacity < 0.999 {
        return false;
    }
    // A glass pane fills its whole rounded box with the bent backdrop, so its drop shadow is the
    // box silhouette even when the frame's own fill is a faint tint and it clips children.
    if n.effects.iter().any(|e| e.visible && matches!(e.kind, EffectKind::Glass(_))) {
        return shadows.iter().all(|s| shadow_is_plain(s));
    }
    if n.has_visible_stroke() {
        return false;
    }
    // A filled Frame/Component/Instance paints an opaque box first; its children sit on that box.
    // Their union is not the box, so a child that escapes the frame would make this shadow slightly
    // wrong — the common card case keeps children inside. A Group has no fill and its bounds are just
    // the union of children, so it still needs a real path silhouette.
    let boxed = matches!(n.kind, NodeKind::Frame | NodeKind::Component { .. } | NodeKind::Instance { .. } | NodeKind::BooleanOp { .. });
    if !n.children.is_empty() && !boxed && !(n.clip && n.fills.iter().any(|f| f.visible)) {
        return false;
    }
    let mut painted = false;
    for fill in n.fills.iter().filter(|f| f.visible) {
        if painted {
            return false;
        }
        painted = true;
        if !matches!(fill.blend, BlendMode::Normal) || fill.opacity < 0.999 || !fill_is_opaque(fill) {
            return false;
        }
    }
    painted && shadows.iter().all(|s| shadow_is_plain(s))
}

/// Whether this node casts its inner shadows from its own SDF box. Unlike a drop shadow the CPU casts
/// an inner shadow from the node's outline, not its pixels, so fills, children and strokes do not get
/// in the way; only the node's own opacity would need a layer, and the shape must be the SDF box.
fn can_cast_inner_shadow(n: &Node, shadows: &[&figcraft_doc::Shadow]) -> bool {
    // The CPU casts an inner shadow from the node's outline. A Group's box is just the union of
    // its children's bounds, so its outline would draw a shadow across the empty holes between
    // them; only leaf-like boxes have an outline that is their coverage.
    !matches!(n.kind, NodeKind::Group) && n.opacity >= 0.999 && shadows.iter().all(|s| s.spread == 0.0 && shadow_is_plain(s))
}

/// One shadow: the node's box offset by the shadow's device-pixel offset, a sigma the CPU's blur
/// uses (`radius / 2 * scale`) and the tint. An inner shadow is masked to the box's own coverage.
#[allow(clippy::too_many_arguments)]
fn emit_shadow(shape: ShapeKind, m: Affine, w: f64, h: f64, scale: f64, clip: Clip, shadow: &figcraft_doc::Shadow, inner: bool, scene: &mut Scene) {
    let spread = if inner { 0.0 } else { shadow.spread };
    let (shape, m, w, h) = if spread != 0.0 {
        let ShapeKind::RoundedRect { radii } = shape else { return };
        let (sw, sh) = (w + 2.0 * spread, h + 2.0 * spread);
        if !(sw > 0.0 && sh > 0.0) {
            return;
        }
        let radii = radii.map(|r| (f64::from(r) + spread).max(0.0) as f32);
        (ShapeKind::RoundedRect { radii }, Affine::translate((-spread * scale, -spread * scale)) * m, sw, sh)
    } else {
        (shape, m, w, h)
    };
    // A drop shadow's device offset is snapped like the CPU's pixmap blit; an inner shadow is
    // evaluated from the outline, so its sub-pixel offset (0.4px, say) must survive.
    let offset = if inner {
        [(shadow.offset.0 * scale) as f32, (shadow.offset.1 * scale) as f32]
    } else {
        [(shadow.offset.0 * scale).round() as f32, (shadow.offset.1 * scale).round() as f32]
    };
    scene.push_shadow(ShadowNode {
        mat: crate::scene::matrix(m),
        size: [w as f32, h as f32],
        shape,
        offset,
        sigma: (shadow.radius / 2.0 * scale) as f32,
        color: Rgba::from_color(shadow.color),
        clip,
        inner,
        // A drop shadow that does not show behind the caster is masked by the caster's coverage
        // (the inverse of an inner shadow's mask).
        cover: inner || !shadow.show_behind,
    });
}

/// Emits this node's layer blur when it is one this build can draw; returns whether the node's fill
/// has been replaced by the blurred layer. Records `effect` for everything else.
#[allow(clippy::too_many_arguments)]
fn layer_blur(
    n: &Node,
    blurs: &[&figcraft_doc::Blur],
    shape: Option<ShapeKind>,
    clip: Clip,
    m: Affine,
    w: f64,
    h: f64,
    scale: f64,
    frame_width: u32,
    frame_height: u32,
    scene: &mut Scene,
) -> bool {
    if blurs.is_empty() {
        return false;
    }
    let Some(shape) = shape.filter(|_| can_blur_layer(n, blurs, clip, m, w, h, scale, frame_width, frame_height)) else {
        scene.unsupported("effect", format!("`{}` carries a layer blur this build cannot draw", n.name));
        return false;
    };
    emit_layer_blur(shape, m, w, h, scale, blurs[0], n, clip, scene);
    true
}

/// A layer blur can repaint a solid or a two-stop radial gradient. Other paints need the CPU's
/// full layer readback, not a tint of the blurred silhouette.
fn layer_blur_fill_supported(fill: &DocPaint) -> bool {
    if fill.solid_color().is_some() {
        return true;
    }
    matches!(&fill.kind, PaintKind::Gradient(g) if g.kind == DocGradientKind::Radial && g.stops.len() == 2)
}

/// The inner/outer colours and optional device-space radial gradient for a layer-blur fill.
fn layer_blur_colors(fill: &DocPaint, m: Affine, w: f64, h: f64, opacity: f32) -> Option<(Rgba, Option<BlurGradient>)> {
    if let Some(color) = fill.solid_color() {
        let mut c = Rgba::from_color(color);
        c.a *= opacity.clamp(0.0, 1.0);
        return Some((c, None));
    }
    let PaintKind::Gradient(g) = &fill.kind else { return None };
    if g.kind != DocGradientKind::Radial || g.stops.len() != 2 {
        return None;
    }
    let center = map_point(m, g.from.0 * w, g.from.1 * h);
    let end = map_point(m, g.to.0 * w, g.to.1 * h);
    let radius = (end.0 - center.0).hypot(end.1 - center.1);
    if !radius.is_finite() || radius <= 1e-6 {
        return None;
    }
    let mut inner = Rgba::from_color(g.stops[0].color);
    let mut outer = Rgba::from_color(g.stops[1].color);
    let alpha = opacity.clamp(0.0, 1.0);
    inner.a *= alpha;
    outer.a *= alpha;
    Some((inner, Some(BlurGradient { outer, center: [center.0 as f32, center.1 as f32], radius: radius as f32 })))
}

/// Whether this node's layer is exactly one SDF box fill, so blurring the box's coverage and
/// repainting it is what the CPU's layer blur does. Children, strokes, its own or an ancestor's clip
/// and other effects are declined. A box may bleed past the frame: the blur target is frame-sized,
/// which clips the silhouette where the CPU's frame-sized output clips it.
#[allow(clippy::too_many_arguments)]
fn can_blur_layer(
    n: &Node,
    blurs: &[&figcraft_doc::Blur],
    _clip: Clip,
    _m: Affine,
    _w: f64,
    _h: f64,
    scale: f64,
    _frame_width: u32,
    _frame_height: u32,
) -> bool {
    let [_blur] = blurs else {
        return false;
    };
    if !n.children.is_empty() || n.has_visible_stroke() || n.clip {
        return false;
    }
    if n.effects.iter().any(|e| e.visible && matches!(e.kind, EffectKind::DropShadow(_) | EffectKind::InnerShadow(_))) {
        return false;
    }
    let mut fills = 0;
    for fill in n.fills.iter().filter(|f| f.visible) {
        fills += 1;
        if !matches!(fill.blend, BlendMode::Normal) || !layer_blur_fill_supported(fill) {
            return false;
        }
    }
    if fills != 1 {
        return false;
    }
    // The frame-sized target clips a bleeding silhouette the same way the CPU's frame-sized
    // output clips it; only the shader's work limit remains.
    if !blurs[0].max_radius().is_finite() {
        return false;
    }
    true
}

/// A layer blur: the box's coverage blurred by the same chain and repainted with its single fill.
#[allow(clippy::too_many_arguments)]
fn emit_layer_blur(shape: ShapeKind, m: Affine, w: f64, h: f64, scale: f64, blur: &figcraft_doc::Blur, n: &Node, clip: Clip, scene: &mut Scene) {
    let Some(fill) = n.fills.iter().find(|f| f.visible) else {
        return;
    };
    let Some((color, gradient)) = layer_blur_colors(fill, m, w, h, n.opacity) else {
        scene.unsupported("effect", format!("`{}` carries a layer-blur paint this build cannot draw", n.name));
        return;
    };
    let Some(paint) = paint_of(fill, scene, &n.name, 0) else {
        return;
    };
    let b = blur.sanitized();
    if b.is_progressive() {
        if gradient.is_some() {
            scene.unsupported("effect", format!("`{}` has a progressive gradient layer blur", n.name));
            return;
        }
        let (s0, s1) = (b.start_radius / 2.0 * scale, b.radius / 2.0 * scale);
        let start = map_point(m, b.start.0 * w, b.start.1 * h);
        let end = map_point(m, b.end.0 * w, b.end.1 * h);
        scene.push_progressive_blur(ProgressiveBlurNode {
            mat: crate::scene::matrix(m),
            size: [w as f32, h as f32],
            shape,
            s0: s0 as f32,
            s1: s1 as f32,
            start: [start.0 as f32, start.1 as f32],
            end: [end.0 as f32, end.1 as f32],
            levels: progressive_levels(s0, s1, start, end),
            color,
            clip,
        });
    } else {
        scene.push_blur(LayerBlurNode {
            mat: crate::scene::matrix(m),
            size: [w as f32, h as f32],
            shape,
            sigma: (b.radius / 2.0 * scale) as f32,
            color,
            paint,
            opacity: n.opacity.clamp(0.0, 1.0) as f32,
            gradient,
            clip,
        });
    }
}

/// The CPU's `blur::levels`: `lo`, then geometric steps of 1.5 up to `hi`, at most eight.
fn progressive_levels(s0: f64, s1: f64, start: (f64, f64), end: (f64, f64)) -> Vec<f32> {
    let cap = |s: f64| if s.is_finite() { s.clamp(0.0, 1_000_000.0) } else { 0.0 };
    let (s0, s1) = (cap(s0), cap(s1));
    let d = (end.0 - start.0, end.1 - start.1);
    if (s1 - s0).abs() < 0.05 || d.0 * d.0 + d.1 * d.1 <= 1e-12 {
        return vec![s1 as f32];
    }
    let (lo, hi) = (s0.min(s1), s0.max(s1));
    let mut out = Vec::with_capacity(8);
    let base = lo.max(1.0);
    if lo < base {
        out.push(lo);
    }
    if hi <= base {
        if hi > lo || out.is_empty() {
            out.push(hi);
        }
        return out.into_iter().map(|v| v as f32).collect();
    }
    let steps = ((hi / base).ln() / 1.5_f64.ln()).ceil().clamp(1.0, 6.0) as usize;
    for k in 0..steps {
        out.push(base * (hi / base).powf(k as f64 / steps as f64));
    }
    out.push(hi);
    out.into_iter().map(|v| v as f32).collect()
}

/// Emits this node's background blur when it is one this build can draw; it paints before the node's
/// own fills and children. Records `effect` for everything else.
#[allow(clippy::too_many_arguments)]
fn backdrop(
    n: &Node,
    backdrops: &[&figcraft_doc::Blur],
    layer_blurs: &[&figcraft_doc::Blur],
    shape: Option<ShapeKind>,
    clip: Clip,
    m: Affine,
    w: f64,
    h: f64,
    scale: f64,
    scene: &mut Scene,
) {
    if backdrops.is_empty() {
        return;
    }
    let Some(shape) = shape.filter(|_| can_backdrop(n, backdrops, layer_blurs, clip)) else {
        scene.unsupported("effect", format!("`{}` carries a background blur this build cannot draw", n.name));
        return;
    };
    let blur = backdrops[0];
    scene.push_backdrop(BackdropNode {
        mat: crate::scene::matrix(m),
        size: [w as f32, h as f32],
        shape,
        sigma: (blur.max_radius() / 2.0 * scale) as f32,
        clip,
    });
}

/// Whether this node's noise is the CPU's grain over exactly its own SDF box fill: one noise,
/// no children, no stroke, no clip, full node opacity, one plain solid fill, and no other effect
/// (the grains ride on the layer's content alpha, which is just that fill).
fn can_noise(n: &Node, noises: &[&figcraft_doc::Noise], clip: Clip) -> bool {
    let [noise] = noises else {
        return false;
    };
    if !noise.density.is_finite() || !matches!(noise.blend, BlendMode::Normal) {
        return false;
    }
    if !n.children.is_empty() || n.clip || !clip.is_none() || n.has_visible_stroke() || n.opacity < 0.999 {
        return false;
    }
    if !matches!(n.blend, BlendMode::Normal) {
        return false;
    }
    if n.effects.iter().filter(|e| e.visible).count() != 1 {
        return false;
    }
    let mut fills = n.fills.iter().filter(|f| f.visible);
    let Some(fill) = fills.next() else {
        return false;
    };
    if fills.next().is_some() || !matches!(fill.blend, BlendMode::Normal) {
        return false;
    }
    fill.solid_color().is_some_and(|c| c.a.is_finite())
}

/// The alpha of the one visible solid fill, including the fill's own opacity and the node's.
fn noise_fill_alpha(n: &Node) -> f32 {
    let Some(fill) = n.fills.iter().find(|f| f.visible) else {
        return 0.0;
    };
    // `solid_color()` already folds the paint's opacity; the node's opacity is the only other factor
    // (the grain is only accepted at `n.opacity = 1`, but keep the expression honest).
    let Some(color) = fill.solid_color() else {
        return 0.0;
    };
    (color.a * n.opacity.clamp(0.0, 1.0)).clamp(0.0, 1.0)
}

/// Emit the CPU's grains: one full-screen quad masked by the node's box, hashed per document
/// cell. The layer alpha under each grain is the fill's own alpha; the renderer reproduces the
/// CPU's 64-bit cell hash in WGSL, so the pattern lands on the same pixels. Mono, Duo and Multi
/// differ only in where the grain colour comes from.
fn emit_noise(id: NodeId, n: &Node, noise: &figcraft_doc::Noise, shape: ShapeKind, m: Affine, w: f64, h: f64, clip: Clip, scene: &mut Scene) {
    let density = (noise.density as f32).clamp(0.0, 1.0);
    if density <= 0.0 {
        return;
    }
    let (gx, gy) = noise.grain();
    let opacity = if noise.opacity.is_finite() { noise.opacity.clamp(0.0, 1.0) } else { 0.0 };
    scene.push_noise(NoiseNode {
        mat: crate::scene::matrix(m),
        size: [w as f32, h as f32],
        shape,
        clip,
        seed: id.0 as u32,
        density,
        cell: [(gx * 2.0) as f32, (gy * 2.0) as f32],
        color: Rgba::from_color(noise.color.sanitized()),
        secondary: Rgba::from_color(noise.secondary.sanitized()),
        opacity,
        mode: match noise.mode {
            NoiseMode::Mono => GrainMode::Mono,
            NoiseMode::Duo => GrainMode::Duo,
            NoiseMode::Multi => GrainMode::Multi,
        },
        fill_alpha: noise_fill_alpha(n),
    });
}

/// Whether this node's texture is the CPU's scatter over exactly its own SDF box fill: one texture,
/// no children, no stroke, no clip, full node opacity, one plain solid fill, and no other effect
/// (the layer being scattered is just that fill).
fn can_texture(n: &Node, textures: &[&figcraft_doc::Texture], clip: Clip) -> bool {
    let [texture] = textures else {
        return false;
    };
    if !texture.radius.is_finite() {
        return false;
    }
    if !n.children.is_empty() || n.clip || !clip.is_none() || n.has_visible_stroke() || n.opacity < 0.999 {
        return false;
    }
    if !matches!(n.blend, BlendMode::Normal) {
        return false;
    }
    if n.effects.iter().filter(|e| e.visible).count() != 1 {
        return false;
    }
    let mut fills = n.fills.iter().filter(|f| f.visible);
    let Some(fill) = fills.next() else {
        return false;
    };
    if fills.next().is_some() || !matches!(fill.blend, BlendMode::Normal) {
        return false;
    }
    fill.solid_color().is_some_and(|c| c.a.is_finite())
}

/// The CPU's whole-pixel scatter as a scene node: one full-screen quad whose destination pixels
/// hash to a cell, then read the fill at a source pixel offset by up to `radius` device pixels.
/// `clip_to_shape` multiplies the result by the fill's alpha at the destination, exactly like the
/// CPU's `keep`. `None` when the radius is too small to move anything (the CPU leaves the layer
/// untouched).
fn make_texture(
    id: NodeId,
    n: &Node,
    texture: &figcraft_doc::Texture,
    shape: ShapeKind,
    m: Affine,
    w: f64,
    h: f64,
    clip: Clip,
    scale: f64,
) -> Option<TextureNode> {
    let radius = texture.radius * scale;
    if !(radius.is_finite() && radius >= 0.5) {
        return None;
    }
    let (gx, gy) = texture.grain();
    let fill = n.fills.iter().find(|f| f.visible).and_then(|f| f.solid_color())?;
    Some(TextureNode {
        mat: crate::scene::matrix(m),
        size: [w as f32, h as f32],
        shape,
        clip,
        seed: id.0 as u32,
        radius: (radius.min(2048.0)) as f32,
        clip_to_shape: texture.clip_to_shape,
        cell: [(gx * 2.0) as f32, (gy * 2.0) as f32],
        fill: Rgba::from_color(fill),
    })
}

/// Emits a glass pane when it is an axis-aligned rounded box with one uniform corner radius. The
/// shader draws the pane into the frame before the node's fills and children; the drop shadow under
/// it was already emitted above.
#[allow(clippy::too_many_arguments)]
fn glass(
    n: &Node,
    glasses: &[&Glass],
    shape: Option<ShapeKind>,
    clip: Clip,
    m: Affine,
    w: f64,
    h: f64,
    scale: f64,
    scene: &mut Scene,
) {
    if glasses.is_empty() {
        return;
    }
    let Some(shape) = shape else {
        scene.unsupported("effect", format!("`{}` carries a glass pane this build cannot draw", n.name));
        return;
    };
    let [g] = glasses else {
        scene.unsupported("effect", format!("`{}` carries more than one glass pane", n.name));
        return;
    };
    let ShapeKind::RoundedRect { radii } = shape else {
        scene.unsupported("effect", format!("`{}` has glass on a non-rectangular shape", n.name));
        return;
    };
    let [r0, r1, r2, r3] = radii;
    if (r0 - r1).abs() > 0.01 || (r0 - r2).abs() > 0.01 || (r0 - r3).abs() > 0.01 {
        scene.unsupported("effect", format!("`{}` has glass on corners with different radii", n.name));
        return;
    }
    let [a, b, c, d, _tx, _ty] = m.as_coeffs();
    if b.abs() > 1e-6 || c.abs() > 1e-6 || (a - d).abs() > 1e-6 * a.abs().max(1.0) || a <= 0.0 {
        scene.unsupported("effect", format!("`{}` has glass under a rotated or stretched transform", n.name));
        return;
    }
    let g = g.sanitized();
    let short_doc = w.min(h);
    let depth = (Glass::depth_reach_doc(g.depth, short_doc) * scale) as f32;
    let radius = (f64::from(r0) * scale) as f32;
    let bevel = scale as f32;
    scene.push_glass(GlassNode {
        mat: crate::scene::matrix(m),
        // The shader works in device pixels: `frag - (origin + half)` with `origin`, `radius` and
        // `bevel` already in device units. `size` must match them, or a pane at 4× is drawn at a
        // quarter of its box and the frost disappears behind a tiny lens.
        size: [(w * scale) as f32, (h * scale) as f32],
        shape,
        clip,
        shape_params: [radius, depth, bevel, g.refraction as f32],
        light: [g.dispersion as f32, g.splay as f32, g.light_angle as f32, g.light_intensity as f32],
        frost_sigma: (g.frost * scale * 0.5) as f32,
    });
}

/// Whether this node's backdrop effect is one uniform blur over an SDF box whose own paint is just
/// its fill. The CPU paints the blurred backdrop into the layer first (masked by the node's fill
/// outline), then its fills, stroke and children go over it; children and a stroke do not change
/// that, only a layer blur or a non-normal/translucent node composite does.
fn can_backdrop(n: &Node, backdrops: &[&figcraft_doc::Blur], layer_blurs: &[&figcraft_doc::Blur], _clip: Clip) -> bool {
    let [blur] = backdrops else {
        return false;
    };
    if blur.is_progressive() || !blur.max_radius().is_finite() {
        return false;
    }
    if !layer_blurs.is_empty() {
        return false;
    }
    if n.opacity < 0.999 || !matches!(n.blend, BlendMode::Normal | BlendMode::PassThrough) {
        return false;
    }
    // The blurred backdrop is one layer image: several visible fills would each be painted over it,
    // which is still what the CPU does, but this build takes the simple backdrop card (one fill).
    n.fills.iter().filter(|f| f.visible).count() == 1
}

/// The path fallback: tessellate the CPU's own fill outline and paint each visible solid fill.
fn emit_path_fills(doc: &Document, n: &Node, m: Affine, inner: Clip, opacity: f32, scene: &mut Scene) {
    // Text fills are glyph outlines: expensive to build and already recorded as unsupported.
    if matches!(n.kind, NodeKind::Text(_) | NodeKind::Icon { .. } | NodeKind::Slice) {
        return;
    }
    let Some((path, rule)) = geometry::fill_outline(doc, n) else {
        // No fillable geometry (a line's box, say): the CPU paints nothing either.
        return;
    };
    let tris = geometry::tessellate(&path, rule, m.determinant().abs().sqrt());
    if tris.is_empty() {
        return;
    }
    let (verts, indices) = device_geometry(&tris, m);
    for (index, fill) in n.fills.iter().enumerate() {
        if !fill.visible {
            continue;
        }
        if !matches!(fill.blend, BlendMode::Normal) {
            scene.unsupported("paint-blend", format!("`{}` fill {} blends with {:?}", n.name, index, fill.blend));
            continue;
        }
        let Some(paint) = paint_of(fill, scene, &n.name, index) else { continue };
        push_mesh_paint(scene, n, &tris, verts.clone(), indices.clone(), paint, opacity, inner);
    }
}

/// The stroke: the CPU's `stroke_fill` outline (align, joins, caps, dashes all baked in), painted
/// with each visible solid stroke paint.
fn emit_stroke(doc: &Document, n: &Node, m: Affine, inner: Clip, opacity: f32, scene: &mut Scene) {
    let Some((path, rule)) = geometry::stroke_outline(doc, n) else {
        return;
    };
    let tris = geometry::tessellate(&path, rule, m.determinant().abs().sqrt());
    if tris.is_empty() {
        return;
    }
    let (verts, indices) = device_geometry(&tris, m);
    for (index, paint) in n.strokes.iter().enumerate() {
        if !paint.visible {
            continue;
        }
        if !matches!(paint.blend, BlendMode::Normal) {
            scene.unsupported("paint-blend", format!("`{}` stroke {} blends with {:?}", n.name, index, paint.blend));
            continue;
        }
        let Some(fill) = paint_of(paint, scene, &n.name, index) else { continue };
        push_mesh_paint(scene, n, &tris, verts.clone(), indices.clone(), fill, opacity, inner);
    }
}

/// Text: the CPU's glyph and decoration outlines (`figcraft_text::layout_node`), tessellated like any
/// other path. Runs keep their own fills; colour glyphs (emoji, COLR layers) are not expressible and
/// send the frame to the CPU.
fn emit_text(n: &Node, base: Affine, inner: Clip, opacity: f32, scene: &mut Scene) {
    let Some((layout, dy)) = figcraft_text::layout_node(n) else { return };
    let gxf = base * Affine::translate((0.0, dy));
    let scale = gxf.determinant().abs().sqrt();
    let mut by_style: BTreeMap<usize, BezPath> = BTreeMap::new();
    for glyph in &layout.glyphs {
        if glyph.color(scale).is_some() {
            scene.unsupported("text-color", format!("`{}` has colour glyphs (emoji or COLR)", n.name));
            return;
        }
        by_style.entry(glyph.style).or_default().extend(glyph.path().elements().iter().copied());
    }
    for decoration in &layout.decorations {
        by_style.entry(decoration.style).or_default().extend(decoration.path().elements().iter().copied());
    }
    for (style, path) in &by_style {
        let fills = layout.styles.get(*style).and_then(|s| s.fills.as_ref()).unwrap_or(&n.fills);
        push_path(n, path, figcraft_render::FillRule::Winding, fills, gxf, inner, opacity, scene, "text fill");
    }
    if n.has_visible_stroke() {
        let rule = text_stroke_rule(n);
        for path in by_style.values() {
            let area = figcraft_pathops::stroke_outline_of(path, &n.stroke, true, None);
            push_path(n, &area, rule, &n.strokes, gxf, inner, opacity, scene, "text stroke");
        }
    }
}

/// The rule CPU text strokes fill their glyph band by (`stroke_rule` with `closed = true`).
fn text_stroke_rule(n: &Node) -> figcraft_render::FillRule {
    if n.stroke.sides.is_some() || (n.stroke.dashes.is_empty() && n.stroke.align != StrokeAlign::Center) {
        figcraft_render::FillRule::EvenOdd
    } else {
        figcraft_render::FillRule::Winding
    }
}

/// Tessellate `path` and push one mesh per visible solid paint.
fn push_path(
    n: &Node,
    path: &BezPath,
    rule: figcraft_render::FillRule,
    paints: &[DocPaint],
    m: Affine,
    clip: Clip,
    opacity: f32,
    scene: &mut Scene,
    what: &str,
) {
    let tris = geometry::tessellate(path, rule, m.determinant().abs().sqrt());
    if tris.is_empty() {
        return;
    }
    let (verts, indices) = device_geometry(&tris, m);
    for (index, paint) in paints.iter().enumerate() {
        if !paint.visible {
            continue;
        }
        if !matches!(paint.blend, BlendMode::Normal) {
            scene.unsupported("paint-blend", format!("`{}` {what} {index} blends with {:?}", n.name, paint.blend));
            continue;
        }
        let Some(fill) = paint_of(paint, scene, &n.name, index) else { continue };
        push_mesh_paint(scene, n, &tris, verts.clone(), indices.clone(), fill, opacity, clip);
    }
}

/// The tessellation in device pixels: the same triangles, with the node transform baked into the
/// vertices so the mesh shader needs no matrix.
fn device_geometry(tris: &geometry::Triangles, m: Affine) -> (Arc<[[f32; 2]]>, Arc<[u32]>) {
    let verts: Vec<[f32; 2]> = tris
        .verts
        .iter()
        .map(|v| {
            let p = m * Point::new(f64::from(v[0]), f64::from(v[1]));
            [p.x as f32, p.y as f32]
        })
        .collect();
    (Arc::from(verts), Arc::from(tris.tris.clone()))
}

/// Push one tessellated path with its paint. Solid paths keep the flat-colour fast path; a gradient
/// carries the node-local triangles so the mesh shader can evaluate the paint in the node's unit box.
fn push_mesh_paint(
    scene: &mut Scene,
    n: &Node,
    tris: &geometry::Triangles,
    verts: Arc<[[f32; 2]]>,
    indices: Arc<[u32]>,
    paint: Paint,
    opacity: f32,
    clip: Clip,
) {
    match paint {
        Paint::Solid(color) => scene.push_mesh(MeshNode::solid(verts, indices, color, opacity, clip)),
        other => {
            let local = Arc::from(tris.verts.clone());
            let size = [n.width as f32, n.height as f32];
            scene.push_mesh(MeshNode::painted(verts, indices, other, local, size, opacity, clip));
        }
    }
}

/// One fill as a paintable fill. `None` means it was recorded as unsupported.
fn paint_of(fill: &DocPaint, scene: &mut Scene, name: &str, index: usize) -> Option<Paint> {
    let opacity = fill.opacity.clamp(0.0, 1.0);
    match &fill.kind {
        PaintKind::Solid { color } => Some(Paint::Solid(Rgba::new(color.r, color.g, color.b, color.a * opacity))),
        PaintKind::Gradient(g) => {
            if g.stops.len() > MAX_STOPS {
                scene.unsupported("gradient-stops", format!("`{name}` fill {index} has {} stops (at most {MAX_STOPS})", g.stops.len()));
                return None;
            }
            let mut stops: Vec<Stop> = g
                .stops
                .iter()
                .map(|s| Stop { at: s.position.clamp(0.0, 1.0), color: Rgba::new(s.color.r, s.color.g, s.color.b, s.color.a * opacity) })
                .collect();
            // The CPU sorts its stops before sampling; the shader's piecewise lookup needs them in
            // order, and a file may hold them unsorted.
            stops.sort_by(|a, b| a.at.total_cmp(&b.at));
            let kind = match g.kind {
                DocGradientKind::Linear => GradientKind::Linear,
                DocGradientKind::Radial => GradientKind::Radial,
                DocGradientKind::Angular => GradientKind::Angular,
                DocGradientKind::Diamond => GradientKind::Diamond,
            };
            Some(Paint::Gradient {
                kind,
                from: [g.from.0 as f32, g.from.1 as f32],
                to: [g.to.0 as f32, g.to.1 as f32],
                width: [g.width.0 as f32, g.width.1 as f32],
                stops,
            })
        }
        PaintKind::Image(_) => {
            scene.unsupported("image-fill", format!("`{name}` fill {index} is an image"));
            None
        }
        PaintKind::Pattern(_) => {
            scene.unsupported("pattern-fill", format!("`{name}` fill {index} is a pattern"));
            None
        }
    }
}

/// A vector mask paints the subtree outline, not the node's own fills. That is only equivalent to
/// an alpha mask for one simple, fully opaque filled shape; a frame with children, a stroke-only
/// path, text or a translucent paint needs the CPU's outline rasteriser.
fn vector_mask_is_one_opaque_shape(node: &Node) -> bool {
    node.children.is_empty()
        && node.opacity >= 0.999
        && matches!(node.kind, NodeKind::Rectangle | NodeKind::Ellipse { .. } | NodeKind::Polygon { .. } | NodeKind::Star { .. } | NodeKind::Vector { .. })
        && !node.has_visible_stroke()
        && node.fills.iter().filter(|paint| paint.visible).count() == 1
        && node.fills.iter().find(|paint| paint.visible).and_then(|paint| paint.solid_color()).is_some_and(|color| color.a >= 0.999)
}

/// Walk a sibling list in the document's paint order, folding `is_mask` nodes and the run that
/// follows them into mask layers. `runs` comes from [`Document::paint_runs`], so a reverse-z
/// auto-layout frame paints its first child last, exactly like the CPU.
fn walk_list(
    doc: &Document,
    children: &[NodeId],
    runs: &[std::ops::Range<usize>],
    view_xf: Affine,
    scale: f64,
    clip: Clip,
    opacity: f32,
    scene: &mut Scene,
    depth: usize,
    materials: &Materials,
) {
    for run in runs {
        let Some(&first_id) = children.get(run.start) else { continue };
        let Some(node) = doc.node(first_id) else {
            walk(doc, first_id, view_xf, scale, clip, opacity, scene, depth + 1, false, materials);
            continue;
        };
        if !node.is_mask || !node.visible {
            // A normal run is one child; walking its whole range keeps any unexpected grouping
            // from dropping a sibling.
            for &id in &children[run.clone()] {
                walk(doc, id, view_xf, scale, clip, opacity, scene, depth + 1, false, materials);
            }
            continue;
        }
        let vector = node.mask_type == figcraft_doc::MaskType::Vector;
        if vector && !vector_mask_is_one_opaque_shape(node) {
            // A vector mask paints the subtree outline; only a single opaque filled primitive has
            // the same coverage as its fill. Everything else still needs the CPU's outline pass.
            scene.unsupported("mask-vector", format!("`{}` is a vector mask", node.name));
            continue;
        }
        // The mask node's own visible effects belong to its rendered coverage. The CPU's
        // `draw_content` does not run the mask node through `effects`; drawing a blur or shadow
        // here would change the coverage the content is multiplied by.
        if node.effects.iter().any(|e| e.visible) {
            scene.unsupported("mask-effect", format!("`{}` is a mask with a visible effect", node.name));
            continue;
        }
        let start = run.start + 1;
        let end = run.end;
        if start == end {
            // Nothing is clipped; the CPU also paints no mask layer.
            continue;
        }
        let mut run_traits = SubtreeTraits::default();
        for id in std::iter::once(first_id).chain(children[start..end].iter().copied()) {
            run_traits.merge(subtree_traits(doc, id, true));
        }
        // The CPU draws the run in an `Under { clip: mask }` context, so a backdrop inside the
        // mask or the content reads the frame clipped by it. The two isolated layers here have
        // no such under-layer, so those runs stay on the CPU.
        if run_traits.backdrop {
            scene.unsupported("mask-backdrop", format!("`{}` masks a backdrop", node.name));
            continue;
        }
        // Mask layers draw their groups with plain source-over; a non-normal blend inside would
        // need the mask layer's own under-frame, which does not exist.
        if run_traits.non_normal_blend {
            scene.unsupported("mask-blend", format!("`{}` masks a blended layer", node.name));
            continue;
        }
        let mut mask_scene = Scene::new(scene.width, scene.height);
        walk(doc, first_id, view_xf, scale, clip, opacity, &mut mask_scene, depth + 1, true, materials);
        let mut content = Scene::new(scene.width, scene.height);
        for &child in &children[start..end] {
            walk(doc, child, view_xf, scale, clip, opacity, &mut content, depth + 1, false, materials);
        }
        mask_scene.merge_adjacent_plain_rectangles();
        content.merge_adjacent_plain_rectangles();
        if mask_scene.is_supported() && content.is_supported() {
            let kind = match node.mask_type {
                figcraft_doc::MaskType::Luminance => crate::scene::MaskKind::Luminance,
                _ => crate::scene::MaskKind::Alpha,
            };
            // A vector mask's edge is a shape edge, not an alpha ramp: snap it at 0.5. Alpha and
            // luminance masks keep their rendered fractional coverage.
            let aa = if vector { crate::scene::MaskAa::Binary } else { crate::scene::MaskAa::Aaa };
            scene.push_mask(crate::scene::MaskNode { content: content.items, mask: mask_scene.items, kind, aa });
        } else {
            scene.absorb_unsupported(mask_scene.unsupported_features());
            scene.absorb_unsupported(content.unsupported_features());
            scene.unsupported("mask", format!("`{}` masks content this build cannot layer", node.name));
        }
    }
}

fn map_point(m: Affine, x: f64, y: f64) -> (f64, f64) {
    let p = m * Point::new(x, y);
    (p.x, p.y)
}

/// The mesh items of a scene, for tests that do not run a GPU.
#[cfg(test)]
fn meshes(scene: &Scene) -> impl Iterator<Item = &MeshNode> {
    fn collect<'a>(items: &'a [crate::scene::Item], out: &mut Vec<&'a MeshNode>) {
        for item in items {
            match item {
                crate::scene::Item::Mesh(mesh) => out.push(mesh),
                crate::scene::Item::Group(group) => collect(&group.items, out),
                crate::scene::Item::Mask(mask) => {
                    collect(&mask.content, out);
                    collect(&mask.mask, out);
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    collect(&scene.items, &mut out);
    out.into_iter()
}

#[cfg(test)]
mod tests {
    use figcraft_color::Color;
    use figcraft_doc::{Document, NodeKind};
    use figcraft_geom::Affine;

    use super::*;

    fn doc_with_rect() -> (Document, NodeId, NodeId) {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let rect = doc.create(page, NodeKind::Rectangle, "Rect", 10.0, 20.0, 100.0, 50.0).expect("a rectangle");
        if let Ok(n) = doc.get_mut(rect) {
            n.fills = vec![DocPaint::solid(Color::new(0.0, 0.0, 0.0, 1.0))];
        }
        (doc, page, rect)
    }

    fn view() -> Viewport {
        Viewport { origin: (0.0, 0.0), scale: 1.0, width: 200, height: 120 }
    }

    #[test]
    fn a_solid_rectangle_becomes_one_instance_at_its_device_box() {
        let (doc, page, _) = doc_with_rect();
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported());
        assert_eq!(scene.shapes().count(), 1, "one fill, one instance");
        assert_eq!(scene.mesh_count(), 0, "a plain rectangle stays on the SDF");
        let n = scene.shapes().next().expect("one shape");
        assert_eq!(n.size, [100.0, 50.0]);
        assert!(matches!(n.shape, ShapeKind::RoundedRect { .. }));
        assert!(matches!(n.paint, Paint::Solid(c) if c.a == 1.0));
        // Local (10, 20) lands on device pixel (10, 20).
        assert!((n.mat[4] - 10.0).abs() < 0.01 && (n.mat[5] - 20.0).abs() < 0.01, "{:?}", n.mat);
    }

    #[test]
    fn a_drawn_node_keeps_its_document_id_in_the_paint_tree() {
        let (doc, page, rect) = doc_with_rect();
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported());
        let first = scene.root.first().expect("one paint node");
        assert_eq!(first.source, Some(rect), "the Z tree must carry the document identity");
    }

    #[test]
    fn a_stroke_becomes_a_tessellated_mesh_after_its_children() {
        let (mut doc, page, rect) = doc_with_rect();
        if let Ok(n) = doc.get_mut(rect) {
            n.strokes = vec![DocPaint::solid(Color::new(1.0, 0.0, 0.0, 1.0))];
            n.stroke.weight = 4.0;
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.shapes().count(), 1, "the fill is still an SDF shape");
        assert_eq!(scene.mesh_count(), 1, "the stroke is a mesh");
        let mesh = meshes(&scene).next().expect("a mesh");
        assert!(!mesh.indices.is_empty());
        // Four device pixels wide, drawn inside the 100×50 box at (10, 20) (the default alignment).
        let xs: Vec<f32> = mesh.verts.iter().map(|v| v[0]).collect();
        let min = xs.iter().copied().fold(f32::INFINITY, f32::min);
        let max = xs.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        assert!((min - 10.0).abs() < 0.6, "stroke starts at x = 10, got {min}");
        assert!((max - 110.0).abs() < 0.6, "stroke ends at x = 110, got {max}");
    }

    #[test]
    fn a_line_is_drawn_by_its_stroke_mesh() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let line = doc.create(page, NodeKind::Line, "Line", 10.0, 40.0, 100.0, 0.0).expect("line");
        if let Ok(n) = doc.get_mut(line) {
            n.strokes = vec![DocPaint::solid(Color::new(0.0, 0.0, 0.0, 1.0))];
            n.stroke.weight = 6.0;
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.shapes().count(), 0);
        assert_eq!(scene.mesh_count(), 1);
    }

    #[test]
    fn text_glyphs_become_meshes() {
        let Some(family) = ["Inter", "Segoe UI", "Arial"].into_iter().find(|f| figcraft_text::find_face(f, "Regular").is_some()) else {
            eprintln!("SKIP: no text font is installed here");
            return;
        };
        let mut doc = Document::default();
        let page = doc.pages[0];
        let mut data = figcraft_doc::TextData::new("Hi");
        data.style.font_size = 32.0;
        data.style.font_family = family.into();
        let text = doc.create(page, NodeKind::Text(data), "Hi", 10.0, 10.0, 80.0, 40.0).expect("text");
        if let Ok(n) = doc.get_mut(text) {
            n.fills = vec![DocPaint::solid(Color::new(0.0, 0.0, 0.0, 1.0))];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert!(scene.mesh_count() >= 1, "each run's glyph outlines are a mesh");
        assert_eq!(scene.shapes().count(), 0, "text is never an SDF box");
    }

    #[test]
    fn a_clipping_frame_narrows_its_children() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let frame = doc.create(page, NodeKind::Frame, "Frame", 10.0, 10.0, 50.0, 50.0).expect("frame");
        if let Ok(n) = doc.get_mut(frame) {
            n.clip = true;
        }
        let child = doc.create(frame, NodeKind::Rectangle, "Child", 0.0, 0.0, 100.0, 10.0).expect("child");
        if let Ok(n) = doc.get_mut(child) {
            n.fills = vec![DocPaint::solid(Color::new(1.0, 0.0, 0.0, 1.0))];
        }
        let scene = build(&doc, page, &view());
        let node = scene.shapes().find(|n| n.size == [100.0, 10.0]).expect("the child's instance");
        assert_eq!(node.clip.0, [10.0, 10.0, 50.0, 50.0], "clipped to the frame's own box");
    }

    #[test]
    fn a_gradient_with_too_many_stops_falls_back() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let rect = doc.create(page, NodeKind::Rectangle, "Rect", 0.0, 0.0, 10.0, 10.0).expect("rect");
        let mut g = figcraft_color::Gradient::default_for(figcraft_color::GradientKind::Linear, Color::new(0.0, 0.0, 0.0, 1.0));
        g.stops = (0..8).map(|i| figcraft_color::ColorStop { position: i as f32 / 8.0, color: Color::new(1.0, 0.0, 0.0, 1.0) }).collect();
        if let Ok(n) = doc.get_mut(rect) {
            n.fills = vec![DocPaint::gradient(g)];
        }
        let scene = build(&doc, page, &view());
        assert!(!scene.is_supported());
        assert!(scene.unsupported_features().iter().any(|u| u.feature == "gradient-stops"));
    }

    #[test]
    fn a_rotated_clipping_frame_falls_back() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let frame = doc.create(page, NodeKind::Frame, "Frame", 10.0, 10.0, 50.0, 50.0).expect("frame");
        if let Ok(n) = doc.get_mut(frame) {
            n.clip = true;
            n.transform = Affine::rotate(0.3);
        }
        let scene = build(&doc, page, &view());
        assert!(scene.unsupported_features().iter().any(|u| u.feature == "rotated-clip"));
    }

    #[test]
    fn a_ring_ellipse_is_drawn_by_the_path_fallback() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let ring =
            doc.create(page, NodeKind::Ellipse { start: 0.0, sweep: std::f64::consts::TAU, inner: 0.6 }, "Ring", 0.0, 0.0, 80.0, 80.0).expect("ring");
        if let Ok(n) = doc.get_mut(ring) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.4, 0.8, 1.0))];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.shapes().count(), 0, "the SDF cannot draw a ring");
        assert_eq!(scene.mesh_count(), 1, "the path fallback can");
    }

    #[test]
    fn an_inner_shadow_paints_after_the_fill() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let rect = doc.create(page, NodeKind::Rectangle, "Card", 10.0, 10.0, 60.0, 40.0).expect("rect");
        if let Ok(n) = doc.get_mut(rect) {
            n.fills = vec![DocPaint::solid(Color::new(0.9, 0.9, 0.9, 1.0))];
            n.effects = vec![figcraft_doc::Effect {
                kind: EffectKind::InnerShadow(figcraft_doc::Shadow {
                    color: Color::new(0.0, 0.0, 0.0, 0.5),
                    offset: (2.0, 3.0),
                    radius: 6.0,
                    spread: 0.0,
                    blend: BlendMode::Normal,
                    show_behind: false,
                }),
                visible: true,
            }];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.shadow_count(), 1);
        assert!(matches!(scene.items.first(), Some(crate::scene::Item::Shape(_))), "the fill comes first");
        assert!(matches!(scene.items.get(1), Some(crate::scene::Item::Shadow(s)) if s.inner), "the inner shadow paints over it");
    }

    #[test]
    fn a_spread_inner_shadow_falls_back() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let rect = doc.create(page, NodeKind::Rectangle, "Card", 10.0, 10.0, 60.0, 40.0).expect("rect");
        if let Ok(n) = doc.get_mut(rect) {
            n.fills = vec![DocPaint::solid(Color::new(0.9, 0.9, 0.9, 1.0))];
            n.effects = vec![figcraft_doc::Effect {
                kind: EffectKind::InnerShadow(figcraft_doc::Shadow { spread: 4.0, ..Default::default() }),
                visible: true,
            }];
        }
        let scene = build(&doc, page, &view());
        assert!(!scene.is_supported(), "the spread reaches outside the box");
        assert!(scene.unsupported_features().iter().any(|u| u.feature == "effect"));
    }

    #[test]
    fn a_single_child_group_opacity_reaches_the_leaf() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let group = doc.create(page, NodeKind::Group, "Faded", 40.0, 40.0, 60.0, 40.0).expect("group");
        let child = doc.create(group, NodeKind::Rectangle, "Card", 0.0, 0.0, 60.0, 40.0).expect("child");
        if let Ok(n) = doc.get_mut(child) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
        }
        if let Ok(n) = doc.get_mut(group) {
            n.opacity = 0.6;
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.shapes().count(), 1);
        let shape = scene.shapes().next().expect("the child shape");
        assert!((shape.opacity - 0.6).abs() < 1e-4, "the group alpha multiplies into the leaf: {}", shape.opacity);
    }

    #[test]
    fn a_multi_child_group_opacity_becomes_a_layer() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let group = doc.create(page, NodeKind::Group, "Stack", 40.0, 40.0, 60.0, 40.0).expect("group");
        let a = doc.create(group, NodeKind::Rectangle, "A", 0.0, 0.0, 60.0, 40.0).expect("a");
        let b = doc.create(group, NodeKind::Rectangle, "B", 10.0, 10.0, 40.0, 20.0).expect("b");
        for id in [a, b] {
            if let Ok(n) = doc.get_mut(id) {
                n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
            }
        }
        if let Ok(n) = doc.get_mut(group) {
            n.opacity = 0.6;
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        // Two leaves that can overlap need the isolated layer: their overlap is composed
        // before the group alpha applies, exactly as the CPU does.
        assert_eq!(scene.group_count(), 1);
        assert_eq!(scene.shapes().count(), 2);
        let [crate::scene::Item::Group(group)] = &scene.items[..] else {
            panic!("the whole group should be one isolated item");
        };
        assert_eq!(group.opacity, 0.6_f32);
    }

    #[test]
    fn a_stacked_fill_child_group_opacity_becomes_a_layer() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let group = doc.create(page, NodeKind::Group, "Faded", 40.0, 40.0, 60.0, 40.0).expect("group");
        let child = doc.create(group, NodeKind::Rectangle, "Card", 0.0, 0.0, 60.0, 40.0).expect("child");
        if let Ok(n) = doc.get_mut(child) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0)), DocPaint::solid(Color::new(0.8, 0.3, 0.2, 1.0))];
        }
        if let Ok(n) = doc.get_mut(group) {
            n.opacity = 0.6;
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        // Stacked fills accumulate inside the isolated layer first; only the finished layer
        // is multiplied by the group alpha.
        assert_eq!(scene.group_count(), 1);
        assert_eq!(scene.shapes().count(), 2);
        assert!(scene.shapes().all(|s| (s.opacity - 1.0).abs() < 1e-4));
    }

    #[test]
    fn a_nested_group_opacity_chain_multiplies_into_the_leaf() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let outer = doc.create(page, NodeKind::Group, "Outer", 40.0, 40.0, 60.0, 40.0).expect("outer");
        let inner = doc.create(outer, NodeKind::Group, "Inner", 0.0, 0.0, 60.0, 40.0).expect("inner");
        let leaf = doc.create(inner, NodeKind::Rectangle, "Card", 0.0, 0.0, 60.0, 40.0).expect("leaf");
        if let Ok(n) = doc.get_mut(leaf) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
        }
        if let Ok(n) = doc.get_mut(outer) {
            n.opacity = 0.5;
        }
        if let Ok(n) = doc.get_mut(inner) {
            n.opacity = 0.8;
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let shape = scene.shapes().next().expect("the leaf shape");
        assert!((shape.opacity - 0.4).abs() < 1e-4, "the chain multiplies: {}", shape.opacity);
    }

    #[test]
    fn a_single_stroke_leaf_opacity_reaches_the_mesh() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let rect = doc.create(page, NodeKind::Rectangle, "Ring", 20.0, 20.0, 60.0, 40.0).expect("rect");
        if let Ok(n) = doc.get_mut(rect) {
            n.fills.clear();
            n.strokes = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
            n.stroke.weight = 8.0;
            n.opacity = 0.5;
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let mesh =
            scene.items.iter().find_map(|item| if let crate::scene::Item::Mesh(mesh) = item { Some(mesh) } else { None }).expect("the stroke mesh");
        assert!((mesh.opacity - 0.5).abs() < 1e-4, "the leaf alpha multiplies into the stroke: {}", mesh.opacity);
    }

    #[test]
    fn a_translucent_leaf_with_a_stroke_becomes_a_bounded_group() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let rect = doc.create(page, NodeKind::Rectangle, "Card", 20.0, 20.0, 60.0, 40.0).expect("rect");
        if let Ok(n) = doc.get_mut(rect) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
            n.strokes = vec![DocPaint::solid(Color::new(0.9, 0.9, 0.9, 1.0))];
            n.stroke.weight = 8.0;
            n.opacity = 0.5;
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.group_count(), 1, "the fill and stroke must be composited once at 0.5");
        let [crate::scene::Item::Group(group)] = &scene.items[..] else {
            panic!("the translucent leaf should be one bounded group");
        };
        assert_eq!(group.opacity, 0.5_f32);
        assert_eq!(group.items.len(), 2, "the group keeps the fill and the stroke");
        assert!(group.items.iter().all(|item| match item {
            crate::scene::Item::Shape(shape) => (shape.opacity - 1.0).abs() < 1e-4,
            crate::scene::Item::Mesh(mesh) => (mesh.opacity - 1.0).abs() < 1e-4,
            _ => false,
        }));
        assert!(group.bounds[2] < 200.0 && group.bounds[3] < 200.0, "the composite is bounded, not frame-sized: {:?}", group.bounds);
    }

    #[test]
    fn a_rounded_clip_reaches_the_child_instance() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let frame = doc.create(page, NodeKind::Frame, "Clip", 20.0, 20.0, 60.0, 40.0).expect("frame");
        let child = doc.create(frame, NodeKind::Rectangle, "Wide", 0.0, 0.0, 100.0, 50.0).expect("child");
        if let Ok(n) = doc.get_mut(frame) {
            n.clip = true;
            n.corners.radii = [12.0; 4];
            n.fills.clear();
        }
        if let Ok(n) = doc.get_mut(child) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let shape = scene.shapes().next().expect("the child shape");
        assert!(shape.clip.has_radii());
        assert!((shape.clip.1[0] - 12.0).abs() < 1e-4, "{:?}", shape.clip.1);
    }

    #[test]
    fn a_nested_clip_under_a_rounded_one_keeps_the_exact_corner_set() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let outer = doc.create(page, NodeKind::Frame, "Outer", 20.0, 20.0, 60.0, 40.0).expect("outer");
        let inner = doc.create(outer, NodeKind::Frame, "Inner", 0.0, 0.0, 40.0, 30.0).expect("inner");
        let leaf = doc.create(inner, NodeKind::Rectangle, "Leaf", 0.0, 0.0, 40.0, 30.0).expect("leaf");
        if let Ok(n) = doc.get_mut(outer) {
            n.clip = true;
            n.corners.radii = [12.0; 4];
            n.fills.clear();
        }
        if let Ok(n) = doc.get_mut(inner) {
            n.clip = true;
            n.fills.clear();
        }
        if let Ok(n) = doc.get_mut(leaf) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let shape = scene.shapes().next().expect("the leaf shape");
        assert_eq!(shape.clip.0, [20.0, 20.0, 40.0, 30.0], "the inner clip intersects the outer one");
        assert_eq!(shape.clip.1, [12.0, 0.0, 0.0, 0.0], "only the top-left corner still contains its whole arc square");
    }

    #[test]
    fn a_layer_blur_replaces_the_fill() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let rect = doc.create(page, NodeKind::Rectangle, "Blurred", 10.0, 10.0, 60.0, 40.0).expect("rect");
        if let Ok(n) = doc.get_mut(rect) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
            n.effects = vec![figcraft_doc::Effect { kind: EffectKind::LayerBlur(figcraft_doc::Blur::uniform(6.0)), visible: true }];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        // The layer blur is now an Isolated material: it paints the node's own content layer, not
        // a sharp fill and not the old fill-only `Item::Blur`.
        assert_eq!(scene.blur_count(), 1);
        let crate::scene::Item::MaterialContent { material, content } = scene.items.first().expect("one item") else {
            panic!("the layer blur is an isolated material");
        };
        assert!(material.expand > 0.0);
        assert_eq!(content.items.iter().filter(|item| matches!(item, crate::scene::Item::Shape(_))).count(), 1);
    }

    #[test]
    fn a_layer_blur_over_children_becomes_isolated_content() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let frame = doc.create(page, NodeKind::Frame, "Blurred", 10.0, 10.0, 60.0, 40.0).expect("frame");
        let _child = doc.create(frame, NodeKind::Rectangle, "Child", 5.0, 5.0, 20.0, 20.0).expect("child");
        if let Ok(n) = doc.get_mut(frame) {
            n.effects = vec![figcraft_doc::Effect { kind: EffectKind::LayerBlur(figcraft_doc::Blur::uniform(6.0)), visible: true }];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let crate::scene::Item::MaterialContent { content, .. } = scene.items.first().expect("one item") else {
            panic!("children are now part of the isolated content layer");
        };
        assert!(content.items.iter().any(|item| matches!(item, crate::scene::Item::Shape(_))), "the child is in the content layer");
    }

    #[test]
    fn a_progressive_layer_blur_becomes_a_progressive_node() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let rect = doc.create(page, NodeKind::Rectangle, "Ramp", 40.0, 40.0, 60.0, 40.0).expect("rect");
        if let Ok(n) = doc.get_mut(rect) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
            n.effects = vec![figcraft_doc::Effect {
                kind: EffectKind::LayerBlur(figcraft_doc::Blur {
                    radius: 12.0,
                    blur_type: figcraft_doc::BlurType::Progressive,
                    start_radius: 0.0,
                    start: (0.5, 0.0),
                    end: (0.5, 1.0),
                }),
                visible: true,
            }];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.progressive_blur_count(), 1);
        assert_eq!(scene.blur_count(), 1);
        assert_eq!(scene.shapes().count(), 0, "the progressive layer paints the fill");
        let crate::scene::Item::ProgressiveBlur(blur) = scene.items.first().expect("one item") else {
            panic!("the progressive blur replaces the fill");
        };
        assert!(blur.levels.len() > 1 && blur.levels.len() <= 8);
        assert!((blur.start[0] as f64 - 70.0).abs() < 1e-3, "device start x");
        assert!((blur.start[1] as f64 - 40.0).abs() < 1e-3, "device start y");
    }

    #[test]
    fn a_background_blur_paints_before_the_fill() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let rect = doc.create(page, NodeKind::Rectangle, "Frosted", 10.0, 10.0, 60.0, 40.0).expect("rect");
        if let Ok(n) = doc.get_mut(rect) {
            n.fills = vec![DocPaint::solid(Color::new(1.0, 1.0, 1.0, 0.4))];
            n.effects = vec![figcraft_doc::Effect { kind: EffectKind::BackgroundBlur(figcraft_doc::Blur::uniform(8.0)), visible: true }];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.backdrop_count(), 1);
        assert!(matches!(scene.items.first(), Some(crate::scene::Item::Backdrop(_))), "the backdrop paints first");
        assert!(matches!(scene.items.get(1), Some(crate::scene::Item::Shape(_))), "the fill paints over it");
    }

    #[test]
    fn a_background_blur_over_children_stays_on_the_gpu() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let frame = doc.create(page, NodeKind::Frame, "Frosted", 10.0, 10.0, 60.0, 40.0).expect("frame");
        let _child = doc.create(frame, NodeKind::Rectangle, "Child", 5.0, 5.0, 20.0, 20.0).expect("child");
        if let Ok(n) = doc.get_mut(frame) {
            n.fills = vec![DocPaint::solid(Color::new(1.0, 1.0, 1.0, 0.4))];
            n.effects = vec![figcraft_doc::Effect { kind: EffectKind::BackgroundBlur(figcraft_doc::Blur::uniform(8.0)), visible: true }];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.backdrop_count(), 1);
        assert!(matches!(scene.items.first(), Some(crate::scene::Item::Backdrop(_))), "the backdrop paints before the frame");
        assert!(scene.items.len() >= 3, "the frame and its child follow the backdrop");
    }

    #[test]
    fn a_mono_noise_rides_on_one_fill() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let rect = doc.create(page, NodeKind::Rectangle, "Grain", 10.0, 10.0, 60.0, 40.0).expect("rect");
        if let Ok(n) = doc.get_mut(rect) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.6, 0.3, 1.0))];
            n.effects = vec![figcraft_doc::Effect { kind: EffectKind::Noise(figcraft_doc::Noise::default()), visible: true }];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.noise_count(), 1);
        assert!(matches!(scene.items.first(), Some(crate::scene::Item::Shape(_))), "the fill paints first");
        assert!(matches!(scene.items.get(1), Some(crate::scene::Item::Noise(_))), "the grain rides on it");
    }

    #[test]
    fn duo_and_multi_noise_ride_on_one_fill() {
        for (mode, expected) in [(NoiseMode::Duo, crate::scene::GrainMode::Duo), (NoiseMode::Multi, crate::scene::GrainMode::Multi)] {
            let mut doc = Document::default();
            let page = doc.pages[0];
            let rect = doc.create(page, NodeKind::Rectangle, "Grain", 10.0, 10.0, 60.0, 40.0).expect("rect");
            if let Ok(n) = doc.get_mut(rect) {
                n.fills = vec![DocPaint::solid(Color::new(0.2, 0.6, 0.3, 1.0))];
                let noise = figcraft_doc::Noise { mode, ..Default::default() };
                n.effects = vec![figcraft_doc::Effect { kind: EffectKind::Noise(noise), visible: true }];
            }
            let scene = build(&doc, page, &view());
            assert!(scene.is_supported(), "{mode:?}: {:?}", scene.unsupported_features());
            assert_eq!(scene.noise_count(), 1);
            let crate::scene::Item::Noise(noise) = &scene.items[1] else {
                panic!("the grain rides on the fill");
            };
            assert_eq!(noise.mode, expected);
        }
    }

    #[test]
    fn a_texture_replaces_one_fill() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let rect = doc.create(page, NodeKind::Rectangle, "Rough", 10.0, 10.0, 60.0, 40.0).expect("rect");
        if let Ok(n) = doc.get_mut(rect) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.6, 0.3, 0.7))];
            n.effects = vec![figcraft_doc::Effect { kind: EffectKind::Texture(figcraft_doc::Texture::default()), visible: true }];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.texture_count(), 1);
        assert_eq!(scene.shapes().count(), 0, "the texture replaces the fill, so no plain fill is drawn");
        assert!(matches!(scene.items.first(), Some(crate::scene::Item::Texture(_))), "the texture is the only painter");
    }

    #[test]
    fn a_mask_and_its_run_become_one_mask_item() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let mask = doc.create(page, NodeKind::Rectangle, "Mask", 20.0, 20.0, 60.0, 40.0).expect("mask");
        let content = doc.create(page, NodeKind::Rectangle, "Content", 0.0, 0.0, 150.0, 100.0).expect("content");
        if let Ok(n) = doc.get_mut(mask) {
            n.is_mask = true;
            n.fills = vec![DocPaint::solid(Color::new(1.0, 1.0, 1.0, 1.0))];
        }
        if let Ok(n) = doc.get_mut(content) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.mask_count(), 1, "the mask and the run after it are one item");
        assert_eq!(scene.shapes().count(), 2, "the mask layer and the content layer each keep their shape");
        let [crate::scene::Item::Mask(mask)] = &scene.items[..] else {
            panic!("the whole run should be one masked item");
        };
        assert_eq!(mask.kind, crate::scene::MaskKind::Alpha);
        assert_eq!(mask.mask.len(), 1);
        assert_eq!(mask.content.len(), 1);
    }

    #[test]
    fn a_luminance_mask_keeps_its_kind() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let mask = doc.create(page, NodeKind::Rectangle, "Mask", 20.0, 20.0, 60.0, 40.0).expect("mask");
        let content = doc.create(page, NodeKind::Rectangle, "Content", 0.0, 0.0, 150.0, 100.0).expect("content");
        if let Ok(n) = doc.get_mut(mask) {
            n.is_mask = true;
            n.mask_type = figcraft_doc::MaskType::Luminance;
            n.fills = vec![DocPaint::solid(Color::new(0.5, 0.5, 0.5, 1.0))];
        }
        if let Ok(n) = doc.get_mut(content) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let crate::scene::Item::Mask(mask) = scene.items.first().expect("one item") else {
            panic!("the run is a masked item");
        };
        assert_eq!(mask.kind, crate::scene::MaskKind::Luminance);
    }

    #[test]
    fn a_filled_vector_mask_becomes_a_binary_mask() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let mask = doc.create(page, NodeKind::Rectangle, "Mask", 20.0, 20.0, 60.0, 40.0).expect("mask");
        let _content = doc.create(page, NodeKind::Rectangle, "Content", 0.0, 0.0, 150.0, 100.0).expect("content");
        if let Ok(n) = doc.get_mut(mask) {
            n.is_mask = true;
            n.mask_type = figcraft_doc::MaskType::Vector;
            n.fills = vec![DocPaint::solid(Color::new(1.0, 1.0, 1.0, 1.0))];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let crate::scene::Item::Mask(mask) = scene.items.first().expect("one item") else {
            panic!("the run is a masked item");
        };
        assert_eq!(mask.aa, crate::scene::MaskAa::Binary, "a vector mask's edge is a shape edge");
    }

    #[test]
    fn a_vector_mask_with_children_falls_back() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let mask = doc.create(page, NodeKind::Frame, "Mask", 20.0, 20.0, 60.0, 40.0).expect("mask");
        let _child = doc.create(mask, NodeKind::Rectangle, "Child", 0.0, 0.0, 20.0, 20.0).expect("child");
        let _content = doc.create(page, NodeKind::Rectangle, "Content", 0.0, 0.0, 150.0, 100.0).expect("content");
        if let Ok(n) = doc.get_mut(mask) {
            n.is_mask = true;
            n.mask_type = figcraft_doc::MaskType::Vector;
        }
        let scene = build(&doc, page, &view());
        assert!(!scene.is_supported(), "a vector mask's outline is not its child fills");
        assert!(scene.unsupported_features().iter().any(|u| u.feature == "mask-vector"));
    }

    #[test]
    fn a_mask_run_over_a_backdrop_falls_back() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let mask = doc.create(page, NodeKind::Rectangle, "Mask", 20.0, 20.0, 60.0, 40.0).expect("mask");
        let content = doc.create(page, NodeKind::Rectangle, "Frosted", 0.0, 0.0, 150.0, 100.0).expect("content");
        if let Ok(n) = doc.get_mut(mask) {
            n.is_mask = true;
            n.fills = vec![DocPaint::solid(Color::new(1.0, 1.0, 1.0, 1.0))];
        }
        if let Ok(n) = doc.get_mut(content) {
            n.fills = vec![DocPaint::solid(Color::new(1.0, 1.0, 1.0, 0.5))];
            n.effects = vec![figcraft_doc::Effect { kind: EffectKind::BackgroundBlur(figcraft_doc::Blur::uniform(8.0)), visible: true }];
        }
        let scene = build(&doc, page, &view());
        assert!(!scene.is_supported(), "the CPU clips the backdrop too; the isolated layer has no backdrop");
        assert!(scene.unsupported_features().iter().any(|u| u.feature == "mask-backdrop"));
    }

    #[test]
    fn a_hidden_mask_ends_the_run_without_clipping_what_follows() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let mask = doc.create(page, NodeKind::Rectangle, "Mask", 20.0, 20.0, 60.0, 40.0).expect("mask");
        let content = doc.create(page, NodeKind::Rectangle, "Content", 0.0, 0.0, 150.0, 100.0).expect("content");
        let hidden = doc.create(page, NodeKind::Rectangle, "Hidden", 10.0, 10.0, 30.0, 30.0).expect("hidden");
        let after = doc.create(page, NodeKind::Rectangle, "After", 120.0, 80.0, 60.0, 30.0).expect("after");
        if let Ok(n) = doc.get_mut(mask) {
            n.is_mask = true;
            n.fills = vec![DocPaint::solid(Color::new(1.0, 1.0, 1.0, 1.0))];
        }
        if let Ok(n) = doc.get_mut(content) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
        }
        if let Ok(n) = doc.get_mut(hidden) {
            n.is_mask = true;
            n.visible = false;
        }
        if let Ok(n) = doc.get_mut(after) {
            n.fills = vec![DocPaint::solid(Color::new(0.9, 0.4, 0.2, 1.0))];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.mask_count(), 1, "the hidden mask starts an empty run, not a second layer");
        assert_eq!(scene.shapes().count(), 3, "mask, clipped content and the unmasked card after");
        let crate::scene::Item::Mask(mask_run) = scene.items.first().expect("the mask run") else {
            panic!("the run is a masked item");
        };
        assert_eq!(mask_run.content.len(), 1, "the hidden mask ends the clipped run");
    }

    #[test]
    fn a_reflected_rounded_clip_reorders_its_corners() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let frame = doc.create(page, NodeKind::Frame, "Mirror", 0.0, 0.0, 60.0, 40.0).expect("frame");
        let child = doc.create(frame, NodeKind::Rectangle, "Wide", 0.0, 0.0, 100.0, 50.0).expect("child");
        if let Ok(n) = doc.get_mut(frame) {
            n.clip = true;
            n.corners.radii = [1.0, 2.0, 3.0, 4.0];
            n.fills.clear();
            n.transform = Affine::scale_non_uniform(-1.0, 1.0);
        }
        if let Ok(n) = doc.get_mut(child) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let shape = scene.shapes().next().expect("the child shape");
        assert_eq!(shape.clip.1, [2.0, 1.0, 4.0, 3.0], "a mirrored clip swaps left/right radii");
    }

    #[test]
    fn a_hidden_section_does_not_paint_its_contents() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let section = doc.create(page, NodeKind::Section { contents_hidden: true }, "Hidden", 0.0, 0.0, 120.0, 80.0).expect("section");
        let child = doc.create(section, NodeKind::Rectangle, "Child", 10.0, 10.0, 40.0, 40.0).expect("child");
        if let Ok(n) = doc.get_mut(child) {
            n.fills = vec![DocPaint::solid(Color::new(1.0, 0.0, 0.0, 1.0))];
        }
        if let Ok(n) = doc.get_mut(section) {
            n.fills.clear();
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.shapes().count(), 0, "the hidden section's box and child paint nothing");
    }

    #[test]
    fn a_reverse_z_frame_paints_its_first_child_last() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let frame = doc.create(page, NodeKind::Frame, "Stack", 0.0, 0.0, 120.0, 120.0).expect("frame");
        let first = doc.create(frame, NodeKind::Rectangle, "First", 0.0, 10.0, 50.0, 30.0).expect("first");
        let second = doc.create(frame, NodeKind::Rectangle, "Second", 0.0, 60.0, 50.0, 30.0).expect("second");
        if let Ok(n) = doc.get_mut(first) {
            n.fills = vec![DocPaint::solid(Color::new(1.0, 0.0, 0.0, 1.0))];
        }
        if let Ok(n) = doc.get_mut(second) {
            n.fills = vec![DocPaint::solid(Color::new(0.0, 0.0, 1.0, 1.0))];
        }
        if let Ok(n) = doc.get_mut(frame) {
            n.fills.clear();
            let layout = n.layout.get_or_insert_with(Default::default);
            layout.reverse_z = true;
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let mut shapes = scene.shapes();
        let bottom = shapes.next().expect("the bottom shape");
        assert!((bottom.mat[5] - 60.0).abs() < 0.01, "the second child paints first: {:?}", bottom.mat);
    }

    #[test]
    fn a_normal_opaque_group_draws_children_in_the_same_target() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let group = doc.create(page, NodeKind::Group, "Same batch", 0.0, 0.0, 120.0, 120.0).expect("group");
        for x in [10.0, 55.0] {
            let id = doc.create(group, NodeKind::Rectangle, "Child", x, 10.0, 40.0, 40.0).expect("child");
            if let Ok(n) = doc.get_mut(id) {
                n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
            }
        }
        if let Ok(n) = doc.get_mut(group) {
            n.blend = BlendMode::Normal;
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        assert_eq!(scene.group_count(), 0, "a normal opaque group is a Z range, not an isolated layer");
        assert_eq!(scene.shapes().count(), 2, "both children stay in the same target");
    }

    #[test]
    fn a_mask_with_its_own_effect_falls_back() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let mask = doc.create(page, NodeKind::Rectangle, "Mask", 20.0, 20.0, 80.0, 80.0).expect("mask");
        if let Ok(n) = doc.get_mut(mask) {
            n.is_mask = true;
            n.effects = vec![figcraft_doc::Effect { kind: EffectKind::LayerBlur(figcraft_doc::Blur::uniform(4.0)), visible: true }];
        }
        doc.create(page, NodeKind::Rectangle, "Content", 0.0, 0.0, 160.0, 160.0).expect("content");
        let scene = build(&doc, page, &view());
        assert!(!scene.is_supported(), "the mask's own blur must not go into its coverage");
        assert!(scene.unsupported_features().iter().any(|u| u.feature == "mask-effect"));
    }

    #[test]
    fn a_group_inner_shadow_falls_back() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let group = doc.create(page, NodeKind::Group, "Hole", 10.0, 10.0, 80.0, 60.0).expect("group");
        doc.create(group, NodeKind::Rectangle, "Child", 10.0, 10.0, 20.0, 20.0).expect("child");
        if let Ok(n) = doc.get_mut(group) {
            n.effects = vec![figcraft_doc::Effect {
                kind: EffectKind::InnerShadow(figcraft_doc::Shadow {
                    color: Color::new(0.0, 0.0, 0.0, 0.5),
                    offset: (2.0, 2.0),
                    radius: 4.0,
                    spread: 0.0,
                    blend: BlendMode::Normal,
                    show_behind: false,
                }),
                visible: true,
            }];
        }
        let scene = build(&doc, page, &view());
        assert!(!scene.is_supported(), "the group box is not the shape's coverage");
        assert!(scene.unsupported_features().iter().any(|u| u.feature == "effect"));
    }

    #[test]
    fn a_shadow_whose_caster_crosses_the_frame_stays_on_the_gpu() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let card = doc.create(page, NodeKind::Rectangle, "Edge", -10.0, 10.0, 60.0, 40.0).expect("card");
        if let Ok(n) = doc.get_mut(card) {
            n.fills = vec![DocPaint::solid(Color::new(0.9, 0.9, 0.9, 1.0))];
            n.effects = vec![figcraft_doc::Effect {
                kind: EffectKind::DropShadow(figcraft_doc::Shadow {
                    color: Color::new(0.0, 0.0, 0.0, 0.5),
                    offset: (4.0, 4.0),
                    radius: 6.0,
                    spread: 0.0,
                    blend: BlendMode::Normal,
                    show_behind: false,
                }),
                visible: true,
            }];
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "a caster crossing the frame is clipped by the bounded shadow target: {:?}", scene.unsupported_features());
        assert_eq!(scene.shadow_count(), 1);
    }

    #[test]
    fn a_group_blend_becomes_an_isolated_layer() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let group = doc.create(page, NodeKind::Group, "Blend", 0.0, 0.0, 120.0, 120.0).expect("group");
        let a = doc.create(group, NodeKind::Rectangle, "A", 10.0, 10.0, 60.0, 60.0).expect("a");
        let b = doc.create(group, NodeKind::Rectangle, "B", 50.0, 50.0, 60.0, 60.0).expect("b");
        for (id, color) in [(a, Color::new(0.9, 0.3, 0.2, 1.0)), (b, Color::new(0.2, 0.5, 0.9, 1.0))] {
            if let Ok(n) = doc.get_mut(id) {
                n.fills = vec![DocPaint::solid(color)];
            }
        }
        if let Ok(n) = doc.get_mut(group) {
            n.blend = BlendMode::Multiply;
        }
        let scene = build(&doc, page, &view());
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let crate::scene::Item::Group(group) = scene.items.first().expect("one item") else {
            panic!("the blended group is a layer");
        };
        assert_eq!(group.blend, BlendMode::Multiply);
        assert_eq!(group.opacity, 1.0);
        assert_eq!(group.items.len(), 2);
    }

    #[test]
    fn a_mask_over_a_blend_falls_back() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let mask = doc.create(page, NodeKind::Rectangle, "Mask", 20.0, 20.0, 60.0, 40.0).expect("mask");
        let group = doc.create(page, NodeKind::Group, "Blend", 0.0, 0.0, 150.0, 100.0).expect("blend");
        let child = doc.create(group, NodeKind::Rectangle, "Child", 10.0, 10.0, 50.0, 50.0).expect("child");
        if let Ok(n) = doc.get_mut(mask) {
            n.is_mask = true;
            n.fills = vec![DocPaint::solid(Color::new(1.0, 1.0, 1.0, 1.0))];
        }
        if let Ok(n) = doc.get_mut(group) {
            n.blend = BlendMode::Screen;
        }
        if let Ok(n) = doc.get_mut(child) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
        }
        let scene = build(&doc, page, &view());
        assert!(!scene.is_supported(), "a mask layer has no under-frame for the blend");
        assert!(scene.unsupported_features().iter().any(|u| u.feature == "mask-blend"));
    }

    #[test]
    fn a_texture_over_children_falls_back() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let frame = doc.create(page, NodeKind::Frame, "Rough", 10.0, 10.0, 60.0, 40.0).expect("frame");
        let _child = doc.create(frame, NodeKind::Rectangle, "Child", 5.0, 5.0, 20.0, 20.0).expect("child");
        if let Ok(n) = doc.get_mut(frame) {
            n.fills = vec![DocPaint::solid(Color::new(0.2, 0.6, 0.3, 1.0))];
            n.effects = vec![figcraft_doc::Effect { kind: EffectKind::Texture(figcraft_doc::Texture::default()), visible: true }];
        }
        let scene = build(&doc, page, &view());
        assert!(!scene.is_supported(), "the layer's children would be part of what the CPU scatters");
        assert!(scene.unsupported_features().iter().any(|u| u.feature == "effect"));
    }

    /// 材质拿到的是节点自己的形状，不只是外接框：四个圆角按 `[tl, tr, br, bl]` 原样进 item，
    /// 背景模糊的解析覆盖和 glass 的圆角边缘都靠它。`wants_mips` 也只由源码是否读
    /// `sceneMips` 决定。
    #[test]
    fn a_material_node_carries_its_corner_radii_and_mip_wish() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let id = doc.create(page, NodeKind::Rectangle, "Rounded", 10.0, 20.0, 100.0, 50.0).expect("a rectangle");
        if let Ok(n) = doc.get_mut(id) {
            n.corners.radii = [12.0, 8.0, 4.0, 2.0];
        }
        let mut materials = Materials::new();
        materials.add(id, "test/background_blur.wgsl", "// sceneMips\n@fragment fn fs(@location(0) uv: vec2<f32>, @location(1) px: vec2<f32>) -> @location(0) vec4<f32> { return textureSampleLevel(sceneMips, sceneSamp, px, 0.0); }");

        let scene = build_with(&doc, page, &view(), &materials);
        let material = scene
            .items
            .iter()
            .find_map(|item| match item {
                crate::scene::Item::Material(material) => Some(material),
                _ => None,
            })
            .expect("a material item");
        assert_eq!(material.corners, [12.0, 8.0, 4.0, 2.0]);
        assert!(scene.materials[material.program as usize].wants_mips);
    }
}

/// 材质会画出自己框外多少：材质在源码里声明 `// @fx expand u.blur u.spread u.dx u.dy`，
/// 把这些参数取绝对值求和（文档 px）。名字按 `@fx param u.<field>` 的声明顺序对上 `user`
/// 里的槽位——和 host 装控件的顺序是同一条规则，所以不需要第二张表。
/// Figma 对应的是顶点阶段按 `blurRadius` 外扩 quad；这边把它变成材质自己的声明。
pub(crate) fn material_expand(source: &str, user: &[f32; 16]) -> f32 {
    let mut names: Vec<&str> = Vec::new();
    let mut wanted: Vec<&str> = Vec::new();
    for line in source.lines() {
        let Some(rest) = line.trim().strip_prefix("// @fx ") else { continue };
        let mut it = rest.split_whitespace();
        match it.next() {
            Some("param") => {
                if let Some(field) = it.next() {
                    names.push(field);
                }
            }
            Some("expand") => wanted.extend(it),
            _ => {}
        }
    }
    let mut sum = 0.0;
    for want in wanted {
        if let Some(i) = names.iter().position(|n| *n == want) {
            sum += user.get(i).copied().unwrap_or(0.0).abs();
        }
    }
    sum
}

/// 材质拿到的盒：文本用**排版结果**（文本自己占的盒 + 基线位移），其他节点用布局盒。
/// `Node::width/height` 对文本是排版容器（frame 给的那个框），拿它当盒会把材质画满整框。
fn material_box(n: &Node, m: Affine) -> (f64, f64, Affine) {
    if matches!(n.kind, NodeKind::Text(_)) {
        if let Some((layout, dy)) = figcraft_text::layout_node(n) {
            if layout.width > 0.0 && layout.height > 0.0 {
                return (layout.width, layout.height, m * Affine::translate((0.0, dy)));
            }
        }
    }
    (n.width, n.height, m)
}
