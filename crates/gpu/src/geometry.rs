//! Path geometry: the CPU's own outlines, tessellated into triangles.
//!
//! Strokes are not offset here. `figcraft-render` already turns a node's stroke (`align`, joins,
//! caps, dashes, per-side weights and arrowheads included) into an ordinary fillable `BezPath`
//! through `figcraft-pathops`, and the CPU fills exactly that path; this module fills the same one,
//! so a GPU stroke cannot drift from the CPU's joins or dash phase.
//!
//! `lyon` only does the triangulation: it splits the path into non-overlapping triangles, which the
//! multisampled target then covers per sample without double-blending shared edges.

use std::sync::Arc;

use figcraft_doc::{Document, Node};
use figcraft_geom::BezPath;
use lyon_path::Path as LyonPath;
use lyon_tessellation::geometry_builder::BuffersBuilder;
use lyon_tessellation::{FillOptions, FillTessellator, FillVertex, VertexBuffers};
use tiny_skia::FillRule;

/// Curves are flattened at this tolerance, in **device pixels** — the unit the eye and the CPU's
/// rasterizer both see. It used to be a fixed 0.05 document units, which is a tenth of a pixel at
/// 100% and *52* device pixels at 1041×: every glyph curve collapsed to a handful of straight
/// segments and text turned into polygons at extreme zoom.
const TOLERANCE_PX: f32 = 0.2;

/// Triangle budget for one path. A glyph at 0.05 device pixels on a 1000× zoom asks for a very
/// fine flattening; past this many vertices the tolerance is doubled until it fits, trading a
/// fraction of a pixel for a bounded upload instead of a multi-second tessellation.
const MAX_VERTS: usize = 200_000;

/// Triangles covering a filled path, in the node's local space.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Triangles {
    pub verts: Vec<[f32; 2]>,
    pub tris: Vec<u32>,
}

impl Triangles {
    pub fn is_empty(&self) -> bool {
        self.tris.is_empty() || self.verts.is_empty()
    }

    /// The area the triangles cover (shoelace, summed). Tests use it to check that tessellation
    /// covers the shape the CPU covers, without a GPU.
    pub fn area(&self) -> f64 {
        let mut sum = 0.0;
        for tri in self.tris.chunks_exact(3) {
            let (a, b, c) = (self.verts[tri[0] as usize], self.verts[tri[1] as usize], self.verts[tri[2] as usize]);
            sum += (f64::from(b[0] - a[0]) * f64::from(c[1] - a[1]) - f64::from(c[0] - a[0]) * f64::from(b[1] - a[1])) * 0.5;
        }
        sum.abs()
    }
}

/// The path a node's fill covers, with its fill rule — the CPU's [`figcraft_render::node_outline`].
pub fn fill_outline(doc: &Document, node: &Node) -> Option<(BezPath, FillRule)> {
    figcraft_render::node_outline(doc, node)
}

/// The path a node's stroke covers, with its fill rule — the CPU's [`figcraft_render::stroke_fill`].
pub fn stroke_outline(doc: &Document, node: &Node) -> Option<(Arc<BezPath>, FillRule)> {
    figcraft_render::stroke_fill(doc, node)
}

/// Triangulate `path` for the given fill rule. `scale` is how many device pixels one document unit
/// covers in this frame (the view's zoom); the flattening tolerance is [`TOLERANCE_PX`] divided by
/// it, so the outline is the same sub-pixel distance from the curve at every zoom.
pub fn tessellate(path: &BezPath, rule: FillRule, scale: f64) -> Triangles {
    let scale = if scale.is_finite() && scale > 0.0 { scale as f32 } else { 1.0 };
    // Zero-length curves and huge zooms both land here; never ask lyon for more than 1e-4 doc
    // units (at 1041× that is still a tenth of a pixel).
    let mut tolerance = (TOLERANCE_PX / scale).max(1e-4);
    loop {
        let tris = tessellate_at(path, rule, tolerance);
        if tris.verts.len() <= MAX_VERTS || tolerance >= 8.0 {
            return tris;
        }
        tolerance *= 2.0;
    }
}

