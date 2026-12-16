//! One-call scene setup for good-looking renders: a camera that frames the
//! subject, lights sized to it, a world colour and a ground.

use crate::error::{OpErr, OpResult, invalid};
use crate::ops::look::{V3, angle_dir, bounds, cross, dot, eevee_id, norm, pick_targets};
use crate::ops::nodes;
use crate::ops::util::{assign_material, ensure_collection, remove_orphans, update};
use crate::px::{Obj, Px, bpy, num};
use crate::{kwargs, lookup};
use bmcp_proto::{MaterialArgs, NodeSpec, Reply, StageArgs};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};

const LIGHTS: &[&str] = &["Stage_Key", "Stage_Fill", "Stage_Rim", "Stage_Sun"];

fn add(a: V3, b: V3, k: f64) -> V3 {
    [a[0] + b[0] * k, a[1] + b[1] * k, a[2] + b[2] * k]
}

fn mix(parts: &[(V3, f64)]) -> V3 {
    let mut v = [0.0; 3];
    for (p, k) in parts {
        v = add(v, *p, *k);
    }
    norm(v)
}

/// World matrix of something at pos whose local -Z points at target.
pub(crate) fn look_at<'py>(py: Python<'py>, pos: V3, target: V3) -> PyResult<Obj<'py>> {
    let dir = norm([pos[0] - target[0], pos[1] - target[1], pos[2] - target[2]]);
    let hint = if dir[2].abs() > 0.99 {
        [0.0, 1.0, 0.0]
    } else {
        [0.0, 0.0, 1.0]
    };
    let right = norm(cross(hint, dir));
    let up = cross(dir, right);
    let rows = vec![
        vec![right[0], up[0], dir[0], pos[0]],
        vec![right[1], up[1], dir[1], pos[1]],
        vec![right[2], up[2], dir[2], pos[2]],
        vec![0.0, 0.0, 0.0, 1.0],
    ];
    py.import("mathutils")?.getattr("Matrix")?.call1((rows,))
}

fn remove(py: Python<'_>, names: &[&str]) -> PyResult<()> {
    let objects = bpy(py)?.path("data.objects")?;
    let mut datas = Vec::new();
    for name in names {
        let o = objects.call_method1("get", (*name,))?;
        if o.is_none() {
            continue;
        }
        if let Some(d) = o.opt("data")? {
            datas.push(d);
        }
        objects.call_method("remove", (&o,), Some(&kwargs!(py, "do_unlink" => true)))?;
    }
    remove_orphans(py, datas);
    Ok(())
}

fn place<'py>(py: Python<'py>, name: &str, data: &Obj<'py>) -> PyResult<Obj<'py>> {
    let o = bpy(py)?
        .path("data.objects")?
        .call_method1("new", (name, data))?;
    ensure_collection(py, "Stage")?
        .g("objects")?
        .call_method1("link", (&o,))?;
    Ok(o)
}

fn light<'py>(
    py: Python<'py>,
    name: &str,
    kind: &str,
    pos: V3,
    target: V3,
    energy: f64,
) -> PyResult<Obj<'py>> {
    let data = bpy(py)?
        .path("data.lights")?
        .call_method1("new", (name, kind))?;
    data.setattr("energy", energy)?;
    let o = place(py, name, &data)?;
    o.setattr("matrix_world", look_at(py, pos, target)?)?;
    Ok(data)
}

fn color3(v: &[f64], what: &str) -> Result<[f64; 3], OpErr> {
    if v.len() < 3 {
        return Err(invalid(format!("{what} needs [r, g, b]")));
    }
    Ok([v[0], v[1], v[2]])
}

fn ensure_world<'py>(py: Python<'py>) -> PyResult<Obj<'py>> {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    match scene.opt("world")? {
        Some(w) => Ok(w),
        None => {
            let w = bpy.path("data.worlds")?.call_method1("new", ("World",))?;
            scene.setattr("world", &w)?;
            Ok(w)
        }
    }
}

