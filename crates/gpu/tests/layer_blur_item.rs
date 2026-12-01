//! A material whose shader reads the node's **own content** (the Isolated channel). The host draws
//! the content into an offscreen layer, builds its mip chain, and binds it at `contentMips`; the
//! material samples that layer instead of the frame underneath.

use figcraft_color::{Color, Paint as DocPaint};
use figcraft_gpu::scene::{GroupNode, Rgba};
use figcraft_gpu::{render::Renderer, Clip, Item, MaterialNode, Paint, Scene, ShapeKind, ShapeNode, Viewport};

fn view() -> Viewport {
    Viewport { origin: (0.0, 0.0), scale: 1.0, width: 200, height: 100 }
}

fn at(pixels: &[u8], x: usize, y: usize, width: usize) -> [u8; 4] {
    let i = (y * width + x) * 4;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

fn backdrop() -> Scene {
    let mut doc = figcraft_doc::Document::default();
    let page = doc.pages[0];
    if let Ok(n) = doc.get_mut(page) {
        n.fills.clear();
    }
    let red = doc.create(page, figcraft_doc::NodeKind::Rectangle, "Red", 0.0, 0.0, 200.0, 100.0).expect("red");
    if let Ok(n) = doc.get_mut(red) {
        n.fills = vec![DocPaint::solid(Color::new(1.0, 0.0, 0.0, 1.0))];
    }
    figcraft_gpu::doc_scene::build(&doc, page, &view())
}

fn blue_child() -> Item {
    Item::Shape(ShapeNode {
        mat: [1.0, 0.0, 0.0, 1.0, 80.0, 30.0],
        size: [40.0, 40.0],
        shape: ShapeKind::RoundedRect { radii: [0.0; 4] },
        paint: Paint::Solid(Rgba::new(0.0, 0.0, 1.0, 1.0)),
        clip: Clip::NONE,
        opacity: 1.0,
    })
}

fn isolated(scene: &mut Scene, blur: f32) {
    let source = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/wgsl/layer_blur_item.wgsl")).expect("layer_blur_item.wgsl ships");
    let program = scene.material("test/layer_blur_item.wgsl", source);
    let mut user = [0.0f32; 16];
    user[0] = blur;
    scene.push_material_content(
        MaterialNode {
            mat: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            size: [200.0, 100.0],
            clip: Clip::NONE,
            program,
            user,
            expand: 0.0,
            corners: [0.0; 4],
        },
        GroupNode { items: vec![blue_child()], opacity: 1.0, blend: figcraft_color::BlendMode::Normal, bounds: [0.0, 0.0, 0.0, 0.0] },
    );
}

fn render(scene: &mut Scene) -> Vec<u8> {
    let mut renderer = Renderer::new().expect("a GPU");
    renderer.render(scene).expect("a frame").as_slice().to_vec()
}

#[test]
fn an_isolated_content_material_samples_its_own_layer() {
    let mut scene = backdrop();
    isolated(&mut scene, 0.0);
    let frame = render(&mut scene);
    let centre = at(&frame, 100, 50, 200);
    assert!(centre[2] > 200 && centre[0] < 40, "the material must read the blue child in its content layer, not the red backdrop: {centre:?}");
}

#[test]
fn a_document_layer_blur_paints_its_children_through_the_isolated_layer() {
    use figcraft_doc::{Document, Effect, EffectKind, NodeKind};

    let mut doc = Document::default();
    let page = doc.pages[0];
    if let Ok(n) = doc.get_mut(page) {
        n.fills.clear();
    }
    let red = doc.create(page, NodeKind::Rectangle, "Red", 0.0, 0.0, 200.0, 100.0).expect("red");
    if let Ok(n) = doc.get_mut(red) {
        n.fills = vec![DocPaint::solid(Color::new(1.0, 0.0, 0.0, 1.0))];
    }
    let frame = doc.create(page, NodeKind::Frame, "Blurred", 40.0, 20.0, 120.0, 60.0).expect("frame");
    let child = doc.create(frame, NodeKind::Rectangle, "Child", 30.0, 10.0, 60.0, 40.0).expect("child");
    if let Ok(n) = doc.get_mut(child) {
        n.fills = vec![DocPaint::solid(Color::new(0.0, 0.0, 1.0, 1.0))];
    }
    if let Ok(n) = doc.get_mut(frame) {
        n.effects = vec![Effect { kind: EffectKind::LayerBlur(figcraft_doc::Blur::uniform(20.0)), visible: true }];
    }

    let mut scene = figcraft_gpu::doc_scene::build(&doc, page, &view());
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
    let content = scene
        .items
        .iter()
        .find_map(|item| match item {
            figcraft_gpu::Item::MaterialContent { content, .. } => Some(content),
            _ => None,
        })
        .expect("the document layer blur is an isolated material");
    assert!(content.items.iter().any(|item| matches!(item, figcraft_gpu::Item::Shape(_))), "the child is in the content layer");

    let frame = render(&mut scene);
    let centre = at(&frame, 100, 50, 200);
    eprintln!("document layer blur centre {centre:?}");
    assert!(centre[2] > 150 && centre[0] < 80, "the blurred child is in the frame, not the red backdrop: {centre:?}");
}

#[test]
fn the_content_blur_softens_the_child_edge() {
    let mut sharp = backdrop();
    isolated(&mut sharp, 0.0);
    let sharp_edge = at(&render(&mut sharp), 80, 50, 200);

    let mut soft = backdrop();
    isolated(&mut soft, 20.0);
    let soft_edge = at(&render(&mut soft), 80, 50, 200);

    eprintln!("edge sharp {sharp_edge:?} soft {soft_edge:?}");
    assert!(sharp_edge[2] > 200, "without blur the edge is the blue child: {sharp_edge:?}");
    assert!(soft_edge[0] > 20 && soft_edge[2] < 240, "with blur the edge mixes the red backdrop into the child: {soft_edge:?}");
}
