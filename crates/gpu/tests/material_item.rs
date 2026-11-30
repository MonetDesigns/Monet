//! An external `.wgsl` material is a scene **item**: it draws where its node is, in the node's
//! transform, at the node's place in the painter's order, over the frame as it stands.
//!
//! These tests build the scene by hand because the document front end does not emit materials yet.
//! They are the contract the front end will have to meet: what a material sees under itself, what
//! its `uv`/`px` mean, that a rotation turns the material with the node, and that a material this
//! build cannot serve paints nothing rather than punching a hole.

use figcraft_gpu::{render::Renderer, Clip, Item, MaterialNode, Scene, Viewport};

/// The backdrop: a red field, so a material that reads `sceneTex` can be told apart from one that
/// invents its own colour.
fn backdrop() -> (figcraft_doc::Document, figcraft_doc::NodeId) {
    use figcraft_color::{Color, Paint};
    use figcraft_doc::{Document, NodeKind};

    let mut doc = Document::default();
    let page = doc.pages[0];
    if let Ok(n) = doc.get_mut(page) {
        n.fills.clear();
    }
    let red = doc.create(page, NodeKind::Rectangle, "Red", 0.0, 0.0, 200.0, 100.0).expect("red");
    if let Ok(n) = doc.get_mut(red) {
        n.fills = vec![Paint::solid(Color::new(1.0, 0.0, 0.0, 1.0))];
    }
    (doc, page)
}

fn viewport() -> Viewport {
    Viewport { origin: (0.0, 0.0), scale: 1.0, width: 200, height: 100 }
}

