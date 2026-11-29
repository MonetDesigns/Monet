//! The GPU backend adapter must return exactly the pixels the raw `Renderer` produces for the same
//! scene, and it must never silently approximate an unsupported frame.

#![cfg(feature = "wgpu")]

use std::sync::Arc;

use figcraft_doc::{Document, NodeKind};
use figcraft_gpu::pipeline_backend::GpuBackend;
use figcraft_gpu::scene::Viewport;
use figcraft_pipeline::{RenderBackend, RenderError, RenderRequest, ViewSpec};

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
