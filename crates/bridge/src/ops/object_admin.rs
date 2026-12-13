//! object: delete with a reference report, viewport proxies, and collection
//! management (create, rename, reparent, flags).

use crate::error::{OpErr, OpResult, invalid};
use crate::kwargs;
use crate::lookup::by_name;
use crate::ops::modifier::{gn_inputs, input_values};
use crate::ops::util::{UsersCollection, remove_orphans, update};
use crate::px::{Obj, Px, bpy};
use bmcp_proto::{ObjectArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

fn ptr(o: &Obj<'_>) -> PyResult<usize> {
    o.call_method0("as_pointer")?.extract()
}

/// A reference from something that stays to an object being deleted.
struct Ref {
    target: String,
    kind: &'static str,
    by: String,
    detail: String,
}

impl Ref {
    fn json(&self) -> Value {
        json!({"object": self.target, "kind": self.kind, "by": self.by, "detail": self.detail})
    }
    fn line(&self) -> String {
        format!(
            "{} <- {} {}: {}",
            self.target, self.kind, self.by, self.detail
        )
    }
}

/// The doomed objects a value points at: the object itself, or those a
/// collection holds.
struct Targets {
    ids: HashMap<usize, String>,
    collections: HashMap<usize, Vec<String>>,
}

impl Targets {
    fn hits(&mut self, v: &Obj<'_>) -> PyResult<Vec<String>> {
        if v.is_none() || !v.hasattr("bl_rna")? {
            return Ok(Vec::new());
        }
        let p = ptr(v)?;
        if let Some(n) = self.ids.get(&p) {
            return Ok(vec![n.clone()]);
        }
        if v.path("bl_rna.identifier")?.extract::<String>()? != "Collection" {
            return Ok(Vec::new());
        }
        if let Some(found) = self.collections.get(&p) {
            return Ok(found.clone());
        }
        let mut found = Vec::new();
        for o in v.g("all_objects")?.each()? {
            if let Some(n) = self.ids.get(&ptr(&o)?) {
                found.push(n.clone());
            }
        }
        self.collections.insert(p, found.clone());
        Ok(found)
    }
}

/// Names of the pointer properties that hold an object or a collection,
/// per struct type (learned once per type).
#[derive(Default)]
struct Pointers(HashMap<String, Vec<String>>);

impl Pointers {
    /// The objects and collections a struct points at, by property.
    fn of<'py>(&mut self, s: &Obj<'py>) -> PyResult<Vec<(String, Obj<'py>)>> {
        let kind: String = s.path("bl_rna.identifier")?.extract()?;
        if !self.0.contains_key(&kind) {
            let mut names = Vec::new();
            for prop in s.path("bl_rna.properties")?.each()? {
                if prop.string("type")? != "POINTER" {
                    continue;
                }
                let Some(fixed) = prop.opt("fixed_type")? else {
                    continue;
                };
                if matches!(
                    fixed.string("identifier")?.as_str(),
                    "Object" | "Collection"
                ) {
                    names.push(prop.string("identifier")?);
                }
            }
            self.0.insert(kind.clone(), names);
        }
        let mut out = Vec::new();
        for id in &self.0[&kind] {
            if let Ok(v) = s.getattr(id.as_str())
                && !v.is_none()
            {
                out.push((id.clone(), v));
            }
        }
        Ok(out)
    }
}

