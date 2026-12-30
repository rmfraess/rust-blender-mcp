//! file action=diff: what changed between a checkpoint .blend and the scene.
//! Both sides are fingerprinted by the same Python (the checkpoint in a cold
//! background Blender, the scene in place), so the hashes compare exactly.

use crate::error::{OpResult, describe, invalid};
use crate::ops::io::{cold_run_beside, cold_stop, require_blend};
use crate::px::{Px, bpy, num};
use bmcp_proto::{FileArgs, Reply};
use pyo3::prelude::*;
use pyo3::types::{PyCFunction, PyDict};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Defines _bmcp_fingerprint(scene). Read-only: an object in edit mode is read
/// as last stored and flagged "editing" (flushing its edit data would write to
/// the mesh).
const FINGERPRINT_PY: &str = include_str!("filediff.py");

/// Runs in the background Blender only, where nothing is kept: what the
/// Cycles settings hold before anyone sets them. Reading them creates them,
/// which the open scene must not go through.
const DEFAULTS_PY: &str = r#"
def _bmcp_defaults():
    r = _Reader()
    s = bpy.data.scenes.new('bmcp')
    out = {}
    for host, x in (('Scene', s), ('ViewLayer', s.view_layers[0]),
                    ('Light', bpy.data.lights.new('bmcp', 'POINT')),
                    ('World', bpy.data.worlds.new('bmcp')),
                    ('Material', bpy.data.materials.new('bmcp')),
                    ('Camera', bpy.data.cameras.new('bmcp')),
                    ('Object', bpy.data.objects.new('bmcp', None))):
        for i in _CYCLES[host]:
            out[f"{host}.{i}"] = r.cycles_group(getattr(x, i))
    return out
"#;

/// What a reply without differences does not vouch for, whatever the scene.
/// What this scene in particular kept from being read is "incomplete".
const NOT_COMPARED: &[&str] = &[
    "image pixels and the contents of other external files",
    "edits still open in Edit Mode",
    "the video sequencer",
    "multires sculpt detail",
    "combed particle hair, simulation caches and bakes",
    "text blocks, sounds, movie clips, masks and Freestyle line styles",
    "linked library data",
    "other scenes, and objects outside this one",
    "names of vertex groups, and empty ones, on meshes and lattices no object here uses",
    "datablocks without users, which a save drops",
    "an added object with the removed one it may replace",
    "current values of animated or driven settings (their keys and drivers are)",
    "add-on settings other than Cycles",
    "names, notes and layout that only matter in the interface (node positions, viewport display, asset tags)",
];

/// How far two transform entries may differ and still count as equal.
const TOLERANCE: f64 = 1e-5;
/// How far two other settings may differ: absolutely, and relative to their
/// size. Blender stores 24 bits, so this is some 8 to 16 steps of the last one.
const NOISE: (f64, f64) = (1e-6, 1e-6);
/// Most modified objects listed in the text (the data has them all).
const MAX_LINES: usize = 100;
/// Most settings listed for one datablock or one aspect of an object.
const MAX_NOTES: usize = 12;
/// Most settings and most objects in the data of one entry.
const MAX_DATA: usize = 100;
/// Most users named in a line of the text.
const MAX_USERS: usize = 8;
/// The lists of shared datablocks, with the word for one entry.
const KINDS: &[(&str, &str)] = &[
    ("materials", "material"),
    ("lights", "light"),
    ("cameras", "camera"),
    ("worlds", "world"),
    ("node_groups", "node group"),
    ("images", "image"),
    ("actions", "action"),
    ("armatures", "armature"),
    ("meshes", "mesh"),
    ("other_data", "object data"),
];

/// One object that differs between the checkpoint and the scene.
#[derive(Debug, Clone, PartialEq)]
pub struct Modified {
    pub object: String,
    /// Which aspects changed, in a fixed order.
    pub changed: Vec<&'static str>,
    /// A readable note per changed aspect.
    pub details: Vec<String>,
    /// The settings behind the aspects that are compared one by one.
    pub changes: Vec<Change>,
    /// Aspects with a value per element that differ, but may only do so
    /// because the mesh has other elements now.
    pub hidden: Vec<&'static str>,
}

/// Something that could not be read, on one side or both.
#[derive(Debug, Clone, PartialEq)]
pub struct Gap {
    /// The object, datablock or "scene" it belongs to.
    pub place: String,
    pub path: String,
    pub reason: String,
    /// "scene", "checkpoint" or "both".
    pub side: &'static str,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SceneDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub modified: Vec<Modified>,
    pub unchanged: usize,
}

/// One setting that differs.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    /// Where it is, outermost first: node, socket.
    pub path: Vec<String>,
    /// The old and new value, unless they are long data.
    pub values: Option<(Value, Value)>,
    /// What happened to it, without the path.
    note: String,
}

impl Change {
    fn text(&self) -> String {
        if self.path.is_empty() {
            self.note.clone()
        } else {
            format!("{} {}", self.path.join(" > "), self.note)
        }
    }

    fn json(&self) -> Value {
        let mut out = json!({"path": self.path, "text": clip(&self.text(), 400)});
        if let Some((old, new)) = &self.values {
            out["old"] = old.clone();
            out["new"] = new.clone();
        }
        out
    }
}

/// A shared datablock (material, light, node group...) that differs.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    /// "materials", "lights"...: the list it is reported in.
    pub kind: String,
    /// The Blender type: other_data mixes several, whose names may be equal.
    pub type_name: String,
    pub name: String,
    /// The datablock of the checkpoint whose place it took. It is compared
    /// with that one.
    pub replaces: Option<String>,
    /// Those it may stand in for when that is not certain. It is compared with
    /// the first, the most similar.
    pub may_replace: Vec<String>,
    /// Whether nothing in the scene leads to it.
    pub unused: bool,
    pub changes: Vec<Change>,
    /// Objects of the scene that use it, directly or through others.
    pub objects: Vec<String>,
    /// The datablocks and scene that refer to it directly, objects aside.
    pub used_by: Vec<String>,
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

fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((at, _)) => format!("{}...", &s[..at]),
        None => s.to_string(),
    }
}

/// Whether two values are the same but for float noise. Whole numbers and
/// everything that is not a number compare exactly.
fn same(a: &Value, b: &Value) -> bool {
    if marked(a, "$animated") || marked(b, "$animated") {
        return true;
    }
    match (a, b) {
        (Value::Number(x), Value::Number(y)) if x.is_f64() || y.is_f64() => {
            let (x, y) = (
                x.as_f64().unwrap_or(f64::NAN),
                y.as_f64().unwrap_or(f64::NAN),
            );
            (x - y).abs() <= f64::max(NOISE.0, NOISE.1 * x.abs().max(y.abs()))
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y))
        }
        _ => a == b,
    }
}

/// A value for the text, with `digits` significant digits.
fn short(v: &Value, digits: usize) -> String {
    match v {
        Value::Null => "none".into(),
        Value::String(s) if s.is_empty() => "\"\"".into(),
        Value::String(s) => clip(s, 80),
        Value::Number(n) if n.is_f64() => {
            let x = n.as_f64().unwrap_or(0.0);
            let magnitude = if x == 0.0 {
                0
            } else {
                x.abs().log10().floor() as i32
            };
            if !(-5..12).contains(&magnitude) {
                return format!("{x:.*e}", digits - 1);
            }
            let decimals = (digits as i32 - 1 - magnitude).max(0) as usize;
            let s = format!("{x:.decimals$}");
            if s.contains('.') {
                s.trim_end_matches('0').trim_end_matches('.').to_string()
            } else {
                s
            }
        }
        Value::Array(items) => {
            let shown: Vec<String> = items.iter().take(8).map(|v| short(v, digits)).collect();
            let more = if items.len() > 8 { ", ..." } else { "" };
            format!("({}{more})", shown.join(", "))
        }
        Value::Object(o) if o.contains_key("$animated") => "animated".into(),
        Value::Object(_) => "...".into(),
        other => other.to_string(),
    }
}

