//! Compact scene summary: a header and one line per object.

use crate::error::{OpErr, OpResult, invalid};
use crate::lookup::{by_name, glob};
use crate::ops::budget::{Budget, REPLY_BYTES, left_out, more_line};
use crate::ops::util::UsersCollection;
use crate::px::{Obj, Px, bpy, num};
use crate::rna::floats;
use bmcp_proto::{Reply, SceneArgs};
use pyo3::prelude::*;
use serde_json::{Value, json};

const DEFAULT_FIELDS: &[&str] = &["loc", "dims", "geo", "mats", "mods", "parent"];

fn v3(v: &Obj<'_>) -> String {
    match floats(v) {
        Some(f) => format!(
            "({})",
            f.iter().map(|x| num(*x)).collect::<Vec<_>>().join(", ")
        ),
        None => "?".into(),
    }
}

fn names(coll: &Obj<'_>) -> PyResult<Vec<String>> {
    coll.each()?.iter().map(|o| o.string("name")).collect()
}

/// Vertex, face and triangle counts of a mesh datablock.
pub fn mesh_counts(mesh: &Obj<'_>) -> PyResult<(usize, usize, usize)> {
    // A face with n corners makes n - 2 triangles, so tris = corners - 2 * faces.
    let faces = mesh.g("polygons")?.len()?;
    let tris = mesh.g("loops")?.len()?.saturating_sub(2 * faces);
    Ok((mesh.g("vertices")?.len()?, faces, tris))
}

/// Vertex, face and triangle counts with the modifier stack applied.
pub fn evaluated_counts(py: Python<'_>, o: &Obj<'_>) -> PyResult<(usize, usize, usize)> {
    let depsgraph = bpy(py)?.path("context.evaluated_depsgraph_get")?.call0()?;
    let eval = o.call_method1("evaluated_get", (&depsgraph,))?;
    let mesh = eval.call_method0("to_mesh")?;
    let counts = mesh_counts(&mesh);
    eval.call_method0("to_mesh_clear")?;
    counts
}

fn collection_tree(coll: &Obj<'_>, depth: usize, out: &mut Vec<String>) -> PyResult<()> {
    if out.len() >= 30 {
        return Ok(());
    }
    out.push(format!(
        "{}{} ({})",
        "  ".repeat(depth),
        coll.string("name")?,
        coll.g("objects")?.len()?
    ));
    for child in coll.g("children")?.each()? {
        collection_tree(&child, depth + 1, out)?;
    }
    Ok(())
}

