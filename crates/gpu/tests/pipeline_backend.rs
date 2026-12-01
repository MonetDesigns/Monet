//! The GPU backend adapter must return exactly the pixels the raw `Renderer` produces for the same
//! scene, and it must never silently approximate an unsupported frame.

#![cfg(feature = "wgpu")]

use std::sync::Arc;

use figcraft_color::{BlendMode, Color, Paint};
use figcraft_doc::{Blur, Document, Effect, EffectKind, NodeId, NodeKind, Shadow};
use figcraft_gpu::pipeline_backend::GpuBackend;
use figcraft_gpu::scene::Viewport;
use figcraft_pipeline::{RenderBackend, RenderError, RenderRequest, TileConfig, TilePolicy, ViewSpec};

fn doc() -> Arc<Document> {
    let mut doc = Document::new("gpu-backend");
    let page = doc.pages[0];
    doc.create(page, NodeKind::Rectangle, "Rect", 10.0, 20.0, 100.0, 50.0).unwrap();
    Arc::new(doc)
}

#[test]
fn adapter_matches_the_raw_renderer_and_reports_stats() {
    let doc = doc();
    let page = doc.pages[0];
    let request = RenderRequest::canvas(doc.clone(), page, ViewSpec::new((0.0, 0.0), 2.0, 240, 160));
    let Some(mut backend) = GpuBackend::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let out = backend.render(&request).expect("the page is expressible");
    assert_eq!((out.image.width, out.image.height), (240, 160));
    assert_eq!(out.stats.tiles_total, 1);
    assert_eq!(out.stats.tiles_drawn, 1);
    assert_eq!(out.stats.submits, 1);

    let viewport = Viewport { origin: (0.0, 0.0), scale: 2.0, width: 240, height: 160 };
    let scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport);
    let mut renderer = figcraft_gpu::render::Renderer::new().expect("the same adapter is available");
    let raw = renderer.render(&scene).expect("the raw renderer draws the page");
    assert_eq!(out.image.data, raw, "the adapter must not change a pixel");
}

#[test]
fn the_canvas_shared_backend_matches_the_owned_backend() {
    let doc = doc();
    let page = doc.pages[0];
    let request = RenderRequest::canvas(doc.clone(), page, ViewSpec::new((0.0, 0.0), 2.0, 240, 160));
    let Some(mut backend) = GpuBackend::shared() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let out = backend.render(&request).expect("the shared canvas backend draws the page");
    let viewport = Viewport { origin: (0.0, 0.0), scale: 2.0, width: 240, height: 160 };
    let scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport);
    let mut renderer = figcraft_gpu::render::Renderer::new().expect("the same adapter is available");
    let raw = renderer.render(&scene).expect("the raw renderer draws the page");
    assert_eq!(out.image.data, raw, "sharing the process renderer must not change a pixel");
}

#[test]
fn a_tiled_request_returns_the_same_image_and_each_tile() {
    let doc = doc();
    let page = doc.pages[0];
    let mut whole_request = RenderRequest::canvas(doc.clone(), page, ViewSpec::new((0.0, 0.0), 2.0, 240, 160));
    let Some(mut backend) = GpuBackend::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let whole = backend.render(&whole_request).expect("whole frame");

    whole_request.tiles = TilePolicy::Tiled(TileConfig { side: 64, bleed: 8, max_tiles: 64 });
    let tiled = backend.render(&whole_request).expect("tiled frame");
    assert_eq!(tiled.image, whole.image, "tiling must not change the assembled pixels");
    assert_eq!(tiled.stats.tiles_total, 12, "240×160 at 64 pixels is 4×3 tiles");
    assert_eq!(tiled.stats.tiles_drawn, 12);
    assert_eq!(tiled.stats.submits, 1, "R3b: every tile is a frame of one submission, not its own");
    assert_eq!(tiled.tiles.len(), 12);
    assert_eq!(tiled.tiles[0].key.x, 0);
    assert_eq!(tiled.tiles[0].key.y, 0);
    assert_eq!(tiled.tiles[0].image.width, 64);
}