/// Whether the world is lit by a sky or environment texture.
fn has_sky(py: Python<'_>) -> Result<bool, OpErr> {
    let Some(world) = bpy(py)?.path("context.scene")?.opt("world")? else {
        return Ok(false);
    };
    let Some(tree) = world.opt("node_tree")? else {
        return Ok(false);
    };
    for node in tree.g("nodes")?.each()? {
        if matches!(
            node.string("bl_idname")?.as_str(),
            "ShaderNodeTexSky" | "ShaderNodeTexEnvironment"
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn set_world(
    py: Python<'_>,
    color: Option<[f64; 3]>,
    strength: Option<f64>,
) -> Result<String, OpErr> {
    let world = ensure_world(py)?;
    let (tree, label) = nodes::resolve(
        py,
        &format!("world:{}", world.string("name")?),
        true,
        "ShaderNodeTree",
    )?;
    let existing = crate::ops::material::find_node(&tree, "ShaderNodeBackground")?;
    let spec = match (color, existing) {
        (Some(c), _) => {
            // A plain colour replaces whatever lit the world before (an HDRI too).
            tree.g("nodes")?.call_method0("clear")?;
            json!({
                "nodes": [
                    {"id": "Background", "type": "ShaderNodeBackground",
                     "inputs": {"Color": [c[0], c[1], c[2], 1.0], "Strength": strength.unwrap_or(1.0)}},
                    {"id": "World Output", "type": "ShaderNodeOutputWorld"}],
                "links": [["Background", "Background", "World Output", "Surface"]]})
        }
        (None, Some(node)) => {
            json!({"nodes": [{"id": node.string("name")?, "inputs": {"Strength": strength.unwrap_or(1.0)}}]})
        }
        (None, None) => {
            return Err(invalid(
                "the world has no Background node to set the strength of; give a world colour or hdri too",
            ));
        }
    };
    let spec: NodeSpec = serde_json::from_value(spec).expect("world spec is valid");
    nodes::apply(py, &tree, &label, &spec, false)?;
    Ok(match color {
        Some(c) => format!(
            "world colour ({}, {}, {}) strength {}",
            num(c[0]),
            num(c[1]),
            num(c[2]),
            num(strength.unwrap_or(1.0))
        ),
        None => format!("world strength {}", num(strength.unwrap_or(1.0))),
    })
}

fn set_world_hdri(
    py: Python<'_>,
    path: &str,
    rotation_deg: Option<f64>,
    strength: Option<f64>,
) -> Result<String, OpErr> {
    let data = bpy(py)?.g("data")?;
    let is_existing = !data.g("images")?.call_method1("get", (path,))?.is_none();
    if !is_existing && !std::path::Path::new(path).exists() {
        return Err(invalid(format!("hdri file not found: {path}")));
    }
    let world = ensure_world(py)?;
    let (tree, label) = nodes::resolve(
        py,
        &format!("world:{}", world.string("name")?),
        true,
        "ShaderNodeTree",
    )?;
    let rot_deg = rotation_deg.unwrap_or(0.0);
    let rot_rad = rot_deg.to_radians();
    let strength = strength.unwrap_or(1.0);
    let spec: NodeSpec = serde_json::from_value(json!({
        "nodes": [
            {"id": "Coordinates", "type": "ShaderNodeTexCoord"},
            {"id": "Mapping", "type": "ShaderNodeMapping",
             "inputs": {"Rotation": [0.0, 0.0, rot_rad]}},
            {"id": "Environment", "type": "ShaderNodeTexEnvironment",
             "props": {"image": path}},
            {"id": "Background", "type": "ShaderNodeBackground",
             "inputs": {"Strength": strength}},
            {"id": "World Output", "type": "ShaderNodeOutputWorld"}
        ],
        "links": [
            ["Coordinates", "Generated", "Mapping", "Vector"],
            ["Mapping", "Vector", "Environment", "Vector"],
            ["Environment", "Color", "Background", "Color"],
            ["Background", "Background", "World Output", "Surface"]
        ]
    }))
    .expect("hdri world spec is valid");
    nodes::apply(py, &tree, &label, &spec, true)?;
    Ok(format!(
        "world HDRI '{}' (rot {} deg, strength {})",
        std::path::Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(path),
        num(rot_deg),
        num(strength)
    ))
}

fn set_world_hdri_rotation(py: Python<'_>, rotation_deg: f64) -> Result<String, OpErr> {
    let scene = bpy(py)?.path("context.scene")?;
    let world = scene
        .opt("world")?
        .ok_or_else(|| invalid("scene has no world to rotate; pass hdri=... first"))?;
    let (tree, label) = nodes::resolve(
        py,
        &format!("world:{}", world.string("name")?),
        false,
        "ShaderNodeTree",
    )?;
    let mapping =
        crate::ops::material::find_node(&tree, "ShaderNodeMapping")?.ok_or_else(|| {
            invalid("the world has no Mapping node to rotate; pass hdri=... to build an HDRI world")
        })?;
    let spec: NodeSpec = serde_json::from_value(json!({
        "nodes": [{
            "id": mapping.string("name")?,
            "inputs": {"Rotation": [0.0, 0.0, rotation_deg.to_radians()]}
        }]
    }))
    .expect("hdri rotation spec is valid");
    nodes::apply(py, &tree, &label, &spec, false)?;
    Ok(format!("world HDRI rotation {} deg", num(rotation_deg)))
}

fn sensor_ref(cam: &Obj<'_>) -> PyResult<f64> {
    if cam.string("sensor_fit").unwrap_or_default() == "VERTICAL" {
        cam.f("sensor_height")
    } else {
        cam.f("sensor_width")
    }
}

fn apply_two_point(
    py: Python<'_>,
    cam_obj: &Obj<'_>,
    cam_data: &Obj<'_>,
    pos: V3,
    target: V3,
) -> Result<f64, OpErr> {
    let dx = target[0] - pos[0];
    let dy = target[1] - pos[1];
    let dz = target[2] - pos[2];
    let d_horiz = (dx * dx + dy * dy).sqrt();
    if d_horiz < 1e-6 {
        return Err(invalid(
            "two_point cannot be used with a straight-down or straight-up camera",
        ));
    }
    cam_obj.setattr(
        "matrix_world",
        look_at(py, pos, [target[0], target[1], pos[2]])?,
    )?;
    let lens = cam_data.f("lens")?;
    let sensor = sensor_ref(cam_data)?.max(1e-6);
    let shift_y = (dz / d_horiz) * (lens / sensor);
    cam_data.setattr("shift_y", shift_y)?;
    Ok(shift_y)
}

fn enum_choices(obj: &Obj<'_>, prop: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(props) = obj.path("bl_rna.properties") else {
        return out;
    };
    let Ok(p) = props.get_item(prop) else {
        return out;
    };
    let Ok(items) = p.g("enum_items") else {
        return out;
    };
    if let Ok(iter) = items.each() {
        for item in iter {
            if let Ok(id) = item.string("identifier") {
                out.push(id);
            }
        }
    }
    out
}

fn apply_camera_tuning(
    cam_data: &Obj<'_>,
    a: &StageArgs,
    default_focus_dist: Option<f64>,
    done: &mut Vec<String>,
) -> Result<(), OpErr> {
    if let Some([near, far]) = a.clip {
        cam_data.setattr("clip_start", near)?;
        cam_data.setattr("clip_end", far)?;
        done.push(format!("clip [{}, {}]", num(near), num(far)));
    }
    if let Some([sx, sy]) = a.shift {
        cam_data.setattr("shift_x", sx)?;
        cam_data.setattr("shift_y", sy)?;
        done.push(format!("shift [{}, {}]", num(sx), num(sy)));
    }
    if a.dof_distance.is_some() || a.dof_fstop.is_some() {
        let dof = cam_data.g("dof")?;
        dof.setattr("use_dof", true)?;
        let focus = a.dof_distance.or(default_focus_dist);
        if let Some(d) = focus {
            dof.setattr("focus_distance", d)?;
        }
        if let Some(fstop) = a.dof_fstop {
            dof.setattr("aperture_fstop", fstop.max(0.1))?;
        }
        done.push(format!(
            "DOF (focus {}, f/{})",
            num(dof.f("focus_distance")?),
            num(dof.f("aperture_fstop")?)
        ));
    }
    Ok(())
}

pub fn run(py: Python<'_>, a: &StageArgs) -> OpResult {
    let has_cam_tuning = a.lens.is_some()
        || a.two_point
        || a.clip.is_some()
        || a.shift.is_some()
        || a.dof_distance.is_some()
        || a.dof_fstop.is_some();
    let has_color_mgmt = a.view_transform.is_some() || a.exposure.is_some() || a.look.is_some();
    let staging = a.camera.is_some()
        || has_cam_tuning
        || a.lighting.is_some()
        || a.world.is_some()
        || a.world_strength.is_some()
        || a.hdri.is_some()
        || a.hdri_rotation.is_some()
        || a.ground.is_some()
        || a.engine.is_some()
        || a.samples.is_some()
        || a.resolution.is_some()
        || has_color_mgmt;
    let Some(action) = &a.viewpoint_action else {
        if !staging {
            return Err(invalid(
                "nothing to do: give camera, lens, two_point, clip, shift, dof_distance, dof_fstop, lighting, world, hdri, hdri_rotation, ground, engine, samples, resolution, view_transform, exposure or look, or viewpoint_action",
            ));
        }
        return stage(py, a);
    };
    let action = action.trim().to_lowercase();
    if !staging {
        return viewpoints(py, &action, a.viewpoint.as_deref());
    }
    if action == "list" {
        return Err(invalid(
            "viewpoint_action=list only reads: call it without any staging parameter",
        ));
    }
    let staged = stage(py, a)?;
    let mut reply = viewpoints(py, &action, a.viewpoint.as_deref())?;
    reply.text = format!("{}\n{}", staged.text, reply.text);
    Ok(reply)
}

fn stage(py: Python<'_>, a: &StageArgs) -> OpResult {
    let has_cam_tuning = a.lens.is_some()
        || a.two_point
        || a.clip.is_some()
        || a.shift.is_some()
        || a.dof_distance.is_some()
        || a.dof_fstop.is_some();
    let has_color_mgmt = a.view_transform.is_some() || a.exposure.is_some() || a.look.is_some();
    if a.world.is_some() && a.hdri.is_some() {
        return Err(invalid(
            "give either world (solid colour) or hdri, not both",
        ));
    }
    if let Some([near, far]) = a.clip
        && (near <= 0.0 || far <= near)
    {
        return Err(invalid("clip requires [near, far] with 0 < near < far"));
    }
    if let Some(d) = a.dof_distance
        && d <= 0.0
    {
        return Err(invalid("dof_distance must be > 0"));
    }
    if let Some(f) = a.dof_fstop
        && f <= 0.0
    {
        return Err(invalid("dof_fstop must be > 0"));
    }

    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    let scene = bpy.path("context.scene")?;
    let render = scene.g("render")?;
    let mut done: Vec<String> = Vec::new();

    if let Some(engine) = &a.engine {
        let id = match engine.trim().to_uppercase().as_str() {
            "CYCLES" => "CYCLES",
            "EEVEE" | "BLENDER_EEVEE" | "BLENDER_EEVEE_NEXT" => eevee_id(&render),
            "WORKBENCH" | "BLENDER_WORKBENCH" => "BLENDER_WORKBENCH",
            other => {
                return Err(invalid(format!(
                    "unknown engine '{other}' (CYCLES, BLENDER_EEVEE, BLENDER_WORKBENCH)"
                )));
            }
        };
        render
            .setattr("engine", id)
            .map_err(|_| invalid(format!("{id} is not available in this Blender")))?;
        done.push(format!("engine {id}"));
    }
    if let Some([w, h]) = a.resolution {
        render.setattr("resolution_x", w.max(4))?;
        render.setattr("resolution_y", h.max(4))?;
        render.setattr("resolution_percentage", 100)?;
        done.push(format!("resolution {w}x{h}"));
    }
    if let Some(samples) = a.samples {
        if render.string("engine")? == "CYCLES" {
            scene.g("cycles")?.setattr("samples", samples.max(1))?;
        } else if let Ok(eevee) = scene.g("eevee") {
            let _ = eevee.setattr("taa_render_samples", samples.max(1));
        }
        done.push(format!("{samples} samples"));
    }
    if has_color_mgmt {
        let vs = scene.g("view_settings")?;
        if let Some(vt) = &a.view_transform {
            if vs.setattr("view_transform", vt.as_str()).is_err() {
                let choices = enum_choices(&vs, "view_transform");
                return Err(invalid(format!(
                    "unknown view_transform '{vt}' (available: {})",
                    choices.join(", ")
                )));
            }
            done.push(format!("view_transform {vt}"));
        }
        if let Some(look) = &a.look {
            if vs.setattr("look", look.as_str()).is_err() {
                let choices = enum_choices(&vs, "look");
                return Err(invalid(format!(
                    "unknown look '{look}' (available: {})",
                    choices.join(", ")
                )));
            }
            done.push(format!("look {look}"));
        }
        if let Some(exp) = a.exposure {
            vs.setattr("exposure", exp)?;
            done.push(format!("exposure {} EV", num(exp)));
        }
    }

    // The subject: named targets, or everything visible that is not stage gear.
    update(py);
    let targets: Vec<Obj<'_>> = if a.targets.is_empty() {
        pick_targets(py, &[])?
            .into_iter()
            .filter(|o| !o.string("name").is_ok_and(|n| n.starts_with("Stage_")))
            .collect()
    } else {
        lookup::objects(py, &a.targets)?
    };
    let needs_subject = a.camera.is_some() || a.lighting.is_some() || a.ground.is_some();
    let subject = bounds(py, &targets)?;
    if needs_subject && subject.is_none() {
        return Err(invalid(
            "nothing to stage: the scene has no visible objects to fit the camera and lights to",
        ));
    }

    if let Some(b) = &subject
        && needs_subject
    {
        let c = b.center();
        let s = b.size();
        let r = ((s[0] * s[0] + s[1] * s[1] + s[2] * s[2]).sqrt() / 2.0).max(1e-3);

        // Direction from the subject towards the viewer.
        let view: V3 = match &a.camera {
            Some(Value::String(name)) => angle_dir(&name.trim().to_lowercase()).ok_or_else(|| {
                invalid(format!(
                    "unknown camera angle '{name}' (iso, iso_back, front, back, left, right, top, or [x, y, z])"
                ))
            })?,
            Some(Value::Array(v)) => {
                let f: Vec<f64> = v.iter().filter_map(|x| x.as_f64()).collect();
                if f.len() != 3 || f.iter().all(|x| x.abs() < 1e-9) {
                    return Err(invalid("camera: a direction needs three numbers, not all zero"));
                }
                norm([f[0], f[1], f[2]])
            }
            Some(_) => return Err(invalid("camera: an angle name or [x, y, z]")),
            None => match scene.opt("camera")? {
                Some(cam) => {
                    let p = crate::ops::util::translation(&cam)?;
                    norm([p[0] - c[0], p[1] - c[1], p[2] - c[2]])
                }
                None => angle_dir("iso").unwrap(),
            },
        };

        if a.camera.is_some() {
            if a.two_point && (view[0] * view[0] + view[1] * view[1]).sqrt() < 1e-6 {
                return Err(invalid(
                    "two_point cannot be used with a straight-down or straight-up camera",
                ));
            }
            remove(py, &["Stage_Camera"])?;
            let cam = data.g("cameras")?.call_method1("new", ("Stage_Camera",))?;
            let lens = a.lens.unwrap_or(50.0).clamp(1.0, 5000.0);
            cam.setattr("lens", lens)?;
            let sensor = cam.f("sensor_width")?;
            let aspect = render.f("resolution_x")? / render.f("resolution_y")?.max(1.0);
            // Tangents of the half angles across and up the frame.
            let wide = sensor / (2.0 * lens);
            let (tan_x, tan_y) = if aspect >= 1.0 {
                (wide, wide / aspect)
            } else {
                (wide * aspect, wide)
            };
            // The closest distance from which every corner of the bounds is in frame.
            let hint = if view[2].abs() > 0.99 {
                [0.0, 1.0, 0.0]
            } else {
                [0.0, 0.0, 1.0]
            };
            let right = norm(cross(hint, view));
            let up = cross(view, right);
            let mut dist: f64 = 0.0;
            for corner in &b.corners {
                let rel = [corner[0] - c[0], corner[1] - c[1], corner[2] - c[2]];
                let depth = dot(rel, view);
                dist = dist
                    .max(depth + dot(rel, right).abs() / tan_x)
                    .max(depth + dot(rel, up).abs() / tan_y);
            }
            let mut dist = (dist * 1.1).max(r * 0.2 + 0.05);
            if a.two_point {
                let h_len = (view[0] * view[0] + view[1] * view[1]).sqrt();
                dist /= h_len.max(0.25);
            }
            cam.setattr("clip_start", ((dist - r) * 0.05).clamp(0.001, 0.1))?;
            cam.setattr("clip_end", ((dist + r) * 4.0).max(100.0))?;
            let o = place(py, "Stage_Camera", &cam)?;
            let pos = add(c, view, dist);
            let two_point_shift = if a.two_point {
                Some(apply_two_point(py, &o, &cam, pos, c)?)
            } else {
                o.setattr("matrix_world", look_at(py, pos, c)?)?;
                None
            };
            scene.setattr("camera", &o)?;
            if let Some(sy) = two_point_shift {
                done.push(format!(
                    "camera Stage_Camera ({} mm, 2-point shift_y={}) {} from the subject",
                    num(lens),
                    num(sy),
                    num(dist)
                ));
            } else {
                done.push(format!(
                    "camera Stage_Camera ({} mm) {} from the subject",
                    num(lens),
                    num(dist)
                ));
            }
            apply_camera_tuning(&cam, a, Some(dist), &mut done)?;
        }

        if let Some(lighting) = &a.lighting {
            remove(py, LIGHTS)?;
            let up = [0.0, 0.0, 1.0];
            let side = if view[2].abs() > 0.99 {
                [1.0, 0.0, 0.0]
            } else {
                norm(cross(up, view))
            };
            let d = (r * 3.0).max(1.0);
            let power = (d / 4.0).powi(2);
            let key_dir = mix(&[(view, 0.6), (side, 0.8), (up, 0.7)]);
            match lighting.trim().to_lowercase().as_str() {
                "studio" | "three_point" => {
                    let key = light(
                        py,
                        "Stage_Key",
                        "AREA",
                        add(c, key_dir, d),
                        c,
                        450.0 * power,
                    )?;
                    key.setattr("size", (r * 1.5).max(0.3))?;
                    let fill_dir = mix(&[(view, 0.7), (side, -0.9), (up, 0.15)]);
                    let fill = light(
                        py,
                        "Stage_Fill",
                        "AREA",
                        add(c, fill_dir, d),
                        c,
                        130.0 * power,
                    )?;
                    fill.setattr("size", (r * 3.0).max(0.6))?;
                    let rim_dir = mix(&[(view, -0.9), (side, -0.35), (up, 0.8)]);
                    let rim = light(
                        py,
                        "Stage_Rim",
                        "AREA",
                        add(c, rim_dir, d),
                        c,
                        350.0 * power,
                    )?;
                    rim.setattr("size", (r * 1.5).max(0.3))?;
                    done.push("studio lights (Stage_Key, Stage_Fill, Stage_Rim)".into());
                }
                "sun" | "outdoor" => {
                    let sun = light(py, "Stage_Sun", "SUN", add(c, key_dir, d), c, 3.5)?;
                    sun.setattr("angle", 3.0f64.to_radians())?;
                    done.push("sun light (Stage_Sun)".into());
                    if a.world.is_none() && a.hdri.is_none() && has_sky(py)? {
                        done.push("world kept: it has its own sky or HDRI".into());
                    } else if a.world.is_none() && a.hdri.is_none() {
                        done.push(set_world(
                            py,
                            Some([0.55, 0.7, 1.0]),
                            Some(a.world_strength.unwrap_or(0.6)),
                        )?);
                    }
                }
                "none" => done.push("stage lights removed".into()),
                other => {
                    return Err(invalid(format!(
                        "unknown lighting '{other}' (studio, sun, none)"
                    )));
                }
            }
        }

        if let Some(ground) = &a.ground {
            // Transparency was switched on for the catcher: it goes with it.
            let old = data.g("objects")?.call_method1("get", ("Stage_Ground",))?;
            if !old.is_none() && old.b("is_shadow_catcher")? {
                render.setattr("film_transparent", false)?;
            }
            remove(py, &["Stage_Ground"])?;
            let kind = ground.trim().to_lowercase();
            match kind.as_str() {
                "plane" | "shadow_catcher" => {
                    let half = (r * 20.0).max(10.0) / 2.0;
                    let mesh = data.g("meshes")?.call_method1("new", ("Stage_Ground",))?;
                    let verts = vec![
                        (-half, -half, 0.0),
                        (half, -half, 0.0),
                        (half, half, 0.0),
                        (-half, half, 0.0),
                    ];
                    mesh.call_method1(
                        "from_pydata",
                        (verts, Vec::<(i32, i32)>::new(), vec![(0, 1, 2, 3)]),
                    )?;
                    mesh.call_method0("update")?;
                    let o = place(py, "Stage_Ground", &mesh)?;
                    o.setattr("location", vec![c[0], c[1], b.min[2]])?;
                    if kind == "plane" {
                        crate::ops::material::run(
                            py,
                            &MaterialArgs {
                                name: Some("Stage_Ground".into()),
                                base_color: Some(vec![0.35, 0.35, 0.35]),
                                roughness: Some(0.7),
                                ..Default::default()
                            },
                        )?;
                        let m = lookup::by_name(&data.g("materials")?, "material", "Stage_Ground")?;
                        assign_material(&o, &m, None)?;
                        done.push(format!("ground plane at Z={}", num(b.min[2])));
                    } else {
                        o.setattr("is_shadow_catcher", true)?;
                        render.setattr("film_transparent", true)?;
                        done.push(format!(
                            "shadow catcher at Z={} with a transparent background (Cycles only)",
                            num(b.min[2])
                        ));
                    }
                }
                "none" => done.push("ground removed".into()),
                other => {
                    return Err(invalid(format!(
                        "unknown ground '{other}' (plane, shadow_catcher, none)"
                    )));
                }
            }
        }
    }

    // Tune the existing active camera when camera=... was not passed.
    if a.camera.is_none() && has_cam_tuning {
        let cam_obj = scene.opt("camera")?.ok_or_else(|| {
            invalid("no active scene camera to adjust; pass camera=... to create one")
        })?;
        let cam_data = cam_obj.g("data")?;
        if let Some(lens) = a.lens {
            let lens = lens.clamp(1.0, 5000.0);
            cam_data.setattr("lens", lens)?;
            done.push(format!("lens {} mm", num(lens)));
        }
        let default_focus = if a.two_point {
            let pos = crate::ops::util::translation(&cam_obj)?;
            if let Some(b) = &subject {
                let c = b.center();
                let sy = apply_two_point(py, &cam_obj, &cam_data, pos, c)?;
                done.push(format!(
                    "camera {} 2-point (shift_y={})",
                    cam_obj.string("name")?,
                    num(sy)
                ));
                Some(
                    ((pos[0] - c[0]).powi(2) + (pos[1] - c[1]).powi(2) + (pos[2] - c[2]).powi(2))
                        .sqrt(),
                )
            } else {
                // Level pitch while keeping current heading when there is no subject.
                let mw = cam_obj.g("matrix_world")?;
                let row0 = mw.get_item(0)?;
                let row1 = mw.get_item(1)?;
                let fwd = [
                    -row0.get_item(2)?.extract::<f64>()?,
                    -row1.get_item(2)?.extract::<f64>()?,
                ];
                if (fwd[0] * fwd[0] + fwd[1] * fwd[1]).sqrt() < 1e-6 {
                    return Err(invalid(
                        "two_point cannot level a straight-down or straight-up camera",
                    ));
                }
                cam_obj.setattr(
                    "matrix_world",
                    look_at(py, pos, [pos[0] + fwd[0], pos[1] + fwd[1], pos[2]])?,
                )?;
                done.push(format!(
                    "camera {} leveled to 2-point",
                    cam_obj.string("name")?
                ));
                None
            }
        } else {
            None
        };
        apply_camera_tuning(&cam_data, a, default_focus, &mut done)?;
    }

    let sun_set_world = a.world.is_none()
        && a.hdri.is_none()
        && a.lighting
            .as_deref()
            .is_some_and(|l| matches!(l.trim().to_lowercase().as_str(), "sun" | "outdoor"));
    if let Some(hdri) = &a.hdri {
        done.push(set_world_hdri(py, hdri, a.hdri_rotation, a.world_strength)?);
    } else {
        if let Some(rot) = a.hdri_rotation {
            done.push(set_world_hdri_rotation(py, rot)?);
        }
        if a.world.is_some() || (a.world_strength.is_some() && !sun_set_world) {
            let color = match &a.world {
                Some(c) => Some(color3(c, "world")?),
                None => None,
            };
            done.push(set_world(py, color, a.world_strength)?);
        }
    }

    update(py);

    // Structured receipt of the resulting camera, world, color management, and render state.
    let camera_meta = if let Some(cam_obj) = scene.opt("camera")? {
        let cam_data = cam_obj.g("data")?;
        let pos = crate::ops::util::translation(&cam_obj)?;
        let dof = cam_data.g("dof")?;
        json!({
            "name": cam_obj.string("name")?,
            "location": pos,
            "lens": cam_data.f("lens")?,
            "shift": [cam_data.f("shift_x")?, cam_data.f("shift_y")?],
            "clip": [cam_data.f("clip_start")?, cam_data.f("clip_end")?],
            "two_point": a.two_point,
            "dof": {
                "enabled": dof.b("use_dof")?,
                "focus_distance": dof.f("focus_distance")?,
                "aperture_fstop": dof.f("aperture_fstop")?,
            },
        })
    } else {
        Value::Null
    };
    let vs = scene.g("view_settings")?;
    let meta = json!({
        "camera": camera_meta,
        "world": scene.opt("world")?.map(|w| w.string("name")).transpose()?,
        "color_management": {
            "view_transform": vs.string("view_transform")?,
            "look": vs.string("look")?,
            "exposure": vs.f("exposure")?,
        },
        "render": {
            "engine": render.string("engine")?,
            "resolution": [render.i("resolution_x")?, render.i("resolution_y")?],
        },
    });

    Ok(Reply {
        text: format!("Staged: {}.", done.join("; ")),
        data: Some(meta),
        blobs: Vec::new(),
    })
}

/// Scene custom property holding the saved viewpoints as a JSON object
/// keyed by name.
const VIEWPOINTS: &str = "_bmcp_viewpoints";

pub(crate) fn read_viewpoints(scene: &Obj<'_>) -> Result<Map<String, Value>, OpErr> {
    let raw = scene.call_method1("get", (VIEWPOINTS,))?;
    if raw.is_none() {
        return Ok(Map::new());
    }
    let text: String = raw.extract().map_err(|_| {
        invalid(format!(
            "the scene property {VIEWPOINTS} is not a JSON string; remove or fix it"
        ))
    })?;
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(invalid(format!(
            "the scene property {VIEWPOINTS} is not a JSON object; remove or fix it"
        ))),
    }
}