fn at(pixels: &[u8], x: usize, y: usize, width: usize) -> [u8; 4] {
    let i = (y * width + x) * 4;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

/// `uv.x` across the node: black on the left edge, red on the right edge. Alpha 1, so the output is
/// premultiplied whatever the mix.
const RAMP: &str = r#"
@fragment
fn fs(@location(0) uv: vec2<f32>) -> @location(0) vec4<f32> {
    return vec4<f32>(uv.x, 0.0, 0.0, 1.0);
}
"#;

fn material_item(scene: &mut Scene, mat: [f32; 6], size: [f32; 2], source: &str) -> u32 {
    material_item_with_user(scene, mat, size, source, [0.0; 16])
}

fn material_item_with_user(scene: &mut Scene, mat: [f32; 6], size: [f32; 2], source: &str, user: [f32; 16]) -> u32 {
    let program = scene.material("test/ramp.wgsl", source);
    scene.items.push(Item::Material(MaterialNode { mat, size, clip: figcraft_gpu::Clip::NONE, program, user, expand: 0.0, corners: [0.0; 4] }));
    program
}

fn material_item_with_corners(scene: &mut Scene, mat: [f32; 6], size: [f32; 2], source: &str, user: [f32; 16], corners: [f32; 4]) -> u32 {
    let program = scene.material("test/glass.wgsl", source);
    scene.items.push(Item::Material(MaterialNode { mat, size, clip: figcraft_gpu::Clip::NONE, program, user, expand: 0.0, corners }));
    program
}

/// The shipped glass shader, now an item: it must compile against the host preamble, read the
/// backdrop through the mip chain, and keep its rounded coverage. The node sits on a red field and
/// carries a 12 px corner; the centre is red (the backdrop), and a point just outside the rounded
/// corner is untouched red — no glass, no hole.
#[test]
fn the_migrated_glass_material_paints_its_rounded_node_only() {
    let (doc, page) = backdrop();
    let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
    let source = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/wgsl/glass_item.wgsl")).expect("glass.wgsl ships");
    let mut user = [0.0f32; 16];
    user[0] = -45.0; // light angle
    user[1] = 0.8;   // light intensity
    user[2] = 0.8;   // refraction
    user[3] = 20.0;  // depth, document px
    user[4] = 0.5;   // dispersion
    user[5] = 4.0;   // frost, document px
    user[6] = 0.0;   // splay
    material_item_with_corners(&mut scene, [1.0, 0.0, 0.0, 1.0, 50.0, 20.0], [100.0, 60.0], &source, user, [12.0; 4]);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let frame = renderer.render(&scene).expect("glass material item");
    let w = viewport().width as usize;
    let centre = at(frame.as_slice(), 100, 50, w);
    let outside = at(frame.as_slice(), 100, 10, w);
    let corner = at(frame.as_slice(), 52, 22, w);
    eprintln!("centre {centre:?} outside {outside:?} corner {corner:?}");

    assert!(centre[0] > 150, "the pane's centre did not read the red backdrop: {centre:?}");
    assert!(centre[2] < 120, "the pane invented a blue tint: {centre:?}");
    assert_eq!(outside, [255, 0, 0, 255], "glass painted outside its node: {outside:?}");
    assert_eq!(corner, [255, 0, 0, 255], "glass painted outside the rounded corner: {corner:?}");
}

/// The real glass card, drawn twice: once through the old `Item::Glass` pane and once through the
/// shipped `glass.wgsl` as an item. The item path must replace the old pane, read the same backdrop
/// and stay within the same rounded box.
#[test]
fn the_item_glass_matches_the_old_glass_pane_on_the_real_card() {
    use figcraft_gpu::doc_scene;

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let bytes = std::fs::read(root.join("examples/glass-and-vectors.figcraft")).expect("read");
    let mut loaded = figcraft_format::load_bytes_with_versions(&bytes).expect("decode");
    let doc = &mut loaded.doc;
    let page = doc.pages[0];
    let view = Viewport { origin: (0.0, 0.0), scale: 0.5, width: 1040, height: 380 };
    let glass_id = doc
        .ids()
        .find(|id| {
            doc.node(*id).is_some_and(|n| {
                n.effects
                    .iter()
                    .any(|e| e.visible && matches!(e.kind, figcraft_doc::EffectKind::Glass(_)))
            })
        })
        .expect("the example has a glass pane");
    let source = std::fs::read_to_string(root.join("assets/wgsl/glass_item.wgsl")).expect("glass.wgsl");
    let mut materials = doc_scene::Materials::new();
    materials.add(glass_id, "assets/wgsl/glass.wgsl", source);

    let old = doc_scene::build(doc, page, &view);
    let new = doc_scene::build_with(doc, page, &view, &materials);
    assert!(old.is_supported(), "old: {:?}", old.unsupported_features());
    assert!(new.is_supported(), "new: {:?}", new.unsupported_features());
    assert_eq!(old.glass_count(), 1);
    assert_eq!(new.glass_count(), 0, "the old pane was not replaced");
    assert_eq!(new.material_nodes(), vec![glass_id]);

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let old_image = renderer.render(&old).expect("old glass");
    let new_image = renderer.render(&new).expect("item glass");
    let tolerance = figcraft_gpu::diff::Tolerance { per_channel: 40, max_bad_ratio: 0.25 };
    let report = figcraft_gpu::diff::compare(&old_image, &new_image, tolerance).expect("same size");
    eprintln!("item glass vs old pane: {}", report.summary());
    assert!(report.passes(tolerance), "the item glass differs: {}", report.summary());
}

#[test]
fn a_material_draws_inside_its_node_and_leaves_the_frame_alone() {
    let (doc, page) = backdrop();
    let scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
    let mut scene = scene;
    // 100×60 node at (50, 20): its quad is device x 50..150, y 20..80.
    material_item(&mut scene, [1.0, 0.0, 0.0, 1.0, 50.0, 20.0], [100.0, 60.0], RAMP);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let frame = renderer.render(&scene).expect("material item");
    let w = viewport().width as usize;

    let left = at(frame.as_slice(), 55, 50, w);
    let right = at(frame.as_slice(), 145, 50, w);
    let above = at(frame.as_slice(), 100, 10, w);
    let below = at(frame.as_slice(), 100, 90, w);
    eprintln!("left {left:?} right {right:?} above {above:?} below {below:?}");

    // The uv runs across the node, so the left end is dark and the right end is red.
    assert!(left[0] < 40, "the node's left edge is not uv 0: {left:?}");
    assert!(right[0] > 215, "the node's right edge is not uv 1: {right:?}");
    // And the material paints nowhere else: the frame outside the node is still the backdrop, with
    // no hole and nothing left over from the copy it reads.
    for (name, px) in [("above", above), ("below", below)] {
        assert_eq!(px, [255, 0, 0, 255], "the material bled {name} its node: {px:?}");
    }
}

#[test]
fn a_rotated_material_turns_with_its_node() {
    let (doc, page) = backdrop();
    let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
    // 90°: local (x, y) → (100 - y, 20 + x). The 80×40 node lands at device x 60..100, y 20..100 —
    // taller than wide, which is the point: uv.x now runs down the screen, not across it.
    material_item(&mut scene, [0.0, 1.0, -1.0, 0.0, 100.0, 20.0], [80.0, 40.0], RAMP);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let frame = renderer.render(&scene).expect("rotated material");
    let w = viewport().width as usize;

    let top = at(frame.as_slice(), 70, 25, w);
    let bottom = at(frame.as_slice(), 70, 95, w);
    let off_left = at(frame.as_slice(), 20, 70, w);
    eprintln!("top {top:?} bottom {bottom:?} off-left {off_left:?}");
    assert!(top[0] < 40, "uv 0 is not at the node's top after the turn: {top:?}");
    assert!(bottom[0] > 215, "uv 1 is not at the node's bottom after the turn: {bottom:?}");
    assert_eq!(off_left, [255, 0, 0, 255], "the rotated quad left its node's box: {off_left:?}");
}

/// A material that asks for bindings this build does not have (a texture, an extra uniform) is/// refused by name. The refusal must be visible in the frame — the node paints nothing — and it
/// must not be a hole either: what was under the node stays exactly as it was.
/// The document front end hands a bound node's source over, and the material lands **where the
/// node is** — one item, at the node's place in the order, over the node's own fill.
#[test]
fn a_bound_node_becomes_one_material_item_at_its_place() {
    use figcraft_gpu::doc_scene;

    let (mut doc, page) = backdrop();
    let id = {
        use figcraft_color::{Color, Paint};
        use figcraft_doc::NodeKind;
        let id = doc.create(page, NodeKind::Rectangle, "Material", 50.0, 20.0, 100.0, 60.0).expect("node");
        if let Ok(n) = doc.get_mut(id) {
            n.fills = vec![Paint::solid(Color::new(0.0, 0.0, 1.0, 1.0))];
        }
        id
    };
    let mut materials = doc_scene::Materials::new();
    materials.add(id, "test/ramp.wgsl", RAMP);
    let scene = doc_scene::build_with(&doc, page, &viewport(), &materials);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
    assert_eq!(scene.items.iter().filter(|item| matches!(item, Item::Material(_))).count(), 1, "the bound node is not one item");
    assert_eq!(scene.materials.len(), 1);

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let frame = renderer.render(&scene).expect("bound material");
    let w = viewport().width as usize;
    let covered = at(frame.as_slice(), 145, 50, w);
    let clear = at(frame.as_slice(), 100, 10, w);
    let past = at(frame.as_slice(), 152, 50, w);
    eprintln!("covered {covered:?} clear {clear:?} past-node {past:?}");
    // The node's own blue fill is replaced by the material's ramp at its right edge.
    assert!(covered[0] > 215 && covered[2] < 40, "the material is not over the node's fill: {covered:?}");
    assert_eq!(clear, [255, 0, 0, 255], "the page above the node changed");
    assert_eq!(past, [255, 0, 0, 255], "the material bled past the node");

    let why = scene.tile_unsafe_reason(4096).expect("a material must refuse tiling");
    assert!(why.contains("material"), "unexpected refusal: {why}");
}

/// A material inside a **clipping** container — every auto layout frame clips its children — must
/// still be drawn, cropped by that container. Refusing it took the whole page off the GPU, and the
/// old channel no longer composites an item material, so the effect simply disappeared the moment
/// the layer was dropped into a layout.
#[test]
fn a_material_inside_a_clipping_frame_is_cropped_not_refused() {
    use figcraft_gpu::doc_scene;

    let (mut doc, page) = backdrop();
    let id = {
        use figcraft_color::{Color, Paint};
        use figcraft_doc::NodeKind;
        let frame = doc.create(page, NodeKind::Frame, "Clip", 20.0, 10.0, 80.0, 60.0).expect("frame");
        if let Ok(n) = doc.get_mut(frame) {
            n.clip = true;
            n.fills.clear();
        }
        // Sticks out of the frame on the right: x 40..140 against a frame that ends at x 100.
        let id = doc.create(frame, NodeKind::Rectangle, "Material", 20.0, 10.0, 100.0, 40.0).expect("node");
        if let Ok(n) = doc.get_mut(id) {
            n.fills = vec![Paint::solid(Color::new(0.0, 0.0, 1.0, 1.0))];
        }
        id
    };
    let mut materials = doc_scene::Materials::new();
    materials.add(id, "test/ramp.wgsl", RAMP);
    let scene = doc_scene::build_with(&doc, page, &viewport(), &materials);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
    assert_eq!(scene.items.iter().filter(|item| matches!(item, Item::Material(_))).count(), 1, "the clipped material was dropped");

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let frame = renderer.render(&scene).expect("clipped material");
    let w = viewport().width as usize;
    let inside = at(frame.as_slice(), 95, 30, w);
    let outside = at(frame.as_slice(), 110, 30, w);
    eprintln!("inside {inside:?} outside {outside:?}");
    // Inside the frame the ramp is drawn (red rises with `uv.x`, no blue from the node's fill).
    assert!(inside[0] > 120 && inside[2] < 60, "the clipped material is not drawn inside the frame: {inside:?}");
    // Past the frame's edge nothing of it survives: the red backdrop is untouched.
    assert_eq!(outside, [255, 0, 0, 255], "the material painted past its clipping frame");
}

/// The first material written for the item contract, run as shipped: it sees the node's own fill
/// through `sceneTex`, grains it, and touches nothing outside the node.
#[test]
fn the_shipped_item_material_runs_from_the_real_file() {
    use figcraft_gpu::doc_scene;

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = std::fs::read_to_string(root.join("assets/wgsl/item_grain.wgsl")).expect("item_grain.wgsl");
    assert!(!source.contains("@group("), "an item material must not declare bindings of its own");

    let (mut doc, page) = backdrop();
    let id = {
        use figcraft_color::{Color, Paint};
        use figcraft_doc::NodeKind;
        let id = doc.create(page, NodeKind::Rectangle, "Grain", 50.0, 20.0, 100.0, 60.0).expect("node");
        if let Ok(n) = doc.get_mut(id) {
            n.fills = vec![Paint::solid(Color::new(0.5, 0.5, 0.5, 1.0))];
        }
        id
    };
    let mut materials = doc_scene::Materials::new();
    materials.add(id, "assets/wgsl/item_grain.wgsl", source);
    let scene = doc_scene::build_with(&doc, page, &viewport(), &materials);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
    assert_eq!(scene.material_nodes(), vec![id]);

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let without = {
        let plain = doc_scene::build(&doc, page, &viewport());
        renderer.render(&plain).expect("no material")
    };
    let frame = renderer.render(&scene).expect("grain");
    let w = viewport().width as usize;

    // Inside the node the flat grey is grained and darkened at the corners.
    let mut changed = 0;
    for y in 22..78 {
        for x in 52..148 {
            if at(frame.as_slice(), x, y, w) != at(without.as_slice(), x, y, w) {
                changed += 1;
            }
        }
    }
    assert!(changed > 5_000, "the material barely touched its node: {changed} px");
    let corner = at(frame.as_slice(), 53, 23, w);
    let middle = at(frame.as_slice(), 100, 50, w);
    assert!(corner[0] < middle[0], "the vignette does not darken the corner: {corner:?} vs {middle:?}");
    // And outside the node the frame is untouched, byte for byte.
    for (x, y) in [(10usize, 10usize), (100, 90), (170, 50), (100, 5)] {
        assert_eq!(at(frame.as_slice(), x, y, w), at(without.as_slice(), x, y, w), "the material leaked at {x},{y}");
    }
}

#[test]
fn a_material_with_bindings_of_its_own_is_refused_not_guessed() {
    let (doc, page) = backdrop();
    let plain = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
    let mut with = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
    const NEEDS_TEXTURE: &str = r#"
@group(0) @binding(3) var theirTex: texture_2d<f32>;

@fragment
fn fs(@location(0) uv: vec2<f32>) -> @location(0) vec4<f32> {
    return textureSample(theirTex, sceneSamp, uv);
}
"#;
    material_item(&mut with, [1.0, 0.0, 0.0, 1.0, 50.0, 20.0], [100.0, 60.0], NEEDS_TEXTURE);

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let expected = renderer.render(&plain).expect("backdrop");
    let actual = renderer.render(&with).expect("a refused material is not a render failure");
    assert_eq!(expected.as_slice(), actual.as_slice(), "a refused material changed the frame");
}

/// 材质自己的控件值走 `host.user0..user3`，按 `@fx param` 的声明顺序装、装原始界面值。
/// 这里放三个值进前三格，片元把它们直接当 rgb 输出：通道写错一格，颜色就不对。
#[test]
fn a_material_reads_its_own_controls_from_the_host_block() {
    const SHOWS_USER: &str = r#"
@fragment
fn fs(@location(0) uv: vec2<f32>) -> @location(0) vec4<f32> {
    return vec4<f32>(host.user0.x, host.user0.y, host.user0.z, 1.0);
}
"#;
    let (doc, page) = backdrop();
    let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
    let mut user = [0.0f32; 16];
    user[0] = 0.25;
    user[1] = 0.5;
    user[2] = 0.75;
    material_item_with_user(&mut scene, [1.0, 0.0, 0.0, 1.0, 50.0, 20.0], [100.0, 60.0], SHOWS_USER, user);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let frame = renderer.render(&scene).expect("material with controls");
    let px = at(frame.as_slice(), 100, 50, viewport().width as usize);
    eprintln!("user pixel {px:?}");
    assert!((i32::from(px[0]) - 64).abs() <= 2, "user0.x is not 0.25: {px:?}");
    assert!((i32::from(px[1]) - 128).abs() <= 2, "user0.y is not 0.5: {px:?}");
    assert!((i32::from(px[2]) - 191).abs() <= 2, "user0.z is not 0.75: {px:?}");
}

/// 迁移后的 `noise.wgsl` 是 item 材质：它不自带 binding，控件从 `host.user0..user2` 来。
/// 满密度、白色 mono 噪声把节点的像素推到纯白；节点框外一个像素都不能动。
#[test]
fn the_migrated_noise_material_paints_its_node_only() {
    const NOISE: &str = include_str!("../../../assets/wgsl/noise.wgsl");
    let (doc, page) = backdrop();
    let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
    let mut user = [0.0f32; 16];
    user[0] = 1.0;   // kind: mono
    user[1] = 40.0;  // size
    user[2] = 100.0; // density 100%: the window keeps everything
    user[3] = 0.0;   // seed
    user[4] = 1.0;   // colour: white
    user[5] = 1.0;
    user[6] = 1.0;
    user[7] = 1.0;
    material_item_with_user(&mut scene, [1.0, 0.0, 0.0, 1.0, 50.0, 20.0], [100.0, 60.0], NOISE, user);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let frame = renderer.render(&scene).expect("noise material");
    let w = viewport().width as usize;
    let inside = at(frame.as_slice(), 100, 50, w);
    let outside = at(frame.as_slice(), 20, 50, w);
    eprintln!("inside {inside:?} outside {outside:?}");
    assert!(inside[0] > 230 && inside[1] > 230 && inside[2] > 230, "the noise did not paint its node: {inside:?}");
    assert_eq!(outside, [255, 0, 0, 255], "the noise bled outside its node: {outside:?}");
}

/// 迁移后的噪声锚在**文档坐标**上（host 给 `metrics.x` = 每文档单位多少设备像素），且相位以
/// **节点中心**为原点。两条必须同时成立，否则拖动会游、缩放会变：
///
/// - 同一个文档点，换了缩放，取值不变；
/// - 同一个**层内位置**，把节点挪到别处，取值不变（层内局部坐标相同 → 同一块噪声）。
///
/// 取样点特意不放在中心：中心点上 `px - 半尺寸` 和 `px - 中心` 恰好相等，会把「拿半尺寸当原点」
/// 这种错掩盖过去。
#[test]
fn the_noise_pattern_is_anchored_in_document_space() {
    const NOISE: &str = include_str!("../../../assets/wgsl/noise.wgsl");
    let mut user = [0.0f32; 16];
    user[0] = 0.0;   // kind: multi (continuous values, so the comparison is exact)
    user[1] = 40.0;  // size: 40 document px per cell
    user[2] = 100.0; // density 100%: the window keeps everything
    user[3] = 3.0;   // seed
    user[4] = 1.0;   // primary colour; its alpha is the amount the noise is mixed in with
    user[7] = 1.0;

    // 层内位置（文档单位，相对节点左上角）：都离边缘足够远，AA 碰不到。
    const IN_NODE: [(f32, f32); 3] = [(17.0, 13.0), (63.0, 29.0), (88.0, 71.0)];
    const SIZE: (f32, f32) = (100.0, 80.0);

    // 节点左上角放在 `at`（文档坐标），`scale` 是缩放；返回三个层内取样点。
    let render = |origin: (f32, f32), scale: f32| -> Option<[[u8; 4]; 3]> {
        let (doc, page) = backdrop();
        let viewport = Viewport { origin: (0.0, 0.0), scale: f64::from(scale), width: 460, height: 400 };
        let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport);
        let mat = [scale, 0.0, 0.0, scale, origin.0 * scale, origin.1 * scale];
        material_item_with_user(&mut scene, mat, [SIZE.0, SIZE.1], NOISE, user);
        let mut renderer = Renderer::new()?;
        let frame = renderer.render(&scene).expect("noise at this placement");
        let w = viewport.width as usize;
        let mut out = [[0u8; 4]; 3];
        for (i, (dx, dy)) in IN_NODE.iter().enumerate() {
            let x = ((origin.0 + dx) * scale) as usize;
            let y = ((origin.1 + dy) * scale) as usize;
            out[i] = at(frame.as_slice(), x, y, w);
        }
        Some(out)
    };

    let close = |a: [[u8; 4]; 3], b: [[u8; 4]; 3], why: &str| {
        for i in 0..3 {
            for c in 0..3 {
                assert!(
                    (i32::from(a[i][c]) - i32::from(b[i][c])).abs() <= 12,
                    "{why} at probe {i}: {:?} vs {:?}",
                    a[i],
                    b[i]
                );
            }
        }
    };

    let Some(one) = render((20.0, 20.0), 1.0) else {
        eprintln!("SKIP: no adapter");
        return;
    };
    close(one, render((20.0, 20.0), 2.0).expect("same adapter"), "the pattern changed with zoom");
    close(one, render((180.0, 120.0), 1.0).expect("same adapter"), "the pattern moved with the node");
}


