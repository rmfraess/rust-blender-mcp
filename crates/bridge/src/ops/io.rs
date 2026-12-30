//! Files: export with engine presets, import, open/save, undo.

use super::stat;
use super::util::{ensure_collection, select_only, update};
use crate::error::{OpErr, OpResult, describe, invalid};
use crate::lookup::glob;
use crate::px::{Obj, Px, Saved, bpy, json_to_py};
use crate::{ctx, kwargs, lookup, snapshot};
use bmcp_proto::{ExportArgs, ExportPreset, FileAction, FileArgs, ImportArgs, Reply, UndoArgs};
use pyo3::exceptions::PyKeyboardInterrupt;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::ffi::CStr;
use std::io::Read;
use std::path::{Path, PathBuf};

struct Exporter {
    op: &'static str,
    /// Keyword that restricts the export to the selection.
    selection: &'static str,
    base: Value,
}

fn exporter(ext: &str) -> Option<Exporter> {
    let e = |op, selection, base| {
        Some(Exporter {
            op,
            selection,
            base,
        })
    };
    match ext {
        "glb" => e(
            "export_scene.gltf",
            "use_selection",
            json!({"export_format": "GLB", "export_apply": true, "use_active_scene": true}),
        ),
        "gltf" => e(
            "export_scene.gltf",
            "use_selection",
            json!({"export_format": "GLTF_SEPARATE", "export_apply": true, "use_active_scene": true}),
        ),
        "fbx" => e(
            "export_scene.fbx",
            "use_selection",
            json!({"use_mesh_modifiers": true, "add_leaf_bones": false, "use_active_collection": false}),
        ),
        "obj" => e(
            "wm.obj_export",
            "export_selected_objects",
            json!({"apply_modifiers": true}),
        ),
        "stl" => e(
            "wm.stl_export",
            "export_selected_objects",
            json!({"apply_modifiers": true}),
        ),
        "ply" => e(
            "wm.ply_export",
            "export_selected_objects",
            json!({"apply_modifiers": true}),
        ),
        "usd" | "usdc" | "usda" | "usdz" => e("wm.usd_export", "selected_objects_only", json!({})),
        "abc" => e("wm.alembic_export", "selected", json!({})),
        _ => None,
    }
}

/// Objects an exporter leaves out on its own: those hidden in the viewport
/// or from renders, depending on what it evaluates (OBJ follows the
/// viewport; STL, PLY, USD and Alembic follow renders), and, in every
/// format but glTF, those in collections the view layer excludes. Measured
/// on Blender 5.3 with each exporter's evaluation mode.
fn skips(ext: &str, kw: &Map<String, Value>) -> (Option<&'static str>, bool) {
    let mode = |k: &str| kw.get(k).and_then(Value::as_str).unwrap_or_default();
    match ext {
        "glb" | "gltf" => (None, false),
        "fbx" => (None, true),
        "obj" if mode("export_eval_mode") == "DAG_EVAL_RENDER" => (Some("render"), true),
        "obj" => (Some("viewport"), true),
        "usd" | "usdc" | "usda" | "usdz" | "abc" if mode("evaluation_mode") == "VIEWPORT" => {
            (Some("viewport"), true)
        }
        _ => (Some("render"), true),
    }
}

/// "OBJ leaves out 2 object(s): A (hidden in the viewport), B (...)."
fn left_out_note(ext: &str, left_out: &[(String, String)]) -> String {
    const SHOWN: usize = 10;
    let mut names: Vec<String> = left_out
        .iter()
        .take(SHOWN)
        .map(|(name, why)| format!("{name} ({why})"))
        .collect();
    if left_out.len() > SHOWN {
        names.push(format!("{} more", left_out.len() - SHOWN));
    }
    format!(
        "{} leaves out {} object(s): {}.",
        ext.to_uppercase(),
        left_out.len(),
        names.join(", ")
    )
}

fn importer(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "glb" | "gltf" => "import_scene.gltf",
        "fbx" => "import_scene.fbx",
        "obj" => "wm.obj_import",
        "stl" => "wm.stl_import",
        "ply" => "wm.ply_import",
        "usd" | "usdc" | "usda" | "usdz" => "wm.usd_import",
        "abc" => "wm.alembic_import",
        "svg" => "import_curve.svg",
        _ => return None,
    })
}

/// Format and operator settings for each destination.
fn preset(p: ExportPreset, unit_scale: f64) -> (&'static str, Value) {
    let rigs = json!(["MESH", "ARMATURE", "EMPTY"]);
    match p {
        ExportPreset::Unity => (
            "fbx",
            json!({"apply_scale_options": "FBX_SCALE_ALL", "axis_forward": "-Z", "axis_up": "Y", "bake_space_transform": true, "object_types": rigs}),
        ),
        ExportPreset::Unreal => (
            "fbx",
            json!({"mesh_smooth_type": "FACE", "object_types": rigs}),
        ),
        ExportPreset::Godot => ("glb", json!({"export_apply": true})),
        ExportPreset::Web => (
            "glb",
            json!({"export_apply": true, "export_draco_mesh_compression_enable": true}),
        ),
        // Slicers read STL numbers as millimetres.
        ExportPreset::Print => ("stl", json!({"global_scale": 1000.0 * unit_scale})),
    }
}

fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Builds operator keyword arguments, keeping only what this Blender's
/// operator accepts. Unknown keys from the caller are an error; unknown keys
/// from a preset are dropped (operators change between versions).
pub(crate) fn op_kwargs<'py>(
    py: Python<'py>,
    op: &Obj<'py>,
    preset: &Map<String, Value>,
    user: &Map<String, Value>,
) -> Result<Bound<'py, PyDict>, OpErr> {
    let props = op.call_method0("get_rna_type")?.g("properties")?;
    let kw = PyDict::new(py);
    for (source, strict) in [(preset, false), (user, true)] {
        for (k, v) in source {
            let prop = props.call_method1("get", (k.as_str(),))?;
            if prop.is_none() {
                if strict {
                    let known: Vec<String> = props
                        .each()?
                        .iter()
                        .filter_map(|p| p.string("identifier").ok())
                        .filter(|i| i != "rna_type")
                        .collect();
                    return Err(invalid(format!(
                        "the operator has no option '{k}'. Options: {}",
                        known.join(", ")
                    )));
                }
                continue;
            }
            let value =
                if v.is_array() && prop.string("type")? == "ENUM" && prop.b("is_enum_flag")? {
                    py.import("builtins")?
                        .getattr("set")?
                        .call1((json_to_py(py, v)?,))?
                } else {
                    json_to_py(py, v)?
                };
            kw.set_item(k, value)?;
        }
    }
    Ok(kw)
}

pub(crate) fn call_op<'py>(
    py: Python<'py>,
    path: &str,
    kw: &Bound<'py, PyDict>,
) -> Result<(), OpErr> {
    let op = bpy(py)?.g("ops")?.path(path)?;
    let result = op
        .call((), Some(kw))
        .map_err(|e| invalid(format!("bpy.ops.{path} failed: {}", describe(py, &e))))?;
    let finished = result.contains("FINISHED").unwrap_or(false);
    if !finished {
        return Err(invalid(format!(
            "bpy.ops.{path} did not finish (returned {result})"
        )));
    }
    Ok(())
}

/// Checks the LOD groups of an FBX file written for Unreal. A group is a node
/// of type LodGroup, and its children are the levels, by position. Blender
/// takes that type from the custom property fbx_type of an Empty, writes any
/// other spelling as it is, and orders children by object name. So the file
/// is read back rather than guessed at from the scene.
mod lods {
    use super::{ExportArgs, Px, bpy};
    use pyo3::prelude::*;
    use pyo3::types::PySlice;
    use serde_json::{Map, Value, json};
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::fs::File;
    use std::io::{BufReader, Error, ErrorKind, Read, Result, Seek};

    /// How much of a long list goes into the text and into the data.
    const SHOWN: usize = 8;
    const LISTED: usize = 100;
    const WARNED: usize = 10;
    /// Children listed over all groups together.
    const ROWS: usize = 1000;
    /// Bytes kept of a name and of a type. Blender's names are far shorter,
    /// but fbx_type can be any text.
    const NAME: u64 = 2048;
    const KIND: u64 = 64;

    /// A model of the file. Only the model's own type tells a mesh: the one of
    /// its node attribute is whatever fbx_type says, also Mesh. own is the
    /// name it has in Blender, as far as that is known.
    #[derive(Debug, Default, Clone, PartialEq)]
    struct Node {
        name: String,
        own: String,
        model: String,
        attribute: Option<String>,
        parent: Option<usize>,
        children: Vec<usize>,
    }

    impl Node {
        fn kind(&self) -> &str {
            self.attribute.as_deref().unwrap_or(&self.model)
        }

        fn is_mesh(&self) -> bool {
            self.model == "Mesh"
        }

        fn is_instance(&self) -> bool {
            self.name.contains(INSTANCE)
        }
    }

    /// Walks the records of a binary FBX file, skipping what is not asked for.
    struct Records<R> {
        from: BufReader<R>,
        pos: u64,
        wide: bool,
    }

    struct Record {
        name: Vec<u8>,
        props_end: u64,
        end: u64,
    }

    /// At most keep bytes of a text, in whole characters, then an ellipsis.
    fn clip(text: &str, keep: u64) -> String {
        let keep = keep as usize;
        if text.len() <= keep {
            return text.into();
        }
        let end = (0..=keep).rev().find(|i| text.is_char_boundary(*i));
        format!("{}…", &text[..end.unwrap_or(0)])
    }

    fn broken(what: &str) -> Error {
        Error::new(ErrorKind::InvalidData, what)
    }

    impl<R: Read + Seek> Records<R> {
        fn bytes(&mut self, n: u64) -> Result<Vec<u8>> {
            let mut buf = vec![0; n as usize];
            self.from.read_exact(&mut buf)?;
            self.pos += n;
            Ok(buf)
        }

        fn uint(&mut self, n: u64) -> Result<u64> {
            let mut buf = [0; 8];
            let buf = &mut buf[..n as usize];
            self.from.read_exact(buf)?;
            self.pos += n;
            Ok(buf.iter().rev().fold(0, |v, b| v << 8 | u64::from(*b)))
        }

        fn skip_to(&mut self, end: u64) -> Result<()> {
            let by = end
                .checked_sub(self.pos)
                .ok_or_else(|| broken("an FBX record is longer than it says"))?;
            self.from.seek_relative(by as i64)?;
            self.pos = end;
            Ok(())
        }

        /// The next record's header, None at the empty one that ends a list.
        fn next(&mut self, limit: u64) -> Result<Option<Record>> {
            if self.pos >= limit {
                return Ok(None);
            }
            let size = if self.wide { 8 } else { 4 };
            let (end, _count) = (self.uint(size)?, self.uint(size)?);
            let (props, name) = (self.uint(size)?, self.uint(1)?);
            let name = self.bytes(name)?;
            if end == 0 {
                return Ok(None);
            }
            let props_end = self.pos.saturating_add(props);
            if props_end > end || end > limit {
                return Err(broken("an FBX record does not fit its parent"));
            }
            Ok(Some(Record {
                name,
                props_end,
                end,
            }))
        }

        fn id(&mut self) -> Result<i64> {
            match self.uint(1)? as u8 {
                b'L' => Ok(self.uint(8)? as i64),
                _ => Err(broken("an FBX id has an unknown type")),
            }
        }

        /// A text, of which at most keep bytes are read.
        fn text(&mut self, limit: u64, keep: u64) -> Result<String> {
            if self.uint(1)? as u8 != b'S' {
                return Err(broken("an FBX name has an unknown type"));
            }
            let n = self.uint(4)?;
            if n > limit.saturating_sub(self.pos) {
                return Err(broken("an FBX name does not fit its record"));
            }
            let end = self.pos + n;
            // One byte more, to cut it where a character ends.
            let read = self.bytes(n.min(keep + 1))?;
            self.skip_to(end)?;
            Ok(clip(&String::from_utf8_lossy(&read), keep))
        }
    }

    /// The models of a binary FBX file, children in the order in which the
    /// file connects them.
    fn read<R: Read + Seek>(file: R, len: u64) -> Result<Vec<Node>> {
        let mut r = Records {
            from: BufReader::new(file),
            pos: 0,
            wide: false,
        };
        if r.bytes(23)? != b"Kaydara FBX Binary  \0\x1a\0" {
            return Err(broken("it is not a binary FBX file"));
        }
        r.wide = r.uint(4)? >= 7500;
        let mut nodes: Vec<Node> = Vec::new();
        let (mut models, mut types) = (HashMap::new(), HashMap::new());
        let mut links = Vec::new();
        let (mut has_objects, mut has_links) = (false, false);
        while let Some(list) = r.next(len)? {
            let objects = list.name == b"Objects";
            if objects || list.name == b"Connections" {
                has_objects |= objects;
                has_links |= !objects;
                r.skip_to(list.props_end)?;
                while let Some(item) = r.next(list.end)? {
                    if !objects {
                        if item.name == b"C" && r.text(item.props_end, KIND)? == "OO" {
                            links.push((r.id()?, r.id()?));
                        }
                    } else if item.name == b"Model" || item.name == b"NodeAttribute" {
                        let (id, name) = (r.id()?, r.text(item.props_end, NAME)?);
                        let kind = r.text(item.props_end, KIND)?;
                        if item.name == b"Model" {
                            models.insert(id, nodes.len());
                            // The name, then a separator and the class.
                            let name = name.split('\0').next().unwrap_or_default();
                            nodes.push(Node {
                                name: name.into(),
                                own: object_part(name).into(),
                                model: kind,
                                ..Default::default()
                            });
                        } else {
                            types.insert(id, kind);
                        }
                    }
                    r.skip_to(item.end)?;
                }
            }
            r.skip_to(list.end)?;
        }
        if !has_objects || !has_links {
            return Err(broken("the FBX file has no objects or connections"));
        }
        for (child, parent) in links {
            let Some(&p) = models.get(&parent) else {
                continue;
            };
            if let Some(kind) = types.get(&child) {
                nodes[p].attribute = Some(kind.clone());
            } else if let Some(&c) = models.get(&child)
                && nodes[c].parent.is_none()
            {
                nodes[c].parent = Some(p);
                nodes[p].children.push(c);
            }
        }
        Ok(nodes)
    }

    /// Between the names of an instanced object and the instance's number.
    const INSTANCE: &str = "|Dupli|";

    /// The exporter writes instances as Instancer|Object|Dupli|1.
    fn object_part(name: &str) -> &str {
        match name.split_once(INSTANCE) {
            Some((path, _)) => path.rsplit('|').next().unwrap_or(path),
            None => name,
        }
    }

    /// Whether Unreal takes a mesh of this name for collision.
    fn is_collision(own: &str) -> bool {
        ["UCX_", "UBX_", "USP_", "UCP_", "MCDCX_"].iter().any(|p| {
            let start = own.get(..p.len());
            start.is_some_and(|s| s.eq_ignore_ascii_case(p))
        })
    }