/// Everything outside `doomed` that refers to one of them: children,
/// modifiers, Geometry Nodes inputs, constraints, instanced collections,
/// scene cameras, depth-of-field focus, particles, curve bevel/taper,
/// drivers, and any other user Blender knows of.
fn references(py: Python<'_>, doomed: &[Obj<'_>]) -> PyResult<Vec<Ref>> {
    let data = bpy(py)?.g("data")?;
    let mut t = Targets {
        ids: doomed
            .iter()
            .map(|o| Ok((ptr(o)?, o.string("name")?)))
            .collect::<PyResult<_>>()?,
        collections: HashMap::new(),
    };
    let mut out: Vec<Ref> = Vec::new();
    let mut pointers = Pointers::default();
    let push = |out: &mut Vec<Ref>, targets: Vec<String>, kind, by: &str, detail: String| {
        for target in targets {
            out.push(Ref {
                target,
                kind,
                by: by.to_string(),
                detail: detail.clone(),
            });
        }
    };
    for s in data.g("objects")?.each()? {
        if t.ids.contains_key(&ptr(&s)?) {
            continue;
        }
        let by = s.string("name")?;
        if let Some(p) = s.opt("parent")? {
            let hits = t.hits(&p)?;
            push(
                &mut out,
                hits,
                "child",
                &by,
                "its child: unparented and kept in place".into(),
            );
        }
        for m in s.g("modifiers")?.each()? {
            let mname = m.string("name")?;
            for (prop, v) in pointers.of(&m)? {
                let hits = t.hits(&v)?;
                push(
                    &mut out,
                    hits,
                    "modifier",
                    &by,
                    format!("modifier {mname}.{prop}"),
                );
            }
            if m.string("type")? == "NODES"
                && let Some(group) = m.opt("node_group")?
            {
                for input in gn_inputs(&group)? {
                    if input.kind != "Object" && input.kind != "Collection" {
                        continue;
                    }
                    let v = match input_values(&m) {
                        Some(values) => values.g(&input.identifier)?.g("value")?,
                        None => match m.get_item(&input.identifier) {
                            Ok(v) => v,
                            Err(_) => continue,
                        },
                    };
                    let hits = t.hits(&v)?;
                    push(
                        &mut out,
                        hits,
                        "geometry_nodes",
                        &by,
                        format!("modifier {mname} input '{}'", input.name),
                    );
                }
            }
        }
        for c in s.g("constraints")?.each()? {
            let cname = c.string("name")?;
            for (prop, v) in pointers.of(&c)? {
                let hits = t.hits(&v)?;
                push(
                    &mut out,
                    hits,
                    "constraint",
                    &by,
                    format!("constraint {cname}.{prop}"),
                );
            }
            if let Ok(targets) = c.g("targets") {
                for (i, target) in targets.each()?.iter().enumerate() {
                    if let Some(v) = target.opt("target")? {
                        let hits = t.hits(&v)?;
                        push(
                            &mut out,
                            hits,
                            "constraint",
                            &by,
                            format!("constraint {cname}.targets[{i}]"),
                        );
                    }
                }
            }
        }
        if s.string("instance_type")? == "COLLECTION"
            && let Some(ic) = s.opt("instance_collection")?
        {
            let hits = t.hits(&ic)?;
            push(
                &mut out,
                hits,
                "instanced_collection",
                &by,
                format!("instances collection {} that holds it", ic.string("name")?),
            );
        }
    }
    for scene in data.g("scenes")?.each()? {
        if let Some(cam) = scene.opt("camera")? {
            let hits = t.hits(&cam)?;
            push(
                &mut out,
                hits,
                "scene_camera",
                &scene.string("name")?,
                "the scene's active camera".into(),
            );
        }
    }
    for cam in data.g("cameras")?.each()? {
        if let Some(f) = cam.path("dof")?.opt("focus_object")? {
            let hits = t.hits(&f)?;
            push(
                &mut out,
                hits,
                "camera_focus",
                &cam.string("name")?,
                "depth of field focus object".into(),
            );
        }
    }
    for p in data.g("particles")?.each()? {
        for (prop, v) in pointers.of(&p)? {
            let hits = t.hits(&v)?;
            push(
                &mut out,
                hits,
                "particles",
                &p.string("name")?,
                format!("particle settings {prop}"),
            );
        }
    }
    for cu in data.g("curves")?.each()? {
        for (prop, v) in pointers.of(&cu)? {
            let hits = t.hits(&v)?;
            push(
                &mut out,
                hits,
                "curve",
                &cu.string("name")?,
                format!("curve {prop}"),
            );
        }
    }
    for coll in [
        "objects",
        "meshes",
        "materials",
        "lights",
        "cameras",
        "worlds",
        "scenes",
        "node_groups",
        "shape_keys",
        "curves",
    ] {
        let Ok(items) = data.g(coll) else {
            continue;
        };
        for id in items.each()? {
            if coll == "objects" && t.ids.contains_key(&ptr(&id)?) {
                continue;
            }
            let Some(ad) = id.getattr("animation_data").ok().filter(|a| !a.is_none()) else {
                continue;
            };
            for fc in ad.g("drivers")?.each()? {
                let path = format!("{}[{}]", fc.string("data_path")?, fc.i("array_index")?);
                for var in fc.path("driver.variables")?.each()? {
                    for target in var.g("targets")?.each()? {
                        if let Some(v) = target.opt("id")? {
                            let hits = t.hits(&v)?;
                            push(
                                &mut out,
                                hits,
                                "driver",
                                &id.string("name")?,
                                format!("driver on {path}, variable {}", var.string("name")?),
                            );
                        }
                    }
                }
            }
        }
    }
    // Anything else Blender counts as a user (membership aside).
    let explained: HashSet<(String, String)> = out
        .iter()
        .map(|r| (r.target.clone(), r.by.clone()))
        .collect();
    let map = data.call_method(
        "user_map",
        (),
        Some(&kwargs!(py, "subset" => doomed.to_vec())),
    )?;
    for o in doomed {
        let target = o.string("name")?;
        let Ok(users) = map.get_item(o) else {
            continue;
        };
        for u in users.each()? {
            let kind = u.string("id_type").unwrap_or_default();
            if matches!(kind.as_str(), "COLLECTION" | "SCENE") || t.ids.contains_key(&ptr(&u)?) {
                continue;
            }
            let by = u.string("name")?;
            if !explained.contains(&(target.clone(), by.clone())) {
                out.push(Ref {
                    target: target.clone(),
                    kind: "other",
                    by: by.clone(),
                    detail: format!("used by {} {by}", kind.to_lowercase()),
                });
            }
        }
    }
    Ok(out)
}

