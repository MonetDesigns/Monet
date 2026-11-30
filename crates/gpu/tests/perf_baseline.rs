//! Fixed performance baseline for the pipeline rewrite. Run explicitly:
//!
//! `cargo test --release -p figcraft-gpu --features wgpu --test perf_baseline -- --ignored --nocapture`
//!
//! This is a gate, not a unit test: it prints `PERF` lines that `docs/pipeline-acceptance-20261129.md`
//! records. It never asserts on wall-clock, because CI machines vary; it asserts only that a case
//! builds/renders without panic and that unsupported data is printed.

#![cfg(feature = "wgpu")]

use std::path::Path;
use std::time::{Duration, Instant};

use figcraft_color::{Color, Paint};
use figcraft_doc::{Document, NodeId, NodeKind};
use figcraft_gpu::doc_scene;
use figcraft_gpu::pipeline_backend::GpuBackend;
use figcraft_gpu::render::Renderer;
use figcraft_pipeline::RenderBackend;
use figcraft_gpu::scene::{Scene, Viewport};
use figcraft_render::{Options, View, render_view};

const GLASS_W: u32 = 1867;
const GLASS_H: u32 = 1700;
const GLASS_SCALE: f64 = 256.0;
const GLASS_CENTER: (f64, f64) = (315.0, 165.0);

fn pct(mut values: Vec<Duration>, p: f64) -> f64 {
    values.sort();
    let idx = ((values.len() as f64 - 1.0) * p).round() as usize;
    values[idx].as_secs_f64() * 1000.0
}

fn origin_for_center(center: (f64, f64), scale: f64, width: u32, height: u32) -> (f64, f64) {
    (center.0 - f64::from(width) / (2.0 * scale), center.1 - f64::from(height) / (2.0 * scale))
}

fn load_example(name: &str) -> (Document, NodeId) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let path = root.join("examples").join(name);
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let loaded = figcraft_format::load_bytes_with_versions(&bytes).expect("decode example");
    let page = loaded.doc.pages.first().copied().expect("example has a page");
    (loaded.doc, page)
}

fn glass_view() -> View {
    View { origin: origin_for_center(GLASS_CENTER, GLASS_SCALE, GLASS_W, GLASS_H), scale: GLASS_SCALE, width: GLASS_W, height: GLASS_H }
}

fn measure_cpu(doc: &Document, page: NodeId, view: &View, runs: usize) -> Vec<Duration> {
    let opts = Options::default();
    let mut out = Vec::with_capacity(runs);
    for _ in 0..runs {
        let started = Instant::now();
        let pix = render_view(doc, page, view, &opts).expect("CPU render");
        std::hint::black_box(pix.data());
        out.push(started.elapsed());
    }
    out
}

fn measure_gpu(scene: &Scene, renderer: &mut Renderer, runs: usize) -> Vec<Duration> {
    let mut out = Vec::with_capacity(runs);
    for _ in 0..runs {
        let started = Instant::now();
        let pixels = renderer.render(scene).expect("GPU render");
        std::hint::black_box(&pixels);
        out.push(started.elapsed());
    }
    out
}

fn make_800_rects() -> (Document, NodeId) {
    let mut doc = Document::new("perf-800");
    let page = doc.pages[0];
    let colors = [
        Color::new(0.18, 0.42, 0.82, 1.0),
        Color::new(0.85, 0.35, 0.25, 1.0),
        Color::new(0.25, 0.65, 0.42, 1.0),
        Color::new(0.55, 0.35, 0.75, 1.0),
    ];
    let (gap, size, cols) = (7.0, 38.0, 40usize);
    for i in 0..800usize {
        let (row, col) = (i / cols, i % cols);
        let x = 20.0 + col as f64 * (size + gap);
        let y = 20.0 + row as f64 * (size + gap);
        let id = doc.create(page, NodeKind::Rectangle, "Rect", x, y, size, size).expect("create");
        if let Some(node) = doc.node_mut(id) {
            node.fills = vec![Paint::solid(colors[i % colors.len()])];
            node.corners.radii = [10.0; 4];
            node.opacity = 0.92;
        }
    }
    (doc, page)
}