    /// The level a name asks for.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Lod {
        Level(u32),
        OutOfRange,
    }

    fn number(digits: &str) -> Option<Lod> {
        let digit = |b: u8| b.is_ascii_digit();
        let some = !digits.is_empty() && digits.bytes().all(digit);
        some.then(|| digits.parse().map_or(Lod::OutOfRange, Lod::Level))
    }

    /// Reads the number of a name without Blender's .001. The suffix of the
    /// whole name comes first: only when it has none, what looks like the
    /// library of a linked object (Object_L_library.blend) is taken off.
    fn numbered(own: &str, read: impl Fn(&str) -> Option<Lod>) -> Option<Lod> {
        if is_collision(own) {
            return None;
        }
        let read = |name: &str| match name.rsplit_once('.') {
            Some((original, copy)) if number(copy).is_some() => read(original),
            _ => read(name),
        };
        read(own).or_else(|| {
            let (object, library) = own.rsplit_once("_L_")?;
            library.contains(".blend").then(|| read(object))?
        })
    }

    /// The level a name like Crate_LOD2 asks for.
    fn level(own: &str) -> Option<Lod> {
        numbered(own, |name| {
            let at = name.to_ascii_lowercase().rfind("_lod")?;
            number(&name[at + 4..])
        })
    }

    /// The same for a child of a group, which can also be just LOD2.
    fn child_level(own: &str) -> Option<Lod> {
        level(own).or_else(|| {
            numbered(own, |name| {
                let start = name.get(..3)?;
                number(&name[3..]).filter(|_| start.eq_ignore_ascii_case("lod"))
            })
        })
    }

    /// Whether a type was meant to be LodGroup, however it is spelt.
    fn means_group(kind: &str) -> bool {
        let letters = kind.chars().filter(|c| c.is_ascii_alphanumeric());
        letters.collect::<String>().eq_ignore_ascii_case("LodGroup")
    }

    #[derive(Default)]
    struct Group {
        name: Option<String>,
        kind: Option<String>,
        children: Vec<(String, Option<Lod>)>,
        above: Option<Above>,
        order_checked: bool,
        issues: Vec<(&'static str, String)>,
    }

    /// A parent an object has in Blender and not in the file. Its name and
    /// library together are unique.
    #[derive(Clone, PartialEq)]
    struct Above {
        name: String,
        library: Option<String>,
        object_type: String,
        fbx_type: Option<String>,
        why: String,
    }

    impl Group {
        /// rows is how many more children the reply has room for.
        fn json(&self, rows: &mut usize) -> Value {
            let children = self.children.iter().take(LISTED.min(*rows));
            let children: Vec<Value> = children
                .map(|(name, lod)| {
                    let lod = match lod {
                        Some(Lod::Level(n)) => Some(n),
                        _ => None,
                    };
                    json!({"name": name, "lod": lod})
                })
                .collect();
            *rows -= children.len();
            let issues = self.issues.iter();
            let issues: Vec<Value> = issues
                .map(|(code, message)| json!({"code": code, "message": message}))
                .collect();
            let mut out = json!({"name": self.name, "type": self.kind, "order_checked": self.order_checked,
                   "child_count": self.children.len(), "children": children, "issues": issues});
            if let Some(a) = &self.above {
                out["blender_parent"] =
                    json!({"name": a.name, "type": a.object_type, "fbx_type": a.fbx_type});
                if let Some(library) = &a.library {
                    out["blender_parent"]["library"] = json!(library);
                }
            }
            out
        }

        fn warning(&self) -> Option<String> {
            if self.issues.is_empty() {
                return None;
            }
            let messages: Vec<&str> = self.issues.iter().map(|(_, m)| m.as_str()).collect();
            Some(messages.join(" "))
        }
    }

    /// Names for a sentence, the long rest as a count.
    fn listing<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
        let names: Vec<&str> = names.into_iter().collect();
        let mut out = names[..names.len().min(SHOWN)].join(", ");
        if names.len() > SHOWN {
            out.push_str(&format!(" and {} more", names.len() - SHOWN));
        }
        out
    }

    const FIX: &str = "Parent the levels to an Empty with the custom property fbx_type = \"LodGroup\" (exactly that) and export it with them.";

    fn is_lod_mesh(n: &Node) -> bool {
        n.is_mesh() && level(&n.own).is_some()
    }

    /// The nearest group above each node, and the child of it the node is or
    /// is under. Walks every node once, however deep the file is.
    fn places(nodes: &[Node], is_group: &[bool]) -> Vec<Option<(usize, usize)>> {
        let mut out = vec![None; nodes.len()];
        let mut done = vec![false; nodes.len()];
        for i in 0..nodes.len() {
            let (mut path, mut at) = (Vec::new(), i);
            let place = loop {
                if done[at] {
                    break out[at];
                }
                done[at] = true;
                path.push(at);
                match nodes[at].parent {
                    Some(p) if is_group[p] => break Some((p, at)),
                    Some(p) => at = p,
                    None => break None,
                }
            };
            for k in path {
                out[k] = place;
            }
        }
        out
    }

    /// Which nodes are meshes for levels or have some below them.
    fn with_meshes(nodes: &[Node]) -> Vec<bool> {
        let mut has = vec![false; nodes.len()];
        for (i, n) in nodes.iter().enumerate() {
            let mut at = Some(i).filter(|_| n.is_mesh() && !is_collision(&n.own));
            while let Some(k) = at.filter(|k| !has[*k]) {
                has[k] = true;
                at = nodes[k].parent;
            }
        }
        has
    }

    /// The level a child of a group stands for, and the meshes below it that
    /// disagree. An Empty without a number takes the one its meshes share.
    fn resolve(nodes: &[Node], child: usize, below: &[usize]) -> (Option<Lod>, Vec<usize>) {
        let lod = |i: &usize| level(&nodes[*i].own);
        let own = child_level(&nodes[child].own);
        if own.is_some() || nodes[child].is_mesh() {
            let others = below.iter().filter(|i| lod(i) != own);
            return (own, others.copied().collect());
        }
        let lowest = below.iter().filter_map(lod).min();
        let agree = below.iter().all(|i| lod(i) == lowest);
        (lowest, if agree { Vec::new() } else { below.to_vec() })
    }

    /// LOD1, or LOD1 to LOD4.
    fn span((from, to): (u32, u32)) -> String {
        if from == to {
            format!("LOD{from}")
        } else {
            format!("LOD{from} to LOD{to}")
        }
    }

    fn spans(of: impl IntoIterator<Item = (u32, u32)>) -> String {
        let of: Vec<String> = of.into_iter().map(span).collect();
        listing(of.iter().map(String::as_str))
    }

    /// Compares the levels of a group with their names. levels are its
    /// children with meshes, in the order of the file.
    fn check_levels(g: &mut Group, levels: &[(&str, Option<Lod>)]) {
        let name = g.name.clone().unwrap_or_default();
        if levels.is_empty() {
            g.issues.push((
                "empty",
                format!("LOD group '{name}' has no meshes for its levels in the file: export them with it."),
            ));
            return;
        }
        let numbers: Vec<u32> = levels
            .iter()
            .filter_map(|(_, lod)| match lod {
                Some(Lod::Level(n)) => Some(*n),
                _ => None,
            })
            .collect();
        if numbers.is_empty() {
            return;
        }
        g.order_checked = true;
        let mut sorted = numbers.clone();
        sorted.sort_unstable();
        // The gaps, never the numbers in them: a name can ask for LOD4000000000.
        let (mut missing, mut twice) = (Vec::new(), Vec::new());
        if sorted[0] > 0 {
            missing.push((0, sorted[0] - 1));
        }
        for w in sorted.windows(2) {
            if w[0] == w[1] {
                twice.push((w[0], w[0]));
            } else if w[1] - w[0] > 1 {
                missing.push((w[0] + 1, w[1] - 1));
            }
        }
        twice.dedup();
        if !missing.is_empty() {
            g.issues.push((
                "missing",
                format!("LOD group '{name}' has no {} with a mesh. Unreal numbers levels by position, so the later ones move up.", spans(missing)),
            ));
        }
        if !twice.is_empty() {
            g.issues.push((
                "duplicate",
                format!("LOD group '{name}' has more than one {}, and each becomes a level of its own. Join them, or put them under one Empty.", spans(twice)),
            ));
        }
        if numbers != sorted {
            g.issues.push((
                "order",
                format!("LOD group '{name}' holds its levels as {}, and Unreal numbers them by position. Blender writes children in the order of their names: use one base name, and _LOD02 rather than _LOD2 from ten levels on.", spans(numbers.iter().map(|n| (*n, *n)))),
            ));
        }
        let odd = levels.iter().filter(|(_, lod)| lod.is_none());
        let odd: Vec<&str> = odd.map(|(n, _)| *n).collect();
        if !odd.is_empty() {
            g.issues.push((
                "unnumbered",
                format!("LOD group '{name}' has children without an _LOD number that take the place of a level: {}. Move them out of the group, or name them so that they sort in place.", listing(odd)),
            ));
        }
    }

    /// Names whose number is too large to compare.
    fn check_range(g: &mut Group) {
        let far = g.children.iter();
        let far: Vec<&str> = far
            .filter(|(_, lod)| *lod == Some(Lod::OutOfRange))
            .map(|(name, _)| name.as_str())
            .collect();
        if !far.is_empty() {
            let message = format!("The LOD number is out of range: {}.", listing(far));
            g.issues.push(("out_of_range", message));
        }
    }

    /// What is wrong inside a group: collision, other groups, and meshes
    /// numbered unlike the level they are part of, as (mesh, level).
    #[derive(Default)]
    struct Inside {
        collision: Vec<usize>,
        groups: Vec<usize>,
        numbered: HashMap<usize, Vec<usize>>,
        /// Copied groups by their instancer, where that is part of a level.
        copied: BTreeMap<usize, Vec<usize>>,
    }

    /// Fills in the levels of a group and their issues.
    fn check_group(
        nodes: &[Node],
        has_mesh: &[bool],
        group: usize,
        inside: &Inside,
        g: &mut Group,
    ) {
        let name = &nodes[group].name;
        let names = |of: &[usize]| listing(of.iter().map(|i| nodes[*i].name.as_str()));
        let mut nested = Vec::new();
        let mut levels = Vec::new();
        for (slot, child) in g.children.iter_mut().zip(&nodes[group].children) {
            let below = inside.numbered.get(child).map_or(&[][..], Vec::as_slice);
            let (lod, others) = resolve(nodes, *child, below);
            slot.1 = lod;
            let above = &nodes[*child].name;
            nested.extend(
                others
                    .iter()
                    .map(|i| format!("{} (under {above})", nodes[*i].name)),
            );
            if has_mesh[*child] {
                levels.push((above.as_str(), lod));
            }
        }
        if !inside.collision.is_empty() {
            let (copies, real): (Vec<usize>, Vec<usize>) = inside
                .collision
                .iter()
                .partition(|i| nodes[**i].is_instance());
            let mut fix = String::new();
            if !real.is_empty() {
                fix = format!(
                    " Parent them beside the group instead, named after it like UCX_{name}_00."
                );
            }
            if !copies.is_empty() {
                let mut own: Vec<&str> = copies.iter().map(|i| nodes[*i].own.as_str()).collect();
                own.sort_unstable();
                own.dedup();
                fix.push_str(&format!(" Take {} out of what is instanced there, and put collision beside the group as real objects, named after it like UCX_{name}_00.", listing(own)));
            }
            g.issues.push((
                "collision",
                format!("LOD group '{name}' has collision meshes in it, and Unreal reads every mesh in an LOD group as geometry of a level: {}.{fix}", names(&inside.collision)),
            ));
        }
        if !inside.groups.is_empty() && nodes[group].kind() == "LodGroup" {
            g.issues.push((
                "nested_group",
                format!("LOD group '{name}' has other LOD groups in it, and Unreal reads all levels of each as one level of '{name}': {}. Move them out of it.", names(&inside.groups)),
            ));
        }
        let mesh = |i: &&usize| {
            let n = &nodes[**i];
            n.is_instance() && n.is_mesh() && !is_collision(&n.own)
        };
        // The file does not tell whose the meshes beside a copy were. With
        // one there is nothing to mix up.
        let copied = inside.copied.iter();
        let flat: Vec<usize> = copied
            .filter(|(instancer, _)| {
                nodes[**instancer]
                    .children
                    .iter()
                    .filter(mesh)
                    .nth(1)
                    .is_some()
            })
            .flat_map(|(_, groups)| groups.iter().copied())
            .collect();
        if !flat.is_empty() {
            g.issues.push((
                "flattened",
                format!("LOD group '{name}' has instanced copies of LOD groups in its levels, and Blender writes such a copy flat, without children: {}. Several instanced meshes share the level with it, and Unreal reads them as that one level. Check whether that is intended, else instance only the meshes for the level.", names(&flat)),
            ));
        }
        if !nested.is_empty() {
            g.issues.push((
                "nested",
                format!("In LOD group '{name}' only direct children are levels, and these meshes are deeper, as part of another one: {}.", listing(nested.iter().map(String::as_str))),
            ));
        }
        check_levels(g, &levels);
    }

    /// The LOD groups of the file, and the meshes named like levels that are
    /// in none. above finds the Blender parent of a mesh without one.
    fn groups(nodes: &[Node], mut above: impl FnMut(&Node) -> Option<Above>) -> Vec<Group> {
        let row = |i: &usize| (nodes[*i].name.clone(), level(&nodes[*i].own));
        let is_group: Vec<bool> = nodes.iter().map(|n| means_group(n.kind())).collect();
        let has_mesh = with_meshes(nodes);
        let places = places(nodes, &is_group);
        let mut loose: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
        let mut roots = Vec::new();
        let mut inside: HashMap<usize, Inside> = HashMap::new();
        for (i, n) in nodes.iter().enumerate() {
            let lod_mesh = is_lod_mesh(n);
            match places[i] {
                // Reported with its instancer, below.
                None if n.is_instance() => {}
                None if lod_mesh => n.parent.map_or(&mut roots, |p| &mut loose[p]).push(i),
                None => {}
                Some((group, top)) => {
                    let inside = inside.entry(group).or_default();
                    if is_group[i] {
                        // The copy of a group is written without children,
                        // its meshes are beside it. In the group that has
                        // the instance they are levels, else in one level.
                        if !n.is_instance() {
                            inside.groups.push(i);
                        } else if let Some(instancer) = n.parent.filter(|_| i != top) {
                            inside.copied.entry(instancer).or_default().push(i);
                        }
                    } else if n.is_mesh() && is_collision(&n.own) {
                        inside.collision.push(i);
                    } else if lod_mesh && i != top {
                        inside.numbered.entry(top).or_default().push(i);
                    }
                }
            }
        }
        let mut out = Vec::new();
        for (i, (n, loose)) in nodes.iter().zip(&loose).enumerate() {
            // In a group, copies are parts of its levels like any other mesh.
            let detached = places[i].is_none() && !is_group[i];
            let copies = n.children.iter().copied().filter(|c| {
                let copy = &nodes[*c];
                detached && copy.is_instance() && (is_group[*c] || is_lod_mesh(copy))
            });
            let copies: Vec<usize> = copies.collect();
            if !copies.is_empty() {
                out.push(Group {
                    name: Some(n.name.clone()),
                    kind: Some(n.kind().into()),
                    children: copies.iter().map(row).collect(),
                    issues: vec![(
                        "instanced",
                        format!(
                            "'{}' instances LOD levels, and Blender writes instances side by side, outside any LOD group. Make them real objects with their parents, or export the originals.",
                            n.name
                        ),
                    )],
                    ..Default::default()
                });
            }
            let meant = is_group[i] && !n.is_instance();
            let children = if meant { &n.children } else { loose };
            if !meant && children.is_empty() {
                continue;
            }
            let mut g = Group {
                name: Some(n.name.clone()),
                kind: Some(n.kind().into()),
                children: children.iter().map(row).collect(),
                ..Default::default()
            };
            if n.kind() != "LodGroup" {
                let under = if children.is_empty() {
                    "it as an LOD group".to_string()
                } else {
                    let names = listing(g.children.iter().map(|c| c.0.as_str()));
                    format!("the meshes under it ({names}) as levels of one mesh")
                };
                g.issues.push((
                    "wrong_type",
                    format!(
                        "'{}' is of type '{}' in the file, not 'LodGroup', so Unreal does not read {under}. {FIX}",
                        n.name,
                        n.kind()
                    ),
                ));
            }
            if meant {
                let inside = inside.remove(&i).unwrap_or_default();
                check_group(nodes, &has_mesh, i, &inside, &mut g);
            }
            check_range(&mut g);
            out.push(g);
        }
        let mut apart: Vec<(Option<Above>, Vec<usize>)> = Vec::new();
        let mut at: HashMap<Option<(String, Option<String>)>, usize> = HashMap::new();
        for i in roots {
            let above = above(&nodes[i]);
            let slot = at.entry(above.as_ref().map(|a| (a.name.clone(), a.library.clone())));
            let slot = *slot.or_insert(apart.len());
            if slot == apart.len() {
                apart.push((above, Vec::new()));
            }
            apart[slot].1.push(i);
        }
        for (above, meshes) in apart {
            let children: Vec<_> = meshes.iter().map(row).collect();
            let names = listing(children.iter().map(|c| c.0.as_str()));
            let (have, are, their, them) = match children.len() {
                1 => ("has", "is", "its", "it"),
                _ => ("have", "are", "their", "them"),
            };
            let issue = match &above {
                None => (
                    "no_parent",
                    format!(
                        "{names} {have} no parent in the file, so Unreal does not read {them} as levels of one mesh. {FIX}"
                    ),
                ),
                Some(a) => {
                    // Blender writes fbx_type for Empties only.
                    let group =
                        a.object_type == "EMPTY" && a.fbx_type.as_deref() == Some("LodGroup");
                    let (what, fix) = if group {
                        ("LodGroup", "Export that too.")
                    } else {
                        ("parent", FIX)
                    };
                    let library = a.library.as_ref().map(|l| format!(" of {l}"));
                    (
                        "parent_left_out",
                        format!(
                            "{names} {are} without {their} {what} '{}'{} in the file: {}. Unreal does not read {them} as levels of one mesh. {fix}",
                            a.name,
                            library.unwrap_or_default(),
                            a.why
                        ),
                    )
                }
            };
            let mut g = Group {
                children,
                above,
                issues: vec![issue],
                ..Default::default()
            };
            check_range(&mut g);
            out.push(g);
        }
        out
    }

    /// The name of an object or library, and the name the exporter gives it:
    /// linked objects get that of their library too.
    fn exported_name(object: &Bound<'_, PyAny>) -> Option<(String, Option<String>, String)> {
        let name = object.string("name").ok()?;
        let library = match object.opt("library").ok()? {
            Some(library) => Some(library.string("name").ok()?),
            None => None,
        };
        let in_file = match &library {
            Some(library) => format!("{name}_L_{library}"),
            None => name.clone(),
        };
        Some((name, library, in_file))
    }

    /// The Blender objects behind the nodes of the file, by exported name,
    /// each with its own name and whether it is linked.
    type Objects<'py> = HashMap<String, Vec<(Bound<'py, PyAny>, String, bool)>>;

    fn objects<'py>(py: Python<'py>, nodes: &[Node]) -> Option<Objects<'py>> {
        let wanted: HashSet<&str> = nodes.iter().map(|n| object_part(&n.name)).collect();
        let mut out = Objects::new();
        for object in bpy(py).ok()?.path("data.objects").ok()?.each().ok()? {
            let (name, library, in_file) = exported_name(&object)?;
            if wanted.contains(in_file.as_str()) {
                let found = (object, name, library.is_some());
                out.entry(in_file).or_default().push(found);
            }
        }
        Some(out)
    }

    /// What a reply says about a parent that is not in the file as one, and
    /// why that is.
    fn left_out(
        parent: &Bound<'_, PyAny>,
        types: &[&str],
        in_file: &HashSet<&str>,
    ) -> Option<Above> {
        let (name, library, file_name) = exported_name(parent)?;
        let object_type = parent.string("type").ok()?;
        // Cut in Python already: the property can be any size.
        let start = PySlice::new(parent.py(), 0, KIND as isize + 1, 1);
        let fbx_type = parent.call_method1("get", ("fbx_type",));
        let fbx_type = fbx_type.and_then(|t| t.get_item(start)?.extract::<String>());
        let why = if !types.contains(&object_type.as_str()) {
            format!("object_types has no {object_type}")
        } else if in_file.contains(file_name.as_str()) {
            "Blender's exporter does not write this parenting".to_string()
        } else {
            "it is not among the exported objects".to_string()
        };
        Some(Above {
            name,
            library,
            object_type,
            fbx_type: fbx_type.ok().map(|t| clip(&t, KIND)),
            why,
        })
    }

    /// Adds what the written file says about its LOD groups to the reply.
    /// The file is there already, so a failure to check it is only reported.
    pub fn report(
        py: Python<'_>,
        a: &ExportArgs,
        preset: &Map<String, Value>,
        text: &mut String,
        data: &mut Value,
    ) {
        let option = |k: &str| a.options.get(k).or_else(|| preset.get(k));
        let batch = option("batch_mode").and_then(Value::as_str);
        let nodes = if batch.is_some_and(|b| b != "OFF") {
            Err(broken("batch_mode writes other files than this one"))
        } else {
            File::open(&a.path).and_then(|f| {
                let len = f.metadata()?.len();
                read(f, len)
            })
        };
        let mut nodes = match nodes {
            Ok(nodes) => nodes,
            Err(e) => {
                text.push_str(&format!("\nLOD groups were not checked: {e}"));
                data["lod_groups"] = Value::Null;
                data["lod_groups_unchecked"] = json!(e.to_string());
                return;
            }
        };
        // Without a name that has LOD in it there is nothing to look up.
        let named = |n: &Node| n.name.to_ascii_lowercase().contains("lod");
        let objects = if nodes.iter().any(named) {
            objects(py, &nodes).unwrap_or_default()
        } else {
            Objects::new()
        };
        for n in &mut nodes {
            let found = objects.get(&n.own).into_iter().flatten();
            if let Some((_, own, _)) = found.into_iter().find(|(_, _, linked)| *linked) {
                n.own.clone_from(own);
            }
        }
        let types = option("object_types").and_then(Value::as_array);
        let types: Vec<&str> = types
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let in_file: HashSet<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
        // By address, as a local and a linked parent can share a name.
        let mut parents: HashMap<usize, Option<Above>> = HashMap::new();
        let mut groups = groups(&nodes, |n| {
            // A local object can be named just like a linked one is written.
            // Blender writes only one of the two, so they have to agree.
            let mut found = None;
            for (object, _, _) in objects.get(&n.name)? {
                let parent = object.opt("parent").ok()??;
                let address = parent.call_method0("as_pointer").ok()?;
                let above = parents
                    .entry(address.extract().ok()?)
                    .or_insert_with(|| left_out(&parent, &types, &in_file))
                    .clone()?;
                if found.as_ref().is_some_and(|f| *f != above) {
                    return None;
                }
                found = Some(above);
            }
            found
        });
        groups.sort_by_key(|g| g.issues.is_empty());
        let mut warnings: Vec<String> = groups.iter().filter_map(Group::warning).collect();
        if warnings.len() > WARNED {
            let more = warnings.len() - WARNED;
            warnings.truncate(WARNED);
            warnings.push(format!(
                "{more} more LOD groups have problems, see lod_groups."
            ));
        }
        for w in &warnings {
            text.push_str(&format!("\nWarning: {w}"));
        }
        if !warnings.is_empty() {
            data["warnings"] = json!(warnings);
        }
        let mut rows = ROWS;
        let listed = groups.iter().take(LISTED);
        let listed: Vec<Value> = listed.map(|g| g.json(&mut rows)).collect();
        data["lod_groups"] = json!(listed);
        data["lod_groups_total"] = json!(groups.len());
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Cursor;

        #[test]
        fn level_names() {
            let at = |n| Some(Lod::Level(n));
            for (name, want) in [
                ("Crate_LOD0", at(0)),
                ("crate_lod12", at(12)),
                ("Crate_LOD02", at(2)),
                ("Crate_LOD0001", at(1)),
                ("Crate_LOD000000000000003", at(3)),
                ("Crate_LOD1234", at(1234)),
                ("Crate_LOD4294967295", at(u32::MAX)),
                ("Crate_LOD4294967296", Some(Lod::OutOfRange)),
                ("Crate_LOD99999999999999999999999", Some(Lod::OutOfRange)),
                ("Crate_LOD1.001", at(1)),
                ("A_LOD3_LOD1", at(1)),
                ("Copy|Crate_LOD1|Dupli|2", at(1)),
                ("Crate_LOD1_L_kit.blend", at(1)),
                ("Crate_LOD1.002_L_kit.blend", at(1)),
                ("Copy|Crate_LOD2_L_kit.blend|Dupli|7", at(2)),
                ("Door_L_LOD1", at(1)),
                ("Door_L_kit.blend_LOD0", at(0)),
                ("Door_L_kit.blend_LOD0_L_kit.blend", at(0)),
                ("Door_LOD3_L_kit.blend_LOD0", at(0)),
                ("Bär_LOD1", at(1)),
                ("Crate", None),
                ("Crate_L_kit_LOD0.blend", None),
                ("Crate_LOD", None),
                ("Crate_LOD1_old", None),
                ("Crate_LOD1_L_old", None),
                ("Crate_LOD1.old", None),
                ("Crate_LOD-1", None),
                ("CrateLOD1", None),
                ("LOD1", None),
                ("UCX_Crate_LOD1", None),
                ("mcdcx_Crate_LOD1", None),
                ("Copy|ucx_Crate_LOD1|Dupli|2", None),
                ("äöü", None),
            ] {
                assert_eq!(level(object_part(name)), want, "{name}");
            }
            for (name, want) in [
                ("LOD1", at(1)),
                ("lod02.001", at(2)),
                ("LOD1_L_kit.blend", at(1)),
                ("Crate_LOD3", at(3)),
                ("Level1", None),
                ("LOD", None),
                ("LÖD1", None),
            ] {
                assert_eq!(child_level(name), want, "{name}");
            }
        }

        /// A record: header, properties, children and the empty record that
        /// ends them. at is where it starts in the file.
        fn record(wide: bool, at: usize, name: &str, props: &[u8], kids: &[Kid]) -> Vec<u8> {
            let size = if wide { 8 } else { 4 };
            let head = 3 * size + 1 + name.len();
            let mut body = props.to_vec();
            for (name, props) in kids {
                let kid = record(wide, at + head + body.len(), name, props, &[]);
                body.extend(kid);
            }
            if !kids.is_empty() {
                body.extend(vec![0; 3 * size + 1]);
            }
            let mut out = Vec::new();
            for v in [at + head + body.len(), 0, props.len()] {
                out.extend(&(v as u64).to_le_bytes()[..size]);
            }
            out.push(name.len() as u8);
            out.extend(name.as_bytes());
            out.extend(body);
            out
        }

        type Kid = (&'static str, Vec<u8>);

        fn id(v: i64) -> Vec<u8> {
            [b"L".to_vec(), v.to_le_bytes().to_vec()].concat()
        }

        fn text(v: &str) -> Vec<u8> {
            [
                b"S".to_vec(),
                (v.len() as u32).to_le_bytes().to_vec(),
                v.into(),
            ]
            .concat()
        }

        /// A group with its levels connected in reverse, and other records.
        fn file(version: u32) -> Vec<u8> {
            let wide = version >= 7500;
            let object = |kind, i, name: &str, sort| -> Kid {
                (
                    kind,
                    [id(i), text(&format!("{name}\0\u{1}{kind}")), text(sort)].concat(),
                )
            };
            let link = |how, a, b| -> Kid { ("C", [text(how), id(a), id(b)].concat()) };
            let objects = [
                object("NodeAttribute", 9, "Crate", "LodGroup"),
                ("Geometry", b"d\0\0".to_vec()),
                object("Model", 1, "Crate", "Null"),
                object("Model", 2, "Crate_LOD0", "Mesh"),
                object("Model", 3, "Crate_LOD1", "Mesh"),
            ];
            let links = [
                link("OO", 1, 0),
                link("OP", 2, 1),
                link("OO", 3, 1),
                link("OO", 2, 1),
                link("OO", 9, 1),
                link("OO", 7, 3),
                ("Note", text("OO")),
            ];
            let mut out = b"Kaydara FBX Binary  \0\x1a\0".to_vec();
            out.extend(version.to_le_bytes());
            for (name, kids) in [
                ("Creator", &[][..]),
                ("Objects", &objects),
                ("Connections", &links),
            ] {
                out.extend(record(wide, out.len(), name, &[], kids));
            }
            out.extend([0; 25]);
            out
        }

        fn parse(bytes: &[u8]) -> Result<Vec<Node>> {
            read(Cursor::new(bytes), bytes.len() as u64)
        }

        #[test]
        fn both_record_sizes_are_read_in_connection_order() {
            for version in [7400, 7500] {
                let nodes = parse(&file(version)).unwrap();
                let names: Vec<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
                assert_eq!(names, ["Crate", "Crate_LOD0", "Crate_LOD1"], "{version}");
                assert_eq!((nodes[0].kind(), nodes[0].is_mesh()), ("LodGroup", false));
                assert_eq!((nodes[1].kind(), nodes[1].is_mesh()), ("Mesh", true));
                assert_eq!(nodes[0].children, [2, 1]);
                assert_eq!(nodes[1].parent, Some(0));
            }
        }

        #[test]
        fn damaged_files_are_errors() {
            assert!(parse(b"; FBX 7.4.0 project file, as text").is_err());
            for version in [7400, 7500] {
                let good = file(version);
                let start = 27;
                // Cut anywhere before the end of the connections.
                for n in 0..good.len() - 26 {
                    assert!(parse(&good[..n]).is_err(), "{version}: cut at {n}");
                }
                // Any damaged byte is an error or a different tree, no panic.
                for i in start..good.len() {
                    for v in [0, 0x7f, 0xff] {
                        let mut bad = good.clone();
                        bad[i] = v;
                        let _ = parse(&bad);
                    }
                }
            }
        }

        #[test]
        fn sizes_are_checked_before_they_are_used() {
            let why = |bytes: &[u8]| parse(bytes).unwrap_err().to_string();
            let good = file(7400);
            // The end of the first record, past the end of the file.
            let mut bad = good.clone();
            bad[27..31].fill(0xff);
            assert_eq!(why(&bad), "an FBX record does not fit its parent");
            // The length of a name: 4 GB must not even be reserved.
            let at = good.windows(10).position(|w| w == b"Crate_LOD0").unwrap() - 4;
            let mut bad = good.clone();
            bad[at..at + 4].fill(0xff);
            assert_eq!(why(&bad), "an FBX name does not fit its record");
        }

        fn mesh(name: String, parent: Option<usize>, children: Vec<usize>) -> Node {
            Node {
                own: name.clone(),
                name,
                model: "Mesh".into(),
                attribute: None,
                parent,
                children,
            }
        }

        #[test]
        fn parents_in_a_circle_end() {
            let node = |name: &str, other| mesh(name.into(), Some(other), vec![other]);
            let nodes = [node("A_LOD0", 1), node("A_LOD1", 0)];
            assert_eq!(groups(&nodes, |_| None).len(), 2);
        }

        /// Each mesh of a deep chain has the group at its top looked up. Were
        /// that a walk for each, this would take minutes.
        #[test]
        fn deep_files_are_walked_once() {
            let n: usize = 200_000;
            let mut nodes: Vec<Node> = (0..n)
                .map(|i| mesh(format!("A_LOD{}", i % 2), i.checked_sub(1), vec![i + 1]))
                .collect();
            nodes[n - 1].children.clear();
            nodes[0].model = "Null".into();
            nodes[0].attribute = Some("LodGroup".into());
            let start = std::time::Instant::now();
            let groups = groups(&nodes, |_| None);
            assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].issues[0].0, "nested");
            assert!(
                groups[0].issues[0].1.contains("and 99991 more"),
                "{:?}",
                groups[0].issues
            );
        }

        #[test]
        fn long_texts_are_cut_and_the_rest_is_read_on() {
            let long = "T".repeat(100_000);
            let mut bytes = b"S".to_vec();
            bytes.extend((long.len() as u32).to_le_bytes());
            bytes.extend(long.as_bytes());
            bytes.extend(text("next"));
            let mut r = Records {
                from: BufReader::new(Cursor::new(&bytes)),
                pos: 0,
                wide: false,
            };
            let end = bytes.len() as u64;
            assert_eq!(r.text(end, KIND).unwrap(), format!("{}…", "T".repeat(64)));
            assert_eq!(r.text(end, KIND).unwrap(), "next");
        }

        /// Whatever the limit falls on, a character is kept or left out.
        #[test]
        fn texts_are_cut_between_characters() {
            for character in ["é", "語", "📦"] {
                for before in 0..5 {
                    let long = "x".repeat(before) + &character.repeat(40);
                    let mut bytes = text(&long);
                    bytes.extend(text("next"));
                    let mut r = Records {
                        from: BufReader::new(Cursor::new(&bytes)),
                        pos: 0,
                        wide: false,
                    };
                    let end = bytes.len() as u64;
                    let cut = r.text(end, KIND).unwrap();
                    assert_eq!(cut, clip(&long, KIND));
                    let kept = cut.strip_suffix('…').unwrap();
                    assert!(long.starts_with(kept), "{cut}");
                    assert!((61..=64).contains(&kept.len()), "{cut}");
                    assert_eq!(r.text(end, KIND).unwrap(), "next");
                }
            }
            for (length, want) in [(64, 64), (65, 67)] {
                let long = "T".repeat(length);
                assert_eq!(clip(&long, KIND).len(), want);
            }
        }

        #[test]
        fn both_lists_are_needed() {
            let header = |out: &mut Vec<u8>| {
                out.extend(b"Kaydara FBX Binary  \0\x1a\0");
                out.extend(7400u32.to_le_bytes());
            };
            for name in ["Objects", "Connections"] {
                let mut out = Vec::new();
                header(&mut out);
                for _ in 0..2 {
                    let at = out.len();
                    out.extend(record(false, at, name, &[], &[]));
                }
                out.extend([0; 25]);
                assert!(parse(&out).is_err(), "{name} twice");
            }
        }
    }
}

