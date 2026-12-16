//! animate action=camera_path: turntables around the subject, fly-throughs
//! of saved viewpoints and travels along a curve, keyed on one camera.

use crate::error::{OpErr, OpResult, describe, invalid};
use crate::kwargs;
use crate::ops::animate::channels;
use crate::ops::look::{bounds, pick_targets};
use crate::ops::object::spline_length;
use crate::ops::stage::read_viewpoints;
use crate::ops::util::update;
use crate::px::{Obj, Px, bpy, num};
use bmcp_geom::camera::{Ease, Orbit, fit_distance, is_full_turns, orbit_keys, spread_frames};
use bmcp_proto::{AnimateArgs, CameraPathMode, PathEase, Reply};
use pyo3::prelude::*;
use serde_json::{Value, json};

/// Camera used when the call names none: the scene's own cameras keep
/// their pose.
const DEFAULT_CAMERA: &str = "PathCamera";
/// Constraints the curve mode adds, removed when a path is made again.
const FOLLOW: &str = "PathFollow";
const TRACK: &str = "PathTrack";
/// Most frames one path may key.
const MAX_FRAMES: i64 = 20_000;
/// Blender's frame limits for the scene range and the current frame: outside
/// them it clamps without a word.
const FRAME_MIN: i64 = 0;
const FRAME_MAX: i64 = 1_048_574;
/// Elevation of an automatic orbit above the centre of its targets.
const AUTO_ELEVATION_DEG: f64 = 20.0;
/// Room around the targets when the orbit radius is automatic.
const AUTO_MARGIN: f64 = 1.1;
/// Largest orbit radius or height, in metres: Blender stores positions as
/// 32-bit floats.
const WORLD_LIMIT: f64 = 1e6;
/// Largest orbit sweep or start angle, in degrees (a hundred turns).
const MAX_DEGREES: f64 = 36_000.0;

fn geom_ease(e: PathEase) -> Ease {
    match e {
        PathEase::Linear => Ease::Linear,
        PathEase::EaseIn => Ease::In,
        PathEase::EaseOut => Ease::Out,
        PathEase::EaseInOut => Ease::InOut,
    }
}

fn ease_name(e: PathEase) -> &'static str {
    match e {
        PathEase::Linear => "linear",
        PathEase::EaseIn => "ease_in",
        PathEase::EaseOut => "ease_out",
        PathEase::EaseInOut => "ease_in_out",
    }
}

fn mode_name(m: CameraPathMode) -> &'static str {
    match m {
        CameraPathMode::Orbit => "orbit",
        CameraPathMode::Viewpoints => "viewpoints",
        CameraPathMode::Curve => "curve",
    }
}

/// Fails on arguments that belong to another mode, so a misplaced field
/// is never silently ignored.
fn check_fields(a: &AnimateArgs, mode: CameraPathMode) -> Result<(), String> {
    let given: [(&str, bool, &[CameraPathMode]); 9] = [
        ("radius", a.radius.is_some(), &[CameraPathMode::Orbit]),
        ("height", a.height.is_some(), &[CameraPathMode::Orbit]),
        ("degrees", a.degrees.is_some(), &[CameraPathMode::Orbit]),
        (
            "start_angle",
            a.start_angle.is_some(),
            &[CameraPathMode::Orbit],
        ),
        (
            "targets",
            !a.targets.is_empty(),
            &[CameraPathMode::Orbit, CameraPathMode::Curve],
        ),
        (
            "lens",
            a.lens.is_some(),
            &[CameraPathMode::Orbit, CameraPathMode::Curve],
        ),
        (
            "viewpoints",
            !a.viewpoints.is_empty(),
            &[CameraPathMode::Viewpoints],
        ),
        (
            "key_frames",
            !a.key_frames.is_empty(),
            &[CameraPathMode::Viewpoints],
        ),
        ("curve", a.curve.is_some(), &[CameraPathMode::Curve]),
    ];
    for (name, present, modes) in given {
        if present && !modes.contains(&mode) {
            let names: Vec<&str> = modes.iter().map(|m| mode_name(*m)).collect();
            return Err(format!(
                "{name} is for camera_path mode={}, not mode={}",
                names.join(" or "),
                mode_name(mode)
            ));
        }
    }
    // Fields of the other animate actions: never silently ignored.
    let other: [(&str, bool); 6] = [
        ("target", a.target.is_some()),
        ("keys", !a.keys.is_empty()),
        ("interpolation", a.interpolation.is_some()),
        ("path", a.path.is_some()),
        ("fps", a.fps.is_some()),
        ("frame", a.frame.is_some()),
    ];
    if let Some((name, _)) = other.iter().find(|(_, given)| *given) {
        return Err(format!(
            "{name} belongs to the other animate actions; camera_path takes mode, camera, targets, frames, frame_start, frame_end, ease, lens and the mode's own fields"
        ));
    }
    if a.frames.is_some() && !a.key_frames.is_empty() {
        return Err("give frames or key_frames, not both: key_frames already set where each viewpoint lands".into());
    }
    if a.frames.is_some() && a.frame_end.is_some() {
        return Err(
            "give frames or frame_end, not both: they both set the length of the path".into(),
        );
    }
    Ok(())
}

