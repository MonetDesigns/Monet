use std::path::Path;

use figcraft_gpu::{Viewport, doc_scene, render::Renderer};

#[test]
fn a_real_glass_card_renders_on_the_gpu() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let bytes = std::fs::read(root.join("examples/glass-and-vectors.figcraft")).expect("read");
    let mut loaded = figcraft_format::load_bytes_with_versions(&bytes).expect("decode");
    let doc = &mut loaded.doc;
    let page = doc.pages[0];
    let viewport = Viewport {
        origin: (0.0, 0.0),
        scale: 0.5,
        width: 1040,
        height: 380,
    };
    let scene = doc_scene::build(doc, page, &viewport);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
    assert_eq!(scene.glass_count(), 1);
    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let image = renderer.render(&scene).expect("glass render");
    assert_eq!(image.len(), (scene.width * scene.height * 4) as usize);
    let cpu = figcraft_render::render_view(
        doc,
        page,
        &figcraft_render::View { origin: viewport.origin, scale: viewport.scale, width: viewport.width, height: viewport.height },
        &figcraft_render::Options { background: None, ..Default::default() },
    )
    .expect("cpu");
    let tolerance = figcraft_gpu::diff::Tolerance { per_channel: 24, max_bad_ratio: 0.15 };
    let report = figcraft_gpu::diff::compare(cpu.data(), &image, tolerance).expect("same size");
    assert!(report.passes(tolerance), "the real glass card differs: {}", report.summary());
}