fn human_size(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / (1 << 20) as f64)
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

/// An axis name as (negative, letter): accepts X, -Z, +Y, NEGATIVE_Z...
fn axis(value: &str) -> Result<(bool, &'static str), OpErr> {
    let up = value.trim().to_uppercase().replace([' ', '_'], "");
    let (neg, rest) = if let Some(r) = up.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = up.strip_prefix("NEGATIVE") {
        (true, r)
    } else if let Some(r) = up.strip_prefix('+') {
        (false, r)
    } else if let Some(r) = up.strip_prefix("POSITIVE") {
        (false, r)
    } else {
        (false, up.as_str())
    };
    let letter = match rest {
        "X" => "X",
        "Y" => "Y",
        "Z" => "Z",
        _ => {
            return Err(invalid(format!(
                "unknown axis '{value}' (X, Y, Z, -X, -Y, -Z)"
            )));
        }
    };
    Ok((neg, letter))
}

/// The typed export fields as this exporter's own keyword arguments.
/// has tells whether the operator takes an option.
fn typed_options(
    a: &ExportArgs,
    ext: &str,
    has: impl Fn(&str) -> bool,
    notes: &mut Vec<String>,
) -> Result<Map<String, Value>, OpErr> {
    let fmt = ext.to_uppercase();
    let mut out = Map::new();
    let first = |keys: &[&'static str]| keys.iter().copied().find(|k| has(k));
    if let Some(tri) = a.triangulate {
        match first(&[
            "use_triangles",
            "export_triangulated_mesh",
            "triangulate_meshes",
            "triangulate",
        ]) {
            Some(k) => {
                out.insert(k.into(), json!(tri));
            }
            None if matches!(ext, "glb" | "gltf" | "stl") => {
                if !tri {
                    return Err(invalid(format!(
                        "{fmt} always stores triangles; triangulate=false is not possible"
                    )));
                }
                notes.push(format!("{fmt} always stores triangles."));
            }
            None => {
                return Err(invalid(format!(
                    "the {fmt} exporter has no triangulate option"
                )));
            }
        }
    }
    if let Some(scale) = a.unit_scale {
        if !(scale > 0.0 && scale.is_finite()) {
            return Err(invalid("unit_scale must be a positive number"));
        }
        if !has("global_scale") {
            return Err(invalid(format!(
                "the {fmt} exporter has no scale option (FBX, OBJ, STL, PLY and Alembic do); scale the objects or the scene unit instead"
            )));
        }
        out.insert("global_scale".into(), json!(scale));
    }
    // FBX writes -Z, the other exporters NEGATIVE_Z.
    let short = |(neg, letter): (bool, &str)| format!("{}{letter}", if neg { "-" } else { "" });
    let long =
        |(neg, letter): (bool, &str)| format!("{}{letter}", if neg { "NEGATIVE_" } else { "" });
    if let Some(f) = &a.axis_forward {
        let ax = axis(f)?;
        if has("axis_forward") {
            out.insert("axis_forward".into(), json!(short(ax)));
        } else if has("forward_axis") {
            out.insert("forward_axis".into(), json!(long(ax)));
        } else if has("export_global_forward_selection") {
            out.insert("export_global_forward_selection".into(), json!(long(ax)));
            out.insert("convert_orientation".into(), json!(true));
        } else {
            return Err(invalid(format!(
                "the {fmt} exporter has no forward axis option"
            )));
        }
    }
    if let Some(u) = &a.axis_up {
        let ax = axis(u)?;
        if has("axis_up") {
            out.insert("axis_up".into(), json!(short(ax)));
        } else if has("up_axis") {
            out.insert("up_axis".into(), json!(long(ax)));
        } else if has("export_global_up_selection") {
            out.insert("export_global_up_selection".into(), json!(long(ax)));
            out.insert("convert_orientation".into(), json!(true));
        } else if has("export_yup") {
            match ax {
                (false, "Y") => out.insert("export_yup".into(), json!(true)),
                (false, "Z") => out.insert("export_yup".into(), json!(false)),
                _ => {
                    return Err(invalid(format!(
                        "the {fmt} exporter writes Y or Z up, not {u}"
                    )));
                }
            };
        } else {
            return Err(invalid(format!("the {fmt} exporter has no up axis option")));
        }
    }
    Ok(out)
}

/// The object types a format writes as meshes, and what an object needs to
/// be written: glTF skips objects without faces, OBJ those without vertices,
/// the others write even an empty mesh. Text and surfaces become meshes in
/// every format but Alembic, curves in all but USD and Alembic (which keep
/// them as curves), metaballs in all but glTF.
fn mesh_kinds(ext: &str) -> (&'static [&'static str], &'static str) {
    const ALL: &[&str] = &["MESH", "CURVE", "FONT", "SURFACE", "META"];
    match ext {
        "glb" | "gltf" => (&["MESH", "CURVE", "FONT", "SURFACE"], "faces"),
        "obj" => (ALL, "vertices"),
        "usd" | "usdc" | "usda" | "usdz" => (&["MESH", "FONT", "SURFACE", "META"], "any"),
        "abc" => (&["MESH", "META"], "any"),
        _ => (ALL, "any"),
    }
}

/// The FBX exporter's own choice of objects, shared by the geometry an
/// export should hold and the shape key and bone check.
const FBX_CHOICE: &CStr = cr#"
import bpy

def exported(kw, targets):
    """The objects the FBX exporter takes, by its filters in its order: a
    collection's objects, in the view layer or not, else the context's."""
    context = bpy.context
    coll = None
    if kw.get("use_active_collection"):
        coll = context.view_layer.active_layer_collection.collection
    elif kw.get("collection"):
        coll = bpy.data.collections.get((kw["collection"], None))
    if coll:
        objs = coll.all_objects
        if kw.get("use_selection"):
            # The bridge selected the named objects for the export only.
            objs = [o for o in objs if (o in targets if targets else o.select_get())]
    elif kw.get("use_selection"):
        objs = targets or context.selected_objects
    else:
        objs = context.view_layer.objects
    if kw.get("use_visible"):
        objs = [o for o in objs if o.visible_get()]
    return sorted(objs, key=lambda o: o.name)

def taken(kw):
    """The object types the exporter takes: its default only when the option
    is absent, so an empty list takes nothing."""
    from io_scene_fbx.fbx_utils import BLENDER_OTHER_OBJECT_TYPES
    types = kw.get("object_types")
    types = set(("EMPTY", "CAMERA", "LIGHT", "ARMATURE", "MESH", "OTHER") if types is None else types)
    if "OTHER" in types:
        types |= BLENDER_OTHER_OBJECT_TYPES
    return types

def instanced(objs, types):
    """(object, instancer's name) for each instance the exporter writes on
    top of the objects themselves. It never writes instances of armatures."""
    instancers = {o for o in objs if o.type in types and o.is_instancer}
    if not instancers:
        return
    for i in bpy.context.evaluated_depsgraph_get().object_instances:
        if i.is_instance and i.parent and i.parent.original in instancers:
            o = i.instance_object.original
            if o.type in types and o.type != "ARMATURE":
                yield o, i.parent.name

def label(o):
    return f"{o.name} ({o.library.name})" if o.library else o.name
"#;

/// Helpers for verify_reimport: what an export should contain, and a
/// scratch import that removes every datablock it brought in. Run after
/// FBX_CHOICE.
const VERIFY: &CStr = cr#"
import json
from collections import Counter

import bpy

SHOWN = 8       # objects named in the line of text
LISTED = 100    # objects in the data
EXPANDED = 1000000  # objects counted in collection instances
OWN = "makes instances of its own, or can: the exporter does not write those inside an instance"
WHOLE = "export_hierarchy_full_collections can change what is written of it: export without that option"
SKIP = {"window_managers", "screens", "workspaces"}

def ids():
    out = {}
    for p in bpy.data.bl_rna.properties:
        if p.type != "COLLECTION" or p.identifier in SKIP:
            continue
        coll = getattr(bpy.data, p.identifier, None)
        try:
            items = list(coll)
        except TypeError:
            continue
        for i in items:
            if isinstance(i, bpy.types.ID):
                out[i.as_pointer()] = i
    return out

def geometry(objs, evaluated, kinds=("MESH",), needs="any", fbx=False):
    """Objects written as meshes, their triangles and the materials their
    faces use. kinds are the object types the format writes as meshes;
    curves, text, surfaces and metaballs have no mesh of their own, so they
    are always measured evaluated. needs is what an object must have to be
    written: "faces", "vertices" or "any". For FBX, objs holds an object
    once per record, and only evaluated tells whether modifiers are applied."""
    live = evaluated or not fbx and any(o.type in kinds and o.type != "MESH" for o in objs)
    dg = bpy.context.evaluated_depsgraph_get() if live else None
    count = tris = 0
    mats = set()
    for o, copies in Counter(objs).items():
        if o.type not in kinds:
            continue
        found = measured(o, dg if evaluated or o.type != "MESH" else None, needs, fbx)
        if found is None:
            continue
        count += copies
        tris += copies * found[0]
        mats |= found[1]
    return count, tris, len(mats)

def measured(o, dg, needs, fbx):
    """(triangles, materials) of one object's mesh, or None when the format
    writes no mesh for it. FBX writes one for every object. FBX and glTF
    (needs "faces") tell materials apart by datablock, since a linked and a
    local one can share a name."""
    exact = fbx or needs == "faces"
    src = o.evaluated_get(dg) if dg else o
    if exact and dg and (o.type != "MESH" or not o.visible_get()):
        # As the exporter evaluates it: what the view layer does not show can
        # have an evaluated copy whose modifiers have not run yet.
        me = src.to_mesh(preserve_all_data_layers=True, depsgraph=dg)
    elif dg or o.type != "MESH":
        me = src.to_mesh()
    else:
        me = o.data
    if me is None:
        return (0, set()) if fbx else None
    if needs == "faces" and not me.polygons or needs == "vertices" and not me.vertices:
        if dg or o.type != "MESH":
            src.to_mesh_clear()
        return None
    tris = len(me.loops) - 2 * len(me.polygons)
    idx = [0] * len(me.polygons)
    me.polygons.foreach_get("material_index", idx)
    slots = src.material_slots
    mats = {slots[i].material for i in set(idx) if i < len(slots) and slots[i].material is not None}
    mats = {m.original if exact else m.name for m in mats}
    if dg or o.type != "MESH":
        src.to_mesh_clear()
    return tris, mats

def fbx_geometry(kw, targets, evaluated, *_):
    """What the FBX file should hold, by the exporter's own choice."""
    from io_scene_fbx.fbx_utils import BLENDER_OBJECT_TYPES_MESHLIKE
    kw = json.loads(kw)
    objs = exported(kw, targets)
    types = taken(kw)
    records = objs + [o for o, _ in instanced(objs, types)]
    meshlike = types & BLENDER_OBJECT_TYPES_MESHLIKE
    return geometry(records, evaluated, meshlike, fbx=True)

def gltf_filters(kw, targets):
    """The filters of the glTF exporter's tree (io_scene_gltf2, filter_tag):
    whether an object is in the exported collection, and whether the other
    options keep it. An instanced object is neither selected nor hidden with
    the eye itself: its instance is. And {object: its users_collection}, which
    takes a pass over the file for each object when read from Blender."""
    context = bpy.context
    members = None
    if kw.get("collection"):
        coll = bpy.data.collections.get((kw["collection"], None))
        members = set(coll.all_objects) if coll else set()
    elif kw.get("use_active_collection"):
        coll = context.collection
        nested = kw.get("use_active_collection_with_nested", True)
        members = set(coll.all_objects if nested else coll.objects)
    left_out = bpy.data.collections.get("glTF_not_exported")

    homes = {}
    for c in [*bpy.data.collections, *(s.collection for s in bpy.data.scenes)]:
        for o in c.objects:
            homes.setdefault(o, []).append(c)

    def member(o):
        return members is None or o in members

    def kept(o, instanced=False):
        if left_out and o.name in left_out.objects:
            return False
        if kw.get("use_selection") and not instanced and not (o in targets if targets else o.select_get()):
            return False
        if kw.get("use_visible") and (
            not instanced and not o.visible_get()
            or o.hide_viewport or all(c.hide_viewport for c in homes.get(o, ()))
        ):
            return False
        if kw.get("use_renderable") and (
            o.hide_render or all(c.hide_render for c in homes.get(o, ()))
        ):
            return False
        if o.type == "CAMERA" and not kw.get("export_cameras"):
            return False
        if o.type == "LIGHT" and not kw.get("export_lights"):
            return False
        return True

    return member, kept, homes

def gltf_taken(kw, targets):
    """The scene objects the glTF exporter takes."""
    member, kept, _ = gltf_filters(kw, targets)
    return sorted((o for o in bpy.context.scene.objects if member(o) and kept(o)), key=lambda o: o.name)

def instances(o):
    """The collection the object instances, if any."""
    return o.instance_collection if o.instance_type == "COLLECTION" else None

def gltf_instances(kw, targets):
    """What the collection instances the glTF exporter takes hold: (the
    copies of each object, those outside the exported collection, {what may
    not be written that way: why}). The exporter writes exactly what an
    instance holds when each object is linked first to the collection it is
    reached through, as its parent and children are. What it does with
    anything else is not predicted."""
    unsure = {}
    try:
        found = gltf_expanded(kw, targets, unsure.setdefault)
        if sum(found.values()) > EXPANDED:
            raise ValueError(f"more than {EXPANDED} objects")
    except Exception as e:
        return Counter(), set(), {bpy.context.scene: f"its collection instances could not be counted: {e}"}
    held = Counter({o: n for (o, chosen), n in found.items() if chosen})
    return held, {o for o, chosen in found if not chosen}, unsure

def gltf_expanded(kw, targets, doubt):
    """{(object, whether it is in the exported collection): copies} for all
    instances. Calls doubt(what, why)."""
    top = bpy.context.scene.collection
    whole = kw.get("export_hierarchy_full_collections")
    root = whole and kw.get("collection") and bpy.data.collections.get(kw["collection"])
    if root and (root.library or root not in [top, *top.children_recursive]):
        doubt(root, WHOLE)
    makers = [o for o in bpy.data.objects if instances(o)]
    if not makers:
        return Counter()
    # Without a collection, the exporter takes every scene unless told not to.
    for other in () if kw.get("use_active_scene") or kw.get("collection") else bpy.data.scenes:
        if other != bpy.context.scene and not set(makers).isdisjoint(other.collection.all_objects):
            doubt(other, "it has collection instances, and only the active scene is counted and checked: export with use_active_scene=true")
    scene = set(top.all_objects)
    children = {}
    for o in bpy.data.objects:
        if o.parent:
            children.setdefault(o.parent, []).append(o)
    # The exporter goes by parents, so it leaves the scene or misses a part.
    astray = [o for p, own in children.items() for o in own if (o in scene) != (p in scene)]
    for o in astray:
        doubt(o, "it or its parent is not in the scene")
    makers = [o for o in makers if o in scene]
    for o in makers if whole else ():
        doubt(o, WHOLE)
    member, kept, homes = gltf_filters(kw, targets)
    known = {}

    def animated(o):
        return o and (o.animation_data or animated(o.parent))

    def check(o):
        p = o.parent
        if o.is_instancer and not instances(o) and (o.instance_type != "COLLECTION" or o in children):
            doubt(o, OWN)
        if p and o.parent_type == "BONE" and o.parent_bone and o.parent_bone not in (p.pose.bones if p.pose else ()):
            doubt(o, "its parent bone does not exist")
        rigs = {m.object for m in o.modifiers if m.type == "ARMATURE" and m.object}
        if rigs and not (rigs == {p} and member(p) and kept(p, True)):
            doubt(o, "its armature is not its parent, or is left out")
        if instances(o) and o.instance_collection.instance_offset.length:
            flat = kw.get("export_hierarchy_flatten_objs")
            if o in children:
                doubt(o, "it has children, which the offset of the collection it instances moves in the file")
            elif flat or kw.get("export_animations", True) and animated(o):
                option = "export_hierarchy_flatten_objs" if flat else "export_animations"
                doubt(o, f"{option} misplaces what it instances, by the offset of '{instances(o).name}': set that offset to 0, or switch the option off")

    def contents(coll):
        if coll in known:
            if known[coll] is None:
                doubt(coll, "it instances itself")
            return known[coll] or {}
        known[coll] = None
        out, colls, done, todo = Counter(), set(), set(), [coll]
        tree = {coll, *coll.children_recursive}
        while todo:
            c = todo.pop()
            if c in colls or colls and c.name == coll.name:
                doubt(c, f"it is in '{coll.name}' twice, or has the same name")
                continue
            colls.add(c)
            todo.extend(c.children)
            own = set(c.objects)
            for o in c.objects:
                check(o)
                first, both = homes[o][0], [h.name for h in homes[o] if h in tree]
                if len(both) > 1:
                    doubt(o, f"'{coll.name}' holds it in both '{both[0]}' and '{both[1]}': remove it from one of them")
                elif first != c:
                    doubt(o, f"Blender lists it in '{first.name}' first, not in '{c.name}': remove it from '{first.name}', or instance a separate copy of it")
                elif not own.issuperset(children.get(o, ())) or o.parent and o.parent not in own:
                    doubt(o, f"it, its parent and its children are not all in '{c.name}': move them into one collection")
                if o not in done and kept(o, True):
                    done.add(o)
                    out[o, member(o)] += 1
                    for (x, chosen), n in contents(instances(o)).items() if instances(o) else ():
                        out[x, chosen and member(o)] += n
        known[coll] = out
        return out

    found = Counter()
    for e in makers:
        if member(e) and kept(e):
            found.update(contents(instances(e)))
            while e:
                check(e)
                e = e.parent
    return found

def gltf_geometry(kw, targets, evaluated, kinds, needs):
    """What the glTF file should hold: the scene objects the exporter takes
    and everything their instances hold."""
    kw = json.loads(kw)
    return geometry(Counter(gltf_taken(kw, targets)) + gltf_instances(kw, targets)[0], evaluated, kinds, needs)

def gltf_unverified(_, kw, targets):
    """[the line for the reply, the findings], or [None, None], as JSON: why
    the collection instances in the file cannot be verified."""
    kw = json.loads(kw)
    held, _, unsure = gltf_instances(kw, targets)
    dg = bpy.context.evaluated_depsgraph_get()
    makers = [o for o in gltf_taken(kw, targets) if instances(o)]
    # What the viewport shows is evaluated for certain. Anything else can be
    # written where it was before, which only shows when nothing else moves it.
    shown = {i.object.original for i in dg.object_instances if i.is_instance} if held else set()
    shown.update(o for o in makers if o.visible_get())
    for o in dict.fromkeys([*makers, *held]):
        copy = o.evaluated_get(dg)
        moved = o.parent or o.constraints or o.animation_data or o.matrix_world != o.matrix_basis
        if not copy.is_evaluated or o not in shown and moved:
            unsure.setdefault(o, "it is switched off, so Blender may not have evaluated it")
        # Older Blender versions cannot tell what Geometry Nodes make.
        elif any(p.settings.render_type in {"OBJECT", "COLLECTION"} for p in o.particle_systems) or (
            any(m.type == "NODES" and m.show_viewport for m in o.modifiers)
            and (o not in shown or not hasattr(copy, "evaluated_geometry") or copy.evaluated_geometry().instances_pointcloud() is not None)
        ):
            unsure.setdefault(o, OWN)
    if not unsure:
        return json.dumps([None, None])
    return json.dumps([f"Collection instances: NOT VERIFIED, so parity is false. {reasons(unsure)}.", {
        "status": "not_verified",
        "count": len(unsure),
        "objects": [{"object": label(o), "reason": why} for o, why in list(unsure.items())[:LISTED]],
    }])

def reasons(unsure):
    text = "; ".join(f"{label(o)} ({why})" for o, why in list(unsure.items())[:SHOWN])
    return text + (f"; {len(unsure) - SHOWN} more" if len(unsure) > SHOWN else "")

def modifiers_lost(fmt, kw, targets):
    """[the line for the reply, the findings], or [None, None], as JSON: the
    objects the FBX or glTF exporter writes without their modifiers, since
    the view layer does not evaluate them and it gets their own data."""
    kw = json.loads(kw)
    if fmt == "fbx":
        types = taken(kw)
        objs = [o for o in exported(kw, targets) if o.type in types]
        # Left to the armature that is written with the mesh.
        no_armature = "ARMATURE" in types
    else:
        objs = dict.fromkeys([*gltf_taken(kw, targets), *gltf_instances(kw, targets)[0]])
        no_armature = kw.get("export_skins", True)
    dg = bpy.context.evaluated_depsgraph_get()
    lost = []
    for o in objs:
        if o.type not in {"MESH", "CURVE", "SURFACE", "FONT"} or o.evaluated_get(dg).is_evaluated:
            continue
        # Both exporters evaluate for the viewport.
        mods = [m for m in o.modifiers if m.show_viewport]
        if fmt == "fbx" and o.type == "MESH" and kw.get("use_subsurf"):
            # The last subdivision is written as a setting, never applied.
            smooth = [
                m for m in o.modifiers
                if (m.show_render or m.show_viewport) and m.type == "SUBSURF" and m.subdivision_type == "CATMULL_CLARK"
            ]
            mods = [m for m in mods if m not in smooth[-1:]]
        names = [
            m.name for m in mods
            if not (
                m.type == "COLLISION"
                or m.type == "SUBSURF" and m.levels == 0
                or m.type == "ARMATURE" and (not m.object or no_armature and o.type == "MESH")
                # These leave a mesh as it is. width also holds the percent.
                or m.type == "BEVEL" and m.width == 0
                or m.type == "DECIMATE" and m.decimate_type == "COLLAPSE" and m.ratio == 1
                or m.type == "BOOLEAN" and (
                    m.object is None if m.operand_type == "OBJECT"
                    # The exact solver merges a mesh even with no operand.
                    else m.collection is None and m.solver != "EXACT"
                )
                or m.type == "NODES" and m.node_group is None
                or m.type == "ARRAY" and m.fit_type == "FIXED_COUNT" and m.count == 1
                and m.start_cap is None and m.end_cap is None
            )
        ]
        if names:
            lost.append({"object": label(o), "modifiers": names})
    if not lost:
        return json.dumps([None, None])
    shown = ", ".join(r["object"] for r in lost[:SHOWN])
    if len(lost) > SHOWN:
        shown += f"; {len(lost) - SHOWN} more"
    line = (
        f"Modifiers not applied: {shown}. Blender does not evaluate an object that is switched off, "
        "so the file holds these meshes without their modifiers. Switch them on (enable their "
        "collection in the view layer and clear Disable in Viewports) and export again."
    )
    return json.dumps([line, {"count": len(lost), "objects": lost[:LISTED]}])

def begin(name):
    vl = bpy.context.view_layer
    sc = bpy.context.scene
    state = {
        "before": ids(),
        "timing": (sc.frame_start, sc.frame_end, sc.frame_current, sc.render.fps, sc.render.fps_base),
        "selected": [o for o in vl.objects if o.select_get()],
        "active": vl.objects.active,
        "layer": vl.active_layer_collection,
    }
    coll = bpy.data.collections.new(name)
    bpy.context.scene.collection.children.link(coll)
    vl.active_layer_collection = vl.layer_collection.children[coll.name]
    return state

def measure(state):
    new = [i for p, i in ids().items() if p not in state["before"]]
    return geometry([i for i in new if isinstance(i, bpy.types.Object)], False)

def finish(state):
    vl = bpy.context.view_layer
    try:
        vl.active_layer_collection = state["layer"]
    except Exception:
        pass
    new = [i for p, i in ids().items() if p not in state["before"]]
    if new:
        bpy.data.batch_remove(new)
    # Drops the view layer's entries for the removed objects.
    vl.update()
    # Importers set the frame range and rate to the file's.
    sc = bpy.context.scene
    start, end, current, sc.render.fps, sc.render.fps_base = state["timing"]
    sc.frame_start = start
    sc.frame_end = end
    if sc.frame_current != current:
        sc.frame_set(current)
    for o in vl.objects:
        o.select_set(False)
    for o in state["selected"]:
        try:
            o.select_set(True)
        except Exception:
            pass
    vl.objects.active = state["active"]
    return len([p for p in ids() if p not in state["before"]])

