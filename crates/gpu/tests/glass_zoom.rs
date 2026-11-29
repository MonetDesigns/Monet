use std::path::Path;
use figcraft_gpu::{Viewport, doc_scene, render::Renderer};

#[test]
fn glass_at_25_600_percent_matches_the_cpu() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let bytes = std::fs::read(root.join("examples/glass-and-vectors.figcraft")).unwrap();
    let mut loaded = figcraft_format::load_bytes_with_versions(&bytes).unwrap();
    let doc = &mut loaded.doc;
    let page = doc.pages[0];
    let bounds = doc.page_content_bounds(page).unwrap();
    let center = ((bounds.x0 + bounds.x1) * 0.5, (bounds.y0 + bounds.y1) * 0.5);
    let scale = 256.0;
    let width = 1867.0;
    let height = 1700.0;
    let origin = (center.0 - width / scale / 2.0, center.1 - height / scale / 2.0);
    let viewport = Viewport { origin, scale, width: width as u32, height: height as u32 };
    let scene = doc_scene::build(doc, page, &viewport);
    eprintln!("GLASS 25 600% items={} supported={} unsupported={:?}", scene.items.len(), scene.is_supported(), scene.unsupported_features());
    let Some(mut renderer) = Renderer::new() else { return };
    let gpu = renderer.render(&scene).expect("gpu a25");
    let cpu = figcraft_render::render_view(doc, page, &figcraft_render::View { origin, scale, width: viewport.width, height: viewport.height }, &figcraft_render::Options { background: None, ..Default::default() }).expect("cpu");
    let tolerance = figcraft_gpu::diff::Tolerance { per_channel: 2, max_bad_ratio: 0.0 };
    let report = figcraft_gpu::diff::compare(cpu.data(), &gpu, tolerance).expect("size");
    assert!(report.passes(tolerance), "25 600% glass differs: {}", report.summary());
}
