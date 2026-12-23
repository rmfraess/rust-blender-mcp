//! Generic RNA introspection: turns any Blender struct into compact text
//! without hard-coding its properties, so it keeps working across versions.

use crate::error::{OpErr, describe, invalid};
use crate::px::{Obj, Px, bpy, json_to_py, num};
use pyo3::prelude::*;
use serde_json::Value;

const MAX_LINES: usize = 400;
const MAX_ITEMS: usize = 24;

/// Bookkeeping properties that say nothing useful about the data.
const NOISE: &[&str] = &[
    "rna_type",
    "name_full",
    "id_type",
    "session_uid",
    "deep_hash",
    "is_evaluated",
    "original",
    "is_editable",
    "persistent_uid",
    "is_override_data",
    "tag",
    "is_library_indirect",
    "is_missing",
    "is_runtime_data",
    "is_embedded_data",
    "is_linked_packed",
    "override_library",
    "library",
    "library_weak_reference",
    "preview",
    "asset_data",
    "use_extra_user",
    "show_expanded",
    "bl_idname",
    "bl_label",
    "bl_description",
    "bl_icon",
    "bl_static_type",
    "bl_width_default",
    "bl_width_min",
    "bl_width_max",
    "bl_height_default",
    "bl_height_min",
    "bl_height_max",
    "bl_rna",
    "internal_links",
    "is_registered_node_type",
];

pub fn floats(v: &Obj<'_>) -> Option<Vec<f64>> {
    v.extract::<Vec<f64>>().ok()
}

fn seq(vals: &[f64]) -> String {
    format!(
        "({})",
        vals.iter().map(|v| num(*v)).collect::<Vec<_>>().join(", ")
    )
}

/// Compact text for a Python value coming out of bpy.
pub fn fmt_value(v: &Obj<'_>) -> String {
    if v.is_none() {
        return "None".into();
    }
    match v.type_name().as_str() {
        "bool" => {
            return if v.is_truthy().unwrap_or(false) {
                "True".into()
            } else {
                "False".into()
            };
        }
        "int" => {
            return v
                .extract::<i64>()
                .map(|i| i.to_string())
                .unwrap_or_else(|_| "?".into());
        }
        "float" => return v.extract::<f64>().map(num).unwrap_or_else(|_| "?".into()),
        "str" => {
            let s: String = v.extract().unwrap_or_default();
            let short: String = s.chars().take(120).collect();
            return if short.len() < s.len() {
                format!("\"{short}...\"")
            } else {
                format!("\"{s}\"")
            };
        }
        "set" | "frozenset" => {
            let mut items: Vec<String> = v
                .each()
                .unwrap_or_default()
                .iter()
                .map(|i| i.to_string())
                .collect();
            items.sort();
            return format!("{{{}}}", items.join(", "));
        }
        "Matrix" => {
            if let Ok(rows) = v.extract::<Vec<Vec<f64>>>() {
                return format!(
                    "[{}]",
                    rows.iter().map(|r| seq(r)).collect::<Vec<_>>().join(" ")
                );
            }
        }
        _ => {}
    }
    if let Ok(rna) = v.getattr("bl_rna") {
        let ty = rna.string("identifier").unwrap_or_else(|_| v.type_name());
        return match v.getattr("name").and_then(|n| n.extract::<String>()) {
            Ok(name) => format!("<{ty} \"{name}\">"),
            Err(_) => format!("<{ty}>"),
        };
    }
    if let Some(vals) = floats(v) {
        if vals.len() <= 16 {
            return seq(&vals);
        }
        return format!(
            "({}, ... {} values)",
            vals.iter()
                .take(4)
                .map(|v| num(*v))
                .collect::<Vec<_>>()
                .join(", "),
            vals.len()
        );
    }
    if let Ok(items) = v.extract::<Vec<String>>() {
        return format!("[{}]", items.join(", "));
    }
    v.repr()
        .map(|r| r.to_string())
        .unwrap_or_else(|_| "?".into())
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * (1.0 + a.abs().max(b.abs()))
}

/// True when the property still has its RNA default.
fn is_default(prop: &Obj<'_>, kind: &str, value: &Obj<'_>) -> bool {
    let check = || -> PyResult<bool> {
        Ok(match kind {
            "POINTER" => value.is_none(),
            "COLLECTION" => value.len()? == 0,
            "STRING" => value.extract::<String>()? == prop.string("default")?,
            "ENUM" => {
                if prop.b("is_enum_flag")? {
                    value.eq(prop.g("default_flag")?)?
                } else {
                    value.extract::<String>()? == prop.string("default")?
                }
            }
            _ => {
                if prop.b("is_array").unwrap_or(false) {
                    let (Some(a), Some(b)) = (floats(value), floats(&prop.g("default_array")?))
                    else {
                        return Ok(false);
                    };
                    a.len() == b.len() && a.iter().zip(&b).all(|(x, y)| close(*x, *y))
                } else {
                    close(
                        value.extract::<f64>()?,
                        prop.g("default")?.extract::<f64>()?,
                    )
                }
            }
        })
    };
    check().unwrap_or(false)
}

