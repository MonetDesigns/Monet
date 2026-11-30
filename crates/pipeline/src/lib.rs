//! The host-independent render contract.
//!
//! The canvas, export pump, thumbnails and pixel tests all describe a frame with the same
//! [`RenderRequest`], and every backend returns the same [`RenderOutput`]. The CPU adapter already
//! implements the contract; the GPU/tile executor follows in a separate slice.

pub mod backend;
pub mod error;
pub mod output;
pub mod request;
pub mod tile;

pub use backend::RenderBackend;
pub use error::RenderError;
pub use output::{ImageData, PixelFormat, RenderOutput, RenderStats, TileImage};
pub use request::{ChromePolicy, MAX_DIMENSION, MAX_PIXELS, MaterialPolicy, Quality, RenderKey, RenderMode, RenderRequest, RenderScope, ViewSpec};
pub use tile::{TileConfig, TileKey, TilePlan, TilePolicy, TileRect};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use figcraft_doc::{Document, NodeKind};
    use figcraft_geom::Rect;

    use super::*;

    fn doc_with_rect() -> (Arc<Document>, figcraft_doc::NodeId) {
        let mut doc = Document::new("pipeline");
        let page = doc.pages[0];
        let node = doc.create(page, NodeKind::Rectangle, "Rect", 10.0, 20.0, 100.0, 50.0).unwrap();
        (Arc::new(doc), node)
    }

    #[test]
    fn canvas_request_keeps_the_given_view() {
        let (doc, _) = doc_with_rect();
        let page = doc.pages[0];
        let request = RenderRequest::canvas(doc, page, ViewSpec::new((0.0, 0.0), 2.0, 200, 100));
        request.validate().unwrap();
        assert_eq!(request.mode, RenderMode::Canvas);
        assert_eq!(request.only_layers(), Vec::new());
        assert_eq!(request.view.width, 200);
    }

    #[test]
    fn export_node_fits_its_world_bounds() {
        let (doc, node) = doc_with_rect();
        let request = RenderRequest::export_node(doc, node, 2.0, 8.0).unwrap();
        request.validate().unwrap();
        assert_eq!(request.mode, RenderMode::Export);
        assert_eq!(request.scope, RenderScope::Node(node));
        assert_eq!(request.view.origin, (2.0, 12.0), "world bounds minus padding");
        assert_eq!(request.view.width, 232, "(100 + 16) * 2");
        assert_eq!(request.view.height, 132, "(50 + 16) * 2");
        assert_eq!(request.only_layers(), vec![node]);
    }

    #[test]
    fn preview_is_bounded_and_material_free() {
        let (doc, node) = doc_with_rect();
        let request = RenderRequest::preview_node(doc, node, 64).unwrap();
        request.validate().unwrap();
        assert!(request.view.width <= 64 && request.view.height <= 64);
        assert_eq!(request.mode, RenderMode::Preview);
        assert_eq!(request.materials, MaterialPolicy::Disabled);
    }

    #[test]
    fn empty_export_region_is_rejected() {
        let (doc, _) = doc_with_rect();
        let page = doc.pages[0];
        let err = RenderRequest::export_region(doc, page, Rect::new(0.0, 0.0, 0.0, 10.0), 1.0, 0.0).unwrap_err();
        assert_eq!(err, RenderError::EmptyScope);
    }

    #[test]
    fn zero_sized_view_is_rejected() {
        let (doc, _) = doc_with_rect();
        let page = doc.pages[0];
        let request = RenderRequest::canvas(doc, page, ViewSpec::new((0.0, 0.0), 1.0, 0, 10));
        assert_eq!(request.validate().unwrap_err(), RenderError::InvalidView);
    }

    #[test]
    fn tile_plan_covers_the_target_exactly() {
        let plan =
            TilePlan::new(1000, 700, TilePolicy::Tiled(TileConfig { side: 512, bleed: 32, max_tiles: 16 }), 7, figcraft_doc::NodeId(1), 3, 2.0, 0, 0)
                .unwrap();
        assert_eq!((plan.cols, plan.rows), (2, 2));
        assert_eq!(plan.tiles.len(), 4);
        assert_eq!(plan.tiles[0].rect(1000, 700), TileRect { x: 0, y: 0, width: 512, height: 512 });
        assert_eq!(plan.tiles[3].rect(1000, 700), TileRect { x: 512, y: 512, width: 488, height: 188 });
    }

    #[test]
    fn tile_plan_refuses_too_many_tiles() {
        let err =
            TilePlan::new(4096, 4096, TilePolicy::Tiled(TileConfig { side: 256, bleed: 0, max_tiles: 4 }), 0, figcraft_doc::NodeId(1), 0, 1.0, 0, 0)
                .unwrap_err();
        assert!(matches!(err, RenderError::TooManyTiles { .. }));
    }

    #[test]
    fn an_anchored_plan_keeps_document_tiles_when_the_view_pans() {
        let policy = TilePolicy::Tiled(TileConfig { side: 512, bleed: 32, max_tiles: 16 });
        let first = TilePlan::new_anchored(1024, 512, policy, 7, figcraft_doc::NodeId(1), 3, 1.0, (0.0, 0.0), 0, 0).unwrap();
        let panned = TilePlan::new_anchored(1024, 512, policy, 7, figcraft_doc::NodeId(1), 3, 1.0, (512.0, 0.0), 0, 0).unwrap();
        assert!(first.anchored && panned.anchored);
        assert_eq!(first.tiles.iter().map(|tile| tile.doc_x).collect::<Vec<_>>(), vec![0, 1]);
        assert_eq!(panned.tiles.iter().map(|tile| tile.doc_x).collect::<Vec<_>>(), vec![1, 2]);
        // The shared document tile lands at a new target position, which is exactly what the cache
        // reuses: the key ignores `x`, the pixels move.
        assert_eq!((panned.tiles[0].doc_x, panned.tiles[0].x), (1, 0));
    }

    #[test]
    fn a_fractional_device_origin_falls_back_to_the_target_grid() {
        let policy = TilePolicy::Tiled(TileConfig { side: 512, bleed: 32, max_tiles: 16 });
        let plan = TilePlan::new_anchored(1024, 512, policy, 0, figcraft_doc::NodeId(1), 0, 1.0, (0.5, 0.0), 0, 0).unwrap();
        assert!(!plan.anchored, "an integer crop cannot reproduce a half-pixel phase");
        assert_eq!(plan.tiles[0].x, 0);
    }

    #[test]
    fn an_anchored_plan_clips_the_edge_tile_and_only_full_tiles_are_cacheable() {
        let policy = TilePolicy::Tiled(TileConfig { side: 512, bleed: 32, max_tiles: 16 });
        let plan = TilePlan::new_anchored(700, 600, policy, 0, figcraft_doc::NodeId(1), 0, 1.0, (0.0, 0.0), 0, 0).unwrap();
        assert_eq!(plan.tiles[0].clip_w, 512);
        assert!(plan.tiles[0].is_full());
        assert_eq!(plan.tiles[1].clip_w, 188);
        assert!(!plan.tiles[1].is_full());
    }
}