/// object action=delete: dry_run, include_children and mode.
pub fn delete(py: Python<'_>, a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    let mode = a
        .mode
        .as_deref()
        .unwrap_or("delete_data")
        .trim()
        .to_lowercase();
    if mode != "delete_data" && mode != "unlink" {
        return Err(invalid(format!(
            "unknown delete mode '{mode}' (delete_data, unlink)"
        )));
    }
    let keep_data = mode == "unlink";
    update(py);
    let mut doomed: Vec<Obj<'_>> = objs.to_vec();
    let mut seen: HashSet<usize> = doomed.iter().map(ptr).collect::<PyResult<_>>()?;
    if a.include_children {
        for o in objs {
            for c in o.g("children_recursive")?.each()? {
                if seen.insert(ptr(&c)?) {
                    doomed.push(c);
                }
            }
        }
    }
    let names: Vec<String> = doomed
        .iter()
        .map(|o| o.string("name"))
        .collect::<PyResult<_>>()?;
    let refs = references(py, &doomed)?;

    // Per object: parent, children, and whether its data goes with it.
    let mut users_left: HashMap<usize, i64> = HashMap::new();
    for o in &doomed {
        if let Some(d) = o.opt("data")? {
            let p = ptr(&d)?;
            let left = users_left.entry(p).or_insert(d.i("users")?);
            *left -= 1;
        }
    }
    let mut items = Vec::new();
    let mut removed_data = Vec::new();
    for o in &doomed {
        let data = o.opt("data")?;
        let data_name = data.as_ref().map(|d| d.string("name")).transpose()?;
        let goes = match &data {
            Some(d) if !keep_data => users_left[&ptr(d)?] <= 0,
            _ => false,
        };
        if goes
            && let Some(n) = &data_name
            && !removed_data.contains(n)
        {
            removed_data.push(n.clone());
        }
        items.push(json!({
            "name": o.string("name")?,
            "type": o.string("type")?,
            "parent": o.opt("parent")?.map(|p| p.string("name")).transpose()?,
            "children": o.g("children")?.each()?.iter().map(|c| c.string("name")).collect::<PyResult<Vec<_>>>()?,
            "data": data_name,
            "data_removed": goes,
        }));
    }
    let ref_lines: Vec<String> = refs.iter().map(Ref::line).collect();
    let refs_json: Vec<Value> = refs.iter().map(Ref::json).collect();
    let data = json!({
        "dry_run": a.dry_run,
        "mode": mode,
        "objects": items,
        "data_removed": removed_data,
        "references": refs_json,
    });
    let list_refs = |text: &mut String, heading: &str| {
        if ref_lines.is_empty() {
            text.push_str("\nNothing else refers to them.");
            return;
        }
        text.push_str(&format!("\n{heading} ({}):", ref_lines.len()));
        for l in ref_lines.iter().take(100) {
            text.push_str(&format!("\n  {l}"));
        }
        if ref_lines.len() > 100 {
            text.push_str(&format!("\n  ... {} more", ref_lines.len() - 100));
        }
    };

    if a.dry_run {
        let mut text = format!(
            "Dry run: would {} {} object(s): {}.",
            if keep_data { "unlink" } else { "delete" },
            names.len(),
            names.join(", ")
        );
        if !removed_data.is_empty() {
            text.push_str(&format!(
                " Their unused data would go too: {}.",
                removed_data.join(", ")
            ));
        }
        list_refs(&mut text, "References to them");
        return Ok(Reply {
            text,
            data: Some(data),
            ..Default::default()
        });
    }

    // Children that survive keep their place in the world.
    let mut orphans = Vec::new();
    for o in &doomed {
        for child in o.g("children")?.each()? {
            if !seen.contains(&ptr(&child)?) {
                let world = child.g("matrix_world")?.call_method0("copy")?;
                orphans.push((child, world));
            }
        }
    }
    for (child, _) in &orphans {
        child.setattr("parent", py.None())?;
    }
    let mut datas = Vec::new();
    let objects = bpy(py)?.path("data.objects")?;
    let holders = keep_data.then(|| UsersCollection::new(py)).transpose()?;
    for o in &doomed {
        if let Some(holders) = &holders {
            for h in holders.of(o)? {
                h.coll.g("objects")?.call_method1("unlink", (o,))?;
            }
            continue;
        }
        if let Some(d) = o.opt("data")? {
            datas.push(d);
        }
        objects.call_method("remove", (o,), Some(&kwargs!(py, "do_unlink" => true)))?;
    }
    for (child, world) in &orphans {
        child.setattr("matrix_world", world)?;
    }
    remove_orphans(py, datas);
    let mut text = if keep_data {
        format!(
            "Unlinked {} object(s) from every collection, keeping them and their data: {}.",
            names.len(),
            names.join(", ")
        )
    } else {
        format!("Deleted {} object(s): {}.", names.len(), names.join(", "))
    };
    if !orphans.is_empty() {
        text.push_str(&format!(
            " {} child object(s) were unparented and kept in place.",
            orphans.len()
        ));
    }
    list_refs(
        &mut text,
        if keep_data {
            "References that still point at them"
        } else {
            "References that pointed at them, now cleared"
        },
    );
    Ok(Reply {
        text,
        data: Some(data),
        ..Default::default()
    })
}