/// The camera to animate: the named one, or a new camera of that name.
fn camera<'py>(py: Python<'py>, name: &str) -> Result<(Obj<'py>, bool), OpErr> {
    let bpy = bpy(py)?;
    let objects = bpy.path("data.objects")?;
    let found = objects.call_method1("get", (name,))?;
    if !found.is_none() {
        let kind = found.string("type")?;
        if kind != "CAMERA" {
            let cams: Vec<String> = bpy
                .path("context.scene.objects")?
                .each()?
                .iter()
                .filter(|o| o.string("type").is_ok_and(|t| t == "CAMERA"))
                .filter_map(|o| o.string("name").ok())
                .collect();
            return Err(invalid(format!(
                "'{name}' is a {kind}, not a camera. Cameras: {}",
                if cams.is_empty() {
                    "none (give a new name to create one)".into()
                } else {
                    cams.join(", ")
                }
            )));
        }
        return Ok((found, false));
    }
    let data = bpy.path("data.cameras")?.call_method1("new", (name,))?;
    data.setattr("lens", 35.0)?;
    let o = objects.call_method1("new", (name, &data))?;
    bpy.path("context.scene.collection.objects")?
        .call_method1("link", (&o,))?;
    Ok((o, true))
}

/// Removes what an earlier path left on the camera: pose, lens and shift
/// keys and the curve constraints. Returns how many channels went.
fn clear_path(cam: &Obj<'_>) -> PyResult<usize> {
    let mut removed = 0;
    for (curves, fc) in channels(cam)? {
        let path = fc.string("data_path")?;
        if matches!(
            path.as_str(),
            "location" | "rotation_euler" | "rotation_quaternion" | "rotation_axis_angle"
        ) || path.starts_with(&format!("constraints[\"{FOLLOW}\"]"))
        {
            curves.call_method1("remove", (fc,))?;
            removed += 1;
        }
    }
    let data = cam.g("data")?;
    for (curves, fc) in channels(&data)? {
        let path = fc.string("data_path")?;
        if matches!(
            path.as_str(),
            "lens" | "shift_x" | "shift_y" | "ortho_scale"
        ) {
            curves.call_method1("remove", (fc,))?;
            removed += 1;
        }
    }
    let constraints = cam.g("constraints")?;
    for name in [FOLLOW, TRACK] {
        let c = constraints.call_method1("get", (name,))?;
        if !c.is_none() {
            constraints.call_method1("remove", (c,))?;
        }
    }
    Ok(removed)
}

fn key(py: Python<'_>, owner: &Obj<'_>, path: &str, frame: f64) -> Result<(), OpErr> {
    owner
        .call_method(
            "keyframe_insert",
            (),
            Some(&kwargs!(py, "data_path" => path, "frame" => frame)),
        )
        .map_err(|e| invalid(format!("cannot key '{path}': {}", describe(py, &e))))?;
    Ok(())
}

/// Sets the interpolation (and easing) of every key on these channels.
fn interpolate(id: &Obj<'_>, paths: &[&str], ease: PathEase) -> PyResult<()> {
    let (interp, easing) = match ease {
        PathEase::Linear => ("LINEAR", None),
        PathEase::EaseIn => ("CUBIC", Some("EASE_IN")),
        PathEase::EaseOut => ("CUBIC", Some("EASE_OUT")),
        PathEase::EaseInOut => ("CUBIC", Some("EASE_IN_OUT")),
    };
    for (_, fc) in channels(id)? {
        if !paths.contains(&fc.string("data_path")?.as_str()) {
            continue;
        }
        for kp in fc.g("keyframe_points")?.each()? {
            kp.setattr("interpolation", interp)?;
            if let Some(e) = easing {
                kp.setattr("easing", e)?;
            }
        }
        fc.call_method0("update")?;
    }
    Ok(())
}

fn check_frame(v: i64, what: &str) -> Result<(), String> {
    if (FRAME_MIN..=FRAME_MAX).contains(&v) {
        Ok(())
    } else {
        Err(format!(
            "{what} {v} is outside the frames Blender can play, {FRAME_MIN} to {FRAME_MAX}"
        ))
    }
}