fn write_viewpoints(scene: &Obj<'_>, map: &Map<String, Value>) -> PyResult<()> {
    if map.is_empty() {
        if scene.call_method1("get", (VIEWPOINTS,))?.is_none() {
            return Ok(());
        }
        return scene.del_item(VIEWPOINTS);
    }
    scene.set_item(
        VIEWPOINTS,
        serde_json::to_string(map).expect("viewpoints serialise"),
    )
}

fn names_of(map: &Map<String, Value>) -> String {
    if map.is_empty() {
        "none saved".into()
    } else {
        map.keys().cloned().collect::<Vec<_>>().join(", ")
    }
}

/// Everything a viewpoint restores, read from the scene camera and render
/// settings. Floats are kept at full precision so a load is exact.
fn capture(scene: &Obj<'_>) -> Result<Value, OpErr> {
    let cam = scene.opt("camera")?.ok_or_else(|| {
        invalid(
            "the scene has no camera to save; set one first (stage camera=... or set scene camera)",
        )
    })?;
    let render = scene.g("render")?;
    let view = scene.g("view_settings")?;
    let matrix: Vec<Vec<f64>> = cam.g("matrix_world")?.extract()?;
    let mut vp = json!({
        "camera": cam.string("name")?,
        "matrix_world": matrix,
        "resolution_x": render.i("resolution_x")?,
        "resolution_y": render.i("resolution_y")?,
        "resolution_percentage": render.i("resolution_percentage")?,
        "view_settings": {
            "view_transform": view.string("view_transform")?,
            "look": view.string("look")?,
            "exposure": view.f("exposure")?,
        },
    });
    if cam.string("type")? == "CAMERA" {
        let data = cam.g("data")?;
        let dof = data.g("dof")?;
        for key in ["type", "sensor_fit"] {
            vp[key] = json!(data.string(key)?);
        }
        for key in [
            "lens",
            "ortho_scale",
            "sensor_width",
            "sensor_height",
            "shift_x",
            "shift_y",
            "clip_start",
            "clip_end",
        ] {
            vp[key] = json!(data.f(key)?);
        }
        vp["dof"] = json!({
            "use_dof": dof.b("use_dof")?,
            "focus_distance": dof.f("focus_distance")?,
            "aperture_fstop": dof.f("aperture_fstop")?,
        });
    }
    Ok(vp)
}