/// "old -> new", with enough digits to tell the two apart.
fn arrow(old: &Value, new: &Value) -> String {
    let (mut a, mut b) = (short(old, 4), short(new, 4));
    if a == b {
        (a, b) = (short(old, 8), short(new, 8));
    }
    if a == b {
        return "changed".into();
    }
    format!("{a} -> {b}")
}

fn marked(v: &Value, key: &str) -> bool {
    v.get(key).is_some()
}

/// Whether two transforms are the same: a distance does not depend on how far
/// out the object stands. Anything but numbers compares exactly.
fn near(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| near(x, y))
        }
        _ => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => (x - y).abs() <= TOLERANCE,
            _ => marked(a, "$animated") || marked(b, "$animated") || a == b,
        },
    }
}

/// The names both lists hold, in the order of each, if that differs.
fn reordered(old: &Value, new: &Value) -> bool {
    let empty = Vec::new();
    let (a, b) = (
        old.as_array().unwrap_or(&empty),
        new.as_array().unwrap_or(&empty),
    );
    let shared = |x: &[Value], y: &[Value]| -> Vec<Value> {
        let known: BTreeSet<&str> = y.iter().filter_map(Value::as_str).collect();
        x.iter()
            .filter(|n| n.as_str().is_some_and(|n| known.contains(n)))
            .cloned()
            .collect()
    };
    shared(a, b) != shared(b, a)
}

/// The settings that differ between two parts of a fingerprint. Keys starting
/// with "$" only group: they stay out of the path. See filediff.py for the
/// marks it puts on values.
fn settings(path: &mut Vec<String>, old: &Value, new: &Value, out: &mut Vec<Change>) {
    let either = |key: &str| marked(old, key) || marked(new, key);
    if either("$unknown") || either("$animated") || old == new {
        return;
    }
    let mut push = |values: Option<(Value, Value)>, note: String| {
        out.push(Change {
            path: path.clone(),
            values,
            note,
        });
    };
    if either("$hash") {
        if old["$hash"] == new["$hash"] {
            return;
        }
        let note = |v: &Value| match v["note"].as_str() {
            Some(note) => note.to_string(),
            None => short(v, 4),
        };
        let (a, b) = (note(old), note(new));
        return push(
            None,
            match (old.is_null(), new.is_null()) {
                (true, _) => format!("added ({b})"),
                (_, true) => format!("removed ({a})"),
                _ if a == b => format!("changed ({a})"),
                _ => format!("changed ({a} -> {b})"),
            },
        );
    }
    if marked(old, "$path") && marked(new, "$path") {
        let (a, b) = (&old["$path"], &new["$path"]);
        if a[0] != b[0] && a[1] != b[1] {
            push(Some((a[0].clone(), b[0].clone())), arrow(&a[0], &b[0]));
        }
        return;
    }
    if either("$set") {
        let names = |v: &Value| -> Vec<String> {
            v["$set"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| n.as_str().map(String::from))
                .collect()
        };
        let noun = old["noun"].as_str().or(new["noun"].as_str());
        let noun = noun.map(|n| format!("{n} ")).unwrap_or_default();
        let (a, b) = (names(old), names(new));
        for n in b.iter().filter(|n| !a.contains(n)) {
            push(
                Some((Value::Null, json!(n))),
                format!("{noun}added: {}", clip(n, 160)),
            );
        }
        for n in a.iter().filter(|n| !b.contains(n)) {
            push(
                Some((json!(n), Value::Null)),
                format!("{noun}removed: {}", clip(n, 160)),
            );
        }
        return;
    }
    let (Value::Object(a), Value::Object(b)) = (old, new) else {
        if !same(old, new) {
            let whole = |v: &Value| v.is_object();
            // A group of settings has no short value.
            match (whole(old), whole(new)) {
                (true, _) if new.is_null() => push(None, "removed".into()),
                (_, true) if old.is_null() => push(None, "added".into()),
                (true, _) | (_, true) => push(None, "changed".into()),
                _ => push(Some((old.clone(), new.clone())), arrow(old, new)),
            }
        }
        return;
    };
    if a.get("$kind") != b.get("$kind") {
        let (x, y) = (&old["$kind"], &new["$kind"]);
        return push(
            Some((x.clone(), y.clone())),
            format!("type {}", arrow(x, y)),
        );
    }
    // Another type has other settings: only what both have can differ.
    let retyped = a.get("type") != b.get("type");
    let mut keys: Vec<&String> = a.keys().collect();
    keys.extend(b.keys().filter(|k| !a.contains_key(*k)));
    for k in keys {
        let (x, y) = (a.get(k), b.get(k));
        if k == "$order" {
            if let (Some(x), Some(y)) = (x, y)
                && reordered(x, y)
            {
                out.push(Change {
                    path: path.clone(),
                    values: Some((x.clone(), y.clone())),
                    note: format!("order {}", arrow(x, y)),
                });
            }
            continue;
        }
        if retyped && (x.is_none() || y.is_none()) {
            continue;
        }
        let named = !k.starts_with('$');
        if named {
            // A name the user picked that would have looked like a mark.
            path.push(k.strip_prefix('~').unwrap_or(k).to_string());
        }
        match (x, y) {
            (Some(x), Some(y)) => settings(path, x, y, out),
            (Some(x), None) => one_sided(path, x, false, out),
            (None, Some(y)) => one_sided(path, y, true, out),
            (None, None) => {}
        }
        if named {
            path.pop();
        }
    }
}

/// A setting only one side has.
fn one_sided(path: &mut Vec<String>, v: &Value, added: bool, out: &mut Vec<Change>) {
    let word = if added { "added" } else { "removed" };
    // It is new or gone, whatever it holds.
    for (mark, what) in [("$unknown", "cannot be read"), ("$animated", "animated")] {
        if marked(v, mark) {
            return out.push(Change {
                path: path.clone(),
                values: None,
                note: format!("{word} ({what})"),
            });
        }
    }
    if marked(v, "$hash") || marked(v, "$set") {
        return if added {
            settings(path, &Value::Null, v, out)
        } else {
            settings(path, v, &Value::Null, out)
        };
    }
    // An empty group ("$inputs" of nothing, no animation) says nothing.
    if v.as_object().is_some_and(Map::is_empty) {
        return;
    }
    let what = match v {
        Value::Object(o) => match o.get("$kind").and_then(Value::as_str) {
            Some(kind) => format!("{word} ({kind})"),
            None => word.into(),
        },
        v => format!("{word} ({})", short(v, 4)),
    };
    let values = (!v.is_object()).then(|| {
        if added {
            (Value::Null, v.clone())
        } else {
            (v.clone(), Value::Null)
        }
    });
    out.push(Change {
        path: path.clone(),
        values,
        note: what,
    });
}

fn settings_between(old: &Value, new: &Value) -> Vec<Change> {
    let mut out = Vec::new();
    settings(&mut Vec::new(), old, new, &mut out);
    out
}