/// One tessellation at an explicit document-unit tolerance.
fn tessellate_at(path: &BezPath, rule: FillRule, tolerance: f32) -> Triangles {
    let mut buffers: VertexBuffers<[f32; 2], u32> = VertexBuffers::new();
    let mut tessellator = FillTessellator::new();
    let options = FillOptions::tolerance(tolerance).with_fill_rule(match rule {
        FillRule::EvenOdd => lyon_tessellation::FillRule::EvenOdd,
        FillRule::Winding => lyon_tessellation::FillRule::NonZero,
    });
    let lyon_path = to_lyon(path);
    let built =
        tessellator.tessellate_path(&lyon_path, &options, &mut BuffersBuilder::new(&mut buffers, |vertex: FillVertex| vertex.position().to_array()));
    if built.is_err() {
        return Triangles::default();
    }
    Triangles { verts: buffers.vertices, tris: buffers.indices }
}

/// A kurbo path as a lyon path (move/line/quad/cubic/close, no loss).
fn to_lyon(path: &BezPath) -> LyonPath {
    let mut builder = LyonPath::builder();
    let mut open = false;
    for element in path.elements() {
        match *element {
            figcraft_geom::kurbo::PathEl::MoveTo(p) => {
                // kurbo allows several open subpaths in one path; lyon's builder requires each
                // subpath to be ended before the next `begin`, even when it is not closed.
                if open {
                    builder.end(false);
                }
                builder.begin(lyon_path::math::point(p.x as f32, p.y as f32));
                open = true;
            }
            figcraft_geom::kurbo::PathEl::LineTo(p) => {
                builder.line_to(lyon_path::math::point(p.x as f32, p.y as f32));
            }
            figcraft_geom::kurbo::PathEl::QuadTo(c, p) => {
                builder.quadratic_bezier_to(lyon_path::math::point(c.x as f32, c.y as f32), lyon_path::math::point(p.x as f32, p.y as f32));
            }
            figcraft_geom::kurbo::PathEl::CurveTo(c1, c2, p) => {
                builder.cubic_bezier_to(
                    lyon_path::math::point(c1.x as f32, c1.y as f32),
                    lyon_path::math::point(c2.x as f32, c2.y as f32),
                    lyon_path::math::point(p.x as f32, p.y as f32),
                );
            }
            figcraft_geom::kurbo::PathEl::ClosePath => {
                builder.end(true);
                open = false;
            }
        }
    }
    if open {
        builder.end(false);
    }
    builder.build()
}

#[cfg(test)]
mod tests {
    use figcraft_color::{Color, Paint};
    use figcraft_doc::{Document, NodeKind};
    use figcraft_geom::{Affine, Shape};

    use super::*;

    #[test]
    fn a_rectangle_is_tessellated_to_its_own_area() {
        let rect = figcraft_geom::kurbo::Rect::new(0.0, 0.0, 100.0, 50.0).to_path(0.05);
        let tris = tessellate(&rect, FillRule::Winding, 1.0);
        assert!(!tris.is_empty());
        assert!((tris.area() - 5000.0).abs() < 50.0, "area {} vs 5000", tris.area());
    }

    #[test]
    fn an_even_odd_ring_leaves_its_hole_empty() {
        let mut path = figcraft_geom::kurbo::Rect::new(0.0, 0.0, 100.0, 100.0).to_path(0.05);
        path.extend(figcraft_geom::kurbo::Rect::new(25.0, 25.0, 75.0, 75.0).to_path(0.05));
        let ring = tessellate(&path, FillRule::EvenOdd, 1.0);
        assert!((ring.area() - 7500.0).abs() < 100.0, "even-odd area {} vs 7500", ring.area());
        let solid = tessellate(&path, FillRule::Winding, 1.0);
        assert!((solid.area() - 10000.0).abs() < 100.0, "non-zero area {} vs 10000", solid.area());
    }

