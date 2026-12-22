//! Files: export with engine presets, import, open/save, undo.

use super::stat;
use super::util::{ensure_collection, select_only, update};
use crate::error::{OpErr, OpResult, describe, invalid};
use crate::lookup::glob;
use crate::px::{Obj, Px, Saved, bpy, json_to_py};
use crate::{ctx, kwargs, lookup, snapshot};
use bmcp_proto::{ExportArgs, ExportPreset, FileAction, FileArgs, ImportArgs, Reply, UndoArgs};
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

/// Helpers for verify_reimport: what an export should contain, and a
/// scratch import that removes every datablock it brought in.
const VERIFY: &CStr = cr#"
import bpy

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

def geometry(objs, evaluated):
    """Mesh objects, triangles and materials used by faces."""
    dg = bpy.context.evaluated_depsgraph_get() if evaluated else None
    count = tris = 0
    mats = set()
    for o in objs:
        if o.type != "MESH":
            continue
        src = o.evaluated_get(dg) if dg else o
        me = src.to_mesh() if dg else o.data
        count += 1
        tris += len(me.loops) - 2 * len(me.polygons)
        idx = [0] * len(me.polygons)
        me.polygons.foreach_get("material_index", idx)
        slots = src.material_slots
        for i in set(idx):
            if i < len(slots) and slots[i].material is not None:
                mats.add(slots[i].material.name)
        if dg:
            src.to_mesh_clear()
    return count, tris, len(mats)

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
    let count = if !targets.is_empty() {
        targets.len()
    } else if a.selected {
        if selected_count == 0 {
            return Err(invalid("selected=true but nothing is selected"));
        }
        selected_count
    } else {
        all.len()
    };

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
    let verify = if a.verify_reimport {
        let helpers = PyDict::new(py);
        py.run(VERIFY, Some(&helpers), None)?;
        let exported: Vec<Obj<'_>> = if !targets.is_empty() {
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
        let expected = helpers
            .get_item("geometry")?
            .ok_or_else(|| invalid("the verify helper is missing"))?
            .call1((exported, applied))
            .map_err(|e| invalid(format!("verify_reimport failed: {}", describe(py, &e))))?;
        Some((helpers, geometry_json(&expected)?))
    } else {
        None
    };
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
    let mut data = json!({
        "path": a.path,
        "format": ext,
        "bytes": size,
        "objects": count,
        "whole_scene": !use_selection,
        "options": typed,
        "object_count": count,
        "size_bytes": size,
        "sha256": sha,
    });
    if let Some((helpers, mut expected)) = verify {
        // STL and PLY files hold one merged mesh, without materials.
        let merged = matches!(ext.as_str(), "stl" | "ply");
        let no_materials = merged || ext == "abc";
        if merged && expected["objects"].as_u64().unwrap_or(0) > 1 {
            expected["objects"] = json!(1);
        }
        let (imported, left) = reimport(py, &helpers, &a.path, &ext)?;
        let same = |k: &str| expected[k] == imported[k];
        let objects_ok = same("objects");
        let tris_ok = same("triangles");
        let materials_ok = if no_materials {
            None
        } else {
            Some(same("materials"))
        };
        let parity = objects_ok && tris_ok && materials_ok.unwrap_or(true);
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
            if parity { "match" } else { "MISMATCH" },
            if left == 0 {
                "The scratch import was removed; the scene is unchanged.".to_string()
            } else {
                format!("{left} datablock(s) from the scratch import could not be removed.")
            }
        ));
        data["verify"] = json!({
            "expected": expected,
            "imported": imported,
            "match": {"objects": objects_ok, "triangles": tris_ok, "materials": materials_ok},
            "parity": parity,
            "leftovers": left,
        });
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
    let op = bpy.g("ops")?.path(op_path)?;
    let mut base = Map::new();
    base.insert("filepath".into(), json!(a.path));
    let kw = op_kwargs(py, &op, &base, &a.options)?;
    call_op(py, op_path, &kw)?;
    Ok(Reply::text(format!("Imported {}.", a.path)))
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
        let abs = abspath(py, &raw, lib.as_ref()).unwrap_or_else(|_| raw.clone());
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
                    let _ = img.call_method0("reload");
                    if a.pack {
                        let _ = img.call_method0("pack");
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
        let abs = abspath(py, &raw, parent.as_ref()).unwrap_or_else(|_| raw.clone());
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
                    let _ = lib.call_method0("reload");
                }
                resolved.push(format!("library {name}: {raw} -> {target}"));
            }
            Some(many) if many.len() > 1 => {
                ambiguous.push(format!("library {name}: {raw} ({} matches)", many.len()));
            }
            _ => unresolved.push(format!("library {name}: {raw}")),
        }
    }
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
            call_op(py, "wm.read_homefile", &PyDict::new(py))?;
            crate::runtime::set_dirty(false);
            crate::runtime::bump_revision();
            ctx::reset_baseline();
            Ok(Reply::text("Started a new file from the startup scene."))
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
                let checked = atomic_save(py, a, path)?;
                if !copy {
                    // Adopt the path as the working file. Blender writes
                    // through its own temporary file, so a failure here
                    // still leaves the verified copy in place.
                    call_op(
                        py,
                        "wm.save_as_mainfile",
                        &kwargs!(py, "filepath" => path, "copy" => false),
                    )?;
                    crate::runtime::set_dirty(false);
                }
                let checked = if copy {
                    checked
                } else {
                    inspect_blend(py, path)?
                };
                let text = format!(
                    "{} {path} atomically ({}, {} header, sha256 {}){}.",
                    if copy { "Saved a copy to" } else { "Saved as" },
                    human_size(checked.size),
                    checked.header,
                    checked.sha256,
                    if copy {
                        "; the working file is unchanged"
                    } else {
                        ""
                    }
                );
                return Ok(Reply {
                    text,
                    data: Some(json!({
                        "path": path,
                        "atomic": true,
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

/// Writes a copy of the scene to `<path>.tmp.<pid>.blend`, checks it and
/// renames it over `path`. Whatever fails, an existing `path` is untouched.
fn atomic_save(py: Python<'_>, a: &FileArgs, path: &str) -> Result<BlendFile, OpErr> {
    let tmp = format!("{path}.tmp.{}.blend", std::process::id());
    let result = (|| {
        let kw = kwargs!(py, "filepath" => tmp.as_str(), "copy" => true);
        run_save(py, a, "wm.save_as_mainfile", &kw, &tmp)?;
        let checked = inspect_blend(py, &tmp).map_err(|e| {
            invalid(format!(
                "the temporary save failed its check: {}",
                e.message(py)
            ))
        })?;
        std::fs::rename(&tmp, path)
            .map_err(|e| invalid(format!("cannot move {tmp} over {path}: {e}")))?;
        Ok(checked)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    // Blender keeps a backup of a file it overwrites; the temporary file never needs one.
    let _ = std::fs::remove_file(format!("{tmp}1"));
    result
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
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Instant;
    let binary: String = bpy(py)
        .and_then(|b| b.path("app.binary_path")?.extract())
        .map_err(|e| format!("cannot find the Blender binary: {e}"))?;
    if binary.is_empty() {
        return Err("this Blender does not report its binary path".into());
    }
    let mut child = Command::new(&binary)
        .args(["--background", "--factory-startup", "--disable-autoexec"])
        .arg(path)
        .args(["--python-exit-code", "1", "--python-expr", probe])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {binary}: {e}"))?;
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
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let started = Instant::now();
    let status = py.detach(|| {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(e) => break Err(format!("waiting for Blender failed: {e}")),
            }
            if crate::runtime::cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                break Err("cancelled".to_string());
            }
            if started.elapsed() > COLD_TIMEOUT {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!(
                    "Blender did not finish opening the file within {} s",
                    COLD_TIMEOUT.as_secs()
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    });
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