#[test]
fn selection_scope_is_refused_explicitly() {
    let doc = doc();
    let page = doc.pages[0];
    let node = doc.node(page).expect("the page exists").children[0];
    let mut request = RenderRequest::canvas(doc.clone(), page, ViewSpec::new((0.0, 0.0), 2.0, 240, 160));
    request.scope = figcraft_pipeline::RenderScope::Selection(vec![node]);
    let Some(mut backend) = GpuBackend::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let error = backend.render(&request).expect_err("multi-node selection is not implemented");
    assert!(matches!(error, RenderError::Unsupported(_)));
}

/// A drop shadow and a layer blur build their caster's silhouette themselves, so a tile that keeps
/// them must draw them exactly as the whole frame does — they were refused as "tile-unsafe" only
/// because R3's first cut did not know the difference between an effect that reads the frame and one
/// that does not.
fn doc_with_baked_effects() -> (Arc<Document>, NodeId) {
    let mut doc = Document::new("effects");
    let page = doc.pages[0];
    let card = doc.create(page, NodeKind::Rectangle, "Card", 10.0, 10.0, 60.0, 40.0).expect("card");
    if let Ok(node) = doc.get_mut(card) {
        node.corners.radii = [8.0; 4];
        node.fills = vec![Paint::solid(Color::new(0.9, 0.3, 0.2, 1.0))];
        node.effects = vec![Effect {
            kind: EffectKind::DropShadow(Shadow {
                color: Color::new(0.0, 0.0, 0.0, 0.45),
                offset: (4.0, 6.0),
                radius: 12.0,
                spread: 0.0,
                blend: BlendMode::Normal,
                show_behind: false,
            }),
            visible: true,
        }];
    }
    let blurred = doc.create(page, NodeKind::Rectangle, "Blurred", 70.0, 26.0, 40.0, 40.0).expect("blurred");
    if let Ok(node) = doc.get_mut(blurred) {
        node.corners.radii = [10.0; 4];
        node.fills = vec![Paint::solid(Color::new(0.2, 0.4, 0.9, 1.0))];
        node.effects = vec![Effect { kind: EffectKind::LayerBlur(Blur::uniform(20.0)), visible: true }];
    }
    let plain = doc.create(page, NodeKind::Rectangle, "Plain", 30.0, 62.0, 44.0, 30.0).expect("plain");
    if let Ok(node) = doc.get_mut(plain) {
        node.fills = vec![Paint::solid(Color::new(0.15, 0.15, 0.15, 1.0))];
    }
    (Arc::new(doc), page)
}

/// Where two frames differ, for a failure message that can be acted on.
fn diff_summary(a: &figcraft_pipeline::ImageData, b: &figcraft_pipeline::ImageData) -> String {
    let mut worst = 0i32;
    let mut over = 0usize;
    let mut first = None;
    for (index, (pa, pb)) in a.data.chunks_exact(4).zip(b.data.chunks_exact(4)).enumerate() {
        let delta = (0..4).map(|c| (i32::from(pa[c]) - i32::from(pb[c])).abs()).max().unwrap_or(0);
        if delta > 2 {
            over += 1;
            if first.is_none() {
                first = Some((index % a.width as usize, index / a.width as usize));
            }
        }
        worst = worst.max(delta);
    }
    format!("worst={worst} over2={over} first={first:?} of {}×{}", a.width, a.height)
}

/// The 4×4 blocks with the largest differences, for a failure message that points somewhere.
fn block_summary(a: &figcraft_pipeline::ImageData, b: &figcraft_pipeline::ImageData) -> String {
    let (bw, bh) = (16u32, 12u32);
    let mut blocks = vec![0i32; (bw * bh) as usize];
    for y in 0..a.height {
        for x in 0..a.width {
            let i = ((y * a.width + x) * 4) as usize;
            let delta = (0..4).map(|c| (i32::from(a.data[i + c]) - i32::from(b.data[i + c])).abs()).max().unwrap_or(0);
            let block = ((y * bh / a.height) * bw + (x * bw / a.width)) as usize;
            blocks[block] = blocks[block].max(delta);
        }
    }
    let mut out = String::new();
    for row in 0..bh {
        for col in 0..bw {
            let v = blocks[(row * bw + col) as usize];
            out.push_str(&format!("{v:3}"));
        }
        out.push('\n');
    }
    out
}