fn check_count(frames: i64) -> Result<(), String> {
    if frames > MAX_FRAMES {
        Err(format!(
            "{frames} frames is more than one camera path may key ({MAX_FRAMES})"
        ))
    } else {
        Ok(())
    }
}

/// Frame range of the path: from `start`, `frames` long, or up to frame_end,
/// or `default_len` long.
fn range(a: &AnimateArgs, start: i64, default_len: i64) -> Result<(i64, i64), String> {
    if matches!(a.frames, Some(0 | 1)) {
        return Err("frames must be at least 2".into());
    }
    check_frame(start, "frame_start")?;
    let end = match (a.frame_end, a.frames) {
        (Some(e), _) => i64::from(e),
        (None, Some(n)) => start + i64::from(n) - 1,
        (None, None) => start + default_len - 1,
    };
    if end > start {
        check_count(end - start + 1)?;
    }
    check_frame(
        end,
        if a.frame_end.is_some() {
            "frame_end"
        } else {
            "the last frame"
        },
    )?;
    if end <= start {
        return Err(format!(
            "a camera path needs at least 2 frames: frame_start {start}, frame_end {end}"
        ));
    }
    Ok((start, end))
}

/// Sets the scene's frame range and checks that Blender kept it.
fn set_scene_range(scene: &Obj<'_>, start: i64, end: i64) -> Result<(), OpErr> {
    // Blender clamps each bound against the other: order the writes.
    if start > scene.i("frame_end")? {
        scene.setattr("frame_end", end)?;
        scene.setattr("frame_start", start)?;
    } else {
        scene.setattr("frame_start", start)?;
        scene.setattr("frame_end", end)?;
    }
    let kept = (scene.i("frame_start")?, scene.i("frame_end")?);
    if kept != (start, end) {
        return Err(invalid(format!(
            "Blender kept the frame range {}-{} instead of {start}-{end}",
            kept.0, kept.1
        )));
    }
    Ok(())
}

fn r4(v: f64) -> f64 {
    (v * 1e4).round() / 1e4
}

pub fn run(py: Python<'_>, a: &AnimateArgs) -> OpResult {
    let mode = a.mode.unwrap_or_default();
    check_fields(a, mode).map_err(invalid)?;
    if let Some(l) = a.lens
        && !(l.is_finite() && (1.0..=5000.0).contains(&l))
    {
        return Err(invalid("lens must be a focal length in mm, 1 to 5000"));
    }
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let start = a
        .frame_start
        .map(i64::from)
        .unwrap_or(scene.i("frame_start")?);
    let previous = scene
        .opt("camera")?
        .and_then(|c| c.string("name").ok())
        .unwrap_or_default();
    // Everything that can be checked without touching the scene first.
    let plan = match mode {
        CameraPathMode::Viewpoints => Plan::Viewpoints(plan_viewpoints(py, a, start)?),
        CameraPathMode::Curve => Plan::Curve(plan_curve(py, a, start)?),
        CameraPathMode::Orbit => {
            check_orbit(a).map_err(invalid)?;
            // Unknown target names fail here, before the camera is touched.
            pick_targets(py, &a.targets)?;
            let (s, e) = range(a, start, 120).map_err(invalid)?;
            Plan::Orbit(s, e)
        }
    };
    let name = a
        .camera
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or(DEFAULT_CAMERA);
    let existing = bpy.path("data.objects")?.call_method1("get", (name,))?;
    if !existing.is_none() && existing.opt("parent")?.is_some() {
        return Err(invalid(format!(
            "'{name}' is parented, which would offset the whole path: clear it with object action=parent parent=none, or name another camera"
        )));
    }
    let (cam, created) = camera(py, name)?;
    let cleared = clear_path(&cam)?;
    cam.setattr("rotation_mode", "XYZ")?;
    let data = cam.g("data")?;
    if let Some(l) = a.lens {
        data.setattr("lens", l)?;
    }
    let mut out = json!({
        "mode": mode_name(mode),
        "camera": cam.string("name")?,
        "created": created,
        "previous_camera": if previous.is_empty() { Value::Null } else { json!(previous) },
    });
    let (start, end, detail) = match plan {
        Plan::Orbit(s, e) => {
            let d = orbit(py, a, &scene, &cam, s, e, &mut out)?;
            (s, e, d)
        }
        Plan::Viewpoints(p) => {
            let d = viewpoints(py, &cam, &p, &mut out)?;
            (p.start, p.end, d)
        }
        Plan::Curve(p) => {
            let d = curve(py, a, &cam, &p, &mut out)?;
            (p.start, p.end, d)
        }
    };
    set_scene_range(&scene, start, end)?;
    scene.setattr("camera", &cam)?;
    scene.call_method1("frame_set", (start,))?;
    update(py);
    out["frame_start"] = json!(start);
    out["frame_end"] = json!(end);
    out["frames"] = json!(end - start + 1);
    let mut text = format!(
        "Camera path ({}) on {}'{}': frames {start}-{end} ({} frames){detail}. Scene frame range set to {start}-{end}; scene camera is now '{}'",
        mode_name(mode),
        if created { "new camera " } else { "" },
        cam.string("name")?,
        end - start + 1,
        cam.string("name")?,
    );
    if !previous.is_empty() && previous != cam.string("name")? {
        text.push_str(&format!(" (was '{previous}')"));
    }
    text.push('.');
    if cleared > 0 {
        text.push_str(&format!(
            " Replaced {cleared} channel(s) of an earlier path."
        ));
    }
    text.push_str(" Check it with look view=frames.");
    Ok(Reply {
        text,
        data: Some(out),
        blobs: Vec::new(),
    })
}