def written(objs, visibility, layer_only):
    """The objects an exporter writes, and (name, reason) for those it
    leaves out. visibility "viewport" keeps what the viewport shows,
    "render" what renders show; layer_only leaves out objects of
    collections the view layer excludes."""
    layer = set()
    def walk(lc):
        # A child can be kept in the view layer when its parent is excluded.
        if not lc.exclude:
            layer.update(lc.collection.objects)
        for child in lc.children:
            walk(child)
    walk(bpy.context.view_layer.layer_collection)
    shown = rendered = None
    if visibility == "viewport":
        shown = {o.original for o in bpy.context.evaluated_depsgraph_get().objects}
    elif visibility == "render":
        rendered = set()
        def mark(c):
            if not c.hide_render:
                rendered.add(c)
                for child in c.children:
                    mark(child)
        mark(bpy.context.scene.collection)
    keep, left = [], []
    for o in objs:
        if layer_only and o not in layer:
            left.append((o.name, "in an excluded collection"))
        elif shown is not None and o not in shown:
            left.append((o.name, "hidden in the viewport"))
        elif rendered is not None and (o.hide_render or not any(c in rendered for c in o.users_collection)):
            left.append((o.name, "hidden from renders"))
        else:
            keep.append(o)
    return keep, left

def choice(fmt, kw, targets, asked, visibility, layer_only):
    """written() for every format, and what is not counted. FBX and glTF
    choose by filters of their own, the ones their checks use, so what those
    keep is what counts."""
    kw = json.loads(kw)
    if fmt in {"glb", "gltf"}:
        objs = gltf_taken(kw, targets)
        held, beyond, unsure = gltf_instances(kw, targets)
        if unsure:
            return objs, [], f"Objects inside collection instances are not counted: {reasons(unsure)}."
        why = "instanced, and not in the exported collection itself"
        return objs + list(held.elements()), [(name, why) for name in sorted({o.name for o in beyond})], None
    if fmt != "fbx":
        return *written(asked, visibility, layer_only), None
    types = taken(kw)
    objs = [o for o in exported(kw, targets) if o.type in types]
    if kw.get("use_active_collection") or kw.get("collection"):
        # A collection's objects are written in the view layer or not.
        return objs, [], None
    # The options can override the selection asked for.
    scene = bpy.context.scene.objects
    asked = (targets or [o for o in scene if o.select_get()]) if kw.get("use_selection") else scene
    keep, left = written([o for o in asked if o.type in types], visibility, layer_only)
    kept = set(keep)
    return [o for o in objs if o in kept], left, None
"#;

/// Imports the written file into a scratch collection, measures it and
/// removes everything the import created. Returns the measurement and how
/// many datablocks could not be removed.
fn reimport<'py>(
    py: Python<'py>,
    helpers: &Bound<'py, PyDict>,
    path: &str,
    ext: &str,
) -> Result<(Value, usize), OpErr> {
    let Some(op_path) = importer(ext) else {
        return Err(invalid(format!("cannot re-import '.{ext}' to verify it")));
    };
    let call = |name: &str, args: (Obj<'py>,)| -> Result<Obj<'py>, OpErr> {
        helpers
            .get_item(name)?
            .ok_or_else(|| invalid("the verify helper is missing"))?
            .call1(args)
            .map_err(|e| invalid(format!("verify_reimport failed: {}", describe(py, &e))))
    };
    let state = call(
        "begin",
        (pyo3::types::PyString::new(py, "_bmcp_verify_reimport").into_any(),),
    )?;
    let measured = (|| {
        let op = bpy(py)?.g("ops")?.path(op_path)?;
        let mut base = Map::new();
        base.insert("filepath".into(), json!(path));
        if matches!(ext, "glb" | "gltf") {
            // The mesh it draws bones with is not in the file.
            base.insert("disable_bone_shape".into(), json!(true));
        }
        let kw = op_kwargs(py, &op, &base, &Map::new())?;
        let ov = ctx::enter(py)?;
        let result = call_op(py, op_path, &kw);
        ov.exit();
        result?;
        call("measure", (state.clone(),))
    })();
    let left: usize = call("finish", (state,))?.extract()?;
    Ok((geometry_json(&measured?)?, left))
}

/// The (mesh objects, triangles, materials) tuple of the geometry helper.
fn geometry_json(v: &Obj<'_>) -> PyResult<Value> {
    let (objects, triangles, materials): (u64, u64, u64) = v.extract()?;
    Ok(json!({"objects": objects, "triangles": triangles, "materials": materials}))
}

/// Compares the shape keys and bones an FBX export should hold with the
/// records of the written file. Re-imported datablocks cannot be paired by
/// name: Blender renames those the scene already has, and cuts long names.
/// Run after FBX_CHOICE.
const RIG: &CStr = cr#"
import json
from collections import Counter

import bpy

SHOWN = 8       # findings named per list in a line of text
LISTED = 100    # findings per list in the data
CLIPS = "Animation clips are not checked: use verify_fbx_anim from the blender-export-pipelines skill."
# What armature_nodetype makes of an armature object's model.
ARMATURE = {"NULL": b"Null", "ROOT": b"Root", "LIMBNODE": b"LimbNode"}

def written(o):
    """The name the exporter writes for an object."""
    return f"{o.name}_L_{o.library.name}" if o.library else o.name

def shapes(o):
    """The names of a mesh's shape keys, without the reference key."""
    k = o.data.shape_keys
    return [b.name for b in k.key_blocks if b != k.reference_key] if k else []

def expect(objs, kw):
    """(mesh, shape names), (armature, (bone, parent)) and what cannot be
    compared, for the exported objects."""
    types = taken(kw)
    meshes, armatures, unsure = [], [], {}
    for o in objs:
        if o.type not in types:
            continue
        if o.type == "MESH":
            names = shapes(o)
            if names:
                meshes.append((o, names))
        elif o.type == "ARMATURE":
            # As the exporter: the deform bones and all their ancestors.
            kept = set()
            for bone in o.data.bones:
                if kw.get("use_armature_deform_only") and not bone.use_deform:
                    continue
                while bone and bone.name not in kept:
                    kept.add(bone.name)
                    bone = bone.parent
            armatures.append((o, [
                (b.name, b.parent.name if b.parent else None) for b in o.data.bones if b.name in kept
            ]))
    direct = set(objs)
    for o, instancer in instanced(objs, types):
        if o not in direct and o.type == "MESH" and shapes(o):
            unsure.setdefault(label(o), f"instanced by '{instancer}', and instances are not compared")
    return meshes, armatures, list(unsure.items())

def read(path):
    """The models, geometries and deformers of an FBX file, what is linked
    under each, and whether it holds animation."""
    from io_scene_fbx import parse_fbx
    part = {e.id: e.elems for e in parse_fbx.parse(path)[0].elems}
    nodes, animated = {}, False
    for e in part[b"Objects"]:
        if e.id == b"AnimationStack":
            animated = True
        elif e.id in (b"Model", b"Geometry", b"Deformer"):
            uid, name, kind = e.props[:3]
            nodes[uid] = (e.id, name.split(b"\0")[0].decode("utf-8", "replace"), kind)
    links = {}
    for c in part[b"Connections"]:
        if c.props[0] == b"OO" and c.props[1] in nodes:
            links.setdefault(c.props[2], []).append(c.props[1])
    return nodes, links, animated

def listing(records, show):
    """'Body: Smile, Blink; Head: Jaw; 5 more'"""
    groups = {}
    for r in records[:SHOWN]:
        owner, name = show(r)
        groups.setdefault(owner, []).append(name)
    parts = [f"{owner}: {', '.join(names)}" for owner, names in groups.items()]
    if len(records) > SHOWN:
        parts.append(f"{len(records) - SHOWN} more")
    return "; ".join(parts)

def doubts(unsure):
    """The owners that cannot be compared, together where the reason is one."""
    groups = {}
    for owner, reason in unsure[:SHOWN]:
        groups.setdefault(reason, []).append(owner)
    parts = [f"{', '.join(owners)} ({reason})" for reason, owners in groups.items()]
    if len(unsure) > SHOWN:
        parts.append(f"{len(unsure) - SHOWN} more")
    return "; ".join(parts)

def check(path, kw, targets):
    """[the line for the reply or None, the findings or None], as JSON."""
    kw = json.loads(kw)
    objs = exported(kw, targets)
    meshes, armatures, unsure = expect(objs, kw)
    # The exporter keys an object by the name it writes: two objects of one
    # written name become a single record.
    sources = Counter(written(o) for o in objs)
    nodes, links, animated = read(path)
    keys = sum(len(names) for _, names in meshes)
    bones = sum(len(expected) for _, expected in armatures)
    if not (keys or bones or unsure):
        return json.dumps([CLIPS if animated or armatures else None, None])

    # An importer builds the scene from the root, id 0: a model that no chain
    # of parents joins to it is not loaded.
    reached, stack = set(), [0]
    while stack:
        for child in links.get(stack.pop(), ()):
            if nodes[child][0] == b"Model" and child not in reached:
                reached.add(child)
                stack.append(child)
    # How many parents each model has among the models and the root.
    parents = Counter(
        child
        for parent, children in links.items()
        if parent == 0 or parent in nodes and nodes[parent][0] == b"Model"
        for child in children
    )

    def models(kind):
        out = {}
        for uid, (cls, name, sub) in nodes.items():
            if cls == b"Model" and sub == kind:
                out.setdefault(name, []).append(uid)
        return out

    def under(uid, cls, kind):
        return [c for c in links.get(uid, ()) if nodes[c][0] == cls and nodes[c][2] == kind]

    def doubt(o, found, kind):
        """Whether the object's record cannot be told from another's."""
        name = written(o)
        if sources[name] > 1:
            unsure.append((label(o), f"{sources[name]} exported objects are written as '{name}'"))
        elif len(found) > 1:
            unsure.append((label(o), f"the file holds {len(found)} {kind} named '{name}'"))
        else:
            return False
        return True

    lost_keys, lost_bones, moved = [], [], []
    by_name = models(b"Mesh")
    for o, names in meshes:
        found = by_name.get(written(o), [])
        if doubt(o, found, "mesh objects"):
            continue
        have = {
            nodes[channel][1]
            for model in found
            if model in reached
            for geometry in under(model, b"Geometry", b"Mesh")
            for blend in under(geometry, b"Deformer", b"BlendShape")
            for channel in under(blend, b"Deformer", b"BlendShapeChannel")
            if under(channel, b"Geometry", b"Shape")
        }
        lost_keys += [{"object": label(o), "name": n} for n in names if n not in have]
    by_name = models(ARMATURE.get(kw.get("armature_nodetype", "NULL")))
    for o, expected in armatures:
        if not expected:
            continue
        found = by_name.get(written(o), [])
        if doubt(o, found, "armature or bone records"):
            continue
        have, seen, torn = {}, set(), None
        stack = [(model, None) for model in found if model in reached]
        while stack:
            node, parent = stack.pop()
            for child in under(node, b"Model", b"LimbNode"):
                if parents[child] > 1:
                    torn = child
                if child not in seen:
                    seen.add(child)
                    have.setdefault(nodes[child][1], []).append(parent)
                    stack.append((child, nodes[child][1]))
        if torn:
            unsure.append((label(o), f"bone '{nodes[torn][1]}' has {parents[torn]} parent connections"))
            continue
        for bone, parent in expected:
            if bone not in have:
                lost_bones.append({"armature": label(o), "name": bone})
            elif parent not in have[bone]:
                moved.append({"armature": label(o), "name": bone,
                              "parent": parent, "found_parent": have[bone][0]})

    lost = bool(lost_keys or lost_bones or moved)
    status = "lost" if lost else "not_verified" if unsure else "match"
    line = ["Shape keys and bones (read from the FBX records):"]
    if status == "match":
        line.append(f"match ({keys} shape key(s), {bones} bone(s)).")
    else:
        line.append(f"{'MISMATCH' if lost else 'NOT VERIFIED'}, so parity is false.")
    if lost_keys:
        line.append(f"Lost shape keys: {listing(lost_keys, lambda r: (r['object'], r['name']))}.")
    if lost_bones:
        line.append(f"Lost bones: {listing(lost_bones, lambda r: (r['armature'], r['name']))}.")
    if moved:
        line.append("Bones under another parent: " + listing(moved, lambda r: (
            r["armature"],
            f"{r['name']} (under {r['found_parent'] or 'the armature'}, not {r['parent'] or 'the armature'})",
        )) + ".")
    if unsure:
        line.append(f"Not verified: {doubts(unsure)}.")
    line.append(CLIPS)
    return json.dumps([" ".join(line), {
        "status": status,
        "shape_keys": {"expected": keys, "lost_count": len(lost_keys), "lost": lost_keys[:LISTED]},
        "bones": {"expected": bones, "lost_count": len(lost_bones), "lost": lost_bones[:LISTED],
                  "reparented_count": len(moved), "reparented": moved[:LISTED]},
        "not_verified_count": len(unsure),
        "not_verified": [{"owner": o, "reason": r} for o, r in unsure[:LISTED]],
        "animation_clips": "not checked",
    }])
"#;

/// The line about shape keys and bones for the reply of a verified FBX
/// export, and the findings when there was anything to compare. A check that
/// fails is "not verified", never a pass.
fn check_rig(
    py: Python<'_>,
    path: &str,
    kw: Map<String, Value>,
    targets: &[Obj<'_>],
) -> (Option<String>, Option<Value>) {
    let checked = (|| -> PyResult<(Option<String>, Option<Value>)> {
        let helpers = PyDict::new(py);
        py.run(FBX_CHOICE, Some(&helpers), None)?;
        py.run(RIG, Some(&helpers), None)?;
        let report: String = helpers
            .as_any()
            .get_item("check")?
            .call1((path, Value::Object(kw).to_string(), targets.to_vec()))?
            .extract()?;
        serde_json::from_str(&report)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
    })();
    checked.unwrap_or_else(|e| {
        let why: String = describe(py, &e).chars().take(500).collect();
        (
            Some(format!(
                "Shape keys and bones (read from the FBX records): NOT VERIFIED, so parity is false. The check failed: {why} \
                 Animation clips are not checked: use verify_fbx_anim from the blender-export-pipelines skill."
            )),
            Some(json!({"status": "not_verified", "reason": why})),
        )
    })
}

/// Reads the vertex colors back from a USD file Blender just wrote. pxr is
/// USD's own Python module and ships with Blender.
const USD_COLORS: &CStr = cr##"
import json
import os
import re

import bpy

NAMES = "userProperties:blender:"
SHOWN = 8           # meshes named in a line of text
LINE = 4000         # UTF-8 bytes they may take, separators and all
LISTED = 100        # meshes in the data
DATA = 150000       # characters they may take
NESTED = 16         # colors named per mesh
TEXT_FILE = 128     # MiB; text is parsed whole, binary files are not

def authored(prim, name):
    a = prim.GetAttribute(name)
    return a.Get() if a and a.HasAuthoredValue() else None

def read(path):
    """One row per mesh prim, with the color primvars that hold values."""
    from pxr import Sdf, Usd, UsdGeom
    with open(path, "rb") as f:
        text = f.read(5) == b"#usda"
    if text and os.path.getsize(path) > TEXT_FILE << 20:
        raise RuntimeError(f"this text USD file is over the {TEXT_FILE} MiB that are read back; export .usdc to have it checked")
    # An anonymous layer is always read fresh from the disk, and does not
    # stay registered under the path, which would block the next export.
    layer = Sdf.Layer.OpenAsAnonymous(os.path.abspath(path))
    if layer is None:
        raise RuntimeError("USD could not open the file")
    stage = Usd.Stage.Open(layer)
    rows = []
    for prim in Usd.PrimRange.Stage(stage, Usd.TraverseInstanceProxies()):
        if not prim.IsA(UsdGeom.Mesh):
            continue
        held = [v for v in UsdGeom.PrimvarsAPI(prim).GetPrimvars() if v.HasAuthoredValue()]
        colors = [
            {"primvar": str(v.GetPrimvarName()), "type": str(v.GetTypeName()), "interpolation": str(v.GetInterpolation())}
            for v in held if v.GetTypeName().role == "Color"
        ]
        rows.append({
            "prim": str(prim.GetPath()),
            "object": authored(prim, NAMES + "object_name") or authored(prim.GetParent(), NAMES + "object_name"),
            "mesh": authored(prim, NAMES + "data_name"),
            "colors": colors,
            "display_color": any(c["primvar"] == "displayColor" for c in colors),
            "display_opacity": any(v.GetPrimvarName() == "displayOpacity" for v in held),
            "dropped": None,
            "unmatched": None,
        })
    return rows

def compare(rows):
    """Fills in the color attributes a mesh has in Blender and not in the
    file. Rows stay None where the scene cannot tell: modifiers can give
    the exporter another mesh than the one at hand."""
    objects = {}
    for o in bpy.data.objects:
        objects.setdefault(o.name, []).append(o)
    for r in rows:
        found = objects.get(r["object"], [])
        if len(found) != 1 or found[0].type != "MESH" or found[0].modifiers:
            continue
        written = {c["primvar"] for c in r["colors"]}
        # Names that start with a dot are Blender's internal ones.
        absent = [
            a.name for a in found[0].data.attributes
            if a.data_type in ("FLOAT_COLOR", "BYTE_COLOR") and not a.name.startswith(".") and a.name not in written
        ]
        # USD keeps plain identifiers. Another name may have been changed,
        # and be in the file as something else.
        plain = [bool(re.fullmatch("[A-Za-z_][A-Za-z0-9_]*", n)) for n in absent]
        r["dropped"] = [n for n, p in zip(absent, plain) if p]
        r["unmatched"] = [n for n, p in zip(absent, plain) if not p]

def cut(names):
    more = [f"{len(names) - NESTED} more"] if len(names) > NESTED else []
    return ", ".join(names[:NESTED] + more)

def listing(entries, sep):
    """The entries without repeats (instances), the long rest as a count."""
    entries = list(dict.fromkeys(entries))
    for n in range(min(SHOWN, len(entries)), -1, -1):
        more = [f"{len(entries) - n} more"] if len(entries) > n else []
        line = sep.join(entries[:n] + more)
        if len(line.encode()) <= LINE:
            break
    return line

def label(row):
    return row["object"] or row["prim"]

def bounded(rows):
    """The rows that fit, with long lists cut and counted."""
    out, size = [], 0
    for r in rows[:LISTED]:
        r = dict(r)
        for key, count in (("colors", "color_count"), ("dropped", "dropped_count"), ("unmatched", "unmatched_count")):
            r[count] = None if r[key] is None else len(r[key])
            r[key] = None if r[key] is None else r[key][:NESTED]
        size += len(json.dumps(r))
        if size > DATA:
            break
        out.append(r)
    return out

def report(path, comparable):
    rows = read(path)
    if comparable:
        compare(rows)
    colored = [r for r in rows if r["colors"]]
    missing = [r for r in colored if not r["display_color"]]
    lossy = [r for r in rows if r["dropped"]]
    unknown = sum(r["dropped"] is None for r in rows)
    notes, warnings = [], []
    if colored:
        notes.append("Vertex colors in the file: " + listing([
            f"{label(r)}: " + cut([f"{c['primvar']} ({c['type']}, {c['interpolation']})" for c in r["colors"]])
            for r in colored
        ], "; ") + ".")
        if unknown:
            notes.append(
                f"{unknown} mesh(es) could not be compared with the scene (modifiers or frame handlers, for example), "
                "so colors the exporter left out of them are not named."
            )
    if missing:
        warnings.append(
            f"{len(missing)} mesh(es) have vertex colors but no displayColor: "
            + listing([f"{label(r)} ({cut([c['primvar'] for c in r['colors']])})" for r in missing], ", ")
            + ". Readers that take vertex colors only from displayColor, such as Unreal's USD importer, "
            "ignore the others. Blender writes displayColor from a color attribute of that name (RGB only; "
            "alpha goes in a float attribute named displayOpacity)."
        )
    if lossy:
        warnings.append(
            f"{len(lossy)} mesh(es) have color attributes that are not in the file: "
            + listing([f"{label(r)} ({cut(r['dropped'])})" for r in lossy], ", ")
            + ". Blender's exporter left them out: give them other names, and store edge colors on points or corners."
        )
    listed = [r for r in rows if r["colors"] or r["dropped"] or r["unmatched"]]
    # Those with a warning first, so that the cut takes the clean ones.
    listed.sort(key=lambda r: not (r["dropped"] or r["colors"] and not r["display_color"]))
    shown = bounded(listed)
    return json.dumps([notes, warnings, {
        "source": "file",
        "mesh_count": len(rows),
        "with_colors": len(colored),
        "without_display_color": len(missing),
        "with_dropped": len(lossy),
        "not_compared": unknown,
        "meshes": shown,
        "meshes_listed": len(shown),
        "meshes_to_list": len(listed),
    }])
"##;

/// Whether the meshes at hand can tell what a USD export leaves out. Asked
/// before the export: a frame handler can unregister itself during it.
fn usd_colors_comparable(py: Python<'_>, a: &ExportArgs) -> bool {
    // Told to leave the colors out, the exporter drops none by itself.
    if a.options.get("export_mesh_colors") == Some(&json!(false)) {
        return false;
    }
    // Frame handlers can swap or edit meshes on the frames of an animation.
    let animated = !matches!(
        a.options.get("export_animation"),
        None | Some(Value::Bool(false))
    );
    let handled = || -> PyResult<bool> {
        let handlers = bpy(py)?.path("app.handlers")?;
        Ok(handlers.g("frame_change_pre")?.len()? + handlers.g("frame_change_post")?.len()? > 0)
    };
    !animated || !handled().unwrap_or(true)
}

/// Adds the vertex colors a USD export wrote to its reply. The file is
/// already there, so a failure to check it does not fail the export.
fn report_usd_colors(
    py: Python<'_>,
    a: &ExportArgs,
    comparable: bool,
    text: &mut String,
    data: &mut Value,
) {
    let checked = (|| -> PyResult<(Vec<String>, Vec<String>, Value)> {
        let helpers = PyDict::new(py);
        py.run(USD_COLORS, Some(&helpers), None)?;
        let report: String = helpers
            .as_any()
            .get_item("report")?
            .call1((&a.path, comparable))?
            .extract()?;
        serde_json::from_str(&report)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
    })();
    match checked {
        Ok((notes, warnings, colors)) => {
            for note in notes {
                text.push_str(&format!("\n{note}"));
            }
            for warning in &warnings {
                text.push_str(&format!("\nWarning: {warning}"));
            }
            data["usd_colors"] = colors;
            if !warnings.is_empty() {
                let mut all = data["warnings"].as_array().cloned().unwrap_or_default();
                all.extend(warnings.into_iter().map(Value::from));
                data["warnings"] = json!(all);
            }
        }
        Err(e) => {
            let why: String = describe(py, &e).chars().take(500).collect();
            text.push_str(&format!("\nVertex colors were not checked: {why}"));
            data["usd_colors"] = json!({"source": "unchecked", "reason": why});
        }
    }
}

pub fn export(py: Python<'_>, a: &ExportArgs) -> OpResult {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let unit: f64 = scene.path("unit_settings.scale_length")?.extract()?;
    if a.path.trim().is_empty() {
        return Err(invalid("export needs path, e.g. C:/out/model.glb"));
    }
    let ext = extension(&a.path);
    let (preset_kw, preset_name) = match a.preset {
        Some(p) => {
            let (want, kw) = preset(p, unit);
            if ext != want {
                return Err(invalid(format!(
                    "the {p:?} preset writes .{want}: end the path with .{want}"
                )));
            }
            (kw, format!(" with the {p:?} preset"))
        }
        None => (json!({}), String::new()),
    };
    let Some(exp) = exporter(&ext) else {
        return Err(invalid(format!(
            "cannot export '.{ext}'. Supported: glb, gltf, fbx, obj, stl, ply, usd, usdc, usda, usdz, abc"
        )));
    };
    if let Some(dir) = Path::new(&a.path)
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
    {
        std::fs::create_dir_all(dir)
            .map_err(|e| invalid(format!("cannot create {}: {e}", dir.display())))?;
    }

    // Explicit objects, else the selection when asked for, else everything.
    let all = scene.g("objects")?.each()?;
    let selected_count = all
        .iter()
        .filter(|o| {
            o.call_method0("select_get")
                .and_then(|s| s.is_truthy())
                .unwrap_or(false)
        })
        .count();
    let targets = if a.objects.is_empty() {
        Vec::new()
    } else {
        lookup::objects(py, &a.objects)?
    };
    let use_selection = !targets.is_empty() || a.selected;
    if targets.is_empty() && a.selected && selected_count == 0 {
        return Err(invalid("selected=true but nothing is selected"));
    }

    let mut base = exp.base.as_object().cloned().unwrap_or_default();
    base.extend(preset_kw.as_object().cloned().unwrap_or_default());
    base.insert(exp.selection.to_string(), json!(use_selection));
    base.insert("filepath".into(), json!(a.path));
    let op = bpy.g("ops")?.path(exp.op)?;
    let props = op.call_method0("get_rna_type")?.g("properties")?;
    let has = |k: &str| props.call_method1("get", (k,)).is_ok_and(|p| !p.is_none());
    let mut notes = Vec::new();
    let typed = typed_options(a, &ext, has, &mut notes)?;
    base.extend(typed.clone());
    // Whether the file holds the meshes with their modifiers applied.
    let applied = ["export_apply", "use_mesh_modifiers", "apply_modifiers"]
        .iter()
        .filter_map(|k| a.options.get(*k).or_else(|| base.get(*k)))
        .all(|v| v.as_bool() != Some(false));
    // The options as the exporter gets them: the caller's win.
    let given = || {
        let mut kw = base.clone();
        kw.extend(a.options.clone());
        kw
    };
    // The exporter skips some of what was asked for on its own (hidden
    // objects, excluded collections): count and check what it writes.
    let helpers = PyDict::new(py);
    py.run(FBX_CHOICE, Some(&helpers), None)?;
    py.run(VERIFY, Some(&helpers), None)?;
    let helper = |name: &str| -> Result<Obj<'_>, OpErr> {
        helpers
            .get_item(name)?
            .ok_or_else(|| invalid("the export helper is missing"))
    };
    let asked: Vec<Obj<'_>> = if !targets.is_empty() {
        targets.clone()
    } else if a.selected {
        all.iter()
            .filter(|o| {
                o.call_method0("select_get")
                    .and_then(|s| s.is_truthy())
                    .unwrap_or(false)
            })
            .cloned()
            .collect()
    } else {
        all.clone()
    };
    update(py);
    let (visibility, layer_only) = skips(&ext, &given());
    let choice = helper("choice")?;
    // In the exporter's context, which its object filters read.
    let ov = ctx::enter(py)?;
    let chosen = choice.call1((
        ext.as_str(),
        Value::Object(given()).to_string(),
        targets.clone(),
        asked,
        visibility,
        layer_only,
    ));
    ov.exit();
    type Choice<'py> = (Vec<Obj<'py>>, Vec<(String, String)>, Option<String>);
    let (exported, left_out, not_counted): Choice<'_> = chosen
        .map_err(|e| invalid(format!("export failed: {}", describe(py, &e))))?
        .extract()?;
    let count = exported.len();
    if count == 0 && !left_out.is_empty() {
        return Err(invalid(format!(
            "nothing to export: {}",
            left_out_note(&ext, &left_out)
        )));
    }
    let verify = if a.verify_reimport {
        let failed = |e: PyErr| invalid(format!("verify_reimport failed: {}", describe(py, &e)));
        update(py);
        let (kinds, needs) = mesh_kinds(&ext);
        let is_gltf = matches!(ext.as_str(), "glb" | "gltf");
        let expected = if is_gltf || ext == "fbx" {
            let geometry = helper(if is_gltf {
                "gltf_geometry"
            } else {
                "fbx_geometry"
            })?;
            // In the exporter's context, which its object filters read.
            let ov = ctx::enter(py)?;
            let counted = geometry.call1((
                Value::Object(given()).to_string(),
                targets.clone(),
                applied,
                kinds.to_vec(),
                needs,
            ));
            ov.exit();
            counted.map_err(failed)?
        } else {
            helper("geometry")?
                .call1((exported, applied, kinds.to_vec(), needs))
                .map_err(failed)?
        };
        // The line for the reply and the data of a check, if it found anything.
        let check = |name: &str| -> Result<(Option<String>, Option<Value>), OpErr> {
            let check = helper(name)?;
            let ov = ctx::enter(py)?;
            let kw = Value::Object(given()).to_string();
            let found = check.call1((ext.as_str(), kw, targets.clone()));
            ov.exit();
            let report: String = found.map_err(failed)?.extract()?;
            serde_json::from_str(&report)
                .map_err(|e| invalid(format!("verify_reimport failed: {e}")))
        };
        // FBX and glTF write an object the view layer does not evaluate from
        // its own data. The other exporters evaluate it or leave it out.
        let lost = if applied && (is_gltf || ext == "fbx") {
            check("modifiers_lost")?
        } else {
            (None, None)
        };
        let instances = if is_gltf {
            check("gltf_unverified")?
        } else {
            (None, None)
        };
        Some((helpers, geometry_json(&expected)?, lost, instances))
    } else {
        None
    };
    // Asked before the export: a frame handler can unregister itself in it.
    let comparable = usd_colors_comparable(py, a);
    let ov = ctx::enter(py)?;
    let result = (|| {
        let kw = op_kwargs(py, &op, &base, &a.options)?;
        let selection = if targets.is_empty() {
            None
        } else {
            Some(select_only(py, &targets)?)
        };
        let result = call_op(py, exp.op, &kw);
        if let Some(selection) = selection {
            selection.restore();
        }
        result
    })();
    ov.exit();
    result?;
    let size = std::fs::metadata(&a.path).map(|m| m.len()).map_err(|_| {
        invalid(format!(
            "the exporter reported success but {} does not exist",
            a.path
        ))
    })?;
    let locals = PyDict::new(py);
    locals.set_item("p", &a.path)?;
    let sha: String = py
        .eval(
            c"(lambda h, f: ([h.update(c) for c in iter(lambda: f.read(1048576), b'')], f.close(), h.hexdigest())[2])(__import__('hashlib').sha256(), open(p, 'rb'))",
            Some(&locals),
            None,
        )?
        .extract()?;
    let mut text = format!(
        "Exported {count} object(s){} to {} ({}, {}, sha256={}){preset_name}.",
        if use_selection { "" } else { " (whole scene)" },
        a.path,
        ext.to_uppercase(),
        human_size(size),
        &sha[..12]
    );
    for note in &notes {
        text.push(' ');
        text.push_str(note);
    }
    if !left_out.is_empty() {
        text.push(' ');
        text.push_str(&left_out_note(&ext, &left_out));
    }
    let mut data = json!({
        "path": a.path,
        "format": ext,
        "bytes": size,
        "objects": count,
        "whole_scene": !use_selection,
        "options": typed,
        "object_count": count,
        "left_out": left_out
            .iter()
            .map(|(name, reason)| json!({"name": name, "reason": reason}))
            .collect::<Vec<_>>(),
        "size_bytes": size,
        "sha256": sha,
    });
    if let Some(note) = not_counted {
        text.push_str(&format!(" {note}"));
        data["not_counted"] = json!(note);
    }
    if ext.starts_with("usd") {
        report_usd_colors(py, a, comparable, &mut text, &mut data);
    }
    if let Some((helpers, mut expected, (lost_line, lost), (instances_line, instances))) = verify {
        // STL and PLY files hold one merged mesh, without materials.
        let merged = matches!(ext.as_str(), "stl" | "ply");
        let no_materials = merged || ext == "abc";
        if merged && expected["objects"].as_u64().unwrap_or(0) > 1 {
            expected["objects"] = json!(1);
        }
        let (rig_line, rig) = if ext == "fbx" {
            // In the exporter's context, which its object filters read.
            let ov = ctx::enter(py)?;
            let found = check_rig(py, &a.path, given(), &targets);
            ov.exit();
            found
        } else {
            (None, None)
        };
        let (imported, left) = reimport(py, &helpers, &a.path, &ext)?;
        let same = |k: &str| expected[k] == imported[k];
        let objects_ok = same("objects");
        let tris_ok = same("triangles");
        let materials_ok = if no_materials {
            None
        } else {
            Some(same("materials"))
        };
        let geometry = objects_ok && tris_ok && materials_ok.unwrap_or(true);
        let show = |v: &Value| {
            format!(
                "{} mesh object(s), {} tris{}",
                v["objects"],
                v["triangles"],
                if no_materials {
                    String::new()
                } else {
                    format!(", {} material(s)", v["materials"])
                }
            )
        };
        text.push_str(&format!(
            "\nRe-import check: {} (expected {}): {}. {}",
            show(&imported),
            show(&expected),
            if geometry && lost.is_none() {
                "match"
            } else {
                "MISMATCH"
            },
            if left == 0 {
                "The scratch import was removed; the scene is unchanged.".to_string()
            } else {
                format!("{left} datablock(s) from the scratch import could not be removed.")
            }
        ));
        for line in lost_line.into_iter().chain(instances_line).chain(rig_line) {
            text.push('\n');
            text.push_str(&line);
        }
        let parity = geometry
            && lost.is_none()
            && instances.is_none()
            && rig.as_ref().is_none_or(|r| r["status"] == "match");
        data["verify"] = json!({
            "expected": expected,
            "imported": imported,
            "match": {"objects": objects_ok, "triangles": tris_ok, "materials": materials_ok},
            "parity": parity,
            "leftovers": left,
        });
        if let Some(lost) = lost {
            data["verify"]["lost_modifiers"] = lost;
        }
        if let Some(instances) = instances {
            data["verify"]["instances"] = instances;
        }
        if let Some(rig) = rig {
            data["verify"]["rig"] = rig;
        }
    }
    if a.preset == Some(ExportPreset::Unreal) {
        lods::report(py, a, &base, &mut text, &mut data);
    }
    Ok(Reply {
        text,
        data: Some(data),
        ..Default::default()
    })
}