#[test]
fn a_tile_builds_a_shadow_past_its_own_edge_and_stops_at_the_frame() {
    // A shadow wider than the tile it lands in: the tile has to build the caster's silhouette from
    // outside its own rectangle, so the support must run past the tile edge — and stop at the frame,
    // where the whole-frame render stops, or the tile would draw a stronger shadow than the frame.
    let mut doc = Document::new("big-shadow");
    let page = doc.pages[0];
    let card = doc.create(page, NodeKind::Rectangle, "Card", 20.0, 20.0, 100.0, 60.0).expect("card");
    if let Ok(node) = doc.get_mut(card) {
        node.fills = vec![Paint::solid(Color::new(0.9, 0.3, 0.2, 1.0))];
        node.effects = vec![Effect {
            kind: EffectKind::DropShadow(Shadow {
                color: Color::new(0.0, 0.0, 0.0, 0.45),
                offset: (0.0, 0.0),
                radius: 60.0,
                spread: 0.0,
                blend: BlendMode::Normal,
                show_behind: false,
            }),
            visible: true,
        }];
    }
    let viewport = Viewport { origin: (0.0, 0.0), scale: 2.0, width: 240, height: 160 };
    let mut renderer = figcraft_gpu::render::Renderer::new().expect("adapter");
    let scene = figcraft_gpu::doc_scene::build(&doc, page, &viewport);
    let whole = renderer.render(&scene).expect("whole frame");
    // A tile in the frame's interior: 121 pixels of shadow support on every side, far more than the
    // tile is wide, and the frame's edges are still 30+ pixels away.
    let (tx, ty, tw, th) = (60u32, 40u32, 80, 64);
    let tile = scene.cropped(tx, ty, tw, th);
    assert_eq!(tile.tile_window, [tx as i32, ty as i32]);
    assert_eq!(tile.frame, [240, 160]);
    let pixels = renderer.render(&tile).expect("tile");
    let mut worst = 0i32;
    let mut at = (0u32, 0u32);
    for row in 0..th {
        for col in 0..tw {
            let inside = (((row + ty) * 240 + col + tx) * 4) as usize;
            let outside = ((row * tw + col) * 4) as usize;
            let delta = (0..4).map(|c| (i32::from(whole[inside + c]) - i32::from(pixels[outside + c])).abs()).max().unwrap_or(0);
            if delta > worst {
                worst = delta;
                at = (col + tx, row + ty);
            }
        }
    }
    assert_eq!(worst, 0, "a tile's shadow must match the frame's: worst={worst} at {at:?}");
}

#[test]
fn a_tiled_frame_with_baked_effects_matches_the_whole_frame() {
    let (doc, page) = doc_with_baked_effects();
    let mut request = RenderRequest::canvas(doc.clone(), page, ViewSpec::new((0.0, 0.0), 2.0, 240, 160));
    let Some(mut backend) = GpuBackend::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let whole = backend.render(&request).expect("whole frame");
    request.tiles = TilePolicy::Tiled(TileConfig { side: 64, bleed: 32, max_tiles: 64 });
    let tiled = backend.render(&request).expect("a shadow and a layer blur may tile");
    assert_eq!(tiled.image, whole.image, "tiling may not change a baked effect's pixels: {}", diff_summary(&whole.image, &tiled.image));
    assert_eq!(tiled.stats.submits, 1);
}