/// Custom property remembering the display type a proxy replaced.
const PROXY_DISPLAY: &str = "_bmcp_proxy_display";
/// Name of the viewport-only Decimate modifier a proxy adds.
pub(crate) const PROXY_MODIFIER: &str = "Proxy Decimate";

/// object action=proxy: lighter viewport drawing, renders unchanged.
pub fn proxy(a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    let o = &a.options;
    if let Some(unknown) = o
        .keys()
        .find(|k| !matches!(k.as_str(), "display" | "decimate" | "clear"))
    {
        return Err(invalid(format!(
            "unknown proxy option '{unknown}' (display, decimate, clear)"
        )));
    }
    let clear = match o.get("clear") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| invalid("options.clear must be true or false"))?,
    };
    let mut lines = Vec::new();
    if clear {
        for ob in objs {
            let name = ob.string("name")?;
            let mut undone = Vec::new();
            if let Ok(v) = ob.get_item(PROXY_DISPLAY) {
                let old: String = v.extract()?;
                ob.setattr("display_type", old.as_str())?;
                ob.del_item(PROXY_DISPLAY)?;
                undone.push(format!("display {}", old.to_lowercase()));
            }
            let mods = ob.g("modifiers")?;
            let m = mods.call_method1("get", (PROXY_MODIFIER,))?;
            if !m.is_none() {
                mods.call_method1("remove", (&m,))?;
                undone.push("viewport decimate removed".into());
            }
            lines.push(if undone.is_empty() {
                format!("{name}: no proxy to clear")
            } else {
                format!("{name}: {}", undone.join(", "))
            });
        }
        return Ok(Reply::text(format!(
            "Cleared proxies on {} object(s):\n{}",
            objs.len(),
            lines.join("\n")
        )));
    }
    let ratio = match o.get("decimate") {
        None => None,
        Some(v) => {
            let r = v.as_f64().filter(|r| *r > 0.0 && *r < 1.0).ok_or_else(|| {
                invalid(
                    "options.decimate is the share of faces to keep, between 0 and 1 (e.g. 0.1)",
                )
            })?;
            Some(r)
        }
    };
    let display = match o.get("display") {
        None if ratio.is_some() => None,
        None => Some("BOUNDS".to_string()),
        Some(v) => {
            let d = v.as_str().unwrap_or_default().to_uppercase();
            if !matches!(d.as_str(), "BOUNDS" | "WIRE" | "SOLID" | "TEXTURED") {
                return Err(invalid(format!(
                    "unknown proxy display {v} (bounds, wire, solid, textured)"
                )));
            }
            Some(d)
        }
    };
    if ratio.is_some()
        && let Some(bad) = objs
            .iter()
            .find(|ob| ob.string("type").is_ok_and(|t| t != "MESH"))
    {
        return Err(invalid(format!(
            "'{}' is a {}: options.decimate works on meshes only (use options.display=bounds or wire for other objects)",
            bad.string("name")?,
            bad.string("type")?
        )));
    }
    for ob in objs {
        let name = ob.string("name")?;
        let mut done = Vec::new();
        if let Some(d) = &display {
            if ob.get_item(PROXY_DISPLAY).is_err() {
                ob.set_item(PROXY_DISPLAY, ob.string("display_type")?)?;
            }
            ob.setattr("display_type", d.as_str())?;
            done.push(format!("display {}", d.to_lowercase()));
        }
        if let Some(r) = ratio {
            let mods = ob.g("modifiers")?;
            let mut m = mods.call_method1("get", (PROXY_MODIFIER,))?;
            if m.is_none() {
                m = mods.call_method1("new", (PROXY_MODIFIER, "DECIMATE"))?;
            }
            m.setattr("decimate_type", "COLLAPSE")?;
            m.setattr("ratio", r)?;
            m.setattr("show_viewport", true)?;
            m.setattr("show_render", false)?;
            done.push(format!("viewport decimate {r} (render keeps every face)"));
        }
        lines.push(format!("{name}: {}", done.join(", ")));
    }
    Ok(Reply::text(format!(
        "Proxy on {} object(s), renders unchanged (options.clear=true restores them):\n{}",
        objs.len(),
        lines.join("\n")
    )))
}

