//! Object-level operations: create, place, organise and remove objects
//! without writing a script.

use crate::error::{OpErr, OpResult, invalid};
use crate::ops::curve_spec;
use crate::ops::io::{call_op, op_kwargs};
use crate::ops::look::bounds;
use crate::ops::measure::{Surfaces, clearance, depsgraph, j3, r6, tilt_deg, unit, world_points};
use crate::ops::util::{
    UsersCollection, assign_material, ensure_collection, matrix, move_to_collection, object_mode,
    rad, real_users, remove_orphans, select_only, set_parent, update,
};
use crate::px::{Obj, Px, bpy, foreach_get_f32, foreach_set_f32, json_to_py, num, py_to_json};
use crate::rna::{assign, floats};
use crate::{kwargs, lookup};
use bmcp_proto::{ObjectAction, ObjectArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};

/// kind, add operator, fixed operator argument.
type Kind = (
    &'static str,
    &'static str,
    Option<(&'static str, &'static str)>,
);

const KINDS: &[Kind] = &[
    ("cube", "mesh.primitive_cube_add", None),
    ("plane", "mesh.primitive_plane_add", None),
    ("circle", "mesh.primitive_circle_add", None),
    ("sphere", "mesh.primitive_uv_sphere_add", None),
    ("uv_sphere", "mesh.primitive_uv_sphere_add", None),
    ("ico_sphere", "mesh.primitive_ico_sphere_add", None),
    ("cylinder", "mesh.primitive_cylinder_add", None),
    ("cone", "mesh.primitive_cone_add", None),
    ("torus", "mesh.primitive_torus_add", None),
    ("grid", "mesh.primitive_grid_add", None),
    ("monkey", "mesh.primitive_monkey_add", None),
    ("empty", "object.empty_add", None),
    ("camera", "object.camera_add", None),
    ("light", "object.light_add", Some(("type", "POINT"))),
    ("point", "object.light_add", Some(("type", "POINT"))),
    ("sun", "object.light_add", Some(("type", "SUN"))),
    ("spot", "object.light_add", Some(("type", "SPOT"))),
    ("area", "object.light_add", Some(("type", "AREA"))),
    ("text", "object.text_add", None),
    ("curve", "curve.primitive_bezier_curve_add", None),
    ("armature", "object.armature_add", None),
];

fn v3(v: &[f64]) -> String {
    format!(
        "({})",
        v.iter().map(|x| num(*x)).collect::<Vec<_>>().join(", ")
    )
}

fn names(objs: &[Obj<'_>]) -> String {
    objs.iter()
        .filter_map(|o| o.string("name").ok())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Applies the location, rotation and scale arguments to one object.
fn place(o: &Obj<'_>, a: &ObjectArgs, relative: bool) -> PyResult<()> {
    if let Some(l) = a.location {
        let cur = floats(&o.g("location")?).unwrap_or_else(|| vec![0.0; 3]);
        let v: Vec<f64> = (0..3)
            .map(|i| if relative { cur[i] + l[i] } else { l[i] })
            .collect();
        o.setattr("location", v)?;
    }
    if a.rotation.is_some() || a.yaw_only {
        if !matches!(
            o.string("rotation_mode")?.as_str(),
            "XYZ" | "XZY" | "YXZ" | "YZX" | "ZXY" | "ZYX"
        ) {
            o.setattr("rotation_mode", "XYZ")?;
        }
        let cur = floats(&o.g("rotation_euler")?).unwrap_or_else(|| vec![0.0; 3]);
        let v: Vec<f64> = (0..3)
            .map(|i| match a.rotation {
                // Upright: no tilt about X or Y, whatever was there before.
                _ if a.yaw_only && i < 2 => 0.0,
                Some(r) if relative => cur[i] + rad(r[i]),
                Some(r) => rad(r[i]),
                None => cur[i],
            })
            .collect();
        o.setattr("rotation_euler", v)?;
    }
    if let Some(s) = a.scale {
        let cur = floats(&o.g("scale")?).unwrap_or_else(|| vec![1.0; 3]);
        let v: Vec<f64> = (0..3)
            .map(|i| if relative { cur[i] * s[i] } else { s[i] })
            .collect();
        o.setattr("scale", v)?;
    }
    Ok(())
}

fn describe(o: &Obj<'_>) -> PyResult<String> {
    let loc = floats(&o.g("location")?).unwrap_or_default();
    let rot: Vec<f64> = floats(&o.g("rotation_euler")?)
        .unwrap_or_default()
        .iter()
        .map(|r| r.to_degrees())
        .collect();
    let scale = floats(&o.g("scale")?).unwrap_or_default();
    let mut s = format!("{}: loc {}", o.string("name")?, v3(&loc));
    if rot.iter().any(|r| r.abs() > 1e-4) {
        s.push_str(&format!(" rot {} deg", v3(&rot)));
    }
    if scale.iter().any(|v| (v - 1.0).abs() > 1e-5) {
        s.push_str(&format!(" scale {}", v3(&scale)));
    }
    Ok(s)
}

/// The parent and material named for a new object, looked up before
/// anything is created so that a typo fails cleanly.
type Refs<'py> = (Option<Obj<'py>>, Option<Obj<'py>>);

fn refs<'py>(py: Python<'py>, a: &ObjectArgs) -> Result<Refs<'py>, OpErr> {
    let parent = match a.parent.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => Some(lookup::object(py, p)?),
        None => None,
    };
    let material = match &a.material {
        Some(m) => Some(lookup::by_name(
            &bpy(py)?.path("data.materials")?,
            "material",
            m,
        )?),
        None => None,
    };
    Ok((parent, material))
}

/// Files the new object, parents it, gives it its material and reports it.
fn finish(py: Python<'_>, o: &Obj<'_>, a: &ObjectArgs, refs: Refs<'_>, detail: &str) -> OpResult {
    let (parent, material) = refs;
    if let Some(c) = &a.collection {
        move_to_collection(o, &ensure_collection(py, c)?)?;
    }
    if let Some(p) = &parent {
        update(py);
        set_parent(o, Some(p))?;
    }
    if let Some(m) = &material {
        assign_material(o, m, None)?;
    }
    update(py);
    let dims = floats(&o.g("dimensions")?).unwrap_or_default();
    let size = if dims.iter().any(|d| *d > 0.0) {
        format!(
            ", size {}",
            dims.iter().map(|d| num(*d)).collect::<Vec<_>>().join(" x ")
        )
    } else {
        String::new()
    };
    let light = light_readback(o)?;
    let text = format!(
        "Created {} '{}' at {}{size}{}{detail}.",
        o.string("type")?.to_lowercase(),
        o.string("name")?,
        v3(&floats(&o.g("location")?).unwrap_or_default()),
        light.as_ref().map(|(t, _)| t.as_str()).unwrap_or_default()
    );
    Ok(match light {
        Some((_, data)) => Reply {
            text,
            data: Some(json!({"object": o.string("name")?, "light": data})),
            blobs: Vec::new(),
        },
        None => Reply::text(text),
    })
}