#[test]
fn a_real_document_tiles_at_one_four_sixteen_and_256_x() {
    let mut doc = Document::new("tile-scan");
    let page = doc.pages[0];
    for i in 0..24 {
        let node = doc.create(page, NodeKind::Rectangle, &format!("Shape {i}"), 20.0 + (i % 6) as f64 * 150.0, 20.0 + (i / 6) as f64 * 150.0, 120.0, 90.0).expect("shape");
        if let Ok(node) = doc.get_mut(node) {
            node.fills = vec![Paint::solid(Color::new((i % 5) as f32 / 5.0, 0.4, 0.7, 1.0))];
        }
    }
    let doc = Arc::new(doc);
    let center = (500.0, 300.0);
    let Some(mut backend) = GpuBackend::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    // 1x/4x/16x scan a normal viewport at increasing tiling pressure. 256x scans an 8×8 page-pixel
    // window at 256 device pixels per unit (2048²), i.e. 16×16 128-px tiles.
    for (scale, width, height) in [(1.0, 320u32, 240u32), (4.0, 320, 240), (16.0, 320, 240), (256.0, 2048, 2048)] {
        let origin = (center.0 - f64::from(width) * 0.5 / scale, center.1 - f64::from(height) * 0.5 / scale);
        let mut request = RenderRequest::canvas(doc.clone(), page, ViewSpec::new(origin, scale, width, height));
        let whole = backend.render(&request).expect("whole frame");
        request.tiles = TilePolicy::Tiled(TileConfig { side: 128, bleed: 32, max_tiles: 256 });
        let tiled = backend.render(&request).expect("tiled frame");
        assert_eq!(tiled.image, whole.image, "a real document may not seam at {scale}x: {}", diff_summary(&whole.image, &tiled.image));
        assert_eq!(tiled.stats.submits, 1);
        if scale == 256.0 {
            assert_eq!((tiled.stats.tiles_total, tiled.tiles.len()), (256, 256));
        }
    }
}

#[test]
fn a_pan_reuses_cached_full_tiles() {
    let mut doc = Document::new("tile-cache-pan");
    let page = doc.pages[0];
    let node = doc.create(page, NodeKind::Rectangle, "Band", 400.0, 100.0, 300.0, 200.0).expect("band");
    if let Ok(node) = doc.get_mut(node) {
        node.fills = vec![Paint::solid(Color::new(0.2, 0.5, 0.8, 1.0))];
    }
    let doc = Arc::new(doc);
    let Some(mut backend) = GpuBackend::shared() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let mut request = RenderRequest::canvas(doc, page, ViewSpec::new((0.0, 0.0), 1.0, 1024, 512));
    request.tiles = TilePolicy::Tiled(TileConfig { side: 512, bleed: 32, max_tiles: 16 });
    let first = backend.render(&request).expect("first frame");
    assert_eq!((first.stats.tiles_total, first.stats.tiles_cached, first.stats.tiles_drawn), (2, 0, 2));
    // Pan one whole document tile. The left tile is the same document tile as the first frame's
    // right tile, so it must be served from the cache and land at target x=0.
    request.view = ViewSpec::new((512.0, 0.0), 1.0, 1024, 512);
    let second = backend.render(&request).expect("panned frame");
    assert_eq!((second.stats.tiles_total, second.stats.tiles_cached, second.stats.tiles_drawn), (2, 1, 1));
    assert_eq!(second.stats.submits, 1);
    for row in 0..512usize {
        let dst = row * 1024 * 4;
        assert_eq!(&second.image.data[dst..dst + 512 * 4], &first.image.data[dst + 512 * 4..dst + 1024 * 4], "row {row}");
    }
}