/// Helpers for a non-.blend import into a requested collection.
///
/// `destination` resolves an existing collection and refuses one the active
/// scene does not reach (another scene's, one linked nowhere), a rigid body
/// world's and a library's. Importers link into the active collection: when
/// that one is linked from a library, `activate` switches to the scene
/// collection for the importer. `restore` puts the user's active collection
/// back by its path from the root, because a collection linked in several
/// places has one layer collection for each. (Blender never leaves an
/// excluded collection active.)
///
/// `place` runs after the importer. New objects and collections are found by
/// identity against `snapshot`. One pass over every collection's children and
/// objects indexes the parents of new collections and the holders of new
/// objects. A new item the importer linked into a collection of the active
/// scene goes into the destination (linked there before its old link goes);
/// a new collection inside another placed one keeps that nesting instead.
/// Links stay in new collections that are not placed (loose ones), in
/// collections another scene also reaches, and in those of a rigid body
/// world. Items the active scene never reached are left as imported. Object
/// parents are not touched.
const PLACE: &CStr = cr#"
import bpy

def name_limit():
    return bpy.types.ID.bl_rna.properties["name"].length_max - 1

def _reach(scene):
    out = {scene.collection.as_pointer()}
    out.update(c.as_pointer() for c in scene.collection.children_recursive)
    return out

def _physics():
    out = {}
    for s in bpy.data.scenes:
        w = s.rigidbody_world
        for c in (w.collection, w.constraints) if w else ():
            if c is not None:
                out.setdefault(c.as_pointer(), s.name)
    return out

def destination(name):
    scene = bpy.context.scene
    if name == scene.collection.name:
        return scene.collection, None
    c = bpy.data.collections.get(name)
    if c is None:
        return None, None
    if not c.is_editable:
        return None, f"collection '{name}' is linked from a library and cannot hold imported objects"
    p = c.as_pointer()
    owner = _physics().get(p)
    if owner is not None:
        return None, (f"collection '{name}' belongs to the rigid body world of scene "
                      f"'{owner}' and cannot hold imported objects")
    if p in _reach(scene):
        return c, None
    others = [s.name for s in bpy.data.scenes if s != scene and p in _reach(s)]
    if others:
        where = ", ".join(f"'{n}'" for n in others)
        return None, f"collection '{name}' is in scene {where}, not in the active scene '{scene.name}'"
    return None, (f"collection '{name}' is not in any scene; link it into the active scene "
                  f"'{scene.name}' first")

def _active_path(vl):
    active = vl.active_layer_collection.as_pointer()
    stack = [(vl.layer_collection, ())]
    while stack:
        lc, path = stack.pop()
        if lc.as_pointer() == active:
            return path
        stack.extend((k, path + (k.collection.as_pointer(),)) for k in lc.children)
    return None

def activate():
    vl = bpy.context.view_layer
    path = _active_path(vl)
    if not vl.active_layer_collection.collection.is_editable:
        vl.active_layer_collection = vl.layer_collection
    return path

def restore(path):
    vl = bpy.context.view_layer
    if _active_path(vl) == path:
        return
    lc = vl.layer_collection
    for p in path:
        lc = next((k for k in lc.children if k.collection.as_pointer() == p), None)
        if lc is None:
            raise RuntimeError("it is no longer in the view layer")
    vl.active_layer_collection = lc
    if _active_path(vl) != path:
        raise RuntimeError("Blender did not make it active again")

def snapshot():
    return ({o.as_pointer() for o in bpy.data.objects},
            {c.as_pointer() for c in bpy.data.collections})

def place(before, dest):
    old_o, old_c = before
    dp = dest.as_pointer()
    scene = bpy.context.scene
    reach = _reach(scene)
    keep = set(_physics()).union(*(_reach(s) for s in bpy.data.scenes if s != scene))
    new_c = [c for c in bpy.data.collections if c.as_pointer() not in old_c]
    new_cp = {c.as_pointer() for c in new_c}
    new_o = [o for o in bpy.data.objects if o.as_pointer() not in old_o]
    new_op = {o.as_pointer() for o in new_o}
    parents, holders = {}, {}
    for h in [s.collection for s in bpy.data.scenes] + list(bpy.data.collections):
        if new_cp:
            for c in h.children:
                if c.as_pointer() in new_cp:
                    parents.setdefault(c.as_pointer(), []).append(h)
        if new_op:
            for o in h.objects:
                if o.as_pointer() in new_op:
                    holders.setdefault(o.as_pointer(), []).append(h)

    def in_scene(hs):
        return [h for h in hs if h.as_pointer() not in new_cp and h.as_pointer() in reach]

    moved = [(c, in_scene(parents.get(c.as_pointer(), ()))) for c in new_c]
    moved = [(c, olds) for c, olds in moved if olds]
    below = set()
    stack = [k for c, _ in moved for k in c.children]
    while stack:
        k = stack.pop()
        if k.as_pointer() not in below:
            below.add(k.as_pointer())
            stack.extend(k.children)
    top = [c for c, _ in moved if c.as_pointer() not in below]
    inside = {c.as_pointer() for c in top} | below
    stay = inside | keep
    for c, olds in moved:
        if c.as_pointer() not in below and not any(h.as_pointer() == dp for h in olds):
            dest.children.link(c)
        for h in olds:
            if h.as_pointer() != dp and h.as_pointer() not in stay:
                h.children.unlink(c)
    for o in new_o:
        hs = holders.get(o.as_pointer(), [])
        olds = [h for h in in_scene(hs) if h.as_pointer() not in inside]
        if not olds:
            continue
        if not any(h.as_pointer() == dp or h.as_pointer() in inside for h in hs):
            dest.objects.link(o)
        for h in olds:
            if h.as_pointer() != dp and h.as_pointer() not in keep:
                h.objects.unlink(o)
    held = {o.as_pointer() for o in dest.all_objects}
    placed = [o.name for o in new_o if o.as_pointer() in held]
    left = [o.name for o in new_o if o.as_pointer() not in held]
    return placed, [c.name for c in top], left
"#;

/// Runs a non-.blend importer and moves what it added into `name`. The
/// destination is checked before anything changes. On a failure the
/// operation's transaction (`ops::transaction`, or an atomic batch) undoes
/// what was done so far, including a destination this call created, when
/// Blender's undo allows it.
fn import_into(
    py: Python<'_>,
    op_path: &str,
    kw: &Bound<'_, PyDict>,
    path: &str,
    name: &str,
) -> OpResult {
    if name.trim().is_empty() {
        return Err(invalid("collection must name a collection"));
    }
    if name.contains('\0') {
        return Err(invalid("collection must not contain a NUL character"));
    }
    let helpers = PyDict::new(py);
    py.run(PLACE, Some(&helpers), None)?;
    let helper = |f: &str| {
        helpers
            .get_item(f)?
            .ok_or_else(|| invalid("the import helper is missing"))
    };
    let limit: usize = helper("name_limit")?.call0()?.extract()?;
    if name.len() > limit {
        return Err(invalid(format!(
            "collection is {} bytes long; Blender names hold at most {limit}",
            name.len()
        )));
    }
    let (found, refusal): (Option<Obj<'_>>, Option<String>) =
        helper("destination")?.call1((name,))?.extract()?;
    if let Some(why) = refusal {
        return Err(invalid(why));
    }
    let (dest, made) = match found {
        Some(c) => (c, false),
        None => (ensure_collection(py, name)?, true),
    };
    let before = helper("snapshot")?.call0()?;
    let place = helper("place")?;
    let active = helper("activate")?.call0()?;
    let outcome = call_op(py, op_path, kw).and_then(|()| {
        place
            .call1((before, &dest))
            .and_then(|r| r.extract::<(Vec<String>, Vec<String>, Vec<String>)>())
            .map_err(|e| {
                invalid(format!(
                    "imported {path}, but moving it into collection '{name}' failed: {}",
                    describe(py, &e)
                ))
            })
    });
    let restored = helper("restore")?.call1((active,));
    let (placed, kept, left) = match (outcome, restored) {
        (Ok(names), Ok(_)) => names,
        (Err(e), Ok(_)) => return Err(e),
        (Ok(_), Err(r)) => {
            return Err(invalid(format!(
                "imported {path}, but restoring the active collection failed: {}",
                describe(py, &r)
            )));
        }
        (Err(e), Err(r)) => {
            return Err(invalid(format!(
                "{}; restoring the active collection also failed: {}",
                e.message(py),
                describe(py, &r)
            )));
        }
    };
    let dest_name = dest.string("name")?;
    let mut text = format!(
        "Imported {} object(s) from {path} into collection '{dest_name}'.",
        placed.len()
    );
    if !kept.is_empty() {
        text.push_str(&format!(
            " The file's collection(s) {} are inside it.",
            kept.join(", ")
        ));
    }
    if !left.is_empty() {
        text.push_str(&format!(
            " {} new object(s) outside the scene were left as imported: {}.",
            left.len(),
            left.join(", ")
        ));
    }
    Ok(Reply {
        text,
        data: Some(json!({
            "path": path,
            "collection": dest_name,
            "created": made,
            "objects": placed,
            "collections": kept,
            "left_out": left,
        })),
        ..Default::default()
    })
}

pub fn import(py: Python<'_>, a: &ImportArgs) -> OpResult {
    if !Path::new(&a.path).is_file() {
        return Err(invalid(format!("file not found: {}", a.path)));
    }
    let ext = extension(&a.path);
    let bpy = bpy(py)?;
    if ext == "blend" {
        let dest_coll = match &a.collection {
            Some(c) => ensure_collection(py, c)?,
            None => bpy.path("context.scene.collection")?,
        };
        let cm = bpy.path("data.libraries")?.call_method(
            "load",
            (&a.path,),
            Some(&kwargs!(py, "link" => a.link)),
        )?;
        let pair = cm.call_method0("__enter__")?;
        let (src, dst) = (pair.get_item(0)?, pair.get_item(1)?);
        let import_colls = !a.collections.is_empty();
        if import_colls {
            let names: Vec<String> = src
                .g("collections")?
                .each()?
                .iter()
                .filter_map(|x| x.extract::<String>().ok())
                .filter(|n| a.collections.iter().any(|pat| glob(pat, n)))
                .collect();
            dst.setattr("collections", names)?;
        } else {
            let names: Vec<String> = src
                .g("objects")?
                .each()?
                .iter()
                .filter_map(|x| x.extract::<String>().ok())
                .filter(|n| a.objects.is_empty() || a.objects.iter().any(|pat| glob(pat, n)))
                .collect();
            dst.setattr("objects", names)?;
        }
        cm.call_method1("__exit__", (py.None(), py.None(), py.None()))?;
        let verb = if a.link { "Linked" } else { "Appended" };
        if import_colls {
            let target = dest_coll.g("children")?;
            let mut n = 0usize;
            for c in dst.g("collections")?.each()? {
                if !c.is_none() {
                    let cname = c.string("name")?;
                    if !target.contains(&cname)? {
                        target.call_method1("link", (c,))?;
                    }
                    n += 1;
                }
            }
            return Ok(Reply::text(format!(
                "{verb} {n} collection(s) from {}.",
                a.path
            )));
        }
        let target = dest_coll.g("objects")?;
        let mut n = 0usize;
        for o in dst.g("objects")?.each()? {
            if !o.is_none() {
                let oname = o.string("name")?;
                if !target.contains(&oname)? {
                    target.call_method1("link", (o,))?;
                }
                n += 1;
            }
        }
        return Ok(Reply::text(format!(
            "{verb} {n} object(s) from {}.",
            a.path
        )));
    }
    let Some(op_path) = importer(&ext) else {
        return Err(invalid(format!(
            "cannot import '.{ext}'. Supported: glb, gltf, fbx, obj, stl, ply, usd, usdc, usda, usdz, abc, svg, blend"
        )));
    };
    if a.link || !a.objects.is_empty() || !a.collections.is_empty() {
        return Err(invalid(format!(
            "link, objects and collections only apply to .blend imports; '.{ext}' imports everything in the file"
        )));
    }
    let op = bpy.g("ops")?.path(op_path)?;
    let mut base = Map::new();
    base.insert("filepath".into(), json!(a.path));
    let kw = op_kwargs(py, &op, &base, &a.options)?;
    let Some(name) = &a.collection else {
        call_op(py, op_path, &kw)?;
        return Ok(Reply::text(format!("Imported {}.", a.path)));
    };
    import_into(py, op_path, &kw, &a.path, name)
}

pub(crate) fn require_blend(path: &Option<String>) -> Result<&str, OpErr> {
    let p = path
        .as_deref()
        .ok_or_else(|| invalid("this action needs a path"))?;
    if extension(p) != "blend" {
        return Err(invalid("the path must end in .blend"));
    }
    Ok(p)
}

fn verify_blend(py: Python<'_>, path: &str) -> Result<(String, u64, String), OpErr> {
    let meta =
        std::fs::metadata(path).map_err(|e| invalid(format!("cannot verify {path}: {e}")))?;
    let size = meta.len();
    if size < 12 {
        return Err(invalid(format!(
            "saved file {path} is too small ({size} bytes) to be a valid .blend"
        )));
    }
    let mut head = [0u8; 12];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .map_err(|e| invalid(format!("cannot read header of {path}: {e}")))?;
    let format = if head.starts_with(b"BLENDER") {
        let ver = String::from_utf8_lossy(&head[7..12]).trim().to_string();
        format!("BLENDER ({ver})")
    } else if head.starts_with(&[0x1f, 0x8b]) {
        "gzip-compressed .blend".to_string()
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        "zstd-compressed .blend".to_string()
    } else {
        return Err(invalid(format!(
            "saved file {path} does not have a valid .blend header"
        )));
    };
    let locals = PyDict::new(py);
    locals.set_item("p", path)?;
    let sha: String = py
        .eval(
            c"(lambda h, f: ([h.update(c) for c in iter(lambda: f.read(1048576), b'')], f.close(), h.hexdigest())[2])(__import__('hashlib').sha256(), open(p, 'rb'))",
            Some(&locals),
            None,
        )?
        .extract()?;
    Ok((format, size, sha))
}

fn collect_files(roots: &[String]) -> Result<HashMap<String, Vec<PathBuf>>, OpErr> {
    let mut index: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut stack: Vec<PathBuf> = Vec::new();
    for r in roots {
        let p = PathBuf::from(r);
        if !p.exists() {
            return Err(invalid(format!("relink root does not exist: {r}")));
        }
        stack.push(p);
    }
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            visited += 1;
            if visited > 200_000 {
                break;
            }
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file()
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
            {
                index.entry(name.to_lowercase()).or_default().push(path);
            }
        }
    }
    Ok(index)
}