/// The parts of an object's fingerprint compared setting by setting, and
/// whether they hold one value per element of the mesh.
const ASPECTS: &[(&str, bool)] = &[
    ("face_materials", true),
    ("uvs", true),
    ("vertex_groups", true),
    ("shape_keys", true),
    ("color_attributes", true),
    ("shading", true),
    ("attributes", true),
    ("modifier_settings", false),
    ("constraints", false),
    ("settings", false),
    ("cycles", false),
    ("pose", false),
    ("physics", false),
    ("particles", false),
    ("animation", false),
    ("custom_properties", false),
    ("mesh_custom_properties", false),
    ("mesh_animation", false),
    ("mesh_settings", false),
];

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
    // Where keys and drivers put an object is not an edit: the background
    // Blender has just evaluated them, this one may be on another frame.
    let animated = marked(old, "channels") && marked(new, "channels");
    let moved = !near(&old["matrix"], &new["matrix"]);
    if moved && !animated {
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
    let mut changes = Vec::new();
    if animated {
        for (k, x) in old["channels"].as_object().into_iter().flatten() {
            // Another rotation mode has another channel, and is told itself.
            if let Some(y) = new["channels"].get(k)
                && !near(x, y)
            {
                changes.push(Change {
                    path: vec![k.clone()],
                    values: Some((x.clone(), y.clone())),
                    note: arrow(x, y),
                });
            }
        }
        if !changes.is_empty() {
            changed.push("transform");
            details.extend(changes.iter().map(|c| format!("transform: {}", c.text())));
        }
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
    let mut flags = Vec::new();
    for flag in ["hide_viewport", "hide_render", "hidden"] {
        let (x, y) = (&old["visibility"][flag], &new["visibility"][flag]);
        if !same(x, y) {
            flags.push(format!("{flag} {} -> {}", show(x), show(y)));
        }
    }
    if !flags.is_empty() {
        changed.push("visibility");
        details.push(format!("visibility {}", flags.join(", ")));
    }
    // Added or removed elements change every layer that has a value for each.
    // Whether the user changed one too cannot be told: say so once.
    let resized = old["geometry"] != new["geometry"] && old["counts"] != new["counts"];
    let mut hidden = Vec::new();
    for (aspect, per_element) in ASPECTS {
        let mut found = Vec::new();
        settings(
            &mut Vec::new(),
            old.get(*aspect).unwrap_or(&Value::Null),
            new.get(*aspect).unwrap_or(&Value::Null),
            &mut found,
        );
        if resized && *per_element {
            let all = found.len();
            found.retain(|c| !c.note.starts_with("changed ("));
            if found.len() < all {
                hidden.push(*aspect);
            }
        }
        if found.is_empty() {
            continue;
        }
        changed.push(*aspect);
        let label = aspect.replace('_', " ");
        let mut notes: Vec<String> = found
            .iter()
            .take(MAX_NOTES)
            .map(|c| format!("{label}: {}", c.text()))
            .collect();
        if found.len() > MAX_NOTES {
            notes.push(format!("{label}: {} more", found.len() - MAX_NOTES));
        }
        details.extend(notes);
        changes.extend(found);
    }
    if !hidden.is_empty() {
        details.push(format!(
            "not compared separately, the mesh has other elements: {}",
            hidden.join(", ").replace('_', " ")
        ));
    }
    (!changed.is_empty()).then(|| Modified {
        object: name.to_string(),
        changed,
        details,
        changes,
        hidden,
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

/// Kind, type and name of a datablock key.
fn parts(key: &str) -> Option<(&str, &str, &str)> {
    let (kind, rest) = key.split_once('/')?;
    let (type_name, name) = rest.split_once('/')?;
    Some((kind, type_name, name))
}

/// The owner of something in a fingerprint, for people.
fn place(owner: &str) -> String {
    if let Some(object) = owner.strip_prefix("object/") {
        return format!("object {object}");
    }
    match parts(owner) {
        Some((kind, _, name)) => format!("{} {name}", noun(kind)),
        None => owner.to_string(),
    }
}

fn by<'a>(blocks: &'a Map<String, Value>, key: &str) -> Vec<&'a str> {
    blocks
        .get(key)
        .and_then(|b| b["by"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// What a datablock that only the scene has may stand in for.
struct Predecessor<'a> {
    /// Datablocks of the checkpoint, the most similar first; never empty.
    olds: Vec<&'a str>,
    /// How it differs from the first.
    changes: Vec<Change>,
    /// Whether it is where that one was, and nothing speaks for another.
    certain: bool,
}

/// Each owner's references: the place in the owner, and the datablock there.
fn held(blocks: &Map<String, Value>) -> BTreeMap<&str, Vec<(&str, &str)>> {
    let mut out: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for (key, block) in blocks {
        for place in block["at"].as_array().into_iter().flatten() {
            if let (Some(owner), Some(at)) = (place[0].as_str(), place[1].as_str()) {
                out.entry(owner).or_default().push((at, key));
            }
        }
    }
    out
}

/// The datablocks only the scene has, with those of the checkpoint that were
/// in their place (material slot, node, socket), so that a renamed or copied
/// one does not hide its other changes. A place can also have shifted, when a
/// slot was added or removed: then others are named too, as uncertain.
fn replacements<'a>(
    before: &'a Map<String, Value>,
    after: &'a Map<String, Value>,
) -> BTreeMap<&'a str, Predecessor<'a>> {
    let (was, now) = (held(before), held(after));
    let alike = |a: &str, b: &str| match (parts(a), parts(b)) {
        (Some(a), Some(b)) => (a.0, a.1) == (b.0, b.1),
        _ => false,
    };
    let changes =
        |old: &str, new: &str| settings_between(&before[old]["data"], &after[new]["data"]);
    let mut found: BTreeMap<&str, Predecessor> = BTreeMap::new();
    let mut open: Vec<&str> = after
        .keys()
        .map(String::as_str)
        .filter(|k| !before.contains_key(*k))
        .collect();
    // A replaced material leads on to the node group replaced inside it.
    loop {
        let left = open.len();
        open.retain(|&key| {
            let mut exact = BTreeSet::new();
            let mut loose = BTreeSet::new();
            let mut certain = true;
            for owner in by(after, key) {
                let (old_owner, sure) = match found.get(owner) {
                    Some(p) => (p.olds[0], p.certain),
                    None => (owner, true),
                };
                let of = |side: &BTreeMap<&'a str, Vec<(&'a str, &'a str)>>, owner: &str| {
                    let all = side.get(owner).into_iter().flatten().copied();
                    all.filter(|(_, k)| alike(k, key)).collect::<Vec<_>>()
                };
                let (olds, news) = (of(&was, old_owner), of(&now, owner));
                let at = |list: &[(&'a str, &'a str)], place: &str| {
                    list.iter().find(|(p, _)| *p == place).map(|(_, k)| *k)
                };
                let gone = |old: &str| news.iter().all(|(_, k)| *k != old);
                for (place, _) in news.iter().filter(|(_, k)| *k == key) {
                    let Some(old) = at(&olds, place) else {
                        // A new place: one that left its own may be here now,
                        // unless what took that place is more like it.
                        for (p, old) in olds.iter().filter(|(_, k)| gone(k)) {
                            let taken = at(&news, p).filter(|k| *k != key);
                            if taken.is_none_or(|by| {
                                before.contains_key(by)
                                    || changes(old, key).len() <= changes(old, by).len()
                            }) {
                                loose.insert(*old);
                            }
                        }
                        continue;
                    };
                    exact.insert(old);
                    certain &= sure;
                    // The old one only moved: this one was put before it.
                    certain &= !news
                        .iter()
                        .any(|(p, k)| *k == old && at(&olds, p) != Some(old));
                    // Others that left their place, or came to a new one.
                    for (p, k) in olds.iter().filter(|(_, k)| *k != old && gone(k)) {
                        let candidate = match at(&news, p) {
                            None => changes(k, key).len() <= changes(old, key).len(),
                            // Taken by one that moved here: the places shifted.
                            Some(by) => olds
                                .iter()
                                .any(|(q, o)| *o == by && q != p && at(&news, q) != Some(by)),
                        };
                        if candidate {
                            exact.insert(*k);
                        }
                    }
                    certain &= !news.iter().any(|(p, k)| {
                        *k != key
                            && !before.contains_key(*k)
                            && at(&olds, p).is_none()
                            && changes(old, k).len() <= changes(old, key).len()
                    });
                }
            }
            if exact.is_empty() {
                exact = loose;
                certain = false;
            }
            let mut ranked: Vec<(usize, &str, Vec<Change>)> = exact
                .into_iter()
                .map(|old| {
                    let c = changes(old, key);
                    (c.len(), old, c)
                })
                .collect();
            ranked.sort_by_key(|(n, old, _)| (*n, *old));
            if ranked.is_empty() {
                return true;
            }
            let olds: Vec<&str> = ranked.iter().map(|(_, old, _)| *old).collect();
            let changes = ranked.swap_remove(0).2;
            let certain = certain && olds.len() == 1;
            found.insert(
                key,
                Predecessor {
                    olds,
                    changes,
                    certain,
                },
            );
            false
        });
        if open.len() == left {
            return found;
        }
    }
}

/// The parts of object data as a fingerprint holds them, and as told.
const CONTENT: &[(&str, &str)] = &[
    ("face_materials", "face_materials"),
    ("uvs", "uvs"),
    ("vertex_groups", "vertex_groups"),
    ("shape_keys", "shape_keys"),
    ("color_attributes", "color_attributes"),
    ("shading", "shading"),
    ("attributes", "attributes"),
    ("mesh_custom_properties", "custom_properties"),
    ("mesh_animation", "animation"),
    ("mesh_settings", "settings"),
    ("data_materials", "materials"),
];

/// The content of object data on one side: read by itself when no object of
/// the scene uses it, else as an object that does reports it.
fn content<'a>(side: &'a Value, key: &str) -> Option<&'a Value> {
    side["spare"].get(key).or_else(|| {
        let mut objects = side["objects"].as_object()?.values();
        objects.find(|o| o["data_key"] == key)
    })
}