/// Links an object made from data into the active collection (or the scene
/// collection when that one is excluded), at the 3D cursor unless a
/// location is given, and makes it the selection like the add operators do.
fn link_new<'py>(
    py: Python<'py>,
    o: &Obj<'py>,
    a: &ObjectArgs,
    avoid: Option<&Obj<'py>>,
) -> Result<(), OpErr> {
    let bpy = bpy(py)?;
    let scene_coll = bpy.path("context.scene.collection")?;
    let coll = bpy
        .path("context.view_layer.active_layer_collection.collection")
        .ok()
        .filter(|c| avoid.is_none_or(|x| !contains_collection(x, c)))
        .unwrap_or(scene_coll);
    coll.g("objects")?.call_method1("link", (o,))?;
    if a.location.is_none() {
        let cursor = bpy.path("context.scene.cursor.location")?;
        o.setattr("location", cursor.call_method0("copy")?)?;
    }
    place(o, a, false)?;
    let _ = select_only(py, std::slice::from_ref(o))?;
    Ok(())
}

/// True when `inner` is `outer` or nested anywhere inside it.
fn contains_collection(outer: &Obj<'_>, inner: &Obj<'_>) -> bool {
    if outer.eq(inner).unwrap_or(false) {
        return true;
    }
    outer
        .g("children_recursive")
        .and_then(|c| c.each())
        .is_ok_and(|all| all.iter().any(|c| c.eq(inner).unwrap_or(false)))
}

/// An empty that instances a collection.
fn create_instance(py: Python<'_>, a: &ObjectArgs) -> OpResult {
    let bpy = bpy(py)?;
    let colls = bpy.path("data.collections")?;
    let source = match a.options.get("collection") {
        Some(Value::String(n)) => lookup::by_name(&colls, "collection", n)?,
        _ => {
            let known: Vec<String> = colls
                .each()?
                .iter()
                .filter_map(|c| c.string("name").ok())
                .collect();
            return Err(invalid(format!(
                "a collection instance needs options.collection, the collection to show. Collections: {}",
                if known.is_empty() {
                    "none".into()
                } else {
                    known.join(", ")
                }
            )));
        }
    };
    if let Some(dest) = &a.collection {
        let dest = colls.call_method1("get", (dest.as_str(),))?;
        if !dest.is_none() && contains_collection(&source, &dest) {
            return Err(invalid(format!(
                "an instance of '{}' cannot live inside it: pick a collection outside '{}'",
                source.string("name")?,
                source.string("name")?
            )));
        }
    }
    object_mode(py)?;
    let refs = refs(py, a)?;
    let name = a
        .name
        .clone()
        .unwrap_or_else(|| source.string("name").unwrap_or_default());
    let o = bpy
        .path("data.objects")?
        .call_method1("new", (name.as_str(), py.None()))?;
    o.setattr("instance_type", "COLLECTION")?;
    o.setattr("instance_collection", &source)?;
    for (k, v) in a.options.iter().filter(|(k, _)| *k != "collection") {
        assign(py, &o, k, v)?;
    }
    link_new(py, &o, a, Some(&source))?;
    let detail = format!(", instancing collection '{}'", source.string("name")?);
    finish(py, &o, a, refs, &detail)
}

/// A curve object built from one spline (options.points) or several
/// (options.splines), optionally swept along a profile, or the splines of an
/// existing curve rebuilt in place (options.replace).
fn create_curve(py: Python<'_>, a: &ObjectArgs) -> OpResult {
    let mut opts = a.options.clone();
    let spec = curve_spec::parse(&mut opts).map_err(invalid)?;
    let bpy = bpy(py)?;
    let objects = bpy.path("data.objects")?;
    let name = a.name.clone().unwrap_or_else(|| "Curve".into());
    let existing = if spec.replace {
        if a.name.is_none() {
            return Err(invalid(
                "options.replace needs name: the curve object whose splines to rebuild",
            ));
        }
        let o = objects.call_method1("get", (name.as_str(),))?;
        if !o.is_none() && o.string("type")? != "CURVE" {
            return Err(invalid(format!(
                "'{name}' is a {}, not a curve; options.replace only rebuilds curve objects",
                o.string("type")?
            )));
        }
        (!o.is_none()).then_some(o)
    } else {
        None
    };
    let profile = match &spec.profile {
        Some(curve_spec::Profile::Object(p)) => {
            let found = objects.call_method1("get", (p.as_str(),))?;
            let is_curve = !found.is_none() && found.string("type")? == "CURVE";
            let is_self = existing.as_ref().is_some_and(|e| e.is(&found));
            if !is_curve || is_self {
                let curves: Vec<String> = bpy
                    .path("context.scene.objects")?
                    .each()?
                    .iter()
                    .filter(|o| o.string("type").is_ok_and(|t| t == "CURVE"))
                    .filter_map(|o| o.string("name").ok())
                    .filter(|n| *n != name || existing.is_none())
                    .collect();
                return Err(invalid(format!(
                    "options.profile '{p}' must be another curve object (its shape is swept along the splines). Curves: {}",
                    if curves.is_empty() {
                        "none".into()
                    } else {
                        curves.join(", ")
                    }
                )));
            }
            Some(found)
        }
        _ => None,
    };
    object_mode(py)?;
    let refs = refs(py, a)?;
    let (o, curve) = match &existing {
        Some(o) => {
            let curve = o.g("data")?;
            curve.g("splines")?.call_method0("clear")?;
            (o.clone(), curve)
        }
        None => {
            let curve = bpy
                .path("data.curves")?
                .call_method1("new", (name.as_str(), "CURVE"))?;
            curve.setattr("dimensions", "3D")?;
            (
                bpy.path("data.objects")?
                    .call_method1("new", (name.as_str(), &curve))?,
                curve,
            )
        }
    };
    // bevel_depth, resolution_u and any other curve setting; set before the
    // splines exist so that they inherit the resolution.
    for (k, v) in &opts {
        assign(py, &curve, k, v)?;
    }
    match (&spec.profile, &profile) {
        (_, Some(p)) => {
            curve.setattr("bevel_mode", "OBJECT")?;
            curve.setattr("bevel_object", p)?;
        }
        (Some(curve_spec::Profile::Depth(d)), None) => {
            curve.setattr("bevel_mode", "ROUND")?;
            curve.setattr("bevel_object", py.None())?;
            curve.setattr("bevel_depth", *d)?;
        }
        _ => {}
    }
    for s in &spec.splines {
        build_spline(&curve, s)?;
    }
    if existing.is_some() {
        if a.location.is_some() || a.rotation.is_some() || a.scale.is_some() {
            place(&o, a, false)?;
        }
    } else {
        link_new(py, &o, a, None)?;
    }
    let users = curve.i("users")?;
    let mut reply = finish(py, &o, a, refs, "")?;
    update(py);
    let world_scale: Vec<f64> = o.g("matrix_world")?.call_method0("to_scale")?.extract()?;
    let uniform = world_scale
        .iter()
        .all(|s| (s.abs() - world_scale[0].abs()).abs() < 1e-6);
    let k = if uniform { world_scale[0].abs() } else { 1.0 };
    let mut lengths = Vec::new();
    let mut parts = Vec::new();
    let mut approximate = false;
    for (i, (sp, s)) in curve
        .g("splines")?
        .each()?
        .iter()
        .zip(&spec.splines)
        .enumerate()
    {
        let (local, approx) = spline_length(sp)?;
        approximate |= approx;
        let length = local * k;
        lengths.push(json!({
            "index": i,
            "type": s.kind,
            "points": s.points.len(),
            "closed": s.closed,
            "length": (length * 1e6).round() / 1e6,
        }));
        parts.push(format!(
            "#{i}: {} {} point(s){}, {} m",
            s.points.len(),
            s.kind,
            if s.closed { ", closed" } else { "" },
            num(length)
        ));
    }
    let total: f64 = lengths.iter().filter_map(|l| l["length"].as_f64()).sum();
    let mut text = if existing.is_some() {
        format!(
            "Rebuilt the splines of curve '{}' (transform, materials and modifiers kept)",
            o.string("name")?
        )
    } else {
        reply.text.trim_end_matches('.').to_string()
    };
    text.push_str(&format!(
        ". {} spline(s), {} m in all: {}",
        spec.splines.len(),
        num(total),
        parts.join("; ")
    ));
    match &spec.profile {
        Some(curve_spec::Profile::Object(p)) => {
            text.push_str(&format!(". Profile: '{p}' swept along them"))
        }
        Some(curve_spec::Profile::Depth(d)) => {
            text.push_str(&format!(". Round profile {} m deep", num(*d)))
        }
        None => {}
    }
    if !uniform {
        text.push_str(". Lengths are in local units: the object is scaled unevenly");
    }
    if approximate {
        text.push_str(". Lengths are approximate: this Blender cannot measure a spline");
    }
    if users > 1 {
        text.push_str(&format!(". {users} objects share this curve data"));
    }
    text.push('.');
    reply.text = text;
    reply.data = Some(json!({
        "object": o.string("name")?,
        "replaced": existing.is_some(),
        "splines": lengths,
        "total_length": (total * 1e6).round() / 1e6,
        "length_units": if uniform { "world" } else { "local" },
        "approximate": approximate,
    }));
    Ok(reply)
}