pub(crate) fn abspath(py: Python<'_>, raw: &str, lib: Option<&Obj<'_>>) -> PyResult<String> {
    let f = bpy(py)?.path("path.abspath")?;
    let res = match lib {
        Some(l) if !l.is_none() => f.call((raw,), Some(&kwargs!(py, "library" => l)))?,
        _ => f.call1((raw,))?,
    };
    res.extract()
}

fn file_deps(py: Python<'_>) -> OpResult {
    let data = bpy(py)?.g("data")?;
    let mut missing = Vec::new();
    let mut packed = Vec::new();
    let mut ok = Vec::new();
    // Paths are gathered first and stat'ed together off the main thread: on
    // a busy network share one stat at a time took minutes.
    // (label, raw path, resolved path)
    let mut external: Vec<(String, String, String)> = Vec::new();
    for img in data.g("images")?.each()? {
        let name = img.string("name")?;
        let source = img.string("source").unwrap_or_default();
        if matches!(source.as_str(), "GENERATED" | "VIEWER") {
            continue;
        }
        let is_packed = !img.g("packed_file")?.is_none();
        let raw = img.string("filepath").unwrap_or_default();
        if raw.is_empty() && is_packed {
            packed.push(format!("image {name} (packed)"));
            continue;
        }
        if raw.is_empty() {
            continue;
        }
        let lib = img.g("library").ok();
        let abs = abspath(py, &raw, lib.as_ref()).unwrap_or_else(|_| raw.clone());
        if is_packed {
            packed.push(format!("image {name}: {raw} (packed)"));
        } else {
            external.push((format!("image {name}"), raw, abs));
        }
    }
    for lib in data.g("libraries")?.each()? {
        let name = lib.string("name")?;
        let raw = lib.string("filepath").unwrap_or_default();
        let parent = lib.g("library").ok();
        let abs = abspath(py, &raw, parent.as_ref()).unwrap_or_else(|_| raw.clone());
        external.push((format!("library {name}"), raw, abs));
    }
    let checked = stat::check(py, external.iter().map(|e| e.2.clone()).collect());
    for (label, raw, abs) in external {
        if checked.is_file(&abs) {
            ok.push(format!("{label}: {abs}"));
        } else {
            missing.push(format!("{label}: {raw} (resolved: {abs})"));
        }
    }
    let mut out = format!(
        "Dependencies: {} missing, {} packed, {} ok external{}.\n",
        missing.len(),
        packed.len(),
        ok.len(),
        checked.line()
    );
    if !missing.is_empty() {
        out.push_str("MISSING:\n");
        for line in missing.iter().take(100) {
            out.push_str(&format!("  ! {line}\n"));
        }
    }
    if !packed.is_empty() {
        out.push_str("PACKED:\n");
        for line in packed.iter().take(50) {
            out.push_str(&format!("  * {line}\n"));
        }
    }
    if !ok.is_empty() {
        out.push_str("OK:\n");
        for line in ok.iter().take(50) {
            out.push_str(&format!("  + {line}\n"));
        }
    }
    Ok(Reply::text(out))
}

/// Ends a loop over images or libraries once the client cancelled the call.
/// The native calls in it run no Python, so the exception may still be pending
/// or may have landed where errors are ignored.
pub(crate) fn check_cancel(py: Python<'_>) -> PyResult<()> {
    if !crate::runtime::cancelled() {
        return Ok(());
    }
    // The exception must not land in the rollback. A cancel holds the jobs lock
    // until it has raised it, so once finish() returns it can be dropped, and
    // no other can follow.
    if let Some((shared, _)) = crate::runtime::handles() {
        py.detach(|| shared.finish());
    }
    crate::runtime::clear_interrupt(py);
    Err(PyKeyboardInterrupt::new_err("cancelled"))
}

/// Hands on the result of one item, but an interrupt ends the call.
pub(crate) fn pass_interrupt<T>(py: Python<'_>, result: PyResult<T>) -> PyResult<PyResult<T>> {
    match result {
        Err(e) if e.is_instance_of::<PyKeyboardInterrupt>(py) => Err(e),
        result => Ok(result),
    }
}

fn file_relink(py: Python<'_>, a: &FileArgs) -> OpResult {
    if a.roots.is_empty() {
        return Err(invalid("relink needs at least one directory in roots"));
    }
    let index = collect_files(&a.roots)?;
    let data = bpy(py)?.g("data")?;
    let mut resolved = Vec::new();
    let mut ambiguous = Vec::new();
    let mut unresolved = Vec::new();

    for img in data.g("images")?.each()? {
        let source = img.string("source").unwrap_or_default();
        if matches!(source.as_str(), "GENERATED" | "VIEWER") || !img.g("packed_file")?.is_none() {
            continue;
        }
        let raw = img.string("filepath").unwrap_or_default();
        if raw.is_empty() {
            continue;
        }
        let lib = img.g("library").ok();
        let abs =
            pass_interrupt(py, abspath(py, &raw, lib.as_ref()))?.unwrap_or_else(|_| raw.clone());
        check_cancel(py)?;
        if Path::new(&abs).is_file() {
            continue;
        }
        let name = img.string("name")?;
        let base = Path::new(&raw)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_default();
        match index.get(&base).map(|v| v.as_slice()) {
            Some([one]) => {
                let target = one.to_string_lossy().to_string();
                if !a.dry_run {
                    img.setattr("filepath", &target)?;
                    let _ = pass_interrupt(py, img.call_method0("reload"))?;
                    if a.pack {
                        let _ = pass_interrupt(py, img.call_method0("pack"))?;
                    }
                }
                resolved.push(format!("image {name}: {raw} -> {target}"));
            }
            Some(many) if many.len() > 1 => {
                ambiguous.push(format!("image {name}: {raw} ({} matches)", many.len()));
            }
            _ => unresolved.push(format!("image {name}: {raw}")),
        }
    }
    for lib in data.g("libraries")?.each()? {
        let raw = lib.string("filepath").unwrap_or_default();
        if raw.is_empty() {
            continue;
        }
        let parent = lib.g("library").ok();
        let abs =
            pass_interrupt(py, abspath(py, &raw, parent.as_ref()))?.unwrap_or_else(|_| raw.clone());
        check_cancel(py)?;
        if Path::new(&abs).is_file() {
            continue;
        }
        let name = lib.string("name")?;
        let base = Path::new(&raw)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_default();
        match index.get(&base).map(|v| v.as_slice()) {
            Some([one]) => {
                let target = one.to_string_lossy().to_string();
                if !a.dry_run {
                    lib.setattr("filepath", &target)?;
                    let _ = pass_interrupt(py, lib.call_method0("reload"))?;
                }
                resolved.push(format!("library {name}: {raw} -> {target}"));
            }
            Some(many) if many.len() > 1 => {
                ambiguous.push(format!("library {name}: {raw} ({} matches)", many.len()));
            }
            _ => unresolved.push(format!("library {name}: {raw}")),
        }
    }
    check_cancel(py)?;
    let verb = if a.dry_run {
        "Would relink"
    } else {
        "Relinked"
    };
    let mut out = format!(
        "{verb} {} asset(s); {} ambiguous, {} unresolved.\n",
        resolved.len(),
        ambiguous.len(),
        unresolved.len()
    );
    for l in &resolved {
        out.push_str(&format!("  + {l}\n"));
    }
    for l in &ambiguous {
        out.push_str(&format!("  ? {l}\n"));
    }
    for l in &unresolved {
        out.push_str(&format!("  ! {l}\n"));
    }
    Ok(Reply::text(out))
}

fn orphan_counts(py: Python<'_>) -> PyResult<Vec<(&'static str, usize)>> {
    let data = bpy(py)?.g("data")?;
    let mut counts = Vec::new();
    for kind in [
        "meshes",
        "materials",
        "images",
        "node_groups",
        "actions",
        "textures",
        "curves",
        "lights",
        "cameras",
        "collections",
    ] {
        if let Ok(coll) = data.g(kind) {
            let n = coll
                .each()?
                .iter()
                .filter(|item| item.i("users").unwrap_or(1) == 0)
                .count();
            if n > 0 {
                counts.push((kind, n));
            }
        }
    }
    Ok(counts)
}

fn file_purge(py: Python<'_>, a: &FileArgs) -> OpResult {
    let before = orphan_counts(py)?;
    let total_before: usize = before.iter().map(|(_, n)| *n).sum();
    if a.dry_run {
        if total_before == 0 {
            return Ok(Reply::text("No orphan datablocks found."));
        }
        let parts: Vec<String> = before.iter().map(|(k, n)| format!("{n} {k}")).collect();
        return Ok(Reply::text(format!(
            "Dry run: {total_before} orphan datablock(s) would be purged ({}).",
            parts.join(", ")
        )));
    }
    let removed: i64 = bpy(py)?
        .path("data.orphans_purge")?
        .call((), Some(&kwargs!(py, "do_recursive" => true)))?
        .extract()?;
    let after = orphan_counts(py)?;
    let total_after: usize = after.iter().map(|(_, n)| *n).sum();
    Ok(Reply::text(format!(
        "Purged {removed} orphan datablock(s) ({total_before} -> {total_after} remaining)."
    )))
}

fn run_save(
    py: Python<'_>,
    a: &FileArgs,
    op_path: &str,
    kw: &Bound<'_, PyDict>,
    dest: &str,
) -> OpResult {
    let mut saved = Saved::default();
    if a.no_thumbnail
        && let Ok(fp) = bpy(py)?.path("context.preferences.filepaths")
    {
        saved.try_set(&fp, "file_preview_type", "NONE");
    }
    if let Some(compress) = a.compress {
        kw.set_item("compress", compress)?;
    }
    let res = call_op(py, op_path, kw);
    saved.restore();
    res?;
    let mut extra = String::new();
    let mut data = None;
    if a.verify {
        let (fmt, size, sha) = verify_blend(py, dest)?;
        extra = format!(
            " Verified {fmt}, {} ({size} bytes), sha256={sha}.",
            human_size(size)
        );
        data = Some(json!({
            "path": dest,
            "format": fmt,
            "size_bytes": size,
            "sha256": sha,
        }));
    }
    Ok(Reply {
        text: extra,
        data,
        blobs: Vec::new(),
    })
}

pub fn file(py: Python<'_>, a: &FileArgs) -> OpResult {
    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    let current = data.string("filepath")?;
    let dirty = crate::runtime::is_dirty(py);
    let guard_unsaved = |what: &str| -> Result<(), OpErr> {
        if dirty && !a.discard_changes {
            return Err(invalid(format!(
                "the current file has unsaved changes. Save first, or pass discard_changes=true to {what} anyway."
            )));
        }
        Ok(())
    };
    match a.action {
        FileAction::Info => {
            let size = std::fs::metadata(&current)
                .map(|m| human_size(m.len()))
                .unwrap_or_else(|_| "-".into());
            let counts: Vec<String> = [
                "objects",
                "meshes",
                "materials",
                "images",
                "node_groups",
                "actions",
                "collections",
                "scenes",
            ]
            .iter()
            .filter_map(|k| {
                data.g(k)
                    .and_then(|c| c.len())
                    .ok()
                    .map(|n| format!("{n} {k}"))
            })
            .collect();
            let version = bpy.path("app.version_string")?.extract::<String>()?;
            let headless = bpy.path("app.background")?.extract::<bool>()?;
            let revision = crate::runtime::revision();
            let text = format!(
                "file: {}\nunsaved changes: {}\nrevision: {revision}\nsize on disk: {size}\nBlender {version} ({})\ncontents: {}\n",
                if current.is_empty() {
                    "<never saved>"
                } else {
                    current.as_str()
                },
                if dirty { "yes" } else { "no" },
                if headless { "headless" } else { "interactive" },
                counts.join(", ")
            );
            Ok(Reply {
                text,
                data: Some(json!({
                    "path": (!current.is_empty()).then_some(&current),
                    "unsaved_changes": dirty,
                    "revision": revision,
                    "blender_version": version,
                    "headless": headless,
                })),
                blobs: Vec::new(),
            })
        }
        FileAction::Open => {
            let path = require_blend(&a.path)?;
            if !Path::new(path).is_file() {
                return Err(invalid(format!("file not found: {path}")));
            }
            guard_unsaved("open")?;
            call_op(py, "wm.open_mainfile", &kwargs!(py, "filepath" => path))?;
            crate::runtime::set_dirty(false);
            crate::runtime::bump_revision();
            ctx::reset_baseline();
            Ok(Reply::text(format!("Opened {path}.")))
        }
        FileAction::New => {
            guard_unsaved("start a new file")?;
            let kw = PyDict::new(py);
            if a.empty {
                kw.set_item("use_empty", true)?;
            }
            call_op(py, "wm.read_homefile", &kw)?;
            crate::runtime::set_dirty(false);
            crate::runtime::bump_revision();
            ctx::reset_baseline();
            Ok(Reply::text(if a.empty {
                "Started a new file with no objects."
            } else {
                "Started a new file from the startup scene."
            }))
        }
        FileAction::Save => {
            if current.is_empty() {
                return Err(invalid(
                    "the file has never been saved; use save_as with a path",
                ));
            }
            let kw = PyDict::new(py);
            let mut reply = run_save(py, a, "wm.save_mainfile", &kw, &current)?;
            crate::runtime::set_dirty(false);
            reply.text = format!("Saved {current}.{}", reply.text);
            Ok(reply)
        }
        FileAction::SaveAs | FileAction::SaveCopy => {
            let path = require_blend(&a.path)?;
            if let Some(dir) = Path::new(path)
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
            {
                std::fs::create_dir_all(dir)
                    .map_err(|e| invalid(format!("cannot create {}: {e}", dir.display())))?;
            }
            let copy = a.action == FileAction::SaveCopy;
            if a.atomic {
                let (checked, replaced) = atomic_save(py, a, path)?;
                if !copy {
                    // Adopt the path as the working file. Blender writes
                    // through its own temporary file, so a failure here
                    // still leaves the verified copy in place.
                    if let Err(e) = adopt(py, path) {
                        return Err(not_adopted(py, path, &replaced, e));
                    }
                    crate::runtime::set_dirty(false);
                }
                let backup = replaced.backup.clone();
                let checked = if copy {
                    checked
                } else {
                    inspect_blend(py, path)?
                };
                let text = format!(
                    "{} {path} atomically ({}, {} header, sha256 {}){}{}{}.",
                    if copy { "Saved a copy to" } else { "Saved as" },
                    human_size(checked.size),
                    checked.header,
                    checked.sha256,
                    match &backup {
                        Some(b) => format!("; the previous file is kept as {b}"),
                        None => String::new(),
                    },
                    if copy {
                        "; the working file is unchanged"
                    } else {
                        ""
                    },
                    replaced
                        .notes
                        .iter()
                        .map(|n| format!("; {n}"))
                        .collect::<String>()
                );
                return Ok(Reply {
                    text,
                    data: Some(json!({
                        "path": path,
                        "atomic": true,
                        "backup": backup,
                        "size_bytes": checked.size,
                        "header": checked.header,
                        "sha256": checked.sha256,
                    })),
                    ..Default::default()
                });
            }
            let kw = kwargs!(py, "filepath" => path, "copy" => copy);
            let mut reply = run_save(py, a, "wm.save_as_mainfile", &kw, path)?;
            if !copy {
                crate::runtime::set_dirty(false);
            }
            reply.text = if copy {
                format!(
                    "Saved a copy to {path}; the working file is unchanged.{}",
                    reply.text
                )
            } else {
                format!("Saved as {path}.{}", reply.text)
            };
            Ok(reply)
        }
        FileAction::Deps => file_deps(py),
        FileAction::Relink => file_relink(py, a),
        FileAction::Purge => file_purge(py, a),
        FileAction::Validate => validate(py, a, &current),
        FileAction::Export => export(py, &a.to_export()),
        FileAction::Import => import(py, &a.to_import()),
        FileAction::Diff => crate::ops::filediff::run(py, a),
        FileAction::Dedupe => crate::ops::dedupe::run(py, a),
        FileAction::Merge => super::merge::merge(py, a),
    }
}

/// What a .blend on disk looks like from the outside.
struct BlendFile {
    size: u64,
    /// "BLENDER", or "BLENDER (zstd)" / "BLENDER (gzip)" for compressed files.
    header: &'static str,
    sha256: String,
}

/// Size, header and SHA-256 of a .blend. Fails when the file is missing,
/// empty or does not start like a .blend.
fn inspect_blend(py: Python<'_>, path: &str) -> Result<BlendFile, OpErr> {
    use std::io::Read;
    let mut f =
        std::fs::File::open(path).map_err(|e| invalid(format!("cannot read {path}: {e}")))?;
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        return Err(invalid(format!("{path} is empty")));
    }
    let hasher = py.import("hashlib")?.call_method0("sha256")?;
    let mut buf = vec![0u8; 1 << 20];
    let mut head = Vec::new();
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| invalid(format!("cannot read {path}: {e}")))?;
        if n == 0 {
            break;
        }
        if head.is_empty() {
            head.extend_from_slice(&buf[..n]);
        }
        hasher.call_method1("update", (pyo3::types::PyBytes::new(py, &buf[..n]),))?;
    }
    let first = &head[..head.len().min(8)];
    let header = if head.starts_with(b"BLENDER") {
        "BLENDER"
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        compressed_magic(py, "zstd", &head, path)?;
        "BLENDER (zstd)"
    } else if head.starts_with(&[0x1f, 0x8b]) {
        compressed_magic(py, "gzip", &head, path)?;
        "BLENDER (gzip)"
    } else {
        return Err(invalid(format!(
            "{path} does not start with a .blend header (first bytes {first:02x?})"
        )));
    };
    Ok(BlendFile {
        size,
        header,
        sha256: hasher.call_method0("hexdigest")?.extract()?,
    })
}

/// Checks that a compressed .blend decompresses to the BLENDER magic, using
/// the decompressors bundled with Blender's Python. Without zstandard the
/// compressed header alone is accepted.
fn compressed_magic(py: Python<'_>, kind: &str, head: &[u8], path: &str) -> Result<(), OpErr> {
    let bytes = pyo3::types::PyBytes::new(py, head);
    let inflated = match kind {
        "zstd" => match py.import("zstandard") {
            Ok(z) => z
                .call_method0("ZstdDecompressor")?
                .call_method0("decompressobj")?
                .call_method1("decompress", (bytes,)),
            Err(_) => return Ok(()),
        },
        _ => py
            .import("zlib")?
            .call_method1("decompressobj", (31,))?
            .call_method1("decompress", (bytes,)),
    };
    let ok = inflated
        .ok()
        .and_then(|b| b.extract::<Vec<u8>>().ok())
        .is_some_and(|b| b.starts_with(b"BLENDER"));
    if !ok {
        return Err(invalid(format!(
            "{path} is {kind}-compressed but does not decompress to a .blend header"
        )));
    }
    Ok(())
}

/// Counter that makes this process's temporary names unique per attempt.
static ATTEMPTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether anything at all exists at `path`. Any error other than "not
/// found" is unknown state, not absence.
fn exists(path: &str) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot check {path}: {e}")),
    }
}

/// A name beside `path` that nothing uses yet, for this attempt only. For a
/// .blend name, the backup Blender could make of it is free as well.
fn fresh_sibling(path: &str, suffix: &str) -> Result<String, String> {
    for _ in 0..1000 {
        let n = ATTEMPTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("{path}.tmp.{}.{n}{suffix}", std::process::id());
        if !exists(&name)? && !exists(&format!("{name}1"))? {
            return Ok(name);
        }
    }
    Err(format!("cannot find a free temporary name beside {path}"))
}

/// Blender's Save Versions preference: how many backups (`<path>1`,
/// `<path>2`, ...) a save over an existing file keeps.
fn save_versions(py: Python<'_>) -> Result<u32, OpErr> {
    let n: i64 = bpy(py)?
        .path("context.preferences.filepaths.save_version")?
        .extract()?;
    Ok(n.clamp(0, 32) as u32)
}

/// The file operations a replace performs, so that tests can fail any one.
struct Fs<'a> {
    link: &'a dyn Fn(&str, &str) -> std::io::Result<()>,
    rename: &'a dyn Fn(&str, &str) -> std::io::Result<()>,
    remove: &'a dyn Fn(&str) -> std::io::Result<()>,
}

fn hard_link(from: &str, to: &str) -> std::io::Result<()> {
    std::fs::hard_link(from, to)
}

fn rename(from: &str, to: &str) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

fn remove(path: &str) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

const REAL_FS: Fs<'static> = Fs {
    link: &hard_link,
    rename: &rename,
    remove: &remove,
};

/// What replacing `path` involves, checked before anything is written.
struct Replace {
    /// `path` is an existing file whose content must survive as `<path>1`.
    keep: bool,
    /// The renames that move the backups up one number, in order. A `None`
    /// destination is the oldest backup, which Save Versions no longer
    /// keeps: it waits under a temporary name until the save is in place.
    rotate: Vec<(String, Option<String>)>,
}

fn backup_name(path: &str, n: u32) -> String {
    format!("{path}{n}")
}

/// Checks `path` and the backups a save would move, and plans the moves the
/// way Blender's Save Versions does: from the top down `<path>{n-1}`
/// becomes `<path>{n}`, a missing backup leaves the one above it alone,
/// and `<path>1` is freed for the previous file.
fn plan_replace(path: &str, versions: u32) -> Result<Replace, OpErr> {
    let refuse = |what: String| invalid(format!("{what}; nothing was saved"));
    // Ok(false) when nothing is there; refused unless a plain, writable file.
    let regular = |p: &str| match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_file() => {
            if m.permissions().readonly() {
                Err(refuse(format!("{p} is read-only")))
            } else {
                Ok(true)
            }
        }
        Ok(_) => Err(refuse(format!("{p} exists but is not a regular file"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(refuse(format!("cannot check {p}: {e}"))),
    };
    let mut plan = Replace {
        keep: regular(path)? && versions > 0,
        rotate: Vec::new(),
    };
    if !plan.keep {
        return Ok(plan);
    }
    // used[n]: whether <path>{n} is taken at this point of the rotation.
    let mut used = vec![false];
    for n in 1..=versions {
        used.push(exists(&backup_name(path, n)).map_err(refuse)?);
    }
    let mut moved = |from: String, to: Option<String>| -> Result<(), OpErr> {
        if !regular(&from)? {
            return Err(refuse(format!("{from} disappeared while planning")));
        }
        plan.rotate.push((from, to));
        Ok(())
    };
    for n in (2..=versions as usize).rev() {
        if used[n - 1] {
            if used[n] {
                moved(backup_name(path, n as u32), None)?;
            }
            moved(
                backup_name(path, n as u32 - 1),
                Some(backup_name(path, n as u32)),
            )?;
            used[n] = true;
            used[n - 1] = false;
        }
    }
    if used[1] {
        moved(backup_name(path, 1), None)?;
    }
    Ok(plan)
}

/// Copies `from` to `to`, which must not exist yet; removes a partial copy.
fn copy_new(from: &str, to: &str) -> std::io::Result<()> {
    let mut src = std::fs::File::open(from)?;
    let mut dst = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let done = std::io::copy(&mut src, &mut dst).and_then(|_| dst.sync_all());
    drop(dst);
    if done.is_err() {
        let _ = std::fs::remove_file(to);
    }
    done
}

/// A replace that went through.
struct Replaced {
    /// Where the previous file is kept, if it was.
    backup: Option<String>,
    /// Things worth knowing that did not stop the save.
    notes: Vec<String>,
}

/// Enough of a file's identity to tell it from another file later put at
/// the same name: its length and modification time, and the file system's
/// own ID for it (device and inode on Unix; volume serial and file ID on
/// Windows). A rename or a hard link keeps all of them. The creation time
/// is not used: Windows file-name tunneling gives a file renamed to a
/// recently vacated name that name's old creation time.
#[derive(Clone, Debug, PartialEq)]
struct Identity {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    inode: (u64, u64),
    #[cfg(windows)]
    file_id: (u64, u128),
}

/// The identity of the file at `path` itself (a link is not followed). Not
/// a regular file, or anything that cannot be read, is an error.
fn identity(path: &str) -> std::io::Result<Identity> {
    let m = std::fs::symlink_metadata(path)?;
    if !m.file_type().is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        (m.dev(), m.ino())
    };
    Ok(Identity {
        len: m.len(),
        modified: m.modified().ok(),
        #[cfg(unix)]
        inode,
        #[cfg(windows)]
        file_id: windows_file_id(path)?,
    })
}

/// The volume serial number and file ID of `path` itself.
///
/// The file is opened for its attributes only, sharing read, write and
/// delete, so the check neither reads the file nor stops another program
/// from using, renaming or deleting it; a reparse point (a link) is opened
/// as itself, not followed. The 128-bit ID (FileIdInfo) is used where the
/// file system provides it, as ReFS needs; otherwise the 64-bit file index.
/// Both stay the same across a rename on NTFS and ReFS. On FAT and exFAT the
/// index can change with a rename: such a file then counts as not this
/// save's, so recovery leaves it where it is and reports it, never deletes
/// it. Any failure is an error, which callers treat the same way.
#[cfg(windows)]
fn windows_file_id(path: &str) -> std::io::Result<(u64, u128)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo,
        GetFileInformationByHandle, GetFileInformationByHandleEx,
    };
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let handle = file.as_raw_handle();
    let mut info = FILE_ID_INFO {
        VolumeSerialNumber: 0,
        FileId: Default::default(),
    };
    // SAFETY: `handle` is open for as long as `file` lives, and `info` is a
    // FILE_ID_INFO of exactly the size passed.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&raw mut info).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok != 0 {
        let id = u128::from_le_bytes(info.FileId.Identifier);
        return Ok((info.VolumeSerialNumber, id));
    }
    // SAFETY: as above; an all-zero BY_HANDLE_FILE_INFORMATION is valid.
    let mut by_handle: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(handle, &mut by_handle) } != 0 {
        let index =
            (u128::from(by_handle.nFileIndexHigh) << 32) | u128::from(by_handle.nFileIndexLow);
        return Ok((u64::from(by_handle.dwVolumeSerialNumber), index));
    }
    Err(std::io::Error::last_os_error())
}