/// 第二份迁过来的材质：`grid.wgsl` 作为 item 画在它所属的节点里。mode 1（GRID）每个 cell 是四边
/// 描线的方块，线落在 cell 边界上；节点外的像素一个都不许碰。
#[test]
fn the_migrated_grid_material_draws_cell_edges_inside_its_node() {
    const GRID: &str = include_str!("../../../assets/wgsl/grid.wgsl");
    let mut user = [0.0f32; 16];
    user[0] = 1.0;   // mode: GRID
    user[1] = 20.0;  // cell: 20 document px
    user[2] = 0.0;   // gutter
    user[3] = 0.0;   // offset
    user[6] = 2.0;   // line: 2 document px, so the edge is a solid 2-device-px band at 100%
    user[7] = 1.0;   // colour: white
    user[8] = 1.0;
    user[9] = 1.0;
    user[10] = 1.0;

    let (doc, page) = backdrop();
    let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
    material_item_with_user(&mut scene, [1.0, 0.0, 0.0, 1.0, 20.0, 20.0], [100.0, 80.0], GRID, user);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let frame = renderer.render(&scene).expect("grid material");
    let w = viewport().width as usize;
    // 节点在 (20,20)，所以文档 x=60 是层内 40（cell 边界），x=70 是层内 50（cell 中间）。
    // 1 设备像素的发丝线压在整数边界上，会落在两像素之间各占一半，所以看相邻两像素里最亮的那个。
    let a = at(frame.as_slice(), 59, 50, w);
    let b = at(frame.as_slice(), 60, 50, w);
    let best = (0..3).map(|c| a[c].max(b[c])).collect::<Vec<_>>();
    let mid_cell = at(frame.as_slice(), 70, 50, w);
    let outside = at(frame.as_slice(), 10, 50, w);
    eprintln!("edge {a:?} {b:?} mid {mid_cell:?} outside {outside:?}");
    assert!(best.iter().all(|v| *v > 200), "the cell edge is not inked: {a:?} {b:?}");
    assert_eq!(mid_cell, [255, 0, 0, 255], "the cell interior should stay the backdrop: {mid_cell:?}");
    assert_eq!(outside, [255, 0, 0, 255], "the grid bled outside its node: {outside:?}");
}

