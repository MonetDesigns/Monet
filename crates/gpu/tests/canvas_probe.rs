use std::path::Path;
use std::time::Instant;

use figcraft_gpu::doc_scene;
use figcraft_gpu::render::Renderer;
use figcraft_gpu::Viewport;

fn load(name: &str) -> (figcraft_doc::Document, figcraft_doc::NodeId) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let bytes = std::fs::read(root.join(format!("examples/{name}.figcraft"))).unwrap();
    let loaded = figcraft_format::load_bytes_with_versions(&bytes).unwrap();
    let page = loaded.doc.pages[0];
    (loaded.doc, page)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn strip(doc: &mut figcraft_doc::Document, shadows: bool, backdrops: bool, glass: bool) {
    let ids: Vec<_> = doc.ids().collect();
    for id in ids {
        if let Ok(n) = doc.get_mut(id) {
            n.effects.retain(|e| {
                let keep = match &e.kind {
                    figcraft_doc::EffectKind::DropShadow(_) | figcraft_doc::EffectKind::InnerShadow(_) => !shadows,
                    figcraft_doc::EffectKind::BackgroundBlur(_) => !backdrops,
                    figcraft_doc::EffectKind::Glass(_) => !glass,
                    _ => true,
                };
                keep
            });
        }
    }
}

fn measure(renderer: &mut Renderer, doc: &figcraft_doc::Document, page: figcraft_doc::NodeId, viewport: Viewport) -> (f64, bool) {
    let scene = doc_scene::build(doc, page, &viewport);
    if !scene.is_supported() {
        return (f64::NAN, false);
    }
    let _ = renderer.render(&scene);
    let mut times = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        if renderer.render(&scene).is_err() {
            return (f64::NAN, false);
        }
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    (median(times), true)
}

#[test]
#[ignore = "canvas frame probe; run in release with --ignored --nocapture"]
fn canvas_frame_probe() {
    let Some(mut renderer) = Renderer::new() else {
        eprintln!("no adapter");
        return;
    };
    let all = ["glass-and-vectors", "ridgeline-app", "ridgeline-design-system", "ridgeline-onboarding", "ridgeline-studio-dashboard"];
    // Narrow the probe while chasing one frame: MONET_PROBE_ONLY=name[,name] and
    // MONET_PROBE_SCALES=1[,4]. Unset means every document at both scales.
    let only = std::env::var("MONET_PROBE_ONLY").ok();
    let names: Vec<&str> = all
        .iter()
        .copied()
        .filter(|n| only.as_deref().is_none_or(|o| o.split(',').any(|x| x.trim() == *n)))
        .collect();
    let scales: Vec<f64> = std::env::var("MONET_PROBE_SCALES")
        .ok()
        .map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![1.0f64, 4.0]);
    let (w, h) = (1440u32, 960u32);
    for name in names {
        let (mut doc, page) = load(name);
        for scale in scales.iter().copied() {
            let bounds = doc.page_content_bounds(page).unwrap_or(figcraft_geom::Rect { x0: 0.0, y0: 0.0, x1: 100.0, y1: 100.0 });
            let cx = (bounds.x0 + bounds.x1) * 0.5;
            let cy = (bounds.y0 + bounds.y1) * 0.5;
            let origin = (cx - f64::from(w) / scale / 2.0, cy - f64::from(h) / scale / 2.0);
            let viewport = Viewport { origin, scale, width: w, height: h };
            let build = Instant::now();
            let scene = doc_scene::build(&doc, page, &viewport);
            let build_ms = build.elapsed().as_secs_f64() * 1000.0;
            let supported = scene.is_supported();
            let mut times = Vec::new();
            let mut ok = true;
            if supported {
                let _ = renderer.render(&scene);
                for _ in 0..5 {
                    let t = Instant::now();
                    match renderer.render(&scene) {
                        Ok(_) => times.push(t.elapsed().as_secs_f64() * 1000.0),
                        Err(e) => {
                            eprintln!("GPU {name} {scale}x error {e:?}");
                            ok = false;
                            break;
                        }
                    }
                }
            }
            let gpu = if times.is_empty() { f64::NAN } else { median(times) };
            println!(
                "CANVAS {name} {scale}x build={build_ms:.1}ms items={} supported={supported} ok={ok} gpu_p50={gpu:.1}ms shadows={} masks={} groups={} glasses={} backdrops={}",
                scene.items.len(),
                scene.shadow_count(),
                scene.mask_count(),
                scene.group_count(),
                scene.glass_count(),
                scene.backdrop_count(),
            );

            // Same view with one effect family removed: the delta is that family's cost.
            let (no_shadow, _) = {
                let mut d = doc.clone();
                strip(&mut d, true, false, false);
                measure(&mut renderer, &d, page, viewport)
            };
            let (no_backdrop, _) = {
                let mut d = doc.clone();
                strip(&mut d, false, true, false);
                measure(&mut renderer, &d, page, viewport)
            };
            let (bare, _) = {
                let mut d = doc.clone();
                strip(&mut d, true, true, true);
                measure(&mut renderer, &d, page, viewport)
            };
            println!("CANVAS {name} {scale}x no_shadow={no_shadow:.1}ms no_backdrop={no_backdrop:.1}ms bare={bare:.1}ms");
        }
    }
}