/// Vertex groups by number, for data whose group names one side cannot read.
/// That side does not see empty groups either.
fn numbered_groups(content: &Value) -> Value {
    let Some(names) = content["group_names"].as_array() else {
        return content["vertex_groups"].clone();
    };
    let groups = names.iter().enumerate().filter_map(|(i, name)| {
        let name = name.as_str()?;
        let held = content["vertex_groups"]
            .get(name)
            .or_else(|| content["vertex_groups"].get(format!("~{name}")))?;
        (held["note"] != "0 vertices").then(|| (format!("#{i}"), held.clone()))
    });
    Value::Object(groups.collect())
}

fn whole(note: &str) -> Vec<Change> {
    vec![Change {
        path: Vec::new(),
        values: None,
        note: note.into(),
    }]
}

/// Adds to `blocks` what differs in object data that no object of the scene
/// uses on one side or both; `before` and `after` are whole fingerprints.
fn diff_spare(before: &Value, after: &Value, blocks: &mut Vec<Block>) {
    let keys: BTreeSet<&String> = [before, after]
        .iter()
        .filter_map(|side| side["spare"].as_object())
        .flat_map(Map::keys)
        .collect();
    for key in keys {
        let Some((kind, type_name, name)) = parts(key) else {
            continue;
        };
        let changes = match (content(before, key), content(after, key)) {
            (Some(old), Some(new)) => {
                let mut out = Vec::new();
                let (a, b) = (&old["geometry"], &new["geometry"]);
                // None is what could not be read, and listed as such.
                if a != b && !a.is_null() && !b.is_null() {
                    out.push(Change {
                        path: vec!["geometry".into()],
                        values: None,
                        note: "changed".into(),
                    });
                }
                for (part, told) in CONTENT {
                    let (a, b) = if *part == "vertex_groups" {
                        (numbered_groups(old), numbered_groups(new))
                    } else {
                        (old[*part].clone(), new[*part].clone())
                    };
                    settings(&mut vec![told.to_string()], &a, &b, &mut out);
                }
                out
            }
            // Only meshes have no other list that tells this.
            (None, Some(_)) if kind == "meshes" => whole("added"),
            (Some(_), None) if kind == "meshes" => whole("removed"),
            _ => continue,
        };
        if changes.is_empty() {
            continue;
        }
        let same = |b: &&mut Block| {
            (b.kind.as_str(), b.type_name.as_str(), b.name.as_str()) == (kind, type_name, name)
        };
        if let Some(block) = blocks.iter_mut().find(same) {
            block.changes.extend(changes);
            continue;
        }
        let objects: Vec<String> = after["objects"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, o)| o["data_key"] == key.as_str())
            .map(|(n, _)| n.clone())
            .collect();
        let used_by = match after["blocks"].as_object() {
            Some(all) => users(all, key).1,
            None => Vec::new(),
        };
        blocks.push(Block {
            kind: kind.into(),
            type_name: type_name.into(),
            name: name.into(),
            replaces: None,
            may_replace: Vec::new(),
            unused: objects.is_empty() && used_by.is_empty(),
            changes,
            objects,
            used_by,
        });
    }
    sort_blocks(blocks);
}

fn sort_blocks(blocks: &mut [Block]) {
    let rank = |b: &Block| KINDS.iter().position(|(k, _)| *k == b.kind);
    blocks.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| (&a.name, &a.type_name).cmp(&(&b.name, &b.type_name)))
    });
}

/// The datablocks that differ, by kind, then name. One that only one side has
/// is told by whatever refers to it, or here when nothing does.
pub fn diff_blocks(before: &Map<String, Value>, after: &Map<String, Value>) -> Vec<Block> {
    let mut out = Vec::new();
    let mut push = |side: &Map<String, Value>, key: &str, olds: &[&str], certain, changes| {
        let Some((kind, type_name, name)) = parts(key) else {
            return;
        };
        let (objects, used_by, in_scene) = users(side, key);
        let mut names: Vec<String> = olds
            .iter()
            .filter_map(|old| parts(old).map(|(_, _, name)| name.into()))
            .collect();
        let replaces = if certain { names.pop() } else { None };
        out.push(Block {
            kind: kind.into(),
            type_name: type_name.into(),
            name: name.into(),
            replaces,
            may_replace: names,
            unused: objects.is_empty() && !in_scene,
            changes,
            objects,
            used_by,
        });
    };
    for (key, new) in after {
        if let Some(old) = before.get(key) {
            let changes = settings_between(&old["data"], &new["data"]);
            if !changes.is_empty() {
                push(after, key, &[], false, changes);
            }
        } else if by(after, key).is_empty() {
            push(after, key, &[], false, whole("added"));
        }
    }
    for (key, was) in replacements(before, after) {
        let mut changes = was.changes;
        if changes.is_empty() {
            changes = whole("no other difference");
        }
        push(after, key, &was.olds, was.certain, changes);
    }
    for key in before.keys() {
        if !after.contains_key(key) && by(before, key).is_empty() {
            push(before, key, &[], false, whole("removed"));
        }
    }
    sort_blocks(&mut out);
    out
}

/// The objects that reach `key`, what else refers to it directly, and whether
/// the scene's own settings reach it.
fn users(blocks: &Map<String, Value>, key: &str) -> (Vec<String>, Vec<String>, bool) {
    let mut objects = BTreeSet::new();
    let mut in_scene = false;
    let mut seen = BTreeSet::from([key]);
    let mut open = by(blocks, key);
    let mut direct: Vec<String> = open
        .iter()
        .filter(|u| !u.starts_with("object/"))
        .map(|u| place(u))
        .collect();
    direct.sort();
    while let Some(user) = open.pop() {
        if let Some(object) = user.strip_prefix("object/") {
            objects.insert(object.to_string());
        } else if user == "scene" {
            in_scene = true;
        } else if seen.insert(user) {
            open.extend(by(blocks, user));
        }
    }
    (objects.into_iter().collect(), direct, in_scene)
}

fn noun(kind: &str) -> &str {
    KINDS
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or(kind, |(_, n)| n)
}