/// `shadow.wgsl` 迁到 item 契约之后的两件事：**盒子撑开**（`expand`）和**解析覆盖**。
/// 这两条是 Figma 的 `ROUNDED_RECTANGLE_BLUR` + `MASK_KNOCKOUT_SHADOW_TILE` 的行为：
/// 没模糊时是二值矩形、有模糊时是三角核的累积分布，挖空按宿主框二值判断。
mod shadow_item {
    use super::*;

    pub(super) const SHADOW: &str = include_str!("../../../assets/wgsl/shadow.wgsl");
    pub(super) const INNER_SHADOW: &str = include_str!("../../../assets/wgsl/inner_shadow.wgsl");

    /// user 槽按 `@fx param` 的声明顺序：dx dy blur spread r g b a knockout。
    /// `kind` 已拆成两份材质（`shadow.wgsl` / `inner_shadow.wgsl`），槽位整体前移了一位；
    /// 这里仍收 `kind` 只是让调用点读得懂，不再装进槽里。内阴影没有 knockout，那个槽它不读。
    pub(super) fn user(_kind: f32, dx: f32, dy: f32, blur: f32, spread: f32, rgba: [f32; 4], knockout: f32, _radius: f32) -> [f32; 16] {
        let mut u = [0.0; 16];
        u[0] = dx;
        u[1] = dy;
        u[2] = blur;
        u[3] = spread;
        u[4] = rgba[0];
        u[5] = rgba[1];
        u[6] = rgba[2];
        u[7] = rgba[3];
        u[8] = knockout;
        u
    }

