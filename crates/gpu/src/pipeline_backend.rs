//! Adapts the GPU scene renderer to `figcraft-pipeline`'s backend-neutral contract.
//!
//! P2 deliberately does not fall back inside the backend: a frame the GPU scene cannot express
//! returns [`figcraft_pipeline::RenderError::Unsupported`] and the caller chooses the CPU. This keeps
//! "GPU almost right" from silently becoming the default.

use std::time::Instant;

use figcraft_pipeline::{ImageData, RenderBackend, RenderError as PipelineError, RenderOutput, RenderRequest, RenderScope, RenderStats};

use crate::scene::Viewport;

/// The wgpu backend used by the canvas and export once the caller selects GPU.
#[cfg(feature = "wgpu")]
pub struct GpuBackend {
    renderer: crate::render::Renderer,
}

#[cfg(feature = "wgpu")]
impl GpuBackend {
    /// `None` when this machine has no usable adapter. The caller then keeps the CPU path.
    pub fn new() -> Option<Self> {
        crate::render::Renderer::new().map(|renderer| Self { renderer })
    }

    fn viewport(request: &RenderRequest) -> Viewport {
        Viewport { origin: request.view.origin, scale: request.view.scale, width: request.view.width, height: request.view.height }
    }

    fn scene(request: &RenderRequest) -> Result<crate::scene::Scene, PipelineError> {
        let viewport = Self::viewport(request);
        match &request.scope {
            RenderScope::Page(_) | RenderScope::Region(_) => Ok(crate::doc_scene::build(&request.document, request.page, &viewport)),
            RenderScope::Node(id) => Ok(crate::doc_scene::build_subtree(&request.document, *id, &viewport)),
            RenderScope::Selection(_) => Err(PipelineError::Unsupported(
                "the GPU backend does not yet compose a multi-node selection in one frame".into(),
            )),
        }
    }

    fn map_error(error: crate::render::RenderError) -> PipelineError {
        match error {
            crate::render::RenderError::Unsupported(items) => {
                let features: Vec<String> = items.iter().map(|item| format!("{}: {}", item.feature, item.detail)).collect();
                PipelineError::Unsupported(features.join(", "))
            }
            crate::render::RenderError::Size(message) => PipelineError::Backend(message),
            crate::render::RenderError::Device(message) => PipelineError::Backend(message),
            crate::render::RenderError::Cancelled => PipelineError::Backend("GPU render was cancelled".into()),
        }
    }
}

#[cfg(feature = "wgpu")]
impl RenderBackend for GpuBackend {
    fn render(&mut self, request: &RenderRequest) -> Result<RenderOutput, PipelineError> {
        request.validate()?;
        let build_started = Instant::now();
        let scene = Self::scene(request)?;
        let build = build_started.elapsed();
        if !scene.is_supported() {
            let features: Vec<String> = scene
                .unsupported_features()
                .iter()
                .map(|item| format!("{}: {}", item.feature, item.detail))
                .collect();
            return Err(PipelineError::Unsupported(features.join(", ")));
        }
        let render_started = Instant::now();
        let pixels = self.renderer.render(&scene).map_err(Self::map_error)?;
        let render = render_started.elapsed();
        let image = ImageData::premultiplied_rgba8(scene.width, scene.height, pixels)?;
        let stats = RenderStats { build, render, tiles_total: 1, tiles_drawn: 1, submits: 1, ..RenderStats::default() };
        Ok(RenderOutput::whole(image, stats))
    }
}