#[test]
fn text_glyphs_survive_four_x_tiling() {
    let Some(family) = ["Inter", "Segoe UI", "Arial"].into_iter().find(|f| figcraft_text::find_face(f, "Regular").is_some()) else {
        eprintln!("SKIP: no text font is installed here");
        return;
    };
    let mut doc = Document::new("text-tiles");
    let page = doc.pages[0];
    let mut data = figcraft_doc::TextData::new("Hi Monet");
    data.style.font_size = 40.0;
    data.style.font_family = family.into();
    let text = doc.create(page, NodeKind::Text(data), "Hello", 12.0, 20.0, 300.0, 60.0).expect("text");
    if let Ok(node) = doc.get_mut(text) {
        node.fills = vec![Paint::solid(Color::new(0.05, 0.05, 0.05, 1.0))];
    }
    let doc = Arc::new(doc);
    let Some(mut backend) = GpuBackend::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let mut request = RenderRequest::canvas(doc, page, ViewSpec::new((0.0, 0.0), 4.0, 480, 320));
    let whole = backend.render(&request).expect("whole text frame");
    request.tiles = TilePolicy::Tiled(TileConfig { side: 128, bleed: 32, max_tiles: 64 });
    let tiled = backend.render(&request).expect("tiled text frame");
    assert_eq!(tiled.image, whole.image, "4x glyph edges may not seam between tiles: {}", diff_summary(&whole.image, &tiled.image));
    assert_eq!(tiled.stats.submits, 1);
}

#[test]
fn a_real_document_tiles_to_the_same_pixels() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/glass-and-vectors.figcraft");
    let bytes = std::fs::read(&path).expect("the glass example is in the tree");
    let loaded = figcraft_format::load_bytes_with_versions(&bytes).expect("decode the example");
    let doc = Arc::new(loaded.doc);
    let page = doc.pages.first().copied().expect("the example has a page");
    let bounds = doc.page_content_bounds(page).expect("the page has content");
    let center = ((bounds.x0 + bounds.x1) * 0.5, (bounds.y0 + bounds.y1) * 0.5);
    let view = ViewSpec::new((center.0 - 160.0, center.1 - 120.0), 1.0, 320, 240);
    let mut request = RenderRequest::canvas(doc.clone(), page, view);
    let Some(mut backend) = GpuBackend::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let whole = backend.render(&request).expect("whole frame");
    request.tiles = TilePolicy::Tiled(TileConfig { side: 128, bleed: 32, max_tiles: 64 });
    let tiled = backend.render(&request).expect("the glass document tiles at 100%");
    if std::env::var_os("MONET_TILE_DEBUG").is_some() {
        eprintln!("WHOLE {:?}", &whole.image.data[0..32]);
        eprintln!("TILED {:?}", &tiled.image.data[0..32]);
    }
    assert_eq!(
        tiled.image,
        whole.image,
        "a real document may not seam at tile edges: {} / {}",
        diff_summary(&whole.image, &tiled.image),
        block_summary(&whole.image, &tiled.image)
    );
    assert_eq!(tiled.stats.submits, 1);
}

#[test]
fn a_backdrop_blur_wider_than_the_bleed_is_refused_with_the_number() {
    let mut doc = Document::new("wide-backdrop");
    let page = doc.pages[0];
    let pane = doc.create(page, NodeKind::Rectangle, "Pane", 20.0, 20.0, 60.0, 40.0).expect("pane");
    if let Ok(node) = doc.get_mut(pane) {
        node.fills = vec![Paint::solid(Color::new(1.0, 1.0, 1.0, 0.3))];
        node.effects = vec![Effect { kind: EffectKind::BackgroundBlur(Blur::uniform(60.0)), visible: true }];
    }
    let doc = Arc::new(doc);
    let mut request = RenderRequest::canvas(doc.clone(), page, ViewSpec::new((0.0, 0.0), 2.0, 240, 160));
    request.tiles = TilePolicy::Tiled(TileConfig { side: 64, bleed: 8, max_tiles: 64 });
    let Some(mut backend) = GpuBackend::new() else {
        eprintln!("SKIP: no adapter");
        return;
    };
    let error = backend.render(&request).expect_err("a 121-pixel read cannot fit an 8-pixel bleed");
    match error {
        RenderError::Unsupported(text) => {
            assert!(text.contains("backdrop reads 121 px"), "the message must carry the number: {text}");
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
}