    fn push(scene: &mut Scene, expand: f32, user: [f32; 16]) -> u32 {
        let program = scene.material("test/shadow.wgsl", SHADOW);
        scene.items.push(Item::Material(MaterialNode {
            mat: [1.0, 0.0, 0.0, 1.0, 50.0, 20.0],
            size: [100.0, 60.0],
            clip: figcraft_gpu::Clip::NONE,
            program,
            user,
            expand,
            corners: [0.0; 4],
        }));
        program
    }

    #[test]
    fn probe_host_block_at_two_zooms() {
        const PROBE: &str = r#"
@fragment
fn fs(@location(0) uv : vec2<f32>, @location(1) px : vec2<f32>) -> @location(0) vec4<f32> {
    let nu = normalize(host.c1.xy - host.c0.xy);
    let nv = normalize(host.c3.xy - host.c0.xy);
    let d = px - host.c0.xy;
    let local = vec2(dot(d, nu), dot(d, nv)) - vec2(host.metrics.z * host.metrics.x);
    let half = 0.5 * host.params.xy * host.metrics.y;
    return vec4<f32>((host.c0.x + 200.0) / 400.0, (host.c0.y + 200.0) / 400.0, host.params.x / 400.0, 1.0);
}
"#;
        let (doc, page) = backdrop();
        let sample = |scale: f32| -> Option<[u8; 4]> {
            let view = Viewport { origin: (0.0, 0.0), scale: f64::from(scale), width: (200.0 * scale) as u32, height: (100.0 * scale) as u32 };
            let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &view);
            let program = scene.material("test/probe.wgsl", PROBE);
            scene.items.push(Item::Material(MaterialNode {
                mat: [scale, 0.0, 0.0, scale, 50.0 * scale, 20.0 * scale],
                size: [100.0, 60.0],
                clip: figcraft_gpu::Clip::NONE,
                program,
                user: [0.0; 16],
                expand: 40.0,
                corners: [0.0; 4],
            }));
            let mut renderer = Renderer::new()?;
            let frame = renderer.render(&scene).ok()?;
            let w = view.width as usize;
            Some(at(frame.as_slice(), (100.0 * scale) as usize, (50.0 * scale) as usize, w))
        };
        let one = sample(1.0);
        let two = sample(2.0);
        eprintln!("probe zoom1 {one:?} zoom2 {two:?}");
    }
    /// 同一份文档在 100% 与 200% 下，同一个**文档点**必须得到同一个颜色：材质的几何量（节点
    /// 尺寸、偏移、模糊半径、圆角）都是文档单位，缩放只该改变每文档单位落到多少设备像素。
    /// 这条是用来钉死「放得越大影子越往左上跑」那类单位错的。
    #[test]
    fn the_shadow_keeps_its_document_geometry_when_the_view_zooms() {
        let (doc, page) = backdrop();
        let sample = |scale: f32| -> Option<Vec<[u8; 4]>> {
            let view = Viewport { origin: (0.0, 0.0), scale: f64::from(scale), width: (200.0 * scale) as u32, height: (100.0 * scale) as u32 };
            let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &view);
            let program = scene.material("test/shadow_zoom.wgsl", SHADOW);
            scene.items.push(Item::Material(MaterialNode {
                mat: [scale, 0.0, 0.0, scale, 50.0 * scale, 20.0 * scale],
                size: [100.0, 60.0],
                clip: figcraft_gpu::Clip::NONE,
                program,
                user: user(0.0, 10.0, 10.0, 10.0, 0.0, [0.0, 0.0, 0.0, 1.0], 1.0, 12.0),
                expand: 40.0,
                corners: [12.0; 4],
            }));
            let mut renderer = Renderer::new()?;
            let frame = renderer.render(&scene).ok()?;
            let w = view.width as usize;
            let p = |x: f32, y: f32| at(frame.as_slice(), (x * scale) as usize, (y * scale) as usize, w);
            Some(vec![p(150.0, 85.0), p(163.0, 92.0), p(175.0, 98.0), p(60.0, 30.0)])
        };
        let (Some(one), Some(two)) = (sample(1.0), sample(2.0)) else {
            eprintln!("SKIP: no adapter");
            return;
        };
        eprintln!("zoom 1 {one:?} zoom 2 {two:?}");
        for (a, b) in one.iter().zip(&two) {
            for (x, y) in a.iter().zip(b) {
                assert!(x.abs_diff(*y) <= 8, "the shadow moved with the zoom: {a:?} vs {b:?}");
            }
        }
    }
    /// 无模糊 + 不挖空：整块节点是纯色，节点外（哪怕在撑开的 quad 里）仍是底色。
    #[test]
    fn an_unblurred_shadow_fills_its_node_and_nothing_else() {
        let (doc, page) = backdrop();
        let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
        push(&mut scene, 20.0, user(0.0, 0.0, 0.0, 0.0, 0.0, [0.0, 0.0, 0.0, 1.0], 0.0, 0.0));
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let Some(mut renderer) = Renderer::new() else {
            eprintln!("SKIP: no adapter");
            return;
        };
        let frame = renderer.render(&scene).expect("shadow item");
        let w = viewport().width as usize;
        let inside = at(frame.as_slice(), 100, 50, w);
        let outside = at(frame.as_slice(), 100, 90, w); // 节点下方 10px，在撑开的 quad 内
        let left = at(frame.as_slice(), 40, 50, w);
        eprintln!("inside {inside:?} outside {outside:?} left {left:?}");
        assert!(inside[0] < 24, "the node is not covered: {inside:?}");
        assert_eq!(outside, [255, 0, 0, 255], "an unblurred shadow must not reach past the node: {outside:?}");
        assert_eq!(left, [255, 0, 0, 255], "the expanded quad must be transparent where there is no shadow: {left:?}");
    }

    fn push_inner(scene: &mut Scene, user: [f32; 16]) -> u32 {
        let program = scene.material("test/inner_shadow.wgsl", INNER_SHADOW);
        scene.items.push(Item::Material(MaterialNode {
            mat: [1.0, 0.0, 0.0, 1.0, 50.0, 20.0],
            size: [100.0, 60.0],
            clip: figcraft_gpu::Clip::NONE,
            program,
            user,
            expand: 0.0,
            corners: [0.0; 4],
        }));
        program
    }

    /// 内阴影（拆出来的第二份材质）：只有节点内部靠边的一圈变暗，节点中心与节点外都是原样。
    #[test]
    fn an_inner_shadow_paints_only_inside_the_node() {
        let (doc, page) = backdrop();
        let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
        push_inner(&mut scene, user(1.0, 0.0, 0.0, 8.0, 0.0, [0.0, 0.0, 0.0, 1.0], 0.0, 0.0));
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let Some(mut renderer) = Renderer::new() else {
            eprintln!("SKIP: no adapter");
            return;
        };
        let frame = renderer.render(&scene).expect("inner shadow item");
        let w = viewport().width as usize;
        let edge = at(frame.as_slice(), 100, 21, w); // 上边缘里侧 1px
        let center = at(frame.as_slice(), 100, 50, w);
        let outside = at(frame.as_slice(), 100, 90, w);
        eprintln!("edge {edge:?} center {center:?} outside {outside:?}");
        assert!(edge[0] < 200, "an inner shadow must darken the inside of the edge: {edge:?}");
        assert_eq!(center, [255, 0, 0, 255], "an inner shadow must not reach the middle: {center:?}");
        assert_eq!(outside, [255, 0, 0, 255], "an inner shadow must stay inside the node: {outside:?}");
    }

    /// 有偏移 + 有模糊 + 挖空：节点右下角外面那一圈要变暗（影子），节点里面被挖空保持底色。
    #[test]
    fn a_blurred_shadow_paints_beyond_the_node_and_is_knocked_out_under_it() {
        let (doc, page) = backdrop();
        let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
        push(&mut scene, 30.0, user(0.0, 12.0, 12.0, 10.0, 0.0, [0.0, 0.0, 0.0, 1.0], 1.0, 0.0));
        assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
        let Some(mut renderer) = Renderer::new() else {
            eprintln!("SKIP: no adapter");
            return;
        };
        let frame = renderer.render(&scene).expect("shadow item");
        let w = viewport().width as usize;
        let core = at(frame.as_slice(), 100, 50, w);
        let under = at(frame.as_slice(), 100, 85, w); // 节点下沿外 5px
        eprintln!("core {core:?} under {under:?}");
        assert_eq!(core, [255, 0, 0, 255], "knockout must leave the node's own pixels alone: {core:?}");
        assert!(under[0] < 200, "the blur did not paint under the node's bottom edge: {under:?}");
    }
}

