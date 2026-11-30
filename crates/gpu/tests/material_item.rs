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
    scene.items.push(Item::Material(MaterialNode { mat, size, clip: figcraft_gpu::Clip::NONE, program, user, expand: 0.0 }));
    program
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