enum Plan {
    Orbit(i64, i64),
    Viewpoints(ViewpointPlan),
    Curve(CurvePlan),
}

/// The orbit's numbers, checked before anything changes.
fn check_orbit(a: &AnimateArgs) -> Result<(), String> {
    if a.height
        .is_some_and(|h| !(h.is_finite() && h.abs() <= WORLD_LIMIT))
    {
        return Err(String::from(
            "height must be a number of metres, -1e6 to 1e6",
        ));
    }
    if a.radius
        .is_some_and(|r| !(r.is_finite() && r > 1e-3 && r <= WORLD_LIMIT))
    {
        return Err(String::from(
            "radius must be a distance from 0.001 to 1e6 m",
        ));
    }
    if a.degrees
        .is_some_and(|d| !(d.is_finite() && d != 0.0 && d.abs() <= MAX_DEGREES))
    {
        return Err(String::from(
            "degrees must be a non-zero angle up to 36000 (360 for a full turn)",
        ));
    }
    if a.start_angle
        .is_some_and(|d| !(d.is_finite() && d.abs() <= MAX_DEGREES))
    {
        return Err(String::from(
            "start_angle must be an angle in degrees, -36000 to 36000",
        ));
    }
    Ok(())
}

fn orbit(
    py: Python<'_>,
    a: &AnimateArgs,
    scene: &Obj<'_>,
    cam: &Obj<'_>,
    start: i64,
    end: i64,
    out: &mut Value,
) -> Result<String, OpErr> {
    let targets: Vec<Obj<'_>> = pick_targets(py, &a.targets)?
        .into_iter()
        .filter(|o| !o.is(cam))
        .collect();
    let b = bounds(py, &targets)?.ok_or_else(|| {
        invalid("nothing to orbit: the scene has no visible objects; give targets")
    })?;
    let center = b.center();
    let s = b.size();
    let sphere = 0.5 * (s[0] * s[0] + s[1] * s[1] + s[2] * s[2]).sqrt();
    let data = cam.g("data")?;
    let render = scene.g("render")?;
    let aspect = render.f("resolution_x")? / render.f("resolution_y")?.max(1.0);
    let dist = fit_distance(
        sphere.max(0.05),
        data.f("lens")?,
        data.f("sensor_width")?,
        aspect,
    ) * AUTO_MARGIN;
    let elevation = AUTO_ELEVATION_DEG.to_radians();
    // The given numbers were checked by check_orbit.
    let height = a
        .height
        .unwrap_or_else(|| center[2] + dist * elevation.sin());
    let radius = a.radius.unwrap_or_else(|| {
        let dz = height - center[2];
        (dist * dist - dz * dz).max(0.0).sqrt().max(sphere * 1.05)
    });
    let degrees = a.degrees.unwrap_or(360.0);
    let start_deg = a.start_angle.unwrap_or(-90.0);
    let default_ease = if is_full_turns(degrees) {
        PathEase::Linear
    } else {
        PathEase::EaseInOut
    };
    let ease = a.ease.unwrap_or(default_ease);
    let o = Orbit {
        center,
        radius,
        height,
        start_deg,
        degrees,
        frame_start: start as i32,
        frames: (end - start + 1) as u32,
        ease: geom_ease(ease),
    };
    let keys = orbit_keys(&o).ok_or_else(|| invalid("the orbit's frame numbers do not fit"))?;
    for k in &keys {
        cam.setattr("location", k.location.to_vec())?;
        cam.setattr("rotation_euler", k.rotation.to_vec())?;
        key(py, cam, "location", f64::from(k.frame))?;
        key(py, cam, "rotation_euler", f64::from(k.frame))?;
        if crate::runtime::cancelled() {
            return Err(invalid("cancelled"));
        }
    }
    // The ease is baked into one key per frame: straight lines between them.
    interpolate(cam, &["location", "rotation_euler"], PathEase::Linear)?;
    out["center"] = json!(center.map(r4));
    out["radius"] = json!(r4(radius));
    out["height"] = json!(r4(height));
    out["degrees"] = json!(degrees);
    out["start_angle"] = json!(start_deg);
    out["ease"] = json!(ease_name(ease));
    out["loops"] = json!(o.loops());
    out["keys"] = json!(keys.len());
    Ok(format!(
        ", {} degrees {} around ({}, {}, {}) at radius {} m and height {} m, {} key(s) per channel{}",
        num(degrees),
        ease_name(ease),
        num(center[0]),
        num(center[1]),
        num(center[2]),
        num(radius),
        num(height),
        keys.len(),
        if o.loops() {
            " (the last frame stops one step before the first, so it loops)"
        } else {
            ""
        }
    ))
}