/// A spline's length in its own units, and whether it is approximate:
/// Spline.calc_length where this Blender has it (it is missing from some
/// releases), else measured from the points (a Bezier by sampling its
/// segments, anything else along its control polygon).
pub(crate) fn spline_length(sp: &Obj<'_>) -> PyResult<(f64, bool)> {
    if let Ok(l) = sp
        .call_method0("calc_length")
        .and_then(|l| l.extract::<f64>())
    {
        return Ok((l, false));
    }
    let closed = sp.b("use_cyclic_u")?;
    let vec3 = |p: &Obj<'_>, attr: &str| -> PyResult<curve_spec::P3> {
        let v: Vec<f64> = p.g(attr)?.extract()?;
        let at = |i: usize| v.get(i).copied().unwrap_or(0.0);
        Ok([at(0), at(1), at(2)])
    };
    if sp.string("type")? == "BEZIER" {
        let (mut co, mut left, mut right) = (Vec::new(), Vec::new(), Vec::new());
        for p in sp.g("bezier_points")?.each()? {
            co.push(vec3(&p, "co")?);
            left.push(vec3(&p, "handle_left")?);
            right.push(vec3(&p, "handle_right")?);
        }
        return Ok((curve_spec::bezier_length(&co, &left, &right, closed), true));
    }
    let mut co = Vec::new();
    for p in sp.g("points")?.each()? {
        co.push(vec3(&p, "co")?);
    }
    Ok((curve_spec::polyline_length(&co, closed), true))
}

/// Adds one spline to a curve datablock.
fn build_spline(curve: &Obj<'_>, s: &curve_spec::SplineSpec) -> PyResult<()> {
    let spline = curve
        .g("splines")?
        .call_method1("new", (s.kind.as_str(),))?;
    let n = s.points.len();
    let pts = if s.kind == "BEZIER" {
        spline.g("bezier_points")?
    } else {
        spline.g("points")?
    };
    pts.call_method1("add", (n - 1,))?;
    for (i, p) in pts.each()?.iter().enumerate() {
        let c = s.points[i];
        if s.kind == "BEZIER" {
            p.setattr("co", c.to_vec())?;
            for (side, handles) in [("left", &s.handles_left), ("right", &s.handles_right)] {
                match handles {
                    Some(h) => {
                        p.setattr(format!("handle_{side}_type").as_str(), "FREE")?;
                        p.setattr(format!("handle_{side}").as_str(), h[i].to_vec())?;
                    }
                    None => p.setattr(format!("handle_{side}_type").as_str(), "AUTO")?,
                }
            }
        } else {
            p.setattr("co", vec![c[0], c[1], c[2], 1.0])?;
        }
        if let Some(r) = &s.radius {
            p.setattr("radius", r[i])?;
        }
        if let Some(t) = &s.tilt {
            p.setattr("tilt", t[i].to_radians())?;
        }
    }
    if s.kind == "NURBS" {
        spline.setattr("order_u", n.min(4))?;
        spline.setattr("use_endpoint_u", !s.closed)?;
    }
    spline.setattr("use_cyclic_u", s.closed)?;
    Ok(())
}

fn create(py: Python<'_>, a: &ObjectArgs) -> OpResult {
    let kind = a
        .kind
        .as_deref()
        .map(|k| k.trim().to_lowercase().replace([' ', '-'], "_"));
    if a.collection_instance
        || matches!(kind.as_deref(), Some("instance" | "collection_instance"))
        || (kind.as_deref() == Some("empty") && a.options.contains_key("collection"))
    {
        return create_instance(py, a);
    }
    let kind =
        kind.ok_or_else(|| invalid("create needs a kind (cube, sphere, camera, sun, ...)"))?;
    if let Some(t) = a.temperature {
        check_temperature(&kind, t)?;
    }
    if kind == "curve" && (a.options.contains_key("points") || a.options.contains_key("splines")) {
        return create_curve(py, a);
    }
    let Some((_, op_path, fixed)) = KINDS.iter().find(|(k, _, _)| *k == kind) else {
        let known: Vec<&str> = KINDS.iter().map(|(k, _, _)| *k).collect();
        return Err(invalid(format!(
            "unknown kind '{kind}'. Kinds: {}, instance",
            known.join(", ")
        )));
    };
    object_mode(py)?;
    let bpy = bpy(py)?;
    // Fail on bad references before anything is created.
    let refs = refs(py, a)?;
    let op = bpy.g("ops")?.path(op_path)?;
    let op_props = op.call_method0("get_rna_type")?.g("properties")?;
    let has = |k: &str| -> PyResult<bool> { Ok(!op_props.call_method1("get", (k,))?.is_none()) };

    let mut for_op = Map::new();
    let mut for_data = Map::new();
    for (k, v) in &a.options {
        if has(k)? {
            for_op.insert(k.clone(), v.clone());
        } else {
            for_data.insert(k.clone(), v.clone());
        }
    }
    let mut base = Map::new();
    if let Some((k, v)) = fixed {
        base.insert((*k).into(), json!(v));
    }
    if let Some(l) = a.location {
        base.insert("location".into(), json!(l));
    }
    if let Some(r) = a.rotation {
        let (x, y) = if a.yaw_only {
            (0.0, 0.0)
        } else {
            (rad(r[0]), rad(r[1]))
        };
        base.insert("rotation".into(), json!([x, y, rad(r[2])]));
    }
    if let Some(s) = a.scale {
        base.insert("scale".into(), json!(s));
    }
    let objects = bpy.path("context.view_layer.objects")?;
    let before = bpy.path("data.objects")?.len()?;
    let kw = op_kwargs(py, &op, &base, &for_op)?;
    call_op(py, op_path, &kw)?;
    let o = objects.g("active")?;
    if o.is_none() || bpy.path("data.objects")?.len()? <= before {
        return Err(invalid(format!("bpy.ops.{op_path} created no object")));
    }
    if let Some(s) = a.scale
        && !has("scale")?
    {
        o.setattr("scale", s.to_vec())?;
    }
    if let Some(name) = &a.name {
        o.setattr("name", name)?;
        if let Some(d) = o.opt("data")? {
            d.setattr("name", name)?;
        }
    }
    for (k, v) in &for_data {
        let target = match o.opt("data")? {
            Some(d)
                if !d
                    .path("bl_rna.properties")?
                    .call_method1("get", (k.as_str(),))?
                    .is_none() =>
            {
                d
            }
            _ if !o
                .path("bl_rna.properties")?
                .call_method1("get", (k.as_str(),))?
                .is_none() =>
            {
                o.clone()
            }
            _ => {
                let known: Vec<String> = op_props
                    .each()?
                    .iter()
                    .filter_map(|p| p.string("identifier").ok())
                    .filter(|i| i != "rna_type")
                    .collect();
                return Err(invalid(format!(
                    "'{k}' is neither an option of bpy.ops.{op_path} ({}) nor a property of the new {}",
                    known.join(", "),
                    o.string("type")?.to_lowercase()
                )));
            }
        };
        assign(py, &target, k, v)?;
    }
    if let Some(t) = a.temperature {
        let light = o.g("data")?;
        if !light.hasattr("use_temperature")? || !light.hasattr("temperature")? {
            return Err(invalid(format!(
                "light temperature needs Blender 4.5 or newer; this is Blender {}. Set the light's color instead",
                bpy.path("app.version_string")?.extract::<String>()?
            )));
        }
        light.setattr("use_temperature", true)?;
        light.setattr("temperature", t)?;
    }
    finish(py, &o, a, refs, "")
}