/// Puts a captured viewpoint back. Returns what could not be restored.
pub(crate) fn restore(py: Python<'_>, scene: &Obj<'_>, vp: &Value) -> Result<Vec<String>, OpErr> {
    let mut skipped = Vec::new();
    let cam_name = vp["camera"]
        .as_str()
        .ok_or_else(|| invalid("the saved viewpoint has no camera"))?;
    let cam = lookup::object(py, cam_name).map_err(|_| {
        invalid(format!(
            "the viewpoint's camera '{cam_name}' no longer exists; save the viewpoint again"
        ))
    })?;
    scene.setattr("camera", &cam)?;
    let matrix: Vec<Vec<f64>> = serde_json::from_value(vp["matrix_world"].clone())
        .map_err(|_| invalid("the saved viewpoint has no valid matrix_world"))?;
    let matrix = py
        .import("mathutils")?
        .getattr("Matrix")?
        .call1((matrix,))?;
    cam.setattr("matrix_world", matrix)?;

    if cam.string("type")? == "CAMERA" {
        let data = cam.g("data")?;
        for key in ["type", "sensor_fit"] {
            if let Some(v) = vp[key].as_str() {
                data.setattr(key, v)?;
            }
        }
        for key in [
            "lens",
            "ortho_scale",
            "sensor_width",
            "sensor_height",
            "shift_x",
            "shift_y",
            "clip_start",
            "clip_end",
        ] {
            if let Some(v) = vp[key].as_f64() {
                data.setattr(key, v)?;
            }
        }
        let dof = data.g("dof")?;
        if let Some(v) = vp["dof"]["use_dof"].as_bool() {
            dof.setattr("use_dof", v)?;
        }
        for key in ["focus_distance", "aperture_fstop"] {
            if let Some(v) = vp["dof"][key].as_f64() {
                dof.setattr(key, v)?;
            }
        }
    }

    let render = scene.g("render")?;
    for key in ["resolution_x", "resolution_y", "resolution_percentage"] {
        if let Some(v) = vp[key].as_i64() {
            render.setattr(key, v)?;
        }
    }
    let view = scene.g("view_settings")?;
    // The look depends on the view transform, so set the transform first.
    for key in ["view_transform", "look"] {
        if let Some(v) = vp["view_settings"][key].as_str()
            && view.setattr(key, v).is_err()
        {
            skipped.push(format!(
                "{key} '{v}' (not available in this colour configuration)"
            ));
        }
    }
    if let Some(v) = vp["view_settings"]["exposure"].as_f64() {
        view.setattr("exposure", v)?;
    }
    update(py);
    Ok(skipped)
}