struct ViewpointPlan {
    start: i64,
    end: i64,
    names: Vec<String>,
    frames: Vec<i32>,
    saved: Vec<Value>,
    ease: PathEase,
}

/// The scene range and the frame of each of `n` viewpoints.
fn viewpoint_frames(a: &AnimateArgs, start: i64, n: usize) -> Result<(i64, i64, Vec<i32>), String> {
    let (start, end, frames) = if a.key_frames.is_empty() {
        let (s, e) = range(a, start, 48 * (n as i64 - 1) + 1)?;
        (s, e, spread_frames(s as i32, e as i32, n))
    } else {
        if a.key_frames.len() != n {
            return Err(format!(
                "key_frames has {} frame(s) for {n} viewpoint(s): give one frame per viewpoint",
                a.key_frames.len()
            ));
        }
        for f in &a.key_frames {
            check_frame(i64::from(*f), "key_frames entry")?;
        }
        if a.key_frames.windows(2).any(|w| w[1] <= w[0]) {
            return Err("key_frames must increase from one viewpoint to the next".into());
        }
        let first = i64::from(a.key_frames[0]);
        let last = i64::from(a.key_frames[n - 1]);
        let s = a.frame_start.map(i64::from).unwrap_or(first).min(first);
        let e = a.frame_end.map(i64::from).unwrap_or(last).max(last);
        check_frame(s, "frame_start")?;
        check_frame(e, "frame_end")?;
        check_count(e - s + 1)?;
        (s, e, a.key_frames.clone())
    };
    if frames.windows(2).any(|w| w[1] <= w[0]) {
        return Err(format!(
            "{n} viewpoints do not fit in frames {start}-{end}: give more frames"
        ));
    }
    Ok((start, end, frames))
}

fn plan_viewpoints(py: Python<'_>, a: &AnimateArgs, start: i64) -> Result<ViewpointPlan, OpErr> {
    let scene = bpy(py)?.path("context.scene")?;
    let map = read_viewpoints(&scene)?;
    let available = || {
        if map.is_empty() {
            "none saved: use stage viewpoint_action=save".to_string()
        } else {
            map.keys().cloned().collect::<Vec<_>>().join(", ")
        }
    };
    let names: Vec<String> = if a.viewpoints.is_empty() {
        let mut all: Vec<String> = map.keys().cloned().collect();
        all.sort();
        all
    } else {
        a.viewpoints.clone()
    };
    if names.len() < 2 {
        return Err(invalid(format!(
            "camera_path mode=viewpoints needs at least two viewpoints (saved: {})",
            available()
        )));
    }
    let mut saved = Vec::new();
    for n in &names {
        let vp = map
            .get(n)
            .ok_or_else(|| invalid(format!("no viewpoint '{n}' ({})", available())))?;
        if !vp["matrix_world"].is_array() {
            return Err(invalid(format!(
                "viewpoint '{n}' has no valid matrix_world; save it again"
            )));
        }
        saved.push(vp.clone());
    }
    let (start, end, frames) = viewpoint_frames(a, start, names.len()).map_err(invalid)?;
    Ok(ViewpointPlan {
        start,
        end,
        names,
        frames,
        saved,
        ease: a.ease.unwrap_or(PathEase::EaseInOut),
    })
}