const LIGHT_KINDS: &[&str] = &["light", "point", "sun", "spot", "area"];

/// Refuses a temperature on anything but a light, or outside the range
/// Blender's light temperature takes.
fn check_temperature(kind: &str, kelvin: f64) -> Result<(), OpErr> {
    if !LIGHT_KINDS.contains(&kind) {
        return Err(invalid(format!(
            "temperature is for lights; kind '{kind}' is not one ({})",
            LIGHT_KINDS.join(", ")
        )));
    }
    let (lo, hi) = bmcp_geom::KELVIN_RANGE;
    if !(lo..=hi).contains(&kelvin) {
        return Err(invalid(format!(
            "temperature must be {lo}-{hi} K, got {}",
            num(kelvin)
        )));
    }
    Ok(())
}

/// Power, colour and temperature of a light object, as text and data.
fn light_readback(o: &Obj<'_>) -> PyResult<Option<(String, Value)>> {
    if o.string("type")? != "LIGHT" {
        return Ok(None);
    }
    let l = o.g("data")?;
    let kind = l.string("type")?;
    let power = l.f("energy")?;
    // A sun's strength is irradiance; every other light is radiant power.
    let unit = if kind == "SUN" { "W/m²" } else { "W" };
    let color = floats(&l.g("color")?).unwrap_or_default();
    let uses = l.b("use_temperature").unwrap_or(false);
    let temperature = if uses {
        Some(l.f("temperature")?)
    } else {
        None
    };
    let mut text = format!(", {} {unit}", num(power));
    if let Some(t) = temperature {
        text.push_str(&format!(", {} K", num(t)));
    }
    let mut data = json!({"type": kind, "power": power, "unit": unit, "color": color,
                          "use_temperature": uses});
    if let Some(t) = temperature {
        data["temperature_k"] = json!(t);
        if let Some(c) = l.opt("temperature_color")?.and_then(|c| floats(&c)) {
            data["temperature_color"] = json!(c);
        }
    }
    Ok(Some((text, data)))
}

// ID.copy() shares its active action. Keep the original slot on the new action.
fn copy_action(block: &Obj<'_>) -> PyResult<()> {
    if let Some(anim) = block.opt("animation_data")?
        && let Some(action) = anim.opt("action")?
        && action.i("users")? > 1
    {
        let slot = anim.i("action_slot_handle").ok();
        anim.setattr("action", action.call_method0("copy")?)?;
        if let Some(handle) = slot {
            anim.setattr("action_slot_handle", handle)?;
        }
    }
    Ok(())
}

fn duplicate(py: Python<'_>, a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    let scene_coll = bpy(py)?.path("context.scene.collection")?;
    let target = match &a.collection {
        Some(c) => Some(ensure_collection(py, c)?),
        None => None,
    };
    let linked = a.linked.unwrap_or(false);
    let holders = target
        .is_none()
        .then(|| UsersCollection::new(py))
        .transpose()?;
    let mut made = Vec::new();
    for o in objs {
        // Edit mode keeps its changes to itself until they are written back.
        let _ = o.call_method0("update_from_editmode");
        let copy = o.call_method0("copy")?;
        if !linked {
            copy_action(&copy)?;
            if let Some(d) = o.opt("data")? {
                let data = d.call_method0("copy")?;
                copy.setattr("data", &data)?;
                copy_action(&data)?;
                if data.hasattr("shape_keys")?
                    && let Some(keys) = data.opt("shape_keys")?
                {
                    copy_action(&keys)?;
                }
            }
        }
        match &target {
            Some(c) => c.g("objects")?.call_method1("link", (&copy,))?,
            None => {
                let colls = holders.as_ref().map(|h| h.of(o)).transpose()?;
                let colls = colls.unwrap_or_default();
                if colls.is_empty() {
                    scene_coll.g("objects")?.call_method1("link", (&copy,))?;
                }
                for h in colls {
                    h.coll.g("objects")?.call_method1("link", (&copy,))?;
                }
                copy.clone()
            }
        };
        if let Some(name) = &a.name {
            copy.setattr("name", name)?;
        }
        place(&copy, a, a.relative)?;
        made.push(copy);
    }
    update(py);
    let lines: Vec<String> = made.iter().map(describe).collect::<PyResult<_>>()?;
    Ok(Reply::text(format!(
        "Duplicated {} object(s){}:\n{}",
        made.len(),
        if linked { " sharing their data" } else { "" },
        lines.join("\n")
    )))
}