/// Collection flags set with options on any collection mode.
pub const COLLECTION_FLAGS: &[&str] = &["hide_render", "hide_viewport", "hide_select"];

/// The flags given in options, checked.
pub fn collection_flags(a: &ObjectArgs) -> Result<Vec<(&'static str, bool)>, OpErr> {
    let mut out = Vec::new();
    for flag in COLLECTION_FLAGS {
        if let Some(v) = a.options.get(*flag) {
            let b = v
                .as_bool()
                .ok_or_else(|| invalid(format!("options.{flag} must be true or false")))?;
            out.push((*flag, b));
        }
    }
    Ok(out)
}

/// Sets the flags and describes them.
pub fn apply_collection_flags(coll: &Obj<'_>, flags: &[(&str, bool)]) -> PyResult<String> {
    for (flag, v) in flags {
        coll.setattr(*flag, *v)?;
    }
    Ok(flags
        .iter()
        .map(|(f, v)| format!("{f}={v}"))
        .collect::<Vec<_>>()
        .join(", "))
}

/// The chain of collection names from the scene collection down to `coll`.
fn collection_path(py: Python<'_>, coll: &Obj<'_>) -> PyResult<Vec<String>> {
    fn find(node: &Obj<'_>, target: usize, path: &mut Vec<String>) -> PyResult<bool> {
        path.push(node.string("name")?);
        if ptr(node)? == target {
            return Ok(true);
        }
        for c in node.g("children")?.each()? {
            if find(&c, target, path)? {
                return Ok(true);
            }
        }
        path.pop();
        Ok(false)
    }
    let mut path = Vec::new();
    let root = bpy(py)?.path("context.scene.collection")?;
    if !find(&root, ptr(coll)?, &mut path)? {
        path.clear();
    }
    Ok(path)
}

/// The parent collection named in `parent`, or the scene collection.
fn parent_collection<'py>(py: Python<'py>, a: &ObjectArgs) -> Result<Obj<'py>, OpErr> {
    let scene_coll = bpy(py)?.path("context.scene.collection")?;
    match a.parent.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        None => Ok(scene_coll),
        Some(p) if p == scene_coll.string("name")? => Ok(scene_coll),
        Some(p) => by_name(&bpy(py)?.path("data.collections")?, "collection", p),
    }
}

