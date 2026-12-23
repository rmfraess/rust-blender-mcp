//! Keyframes without scripts: insert, read, clear, and the scene's timing.
//! Reads go through whichever action layout this Blender has (layered
//! actions with slots, or the older flat list of curves).

use crate::error::{OpErr, OpResult, describe, invalid};
use crate::kwargs;
use crate::lookup;
use crate::px::{Obj, Px, bpy, foreach_get_f32, json_to_py, num};
use crate::rna::{assign, fmt_value, resolve, split_path};
use bmcp_proto::{AnimateAction, AnimateArgs, Reply};
use pyo3::prelude::*;

/// Every F-curve that animates this datablock, with the collection holding it.
pub(crate) fn channels<'py>(id: &Obj<'py>) -> PyResult<Vec<(Obj<'py>, Obj<'py>)>> {
    let mut out = Vec::new();
    let Ok(ad) = id.getattr("animation_data") else {
        return Ok(out);
    };
    if ad.is_none() {
        return Ok(out);
    }
    let Some(action) = ad.opt("action")? else {
        return Ok(out);
    };
    // Slotted actions keep a flat `fcurves` until 5.0, but it only shows the
    // first slot, which may animate something else.
    let slot = if ad.hasattr("action_slot")? {
        let Some(slot) = ad.opt("action_slot")? else {
            return Ok(out);
        };
        slot.i("handle").ok()
    } else {
        let curves = action.g("fcurves")?;
        for f in curves.each()? {
            out.push((curves.clone(), f));
        }
        return Ok(out);
    };
    for layer in action.g("layers")?.each()? {
        for strip in layer.g("strips")?.each()? {
            let Ok(bags) = strip.getattr("channelbags") else {
                continue;
            };
            for bag in bags.each()? {
                let bag_slot = bag
                    .getattr("slot")
                    .ok()
                    .filter(|s| !s.is_none())
                    .and_then(|s| s.i("handle").ok())
                    .or_else(|| bag.i("slot_handle").ok());
                if slot.is_some() && bag_slot.is_some() && slot != bag_slot {
                    continue;
                }
                let curves = bag.g("fcurves")?;
                for f in curves.each()? {
                    out.push((curves.clone(), f));
                }
            }
        }
    }
    Ok(out)
}

/// Animation lives on the datablock that owns the property: "data.energy" on
/// an object is really "energy" on its light.
fn owner_of<'py>(target: &Obj<'py>, path: &str) -> PyResult<(Obj<'py>, String)> {
    if let Some(rest) = path.strip_prefix("data.")
        && target
            .path("bl_rna.identifier")
            .and_then(|i| i.extract::<String>())
            .is_ok_and(|i| i == "Object")
        && let Some(data) = target.opt("data")?
    {
        return Ok((data, rest.to_string()));
    }
    Ok((target.clone(), path.to_string()))
}

fn describe_channels(id: &Obj<'_>, lines: &mut Vec<String>) -> PyResult<usize> {
    let all = channels(id)?;
    if all.is_empty() {
        return Ok(0);
    }
    let action = id.path("animation_data.action")?;
    lines.push(format!(
        "{} <- action \"{}\", {} channel(s)",
        fmt_value(id),
        action.string("name")?,
        all.len()
    ));
    let paths: Vec<String> = all
        .iter()
        .map(|(_, fc)| fc.string("data_path"))
        .collect::<PyResult<_>>()?;
    for (_, fc) in all.iter().take(80) {
        let keys = fc.g("keyframe_points")?;
        let n = keys.len()?;
        let co = foreach_get_f32(&keys, "co", n * 2)?;
        let shown: Vec<String> = (0..n.min(16))
            .map(|i| format!("{}:{}", num(co[i * 2] as f64), num(co[i * 2 + 1] as f64)))
            .collect();
        let interp = keys
            .get_item(0)
            .and_then(|k| k.string("interpolation"))
            .unwrap_or_default();
        let mut mixed = false;
        for i in 1..n {
            if keys.get_item(i)?.string("interpolation")? != interp {
                mixed = true;
                break;
            }
        }
        let path = fc.string("data_path")?;
        let index = fc.i("array_index")?;
        let is_array = index > 0 || paths.iter().filter(|p| **p == path).count() > 1;
        lines.push(format!(
            "  {path}{}: {n} key(s) {}{}{}",
            if is_array {
                format!("[{index}]")
            } else {
                String::new()
            },
            shown.join(", "),
            if n > 16 { ", ..." } else { "" },
            if mixed {
                " (MIXED)".to_string()
            } else if interp.is_empty() || interp == "BEZIER" {
                String::new()
            } else {
                format!(" ({interp})")
            }
        ));
    }
    if all.len() > 80 {
        lines.push(format!("  ... {} more channel(s)", all.len() - 80));
    }
    Ok(all.len())
}

