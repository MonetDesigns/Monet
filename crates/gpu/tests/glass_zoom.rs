use figcraft_gpu::{doc_scene, render::Renderer, Viewport};
use std::path::Path;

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
    let cpu = figcraft_render::render_view(
        doc,
        page,
        &figcraft_render::View { origin, scale, width: viewport.width, height: viewport.height },
        &figcraft_render::Options { background: None, ..Default::default() },
    )
    .expect("cpu");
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

/// A pane's box is in **device** pixels everywhere in `glass.wgsl` (`frag - (origin + half)` with
/// `origin`, `radius` and `bevel` already scaled). `size` used to stay in document units, so at 4×
/// the shader measured a quarter-sized box, put the lens at the node's corner and left the rest of
/// the pane sharp — the frost "disappeared" exactly when the GPU frame arrived at high zoom.
#[test]
fn a_small_pane_keeps_its_glass_box_at_4x() {
    use figcraft_color::{Color, Paint};
    use figcraft_doc::{Document, Effect, EffectKind, Glass, NodeKind};

    let mut doc = Document::default();
    let page = doc.pages[0];
    if let Ok(n) = doc.get_mut(page) {
        n.fills.clear();
    }
    let red = doc.create(page, NodeKind::Rectangle, "Red", 0.0, 0.0, 240.0, 320.0).expect("red");
    if let Ok(n) = doc.get_mut(red) {
        n.fills = vec![Paint::solid(Color::new(0.9, 0.2, 0.15, 1.0))];
    }
    let blue = doc.create(page, NodeKind::Rectangle, "Blue", 240.0, 0.0, 240.0, 320.0).expect("blue");
    if let Ok(n) = doc.get_mut(blue) {
        n.fills = vec![Paint::solid(Color::new(0.15, 0.3, 0.9, 1.0))];
    }
    let pane = doc.create(page, NodeKind::Rectangle, "Pane", 60.0, 60.0, 360.0, 200.0).expect("pane");
    if let Ok(n) = doc.get_mut(pane) {
        n.corners.radii = [24.0; 4];
        n.fills = vec![Paint::solid(Color::new(1.0, 1.0, 1.0, 0.1))];
        n.effects = vec![Effect { kind: EffectKind::Glass(Glass { frost: 60.0, ..Default::default() }), visible: true }];
    }

    let scale = 4.0;
    let viewport = Viewport { origin: (0.0, 0.0), scale, width: 1920, height: 1280 };
    let scene = doc_scene::build(&doc, page, &viewport);
    assert!(scene.is_supported(), "{:?}", scene.unsupported_features());
    assert_eq!(scene.glass_count(), 1);
    let Some(mut renderer) = Renderer::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let gpu = renderer.render(&scene).expect("pane at 4x");
    let cpu = figcraft_render::render_view(
        &doc,
        page,
        &figcraft_render::View { origin: viewport.origin, scale, width: viewport.width, height: viewport.height },
        &figcraft_render::Options { background: None, ..Default::default() },
    )
    .expect("cpu");
    let tolerance = figcraft_gpu::diff::Tolerance { per_channel: 3, max_bad_ratio: 0.18 };
    let report = figcraft_gpu::diff::compare(cpu.data(), &gpu, tolerance).expect("size");
    eprintln!("GLASS 4x small pane: {}", report.summary());
    assert!(report.passes(tolerance), "4× pane differs: {}", report.summary());
    // The shader's lens maths is an approximation of the CPU's glass pixmap, so the band and the
    // frost tail never match exactly at 4×. What this test guards is the box's units: with `size`
    // in document units the shader measured a quarter-sized pane and the far edge blew up
    // (max 196, 20.3% of pixels over tolerance). Measured at the fixed size: max 80, mean 3.94,
    // 15.7%. The budget sits between the two, so a regression to document units fails here.
    assert!(report.max_delta <= 96, "4× pane worst pixel regressed: max {}", report.max_delta);
    assert!(report.mean_delta <= 4.5, "4× pane mean regressed: {:.2}", report.mean_delta);

    let at = |pixels: &[u8], x: usize, y: usize| -> [u8; 4] {
        let i = (y * viewport.width as usize + x) * 4;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    };
    // Same document with the pane's glass removed: the pane's box must change the pixels under it
    // and must not touch the pixels outside it. A quarter-sized box leaves the far half untouched.
    let mut plain = doc.clone();
    if let Ok(n) = plain.get_mut(pane) {
        n.effects.clear();
    }
    let plain_scene = doc_scene::build(&plain, page, &viewport);
    assert!(plain_scene.is_supported(), "{:?}", plain_scene.unsupported_features());
    let without = renderer.render(&plain_scene).expect("pane at 4x without glass");

    let inside = (1200usize, 720usize); // doc (300, 180): inside the pane, lower right
    let outside = (100usize, 700usize); // doc (25, 175): left of the pane, over the red box
    let (gi, wi) = (at(gpu.as_slice(), inside.0, inside.1), at(without.as_slice(), inside.0, inside.1));
    let (go, wo) = (at(gpu.as_slice(), outside.0, outside.1), at(without.as_slice(), outside.0, outside.1));
    eprintln!("GPU inside {gi:?} vs no-glass {wi:?}; outside {go:?} vs no-glass {wo:?}");

    // The bug is a box measured in the wrong units: with `size` in document units the shader's
    // pane ends at doc 360 (device 600), so its right lens band sits at x≈600 instead of 1680.
    // The band along the pane's right edge is where the glass visibly bends the backdrop.
    let mut band_max = 0u8;
    for y in 300..1100 {
        for x in 1640..1700 {
            let (a, b) = (at(gpu.as_slice(), x, y), at(without.as_slice(), x, y));
            band_max = band_max.max(a.iter().zip(b).map(|(p, q)| p.abs_diff(q)).max().unwrap_or(0));
        }
    }
    let outside_max = go.iter().zip(wo).map(|(a, b)| a.abs_diff(b)).max().unwrap_or(0);
    eprintln!("GPU right-edge band max {band_max}, far outside max {outside_max}");
    assert!(band_max >= 6, "the pane's right lens band is not where the box is: max {band_max}");
    assert!(outside_max <= 2, "the pane bled outside its box at 4×: {go:?} vs {wo:?}");
}