/// What a check of a file this save put somewhere found.
enum Check {
    /// It is still that file.
    Ours,
    /// Nothing is there any more.
    Gone,
    /// Something else is there.
    Other,
    /// It could not be checked; treated as not this save's.
    Unknown(String),
}

/// Whether `path` still holds the file this save put there.
fn check(path: &str, id: &Identity) -> Check {
    match identity(path) {
        Ok(now) if now == *id => Check::Ours,
        Ok(_) => Check::Other,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Check::Gone,
        Err(_) if std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_file()) => {
            Check::Other
        }
        Err(e) => Check::Unknown(e.to_string()),
    }
}

fn holds(path: &str, id: &Identity) -> bool {
    matches!(check(path, id), Check::Ours)
}

/// Whether two files have the same bytes, or why that could not be read.
fn same_bytes(a: &str, b: &str) -> Result<bool, String> {
    let open = |p: &str| {
        std::fs::File::open(p)
            .map(std::io::BufReader::new)
            .map_err(|e| format!("cannot read {p}: {e}"))
    };
    let (mut x, mut y) = (open(a)?, open(b)?);
    let (mut bx, mut by) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    let fail = |p: &str, e: std::io::Error| format!("cannot read {p}: {e}");
    loop {
        let n = x.read(&mut bx).map_err(|e| fail(a, e))?;
        if n == 0 {
            return Ok(y.read(&mut by[..1]).map_err(|e| fail(b, e))? == 0);
        }
        match y.read_exact(&mut by[..n]) {
            Ok(()) if bx[..n] == by[..n] => {}
            Ok(()) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(e) => return Err(fail(b, e)),
        }
    }
}

/// A file this save moved, and what it was.
struct Moved {
    from: String,
    to: String,
    id: Identity,
}

/// Moves the checked `tmp` over `path`. When the plan says so, the file it
/// replaces becomes `<path>1` and the older backups move up one number.
/// Every move comes before `tmp` takes the place of `path`. If a step
/// fails, `path` is not replaced and the moves are undone in reverse, but
/// only for a file that is still the one this save moved, and never over
/// another file. Nothing is deleted except this save's own spare copy and,
/// once the save is in place, the backup Save Versions no longer keeps,
/// each only while it is still that same file. The error says what this
/// save undid and what it could not, without claiming anything about the
/// rest of the folder.
fn replace_keeping_backup(
    tmp: &str,
    path: &str,
    plan: &Replace,
    fs: &Fs<'_>,
) -> Result<Replaced, OpErr> {
    let commit =
        || (fs.rename)(tmp, path).map_err(|e| format!("cannot move {tmp} over {path}: {e}"));
    if !plan.keep {
        commit().map_err(|e| invalid(format!("{e}; nothing was saved")))?;
        return Ok(Replaced {
            backup: None,
            notes: Vec::new(),
        });
    }
    let first = backup_name(path, 1);
    // A second name for the current file, so that it is never missing.
    let prev =
        fresh_sibling(path, ".prev").map_err(|e| invalid(format!("{e}; nothing was saved")))?;
    if (fs.link)(path, &prev).is_err() {
        copy_new(path, &prev).map_err(|e| {
            invalid(format!(
                "cannot keep a copy of {path} as {prev}: {e}; nothing was saved"
            ))
        })?;
    }
    let spare = match identity(&prev) {
        Ok(id) => id,
        Err(e) => {
            return Err(invalid(format!(
                "cannot check the spare copy of {path} at {prev}: {e}; nothing was saved, \
                 and {prev} was left as it is"
            )));
        }
    };
    let mut done: Vec<Moved> = Vec::new();
    let mut dropped: Vec<usize> = Vec::new();
    let mut spare_at_first = false;
    let result = (|| -> Result<(), String> {
        let mv = |from: &str, to: &str| -> Result<Identity, String> {
            let id = identity(from).map_err(|e| format!("cannot check {from}: {e}"))?;
            if exists(to)? {
                return Err(format!("{to} appeared during the save"));
            }
            (fs.rename)(from, to).map_err(|e| format!("cannot move {from} to {to}: {e}"))?;
            Ok(id)
        };
        for (from, to) in &plan.rotate {
            let to = match to {
                Some(t) => t.clone(),
                None => {
                    dropped.push(done.len());
                    fresh_sibling(path, ".old")?
                }
            };
            let id = mv(from, &to)?;
            done.push(Moved {
                from: from.clone(),
                to,
                id,
            });
        }
        mv(&prev, &first)?;
        spare_at_first = true;
        commit()
    })();
    if let Err(cause) = result {
        return Err(invalid(undo_replace(
            path,
            &prev,
            &spare,
            spare_at_first,
            &done,
            fs,
            &cause,
        )));
    }
    let mut notes = Vec::new();
    for i in dropped {
        let old = &done[i];
        match check(&old.to, &old.id) {
            Check::Ours => {
                if let Err(e) = (fs.remove)(&old.to) {
                    notes.push(format!(
                        "the backup that Save Versions no longer keeps stays at {} ({e})",
                        old.to
                    ));
                }
            }
            Check::Gone => {}
            Check::Other => notes.push(format!(
                "{} no longer holds the oldest backup, set aside from {}, so it was left as it is",
                old.to, old.from
            )),
            Check::Unknown(e) => notes.push(format!(
                "could not verify that {} still holds the oldest backup, set aside from {} ({e}), \
                 so it was left as it is",
                old.to, old.from
            )),
        }
    }

    Ok(Replaced {
        backup: Some(first),
        notes,
    })
}

/// After a failed replace: undoes what this save did, as far as it safely
/// can, and returns the error describing exactly that.
fn undo_replace(
    path: &str,
    prev: &str,
    spare: &Identity,
    spare_at_first: bool,
    done: &[Moved],
    fs: &Fs<'_>,
    cause: &str,
) -> String {
    let first = backup_name(path, 1);
    let mut stuck = Vec::new();
    // `path` was not replaced, so its spare copy is not needed anywhere. It
    // is removed only while it is still that file, with the same bytes as
    // `path`: removing it then loses nothing.
    let mut spare_note = None;
    let at = if spare_at_first { first.as_str() } else { prev };
    let not_ours = || {
        format!("{at} no longer holds this save's spare copy of {path}, so it was left as it is")
    };
    let unverified = |e: &str| {
        format!(
            "could not verify that {at} still holds this save's spare copy of {path} ({e}), \
             so it was left as it is"
        )
    };
    let problem = match check(at, spare) {
        Check::Gone => None,
        Check::Other => Some(not_ours()),
        Check::Unknown(e) => Some(unverified(&e)),
        Check::Ours => match same_bytes(at, path) {
            Ok(true) => (fs.remove)(at)
                .err()
                .map(|e| format!("a spare copy of {path} stays at {at} ({e})")),
            Ok(false) => Some(not_ours()),
            Err(e) => Some(unverified(&e)),
        },
    };
    if let Some(p) = problem {
        // At <path>1 it blocks the backup that belongs there.
        if spare_at_first {
            stuck.push(p);
        } else {
            spare_note = Some(p);
        }
    }
    for m in done.iter().rev() {
        let back = match check(&m.to, &m.id) {
            Check::Gone | Check::Other => Err(format!("{} no longer holds it", m.to)),
            Check::Unknown(e) => Err(format!(
                "could not verify that {} still holds it: {e}",
                m.to
            )),
            Check::Ours => match exists(&m.from) {
                Ok(false) => (fs.rename)(&m.to, &m.from).map_err(|e| e.to_string()),
                Ok(true) => Err(format!("{} is taken", m.from)),
                Err(e) => Err(e),
            },
        };
        if let Err(e) = back {
            stuck.push(format!(
                "the backup {} was moved to {} and could not be put back ({e})",
                m.from, m.to
            ));
        }
    }
    let moves = done.len() + usize::from(spare_at_first);
    let mut msg = format!("{cause}; nothing was saved and {path} was not replaced");
    if moves == 0 {
        msg.push_str("; no backup had been moved yet");
    } else if stuck.is_empty() {
        msg.push_str(&format!(
            "; the {moves} move(s) this save had made among the backups were undone"
        ));
    } else {
        msg.push_str(&format!(
            "; not every move this save made could be undone: {}",
            stuck.join("; ")
        ));
    }
    if let Some(note) = spare_note {
        msg.push_str(&format!("; separately, {note}"));
    }
    msg
}