fn need_target<'py>(py: Python<'py>, a: &AnimateArgs) -> Result<Obj<'py>, OpErr> {
    let t = a
        .target
        .as_deref()
        .ok_or_else(|| invalid("this action needs target, e.g. \"object:Cube\""))?;
    lookup::target(py, t)
}

fn get(py: Python<'_>, a: &AnimateArgs) -> OpResult {
    let target = need_target(py, a)?;
    let mut lines = Vec::new();
    let mut total = describe_channels(&target, &mut lines)?;
    if let Ok(Some(data)) = target.opt("data")
        && data.getattr("animation_data").is_ok()
    {
        total += describe_channels(&data, &mut lines)?;
    }
    let owner = target
        .opt("data")
        .ok()
        .flatten()
        .unwrap_or_else(|| target.clone());
    if owner.hasattr("shape_keys")?
        && let Some(keys) = owner.opt("shape_keys")?
    {
        total += describe_channels(&keys, &mut lines)?;
    }
    if total == 0 {
        return Ok(Reply::text(format!(
            "{} has no keyframes.",
            fmt_value(&target)
        )));
    }
    let scene = bpy(py)?.path("context.scene")?;
    lines.push(format!(
        "scene frames {}-{}, current {}",
        scene.i("frame_start")?,
        scene.i("frame_end")?,
        scene.i("frame_current")?
    ));
    Ok(Reply::text(lines.join("\n")))
}

fn key(py: Python<'_>, a: &AnimateArgs) -> OpResult {
    let target = need_target(py, a)?;
    if a.keys
        .iter()
        .any(|k| k.index.is_some_and(|i| i >= 0) && k.value.as_ref().is_some_and(|v| v.is_array()))
    {
        return Err(invalid(
            "An indexed key needs a scalar value. Omit index to key the whole array.",
        ));
    }
    if a.keys.is_empty() {
        return Err(invalid(
            "key needs keys: [{\"path\": \"location\", \"frame\": 1, \"value\": [0, 0, 0]}, ...]",
        ));
    }
    let mut touched = Vec::new();
    for k in &a.keys {
        let (id, path) = owner_of(&target, &k.path)?;
        if let Some(value) = &k.value {
            let (head, last) = split_path(&path);
            let owner = match head {
                Some(h) => resolve(&id, h)?,
                None => id.clone(),
            };
            match k.index {
                Some(i) if i >= 0 && !value.is_array() => {
                    let array = if last.starts_with('[') {
                        resolve(&id, &path)?
                    } else {
                        owner.getattr(last).map_err(|e| {
                            invalid(format!("no property '{path}': {}", describe(py, &e)))
                        })?
                    };
                    array.set_item(i, json_to_py(py, value)?).map_err(|e| {
                        invalid(format!(
                            "cannot set {path}[{i}] to {value}: {}",
                            describe(py, &e)
                        ))
                    })?;
                }
                _ => assign(py, &owner, last, value)?,
            }
        }
        let kw = kwargs!(py, "data_path" => path.as_str(), "frame" => k.frame);
        if let Some(i) = k.index {
            kw.set_item("index", i)?;
        }
        let ok = id
            .call_method("keyframe_insert", (), Some(&kw))
            .map_err(|e| invalid(format!("cannot key '{}': {}", k.path, describe(py, &e))))?;
        if !ok.is_truthy()? {
            return Err(invalid(format!("'{}' could not be keyed", k.path)));
        }
        touched.push((id, path, k));
    }
    if let Some(interp) = &a.interpolation {
        let interp = interp.trim().to_uppercase();
        let mut ids: Vec<Obj<'_>> = Vec::new();
        for (id, _, _) in &touched {
            if !ids.iter().any(|x| x.is(id)) {
                ids.push(id.clone());
            }
        }
        for id in ids {
            for (_, fc) in channels(&id)? {
                let path = fc.string("data_path")?;
                let index = fc.i("array_index")?;
                let frames: Vec<f64> = touched
                    .iter()
                    .filter(|(tid, p, key)| {
                        tid.is(&id)
                            && *p == path
                            && key.index.is_none_or(|i| i == -1 || i64::from(i) == index)
                    })
                    .map(|(_, _, key)| key.frame)
                    .collect();
                if frames.is_empty() {
                    continue;
                }
                for kp in fc.g("keyframe_points")?.each()? {
                    let at: f64 = kp.g("co")?.get_item(0)?.extract()?;
                    if frames
                        .iter()
                        .any(|f| (f64::from(*f as f32) - at).abs() < 1e-3)
                    {
                        kp.setattr("interpolation", interp.as_str()).map_err(|e| {
                            invalid(format!(
                                "unknown interpolation '{interp}' ({}); use BEZIER, LINEAR or CONSTANT",
                                describe(py, &e)
                            ))
                        })?;
                    }
                }
                let _ = fc.call_method0("update");
            }
        }
    }
    crate::ops::util::update(py);
    let mut lines = vec![format!("Inserted {} keyframe(s).", a.keys.len())];
    describe_channels(&target, &mut lines)?;
    if let Ok(Some(data)) = target.opt("data")
        && touched.iter().any(|(id, _, _)| id.is(&data))
    {
        describe_channels(&data, &mut lines)?;
    }
    Ok(Reply::text(lines.join("\n")))
}