fn origin(py: Python<'_>, a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    let how = a.origin.clone().unwrap_or_else(|| json!("geometry"));
    object_mode(py)?;
    update(py);
    let cursor = bpy(py)?.path("context.scene.cursor")?;
    let saved = cursor.g("location")?.call_method0("copy")?;
    let mut lines = Vec::new();
    let run = |lines: &mut Vec<String>| -> Result<(), OpErr> {
        for o in objs {
            let mut op_type = "ORIGIN_CURSOR";
            let point: Option<[f64; 3]> = match &how {
                Value::Array(v) if v.len() == 3 => {
                    let f: Vec<f64> = v.iter().filter_map(|x| x.as_f64()).collect();
                    if f.len() != 3 {
                        return Err(invalid("origin: expected three numbers"));
                    }
                    Some([f[0], f[1], f[2]])
                }
                Value::String(s) => match s.to_lowercase().as_str() {
                    "cursor" => None,
                    "center_of_mass" | "mass" => {
                        op_type = "ORIGIN_CENTER_OF_MASS";
                        None
                    }
                    which @ ("geometry" | "center" | "bottom") => {
                        let b = bounds(py, std::slice::from_ref(o))?.ok_or_else(|| {
                            invalid(format!(
                                "'{}' has no bounds",
                                o.string("name").unwrap_or_default()
                            ))
                        })?;
                        let c = b.center();
                        Some(if which == "bottom" {
                            [c[0], c[1], b.min[2]]
                        } else {
                            c
                        })
                    }
                    other => {
                        return Err(invalid(format!(
                            "unknown origin '{other}' (geometry, bottom, center_of_mass, cursor or [x, y, z])"
                        )));
                    }
                },
                _ => return Err(invalid("origin: a name or [x, y, z]")),
            };
            if let Some(p) = point {
                cursor.setattr("location", p.to_vec())?;
            }
            let sel = select_only(py, std::slice::from_ref(o))?;
            let res = call_op(py, "object.origin_set", &kwargs!(py, "type" => op_type));
            sel.restore();
            res?;
            update(py);
            lines.push(format!(
                "{}: origin at {}",
                o.string("name")?,
                v3(&crate::ops::util::translation(o)?)
            ));
        }
        Ok(())
    };
    let result = run(&mut lines);
    let _ = cursor.setattr("location", saved);
    result?;
    Ok(Reply::text(lines.join("\n")))
}

/// What to do when an action would edit data other objects also use.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Shared {
    Edit,
    Copy,
    Reject,
}

fn shared_policy(a: &ObjectArgs) -> Result<Shared, OpErr> {
    let given = a.shared_policy.as_deref().filter(|p| !p.trim().is_empty());
    let Some(p) = given else {
        // Weights for one garment should not move the others by surprise.
        return Ok(match a.action {
            ObjectAction::TransferWeights => Shared::Reject,
            _ => Shared::Edit,
        });
    };
    match p.trim().to_lowercase().replace([' ', '-'], "_").as_str() {
        "edit_shared" => Ok(Shared::Edit),
        "make_single_user" => Ok(Shared::Copy),
        "reject" => Ok(Shared::Reject),
        other => Err(invalid(format!(
            "unknown shared_policy '{other}' (edit_shared, make_single_user or reject)"
        ))),
    }
}

/// Applies the shared-data policy to objects whose data an action is about
/// to edit. Returns a note per object that received its own copy.
pub(super) fn guard_shared(
    py: Python<'_>,
    objs: &[Obj<'_>],
    policy: Shared,
    action: &str,
) -> Result<Vec<String>, OpErr> {
    if policy == Shared::Edit {
        return Ok(Vec::new());
    }
    let mut notes = Vec::new();
    let mut originals = Vec::new();
    for o in objs {
        let Some(d) = o.opt("data")? else { continue };
        let users = real_users(&d)?;
        if users <= 1 {
            continue;
        }
        let oname = o.string("name")?;
        let kind = d.path("bl_rna.name")?.extract::<String>()?.to_lowercase();
        if policy == Shared::Reject {
            let mut others = Vec::new();
            for other in bpy(py)?.path("data.objects")?.each()? {
                if other.string("name")? != oname
                    && other
                        .opt("data")?
                        .is_some_and(|od| od.eq(&d).unwrap_or(false))
                {
                    others.push(other.string("name")?);
                }
            }
            let shown = if others.len() > 8 {
                format!("{}, ...", others[..8].join(", "))
            } else {
                others.join(", ")
            };
            return Err(invalid(format!(
                "{action}: '{oname}' shares {kind} '{}' with other objects ({users} users{}). shared_policy=reject leaves shared data alone: use make_single_user to give '{oname}' its own copy first, or edit_shared to change it for every user",
                d.string("name")?,
                if shown.is_empty() {
                    String::new()
                } else {
                    format!(": {shown}")
                }
            )));
        }
        let copy = d.call_method0("copy")?;
        o.setattr("data", &copy)?;
        notes.push(format!(
            "{oname} now has its own {kind} '{}' (was shared by {users})",
            copy.string("name")?
        ));
        originals.push(d);
    }
    remove_orphans(py, originals);
    Ok(notes)
}

/// Prefixes the notes of guard_shared to a reply.
pub(super) fn with_notes(notes: Vec<String>, reply: OpResult) -> OpResult {
    let mut reply = reply?;
    if !notes.is_empty() {
        reply.text = format!("{}\n{}", notes.join("\n"), reply.text);
    }
    Ok(reply)
}

fn custom_props(a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    if a.props.is_empty() && a.unset.is_empty() {
        return Err(invalid(
            "custom_props needs props to set (e.g. {\"price\": 120}) or unset to remove",
        ));
    }
    let py = objs[0].py();
    let mut lines = Vec::new();
    for o in objs {
        let oname = o.string("name")?;
        let mut parts = Vec::new();
        for (k, v) in &a.props {
            if k.is_empty() {
                return Err(invalid("custom property names cannot be empty"));
            }
            o.set_item(k, json_to_py(py, v)?).map_err(|e| {
                invalid(format!(
                    "cannot set custom property '{k}' of '{oname}' to {v}: {}",
                    crate::error::describe(py, &e)
                ))
            })?;
            parts.push(format!("{k} = {}", py_to_json(&o.get_item(k)?)));
        }
        let mut missing = Vec::new();
        for k in &a.unset {
            if o.call_method1("get", (k.as_str(),))?.is_none() {
                missing.push(k.clone());
            } else {
                o.del_item(k)?;
                parts.push(format!("removed {k}"));
            }
        }
        if !missing.is_empty() {
            parts.push(format!("not set: {}", missing.join(", ")));
        }
        lines.push(format!("{oname}: {}", parts.join(", ")));
    }
    Ok(Reply::text(lines.join("\n")))
}

/// What moves with an object, for its bounds: it and its visible descendants
/// that have geometry, or the object alone when none has.
fn family<'py>(o: &Obj<'py>) -> PyResult<Vec<Obj<'py>>> {
    let mut out = Vec::new();
    let children = o.g("children_recursive")?.each()?;
    for member in std::iter::once(o.clone()).chain(children) {
        let solid = matches!(
            member.string("type")?.as_str(),
            "MESH"
                | "CURVE"
                | "SURFACE"
                | "META"
                | "FONT"
                | "CURVES"
                | "VOLUME"
                | "POINTCLOUD"
                | "GREASEPENCIL"
        );
        if solid && member.call_method0("visible_get")?.is_truthy()? {
            out.push(member);
        }
    }
    if out.is_empty() {
        out.push(o.clone());
    }
    Ok(out)
}

