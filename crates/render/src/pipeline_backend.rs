//! Adapts the existing tiny-skia renderer to `figcraft-pipeline`'s request/output contract.
//!
//! The adapter is deliberately thin: it proves the contract can carry today's canvas and export
//! requests without changing a pixel. The GPU backend implements the same trait in `figcraft-gpu`.

use std::time::Instant;

use figcraft_pipeline::{ImageData, RenderBackend, RenderError, RenderOutput, RenderRequest, RenderStats};

/// The CPU backend used by the canvas fallback, export and pixel-diff baselines.
#[derive(Clone, Copy, Debug, Default)]
pub struct CpuBackend;

impl CpuBackend {
    pub fn new() -> Self {
        Self
    }

    fn options(request: &RenderRequest) -> crate::Options {
        let mut opts = crate::Options::default();
        opts.background = request.background;
        opts.lod = request.quality.is_preview();
        opts.skip = request.skip.clone();
        opts.only = request.only_layers();
        opts
    }

    fn view(request: &RenderRequest) -> crate::View {
        crate::View { origin: request.view.origin, scale: request.view.scale, width: request.view.width, height: request.view.height }
    }
}

impl RenderBackend for CpuBackend {
    fn render(&mut self, request: &RenderRequest) -> Result<RenderOutput, RenderError> {
        request.validate()?;
        let view = Self::view(request);
        let opts = Self::options(request);
        let started = Instant::now();
        // P0 intentionally routes every mode through the proven `render_view` entry point. Export
        // keeps its own exact entry until the export adapter lands; this slice only proves the
        // request/output contract without changing a pixel.
        let pixmap = crate::render_view(&request.document, request.page, &view, &opts)
            .ok_or_else(|| RenderError::Backend("tiny-skia returned no pixmap".to_string()))?;
        let render = started.elapsed();
        let image = ImageData::premultiplied_rgba8(pixmap.width(), pixmap.height(), pixmap.data().to_vec())?;
        let stats = RenderStats { render, tiles_total: 1, tiles_drawn: 1, ..RenderStats::default() };
        Ok(RenderOutput::whole(image, stats))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::Arc;

    use figcraft_doc::{Document, NodeKind};
    use figcraft_pipeline::{RenderBackend, RenderRequest, ViewSpec};

    use super::CpuBackend;

    #[test]
    fn adapter_does_not_change_a_pixel() {
        let mut doc = Document::new("adapter");
        let page = doc.pages[0];
        doc.create(page, NodeKind::Rectangle, "Rect", 10.0, 20.0, 100.0, 50.0).unwrap();
        let doc = Arc::new(doc);
        let request = RenderRequest::canvas(doc.clone(), page, ViewSpec::new((0.0, 0.0), 2.0, 240, 160));
        let out = CpuBackend::new().render(&request).unwrap();
        assert_eq!((out.image.width, out.image.height), (240, 160));
        assert!(out.image.premultiplied);
        assert_eq!(out.stats.tiles_total, 1);

        let view = crate::View { origin: (0.0, 0.0), scale: 2.0, width: 240, height: 160 };
        let opts = crate::Options { lod: true, ..Default::default() };
        let baseline = crate::render_view(&doc, page, &view, &opts).unwrap();
        assert_eq!(out.image.data, baseline.data(), "the adapter must not change a pixel");
    }
}