/// Puts back what a fingerprint leaves out because many entries share it: the
/// object settings at their default, and the Cycles settings nobody has set.
fn restore_defaults(fingerprint: &mut Value, cycles: &Value) {
    fn fill(v: &mut Value, cycles: &Value) {
        if let Some(key) = v.get("$default").and_then(Value::as_str) {
            *v = cycles
                .get(key)
                .cloned()
                .unwrap_or_else(|| json!({"$unknown": 1}));
            return;
        }
        match v {
            Value::Object(o) => o.values_mut().for_each(|v| fill(v, cycles)),
            Value::Array(a) => a.iter_mut().for_each(|v| fill(v, cycles)),
            _ => {}
        }
    }
    let defaults = fingerprint["object_defaults"].take();
    if let (Some(objects), Some(defaults)) =
        (fingerprint["objects"].as_object_mut(), defaults.as_object())
    {
        for o in objects.values_mut() {
            if let Some(held) = o["settings"].as_object_mut() {
                for (k, v) in defaults {
                    held.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
        }
    }
    fill(fingerprint, cycles);
}

/// The sections of an entry's changes: the outermost name of each.
fn sections(changes: &[Change]) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for c in changes {
        let name = c.path.first().map_or("settings", String::as_str);
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

fn change_texts(changes: &[Change]) -> Vec<String> {
    let mut out: Vec<String> = changes.iter().take(MAX_NOTES).map(Change::text).collect();
    if changes.len() > MAX_NOTES {
        out.push(format!("{} more", changes.len() - MAX_NOTES));
    }
    out
}

/// What either side could not read, once for both.
fn gaps(checkpoint: &Value, scene: &Value, modified: &[Modified]) -> Vec<Gap> {
    let mut found: BTreeMap<[String; 3], &'static str> = BTreeMap::new();
    let mut settled = BTreeSet::new();
    for (side, list) in [("checkpoint", checkpoint), ("scene", scene)] {
        for gap in list.as_array().into_iter().flatten() {
            let text = |i: usize| gap[i].as_str().unwrap_or_default().to_string();
            let key = [place(&text(0)), text(1), text(2)];
            if gap[3] == true {
                settled.insert(key.clone());
            }
            found
                .entry(key)
                .and_modify(|s| *s = if *s == side { side } else { "both" })
                .or_insert(side);
        }
    }
    // Neither side can read these, which is all there is to know about them.
    found.retain(|key, side| *side != "both" || !settled.contains(key));
    for m in modified.iter().filter(|m| !m.hidden.is_empty()) {
        found.insert(
            [
                format!("object {}", m.object),
                m.hidden.join(", "),
                "the mesh has other elements".into(),
            ],
            "both",
        );
    }
    found
        .into_iter()
        .map(|([place, path, reason], side)| Gap {
            place,
            path,
            reason,
            side,
        })
        .collect()
}

/// "and N more" for a list cut to `shown` entries.
fn more(all: usize, shown: usize) -> String {
    match all.saturating_sub(shown) {
        0 => String::new(),
        n => format!(" and {n} more"),
    }
}

fn change_data(changes: &[Change]) -> Vec<Value> {
    changes.iter().take(MAX_DATA).map(Change::json).collect()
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

/// Fingerprints the scene of this Blender with FINGERPRINT_PY, until the cold
/// run begun at `started` has to stop.
fn fingerprint_here(
    py: Python<'_>,
    scene: &Bound<'_, PyAny>,
    started: std::time::Instant,
) -> PyResult<Value> {
    let ns = PyDict::new(py);
    py.import("builtins")?
        .getattr("exec")?
        .call1((FINGERPRINT_PY, &ns))?;
    let function = |name: &str| -> PyResult<Bound<'_, PyAny>> {
        Ok(ns
            .get_item(name)?
            .expect("the fingerprint script defines its functions"))
    };
    let check = PyCFunction::new_closure(py, None, None, move |_, _| match cold_stop(started) {
        Some(why) => Err(pyo3::exceptions::PyRuntimeError::new_err(why)),
        None => Ok(()),
    })?;
    let fp = function("_bmcp_fingerprint")?.call1((scene, check))?;
    let text: String = function("_bmcp_json")?.call1((fp,))?.extract()?;
    match serde_json::from_str(&text) {
        Ok(v @ Value::Object(_)) => Ok(v),
        _ => Err(pyo3::exceptions::PyValueError::new_err(
            "the scene fingerprint is not a JSON object",
        )),
    }
}

/// The background Blender's script as one short expression: Windows limits a
/// command line to 32767 characters, less than the script itself.
fn packed(py: Python<'_>, script: &str) -> PyResult<String> {
    let bytes = py
        .import("zlib")?
        .call_method1("compress", (script.as_bytes(), 9))?;
    let text: String = py
        .import("base64")?
        .call_method1("b64encode", (bytes,))?
        .call_method0("decode")?
        .extract()?;
    Ok(format!(
        "import zlib, base64\nexec(zlib.decompress(base64.b64decode('{text}')).decode(), globals())\n"
    ))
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
    let probe = format!(
        "{FINGERPRINT_PY}\n{DEFAULTS_PY}\n_s = bpy.data.scenes.get({}) or bpy.context.scene\n_r = {{'scene': _s.name, **_bmcp_fingerprint(_s)}}\n_r['cycles_defaults'] = _bmcp_defaults()\nprint('BMCP_DIFF ' + _bmcp_json(_r))\n",
        serde_json::to_string(&scene_name).expect("a string serialises")
    );
    let probe = packed(py, &probe).map_err(|e| {
        invalid(format!(
            "cannot prepare the checkpoint reader: {}",
            describe(py, &e)
        ))
    })?;
    let mut here = Value::Null;
    let mut failed = false;
    let report = cold_run_beside(py, &path, &probe, "BMCP_DIFF ", |started| {
        here = fingerprint_here(py, &scene, started).map_err(|e| {
            failed = true;
            cold_stop(started)
                .unwrap_or_else(|| format!("cannot fingerprint the scene: {}", describe(py, &e)))
        })?;
        Ok(())
    });
    let mut report = report.map_err(|e| {
        invalid(if failed {
            e
        } else {
            format!("cannot read the checkpoint {path}: {e}")
        })
    })?;
    let cycles = report["cycles_defaults"].take();
    restore_defaults(&mut here, &cycles);
    restore_defaults(&mut report, &cycles);
    let (Some(there), Some(there_blocks)) =
        (report["objects"].as_object(), report["blocks"].as_object())
    else {
        return Err(invalid("the checkpoint Blender did not report its objects"));
    };
    let (Some(now), Some(now_blocks)) = (here["objects"].as_object(), here["blocks"].as_object())
    else {
        return Err(invalid("the scene fingerprint has no objects"));
    };
    let other_scene = report["scene"].as_str().unwrap_or("?").to_string();
    let same_frame = same(&report["frame"], &here["frame"]);
    let d = diff(there, now);
    let mut blocks = diff_blocks(there_blocks, now_blocks);
    diff_spare(&report, &here, &mut blocks);
    let scene_changes = settings_between(&report["scene_settings"], &here["scene_settings"]);
    let mut incomplete = gaps(&report["incomplete"], &here["incomplete"], &d.modified);
    if other_scene != scene_name {
        incomplete.push(Gap {
            place: "scene".into(),
            path: String::new(),
            reason: format!("the checkpoint has no scene '{scene_name}'"),
            side: "checkpoint",
        });
    }
    let mut lines = vec![format!(
        "Scene '{scene_name}' against checkpoint {path} (scene '{other_scene}', read in {} s): {} modified, {} added, {} removed, {} unchanged.",
        report["seconds"],
        d.modified.len(),
        d.added.len(),
        d.removed.len(),
        d.unchanged
    )];
    if !blocks.is_empty() || !scene_changes.is_empty() {
        lines[0].push_str(&format!(
            " Also changed: {} shared datablock(s), {} scene setting(s).",
            blocks.len(),
            scene_changes.len()
        ));
    }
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
        format!("{}{}", shown.join(", "), more(names.len(), shown.len()))
    };
    if !d.added.is_empty() {
        lines.push(format!("added: {}", list(&d.added)));
    }
    if !d.removed.is_empty() {
        lines.push(format!("removed: {}", list(&d.removed)));
    }
    for (kind, noun) in KINDS {
        let found: Vec<&Block> = blocks.iter().filter(|b| b.kind == *kind).collect();
        for b in found.iter().take(MAX_LINES) {
            let users: &[String] = if b.objects.is_empty() {
                &b.used_by
            } else {
                &b.objects
            };
            let shown = &users[..users.len().min(MAX_USERS)];
            let used = if b.unused {
                "not used in this scene".to_string()
            } else {
                format!(
                    "used by {}{}",
                    shown.join(", "),
                    more(users.len(), shown.len())
                )
            };
            let replaces = match &b.replaces {
                Some(old) => format!(" (in place of {old})"),
                None if b.may_replace.is_empty() => String::new(),
                None => format!(
                    " (predecessor not certain: {}{}; compared with {})",
                    b.may_replace[..b.may_replace.len().min(MAX_USERS)].join(" or "),
                    more(b.may_replace.len(), MAX_USERS),
                    b.may_replace[0]
                ),
            };
            lines.push(format!(
                "{noun} {}{replaces}: {} [{used}]",
                b.name,
                change_texts(&b.changes).join("; "),
            ));
        }
        if found.len() > MAX_LINES {
            lines.push(format!(
                "... {} more under {kind} in the structured result",
                found.len() - MAX_LINES
            ));
        }
    }
    if !scene_changes.is_empty() {
        lines.push(format!(
            "scene settings: {}",
            change_texts(&scene_changes).join("; ")
        ));
    }
    let objects_match = d.modified.is_empty() && d.added.is_empty() && d.removed.is_empty();
    let no_change = objects_match && blocks.is_empty() && scene_changes.is_empty();
    let identical = no_change && incomplete.is_empty();
    if identical {
        lines.push("No object differs, and no other setting that is compared.".into());
    } else if no_change {
        lines.push("No difference found, but not everything could be read.".into());
    }
    if !incomplete.is_empty() {
        let shown: Vec<String> = incomplete
            .iter()
            .take(MAX_NOTES)
            .map(|g| {
                let gap = if g.path.is_empty() { "" } else { " " };
                format!(
                    "{}{gap}{} ({})",
                    g.place,
                    clip(&g.path, 160),
                    clip(&g.reason, 160)
                )
            })
            .collect();
        lines.push(format!(
            "Incomplete: {} place(s) not compared, check them by hand: {}{}.",
            incomplete.len(),
            shown.join("; "),
            more(incomplete.len(), shown.len())
        ));
    }
    lines.push(format!("Not compared: {}.", NOT_COMPARED.join("; ")));
    if !same_frame {
        lines.push(format!(
            "Note: the scene is on frame {}, the checkpoint on frame {}.",
            short(&here["frame"], 6),
            short(&report["frame"], 6)
        ));
    }
    let unsaved: Vec<String> = here["unsaved_images"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str().map(String::from))
        .collect();
    if !unsaved.is_empty() {
        lines.push(format!(
            "Note: painted or generated pixels not saved yet in {}.",
            list(&unsaved)
        ));
    }
    let open = editing(now);
    if !open.is_empty() {
        lines.push(format!(
            "Note: {} in edit mode: compared as last stored, without the edits still open (leave edit mode to include them).",
            list(&open)
        ));
    }
    let modified: Vec<Value> = d
        .modified
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let mut entry = json!({"object": m.object, "changed": m.changed, "details": m.details,
                       "change_count": m.changes.len(), "not_compared_separately": m.hidden});
            // The details of every object are there; both forms only for the first.
            if i < MAX_LINES {
                entry["changes"] = change_data(&m.changes).into();
            }
            entry
        })
        .collect();
    let mut data = json!({
        "path": path,
        "scene": scene_name,
        "checkpoint_scene": other_scene,
        "seconds": report["seconds"],
        "added": d.added,
        "removed": d.removed,
        "modified": modified,
        "unchanged": d.unchanged,
        "editing": open,
        "scene_settings": {
            "changed": sections(&scene_changes),
            "details": change_texts(&scene_changes),
            "changes": change_data(&scene_changes),
            "change_count": scene_changes.len(),
        },
        "identical": identical,
        "incomplete": incomplete
            .iter()
            .take(MAX_DATA)
            .map(|g| json!({"where": g.place, "path": g.path, "reason": g.reason, "side": g.side}))
            .collect::<Vec<_>>(),
        "incomplete_count": incomplete.len(),
        "unsaved_images": unsaved,
        "not_compared": NOT_COMPARED,
    });
    for (kind, _) in KINDS {
        data[*kind] = blocks
            .iter()
            .filter(|b| b.kind == *kind)
            .map(|b| {
                json!({
                    "name": b.name,
                    "type": b.type_name,
                    "replaces": b.replaces,
                    "may_replace": b.may_replace,
                    "unused": b.unused,
                    "changed": sections(&b.changes),
                    "details": change_texts(&b.changes),
                    "changes": change_data(&b.changes),
                    "change_count": b.changes.len(),
                    "objects": b.objects.iter().take(MAX_DATA).collect::<Vec<_>>(),
                    "object_count": b.objects.len(),
                    "used_by": b.used_by.iter().take(MAX_DATA).collect::<Vec<_>>(),
                    "used_by_count": b.used_by.len(),
                })
            })
            .collect();
    }
    Ok(Reply {
        text: lines.join("\n"),
        data: Some(data),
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
            ".pixels",
            "evaluated_",
            "setattr",
            ".new(",
            "do_create=True",
        ] {
            assert!(!FINGERPRINT_PY.contains(write), "{write}");
        }
    }

    fn lines(old: Value, new: Value) -> Vec<String> {
        settings_between(&old, &new)
            .iter()
            .map(Change::text)
            .collect()
    }

    #[test]
    fn settings_name_their_path_and_both_values() {
        let old = json!({"$nodes": {"Principled": {"$kind": "BSDF", "$inputs": {
            "Base Color": [0.8, 0.8, 0.8, 1.0], "Roughness": 0.5}}}});
        let mut new = old.clone();
        new["$nodes"]["Principled"]["$inputs"]["Base Color"] = json!([1.0, 0.0, 0.0, 1.0]);
        let found = settings_between(&old, &new);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, ["Principled", "Base Color"]);
        assert_eq!(
            found[0].text(),
            "Principled > Base Color (0.8, 0.8, 0.8, 1) -> (1, 0, 0, 1)"
        );
        assert_eq!(found[0].json()["new"], json!([1.0, 0.0, 0.0, 1.0]));
        assert_eq!(sections(&found), ["Principled"]);
    }

    #[test]
    fn float_noise_is_no_change_but_whole_numbers_are_exact() {
        assert!(lines(json!({"lens": 50.0}), json!({"lens": 50.000_003})).is_empty());
        assert!(lines(json!({"v": [0.0, 1.0]}), json!({"v": [1e-7, 1.0]})).is_empty());
        assert_eq!(
            lines(json!({"seed": 1_000_000}), json!({"seed": 1_000_001})),
            ["seed 1000000 -> 1000001"]
        );
        // Small and large values that differ, however the text rounds them.
        assert_eq!(
            lines(json!({"d": 0.0002}), json!({"d": 0.0003})),
            ["d 0.0002 -> 0.0003"]
        );
        assert_eq!(
            lines(json!({"e": 1000.0}), json!({"e": 1000.1})),
            ["e 1000 -> 1000.1"]
        );
    }

    #[test]
    fn links_nodes_and_long_data_are_told_as_added_or_removed() {
        let old = json!({"links": {"$set": ["A -> B"]},
            "$nodes": {"A": {"$kind": "Noise", "$inputs": {}}},
            "keys": {"$hash": "1", "note": "2 keys"}});
        let new = json!({"links": {"$set": ["C -> B"]},
            "$nodes": {"C": {"$kind": "Voronoi", "$inputs": {}}},
            "keys": {"$hash": "2", "note": "3 keys"}});
        assert_eq!(
            lines(old, new),
            [
                "links added: C -> B",
                "links removed: A -> B",
                "A removed (Noise)",
                "C added (Voronoi)",
                "keys changed (2 keys -> 3 keys)",
            ]
        );
        assert_eq!(
            lines(
                json!({"flags": {}}),
                json!({"flags": {"Set": {"$set": ["holdout"], "noun": "flag"}}})
            ),
            ["flags > Set flag added: holdout"]
        );
    }

    #[test]
    fn another_type_is_one_change() {
        // A light keeps the settings both types have; a node is just another.
        assert_eq!(
            lines(
                json!({"type": "POINT", "energy": 10.0, "radius": 1.0}),
                json!({"type": "AREA", "energy": 20.0, "size": 1.0})
            ),
            ["type POINT -> AREA", "energy 10 -> 20"]
        );
        assert_eq!(
            lines(
                json!({"N": {"$kind": "Noise", "Scale": 1.0}}),
                json!({"N": {"$kind": "Wave", "Scale": 2.0}})
            ),
            ["N type Noise -> Wave"]
        );
    }

    #[test]
    fn what_cannot_be_compared_is_not_a_change() {
        for skipped in [json!({"$unknown": 1}), json!({"$animated": 1})] {
            assert!(lines(json!({"v": 1.0}), json!({"v": skipped})).is_empty());
        }
        // One animated channel leaves the others compared.
        let turn = |y: f64| json!({"rotation": [{"$animated": 1}, y, 0.0]});
        assert!(lines(turn(0.0), turn(0.0)).is_empty());
        assert_eq!(
            lines(turn(0.0), turn(1.0)),
            ["rotation (animated, 0, 0) -> (animated, 1, 0)"]
        );
        // Empty groups come and go without an edit.
        assert!(lines(json!({}), json!({"animation": {}})).is_empty());
    }

    #[test]
    fn a_file_path_is_the_same_as_stored_or_as_resolved() {
        let file = |raw: &str, full: &str| json!({"file": {"$path": [raw, full]}});
        assert!(lines(file("//a.png", "c:/x/a.png"), file("//a.png", "c:/y/a.png")).is_empty());
        assert!(
            lines(
                file("//a.png", "c:/x/a.png"),
                file("//../x/a.png", "c:/x/a.png")
            )
            .is_empty()
        );
        assert_eq!(
            lines(file("//a.png", "c:/x/a.png"), file("//b.png", "c:/x/b.png")),
            ["file //a.png -> //b.png"]
        );
    }

    #[test]
    fn a_shared_datablock_is_reported_once_with_the_objects_that_reach_it() {
        let blocks = |amount: f64| {
            let v = json!({
                "materials/Material/Wood": {"data": {}, "by": ["object/Chair", "object/Table"]},
                "node_groups/NodeTree/Outer":
                    {"data": {}, "by": ["materials/Material/Wood", "node_groups/NodeTree/Inner"]},
                "node_groups/NodeTree/Inner":
                    {"data": {"Amount": amount}, "by": ["node_groups/NodeTree/Outer"]},
                "worlds/World/Sky": {"data": {}, "by": ["scene"]},
            });
            v.as_object().unwrap().clone()
        };
        assert!(diff_blocks(&blocks(1.0), &blocks(1.0)).is_empty());
        let found = diff_blocks(&blocks(1.0), &blocks(2.0));
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].kind.as_str(), found[0].name.as_str()),
            ("node_groups", "Inner")
        );
        assert_eq!(found[0].objects, ["Chair", "Table"]);
        assert_eq!(found[0].used_by, ["node group Outer"]);
        // One that only one side uses is told by what refers to it.
        let mut fewer = blocks(1.0);
        fewer.remove("materials/Material/Wood");
        assert!(diff_blocks(&fewer, &blocks(1.0)).is_empty());
    }

    #[test]
    fn defaults_are_put_back_before_comparing() {
        let mut fp = json!({
            "object_defaults": {"pass_index": 0, "color": [1.0]},
            "objects": {"A": {"settings": {"pass_index": 3}}},
            "blocks": {"lights/L": {"data": {"$cycles": {"cycles": {"$default": "Light.cycles"}}}},
                       "lights/M": {"data": {"cycles": {"$default": "Light.other"}}}},
        });
        restore_defaults(&mut fp, &json!({"Light.cycles": {"max_bounces": 1024}}));
        assert_eq!(
            fp["objects"]["A"]["settings"],
            json!({"pass_index": 3, "color": [1.0]})
        );
        assert_eq!(
            fp["blocks"]["lights/L"]["data"]["$cycles"]["cycles"],
            json!({"max_bounces": 1024})
        );
        assert_eq!(
            fp["blocks"]["lights/M"]["data"]["cycles"],
            json!({"$unknown": 1})
        );
    }

    #[test]
    fn new_elements_do_not_report_every_layer_again() {
        let layers = |hash: &str| json!({"UVMap": {"$hash": hash, "note": "n"}});
        let mut old = object("aa", 0.0);
        old["uvs"] = layers("1");
        let mut new = object("bb", 0.0);
        new["uvs"] = layers("2");
        let both = |a: &Value, b: &Value| compare("Cube", a, b).unwrap().changed;
        assert_eq!(both(&old, &new), ["geometry", "uvs"]);
        new["counts"] = json!([9, 7]);
        assert_eq!(both(&old, &new), ["geometry"]);
        // A layer that is gone is still told.
        new["uvs"] = json!({});
        assert_eq!(both(&old, &new), ["geometry", "uvs"]);
    }

    #[test]
    fn an_animated_object_is_compared_by_its_free_channels() {
        let at = |x: f64, turn: f64| {
            let mut o = object("aa", x);
            o["channels"] = json!({"location": [{"$animated": 1}, 0.0, 0.0],
                                   "rotation_euler": [turn, 0.0, 0.0]});
            o
        };
        assert_eq!(compare("Cube", &at(0.0, 0.0), &at(5.0, 0.0)), None);
        let m = compare("Cube", &at(0.0, 0.0), &at(5.0, 1.0)).unwrap();
        assert_eq!(m.changed, ["transform"]);
        assert_eq!(
            m.details,
            ["transform: rotation_euler (0, 0, 0) -> (1, 0, 0)"]
        );
    }

    #[test]
    fn long_lists_of_changes_are_cut() {
        let many = |v: f64| -> Value {
            let all: Map<String, Value> =
                (0..200).map(|i| (format!("s{i:03}"), json!(v))).collect();
            Value::Object(all)
        };
        let found = settings_between(&many(0.0), &many(1.0));
        assert_eq!(found.len(), 200);
        assert_eq!(change_data(&found).len(), MAX_DATA);
        let text = change_texts(&found);
        assert_eq!(text.len(), MAX_NOTES + 1);
        assert_eq!(text[MAX_NOTES], "188 more");
        let long = arrow(&json!("x".repeat(500)), &json!("y"));
        assert!(long.len() < 100, "{long}");
    }

    #[test]
    fn what_only_one_side_has_is_a_change_even_if_it_cannot_be_read() {
        let node = |mark: &str| json!({"$nodes": {"Mine": {mark: 1}}});
        assert_eq!(
            lines(json!({"$nodes": {}}), node("$unknown")),
            ["Mine added (cannot be read)"]
        );
        assert_eq!(
            lines(node("$animated"), json!({"$nodes": {}})),
            ["Mine removed (animated)"]
        );
        // On both sides it is no change: the gap is listed instead.
        assert!(
            lines(
                node("$unknown"),
                json!({"$nodes": {"Mine": {"$kind": "A"}}})
            )
            .is_empty()
        );
    }

    #[test]
    fn gaps_of_both_sides_are_told_once() {
        let here = json!([
            ["materials/Material/a/b", "nodes", "r"],
            ["scene", "x", "r"],
            ["scene", "menu", "r", true],
            ["scene", "engine", "r", true],
        ]);
        let there = json!([
            ["materials/Material/a/b", "nodes", "r"],
            ["object/O", "y", "r"],
            ["scene", "menu", "r", true],
        ]);
        let found: Vec<(String, &str)> = gaps(&there, &here, &[])
            .into_iter()
            .map(|g| (g.place, g.side))
            .collect();
        assert_eq!(
            found,
            [
                ("material a/b".to_string(), "both"),
                ("object O".to_string(), "checkpoint"),
                // The engine, that the checkpoint does offer, and x.
                ("scene".to_string(), "scene"),
                ("scene".to_string(), "scene"),
            ]
        );
    }

    #[test]
    fn only_the_order_of_shared_names_counts() {
        let stack = |names: &[&str]| json!({"$order": names});
        assert!(lines(stack(&["a", "b"]), stack(&["a", "x", "b"])).is_empty());
        assert!(lines(stack(&["a", "b", "c"]), stack(&["a", "c"])).is_empty());
        assert_eq!(
            lines(stack(&["a", "b"]), stack(&["b", "a"])),
            ["order (a, b) -> (b, a)"]
        );
    }

    #[test]
    fn user_names_lose_their_escape_in_the_path() {
        assert_eq!(
            lines(
                json!({"~$hash": 1, "~~x": 1}),
                json!({"~$hash": 2, "~~x": 2})
            ),
            ["$hash 1 -> 2", "~x 1 -> 2"]
        );
    }

    #[test]
    fn a_datablock_in_place_of_another_is_compared_with_it() {
        let side = |material: &str, group: &str, amount: f64, extra: &[&str]| {
            let mut v = json!({
                format!("materials/Material/{material}"):
                    {"data": {"Rough": amount}, "by": ["object/Hut"], "at": [["object/Hut", "material_slots[0]"]]},
                format!("node_groups/NodeTree/{group}"):
                    {"data": {"Gain": amount}, "by": [format!("materials/Material/{material}")],
                     "at": [[format!("materials/Material/{material}"), "nodes[0]"]]},
            });
            for name in extra {
                v[format!("materials/Material/{name}")] = json!({"data": {}, "by": []});
            }
            v.as_object().unwrap().clone()
        };
        let old = side("Thatch", "Noise", 1.0, &["Gone"]);
        let found = diff_blocks(&old, &side("Reed", "Fine", 2.0, &["New"]));
        let told: Vec<(&str, Option<&str>, String, bool)> = found
            .iter()
            .map(|b| {
                (
                    b.name.as_str(),
                    b.replaces.as_deref(),
                    b.changes[0].text(),
                    b.unused,
                )
            })
            .collect();
        assert_eq!(
            told,
            [
                ("Gone", None, "removed".to_string(), true),
                ("New", None, "added".to_string(), true),
                ("Reed", Some("Thatch"), "Rough 1 -> 2".to_string(), false),
                ("Fine", Some("Noise"), "Gain 1 -> 2".to_string(), false),
            ]
        );
        let renamed = diff_blocks(&old, &side("Reed", "Noise", 1.0, &["Gone"]));
        assert_eq!(renamed.len(), 1);
        assert_eq!(renamed[0].changes[0].text(), "no other difference");
    }

    #[test]
    fn a_transform_that_is_not_a_number_compares_by_name() {
        let at = |v: Value| {
            let mut o = object("aa", 0.0);
            o["matrix"][3] = v;
            o
        };
        assert_eq!(compare("Cube", &at(json!("nan")), &at(json!("nan"))), None);
        let m = compare("Cube", &at(json!(1.0)), &at(json!("nan"))).unwrap();
        assert_eq!(m.changed, ["transform"]);
    }

    /// Materials in the slots of one object, each with one setting.
    fn slots(held: &[Option<(&str, f64)>]) -> Map<String, Value> {
        let mut out = Map::new();
        for (i, slot) in held.iter().enumerate() {
            if let Some((name, rough)) = slot {
                let entry = out
                    .entry(format!("materials/Material/{name}"))
                    .or_insert_with(
                        || json!({"data": {"Rough": rough}, "by": ["object/Hut"], "at": []}),
                    );
                let at = json!(["object/Hut", format!("material_slots[{i}]")]);
                entry["at"].as_array_mut().unwrap().push(at);
            }
        }
        out
    }

    #[test]
    fn a_predecessor_is_named_by_its_place_or_as_uncertain() {
        let told = |old: &[Option<(&str, f64)>], new: &[Option<(&str, f64)>]| -> Vec<String> {
            diff_blocks(&slots(old), &slots(new))
                .iter()
                .map(|b| match &b.replaces {
                    Some(was) => format!("{} replaces {was}", b.name),
                    None => format!("{} maybe {}", b.name, b.may_replace.join("|")),
                })
                .collect()
        };
        let (a, b) = (Some(("A", 1.0)), Some(("B", 1.0)));
        let (c, d) = (Some(("C", 1.0)), Some(("D", 2.0)));
        assert_eq!(told(&[a, b], &[c, d]), ["C replaces A", "D replaces B"]);
        assert_eq!(told(&[a, b], &[a, d]), ["D replaces B"]);
        // One of two slots with the same material.
        assert_eq!(told(&[a, a], &[a, d]), ["D replaces A"]);
        // A slot more at the end, with something less like A than C is.
        assert_eq!(told(&[a], &[c, d]), ["C replaces A"]);
        // The slot before was removed, or one was put in: places shifted.
        assert_eq!(told(&[a, b], &[d]), ["D maybe A|B"]);
        assert_eq!(told(&[a], &[d, a]), ["D maybe A"]);
        assert_eq!(told(&[a], &[d, c]), ["C maybe A", "D maybe A"]);
        assert_eq!(
            told(&[a, b], &[None, None, c, d]),
            ["C maybe A|B", "D maybe A|B"]
        );
        // The first slot removed, B renamed to D and edited, C moved up; also
        // when D has come to look just like A.
        let (b, c) = (Some(("B", 0.2)), Some(("C", 0.7)));
        assert_eq!(told(&[a, b, c], &[d, c]), ["D maybe A|B"]);
        let like_a = Some(("D", 1.0));
        assert_eq!(told(&[a, b, c], &[like_a, c]), ["D maybe A|B"]);
        // One already there put in B's place as well has not moved: no shift.
        assert_eq!(told(&[a, b, c], &[d, c, c]), ["D replaces A"]);
        // Nor has one that only something else used before.
        let mut before = slots(&[a, b]);
        before.insert(
            "materials/Material/C".into(),
            json!({"data": {"Rough": 0.7}, "by": ["object/Shed"],
                   "at": [["object/Shed", "material_slots[0]"]]}),
        );
        let found = diff_blocks(&before, &slots(&[d, c]));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].replaces.as_deref(), Some("A"));
    }

    #[test]
    fn unused_data_is_compared_with_its_used_self() {
        let mesh = |geometry: &str, groups: Value, names: Value| {
            json!({"geometry": geometry, "vertex_groups": groups, "group_names": names,
                   "data_key": "meshes/Mesh/M"})
        };
        let held = json!({"$hash": "1", "note": "2 vertices"});
        let empty = json!({"$hash": "0", "note": "0 vertices"});
        let spare = |geometry: &str| {
            json!({"objects": {}, "blocks": {}, "spare": {
                "meshes/Mesh/M": mesh(geometry, json!({"#1": held}), Value::Null)}})
        };
        let used = json!({"spare": {}, "blocks": {}, "objects": {"O":
            mesh("aa", json!({"Arm": empty, "~type": held}), json!(["Arm", "type"]))}});
        let none = json!({"objects": {}, "blocks": {}, "spare": {}});
        let told = |old: &Value, new: &Value| -> Vec<(String, Vec<String>, bool)> {
            let mut out = Vec::new();
            diff_spare(old, new, &mut out);
            out.iter()
                .map(|b| (b.changes[0].text(), b.objects.clone(), b.unused))
                .collect()
        };
        assert!(told(&used, &spare("aa")).is_empty());
        assert!(told(&spare("aa"), &used).is_empty());
        let changed = "geometry changed".to_string();
        assert_eq!(told(&used, &spare("bb")), [(changed.clone(), vec![], true)]);
        assert_eq!(
            told(&spare("bb"), &used),
            [(changed, vec!["O".to_string()], false)]
        );
        assert_eq!(told(&none, &spare("aa"))[0].0, "added");
        assert_eq!(told(&spare("aa"), &none)[0].0, "removed");
    }
}
