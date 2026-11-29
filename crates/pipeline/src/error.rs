//! Errors shared by every backend.

use std::fmt;

use crate::request::RenderRequest;

/// Why a render request could not produce a complete image.
///
/// This is an error, not a fallback decision: a backend that cannot draw a feature must return
/// [`RenderError::Unsupported`] so the caller can choose another backend. Drawing an approximation
/// without saying so is worse than refusing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenderError {
    /// The request names a page the document does not have.
    NoPage(figcraft_doc::NodeId),
    /// The request has no drawable scope (an empty selection, a missing node, an empty region).
    EmptyScope,
    /// Width or height is zero, or the scale is not a finite positive number.
    InvalidView,
    /// The requested pixmap exceeds [`crate::request::MAX_DIMENSION`] / [`crate::request::MAX_PIXELS`].
    TooLarge { width: u32, height: u32 },
    /// The tile grid would need more tiles than the request allows.
    TooManyTiles { wanted: u32, limit: u32 },
    /// A feature this backend does not implement. The string is for diagnostics only.
    Unsupported(String),
    /// The backend itself failed (device lost, allocation failure, shader compile failure).
    Backend(String),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPage(id) => write!(f, "page {id} is not in the document"),
            Self::EmptyScope => write!(f, "the request has no drawable scope"),
            Self::InvalidView => write!(f, "the view is empty or has a non-positive/non-finite scale"),
            Self::TooLarge { width, height } => write!(f, "the target {width}×{height} exceeds the limit"),
            Self::TooManyTiles { wanted, limit } => write!(f, "the tile plan needs {wanted} tiles, limit {limit}"),
            Self::Unsupported(what) => write!(f, "unsupported by this backend: {what}"),
            Self::Backend(what) => write!(f, "backend failure: {what}"),
        }
    }
}

impl std::error::Error for RenderError {}

impl RenderRequest {
    /// Validate the parts every backend must agree on before touching device resources.
    pub fn validate(&self) -> Result<(), RenderError> {
        if !self.document.pages.contains(&self.page) {
            return Err(RenderError::NoPage(self.page));
        }
        self.view.validate()?;
        if let crate::request::RenderScope::Selection(ids) = &self.scope {
            if ids.is_empty() {
                return Err(RenderError::EmptyScope);
            }
        }
        if let crate::request::RenderScope::Node(id) = &self.scope {
            if self.document.node(*id).is_none() {
                return Err(RenderError::EmptyScope);
            }
        }
        self.tiles.validate(self.view.width, self.view.height)?;
        Ok(())
    }
}