fn drop_down(py: Python<'_>, objs: &[Obj<'_>]) -> OpResult {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let matrix_type = py.import("mathutils")?.getattr("Matrix")?;
    let mut lines = Vec::new();
    // Lowest first, so that what is above lands where that one ends up.
    update(py);
    let mut order = Vec::new();
    for o in objs {
        let z = bounds(py, &family(o)?)?.map_or(f64::MAX, |b| b.min[2]);
        order.push((z, o));
    }
    order.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (_, o) in order {
        update(py);
        let name = o.string("name")?;
        // The ray starts under the whole family, so it cannot hit a child.
        let Some(b) = bounds(py, &family(o)?)? else {
            lines.push(format!("{name}: no bounds, left alone"));
            continue;
        };
        let depsgraph = bpy
            .path("context")?
            .call_method0("evaluated_depsgraph_get")?;
        let (c, z) = (b.center(), b.min[2] - 1e-4);
        let (hx, hy) = ((b.max[0] - b.min[0]) * 0.4, (b.max[1] - b.min[1]) * 0.4);
        let mut best: Option<(f64, String)> = None;
        for (dx, dy) in [(0.0, 0.0), (hx, hy), (-hx, hy), (hx, -hy), (-hx, -hy)] {
            let hit = scene.call_method1(
                "ray_cast",
                (
                    &depsgraph,
                    vec![c[0] + dx, c[1] + dy, z],
                    vec![0.0, 0.0, -1.0],
                ),
            )?;
            if !hit.get_item(0)?.is_truthy()? {
                continue;
            }
            let at: Vec<f64> = hit.get_item(1)?.extract()?;
            let on = hit.get_item(4)?.string("name").unwrap_or_default();
            let d = z - at[2];
            if best.as_ref().is_none_or(|(bd, _)| d < *bd) {
                best = Some((d, on));
            }
        }
        let (dist, onto) = match best {
            Some((d, on)) => (d + 1e-4, format!("onto {on}")),
            None if b.min[2] > 1e-6 => (b.min[2], "onto Z=0 (nothing below)".into()),
            None => {
                lines.push(format!(
                    "{name}: nothing below and already at or under Z=0, left alone"
                ));
                continue;
            }
        };
        let mut m = matrix(o)?;
        m[2][3] -= dist;
        o.setattr("matrix_world", matrix_type.call1((m,))?)?;
        lines.push(format!("{name}: lowered {} {onto}", num(dist)));
    }
    update(py);
    Ok(Reply::text(lines.join("\n")))
}

fn apply(m: &[Vec<f64>], p: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|r| m[r][0] * p[0] + m[r][1] * p[1] + m[r][2] * p[2] + m[r][3])
}

/// Moves an object vertically in world space.
fn lift(py: Python<'_>, o: &Obj<'_>, dz: f64) -> PyResult<()> {
    let mut m = matrix(o)?;
    m[2][3] += dz;
    let matrix_type = py.import("mathutils")?.getattr("Matrix")?;
    o.setattr("matrix_world", matrix_type.call1((m,))?)
}

/// Turns an object about its origin so its local +Z follows normal.
fn align_to(py: Python<'_>, o: &Obj<'_>, normal: [f64; 3]) -> Result<(), OpErr> {
    let up = if normal[2] < 0.0 {
        normal.map(|c| -c)
    } else {
        normal
    };
    let n = unit(up, "the surface normal")?;
    let mu = py.import("mathutils")?;
    let vector = mu.getattr("Vector")?;
    let locals = pyo3::types::PyDict::new(py);
    locals.set_item("Matrix", mu.getattr("Matrix")?)?;
    locals.set_item("Vector", &vector)?;
    locals.set_item("M", o.g("matrix_world")?)?;
    locals.set_item("n", vector.call1((n.to_vec(),))?)?;
    let m = py.eval(
        c"Matrix.Translation(M.translation) @ (M.to_3x3() @ Vector((0, 0, 1))).rotation_difference(n).to_matrix().to_4x4() @ Matrix.Translation(-M.translation) @ M",
        Some(&locals),
        None,
    )?;
    o.setattr("matrix_world", m)?;
    update(py);
    Ok(())
}

/// Every vertex follows the surface straight down, keeping its height above
/// the object's lowest vertex. Returns (moved, without surface below).
fn project_vertices(
    o: &Obj<'_>,
    surf: &Surfaces<'_>,
    offset: f64,
) -> Result<(usize, usize), OpErr> {
    let name = o.string("name")?;
    if o.string("type")? != "MESH" {
        return Err(invalid(format!(
            "'{name}' is a {}: vertex_project needs a mesh (object action=convert turns it into one)",
            o.string("type")?.to_lowercase()
        )));
    }
    let mut data = o.g("data")?;
    if data.opt("shape_keys")?.is_some() {
        return Err(invalid(format!(
            "'{name}' has shape keys: vertex_project would only move the basis; use a rigid mode"
        )));
    }
    if real_users(&data)? > 1 {
        data = data.call_method0("copy")?;
        o.setattr("data", &data)?;
    }
    let verts = data.g("vertices")?;
    let n = verts.len()?;
    let co = foreach_get_f32(&verts, "co", n * 3)?;
    let m = matrix(o)?;
    let inv: Vec<Vec<f64>> = o
        .g("matrix_world")?
        .call_method0("inverted")
        .map_err(|_| invalid(format!("'{name}' has a zero scale and cannot be projected")))?
        .extract()?;
    let world: Vec<[f64; 3]> = co
        .as_chunks::<3>()
        .0
        .iter()
        .map(|c| apply(&m, c.map(f64::from)))
        .collect();
    let bottom = world.iter().map(|p| p[2]).fold(f64::MAX, f64::min);
    let mut out = co.clone();
    let (mut moved, mut missing) = (0, 0);
    for (i, p) in world.iter().enumerate() {
        let Some(h) = surf.below(p[0], p[1])? else {
            missing += 1;
            continue;
        };
        let local = apply(&inv, [p[0], p[1], h.point[2] + offset + (p[2] - bottom)]);
        for k in 0..3 {
            out[i * 3 + k] = local[k] as f32;
        }
        moved += 1;
    }
    foreach_set_f32(&verts, "co", &out)?;
    data.call_method0("update")?;
    Ok((moved, missing))
}

