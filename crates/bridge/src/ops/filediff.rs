//! file action=diff: what changed between a checkpoint .blend and the scene.
//! Both sides are fingerprinted by the same Python (the checkpoint in a cold
//! background Blender, the scene in place), so the hashes compare exactly.

use crate::error::{OpResult, describe, invalid};
use crate::ops::io::{cold_run, require_blend};
use crate::px::{Px, bpy, num};
use bmcp_proto::{FileArgs, Reply};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::{Map, Value, json};
use std::path::Path;

/// Defines _bmcp_fingerprint(scene): one entry per object of the scene with
/// its type, data, geometry hash, local transform, parent, materials,
/// visibility, modifiers and collections. Read-only: an object in edit mode
/// is read as last stored and flagged "editing" (flushing its edit data would
/// write to the mesh).
const FINGERPRINT_PY: &str = r#"
import bpy, hashlib, array

def _bmcp_floats(coll, attr, width):
    a = array.array('f', bytes(len(coll) * width * 4))
    coll.foreach_get(attr, a)
    return a.tobytes()

def _bmcp_ints(coll, attr, width):
    a = array.array('i', bytes(len(coll) * width * 4))
    coll.foreach_get(attr, a)
    return a.tobytes()

def _bmcp_mesh_hash(me):
    h = hashlib.sha1()
    for coll, attr, width, get in ((me.vertices, 'co', 3, _bmcp_floats),
                                   (me.edges, 'vertices', 2, _bmcp_ints),
                                   (me.polygons, 'loop_total', 1, _bmcp_ints),
                                   (me.loops, 'vertex_index', 1, _bmcp_ints)):
        h.update(len(coll).to_bytes(8, 'little'))
        h.update(get(coll, attr, width))
    return h.hexdigest()[:16]

def _bmcp_curve_hash(cu):
    h = hashlib.sha1()
    for s in getattr(cu, 'splines', ()):
        h.update(f"{s.type}|{s.use_cyclic_u}|{s.order_u}|{s.resolution_u}|".encode())
        if s.type == 'BEZIER':
            pts = s.bezier_points
            for attr in ('co', 'handle_left', 'handle_right'):
                h.update(_bmcp_floats(pts, attr, 3))
        else:
            pts = s.points
            h.update(_bmcp_floats(pts, 'co', 4))
        for attr in ('radius', 'tilt'):
            h.update(_bmcp_floats(pts, attr, 1))
    bevel = cu.bevel_object.name_full if getattr(cu, 'bevel_object', None) else ''
    h.update(f"{cu.bevel_mode}|{cu.bevel_depth}|{cu.extrude}|{bevel}|".encode())
    h.update(getattr(cu, 'body', '').encode())
    return h.hexdigest()[:16]

def _bmcp_fingerprint(scene):
    cache = {}
    out = {}
    # Collections per object in one pass: users_collection rescans every
    # collection on each call, which is quadratic on a big scene.
    held = {}
    for c in list(bpy.data.collections) + [s.collection for s in bpy.data.scenes]:
        for ob in c.objects:
            held.setdefault(ob.as_pointer(), []).append(c.name_full)
    for o in scene.objects:
        d = o.data
        geometry = None
        counts = None
        if d is not None:
            key = (type(d).__name__, d.name_full)
            if key not in cache:
                if o.type == 'MESH':
                    cache[key] = _bmcp_mesh_hash(d)
                elif o.type in ('CURVE', 'SURFACE', 'FONT'):
                    cache[key] = _bmcp_curve_hash(d)
                else:
                    cache[key] = None
            geometry = cache[key]
            if o.type == 'MESH':
                counts = [len(d.vertices), len(d.polygons)]
        try:
            hidden = o.hide_get()
        except Exception:
            hidden = None
        out[o.name_full] = {
            "type": o.type,
            "editing": o.mode == 'EDIT',
            "data": d.name_full if d is not None else None,
            "geometry": geometry,
            "counts": counts,
            "matrix": [round(v, 6) for row in o.matrix_basis for v in row],
            "parent": o.parent.name_full if o.parent else None,
            "materials": [s.material.name_full if s.material else None for s in o.material_slots],
            "visibility": {"hide_viewport": o.hide_viewport, "hide_render": o.hide_render,
                           "hidden": hidden},
            "modifiers": [f"{m.name} ({m.type}{'' if m.show_viewport else ', off in viewport'}"
                          f"{'' if m.show_render else ', off in render'})" for m in o.modifiers],
            "collections": sorted(held.get(o.as_pointer(), ())),
        }
    return out
