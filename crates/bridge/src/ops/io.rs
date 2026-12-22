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
    if ext.starts_with("usd") {
        report_usd_colors(py, a, comparable, &mut text, &mut data);
    }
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