fn drape(py: Python<'_>, a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    if a.surface.is_empty() {
        return Err(invalid(
            "drape needs surface: the objects to rest on, such as [\"Ground\"]",
        ));
    }
    let mode = a
        .mode
        .as_deref()
        .unwrap_or("rigid_origin")
        .trim()
        .to_lowercase();
    if !matches!(
        mode.as_str(),
        "rigid_origin" | "rigid_contact" | "vertex_project"
    ) {
        return Err(invalid(format!(
            "unknown mode '{mode}' (rigid_origin, rigid_contact, vertex_project)"
        )));
    }
    let offset = a.offset.unwrap_or(0.0);
    object_mode(py)?;
    update(py);
    let moving: Vec<String> = objs
        .iter()
        .map(|o| o.string("name"))
        .collect::<PyResult<_>>()?;
    let mut surface_objs = Vec::new();
    for s in lookup::objects(py, &a.surface)? {
        if !moving.contains(&s.string("name")?) {
            surface_objs.push(s);
        }
    }
    if surface_objs.is_empty() {
        return Err(invalid(
            "surface names only the objects being draped: give something else to rest on",
        ));
    }
    let dg = depsgraph(py)?;
    let surf = Surfaces::build(py, &surface_objs, &dg)?;
    if surf.trees.is_empty() {
        return Err(invalid(format!(
            "none of the surface objects ({}) has faces to rest on",
            surf.skipped.join(", ")
        )));
    }
    let mut lines = Vec::new();
    let mut items = Vec::new();
    for o in objs {
        let name = o.string("name")?;
        let mut item = json!({"name": name, "moved": false});
        if mode == "vertex_project" {
            let (moved, missing) = project_vertices(o, &surf, offset)?;
            let mut line = format!("{name}: {moved} vertices projected onto the surface");
            if missing > 0 {
                line.push_str(&format!(", {missing} with nothing below left in place"));
            }
            lines.push(line);
            item["moved"] = json!(moved > 0);
            item["vertices"] = json!(moved);
            item["unprojected"] = json!(missing);
            items.push(item);
            continue;
        }
        let (anchor, center) = match bounds(py, std::slice::from_ref(o))? {
            Some(b) => (crate::ops::util::translation(o)?, b.center()),
            None => {
                let t = crate::ops::util::translation(o)?;
                (t, t)
            }
        };
        let probe = if mode == "rigid_origin" {
            anchor
        } else {
            center
        };
        let under = surf.below(probe[0], probe[1])?;
        if let Some(h) = under.as_ref().filter(|_| a.align_normal) {
            align_to(py, o, h.normal)?;
        }
        let landed = if mode == "rigid_origin" {
            under.map(|h| (h.point[2] + offset - anchor[2], h.object))
        } else {
            let pts = world_points(py, o, &depsgraph(py)?, None)?;
            clearance(&surf, &pts)?
                .0
                .map(|(gap, on)| (offset - gap, on))
        };
        let Some((dz, onto)) = landed else {
            lines.push(format!("{name}: nothing of the surface below, left alone"));
            items.push(item);
            continue;
        };
        lift(py, o, dz)?;
        update(py);
        let mut line = format!(
            "{name}: {} {} onto {}",
            if dz >= 0.0 { "raised" } else { "lowered" },
            num(dz.abs()),
            onto
        );
        if a.align_normal {
            line.push_str(&format!(
                ", tilted {} deg to the surface",
                num(tilt_deg(o)?)
            ));
        }
        lines.push(line);
        item["moved"] = json!(true);
        item["dz"] = r6(dz);
        item["surface"] = json!(onto);
        item["location"] = j3(&crate::ops::util::translation(o)?);
        item["tilt_deg"] = r6(tilt_deg(o)?);
        items.push(item);
    }
    update(py);
    Ok(Reply {
        text: format!("Draped ({mode}):\n{}", lines.join("\n")),
        data: Some(json!({"mode": mode, "offset": r6(offset), "items": items})),
        ..Default::default()
    })
}