pub struct Dump {
    pub out: String,
    lines: usize,
    all: bool,
}

impl Dump {
    pub fn new(all: bool) -> Self {
        Self {
            out: String::new(),
            lines: 0,
            all,
        }
    }

    pub fn line(&mut self, indent: usize, text: &str) -> bool {
        if self.lines >= MAX_LINES {
            if self.lines == MAX_LINES {
                self.out
                    .push_str("... output truncated; inspect a narrower target\n");
                self.lines += 1;
            }
            return false;
        }
        for _ in 0..indent {
            self.out.push_str("  ");
        }
        self.out.push_str(text);
        self.out.push('\n');
        self.lines += 1;
        true
    }

    fn item_label(item: &Obj<'_>) -> String {
        match item.getattr("name").and_then(|n| n.extract::<String>()) {
            Ok(n) if !n.is_empty() => n,
            _ => item
                .getattr("bl_rna")
                .and_then(|r| r.string("identifier"))
                .unwrap_or_else(|_| item.type_name()),
        }
    }

    /// Writes the properties of an RNA struct. depth controls how far nested
    /// structs and collection items are expanded.
    pub fn strukt(&mut self, s: &Obj<'_>, depth: u8, indent: usize) -> PyResult<()> {
        let Ok(rna) = s.getattr("bl_rna") else {
            return Ok(());
        };
        let id_type = s.py().import("bpy")?.getattr("types")?.getattr("ID")?;
        for prop in rna.g("properties")?.each()? {
            let id = prop.string("identifier")?;
            if NOISE.contains(&id.as_str())
                || prop.b("is_hidden").unwrap_or(false)
                || (indent <= 1 && id == "name")
            {
                continue;
            }
            let kind = prop.string("type")?;
            let Ok(value) = s.getattr(id.as_str()) else {
                continue;
            };
            if !self.all && is_default(&prop, &kind, &value) {
                continue;
            }
            match kind.as_str() {
                "COLLECTION" => {
                    // Only the shown items are read: a mesh's vertices,
                    // loops or corner normals run to millions, and making a
                    // Python object of each took seconds and a gigabyte.
                    let items: Vec<Obj<'_>> = value
                        .try_iter()
                        .map(|it| it.take(MAX_ITEMS).filter_map(Result::ok).collect())
                        .unwrap_or_default();
                    let count = value.len().unwrap_or(items.len());
                    let labels: Vec<String> = items.iter().map(Self::item_label).collect();
                    let more = if count > items.len() {
                        format!(", ... {} more", count - items.len())
                    } else {
                        String::new()
                    };
                    if !self.line(
                        indent,
                        &format!("{id}: [{count}] {}{more}", labels.join(", ")),
                    ) {
                        return Ok(());
                    }
                    if depth > 0 {
                        for item in &items {
                            if item.is_instance(&id_type)? {
                                continue;
                            }
                            if !self.line(indent + 1, &format!("- {}", fmt_value(item))) {
                                return Ok(());
                            }
                            self.strukt(item, depth - 1, indent + 2)?;
                        }
                    }
                }
                "POINTER" => {
                    if !self.line(indent, &format!("{id}: {}", fmt_value(&value))) {
                        return Ok(());
                    }
                    if depth > 0 && !value.is_none() && !value.is_instance(&id_type)? {
                        self.strukt(&value, depth - 1, indent + 1)?;
                    }
                }
                _ => {
                    if !self.line(indent, &format!("{id}: {}", fmt_value(&value))) {
                        return Ok(());
                    }
                }
            }
        }
        // Custom properties.
        if let Ok(keys) = s.call_method0("keys") {
            for key in keys.each().unwrap_or_default() {
                let k: String = key.extract().unwrap_or_default();
                if let Ok(v) = s.get_item(&k) {
                    self.line(indent, &format!("[\"{k}\"]: {}", fmt_value(&v)));
                }
            }
        }
        Ok(())
    }
}