fn viewpoints(
    py: Python<'_>,
    cam: &Obj<'_>,
    p: &ViewpointPlan,
    out: &mut Value,
) -> Result<String, OpErr> {
    let matrix = py.import("mathutils")?.getattr("Matrix")?;
    let data = cam.g("data")?;
    let mut prev: Option<Obj<'_>> = None;
    let mut notes = Vec::new();
    let first_type = p.saved[0]["type"].as_str().unwrap_or("PERSP").to_string();
    if p.saved
        .iter()
        .any(|v| v["type"].as_str().unwrap_or("PERSP") != first_type)
    {
        notes.push(format!(
            "the viewpoints mix projections; the camera stays {first_type}"
        ));
    }
    let res = |v: &Value| (v["resolution_x"].as_i64(), v["resolution_y"].as_i64());
    if p.saved.iter().any(|v| res(v) != res(&p.saved[0])) {
        notes.push("the viewpoints have different resolutions; the scene keeps one".into());
    }
    data.setattr("type", first_type.as_str())?;
    let mut keyed_data: Vec<&str> = Vec::new();
    for (vp, frame) in p.saved.iter().zip(&p.frames) {
        let rows: Vec<Vec<f64>> = serde_json::from_value(vp["matrix_world"].clone())
            .map_err(|_| invalid("a saved viewpoint has no valid matrix_world"))?;
        cam.setattr("matrix_world", matrix.call1((rows,))?)?;
        // A camera's scale shows nowhere and is never keyed: keep it at 1.
        cam.setattr("scale", vec![1.0, 1.0, 1.0])?;
        update(py);
        // Keep each rotation within a half turn of the previous one.
        let euler = cam.g("rotation_euler")?.call_method0("copy")?;
        if let Some(p) = &prev {
            euler.call_method1("make_compatible", (p,))?;
            cam.setattr("rotation_euler", &euler)?;
        }
        prev = Some(euler);
        let f = f64::from(*frame);
        key(py, cam, "location", f)?;
        key(py, cam, "rotation_euler", f)?;
        let mut fields = vec!["lens", "shift_x", "shift_y"];
        if first_type == "ORTHO" {
            fields.push("ortho_scale");
        }
        for field in fields {
            if let Some(v) = vp[field].as_f64() {
                data.setattr(field, v)?;
                key(py, &data, field, f)?;
                if !keyed_data.contains(&field) {
                    keyed_data.push(field);
                }
            }
        }
    }
    interpolate(cam, &["location", "rotation_euler"], p.ease)?;
    interpolate(&data, &keyed_data, p.ease)?;
    out["viewpoints"] = json!(p.names);
    out["key_frames"] = json!(p.frames);
    out["ease"] = json!(ease_name(p.ease));
    out["keyed"] = json!(
        ["location", "rotation_euler"]
            .iter()
            .copied()
            .chain(keyed_data.iter().copied())
            .collect::<Vec<_>>()
    );
    if !notes.is_empty() {
        out["notes"] = json!(notes);
    }
    let stops: Vec<String> = p
        .names
        .iter()
        .zip(&p.frames)
        .map(|(n, f)| format!("{n}@{f}"))
        .collect();
    Ok(format!(
        ", through {} ({}, keying pose, {}){}",
        stops.join(" -> "),
        ease_name(p.ease),
        keyed_data.join(", "),
        if notes.is_empty() {
            String::new()
        } else {
            format!(". Note: {}", notes.join("; "))
        }
    ))
}

struct CurvePlan {
    start: i64,
    end: i64,
    curve: String,
    ease: PathEase,
}

fn plan_curve(py: Python<'_>, a: &AnimateArgs, start: i64) -> Result<CurvePlan, OpErr> {
    let curves = || -> PyResult<String> {
        let names: Vec<String> = bpy(py)?
            .path("context.scene.objects")?
            .each()?
            .iter()
            .filter(|o| o.string("type").is_ok_and(|t| t == "CURVE"))
            .filter_map(|o| o.string("name").ok())
            .collect();
        Ok(if names.is_empty() {
            "none: object create kind=curve makes one".into()
        } else {
            names.join(", ")
        })
    };
    let Some(name) = a.curve.as_deref() else {
        return Err(invalid(format!(
            "camera_path mode=curve needs curve, the curve object to travel along. Curves: {}",
            curves()?
        )));
    };
    let o = bpy(py)?
        .path("data.objects")?
        .call_method1("get", (name,))?;
    if o.is_none() || o.string("type")? != "CURVE" {
        return Err(invalid(format!(
            "'{name}' is not a curve object. Curves: {}",
            curves()?
        )));
    }
    let (s, e) = range(a, start, 120).map_err(invalid)?;
    Ok(CurvePlan {
        start: s,
        end: e,
        curve: name.to_string(),
        ease: a.ease.unwrap_or(PathEase::EaseInOut),
    })
}

