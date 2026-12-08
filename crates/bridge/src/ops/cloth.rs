//! object action=cloth: Cloth modifier presets, pinning, colliders, a
//! bounded foreground bake and applying one frame's shape.

use super::util::py_helper;
use crate::error::{OpResult, invalid};
use crate::px::{Obj, Px};
use bmcp_proto::{ObjectArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Value, json};
use std::ffi::CStr;

const PY: &CStr = crate::py_source!("cloth.py");

/// Most frames one call simulates, so a bake cannot hold Blender for long.
pub const MAX_FRAMES: i32 = 1000;

pub fn run(py: Python<'_>, a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    let names: Vec<String> = objs
        .iter()
        .map(|o| o.string("name"))
        .collect::<PyResult<_>>()?;
    let colliders: Vec<String> = if a.surface.is_empty() {
        Vec::new()
    } else {
        crate::lookup::objects(py, &a.surface)?
            .iter()
            .map(|o| o.string("name"))
            .collect::<PyResult<_>>()?
    };
    if let Some([s, e]) = a.frames
        && e < s
    {
        return Err(invalid("frames must be [start, end] with end >= start"));
    }
    let done = py_helper(
        py,
        PY,
        "run",
        &json!({
            "objects": names,
            "preset": a.preset,
            "options": a.options,
            "pin": a.pin,
            "colliders": colliders,
            "frames": a.frames,
            "bake": a.bake,
            "apply_at_frame": a.apply_at_frame,
            "max_frames": MAX_FRAMES,
        }),
    )?;
    let mut lines = Vec::new();
    for o in done["objects"].as_array().cloned().unwrap_or_default() {
        let mut line = format!(
            "{}: {} cloth{}, frames {}-{}",
            o["object"].as_str().unwrap_or(""),
            if o["created"] == true {
                "new"
            } else {
                "updated"
            },
            o["preset"]
                .as_str()
                .map(|p| format!(" ({p})"))
                .unwrap_or_default(),
            o["frames"][0],
            o["frames"][1],
        );
        if let Some(p) = o.get("pin") {
            line.push_str(&format!(
                ", {} vertex(es) pinned by group '{}'",
                p["vertices"],
                p["vertex_group"].as_str().unwrap_or("")
            ));
        }
        if let Some(t) = o.get("sim_seconds") {
            line.push_str(&format!(
                ", simulated in {t} s ({})",
                o["cache"].as_str().unwrap_or("").trim_end_matches('.')
            ));
        }
        if let Some(f) = o.get("applied_at_frame") {
            line.push_str(&format!(
                ", shape of frame {f} applied (Z {} -> {}), UV maps {}, materials {}",
                o["rest_z"], o["applied_z"], o["uv_layers"], o["materials"]
            ));
        } else if let Some(z) = o.get("end_z") {
            line.push_str(&format!(
                ", Z {} at rest -> {} at the last frame",
                o["rest_z"], z
            ));
        }
        if let Some(w) = o.get("warnings").and_then(Value::as_array) {
            for w in w {
                line.push_str(&format!(". Warning: {}", w.as_str().unwrap_or("")));
            }
        }
        lines.push(line);
    }
    let colliders = done["colliders"].as_array().cloned().unwrap_or_default();
    if !colliders.is_empty() {
        lines.push(format!(
            "Colliders: {}.",
            colliders
                .iter()
                .map(|c| format!(
                    "{}{}",
                    c["object"].as_str().unwrap_or(""),
                    if c["added"] == true {
                        " (Collision added)"
                    } else {
                        ""
                    }
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(Reply {
        text: lines.join("\n"),
        data: Some(done),
        blobs: Vec::new(),
    })
}