/// One-line description of an RNA property for documentation.
/// with_default: operator and function parameters have trustworthy RNA
/// defaults; struct properties often do not, so callers omit them there.
pub fn describe_prop(prop: &Obj<'_>, with_default: bool) -> PyResult<String> {
    let id = prop.string("identifier")?;
    let kind = prop.string("type")?;
    let mut ty = kind.to_lowercase();
    let mut default = String::new();
    match kind.as_str() {
        "ENUM" => {
            let all = prop.g("enum_items")?.each()?;
            let items: Vec<String> = all
                .iter()
                .take(30)
                .filter_map(|i| i.string("identifier").ok())
                .collect();
            let more = if all.len() > 30 {
                format!(", ... {} more", all.len() - 30)
            } else {
                String::new()
            };
            ty = format!("enum [{}{more}]", items.join(", "));
            if prop.b("is_enum_flag")? {
                ty.push_str(" (set)");
                default = fmt_value(&prop.g("default_flag")?);
            } else {
                default = format!("'{}'", prop.string("default")?);
            }
        }
        "POINTER" | "COLLECTION" => {
            let fixed = prop
                .g("fixed_type")?
                .string("identifier")
                .unwrap_or_default();
            ty = if kind == "POINTER" {
                fixed
            } else {
                format!("collection of {fixed}")
            };
        }
        "STRING" => {
            let d = prop.string("default")?;
            if !d.is_empty() {
                default = format!("\"{d}\"");
            }
        }
        _ => {
            let len = prop.i("array_length").unwrap_or(0);
            if len > 0 {
                ty = format!("{ty}[{len}]");
                default = fmt_value(&prop.g("default_array")?);
            } else {
                default = fmt_value(&prop.g("default")?);
            }
            if kind != "BOOLEAN"
                && let (Ok(lo), Ok(hi)) = (prop.f("soft_min"), prop.f("soft_max"))
            {
                match (lo > -1e9, hi < 1e9) {
                    (true, true) => ty.push_str(&format!(" {}..{}", num(lo), num(hi))),
                    (true, false) => ty.push_str(&format!(" >= {}", num(lo))),
                    (false, true) => ty.push_str(&format!(" <= {}", num(hi))),
                    _ => {}
                }
            }
        }
    }
    let mut line = format!("{id}: {ty}");
    if with_default && !default.is_empty() {
        line.push_str(&format!(" = {default}"));
    }
    if prop.b("is_readonly").unwrap_or(false) {
        line.push_str(" (read-only)");
    }
    let desc = prop.string("description").unwrap_or_default();
    let name = prop.string("name").unwrap_or_default();
    let text = if desc.is_empty() { name } else { desc };
    if !text.is_empty() {
        line.push_str(&format!(" - {text}"));
    }
    Ok(line)
}

/// bpy.data collection that holds datablocks of an RNA type.
pub fn collection_for(type_id: &str) -> Option<&'static str> {
    Some(match type_id {
        "Image" => "images",
        "Object" => "objects",
        "Material" => "materials",
        "Collection" => "collections",
        "Texture" => "textures",
        "NodeTree" | "ShaderNodeTree" | "GeometryNodeTree" | "CompositorNodeTree"
        | "TextureNodeTree" => "node_groups",
        "MovieClip" => "movieclips",
        "Scene" => "scenes",
        "Text" => "texts",
        "VectorFont" => "fonts",
        "Mask" => "masks",
        "Sound" => "sounds",
        "World" => "worlds",
        "Mesh" => "meshes",
        "Camera" => "cameras",
        "Light" => "lights",
        "Curve" => "curves",
        "Armature" => "armatures",
        "Action" => "actions",
        _ => return None,
    })
}

/// Splits a property path at its last step: "a.b[\"x.y\"].c" gives
/// (Some("a.b[\"x.y\"]"), "c"), and "a[\"k\"]" gives (Some("a"), "[\"k\"]").
pub fn split_path(path: &str) -> (Option<&str>, &str) {
    let path = path.trim();
    let bytes = path.as_bytes();
    let (mut depth, mut quote, mut escaped) = (0usize, 0u8, false);
    let (mut last_dot, mut last_open) = (None, None);
    for (i, b) in bytes.iter().enumerate() {
        if quote != 0 {
            if escaped {
                escaped = false;
            } else if *b == b'\\' {
                escaped = true;
            } else if *b == quote {
                quote = 0;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => quote = *b,
            b'[' => {
                if depth == 0 {
                    last_open = Some(i);
                }
                depth += 1;
            }
            b']' => depth = depth.saturating_sub(1),
            b'.' if depth == 0 => last_dot = Some(i),
            _ => {}
        }
    }
    if path.ends_with(']')
        && let Some(open) = last_open
        && last_dot.is_none_or(|d| d < open)
    {
        let head = &path[..open];
        return (
            if head.is_empty() { None } else { Some(head) },
            &path[open..],
        );
    }
    match last_dot {
        Some(d) => (Some(&path[..d]), &path[d + 1..]),
        None => (None, path),
    }
}

/// Follows a property path from a struct, with an error that names the path.
pub fn resolve<'py>(owner: &Obj<'py>, path: &str) -> Result<Obj<'py>, OpErr> {
    owner.call_method1("path_resolve", (path,)).map_err(|e| {
        invalid(format!(
            "cannot resolve '{path}' on {}: {}",
            fmt_value(owner),
            describe(owner.py(), &e)
        ))
    })
}