fn curve(
    py: Python<'_>,
    a: &AnimateArgs,
    cam: &Obj<'_>,
    p: &CurvePlan,
    out: &mut Value,
) -> Result<String, OpErr> {
    let bpy = bpy(py)?;
    let objects = bpy.path("data.objects")?;
    let path_obj = objects.call_method1("get", (p.curve.as_str(),))?;
    if path_obj.is(cam) {
        return Err(invalid("the camera cannot follow itself"));
    }
    let targets: Vec<Obj<'_>> = pick_targets(py, &a.targets)?
        .into_iter()
        .filter(|o| !o.is(cam) && !o.is(&path_obj))
        .collect();
    let b = bounds(py, &targets)?.ok_or_else(|| {
        invalid("nothing to look at: the scene has no visible objects; give targets")
    })?;
    let center = b.center();
    // An empty at the subject's centre for Track To, reused on later calls.
    let aim_name = format!("{}_Target", cam.string("name")?);
    let mut aim = objects.call_method1("get", (aim_name.as_str(),))?;
    if aim.is_none() {
        aim = objects.call_method1("new", (aim_name.as_str(), py.None()))?;
        aim.setattr("empty_display_type", "PLAIN_AXES")?;
        bpy.path("context.scene.collection.objects")?
            .call_method1("link", (&aim,))?;
    } else if aim.string("type")? != "EMPTY" {
        return Err(invalid(format!(
            "'{aim_name}' exists and is a {}, not the empty the camera looks at; rename it",
            aim.string("type")?
        )));
    }
    aim.setattr("location", center.to_vec())?;
    let s = b.size();
    aim.setattr(
        "empty_display_size",
        (s[0].max(s[1]).max(s[2]) * 0.05).max(0.1),
    )?;

    // The constraint carries the camera along the path: its own location
    // would be an offset from it.
    cam.setattr("location", vec![0.0, 0.0, 0.0])?;
    cam.setattr("rotation_euler", vec![0.0, 0.0, 0.0])?;
    let constraints = cam.g("constraints")?;
    let follow = constraints.call_method1("new", ("FOLLOW_PATH",))?;
    follow.setattr("name", FOLLOW)?;
    follow.setattr("target", &path_obj)?;
    // A curve that existed before needs its path data rebuilt, or the camera
    // stays at the origin until the file is reopened.
    path_obj.path("data")?.call_method0("update_tag")?;
    follow.setattr("use_fixed_location", true)?;
    follow.setattr("use_curve_follow", false)?;
    let track = constraints.call_method1("new", ("TRACK_TO",))?;
    track.setattr("name", TRACK)?;
    track.setattr("target", &aim)?;
    track.setattr("track_axis", "TRACK_NEGATIVE_Z")?;
    track.setattr("up_axis", "UP_Y")?;
    // Two keys: the ease is the interpolation between them.
    follow.setattr("offset_factor", 0.0)?;
    key(py, &follow, "offset_factor", p.start as f64)?;
    follow.setattr("offset_factor", 1.0)?;
    key(py, &follow, "offset_factor", p.end as f64)?;
    let factor_path = format!("constraints[\"{FOLLOW}\"].offset_factor");
    interpolate(cam, &[factor_path.as_str()], p.ease)?;

    // Follow Path travels the first spline.
    let all = path_obj.path("data.splines")?;
    let splines = all.len()?;
    let (length, cyclic) = match all.each()?.first() {
        Some(first) => (spline_length(first)?.0, first.b("use_cyclic_u")?),
        None => {
            return Err(invalid(format!(
                "the curve '{}' has no spline to follow",
                p.curve
            )));
        }
    };
    out["curve"] = json!(p.curve);
    out["target"] = json!(aim_name);
    out["center"] = json!(center.map(r4));
    out["curve_length"] = json!(r4(length));
    out["ease"] = json!(ease_name(p.ease));
    out["constraints"] = json!([FOLLOW, TRACK]);
    let mut text = format!(
        ", along '{}' ({} m{}) with Follow Path, looking at '{aim_name}' at ({}, {}, {}) with Track To, {}",
        p.curve,
        num(length),
        if cyclic { ", closed" } else { "" },
        num(center[0]),
        num(center[1]),
        num(center[2]),
        ease_name(p.ease)
    );
    if splines > 1 {
        text.push_str(&format!(
            ". Note: '{}' has {splines} splines; Follow Path uses the first",
            p.curve
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orbit_numbers_are_bounded() {
        let ok = |a: AnimateArgs| check_orbit(&a).is_ok();
        assert!(ok(AnimateArgs::default()));
        assert!(ok(AnimateArgs {
            radius: Some(12.0),
            height: Some(-3.0),
            degrees: Some(-720.0),
            start_angle: Some(45.0),
            ..Default::default()
        }));
        for bad in [
            AnimateArgs {
                degrees: Some(1e308),
                ..Default::default()
            },
            AnimateArgs {
                degrees: Some(0.0),
                ..Default::default()
            },
            AnimateArgs {
                start_angle: Some(-1e9),
                ..Default::default()
            },
            AnimateArgs {
                radius: Some(-1.0),
                ..Default::default()
            },
            AnimateArgs {
                radius: Some(1e12),
                ..Default::default()
            },
            AnimateArgs {
                height: Some(f64::INFINITY),
                ..Default::default()
            },
        ] {
            assert!(!ok(bad.clone()), "{bad:?}");
        }
    }

    fn frames(a: AnimateArgs, start: i64, default_len: i64) -> Result<(i64, i64), String> {
        range(&a, start, default_len)
    }

    #[test]
    fn path_frames_stay_inside_what_blender_plays() {
        let with = |frames: Option<u32>, frame_end: Option<i32>| AnimateArgs {
            frames,
            frame_end,
            ..Default::default()
        };
        assert_eq!(frames(with(Some(48), None), 1, 120), Ok((1, 48)));
        assert_eq!(frames(with(None, None), 10, 120), Ok((10, 129)));
        assert_eq!(frames(with(None, Some(40)), 1, 120), Ok((1, 40)));
        assert_eq!(frames(with(Some(2), None), 0, 120), Ok((0, 1)));
        assert_eq!(
            frames(with(Some(2), None), FRAME_MAX - 1, 120),
            Ok((FRAME_MAX - 1, FRAME_MAX))
        );
        for bad in [
            frames(with(Some(0), None), 1, 120),
            frames(with(Some(1), None), 1, 120),
            frames(with(None, Some(1)), 1, 120),
            frames(with(Some(48), None), -1, 120),
            frames(with(Some(48), None), FRAME_MAX, 120),
            frames(with(None, Some(-5)), 1, 120),
            frames(with(None, Some(2_000_000_000)), 1, 120),
            frames(with(Some(20_001), None), 1, 120),
            frames(with(Some(u32::MAX), None), 1, 120),
            frames(with(None, None), 2_000_000_000, 120),
        ] {
            assert!(bad.is_err(), "{bad:?}");
        }
        assert!(
            frames(with(Some(20_001), None), 1, 120)
                .unwrap_err()
                .contains("more than")
        );
        assert!(
            frames(with(None, Some(-5)), 1, 120)
                .unwrap_err()
                .contains("frame_end")
        );
    }

    #[test]
    fn viewpoint_frames_are_checked_too() {
        let keyed = |key_frames: Vec<i32>| AnimateArgs {
            key_frames,
            ..Default::default()
        };
        let ok = viewpoint_frames(&AnimateArgs::default(), 1, 3).unwrap();
        assert_eq!(ok, (1, 97, vec![1, 49, 97]));
        let ok = viewpoint_frames(&keyed(vec![5, 30, 60]), 1, 3).unwrap();
        assert_eq!(ok, (5, 60, vec![5, 30, 60]));
        let wide = AnimateArgs {
            frame_start: Some(1),
            frame_end: Some(100),
            ..keyed(vec![5, 30])
        };
        assert_eq!(viewpoint_frames(&wide, 1, 2).unwrap().0, 1);
        assert_eq!(viewpoint_frames(&wide, 1, 2).unwrap().1, 100);
        for (a, n) in [
            (keyed(vec![5, 30]), 3),
            (keyed(vec![30, 5]), 2),
            (keyed(vec![5, 5]), 2),
            (keyed(vec![-1, 5]), 2),
            (keyed(vec![1, 1_048_575]), 2),
            (keyed(vec![0, 100_000]), 2),
            (AnimateArgs::default(), 1000),
            (
                AnimateArgs {
                    frames: Some(3),
                    ..Default::default()
                },
                5,
            ),
        ] {
            assert!(viewpoint_frames(&a, 1, n).is_err(), "{a:?} {n}");
        }
    }

    #[test]
    fn fields_of_other_actions_and_clashing_lengths_are_refused() {
        let orbit = CameraPathMode::Orbit;
        assert!(check_fields(&AnimateArgs::default(), orbit).is_ok());
        assert!(
            check_fields(
                &AnimateArgs {
                    frames: Some(48),
                    ..Default::default()
                },
                orbit
            )
            .is_ok()
        );
        for bad in [
            AnimateArgs {
                target: Some("object:Cube".into()),
                ..Default::default()
            },
            AnimateArgs {
                interpolation: Some("LINEAR".into()),
                ..Default::default()
            },
            AnimateArgs {
                fps: Some(24.0),
                ..Default::default()
            },
            AnimateArgs {
                frame: Some(3),
                ..Default::default()
            },
            AnimateArgs {
                path: Some("location".into()),
                ..Default::default()
            },
            AnimateArgs {
                frames: Some(10),
                frame_end: Some(20),
                ..Default::default()
            },
            AnimateArgs {
                frames: Some(10),
                key_frames: vec![1, 5],
                ..Default::default()
            },
        ] {
            let mode = if bad.key_frames.is_empty() {
                orbit
            } else {
                CameraPathMode::Viewpoints
            };
            assert!(check_fields(&bad, mode).is_err(), "{bad:?}");
        }
    }
}
