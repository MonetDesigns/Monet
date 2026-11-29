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

/// A pane's frost is a blur of the backdrop. `frost 300` is sigma 150 device pixels — past the
/// scan's limit, where the GPU used to drop the frost entirely and show the sharp backdrop through
/// the glass. The chain must keep it: sample either side of the seam, away from the lens band, and
/// require both to have mixed. Drawn at 1:1, the one scale the glass shader's local box is exact at.
#[test]
fn a_frosted_pane_keeps_its_frost_past_the_scan_limit() {
    use figcraft_color::{Color, Paint};
    use figcraft_doc::{Document, Effect, EffectKind, Glass, NodeKind};

    let mut doc = Document::default();
    let page = doc.pages[0];
    if let Ok(n) = doc.get_mut(page) {
        n.fills.clear();
    }
    let seam = 240.0;
    let red = doc.create(page, NodeKind::Rectangle, "Red", 0.0, 0.0, seam, 320.0).expect("red");
    if let Ok(n) = doc.get_mut(red) {
        n.fills = vec![Paint::solid(Color::new(0.9, 0.2, 0.15, 1.0))];
    }
    let blue = doc.create(page, NodeKind::Rectangle, "Blue", seam, 0.0, 480.0 - seam, 320.0).expect("blue");
    if let Ok(n) = doc.get_mut(blue) {
        n.fills = vec![Paint::solid(Color::new(0.15, 0.3, 0.9, 1.0))];
    }
    let pane = doc.create(page, NodeKind::Rectangle, "Pane", 60.0, 60.0, 360.0, 200.0).expect("pane");
    if let Ok(n) = doc.get_mut(pane) {
        n.corners.radii = [24.0; 4];
        n.fills = vec![Paint::solid(Color::new(1.0, 1.0, 1.0, 0.1))];
        n.effects = vec![Effect { kind: EffectKind::Glass(Glass { frost: 300.0, ..Default::default() }), visible: true }];
    }

    let scale = 1.0;
    let viewport = Viewport { origin: (0.0, 0.0), scale, width: 480, height: 320 };
    let scene = doc_scene::build(&doc, page, &viewport);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
    assert_eq!(scene.glass_count(), 1);
    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let gpu = renderer.render(&scene).expect("frosted pane");
    let cpu = figcraft_render::render_view(
        &doc,
        page,
        &figcraft_render::View { origin: viewport.origin, scale, width: viewport.width, height: viewport.height },
        &figcraft_render::Options { background: None, ..Default::default() },
    )
    .expect("cpu");

    let seam_px = seam as usize;
    let y = 160;
    let at = |pixels: &[u8], x: usize| -> [u8; 4] {
        let i = (y * viewport.width as usize + x) * 4;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    };
    for (name, pixels) in [("CPU", cpu.data()), ("GPU", gpu.as_slice())] {
        let left = at(pixels, seam_px - 8);
        let right = at(pixels, seam_px + 8);
        eprintln!("{name} seam-8 {left:?} seam+8 {right:?}");
        assert!(left[2] > 90, "{name} kept a sharp red side under the pane: {left:?}");
        assert!(right[0] > 90, "{name} kept a sharp blue side under the pane: {right:?}");
    }
}