fn object_line(
    o: &Obj<'_>,
    fields: &[String],
    colls: Option<&UsersCollection<'_>>,
) -> PyResult<String> {
    let kind = o.string("type")?;
    let mut parts = vec![o.string("name")?, kind.clone()];
    for f in fields {
        match f.as_str() {
            "loc" => parts.push(format!("loc {}", v3(&o.g("location")?))),
            "rot" => {
                let deg: Vec<String> = floats(&o.g("rotation_euler")?)
                    .unwrap_or_default()
                    .iter()
                    .map(|r| num(r.to_degrees()))
                    .collect();
                parts.push(format!("rot ({}) deg", deg.join(", ")));
            }
            "scale" => parts.push(format!("scale {}", v3(&o.g("scale")?))),
            "dims" => parts.push(format!("dims {}", v3(&o.g("dimensions")?))),
            "geo" => {
                if kind == "MESH"
                    && let Some(mesh) = o.opt("data")?
                {
                    let (v, f, t) = mesh_counts(&mesh)?;
                    parts.push(format!("{v}v {f}f {t}t"));
                }
            }
            "mats" => {
                let slots = o.g("material_slots")?;
                if slots.len()? > 0 {
                    let n: Vec<String> = names(&slots)?
                        .into_iter()
                        .map(|n| if n.is_empty() { "<empty>".into() } else { n })
                        .collect();
                    parts.push(format!("mats [{}]", n.join(", ")));
                }
            }
            "mods" => {
                let mods = o.g("modifiers")?;
                if mods.len()? > 0 {
                    let list: Vec<String> = mods
                        .each()?
                        .iter()
                        .map(|m| Ok(format!("{}:{}", m.string("name")?, m.string("type")?)))
                        .collect::<PyResult<_>>()?;
                    parts.push(format!("mods [{}]", list.join(", ")));
                }
            }
            "parent" => {
                if let Some(p) = o.opt("parent")? {
                    parts.push(format!("parent {}", p.string("name")?));
                }
            }
            "coll" => parts.push(format!(
                "in [{}]",
                match colls {
                    Some(map) => map.names(o)?,
                    None => names(&o.g("users_collection")?)?,
                }
                .join(", ")
            )),
            "vis" => {
                let mut flags = Vec::new();
                if o.b("hide_viewport")? {
                    flags.push("viewport-off");
                }
                if o.b("hide_render")? {
                    flags.push("render-off");
                }
                if o.call_method0("hide_get")
                    .and_then(|h| h.is_truthy())
                    .unwrap_or(false)
                {
                    flags.push("hidden");
                }
                if !flags.is_empty() {
                    parts.push(flags.join(","));
                }
            }
            "data" => {
                if let Some(d) = o.opt("data")? {
                    parts.push(format!(
                        "data {} ({} users)",
                        d.string("name")?,
                        d.i("users")?
                    ));
                }
            }
            "anim" => {
                if let Some(ad) = o.opt("animation_data")? {
                    if let Some(action) = ad.opt("action")? {
                        parts.push(format!("action {}", action.string("name")?));
                    }
                    let drivers = ad.g("drivers")?.len()?;
                    if drivers > 0 {
                        parts.push(format!("{drivers} drivers"));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(parts.join("  "))
}

pub fn run(py: Python<'_>, a: &SceneArgs) -> OpResult {
    if a.instances {
        return crate::ops::scene_inventory::instances(py, a);
    }
    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    let context = bpy.g("context")?;
    let scene = context.g("scene")?;
    let mut out = String::new();

    let render = scene.g("render")?;
    let fps = render.f("fps")? / render.f("fps_base")?;
    let file = data.string("filepath")?;
    out.push_str(&format!(
        "scene \"{}\" | frame {} [{}-{}] {} fps | engine {} | {}x{} | units {} x{}\n",
        scene.string("name")?,
        scene.i("frame_current")?,
        scene.i("frame_start")?,
        scene.i("frame_end")?,
        num(fps),
        render.string("engine")?,
        render.i("resolution_x")?,
        render.i("resolution_y")?,
        scene.path("unit_settings.system")?.extract::<String>()?,
        num(scene.path("unit_settings.scale_length")?.extract::<f64>()?),
    ));
    out.push_str(&format!(
        "file {}{} | revision: {}\n",
        if file.is_empty() {
            "<unsaved>".to_string()
        } else {
            file
        },
        if crate::runtime::is_dirty(py) {
            " (unsaved changes)"
        } else {
            ""
        },
        crate::runtime::revision()
    ));
    let view_layer = context.g("view_layer")?;
    let active = view_layer.path("objects.active")?;
    let selected: Vec<String> = match context.getattr("selected_objects") {
        Ok(sel) => names(&sel)?,
        Err(_) => scene
            .g("objects")?
            .each()?
            .iter()
            .filter(|o| {
                o.call_method0("select_get")
                    .and_then(|s| s.is_truthy())
                    .unwrap_or(false)
            })
            .map(|o| o.string("name"))
            .collect::<PyResult<_>>()?,
    };
    out.push_str(&format!(
        "active {} | mode {} | selected {}{}\n",
        if active.is_none() {
            "none".to_string()
        } else {
            active.string("name")?
        },
        context.string("mode").unwrap_or_else(|_| "OBJECT".into()),
        selected.len(),
        if selected.is_empty() {
            String::new()
        } else {
            format!(
                ": {}",
                selected
                    .iter()
                    .take(12)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    ));
    let cam = scene
        .opt("camera")?
        .map(|c| c.string("name"))
        .transpose()?
        .unwrap_or_else(|| "none".into());
    let world = scene
        .opt("world")?
        .map(|w| w.string("name"))
        .transpose()?
        .unwrap_or_else(|| "none".into());
    out.push_str(&format!("camera {cam} | world {world}\n"));

    let mut tree = Vec::new();
    collection_tree(&scene.g("collection")?, 0, &mut tree)?;
    out.push_str("collections (objects):\n");
    for line in tree {
        out.push_str(&format!("  {line}\n"));
    }
    let counts: Vec<String> = [
        "meshes",
        "materials",
        "images",
        "node_groups",
        "actions",
        "armatures",
        "cameras",
        "lights",
        "scenes",
    ]
    .iter()
    .filter_map(|k| {
        data.g(k)
            .and_then(|c| c.len())
            .ok()
            .filter(|n| *n > 0)
            .map(|n| format!("{n} {k}"))
    })
    .collect();
    out.push_str(&format!("data: {}\n", counts.join(", ")));

    // Objects.
    let source = match &a.collection {
        Some(c) => by_name(&data.g("collections")?, "collection", c)?.g("all_objects")?,
        None => scene.g("objects")?,
    };
    let types: Vec<String> = a.types.iter().map(|t| t.to_uppercase()).collect();
    if !types.is_empty() {
        let known = bpy
            .path("types.Object.bl_rna.properties")?
            .get_item("type")?
            .g("enum_items")?
            .each()?
            .iter()
            .map(|i| i.string("identifier"))
            .collect::<PyResult<Vec<_>>>()?;
        if let Some(bad) = types.iter().find(|t| !known.contains(t)) {
            return Err(invalid(format!(
                "unknown object type '{bad}' ({})",
                known.join(", ")
            )));
        }
    }
    let mut rows: Vec<(String, Obj<'_>)> = Vec::new();
    for o in source.each()? {
        let name = o.string("name")?;
        if a.name.as_ref().is_some_and(|p| !glob(p, &name)) {
            continue;
        }
        if !types.is_empty() && !types.contains(&o.string("type")?) {
            continue;
        }
        if a.selected && !selected.contains(&name) {
            continue;
        }
        if let Some(pat) = &a.material {
            let has_mat = o
                .g("material_slots")
                .and_then(|s| s.each())
                .map(|slots| {
                    slots.iter().any(|s| {
                        s.opt("material")
                            .ok()
                            .flatten()
                            .and_then(|m| m.string("name").ok())
                            .is_some_and(|mn| glob(pat, &mn))
                    })
                })
                .unwrap_or(false);
            if !has_mat {
                continue;
            }
        }
        rows.push((name, o));
    }
    rows.sort_by(|x, y| x.0.cmp(&y.0));
    let total = rows.len();
    let limit = a.limit.unwrap_or(100).max(1);
    let fields: Vec<String> = if a.fields.is_empty() {
        DEFAULT_FIELDS.iter().map(|s| s.to_string()).collect()
    } else {
        a.fields.clone()
    };
    let rich = crate::ops::scene_inventory::Columns::new(py, &fields)?;
    let holders = fields
        .iter()
        .any(|f| f == "coll")
        .then(|| UsersCollection::new(py))
        .transpose()?;
    let mut rich_rows = Vec::new();
    if total == 0 {
        out.push_str("objects: none match\n");
    } else {
        // Rows stop at the caller's limit or at the reply budget, whichever
        // comes first.
        let mut budget = Budget::new(REPLY_BYTES);
        let mut lines = String::new();
        let mut shown = 0;
        for (name, o) in rows.iter().skip(a.offset).take(limit) {
            let mut line = object_line(o, &fields, holders.as_ref())?;
            let mut row = None;
            if let Some(cols) = &rich {
                let (parts, data) = cols.row(o)?;
                for p in parts {
                    line.push_str("  ");
                    line.push_str(&p);
                }
                row = Some(Value::Object(data));
            }
            line.push('\n');
            let mut bytes = line.len() + row.as_ref().map_or(0, |r| r.to_string().len());
            if budget.too_big(bytes) {
                // One row over the whole budget (megabytes of custom
                // properties): a short record takes its place.
                let kind = o.string("type")?;
                let note = left_out(bytes);
                line = format!(
                    "{name}  {kind}  {note}; read it with inspect target=\"object:{name}\"\n"
                );
                row = row.map(|_| json!({"name": name, "type": kind, "omitted_bytes": bytes}));
                bytes = line.len() + row.as_ref().map_or(0, |r| r.to_string().len());
            }
            if !budget.take(bytes) {
                break;
            }
            lines.push_str(&line);
            rich_rows.extend(row);
            shown += 1;
        }
        out.push_str(&format!(
            "objects {}-{} of {}:\n",
            a.offset + 1,
            a.offset + shown,
            total
        ));
        out.push_str(&lines);
        if let Some(more) = more_line(total, a.offset, shown, budget.full()) {
            out.push_str(&more);
            out.push('\n');
        }
    }
    Ok(Reply {
        text: out,
        data: rich.map(|_| {
            let end = a.offset + rich_rows.len();
            let mut data = json!({"total": total, "offset": a.offset, "objects": rich_rows});
            // Absent at the end of the list, as in every other paged listing.
            if end < total {
                data["next_offset"] = json!(end);
            }
            data
        }),
        ..Default::default()
    })
}

/// Per-collection flags a view layer can set on its layer collections.
const LAYER_FLAGS: &[&str] = &["exclude", "holdout", "indirect_only"];

/// The view layer the user sees: the one of the first window showing the
/// current scene, else the context's.
fn active_view_layer<'py>(py: Python<'py>) -> PyResult<Obj<'py>> {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let scene_name = scene.string("name")?;
    for window in bpy.path("context.window_manager.windows")?.each()? {
        if window.g("scene")?.string("name")? == scene_name {
            return window.g("view_layer");
        }
    }
    bpy.path("context.view_layer")
}

/// The layer collection of `name` in a view layer's tree.
fn find_layer_collection<'py>(lc: &Obj<'py>, name: &str) -> PyResult<Option<Obj<'py>>> {
    if lc.string("name")? == name {
        return Ok(Some(lc.clone()));
    }
    for child in lc.g("children")?.each()? {
        if let Some(found) = find_layer_collection(&child, name)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn layer_collections(
    lc: &Obj<'_>,
    depth: usize,
    rows: &mut Vec<Value>,
    lines: &mut Vec<String>,
) -> PyResult<()> {
    let name = lc.string("name")?;
    let mut row = json!({"name": name, "depth": depth});
    let mut on = Vec::new();
    for flag in LAYER_FLAGS {
        let value = lc.b(flag)?;
        row[*flag] = json!(value);
        if value {
            on.push(*flag);
        }
    }
    lines.push(format!(
        "    {}{}{}",
        "  ".repeat(depth),
        name,
        if on.is_empty() {
            String::new()
        } else {
            format!(" [{}]", on.join(", "))
        }
    ));
    rows.push(row);
    for child in lc.g("children")?.each()? {
        layer_collections(&child, depth + 1, rows, lines)?;
    }
    Ok(())
}

fn list_view_layers(py: Python<'_>, only: Option<&str>) -> OpResult {
    let scene = bpy(py)?.path("context.scene")?;
    let layers = scene.g("view_layers")?;
    let active = active_view_layer(py)?.string("name")?;
    if let Some(name) = only {
        by_name(&layers, "view layer", name)?;
    }
    let mut out = format!(
        "view layers of scene \"{}\" ({}), active {active}:\n",
        scene.string("name")?,
        layers.len()?
    );
    let mut rows = Vec::new();
    for vl in layers.each()? {
        let name = vl.string("name")?;
        if only.is_some_and(|o| o != name) {
            continue;
        }
        let material = vl
            .opt("material_override")?
            .map(|m| m.string("name"))
            .transpose()?;
        out.push_str(&format!(
            "{} {name}  render {}  material override {}\n",
            if name == active { "*" } else { "-" },
            if vl.b("use")? { "on" } else { "off" },
            material.as_deref().unwrap_or("none"),
        ));
        let mut collections = Vec::new();
        let mut lines = Vec::new();
        layer_collections(&vl.g("layer_collection")?, 0, &mut collections, &mut lines)?;
        for line in lines {
            out.push_str(&line);
            out.push('\n');
        }
        rows.push(json!({
            "name": name,
            "active": name == active,
            "use": vl.b("use")?,
            "material_override": material,
            "collections": collections,
        }));
    }
    Ok(Reply {
        text: out,
        data: Some(json!({"active": active, "view_layers": rows})),
        ..Default::default()
    })
}

fn activate(py: Python<'_>, vl: &Obj<'_>) -> Result<(), OpErr> {
    let bpy = bpy(py)?;
    let scene_name = bpy.path("context.scene")?.string("name")?;
    let mut switched = 0;
    for window in bpy.path("context.window_manager.windows")?.each()? {
        if window.g("scene")?.string("name")? == scene_name {
            window.setattr("view_layer", vl)?;
            switched += 1;
        }
    }
    if switched == 0 {
        return Err(invalid(
            "no window shows this scene, so there is no active view layer to switch",
        ));
    }
    Ok(())
}

/// material_override and collection_flags on one view layer.
fn set_view_layer(
    py: Python<'_>,
    vl: &Obj<'_>,
    a: &SceneArgs,
    done: &mut Vec<String>,
) -> Result<(), OpErr> {
    if let Some(m) = &a.material_override {
        if m.is_empty() {
            vl.setattr("material_override", py.None())?;
            done.push("material override cleared".into());
        } else {
            let mat = by_name(&bpy(py)?.path("data.materials")?, "material", m)?;
            vl.setattr("material_override", &mat)?;
            done.push(format!("material override {m}"));
        }
    }
    if !a.collection_flags.is_empty() {
        if let Some(unknown) = a
            .collection_flags
            .keys()
            .find(|k| !LAYER_FLAGS.contains(&k.as_str()))
        {
            return Err(invalid(format!(
                "unknown collection flag '{unknown}' ({})",
                LAYER_FLAGS.join(", ")
            )));
        }
        let coll = a.collection.as_deref().ok_or_else(|| {
            invalid("collection_flags needs `collection`: the collection to set them on")
        })?;
        let root = vl.g("layer_collection")?;
        let lc = find_layer_collection(&root, coll)?.ok_or_else(|| {
            let mut rows = Vec::new();
            let mut lines = Vec::new();
            let _ = layer_collections(&root, 0, &mut rows, &mut lines);
            let names: Vec<String> = rows
                .iter()
                .filter_map(|r| r["name"].as_str().map(String::from))
                .collect();
            invalid(format!(
                "no collection '{coll}' in view layer '{}'. Collections: {}",
                vl.string("name").unwrap_or_default(),
                names.join(", ")
            ))
        })?;
        // Apply in a fixed order: exclude first, as it governs the others.
        for flag in LAYER_FLAGS {
            let Some(value) = a.collection_flags.get(*flag) else {
                continue;
            };
            let value = value
                .as_bool()
                .ok_or_else(|| invalid(format!("collection_flags.{flag} must be true or false")))?;
            lc.setattr(*flag, value).map_err(|e| {
                invalid(format!(
                    "cannot set {flag} on '{coll}': {}",
                    crate::error::describe(py, &e)
                ))
            })?;
            done.push(format!("{coll} {flag}={value}"));
        }
    }
    Ok(())
}

/// scene with view_layer_action: list, create, activate, set or delete.
pub fn view_layers(py: Python<'_>, a: &SceneArgs) -> OpResult {
    let action = a
        .view_layer_action
        .as_deref()
        .unwrap_or("list")
        .trim()
        .to_lowercase();
    let scene = bpy(py)?.path("context.scene")?;
    let layers = scene.g("view_layers")?;
    let name = a.view_layer.as_deref();
    let need_name = || name.ok_or_else(|| invalid(format!("{action} needs view_layer")));
    let mut done = Vec::new();
    match action.as_str() {
        "list" => return list_view_layers(py, name),
        "create" => {
            let name = need_name()?;
            if !layers.call_method1("get", (name,))?.is_none() {
                return Err(invalid(format!("view layer '{name}' already exists")));
            }
            let vl = layers.call_method1("new", (name,))?;
            done.push(format!("created view layer {}", vl.string("name")?));
            set_view_layer(py, &vl, a, &mut done)?;
        }
        "activate" => {
            let vl = by_name(&layers, "view layer", need_name()?)?;
            activate(py, &vl)?;
            done.push(format!("active view layer {}", vl.string("name")?));
        }
        "set" => {
            if a.material_override.is_none() && a.collection_flags.is_empty() {
                return Err(invalid(
                    "set needs material_override and/or collection_flags (with collection)",
                ));
            }
            let vl = match name {
                Some(n) => by_name(&layers, "view layer", n)?,
                None => active_view_layer(py)?,
            };
            done.push(format!("view layer {}", vl.string("name")?));
            set_view_layer(py, &vl, a, &mut done)?;
        }
        "delete" => {
            let vl = by_name(&layers, "view layer", need_name()?)?;
            if layers.len()? < 2 {
                return Err(invalid("cannot delete the only view layer of the scene"));
            }
            let was_active = active_view_layer(py)?.string("name")? == vl.string("name")?;
            layers.call_method1("remove", (&vl,))?;
            done.push(format!("deleted view layer {}", need_name()?));
            if was_active {
                done.push(format!(
                    "active view layer now {}",
                    active_view_layer(py)?.string("name")?
                ));
            }
        }
        other => {
            return Err(invalid(format!(
                "unknown view_layer_action '{other}' (list, create, activate, set, delete)"
            )));
        }
    }
    let mut reply = list_view_layers(py, None)?;
    reply.text = format!("{}.\n{}", done.join("; "), reply.text);
    Ok(reply)
}