#[test]
fn the_shadow_offset_moves_the_box_and_a_corner_radius_keeps_the_edges_smooth() {
    let (doc, page) = backdrop();
    let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
    let offset_program = scene.material("test/shadow_offset.wgsl", shadow_item::SHADOW);
    // 偏移 40 在 x：影子框整体右移，节点右侧 20px 处是影子，上方 10px 处不是。
    scene.items.push(Item::Material(MaterialNode {
        mat: [1.0, 0.0, 0.0, 1.0, 50.0, 20.0],
        size: [100.0, 60.0],
        clip: Clip::NONE,
        program: offset_program,
        user: shadow_item::user(0.0, 40.0, 0.0, 0.0, 0.0, [0.0, 0.0, 0.0, 1.0], 1.0, 0.0),
        expand: 60.0,
        corners: [0.0; 4],
    }));
    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let frame = renderer.render(&scene).expect("offset shadow");
    let w = viewport().width as usize;
    let right = at(frame.as_slice(), 170, 50, w);
    let above = at(frame.as_slice(), 100, 10, w);
    eprintln!("offset right {right:?} above {above:?}");
    assert!(right[0] < 24, "the shadow did not follow its offset: {right:?}");
    assert_eq!(above, [255, 0, 0, 255], "the shadow leaked above the node with no +y offset: {above:?}");

    // 圆角 + 模糊：外沿要连续，不能出现台阶（相邻两像素的亮度差不超过 40）。
    let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport());
    let round_program = scene.material("test/shadow_round.wgsl", shadow_item::SHADOW);
    scene.items.push(Item::Material(MaterialNode {
        mat: [1.0, 0.0, 0.0, 1.0, 50.0, 20.0],
        size: [100.0, 60.0],
        clip: Clip::NONE,
        program: round_program,
        user: shadow_item::user(0.0, 10.0, 10.0, 10.0, 0.0, [0.0, 0.0, 0.0, 1.0], 1.0, 12.0),
        expand: 40.0,
        corners: [12.0; 4],
    }));
    let frame = renderer.render(&scene).expect("rounded shadow");
    let row: Vec<u8> = (60..140).map(|x| at(frame.as_slice(), x, 84, w)[0]).collect();
    let jump = row.windows(2).map(|p| p[0].abs_diff(p[1])).max().unwrap_or(0);
    eprintln!("rounded row {row:?} max step {jump}");

    assert!(jump <= 40, "the rounded blur has a step of {jump} between neighbouring pixels: {row:?}");
}

