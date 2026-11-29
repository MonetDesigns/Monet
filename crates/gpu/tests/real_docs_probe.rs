//! R0 baseline: every real `.figcraft` example must reach `doc_scene::build` without panicking.
//!
//! This probe intentionally does **not** require the scene to be fully supported yet: the point is to
//! record which features still fall back, so later slices can compare the histogram instead of
//! re-discovering it. A panic is a failure; an `Unsupported` entry is data.

use std::collections::BTreeMap;
use std::path::Path;

use figcraft_gpu::Viewport;
use figcraft_gpu::doc_scene;

fn page_viewport(doc: &figcraft_doc::Document, page: figcraft_doc::NodeId) -> Viewport {
    let bounds = doc.page_content_bounds(page);
    let (x0, y0, width, height) = match bounds {
        Some(b) => (b.x0, b.y0, (b.x1 - b.x0).max(1.0), (b.y1 - b.y0).max(1.0)),
        None => (0.0, 0.0, 800.0, 600.0),
    };
    Viewport { origin: (x0, y0), scale: 1.0, width: width.ceil() as u32, height: height.ceil() as u32 }
}

#[test]
fn every_real_document_reaches_the_scene_builder() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let examples = root.join("examples");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&examples).expect("examples directory") {
        let path = entry.expect("entry").path();
        if path.extension().is_some_and(|ext| ext == "figcraft") {
            files.push(path);
        }
    }
    files.sort();
    assert!(!files.is_empty(), "no .figcraft examples under {}", examples.display());

    let mut total_unsupported = 0usize;
    for path in files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("?");
        let bytes = std::fs::read(&path).unwrap_or_else(|error| panic!("{name}: read: {error}"));
        let mut loaded = figcraft_format::load_bytes_with_versions(&bytes).unwrap_or_else(|error| panic!("{name}: decode: {error}"));
        let doc = &mut loaded.doc;
        let page = doc.pages.first().copied().unwrap_or_else(|| panic!("{name}: no page"));
        let viewport = page_viewport(doc, page);
        let scene = doc_scene::build(doc, page, &viewport);

        let mut histogram: BTreeMap<String, usize> = BTreeMap::new();
        for unsupported in scene.unsupported_features() {
            *histogram.entry(unsupported.feature.to_string()).or_default() += 1;
        }
        total_unsupported += scene.unsupported_features().len();
        println!(
            "{name}: {}x{} items={} unsupported={} {:?}",
            scene.width,
            scene.height,
            scene.items.len(),
            scene.unsupported_features().len(),
            histogram
        );
        if std::env::var_os("DUMP_UNSUPPORTED").is_some() {
            for (index, unsupported) in scene.unsupported_features().iter().enumerate() {
                println!("  [{index}] {}: {}", unsupported.feature, unsupported.detail);
            }
        }
        assert!(scene.width > 0 && scene.height > 0, "{name}: empty viewport");
    }
    println!("total unsupported entries: {total_unsupported}");
}