fn summary(name: &str, vp: &Value) -> String {
    let m = &vp["matrix_world"];
    let at = |r: usize| m[r][3].as_f64().map(num).unwrap_or_else(|| "?".into());
    let mut s = format!(
        "{name}: camera {} at ({}, {}, {})",
        vp["camera"].as_str().unwrap_or("?"),
        at(0),
        at(1),
        at(2)
    );
    if let Some(lens) = vp["lens"].as_f64() {
        s.push_str(&format!(" {} mm", num(lens)));
    }
    s.push_str(&format!(
        " {}x{} {} exposure {}",
        vp["resolution_x"],
        vp["resolution_y"],
        vp["view_settings"]["view_transform"]
            .as_str()
            .unwrap_or("?"),
        vp["view_settings"]["exposure"]
            .as_f64()
            .map(num)
            .unwrap_or_else(|| "?".into())
    ));
    s
}

/// stage with viewpoint_action: save, load, list or delete.
fn viewpoints(py: Python<'_>, action: &str, name: Option<&str>) -> OpResult {
    let scene = bpy(py)?.path("context.scene")?;
    let mut map = read_viewpoints(&scene)?;
    let need_name = || {
        name.map(str::trim)
            .filter(|n| !n.is_empty())
            .ok_or_else(|| {
                invalid(format!(
                    "viewpoint_action={action} needs viewpoint (a name)"
                ))
            })
    };
    let text = match action {
        "list" => {
            if map.is_empty() {
                "No saved viewpoints.".to_string()
            } else {
                let lines: Vec<String> = map.iter().map(|(n, vp)| summary(n, vp)).collect();
                format!("{} saved viewpoint(s):\n{}", map.len(), lines.join("\n"))
            }
        }
        "save" => {
            let name = need_name()?;
            let vp = capture(&scene)?;
            let replaced = map.insert(name.to_string(), vp.clone()).is_some();
            write_viewpoints(&scene, &map)?;
            format!(
                "{} viewpoint {}.",
                if replaced { "Replaced" } else { "Saved" },
                summary(name, &vp)
            )
        }
        "load" => {
            let name = need_name()?;
            let vp = map
                .get(name)
                .cloned()
                .ok_or_else(|| invalid(format!("no viewpoint '{name}' ({})", names_of(&map))))?;
            let skipped = restore(py, &scene, &vp)?;
            let mut text = format!("Loaded viewpoint {}.", summary(name, &vp));
            if !skipped.is_empty() {
                text.push_str(&format!(" Not restored: {}.", skipped.join("; ")));
            }
            let data = json!({"viewpoint": name, "saved": vp, "skipped": skipped});
            return Ok(Reply {
                text,
                data: Some(data),
                ..Default::default()
            });
        }
        "delete" => {
            let name = need_name()?;
            if map.remove(name).is_none() {
                return Err(invalid(format!(
                    "no viewpoint '{name}' ({})",
                    names_of(&map)
                )));
            }
            write_viewpoints(&scene, &map)?;
            format!("Deleted viewpoint {name}. Left: {}.", names_of(&map))
        }
        other => {
            return Err(invalid(format!(
                "unknown viewpoint_action '{other}' (save, load, list, delete)"
            )));
        }
    };
    Ok(Reply {
        text,
        data: Some(json!({"viewpoints": Value::Object(map)})),
        ..Default::default()
    })
}