fn clear(py: Python<'_>, a: &AnimateArgs) -> OpResult {
    let target = need_target(py, a)?;
    match &a.path {
        Some(path) => {
            let (id, path) = owner_of(&target, path)?;
            let mut removed = 0;
            for (curves, fc) in channels(&id)? {
                if fc.string("data_path")? == path {
                    curves.call_method1("remove", (fc,))?;
                    removed += 1;
                }
            }
            if removed == 0 {
                return Err(invalid(format!(
                    "{} has no keyframes on '{path}'",
                    fmt_value(&id)
                )));
            }
            Ok(Reply::text(format!(
                "Removed {removed} channel(s) of '{path}' from {}.",
                fmt_value(&id)
            )))
        }
        None => {
            if !target.hasattr("animation_data")? {
                return Err(invalid(format!(
                    "{} cannot hold animation",
                    fmt_value(&target)
                )));
            }
            // Keys also live on an object's data and on shape keys.
            let mut blocks = vec![target.clone()];
            if target.hasattr("data")?
                && let Some(data) = target.opt("data")?
            {
                blocks.push(data);
            }
            for i in 0..blocks.len() {
                if blocks[i].hasattr("shape_keys")?
                    && let Some(keys) = blocks[i].opt("shape_keys")?
                {
                    blocks.push(keys);
                }
            }
            for block in blocks {
                if block.hasattr("animation_data")?
                    && let Some(anim) = block.opt("animation_data")?
                {
                    anim.setattr("action", py.None())?;
                    let tracks = anim.g("nla_tracks")?;
                    for track in tracks.each()? {
                        tracks.call_method1("remove", (track,))?;
                    }
                }
            }
            Ok(Reply::text(format!(
                "Removed all animation from {}. Drivers are kept.",
                fmt_value(&target)
            )))
        }
    }
}

fn range(py: Python<'_>, a: &AnimateArgs) -> OpResult {
    let scene = bpy(py)?.path("context.scene")?;
    let start = a
        .frame_start
        .map(i64::from)
        .unwrap_or(scene.i("frame_start")?);
    let end = a.frame_end.map(i64::from).unwrap_or(scene.i("frame_end")?);
    if end < start {
        return Err(invalid(format!(
            "frame_end ({end}) is before frame_start ({start})"
        )));
    }
    // Order matters: Blender clamps each bound against the other.
    if start > scene.i("frame_end")? {
        scene.setattr("frame_end", end)?;
        scene.setattr("frame_start", start)?;
    } else {
        scene.setattr("frame_start", start)?;
        scene.setattr("frame_end", end)?;
    }
    let render = scene.g("render")?;
    if let Some(fps) = a.fps {
        if fps <= 0.0 {
            return Err(invalid("fps must be positive"));
        }
        let whole = fps.ceil().max(1.0);
        render.setattr("fps", whole as i64)?;
        render.setattr("fps_base", whole / fps)?;
    }
    if let Some(f) = a.frame {
        scene.call_method1("frame_set", (f,))?;
    }
    // Blender can clamp the requested bounds.
    let start = scene.i("frame_start")?;
    let end = scene.i("frame_end")?;
    let fps = render.f("fps")? / render.f("fps_base")?;
    Ok(Reply::text(format!(
        "Frames {start}-{end} at {} fps ({} s), current frame {}.",
        num(fps),
        num((end - start + 1) as f64 / fps),
        scene.i("frame_current")?
    )))
}

pub fn run(py: Python<'_>, a: &AnimateArgs) -> OpResult {
    match a.action {
        AnimateAction::Get => get(py, a),
        AnimateAction::Key => key(py, a),
        AnimateAction::Clear => clear(py, a),
        AnimateAction::Range => range(py, a),
        AnimateAction::CameraPath => crate::ops::camera_path::run(py, a),
    }
}