/// 第四份迁过来的材质：`background_blur.wgsl` 作为 item，读 `sceneMips` 的 mip 链，把节点
/// 下面的棋盘格糊开；节点外（包括圆角外、但仍在 quad 里）逐字节不变。
#[test]
fn the_migrated_background_blur_material_reads_the_mip_chain_inside_its_node() {
    use figcraft_color::{Color, Paint};
    use figcraft_doc::{Document, NodeKind};

    const BLUR: &str = include_str!("../../../assets/wgsl/background_blur.wgsl");

    // 200×100 的 10 px 棋盘格：节点内相邻格子是纯黑/纯白，模糊后应接近同一个灰。
    let mut doc = Document::default();
    let page = doc.pages[0];
    if let Ok(n) = doc.get_mut(page) {
        n.fills.clear();
    }
    for row in 0..10 {
        for col in 0..20 {
            let id = doc
                .create(page, NodeKind::Rectangle, "checker", f64::from(col) * 10.0, f64::from(row) * 10.0, 10.0, 10.0)
                .expect("checker");
            let ink = if (row + col) % 2 == 0 { Color::new(0.0, 0.0, 0.0, 1.0) } else { Color::new(1.0, 1.0, 1.0, 1.0) };
            if let Ok(n) = doc.get_mut(id) {
                n.fills = vec![Paint::solid(ink)];
            }
        }
    }

    // 材质绑在文档里的一个圆角节点上，不是手推 item：这条路径同时验证 `corners` 从
    // `doc_scene` 进到 host，以及 `Materials` 的绑定被就地画成材质。
    let node = doc.create(page, NodeKind::Rectangle, "Blur", 50.0, 20.0, 100.0, 60.0).expect("blur node");
    if let Ok(n) = doc.get_mut(node) {
        n.fills.clear();
        n.corners.radii = [12.0; 4];
    }

    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let before = renderer.render(&figcraft_gpu::doc_scene::build(&doc, page, &viewport())).expect("checker");

    let mut user = [0.0f32; 16];
    user[0] = 8.0; // blur, document px
    let mut materials = figcraft_gpu::doc_scene::Materials::new();
    materials.add_with_user(node, "test/background_blur.wgsl", BLUR, user);
    let scene = figcraft_gpu::doc_scene::build_with(&doc, page, &viewport(), &materials);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
    let after = renderer.render(&scene).expect("background blur material");
    let w = viewport().width as usize;

    // 两个相邻格子的中心：模糊前一个纯白一个纯黑，模糊后都应离开端点、向中间靠。
    let left = at(after.as_slice(), 95, 45, w);
    let right = at(after.as_slice(), 105, 45, w);
    let left_before = at(before.as_slice(), 95, 45, w);
    let right_before = at(before.as_slice(), 105, 45, w);
    let far = at(after.as_slice(), 15, 15, w);
    let far_before = at(before.as_slice(), 15, 15, w);
    // 圆角外、节点框内：coverage 必须把它丢掉，不能把底图涂成模糊色。
    let corner = at(after.as_slice(), 52, 22, w);
    let corner_before = at(before.as_slice(), 52, 22, w);
    eprintln!("left {left:?}/{left_before:?} right {right:?}/{right_before:?} far {far:?}/{far_before:?} corner {corner:?}/{corner_before:?}");

    assert!(left[0] > 40 && left[0] < 220, "the white square did not blur: {left:?}");
    assert!(right[0] > 40 && right[0] < 220, "the black square did not blur: {right:?}");
    assert!(left[0].abs_diff(left_before[0]) > 40, "left square unchanged: {left:?} vs {left_before:?}");
    assert!(right[0].abs_diff(right_before[0]) > 40, "right square unchanged: {right:?} vs {right_before:?}");
    assert_eq!(far, far_before, "the material painted outside its node");
    assert_eq!(corner, corner_before, "the material painted outside the rounded corner");
}