/// Writes a copy of the scene to a temporary file beside `path`, checks it
/// and renames it over `path`, keeping the file it replaces as a backup.
/// If this fails, `path` is not replaced; the error says what happened to
/// the backups.
fn atomic_save(py: Python<'_>, a: &FileArgs, path: &str) -> Result<(BlendFile, Replaced), OpErr> {
    let versions = save_versions(py)?;
    // Refuse before Blender writes anything if the backups are in the way.
    plan_replace(path, versions)?;
    let tmp =
        fresh_sibling(path, ".blend").map_err(|e| invalid(format!("{e}; nothing was saved")))?;
    let mut written = None;
    let result = (|| {
        let kw = kwargs!(py, "filepath" => tmp.as_str(), "copy" => true);
        run_save(py, a, "wm.save_as_mainfile", &kw, &tmp)?;
        written = identity(&tmp).ok();
        let checked = inspect_blend(py, &tmp).map_err(|e| {
            invalid(format!(
                "the temporary save failed its check: {}",
                e.message(py)
            ))
        })?;
        // The folder may have changed during the save: plan again.
        let plan = plan_replace(path, versions)?;
        let replaced = replace_keeping_backup(&tmp, path, &plan, &REAL_FS)?;
        Ok((checked, replaced))
    })();
    // Remove the temporary file only while it is the one Blender wrote.
    if result.is_err()
        && let Some(id) = &written
        && holds(&tmp, id)
    {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// The message for a save that is in place but did not become the working
/// file: what is on disk now and how to carry on without losing a backup.
fn not_adopted_message(
    path: &str,
    replaced: &Replaced,
    cause: &str,
    working: &str,
    dirty: bool,
) -> String {
    let (kept, again) = match replaced.backup.as_deref() {
        Some(b) => (
            format!(" and the previous file is kept as {b}"),
            format!("; saving to {path} again would move {b} up and could push it out"),
        ),
        None => (String::new(), String::new()),
    };
    let unsaved = if dirty {
        ", with its changes unsaved"
    } else {
        ""
    };
    let notes: String = replaced
        .notes
        .iter()
        .map(|n| format!(" Also, {n}."))
        .collect();
    format!(
        "{path} was saved{kept}, but Blender could not make it the working file: {}. \
         The working file is still {working}{unsaved}. {path} holds this scene: open it \
         to carry on from there{again}.{notes}",
        cause.trim_end()
    )
}

fn not_adopted(py: Python<'_>, path: &str, replaced: &Replaced, e: OpErr) -> OpErr {
    let cause = e.message(py);
    let working = (|| -> PyResult<String> { bpy(py)?.path("data.filepath")?.extract() })()
        .ok()
        .filter(|w| !w.is_empty())
        .unwrap_or_else(|| "<never saved>".into());
    invalid(not_adopted_message(
        path,
        replaced,
        &cause,
        &working,
        crate::runtime::is_dirty(py),
    ))
}

/// Makes `path`, already written and checked, the working file. Blender
/// writes it once more, so Save Versions is off meanwhile: that write must
/// not push out the backup just kept. The preferences are restored either way.
fn adopt(py: Python<'_>, path: &str) -> Result<(), OpErr> {
    let prefs = bpy(py)?.path("context.preferences")?;
    let paths = bpy(py)?.path("context.preferences.filepaths")?;
    let mut saved = Saved::default();
    let res = (|| -> Result<(), OpErr> {
        let _ = saved.remember(&prefs, "is_dirty");
        saved.set(&paths, "save_version", 0)?;
        call_op(
            py,
            "wm.save_as_mainfile",
            &kwargs!(py, "filepath" => path, "copy" => false),
        )?;
        Ok(())
    })();
    saved.restore();
    res
}

/// Python run by the cold-reopen Blender once it has loaded the file.
const COLD_PROBE: &str = r#"
import bpy, json, os
s = bpy.context.scene
missing = [i.name for i in bpy.data.images
           if i.source == 'FILE' and not i.packed_file and i.filepath
           and not os.path.exists(bpy.path.abspath(i.filepath))]
print("BMCP_VALIDATE " + json.dumps({
    "objects": len(bpy.data.objects),
    "scene_objects": len(s.objects),
    "scenes": len(bpy.data.scenes),
    "scene": s.name,
    "active_camera": s.camera.name if s.camera else None,
    "engine": s.render.engine,
    "missing_images": len(missing),
    "missing_image_names": missing[:20],
    "file_version": ".".join(str(v) for v in bpy.data.version),
    "blender_version": bpy.app.version_string,
}))
"#;

/// Longest a cold reopen may take before it counts as a failure.
const COLD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Opens `path` in a separate, factory-default background Blender with
/// scripts in the file disabled and returns what COLD_PROBE reported.
fn cold_reopen(py: Python<'_>, path: &str) -> Result<Value, String> {
    cold_run(py, path, COLD_PROBE, "BMCP_VALIDATE ")
}

/// Opens `path` like cold_reopen, runs `probe` there and returns the JSON
/// the probe printed on a line starting with `marker`.
pub(crate) fn cold_run(
    py: Python<'_>,
    path: &str,
    probe: &str,
    marker: &str,
) -> Result<Value, String> {
    cold_run_beside(py, path, probe, marker, |_| Ok(()))
}

/// The other Blender, which must not outlive the wait for it.
struct Cold(std::process::Child);

impl Drop for Cold {
    fn drop(&mut self) {
        // Neither does anything once it has been waited for.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Why a cold run begun at `started` has to stop now, if it has to.
pub(crate) fn cold_stop(started: std::time::Instant) -> Option<String> {
    if crate::runtime::cancelled() {
        return Some("cancelled".into());
    }
    (started.elapsed() > COLD_TIMEOUT).then(|| {
        format!(
            "Blender did not finish opening the file within {} s",
            COLD_TIMEOUT.as_secs()
        )
    })
}

/// cold_run that does `work` here while the other Blender runs. `work` gets
/// the start time and has to ask cold_stop now and then; when it fails, the
/// other Blender is stopped at once.
pub(crate) fn cold_run_beside(
    py: Python<'_>,
    path: &str,
    probe: &str,
    marker: &str,
    work: impl FnOnce(std::time::Instant) -> Result<(), String>,
) -> Result<Value, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Instant;
    let binary: String = bpy(py)
        .and_then(|b| b.path("app.binary_path")?.extract())
        .map_err(|e| format!("cannot find the Blender binary: {e}"))?;
    if binary.is_empty() {
        return Err("this Blender does not report its binary path".into());
    }
    let child = Command::new(&binary)
        .args(["--background", "--factory-startup", "--disable-autoexec"])
        .arg(path)
        .args(["--python-exit-code", "1", "--python-expr", probe])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {binary}: {e}"))?;
    let mut child = Cold(child);
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut out = String::new();
            if let Some(mut p) = pipe {
                let mut bytes = Vec::new();
                let _ = p.read_to_end(&mut bytes);
                out = String::from_utf8_lossy(&bytes).into_owned();
            }
            out
        })
    };
    let stdout = drain(
        child
            .0
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .0
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let started = Instant::now();
    work(started)?;
    let status = py.detach(|| {
        loop {
            match child.0.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(e) => break Err(format!("waiting for Blender failed: {e}")),
            }
            if let Some(why) = cold_stop(started) {
                break Err(why);
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    });
    // Ends it if it still runs, and with it the two pipes.
    drop(child);
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    let status = status?;
    let tail = |text: &str| {
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        lines[lines.len().saturating_sub(8)..].join(
            "
",
        )
    };
    let report = stdout
        .lines()
        .find_map(|l| l.strip_prefix(marker))
        .and_then(|j| serde_json::from_str::<Value>(j).ok());
    match report {
        Some(mut report) if status.success() => {
            report["seconds"] = json!((started.elapsed().as_secs_f64() * 100.0).round() / 100.0);
            Ok(report)
        }
        _ => Err(format!(
            "Blender exited with {status} while opening the file:
{}",
            tail(&format!(
                "{stdout}
{stderr}"
            ))
        )),
    }
}

/// file action=validate: header, size and hash, and optionally a cold reopen.
fn validate(py: Python<'_>, a: &FileArgs, current: &str) -> OpResult {
    let path = match &a.path {
        Some(_) => require_blend(&a.path)?.to_string(),
        None if current.is_empty() => {
            return Err(invalid(
                "the current file has never been saved; give the path of a .blend to validate",
            ));
        }
        None => current.to_string(),
    };
    if !Path::new(&path).is_file() {
        return Err(invalid(format!("file not found: {path}")));
    }
    let mut data = json!({"path": path, "valid": false});
    let mut lines = Vec::new();
    let checked = match inspect_blend(py, &path) {
        Ok(c) => c,
        Err(e) => {
            let msg = e.message(py);
            data["error"] = json!(msg);
            return Ok(Reply {
                text: format!("INVALID {path}: {msg}"),
                data: Some(data),
                ..Default::default()
            });
        }
    };
    data["size_bytes"] = json!(checked.size);
    data["header"] = json!(checked.header);
    data["sha256"] = json!(checked.sha256);
    lines.push(format!(
        "{} ({}), {} header, sha256 {}",
        path,
        human_size(checked.size),
        checked.header,
        checked.sha256
    ));
    let mut valid = true;
    if a.cold_reopen {
        match cold_reopen(py, &path) {
            Ok(report) => {
                lines.push(format!(
                    "cold reopen ok in {} s: {} objects ({} in scene \"{}\"), camera {}, engine {}, {} missing image(s), saved by {}",
                    report["seconds"],
                    report["objects"],
                    report["scene_objects"],
                    report["scene"].as_str().unwrap_or("?"),
                    report["active_camera"].as_str().unwrap_or("none"),
                    report["engine"].as_str().unwrap_or("?"),
                    report["missing_images"],
                    report["file_version"].as_str().unwrap_or("?"),
                ));
                data["cold_reopen"] = report;
            }
            Err(e) => {
                valid = false;
                lines.push(format!("cold reopen FAILED: {e}"));
                data["cold_reopen"] = json!({"ok": false, "error": e});
            }
        }
    }
    data["valid"] = json!(valid);
    Ok(Reply {
        text: format!(
            "{}: {}",
            if valid { "VALID" } else { "INVALID" },
            lines.join(
                "
"
            )
        ),
        data: Some(data),
        ..Default::default()
    })
}

pub fn undo(py: Python<'_>, a: &UndoArgs) -> OpResult {
    let before = snapshot::take(py)?;
    let op = bpy(py)?
        .path("ops.ed")?
        .g(if a.redo { "redo" } else { "undo" })?;
    let ov = ctx::enter(py)?;
    let steps = a.steps.unwrap_or(1).clamp(1, 64);
    let mut done = 0;
    for _ in 0..steps {
        match op.call0() {
            Ok(r) if r.contains("FINISHED").unwrap_or(false) => done += 1,
            _ => break,
        }
    }
    ov.exit();
    let word = if a.redo { "Redid" } else { "Undid" };
    if done > 0 {
        crate::runtime::scene_changed();
    }
    let mut text = format!("{word} {done} of {steps} step(s).");
    if done < steps {
        text.push_str(" Nothing more in the history.");
    }
    match snapshot::diff(&before, &snapshot::take(py)?) {
        Some(d) => text.push_str(&format!("\nchanges:\n{d}\n")),
        None => text.push_str("\nNo tracked change in the scene."),
    }
    Ok(Reply::text(text))
}

#[cfg(test)]
mod backup_tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::BTreeMap;

    /// A fresh, empty folder for one test.
    fn folder(name: &str) -> PathBuf {
        let n = ATTEMPTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("bmcp_backup_{name}_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn contents(dir: &Path) -> BTreeMap<String, String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let name = e.file_name().to_string_lossy().into_owned();
                (name, std::fs::read_to_string(e.path()).unwrap())
            })
            .collect()
    }

    fn expected(list: &[(&str, &str)]) -> BTreeMap<String, String> {
        list.iter()
            .map(|(n, t)| (n.to_string(), t.to_string()))
            .collect()
    }

    fn files(dir: &Path, list: &[(&str, &str)]) -> BTreeMap<String, String> {
        for (name, text) in list {
            std::fs::write(dir.join(name), text).unwrap();
        }
        expected(list)
    }

    fn message(e: OpErr) -> String {
        match e {
            OpErr::Fail(f) => f.message,
            OpErr::Py(_) => "a Python error".into(),
        }
    }

    /// Saves "NEW" over a.blend with `versions` and the given file system.
    fn save(dir: &Path, versions: u32, fs: &Fs<'_>) -> Result<Replaced, OpErr> {
        let path = dir.join("a.blend").to_string_lossy().into_owned();
        let tmp = dir.join("staged").to_string_lossy().into_owned();
        std::fs::write(&tmp, "NEW").unwrap();
        let plan = plan_replace(&path, versions)?;
        replace_keeping_backup(&tmp, &path, &plan, fs)
    }

    const HISTORY: [(&str, &str); 4] = [
        ("a.blend", "OLD"),
        ("a.blend1", "B1"),
        ("a.blend2", "B2"),
        ("a.blend3", "B3"),
    ];

    #[test]
    fn rotates_every_kept_version_up_and_drops_the_oldest() {
        let dir = folder("rotate");
        files(&dir, &HISTORY);
        let done = save(&dir, 3, &REAL_FS).unwrap_or_else(|e| panic!("{}", message(e)));
        assert!(done.notes.is_empty(), "{:?}", done.notes);
        let want = expected(&[
            ("a.blend", "NEW"),
            ("a.blend1", "OLD"),
            ("a.blend2", "B1"),
            ("a.blend3", "B2"),
        ]);
        assert_eq!(contents(&dir), want);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_backup_leaves_the_one_above_it_alone() {
        let dir = folder("gap");
        files(&dir, &[("a.blend", "OLD"), ("a.blend3", "B3")]);
        // Not moved, so not checked: a read-only backup past the gap is fine.
        let b3 = dir.join("a.blend3");
        let mut ro = std::fs::metadata(&b3).unwrap().permissions();
        ro.set_readonly(true);
        std::fs::set_permissions(&b3, ro).unwrap();
        save(&dir, 3, &REAL_FS).unwrap_or_else(|e| panic!("{}", message(e)));
        let want = expected(&[("a.blend", "NEW"), ("a.blend1", "OLD"), ("a.blend3", "B3")]);
        assert_eq!(contents(&dir), want);
        let mut rw = std::fs::metadata(&b3).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        rw.set_readonly(false);
        std::fs::set_permissions(&b3, rw).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_backup_that_cannot_move_is_refused_before_anything_changes() {
        let dir = folder("refuse");
        let before = files(&dir, &HISTORY);
        let b1 = dir.join("a.blend1");
        let mut ro = std::fs::metadata(&b1).unwrap().permissions();
        ro.set_readonly(true);
        std::fs::set_permissions(&b1, ro).unwrap();
        let path = dir.join("a.blend").to_string_lossy().into_owned();
        let err = message(plan_replace(&path, 3).err().expect("refused"));
        assert!(err.contains("a.blend1 is read-only"), "{err}");
        assert_eq!(contents(&dir), before);
        let mut rw = std::fs::metadata(&b1).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        rw.set_readonly(false);
        std::fs::set_permissions(&b1, rw).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copies_the_previous_file_when_it_cannot_be_linked() {
        let dir = folder("copy");
        files(&dir, &HISTORY);
        let no_links = |_: &str, _: &str| Err(std::io::Error::other("no links here"));
        let fs = Fs {
            link: &no_links,
            rename: &rename,
            ..REAL_FS
        };
        save(&dir, 1, &fs).unwrap_or_else(|e| panic!("{}", message(e)));
        let c = contents(&dir);
        assert_eq!(
            (c["a.blend"].as_str(), c["a.blend1"].as_str()),
            ("NEW", "OLD")
        );
        assert_eq!(c.len(), 4, "{c:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Fails rename number `fail` and, with `stay`, every rename after it.
    fn failing(
        calls: &Cell<usize>,
        fail: usize,
        stay: bool,
    ) -> impl Fn(&str, &str) -> std::io::Result<()> {
        move |from, to| {
            let n = calls.get();
            calls.set(n + 1);
            if n == fail || (stay && n > fail) {
                Err(std::io::Error::other(format!("injected failure {n}")))
            } else {
                std::fs::rename(from, to)
            }
        }
    }

    #[test]
    fn any_failed_move_leaves_the_file_and_every_backup_as_they_were() {
        for versions in [1, 2, 3, 4] {
            // Count the renames of a save that goes through.
            let dir = folder("count");
            files(&dir, &HISTORY);
            let calls = Cell::new(0);
            let counting = failing(&calls, usize::MAX, false);
            let fs = Fs {
                link: &hard_link,
                rename: &counting,
                ..REAL_FS
            };
            save(&dir, versions, &fs).unwrap_or_else(|e| panic!("{}", message(e)));
            let total = calls.get();
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(total >= 2, "versions {versions}: {total} renames");
            for fail in 0..total {
                let dir = folder("fail");
                let mut before = files(&dir, &HISTORY);
                let calls = Cell::new(0);
                let broken = failing(&calls, fail, false);
                let fs = Fs {
                    link: &hard_link,
                    rename: &broken,
                    ..REAL_FS
                };
                let err = message(save(&dir, versions, &fs).err().expect("fails"));
                assert!(
                    err.contains("nothing was saved")
                        && (err.contains("were undone")
                            || err.contains("no backup had been moved")),
                    "versions {versions}, rename {fail}: {err}"
                );
                // The staged file is the caller's to remove.
                before.insert("staged".into(), "NEW".into());
                assert_eq!(
                    contents(&dir),
                    before,
                    "versions {versions}, rename {fail}: {err}"
                );
                std::fs::remove_dir_all(&dir).unwrap();
            }
        }
    }

    #[test]
    fn when_undoing_fails_too_the_error_says_where_each_backup_is() {
        let dir = folder("stuck");
        files(&dir, &HISTORY);
        // Renames 0-2 rotate (B3 aside, B2 up, B1 up); 3 fails and so does
        // every undo after it.
        let calls = Cell::new(0);
        let broken = failing(&calls, 3, true);
        let fs = Fs {
            link: &hard_link,
            rename: &broken,
            ..REAL_FS
        };
        let err = message(save(&dir, 3, &fs).err().expect("fails"));
        assert!(err.contains("nothing was saved"), "{err}");
        assert!(
            err.contains("not every move this save made could be undone"),
            "{err}"
        );
        let c = contents(&dir);
        assert_eq!(c["a.blend"], "OLD", "{err}");
        // Every version still exists, under the name the error gives.
        for (name, text) in [("a.blend1", "B1"), ("a.blend2", "B2"), ("a.blend3", "B3")] {
            let (now, _) = c.iter().find(|(_, t)| *t == text).expect(text);
            let at = dir.join(now).to_string_lossy().into_owned();
            assert!(
                err.contains(&format!("{name} was moved to {at}")),
                "{name} -> {now}: {err}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_that_appears_in_the_way_is_neither_replaced_nor_lost() {
        let dir = folder("race");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        let first = dir.join("a.blend1");
        // Right after a.blend1 is set aside, another program writes a.blend1.
        let calls = Cell::new(0);
        let racing = |from: &str, to: &str| {
            let n = calls.get();
            calls.set(n + 1);
            std::fs::rename(from, to)?;
            if n == 0 {
                std::fs::write(&first, "INTRUDER").unwrap();
            }
            Ok(())
        };
        let fs = Fs {
            link: &hard_link,
            rename: &racing,
            ..REAL_FS
        };
        let err = message(save(&dir, 1, &fs).err().expect("fails"));
        assert!(err.contains("appeared during the save"), "{err}");
        let c = contents(&dir);
        assert_eq!(c["a.blend"], "OLD", "{err}");
        assert_eq!(c["a.blend1"], "INTRUDER", "{err}");
        // B1 could not go back over it: it is kept, and the error says where.
        let (now, _) = c.iter().find(|(_, t)| *t == "B1").expect("B1 kept");
        let at = dir.join(now).to_string_lossy().into_owned();
        assert!(
            err.contains(&format!("a.blend1 was moved to {at}")),
            "{err}"
        );
        assert_eq!(c.len(), 4, "{c:?}"); // a.blend, a.blend1, B1's name, staged
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_spare_copy_that_cannot_be_removed_is_reported_apart_from_the_backups() {
        let dir = folder("spare_seam");
        let before = files(&dir, &HISTORY);
        let calls = Cell::new(0);
        let first_fails = failing(&calls, 0, false);
        let keep = |_: &str| Err(std::io::Error::other("held open"));
        let fs = Fs {
            link: &hard_link,
            rename: &first_fails,
            remove: &keep,
        };
        let err = message(save(&dir, 3, &fs).err().expect("fails"));
        assert!(err.contains("no backup had been moved yet"), "{err}");
        assert!(err.contains("; separately, a spare copy of"), "{err}");
        assert!(!err.contains("could not be undone"), "{err}");
        let mut c = contents(&dir);
        let spare: Vec<String> = c.keys().filter(|k| k.ends_with(".prev")).cloned().collect();
        assert_eq!(spare.len(), 1, "{c:?}");
        assert!(err.contains(&spare[0]), "{err}");
        c.remove(&spare[0]);
        c.remove("staged");
        assert_eq!(c, before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_dropped_backup_is_removed_only_while_it_is_the_same_file() {
        let dir = folder("dropped");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        // Once B1 is set aside, someone puts a file of their own at its
        // temporary name.
        let calls = Cell::new(0);
        let replace_old = |n: usize, _: &str, to: &str| {
            if n == 0 {
                // Same length, and late enough for a new modification time.
                std::thread::sleep(std::time::Duration::from_millis(50));
                std::fs::remove_file(to).unwrap();
                std::fs::write(to, "S1").unwrap();
            }
        };
        let renames = meddling(&calls, usize::MAX, &replace_old);
        let fs = Fs {
            link: &hard_link,
            rename: &renames,
            ..REAL_FS
        };
        let done = save(&dir, 1, &fs).unwrap_or_else(|e| panic!("{}", message(e)));
        let c = contents(&dir);
        assert_eq!(
            (c["a.blend"].as_str(), c["a.blend1"].as_str()),
            ("NEW", "OLD")
        );
        assert!(c.values().any(|t| t == "S1"), "{c:?}");
        assert!(
            done.notes.iter().any(|n| n.contains("left as it is")),
            "{:?}",
            done.notes
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_dropped_backup_that_cannot_be_removed_is_a_note() {
        let dir = folder("dropped_stays");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        let keep = |_: &str| Err(std::io::Error::other("held open"));
        let fs = Fs {
            link: &hard_link,
            rename: &rename,
            remove: &keep,
        };
        let done = save(&dir, 1, &fs).unwrap_or_else(|e| panic!("{}", message(e)));
        assert!(
            done.notes
                .iter()
                .any(|n| n.contains("no longer keeps stays at")),
            "{:?}",
            done.notes
        );
        assert!(contents(&dir).values().any(|t| t == "B1"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_adoption_error_reports_unsaved_changes_and_notes_only_when_there() {
        let kept = Replaced {
            backup: Some("a.blend1".into()),
            notes: vec!["the backup that Save Versions no longer keeps stays at x.old".into()],
        };
        let dirty = not_adopted_message("a.blend", &kept, "boom\n", "w.blend", true);
        assert!(
            dirty.contains("still w.blend, with its changes unsaved."),
            "{dirty}"
        );
        assert!(
            dirty.contains("Also, the backup that Save Versions no longer keeps stays at x.old."),
            "{dirty}"
        );
        assert!(
            dirty.contains("the previous file is kept as a.blend1"),
            "{dirty}"
        );
        assert!(dirty.contains("working file: boom. "), "{dirty}");
        let none = Replaced {
            backup: None,
            notes: Vec::new(),
        };
        let clean = not_adopted_message("a.blend", &none, "boom", "w.blend", false);
        assert!(clean.contains("still w.blend. "), "{clean}");
        assert!(
            !clean.contains("unsaved") && !clean.contains("Also"),
            "{clean}"
        );
    }

    #[test]
    fn a_spare_copy_changed_in_place_is_left_and_reported() {
        let dir = folder("spare_changed");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        // The spare is a copy (no links), and once it is at a.blend1 someone
        // rewrites it in place with the same length and modification time.
        let no_links = |_: &str, _: &str| Err(std::io::Error::other("no links here"));
        let calls = Cell::new(0);
        let rewrite = |n: usize, _: &str, to: &str| {
            if n == 1 {
                let was = std::fs::metadata(to).unwrap().modified().unwrap();
                let f = std::fs::OpenOptions::new().write(true).open(to).unwrap();
                use std::io::Write;
                (&f).write_all(b"XYZ").unwrap();
                f.set_modified(was).unwrap();
            }
        };
        let renames = meddling(&calls, 2, &rewrite);
        let fs = Fs {
            link: &no_links,
            rename: &renames,
            ..REAL_FS
        };
        let err = message(save(&dir, 1, &fs).err().expect("fails"));
        let c = contents(&dir);
        assert_eq!(c["a.blend"], "OLD", "{err}");
        assert_eq!(c["a.blend1"], "XYZ", "{err}");
        assert!(
            err.contains("no longer holds this save's spare copy"),
            "{err}"
        );
        assert!(c.values().any(|t| t == "B1"), "{c:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stranger_where_a_backup_was_set_aside_is_not_moved_back() {
        let dir = folder("stranger_aside");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        // B1 is set aside, then replaced there by someone else's file.
        let calls = Cell::new(0);
        let replace_old = |n: usize, _: &str, to: &str| {
            if n == 0 {
                std::thread::sleep(std::time::Duration::from_millis(50));
                std::fs::remove_file(to).unwrap();
                std::fs::write(to, "S1").unwrap();
            }
        };
        let renames = meddling(&calls, 2, &replace_old);
        let fs = Fs {
            link: &hard_link,
            rename: &renames,
            ..REAL_FS
        };
        let err = message(save(&dir, 1, &fs).err().expect("fails"));
        let c = contents(&dir);
        assert_eq!(c["a.blend"], "OLD", "{err}");
        assert!(!c.contains_key("a.blend1"), "moved back: {c:?} {err}");
        let (aside, _) = c.iter().find(|(_, t)| *t == "S1").expect("stranger kept");
        let aside = dir.join(aside).to_string_lossy().into_owned();
        assert!(
            err.contains(&format!("{aside} no longer holds it")),
            "{err}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn identity_is_kept_by_a_rename_and_differs_between_files() {
        let dir = folder("identity");
        files(&dir, &[("x", "same"), ("y", "same")]);
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        let x = identity(&p("x")).unwrap();
        std::fs::rename(p("x"), p("z")).unwrap();
        assert!(holds(&p("z"), &x));
        assert!(!holds(&p("y"), &x));
        assert!(matches!(check(&p("x"), &x), Check::Gone));
        std::fs::create_dir(p("d")).unwrap();
        assert!(matches!(check(&p("d"), &x), Check::Other));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // Recovery must never touch a file this save did not put there, and its
    // report must say only what this save did.

    /// Renames for real, runs `after(n, from, to)` once rename `n` is done,
    /// and fails rename `fail` (the commit in these tests) instead.
    fn meddling<'a>(
        calls: &'a Cell<usize>,
        fail: usize,
        after: &'a dyn Fn(usize, &str, &str),
    ) -> impl Fn(&str, &str) -> std::io::Result<()> + 'a {
        move |from, to| {
            let n = calls.get();
            calls.set(n + 1);
            if n == fail {
                return Err(std::io::Error::other("injected commit failure"));
            }
            std::fs::rename(from, to)?;
            after(n, from, to);
            Ok(())
        }
    }

    fn claims_everything_is_as_it_was(err: &str) -> bool {
        err.contains("is unchanged") || err.contains("as are its backups")
    }

    #[test]
    fn an_intruder_at_the_vacated_spare_name_is_left_alone() {
        let dir = folder("intruder_spare");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        // Renames: 0 sets B1 aside, 1 moves the spare copy to a.blend1, 2
        // commits. Someone writes the spare's old name once it is free.
        let calls = Cell::new(0);
        let write_spare = |n: usize, from: &str, _: &str| {
            if n == 1 {
                std::fs::write(from, "INTRUDER").unwrap();
            }
        };
        let renames = meddling(&calls, 2, &write_spare);
        let fs = Fs {
            link: &hard_link,
            rename: &renames,
            ..REAL_FS
        };
        let err = message(save(&dir, 1, &fs).err().expect("fails"));
        let c = contents(&dir);
        assert_eq!(c["a.blend"], "OLD", "{err}");
        assert_eq!(c["a.blend1"], "B1", "{err}");
        assert!(c.values().any(|t| t == "INTRUDER"), "deleted: {c:?} {err}");
        assert_eq!(c.len(), 4, "{c:?}"); // a.blend, a.blend1, intruder, staged
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stranger_at_the_backup_name_is_neither_moved_nor_deleted() {
        let dir = folder("intruder_backup");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        let other = dir.join("other");
        // Once the spare copy is at a.blend1, someone moves it away and
        // writes a file of their own there.
        let calls = Cell::new(0);
        let swap = |n: usize, _: &str, to: &str| {
            if n == 1 {
                std::fs::rename(to, &other).unwrap();
                std::fs::write(to, "INTRUDER").unwrap();
            }
        };
        let renames = meddling(&calls, 2, &swap);
        let fs = Fs {
            link: &hard_link,
            rename: &renames,
            ..REAL_FS
        };
        let err = message(save(&dir, 1, &fs).err().expect("fails"));
        let c = contents(&dir);
        assert_eq!(c["a.blend"], "OLD", "{err}");
        assert_eq!(c["a.blend1"], "INTRUDER", "{err}");
        assert_eq!(c["other"], "OLD", "{err}");
        // B1 is kept, and the error says where.
        let (now, _) = c.iter().find(|(_, t)| *t == "B1").expect("B1 kept");
        let at = dir.join(now).to_string_lossy().into_owned();
        assert!(err.contains(&at), "B1 at {at}: {err}");
        assert!(!claims_everything_is_as_it_was(&err), "{err}");
        assert_eq!(c.len(), 5, "{c:?}"); // + staged
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_obstruction_at_the_spare_name_is_not_called_a_spare_copy() {
        let dir = folder("obstruct_spare");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        let spare = std::cell::RefCell::new(String::new());
        let calls = Cell::new(0);
        let block = |n: usize, from: &str, _: &str| {
            if n == 1 {
                std::fs::create_dir(from).unwrap();
                std::fs::write(Path::new(from).join("keep.txt"), "KEEP").unwrap();
                *spare.borrow_mut() = from.to_string();
            }
        };
        let renames = meddling(&calls, 2, &block);
        let fs = Fs {
            link: &hard_link,
            rename: &renames,
            ..REAL_FS
        };
        let err = message(save(&dir, 1, &fs).err().expect("fails"));
        let spare = spare.borrow().clone();
        assert_eq!(
            std::fs::read_to_string(Path::new(&spare).join("keep.txt")).unwrap(),
            "KEEP"
        );
        assert!(!err.contains(&format!("stays at {spare}")), "{err}");
        assert_eq!(std::fs::read_to_string(dir.join("a.blend")).unwrap(), "OLD");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.blend1")).unwrap(),
            "B1",
            "{err}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_backup_that_vanishes_is_not_reported_as_unchanged() {
        let dir = folder("vanish");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        let away = dir.join("moved-by-other");
        let first = dir.join("a.blend1");
        // Right after the spare copy is linked, someone moves a.blend1 away.
        let link_then_move = |from: &str, to: &str| {
            std::fs::hard_link(from, to)?;
            std::fs::rename(&first, &away).unwrap();
            Ok(())
        };
        let fs = Fs {
            link: &link_then_move,
            rename: &rename,
            ..REAL_FS
        };
        let err = message(save(&dir, 1, &fs).err().expect("fails"));
        assert!(err.contains("nothing was saved"), "{err}");
        assert!(!claims_everything_is_as_it_was(&err), "{err}");
        let c = contents(&dir);
        assert_eq!(c["a.blend"], "OLD", "{err}");
        assert_eq!(c["moved-by-other"], "B1", "{err}");
        assert_eq!(c.len(), 3, "{c:?}"); // + staged; the spare is gone
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_spare_copy_that_stays_is_not_a_failed_rollback() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = folder("spare_stays");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        // Another program opens the spare copy without delete sharing.
        let held = std::cell::RefCell::new(None);
        let link_and_hold = |from: &str, to: &str| {
            std::fs::hard_link(from, to)?;
            let f = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(to)
                .unwrap();
            *held.borrow_mut() = Some((to.to_string(), f));
            Ok(())
        };
        let calls = Cell::new(0);
        let first_fails = failing(&calls, 0, false);
        let fs = Fs {
            link: &link_and_hold,
            rename: &first_fails,
            ..REAL_FS
        };
        let err = message(save(&dir, 1, &fs).err().expect("fails"));
        let (spare, file) = held.borrow_mut().take().expect("linked");
        drop(file);
        assert!(err.contains(&spare), "{err}");
        assert!(!err.contains("could not be put back"), "{err}");
        assert!(!err.contains("not every backup"), "{err}");
        let c = contents(&dir);
        assert_eq!(
            (c["a.blend"].as_str(), c["a.blend1"].as_str()),
            ("OLD", "B1")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // r4: file identity must survive Windows file-name tunneling (which
    // copies creation times between names) and must tell apart files that
    // share length, modification and creation time.

    /// The time the creation-time tests give to every file they touch.
    #[cfg(windows)]
    fn set_created(path: &str, secs: u64) -> std::io::Result<()> {
        use std::os::windows::fs::FileTimesExt;
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        std::fs::File::options()
            .write(true)
            .open(path)?
            .set_times(std::fs::FileTimes::new().set_created(t))
    }

    #[cfg(windows)]
    #[test]
    fn creation_times_that_change_with_a_rename_do_not_stop_the_undo() {
        let dir = folder("tunnel");
        let before = files(&dir, &HISTORY);
        // After every rename the destination gets another creation time, as
        // tunneling does on a name that was just vacated. Rename 4 (the
        // commit) fails.
        let calls = Cell::new(0);
        let tunnel = |from: &str, to: &str| -> std::io::Result<()> {
            let n = calls.get();
            calls.set(n + 1);
            if n == 4 {
                return Err(std::io::Error::other("injected commit failure"));
            }
            std::fs::rename(from, to)?;
            set_created(to, 1_000_000_000 + n as u64)
        };
        let fs = Fs {
            link: &hard_link,
            rename: &tunnel,
            ..REAL_FS
        };
        let err = message(save(&dir, 3, &fs).err().expect("fails"));
        assert!(
            err.contains("4 move(s) this save had made among the backups were undone"),
            "{err}"
        );
        let mut now = contents(&dir);
        now.remove("staged");
        assert_eq!(now, before, "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_stranger_with_the_same_length_and_times_is_not_taken_for_ours() {
        let dir = folder("twin");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        // Once B1 is set aside, someone replaces it there with a file of the
        // same length, modification time and creation time.
        let calls = Cell::new(0);
        let twin = |from: &str, to: &str| -> std::io::Result<()> {
            let n = calls.get();
            calls.set(n + 1);
            if n == 2 {
                return Err(std::io::Error::other("injected commit failure"));
            }
            std::fs::rename(from, to)?;
            if n == 0 {
                use std::os::windows::fs::FileTimesExt;
                let m = std::fs::metadata(to)?;
                let times = std::fs::FileTimes::new()
                    .set_modified(m.modified()?)
                    .set_created(m.created()?);
                std::fs::remove_file(to)?;
                std::fs::write(to, "S1")?;
                std::fs::File::options()
                    .write(true)
                    .open(to)?
                    .set_times(times)?;
            }
            Ok(())
        };
        let fs = Fs {
            link: &hard_link,
            rename: &twin,
            ..REAL_FS
        };
        let err = message(save(&dir, 1, &fs).err().expect("fails"));
        let c = contents(&dir);
        assert_eq!(c["a.blend"], "OLD", "{err}");
        assert!(
            !c.contains_key("a.blend1"),
            "the stranger was moved back: {c:?} {err}"
        );
        let (aside, _) = c.iter().find(|(_, t)| *t == "S1").expect("stranger kept");
        let aside = dir.join(aside).to_string_lossy().into_owned();
        assert!(
            err.contains(&format!("{aside} no longer holds it")),
            "{err}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_spare_copy_that_cannot_be_read_is_not_verified_and_not_removed() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = folder("unreadable_spare");
        files(&dir, &[("a.blend", "OLD"), ("a.blend1", "B1")]);
        let first = dir.join("a.blend1");
        // Once the spare copy is at a.blend1, another program opens it
        // without sharing it at all, until the save has failed.
        let held = std::cell::RefCell::new(None);
        let calls = Cell::new(0);
        let hold = |from: &str, to: &str| -> std::io::Result<()> {
            let n = calls.get();
            calls.set(n + 1);
            if n == 2 {
                return Err(std::io::Error::other("injected commit failure"));
            }
            std::fs::rename(from, to)?;
            if n == 1 {
                let f = std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(&first)?;
                *held.borrow_mut() = Some(f);
            }
            Ok(())
        };
        let fs = Fs {
            link: &hard_link,
            rename: &hold,
            ..REAL_FS
        };
        let err = message(save(&dir, 1, &fs).err().expect("fails"));
        drop(held.borrow_mut().take());
        let at = first.to_string_lossy().into_owned();
        assert!(
            err.contains(&format!(
                "could not verify that {at} still holds this save's spare copy"
            )),
            "{err}"
        );
        assert!(
            !err.contains("no longer holds this save's spare copy"),
            "{err}"
        );
        let c = contents(&dir);
        assert_eq!(
            (c["a.blend"].as_str(), c["a.blend1"].as_str()),
            ("OLD", "OLD"),
            "{err}"
        );
        assert!(c.values().any(|t| t == "B1"), "{c:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod cold_tests {
    use super::*;
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    #[test]
    fn a_panic_does_not_leave_the_other_program_running() {
        let (name, args): (_, &[&str]) = if cfg!(windows) {
            ("ping", &["-n", "60", "127.0.0.1"])
        } else {
            ("sleep", &["60"])
        };
        let mut child = Command::new(name)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stdout.take().unwrap();
        let started = Instant::now();
        let guarded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _cold = Cold(child);
            panic!("while it runs");
        }));
        assert!(guarded.is_err());
        // The pipe ends with the program.
        pipe.read_to_end(&mut Vec::new()).unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_cold_run_stops_at_its_time_limit() {
        assert_eq!(cold_stop(Instant::now()), None);
        // A machine that has just started has no such instant.
        if let Some(long_ago) = Instant::now().checked_sub(COLD_TIMEOUT + Duration::from_secs(1)) {
            assert!(cold_stop(long_ago).unwrap().contains("180 s"));
        }
    }
}
