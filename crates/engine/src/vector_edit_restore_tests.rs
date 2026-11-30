//! Entering vector edit mode on a primitive is a look, not a conversion: leaving it without a
//! single edit puts the shape back, with its corner radii, and leaves no undo step behind.

use serde_json::{Value, json};

use crate::Session;
use crate::params::id_of;
use figcraft_doc::{NodeId, NodeKind};

fn ex(s: &mut Session, cmd: &str, p: Value) -> Value {
    s.execute(cmd, &p).unwrap_or_else(|e| panic!("{cmd}: {e}"))
}

fn id(v: &Value) -> NodeId {
    id_of(&v["id"]).unwrap()
}

fn create(s: &mut Session, p: Value) -> NodeId {
    id(&ex(s, "node.create", p))
}

#[test]
fn leaving_edit_mode_untouched_keeps_the_rectangle_and_its_corner_radii() {
    let mut s = Session::new();
    let r = create(&mut s, json!({"type": "rectangle", "x": 10, "y": 20, "width": 200, "height": 100, "props": {"cornerRadius": 12}}));
    let before = s.doc().unwrap().clone();
    let steps = s.undo_depth();

    ex(&mut s, "vector.edit.begin", json!({"id": r}));
    assert!(matches!(&s.doc().unwrap().node(r).unwrap().kind, NodeKind::Vector { .. }), "editing works on a vector");
    ex(&mut s, "vector.edit.end", json!({}));

    let n = s.doc().unwrap().node(r).unwrap();
    assert!(matches!(n.kind, NodeKind::Rectangle), "the rectangle comes back");
    assert_eq!(n.corners.radii, [12.0; 4], "its radii are parameters again, not baked points");
    assert_eq!(*s.doc().unwrap(), before, "nothing changed");
    assert_eq!(s.undo_depth(), steps, "and looking around leaves no undo step");
}

#[test]
fn leaving_edit_mode_untouched_keeps_a_polygons_count() {
    let mut s = Session::new();
    let p = create(&mut s, json!({"type": "polygon", "x": 0, "y": 0, "width": 120, "height": 120, "props": {"pointCount": 7}}));
    let steps = s.undo_depth();

    ex(&mut s, "vector.edit.begin", json!({"id": p}));
    ex(&mut s, "vector.edit.end", json!({}));

    let n = s.doc().unwrap().node(p).unwrap();
    assert!(matches!(n.kind, NodeKind::Polygon { count: 7 }), "the polygon keeps its point count");
    assert_eq!(s.undo_depth(), steps);
}

#[test]
fn a_point_moved_in_edit_mode_keeps_the_vector() {
    let mut s = Session::new();
    let r = create(&mut s, json!({"type": "rectangle", "x": 0, "y": 0, "width": 100, "height": 100, "props": {"cornerRadius": 8}}));
    ex(&mut s, "vector.edit.begin", json!({"id": r}));
    {
        let doc = s.doc_mut().unwrap();
        crate::vectoredit::edit(doc, r, |net| net.vertices[0].x += 10.0).unwrap();
    }
    ex(&mut s, "vector.edit.end", json!({}));
    assert!(matches!(&s.doc().unwrap().node(r).unwrap().kind, NodeKind::Vector { .. }), "an edit is a conversion");
}

#[test]
fn a_layer_edited_in_edit_mode_is_not_put_back() {
    let mut s = Session::new();
    let r = create(&mut s, json!({"type": "rectangle", "x": 0, "y": 0, "width": 100, "height": 100}));

    ex(&mut s, "vector.edit.begin", json!({"id": r}));
    ex(&mut s, "node.set", json!({"ids": [r], "props": {"opacity": 0.5}}));
    ex(&mut s, "vector.edit.end", json!({}));

    let n = s.doc().unwrap().node(r).unwrap();
    assert!(matches!(&n.kind, NodeKind::Vector { .. }), "an edited layer keeps the vector");
    assert_eq!(n.opacity, 0.5, "and the edit stays");
}