pub fn run(py: Python<'_>, a: &ObjectArgs) -> OpResult {
    // Before anything runs: an action without a dry run must not run when one
    // was asked for.
    if a.dry_run && !a.action.has_dry_run() {
        return Err(invalid(format!(
            "dry_run is only for delete, swap_prototype and transfer_weights; {:?} has no dry run (use batch dry_run to check arguments)",
            a.action
        )));
    }
    if a.action == ObjectAction::Create {
        return create(py, a);
    }
    if a.action == ObjectAction::Select && a.objects.is_empty() {
        select_only(py, &[])?;
        return Ok(Reply::text("Selection cleared."));
    }
    let policy = shared_policy(a)?;
    let objs = if a.action == ObjectAction::Collection
        && a.objects.is_empty()
        && a.options
            .get("mode")
            .and_then(|v| v.as_str())
            .is_some_and(|m| {
                ["exclude", "create", "rename", "reparent", "flags"]
                    .iter()
                    .any(|x| m.eq_ignore_ascii_case(x))
            }) {
        Vec::new()
    } else {
        lookup::objects(py, &a.objects)?
    };
    match a.action {
        ObjectAction::Create => unreachable!(),
        ObjectAction::Transform => {
            if a.location.is_none() && a.rotation.is_none() && a.scale.is_none() && !a.yaw_only {
                return Err(invalid(
                    "transform needs location, rotation or scale (or yaw_only=true to stand objects upright)",
                ));
            }
            for o in &objs {
                place(o, a, a.relative)?;
            }
            update(py);
            let lines: Vec<String> = objs.iter().map(describe).collect::<PyResult<_>>()?;
            Ok(Reply::text(lines.join("\n")))
        }
        ObjectAction::Duplicate => duplicate(py, a, &objs),
        ObjectAction::Delete => crate::ops::object_admin::delete(py, a, &objs),
        ObjectAction::Parent => {
            update(py);
            let Some(wanted) = a.parent.as_deref() else {
                return Err(invalid(
                    "parent needs parent: an object name, or \"\" (or \"none\") to clear the parent",
                ));
            };
            let parent = if wanted.is_empty() || wanted == "none" {
                None
            } else {
                Some(lookup::object(py, wanted)?)
            };
            for o in &objs {
                set_parent(o, parent.as_ref())?;
            }
            Ok(Reply::text(match &parent {
                Some(p) => format!(
                    "Parented {} to {}, positions kept.",
                    names(&objs),
                    p.string("name")?
                ),
                None => format!("Cleared the parent of {}, positions kept.", names(&objs)),
            }))
        }
        ObjectAction::Join => {
            if objs.len() < 2 {
                return Err(invalid(
                    "join needs at least two objects; the first one receives the others",
                ));
            }
            object_mode(py)?;
            // Only the first object's data is edited; the others are consumed.
            let notes = guard_shared(py, &objs[..1], policy, "join")?;
            let sel = select_only(py, &objs)?;
            let res = call_op(py, "object.join", &kwargs!(py));
            sel.restore();
            res?;
            with_notes(
                notes,
                Ok(Reply::text(format!(
                    "Joined {} objects into {}.",
                    objs.len(),
                    objs[0].string("name")?
                ))),
            )
        }
        ObjectAction::Apply => {
            object_mode(py)?;
            let notes = guard_shared(py, &objs, policy, "apply")?;
            let op = bpy(py)?.path("ops.object.transform_apply")?;
            let base = json!({"location": false, "rotation": true, "scale": true});
            let kw = op_kwargs(py, &op, base.as_object().unwrap(), &a.options)?;
            let sel = select_only(py, &objs)?;
            let res = call_op(py, "object.transform_apply", &kw);
            sel.restore();
            res?;
            with_notes(
                notes,
                Ok(Reply::text(format!(
                    "Applied transforms on {}.",
                    names(&objs)
                ))),
            )
        }
        ObjectAction::Origin => {
            let notes = guard_shared(py, &objs, policy, "origin")?;
            with_notes(notes, origin(py, a, &objs))
        }
        ObjectAction::Collection => {
            let name = a
                .collection
                .as_deref()
                .ok_or_else(|| invalid("collection: give the collection name"))?;
            let mode = a
                .options
                .get("mode")
                .and_then(|v| v.as_str())
                .or(a.mode.as_deref())
                .unwrap_or("move")
                .to_lowercase();
            if matches!(mode.as_str(), "create" | "rename" | "reparent" | "flags") {
                return crate::ops::object_admin::collection(py, a, &mode, &objs);
            }
            let flags = crate::ops::object_admin::collection_flags(a)?;
            if !["move", "link", "unlink", "exclude"].contains(&mode.as_str()) {
                return Err(invalid(format!(
                    "unknown collection mode '{mode}' (move, link, unlink, exclude, create, rename, reparent, flags)"
                )));
            }
            if matches!(mode.as_str(), "unlink" | "exclude") {
                let found = bpy(py)?
                    .path("data.collections")?
                    .call_method1("get", (name,))?;
                if found.is_none() {
                    return Err(invalid(format!("no collection named '{name}'")));
                }
            }
            let coll = ensure_collection(py, name)?;
            let cname = coll.string("name")?;
            let reply = match mode.as_str() {
                "move" => {
                    let holders = UsersCollection::new(py)?;
                    for o in &objs {
                        holders.move_to(o, &coll)?;
                    }
                    Ok(Reply::text(format!(
                        "Moved {} object(s) into collection {cname}.",
                        objs.len()
                    )))
                }
                "link" => {
                    let c_objs = coll.g("objects")?;
                    let mut linked = 0usize;
                    for o in &objs {
                        if !c_objs.contains(o.string("name")?)? {
                            c_objs.call_method1("link", (o,))?;
                            linked += 1;
                        }
                    }
                    Ok(Reply::text(format!(
                        "Linked {linked} object(s) into collection {cname}."
                    )))
                }
                "unlink" => {
                    let c_objs = coll.g("objects")?;
                    let mut unlinked = 0usize;
                    for o in &objs {
                        if c_objs.contains(o.string("name")?)? {
                            c_objs.call_method1("unlink", (o,))?;
                            unlinked += 1;
                        }
                    }
                    Ok(Reply::text(format!(
                        "Unlinked {unlinked} object(s) from collection {cname}."
                    )))
                }
                "exclude" => {
                    let exclude = a
                        .options
                        .get("exclude")
                        .and_then(|v| v.as_bool())
                        .ok_or_else(|| {
                            invalid("collection mode='exclude' needs options.exclude (true/false)")
                        })?;
                    let locals = pyo3::types::PyDict::new(py);
                    locals.set_item("vl", bpy(py)?.path("context.view_layer.layer_collection")?)?;
                    locals.set_item("target", &cname)?;
                    locals.set_item("val", exclude)?;
                    let found: bool = py
                        .eval(
                            c"(lambda find: (lambda lc: (setattr(lc, 'exclude', val), True)[1] if lc else False)(find(vl)))((lambda f: (lambda n: n if n.collection.name == target else next((r for c in n.children if (r := f(f)(c))), None)))(lambda f: (lambda n: n if n.collection.name == target else next((r for c in n.children if (r := f(f)(c))), None))))",
                            Some(&locals),
                            None,
                        )?
                        .extract()?;
                    if !found {
                        return Err(invalid(format!(
                            "collection '{cname}' is not in the active view layer"
                        )));
                    }
                    Ok(Reply::text(format!(
                        "{} collection {cname} in the active view layer.",
                        if exclude { "Excluded" } else { "Included" }
                    )))
                }
                other => Err(invalid(format!(
                    "unknown collection mode '{other}' (move, link, unlink, exclude, create, rename, reparent, flags)"
                ))),
            };
            let mut reply = reply?;
            if !flags.is_empty() {
                let set = crate::ops::object_admin::apply_collection_flags(&coll, &flags)?;
                reply.text.push_str(&format!(" Collection {cname}: {set}."));
            }
            Ok(reply)
        }
        ObjectAction::Select => {
            select_only(py, &objs)?;
            Ok(Reply::text(format!(
                "Selected {} object(s); active: {}.",
                objs.len(),
                objs[0].string("name")?
            )))
        }
        ObjectAction::Visibility => {
            let vp = a
                .options
                .get("viewport")
                .and_then(|v| v.as_bool())
                .or(a.visible);
            let ren = a
                .options
                .get("render")
                .and_then(|v| v.as_bool())
                .or(a.visible);
            let ray_keys = [
                ("camera", "visible_camera"),
                ("shadow", "visible_shadow"),
                ("diffuse", "visible_diffuse"),
                ("glossy", "visible_glossy"),
                ("transmission", "visible_transmission"),
                ("volume_scatter", "visible_volume_scatter"),
            ];
            let ray_ops: Vec<(&str, bool)> = ray_keys
                .iter()
                .filter_map(|(k, attr)| {
                    a.options
                        .get(*k)
                        .and_then(|v| v.as_bool())
                        .map(|b| (*attr, b))
                })
                .collect();
            if vp.is_none() && ren.is_none() && ray_ops.is_empty() {
                return Err(invalid(
                    "visibility needs visible=true/false or options (viewport, render, camera, shadow, diffuse, glossy, transmission, volume_scatter)",
                ));
            }
            for o in &objs {
                if let Some(v) = vp {
                    o.setattr("hide_viewport", !v)?;
                    let _ = o.call_method1("hide_set", (!v,));
                }
                if let Some(r) = ren {
                    o.setattr("hide_render", !r)?;
                }
                for &(attr, val) in &ray_ops {
                    if o.hasattr(attr)? {
                        o.setattr(attr, val)?;
                    }
                }
            }
            let mut changed = Vec::new();
            if let Some(v) = vp {
                changed.push(format!("viewport={}", if v { "on" } else { "off" }));
            }
            if let Some(r) = ren {
                changed.push(format!("render={}", if r { "on" } else { "off" }));
            }
            for (k, attr) in ray_keys {
                if let Some((_, val)) = ray_ops.iter().find(|(a_name, _)| a_name == &attr) {
                    changed.push(format!("{k}={}", if *val { "on" } else { "off" }));
                }
            }
            Ok(Reply::text(format!(
                "Updated visibility on {} object(s): {}.",
                objs.len(),
                changed.join(", ")
            )))
        }
        ObjectAction::Rename => {
            let name = a
                .name
                .as_deref()
                .ok_or_else(|| invalid("rename needs name"))?;
            if objs.len() != 1 {
                return Err(invalid("rename takes exactly one object"));
            }
            let old = objs[0].string("name")?;
            objs[0].setattr("name", name)?;
            if let Some(d) = objs[0].opt("data")?
                && real_users(&d)? == 1
            {
                d.setattr("name", name)?;
            }
            Ok(Reply::text(format!(
                "Renamed {old} to {}.",
                objs[0].string("name")?
            )))
        }
        ObjectAction::Convert => {
            object_mode(py)?;
            let notes = guard_shared(py, &objs, policy, "convert")?;
            let op = bpy(py)?.path("ops.object.convert")?;
            let base = json!({"target": "MESH"});
            let kw = op_kwargs(py, &op, base.as_object().unwrap(), &a.options)?;
            let sel = select_only(py, &objs)?;
            let res = call_op(py, "object.convert", &kw);
            sel.restore();
            res?;
            with_notes(
                notes,
                Ok(Reply::text(format!("Converted {}.", names(&objs)))),
            )
        }
        ObjectAction::Drop => drop_down(py, &objs),
        ObjectAction::CustomProps => custom_props(a, &objs),
        ObjectAction::Drape => drape(py, a, &objs),
        ObjectAction::Scatter => crate::ops::scatter::run(py, a, &objs),
        ObjectAction::Proxy => crate::ops::object_admin::proxy(a, &objs),
        ObjectAction::SwapPrototype => crate::ops::swap::run(py, a, &objs),
        ObjectAction::Cloth => crate::ops::cloth::run(py, a, &objs),
        ObjectAction::TransferWeights => crate::ops::weight_transfer::run(py, a, &objs, policy),
    }
}