    #[test]
    fn a_stroke_node_gives_the_cpu_its_own_outline_and_the_gpu_triangles() {
        let mut doc = Document::default();
        let page = doc.pages[0];
        let line = doc.create(page, NodeKind::Line, "Line", 0.0, 0.0, 100.0, 0.0).expect("a line");
        if let Ok(n) = doc.get_mut(line) {
            n.strokes = vec![Paint::solid(Color::new(0.0, 0.0, 0.0, 1.0))];
            n.stroke.weight = 8.0;
            n.transform = Affine::translate((10.0, 40.0));
        }
        let node = doc.node(line).expect("the line");
        let (path, rule) = stroke_outline(&doc, node).expect("the stroke's outline");
        let tris = tessellate(&path, rule, 1.0);
        assert!(!tris.is_empty(), "an 8px stroke over 100 units has triangles");
        let area = tris.area();
        assert!((700.0..=1100.0).contains(&area), "stroke area {area}");
    }

    #[test]
    fn a_rotated_quad_keeps_its_area() {
        let mut path = figcraft_geom::kurbo::Rect::new(0.0, 0.0, 60.0, 60.0).to_path(0.05);
        path.apply_affine(Affine::rotate(0.4));
        let tris = tessellate(&path, FillRule::Winding, 1.0);
        assert!((tris.area() - 3600.0).abs() < 40.0, "rotated area {}", tris.area());
    }

    #[test]
    fn a_circle_is_within_a_fifth_of_a_pixel_at_any_zoom() {
        // The bug the device-unit tolerance fixes: at 1041× a curve flattened at 0.05 *document*
        // units is 52 device pixels off — a polygon. Measure the flattened outline against the
        // exact circle in device pixels, at the zoom the user reported. The path itself must be
        // exact cubics: `kurbo::Circle::to_path(t)` is already a polygon at `t` document units.
        let radius = 10.0;
        // Eight cubic arcs. A four-arc cubic circle is itself 0.027% off the true circle — at 256×
        // that is 0.7 device px, which would fail this test before the tessellator was involved.
        let step = std::f64::consts::PI / 4.0;
        let k = (4.0 / 3.0) * (step / 4.0).tan() * radius;
        let at = |a: f64| (radius * a.cos(), radius * a.sin());
        let mut circle = BezPath::new();
        circle.move_to(at(0.0));
        for i in 0..8 {
            let (a0, a1) = (f64::from(i) * step, f64::from(i + 1) * step);
            let (p0, p3) = (at(a0), at(a1));
            circle.curve_to((p0.0 - k * a0.sin(), p0.1 + k * a0.cos()), (p3.0 + k * a1.sin(), p3.1 - k * a1.cos()), p3);
        }
        circle.close_path();
        for scale in [1.0, 4.0, 256.0, 1041.0] {
            let tris = tessellate(&circle, FillRule::Winding, scale);
            let worst =
                tris.verts.iter().map(|v| ((f64::from(v[0]).powi(2) + f64::from(v[1]).powi(2)).sqrt() - radius).abs() * scale).fold(0.0f64, f64::max);
            assert!(worst <= 0.25, "at {scale}× the outline is {worst:.3} device px off the circle");
        }
    }

    #[test]
    fn several_open_subpaths_do_not_panic() {
        // Real documents carry icons and strokes as one path with several open subpaths. kurbo
        // represents that as repeated `MoveTo`; lyon requires the previous subpath to be ended
        // before the next one begins.
        let mut path = BezPath::new();
        path.move_to((0.0, 0.0));
        path.line_to((20.0, 0.0));
        path.move_to((30.0, 0.0));
        path.line_to((50.0, 0.0));
        let tris = tessellate(&path, FillRule::Winding, 1.0);
        assert!(tris.is_empty() || tris.tris.len() % 3 == 0);
    }
}
