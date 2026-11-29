//! The one method every backend implements. A backend may refuse a request; it must not silently
//! approximate it.

use crate::error::RenderError;
use crate::output::RenderOutput;
use crate::request::RenderRequest;

pub trait RenderBackend {
    fn render(&mut self, request: &RenderRequest) -> Result<RenderOutput, RenderError>;
}