/// collection modes create, rename, reparent and flags.
pub fn collection(py: Python<'_>, a: &ObjectArgs, mode: &str, objs: &[Obj<'_>]) -> OpResult {
    let name = a.collection.as_deref().ok_or_else(|| {
        invalid(format!(
            "collection mode={mode} needs `collection`: the collection's name"
        ))
    })?;
    let flags = collection_flags(a)?;
    let colls = bpy(py)?.path("data.collections")?;
    let scene_coll = bpy(py)?.path("context.scene.collection")?;
    let text = match mode {
        "create" => {
            let parent = parent_collection(py, a)?;
            let existing = colls.call_method1("get", (name,))?;
            if !existing.is_none() || name == scene_coll.string("name")? {
                let path = if existing.is_none() {
                    Vec::new()
                } else {
                    collection_path(py, &existing)?
                };
                return Err(invalid(format!(
                    "collection '{name}' already exists{}: use mode=reparent to move it, rename to rename it, or pick another name",
                    if path.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", path.join(" > "))
                    }
                )));
            }
            let made = colls.call_method1("new", (name,))?;
            parent.g("children")?.call_method1("link", (&made,))?;
            let holders = UsersCollection::new(py)?;
            for o in objs {
                holders.move_to(o, &made)?;
            }
            let mut t = format!(
                "Created collection {} under {}",
                made.string("name")?,
                parent.string("name")?
            );
            if !objs.is_empty() {
                t.push_str(&format!(" and moved {} object(s) into it", objs.len()));
            }
            t
        }
        "rename" | "reparent" | "flags" => {
            if name == scene_coll.string("name")? {
                return Err(invalid(
                    "the scene collection cannot be renamed, moved or flagged: name one of its children",
                ));
            }
            let coll = by_name(&colls, "collection", name)?;
            match mode {
                "rename" => {
                    let new = a
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                        .ok_or_else(|| {
                            invalid("collection mode=rename needs `name`: the new name")
                        })?;
                    if new != name && !colls.call_method1("get", (new,))?.is_none() {
                        return Err(invalid(format!(
                            "a collection named '{new}' already exists: pick another name"
                        )));
                    }
                    coll.setattr("name", new)?;
                    format!("Renamed collection {name} to {}", coll.string("name")?)
                }
                "reparent" => {
                    let parent = parent_collection(py, a)?;
                    let target = ptr(&parent)?;
                    let inside = ptr(&coll)? == target
                        || coll
                            .g("children_recursive")?
                            .each()?
                            .iter()
                            .any(|c| ptr(c).is_ok_and(|p| p == target));
                    if inside {
                        return Err(invalid(format!(
                            "cannot put '{name}' inside '{}': that is the collection itself or one of its children",
                            parent.string("name")?
                        )));
                    }
                    // Unlink from its parents in this scene's tree, link under the new one.
                    let mut parents = vec![scene_coll.clone()];
                    parents.extend(scene_coll.g("children_recursive")?.each()?);
                    let cp = ptr(&coll)?;
                    let mut old = Vec::new();
                    for p in &parents {
                        let children = p.g("children")?;
                        if children
                            .each()?
                            .iter()
                            .any(|c| ptr(c).is_ok_and(|x| x == cp))
                        {
                            if ptr(p)? != target {
                                children.call_method1("unlink", (&coll,))?;
                            }
                            old.push(p.string("name")?);
                        }
                    }
                    let children = parent.g("children")?;
                    if !children
                        .each()?
                        .iter()
                        .any(|c| ptr(c).is_ok_and(|x| x == cp))
                    {
                        children.call_method1("link", (&coll,))?;
                    }
                    format!(
                        "Moved collection {name} from {} to {}",
                        if old.is_empty() {
                            "nowhere in this scene".into()
                        } else {
                            old.join(", ")
                        },
                        parent.string("name")?
                    )
                }
                _ => {
                    if flags.is_empty() {
                        return Err(invalid(format!(
                            "collection mode=flags needs options with one of {}",
                            COLLECTION_FLAGS.join(", ")
                        )));
                    }
                    format!("Collection {name}")
                }
            }
        }
        other => {
            return Err(invalid(format!(
                "unknown collection mode '{other}' (move, link, unlink, exclude, create, rename, reparent, flags)"
            )));
        }
    };
    let coll = match mode {
        "rename" => by_name(
            &colls,
            "collection",
            a.name.as_deref().unwrap_or(name).trim(),
        )?,
        _ => by_name(&colls, "collection", name)?,
    };
    let mut text = text;
    if !flags.is_empty() {
        text.push_str(&format!(": {}", apply_collection_flags(&coll, &flags)?));
    }
    let path = collection_path(py, &coll)?;
    let mut flag_values = Map::new();
    for f in COLLECTION_FLAGS {
        flag_values.insert(f.to_string(), json!(coll.b(f)?));
    }
    if !path.is_empty() {
        text.push_str(&format!(" ({}).", path.join(" > ")));
    } else {
        text.push('.');
    }
    Ok(Reply {
        text,
        data: Some(json!({
            "collection": coll.string("name")?,
            "path": path,
            "flags": flag_values,
        })),
        ..Default::default()
    })
}