#[test]
#[ignore = "performance baseline; run in release with --ignored --nocapture"]
fn performance_baseline() {
    // A. The real glass example at 25 600%.
    let (doc, page) = load_example("glass-and-vectors.figcraft");
    let view = glass_view();
    let build_started = Instant::now();
    let scene = doc_scene::build(&doc, page, &Viewport { origin: view.origin, scale: view.scale, width: view.width, height: view.height });
    let build = build_started.elapsed();
    println!(
        "PERF A build={:.1}ms scene={}x{} items={} supported={} unsupported={}",
        build.as_secs_f64() * 1000.0,
        scene.width,
        scene.height,
        scene.items.len(),
        scene.is_supported(),
        scene.unsupported_features().len()
    );
    let cpu = measure_cpu(&doc, page, &view, 3);
    println!("PERF A cpu p50={:.1}ms p90={:.1}ms", pct(cpu.clone(), 0.5), pct(cpu.clone(), 0.9));
    if let Some(mut renderer) = Renderer::new() {
        if scene.is_supported() {
            let gpu = measure_gpu(&scene, &mut renderer, 3);
            println!("PERF A gpu p50={:.1}ms p90={:.1}ms", pct(gpu.clone(), 0.5), pct(gpu.clone(), 0.9));
        } else {
            println!("PERF A gpu skipped=unsupported");
        }
    } else {
        println!("PERF A gpu skipped=no-adapter");
    }

    // B. 800 rounded rectangles: the best-case SDF saturation.
    let (doc, page) = make_800_rects();
    let view = View { origin: (0.0, 0.0), scale: 1.0, width: GLASS_W, height: GLASS_H };
    let build_started = Instant::now();
    let scene = doc_scene::build(&doc, page, &Viewport { origin: view.origin, scale: view.scale, width: view.width, height: view.height });
    let build = build_started.elapsed();
    println!("PERF B build={:.1}ms items={} supported={}", build.as_secs_f64() * 1000.0, scene.items.len(), scene.is_supported());
    let cpu = measure_cpu(&doc, page, &view, 5);
    println!("PERF B cpu p50={:.1}ms p90={:.1}ms", pct(cpu.clone(), 0.5), pct(cpu.clone(), 0.9));
    if let Some(mut renderer) = Renderer::new() {
        let _ = renderer.render(&scene).expect("warmup");
        let gpu = measure_gpu(&scene, &mut renderer, 8);
        println!("PERF B gpu p50={:.1}ms p90={:.1}ms", pct(gpu.clone(), 0.5), pct(gpu.clone(), 0.9));
    }

    // C. Five real documents at 100% and 25 600%: support histogram and scene-build cost.
    for name in ["glass-and-vectors", "ridgeline-app", "ridgeline-design-system", "ridgeline-onboarding", "ridgeline-studio-dashboard"] {
        let (doc, page) = load_example(&format!("{name}.figcraft"));
        let bounds = doc.page_content_bounds(page).unwrap_or(figcraft_geom::Rect { x0: 0.0, y0: 0.0, x1: 100.0, y1: 100.0 });
        let center = ((bounds.x0 + bounds.x1) * 0.5, (bounds.y0 + bounds.y1) * 0.5);
        for scale in [1.0, 256.0] {
            let view = View { origin: origin_for_center(center, scale, GLASS_W, GLASS_H), scale, width: GLASS_W, height: GLASS_H };
            let started = Instant::now();
            let scene = doc_scene::build(&doc, page, &Viewport { origin: view.origin, scale: view.scale, width: view.width, height: view.height });
            let build = started.elapsed();
            println!(
                "PERF C {name} scale={scale}x build={:.1}ms items={} supported={} unsupported={}",
                build.as_secs_f64() * 1000.0,
                scene.items.len(),
                scene.is_supported(),
                scene.unsupported_features().len()
            );
        }
    }

    // D. The tiled executor: one document build per frame, one submit per tile. The 800-rect
    // document has no effect that reads across a tile edge, so it exercises the tile path end to end
    // (the real documents still opt out through `has_tile_unsafe_effects`).
    let (doc, page) = make_800_rects();
    let doc = std::sync::Arc::new(doc);
    let whole_request =
        figcraft_pipeline::RenderRequest::canvas(doc.clone(), page, figcraft_pipeline::ViewSpec::new((0.0, 0.0), 1.0, GLASS_W, GLASS_H));
    if let Some(mut backend) = GpuBackend::new() {
        let _ = backend.render(&whole_request).expect("whole warmup");
        let mut whole_times = Vec::new();
        let mut whole_build = Duration::ZERO;
        for _ in 0..5 {
            let started = Instant::now();
            let out = backend.render(&whole_request).expect("whole frame");
            whole_times.push(started.elapsed());
            whole_build = out.stats.build;
        }
        println!(
            "PERF D whole gpu p50={:.1}ms p90={:.1}ms build={:.2}ms",
            pct(whole_times.clone(), 0.5),
            pct(whole_times.clone(), 0.9),
            whole_build.as_secs_f64() * 1000.0
        );

        let mut tiled_request = whole_request.clone();
        tiled_request.tiles =
            figcraft_pipeline::TilePolicy::Tiled(figcraft_pipeline::TileConfig { side: 512, bleed: 32, max_tiles: 4096 });
        let _ = backend.render(&tiled_request).expect("tiled warmup");
        let mut tiled_times = Vec::new();
        let mut stats = figcraft_pipeline::RenderStats::default();
        for _ in 0..5 {
            let started = Instant::now();
            let out = backend.render(&tiled_request).expect("tiled frame");
            tiled_times.push(started.elapsed());
            stats = out.stats;
        }
        let tiled = backend.render(&tiled_request).expect("tiled frame");
        let whole = backend.render(&whole_request).expect("whole frame");
        println!(
            "PERF D tiled side=512 bleed=32 tiles={} submits={} build={:.2}ms render={:.1}ms p50={:.1}ms p90={:.1}ms same={}",
            stats.tiles_total,
            stats.submits,
            stats.build.as_secs_f64() * 1000.0,
            stats.render.as_secs_f64() * 1000.0,
            pct(tiled_times.clone(), 0.5),
            pct(tiled_times.clone(), 0.9),
            tiled.image == whole.image
        );
    } else {
        println!("PERF D gpu skipped=no-adapter");
    }

    // E. A progressive ramp past the shader's scan (150 device px) at 1080p. This page used to be
    // refused by the renderer and drawn on the CPU; the chain now rides the halvings.
    {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let view = View { origin: (0.0, 0.0), scale: 1.0, width: 1920, height: 1080 };
        let hero = doc.create(page, NodeKind::Rectangle, "Hero", 240.0, 120.0, 1440.0, 840.0).expect("hero");
        if let Some(n) = doc.node_mut(hero) {
            n.corners.radii = [32.0; 4];
            n.fills = vec![Paint::solid(Color::new(0.86, 0.36, 0.16, 1.0))];
            n.effects = vec![figcraft_doc::Effect {
                kind: figcraft_doc::EffectKind::LayerBlur(figcraft_doc::Blur {
                    radius: 300.0,
                    blur_type: figcraft_doc::BlurType::Progressive,
                    start_radius: 0.0,
                    start: (0.0, 0.5),
                    end: (1.0, 0.5),
                }),
                visible: true,
            }];
        }
        let scene = doc_scene::build(&doc, page, &Viewport { origin: view.origin, scale: view.scale, width: view.width, height: view.height });
        println!(
            "PERF E deep-ramp scene={}x{} items={} supported={} unsupported={}",
            scene.width,
            scene.height,
            scene.items.len(),
            scene.is_supported(),
            scene.unsupported_features().len()
        );
        let cpu = measure_cpu(&doc, page, &view, 1);
        println!("PERF E cpu p50={:.1}ms", pct(cpu, 0.5));
        if let Some(mut renderer) = Renderer::new() {
            if scene.is_supported() {
                let _ = renderer.render(&scene).expect("warmup");
                let gpu = measure_gpu(&scene, &mut renderer, 4);
                println!("PERF E gpu p50={:.1}ms p90={:.1}ms", pct(gpu.clone(), 0.5), pct(gpu.clone(), 0.9));
            } else {
                println!("PERF E gpu skipped=unsupported");
            }
        } else {
            println!("PERF E gpu skipped=no-adapter");
        }
    }
}