/// Sets one property from JSON. Datablocks are given by name (an image also
/// by file path), flag enums as arrays, custom properties as ["name"].
pub fn assign(py: Python<'_>, owner: &Obj<'_>, key: &str, value: &Value) -> Result<(), OpErr> {
    if let Some(inner) = key.strip_prefix('[').and_then(|k| k.strip_suffix(']')) {
        let inner = inner.trim();
        let result = match inner.parse::<i64>() {
            Ok(index) => owner.set_item(index, json_to_py(py, value)?),
            Err(_) => owner.set_item(
                inner.trim_matches(|c| c == '"' || c == '\''),
                json_to_py(py, value)?,
            ),
        };
        return result
            .map_err(|e| invalid(format!("cannot set {key} to {value}: {}", describe(py, &e))));
    }
    let props = owner
        .path("bl_rna.properties")
        .map_err(|_| invalid(format!("{} has no properties to set", fmt_value(owner))))?;
    let prop = props.call_method1("get", (key,))?;
    if prop.is_none() {
        let mut known: Vec<String> = props
            .each()?
            .iter()
            .filter(|p| !p.b("is_readonly").unwrap_or(true))
            .filter_map(|p| p.string("identifier").ok())
            .filter(|i| !NOISE.contains(&i.as_str()))
            .collect();
        known.sort();
        let total = known.len();
        known.truncate(80);
        return Err(invalid(format!(
            "{} has no property '{key}'. Writable: {}{}",
            fmt_value(owner),
            known.join(", "),
            if total > 80 { ", ..." } else { "" }
        )));
    }
    if prop.b("is_readonly")? {
        return Err(invalid(format!(
            "'{key}' of {} is read-only",
            fmt_value(owner)
        )));
    }
    let kind = prop.string("type")?;
    let py_value = match (kind.as_str(), value) {
        ("POINTER", Value::String(name)) => {
            let mut ty = prop.opt("fixed_type")?;
            let mut coll = None;
            let mut type_name = String::new();
            while let Some(t) = ty {
                let id = t.string("identifier")?;
                if type_name.is_empty() {
                    type_name = id.clone();
                }
                if let Some(c) = collection_for(&id) {
                    coll = Some(c);
                    break;
                }
                ty = t.opt("base")?;
            }
            let coll = coll.ok_or_else(|| {
                invalid(format!(
                    "'{key}' points to a {type_name}, which cannot be set by name"
                ))
            })?;
            let data = bpy(py)?.g("data")?.g(coll)?;
            let found = data.call_method1("get", (name.as_str(),))?;
            if !found.is_none() {
                found
            } else if coll == "images" && std::path::Path::new(name).is_file() {
                data.call_method(
                    "load",
                    (name.as_str(),),
                    Some(&crate::kwargs!(py, "check_existing" => true)),
                )?
            } else {
                crate::lookup::by_name(&data, &type_name.to_lowercase(), name)?
            }
        }
        ("ENUM", Value::Array(_)) if prop.b("is_enum_flag")? => py
            .import("builtins")?
            .getattr("set")?
            .call1((json_to_py(py, value)?,))?,
        _ => json_to_py(py, value)?,
    };
    owner.setattr(key, py_value).map_err(|e| {
        invalid(format!(
            "cannot set '{key}' to {value}: {}. {}",
            describe(py, &e),
            describe_prop(&prop, false).unwrap_or_default()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::split_path;

    #[test]
    fn paths_split_at_the_last_step() {
        assert_eq!(split_path("location"), (None, "location"));
        assert_eq!(split_path("cycles.samples"), (Some("cycles"), "samples"));
        assert_eq!(
            split_path("modifiers[\"A.b\"].width"),
            (Some("modifiers[\"A.b\"]"), "width")
        );
        assert_eq!(split_path("[\"prop\"]"), (None, "[\"prop\"]"));
        assert_eq!(
            split_path("pose.bones[\"x\"][\"k\"]"),
            (Some("pose.bones[\"x\"]"), "[\"k\"]")
        );
        assert_eq!(split_path("location[2]"), (Some("location"), "[2]"));
    }

    #[test]
    fn paths_with_escaped_quotes_split_correctly() {
        assert_eq!(
            split_path(r#"modifiers["24\" Monitor"].width"#),
            (Some(r#"modifiers["24\" Monitor"]"#), "width")
        );
        assert_eq!(
            split_path(r#"pose.bones["Arm \\\"L\\\""]["k"]"#),
            (Some(r#"pose.bones["Arm \\\"L\\\""]"#), r#"["k"]"#)
        );
    }
}