"#;

/// How far two transform entries may differ and still count as equal.
const TOLERANCE: f64 = 1e-5;
/// Most modified objects listed in the text (the data has them all).
const MAX_LINES: usize = 100;

/// One object that differs between the checkpoint and the scene.
#[derive(Debug, Clone, PartialEq)]
pub struct Modified {
    pub object: String,
    /// Which aspects changed, in a fixed order.
    pub changed: Vec<&'static str>,
    /// A readable note per changed aspect.
    pub details: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SceneDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub modified: Vec<Modified>,
    pub unchanged: usize,
}

fn floats(v: &Value) -> Vec<f64> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default()
}

fn show(v: &Value) -> String {
    match v {
        Value::Null => "none".into(),
        Value::String(s) => s.clone(),
        Value::Array(items) if items.is_empty() => "[]".into(),
        Value::Array(items) => items.iter().map(show).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

/// What changed in one object's fingerprint from `old` to `new`.
fn compare(name: &str, old: &Value, new: &Value) -> Option<Modified> {
    let mut changed = Vec::new();
    let mut details = Vec::new();
    if old["type"] != new["type"] {
        changed.push("type");
        details.push(format!(
            "type {} -> {}",
            show(&old["type"]),
            show(&new["type"])
        ));
    }
    let (a, b) = (floats(&old["matrix"]), floats(&new["matrix"]));
    if a.len() != b.len() || a.iter().zip(&b).any(|(x, y)| (x - y).abs() > TOLERANCE) {
        changed.push("transform");
        let mut parts = Vec::new();
        if a.len() == 16 && b.len() == 16 {
            let d = [b[3] - a[3], b[7] - a[7], b[11] - a[11]];
            if d.iter().any(|v| v.abs() > TOLERANCE) {
                parts.push(format!(
                    "moved by ({}, {}, {})",
                    num(d[0]),
                    num(d[1]),
                    num(d[2])
                ));
            }
            let basis = [0, 1, 2, 4, 5, 6, 8, 9, 10];
            if basis.iter().any(|i| (a[*i] - b[*i]).abs() > TOLERANCE) {
                parts.push("rotated or scaled".into());
            }
        }
        details.push(format!(
            "transform {}",
            if parts.is_empty() {
                "changed".to_string()
            } else {
                parts.join(", ")
            }
        ));
    }
    if old["parent"] != new["parent"] {
        changed.push("parent");
        details.push(format!(
            "parent {} -> {}",
            show(&old["parent"]),
            show(&new["parent"])
        ));
    }
    if old["data"] != new["data"] {
        changed.push("data");
        details.push(format!(
            "data {} -> {}",
            show(&old["data"]),
            show(&new["data"])
        ));
    }
    if old["geometry"] != new["geometry"] {
        changed.push("geometry");
        let counts = |v: &Value| {
            let c = floats(v);
            (c.len() == 2).then(|| (c[0] as u64, c[1] as u64))
        };
        details.push(match (counts(&old["counts"]), counts(&new["counts"])) {
            (Some((v0, f0)), Some((v1, f1))) if (v0, f0) != (v1, f1) => {
                format!("mesh changed: {v0} -> {v1} vertices, {f0} -> {f1} faces")
            }
            (Some(_), Some(_)) => {
                "mesh changed (same counts, moved or reconnected vertices)".into()
            }
            _ => "geometry changed".into(),
        });
    }
    for (field, what) in [
        ("materials", "materials"),
        ("modifiers", "modifiers"),
        ("collections", "collections"),
    ] {
        if old[field] != new[field] {
            changed.push(what);
            details.push(format!(
                "{what} [{}] -> [{}]",
                show(&old[field]),
                show(&new[field])
            ));
        }
    }
    if old["visibility"] != new["visibility"] {
        changed.push("visibility");
        let mut flags = Vec::new();
        for flag in ["hide_viewport", "hide_render", "hidden"] {
            let (x, y) = (&old["visibility"][flag], &new["visibility"][flag]);
            if x != y {
                flags.push(format!("{flag} {} -> {}", show(x), show(y)));
            }
        }
        details.push(format!("visibility {}", flags.join(", ")));
    }
    (!changed.is_empty()).then(|| Modified {
        object: name.to_string(),
        changed,
        details,
    })
}

/// Differences from the checkpoint (`before`) to the scene (`after`),
/// both maps of object name to fingerprint. Lists are sorted by name.
pub fn diff(before: &Map<String, Value>, after: &Map<String, Value>) -> SceneDiff {
    let mut out = SceneDiff::default();
    for (name, new) in after {
        match before.get(name) {
            None => out.added.push(name.clone()),
            Some(old) => match compare(name, old, new) {
                Some(m) => out.modified.push(m),
                None => out.unchanged += 1,
            },
        }
    }
    out.removed = before
        .keys()
        .filter(|n| !after.contains_key(*n))
        .cloned()
        .collect();
    out.added.sort();
    out.removed.sort();
    out.modified.sort_by(|a, b| a.object.cmp(&b.object));
    out
}

/// Objects of a fingerprint that were in edit mode: their geometry is as
/// last stored, without the edits still open.
pub fn editing(objects: &Map<String, Value>) -> Vec<String> {
    let mut names: Vec<String> = objects
        .iter()
        .filter(|(_, o)| o["editing"] == true)
        .map(|(n, _)| n.clone())
        .collect();
    names.sort();
    names
}

/// Fingerprints the scene of this Blender with FINGERPRINT_PY.
fn fingerprint_here(py: Python<'_>, scene: &Bound<'_, PyAny>) -> PyResult<Map<String, Value>> {
    let ns = PyDict::new(py);
    py.import("builtins")?
        .getattr("exec")?
        .call1((FINGERPRINT_PY, &ns))?;
    let fp = ns
        .get_item("_bmcp_fingerprint")?
        .expect("the fingerprint script defines its function")
        .call1((scene,))?;
    let text: String = py
        .import("json")?
        .getattr("dumps")?
        .call1((fp,))?
        .extract()?;
    match serde_json::from_str(&text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(pyo3::exceptions::PyValueError::new_err(
            "the scene fingerprint is not a JSON object",
        )),
    }
}

pub fn run(py: Python<'_>, a: &FileArgs) -> OpResult {
    let path = require_blend(&a.path)
        .map_err(|_| {
            invalid("file action=diff needs path: the checkpoint .blend to compare the scene with")
        })?
        .to_string();
    if !Path::new(&path).is_file() {
        return Err(invalid(format!("file not found: {path}")));
    }
    let scene = bpy(py)?.path("context.scene")?;
    let scene_name = scene.string("name")?;
    let here = fingerprint_here(py, &scene).map_err(|e| {
        invalid(format!(
            "cannot fingerprint the scene: {}",
            describe(py, &e)
        ))
    })?;
    let probe = format!(
        "{FINGERPRINT_PY}\nimport json\n_s = bpy.data.scenes.get({}) or bpy.context.scene\nprint('BMCP_DIFF ' + json.dumps({{'scene': _s.name, 'objects': _bmcp_fingerprint(_s)}}))\n",
        serde_json::to_string(&scene_name).expect("a string serialises")
    );
    let report = cold_run(py, &path, &probe, "BMCP_DIFF ")
        .map_err(|e| invalid(format!("cannot read the checkpoint {path}: {e}")))?;
    let Some(there) = report["objects"].as_object() else {
        return Err(invalid("the checkpoint Blender did not report its objects"));
    };
    let other_scene = report["scene"].as_str().unwrap_or("?").to_string();
    let d = diff(there, &here);
    let mut lines = vec![format!(
        "Scene '{scene_name}' against checkpoint {path} (scene '{other_scene}', read in {} s): {} modified, {} added, {} removed, {} unchanged.",
        report["seconds"],
        d.modified.len(),
        d.added.len(),
        d.removed.len(),
        d.unchanged
    )];
    if other_scene != scene_name {
        lines.push(format!(
            "Note: the checkpoint has no scene '{scene_name}'; compared with its active scene '{other_scene}'."
        ));
    }
    for m in d.modified.iter().take(MAX_LINES) {
        lines.push(format!("modified {}: {}", m.object, m.details.join("; ")));
    }
    if d.modified.len() > MAX_LINES {
        lines.push(format!(
            "... {} more modified object(s) in the structured result",
            d.modified.len() - MAX_LINES
        ));
    }
    let list = |names: &[String]| {
        let shown: Vec<&str> = names.iter().take(MAX_LINES).map(String::as_str).collect();
        format!(
            "{}{}",
            shown.join(", "),
            if names.len() > shown.len() {
                ", ..."
            } else {
                ""
            }
        )
    };
    if !d.added.is_empty() {
        lines.push(format!("added: {}", list(&d.added)));
    }
    if !d.removed.is_empty() {
        lines.push(format!("removed: {}", list(&d.removed)));
    }
    if d.modified.is_empty() && d.added.is_empty() && d.removed.is_empty() {
        lines.push("No object differs.".into());
    }
    let open = editing(&here);
    if !open.is_empty() {
        lines.push(format!(
            "Note: {} in edit mode: compared as last stored, without the edits still open (leave edit mode to include them).",
            list(&open)
        ));
    }
    let modified: Vec<Value> = d
        .modified
        .iter()
        .map(|m| json!({"object": m.object, "changed": m.changed, "details": m.details}))
        .collect();
    Ok(Reply {
        text: lines.join("\n"),
        data: Some(json!({
            "path": path,
            "scene": scene_name,
            "checkpoint_scene": other_scene,
            "seconds": report["seconds"],
            "added": d.added,
            "removed": d.removed,
            "modified": modified,
            "unchanged": d.unchanged,
            "editing": open,
        })),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(geometry: &str, x: f64) -> Value {
        json!({
            "type": "MESH",
            "data": "Cube",
            "geometry": geometry,
            "counts": [8, 6],
            "matrix": [1.0, 0.0, 0.0, x, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0],
            "parent": null,
            "materials": ["Material"],
            "visibility": {"hide_viewport": false, "hide_render": false, "hidden": false},
            "modifiers": [],
            "collections": ["Collection"],
        })
    }

    fn scene(items: &[(&str, Value)]) -> Map<String, Value> {
        items
            .iter()
            .map(|(n, v)| (n.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn identical_scenes_have_no_difference() {
        let a = scene(&[("Cube", object("aa", 0.0)), ("Lamp", object("bb", 1.0))]);
        let d = diff(&a, &a.clone());
        assert_eq!(d.unchanged, 2);
        assert!(d.added.is_empty() && d.removed.is_empty() && d.modified.is_empty());
    }

    #[test]
    fn a_moved_object_is_the_only_one_modified() {
        let before = scene(&[("Cube", object("aa", 0.0)), ("Other", object("cc", 5.0))]);
        let mut after = before.clone();
        after["Cube"] = object("aa", 1.5);
        // Float noise below the tolerance is not a change.
        after["Other"] = object("cc", 5.000_001);
        let d = diff(&before, &after);
        assert_eq!(d.modified.len(), 1);
        assert_eq!(d.modified[0].object, "Cube");
        assert_eq!(d.modified[0].changed, vec!["transform"]);
        assert!(d.modified[0].details[0].contains("moved by (1.5, 0, 0)"));
        assert_eq!(d.unchanged, 1);
    }

    #[test]
    fn mesh_hashes_materials_and_visibility_are_compared() {
        let before = scene(&[("Cube", object("aa", 0.0))]);
        let mut edited = object("ab", 0.0);
        edited["counts"] = json!([12, 10]);
        edited["materials"] = json!(["Brick"]);
        edited["visibility"]["hide_render"] = json!(true);
        let d = diff(&before, &scene(&[("Cube", edited)]));
        let m = &d.modified[0];
        assert_eq!(m.changed, vec!["geometry", "materials", "visibility"]);
        assert!(m.details[0].contains("8 -> 12 vertices"), "{:?}", m.details);
        assert!(m.details[1].contains("[Material] -> [Brick]"));
        assert!(m.details[2].contains("hide_render false -> true"));

        // Same counts, different hash: vertices moved inside the mesh.
        let d = diff(&before, &scene(&[("Cube", object("zz", 0.0))]));
        assert!(d.modified[0].details[0].contains("same counts"));
    }

    #[test]
    fn added_and_removed_objects_are_sorted_by_name() {
        let before = scene(&[("B", object("1", 0.0)), ("Gone", object("2", 0.0))]);
        let after = scene(&[
            ("B", object("1", 0.0)),
            ("Zed", object("3", 0.0)),
            ("New", object("4", 0.0)),
        ]);
        let d = diff(&before, &after);
        assert_eq!(d.added, vec!["New", "Zed"]);
        assert_eq!(d.removed, vec!["Gone"]);
        assert_eq!(d.unchanged, 1);
    }

    #[test]
    fn rotation_and_reparenting_are_reported() {
        let before = scene(&[("Cube", object("aa", 0.0))]);
        let mut turned = object("aa", 0.0);
        turned["matrix"][0] = json!(0.0);
        turned["matrix"][1] = json!(-1.0);
        turned["parent"] = json!("Rig");
        let d = diff(&before, &scene(&[("Cube", turned)]));
        let m = &d.modified[0];
        assert_eq!(m.changed, vec!["transform", "parent"]);
        assert!(m.details[0].contains("rotated or scaled") && !m.details[0].contains("moved"));
        assert!(m.details[1].contains("none -> Rig"));
    }

    #[test]
    fn objects_in_edit_mode_are_listed_not_flushed() {
        let mut open = object("aa", 0.0);
        open["editing"] = json!(true);
        let mut closed = object("bb", 0.0);
        closed["editing"] = json!(false);
        let here = scene(&[("Zed", open.clone()), ("Cube", closed), ("Arm", open)]);
        assert_eq!(editing(&here), vec!["Arm", "Zed"]);
        // An older fingerprint without the flag names nothing.
        assert!(editing(&scene(&[("Cube", object("aa", 0.0))])).is_empty());
        // The flag is not a difference between the two sides.
        let before = scene(&[("Cube", object("aa", 0.0))]);
        let mut now = object("aa", 0.0);
        now["editing"] = json!(true);
        assert!(diff(&before, &scene(&[("Cube", now)])).modified.is_empty());
    }

    #[test]
    fn the_fingerprint_never_writes() {
        // Calling update_from_editmode would flush edit data into the mesh.
        for write in [
            "update_from_editmode",
            "view_layer.update",
            "bpy.ops",
            "mode_set",
            "select_set",
        ] {
            assert!(!FINGERPRINT_PY.contains(write), "{write}");
        }
    }
}
