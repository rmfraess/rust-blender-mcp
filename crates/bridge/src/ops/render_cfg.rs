//! Render configuration: read what a render would use (render action=settings)
//! and change it from typed fields with a readback (action=configure).
//!
//! Property names differ between Blender versions and engines, so reads take
//! whichever of a known list exist instead of failing on the ones that do not.

use super::look::eevee_id;
use crate::error::{OpErr, OpResult, invalid};
use crate::lookup;
use crate::px::{Obj, Px, bpy, py_to_json};
use crate::rna::{assign, resolve, split_path};
use bmcp_proto::{RenderArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};

/// The groups `settings` can return, in output order.
const GROUPS: &[&str] = &[
    "engine",
    "device",
    "frame",
    "resolution",
    "region",
    "output",
    "sampling",
    "denoise",
    "light_paths",
    "color",
    "passes",
];

const CYCLES_SAMPLING: &[&str] = &[
    "samples",
    "preview_samples",
    "use_adaptive_sampling",
    "adaptive_threshold",
    "adaptive_min_samples",
    "time_limit",
    "seed",
    "use_animated_seed",
    "sampling_pattern",
    "filter_type",
    "filter_width",
    "use_auto_tile",
    "tile_size",
];
const EEVEE_SAMPLING: &[&str] = &[
    "taa_render_samples",
    "taa_samples",
    "use_raytracing",
    "ray_tracing_method",
    "use_shadows",
    "shadow_ray_count",
    "shadow_step_count",
    "volumetric_samples",
];
const CYCLES_DENOISE: &[&str] = &[
    "use_denoising",
    "denoiser",
    "denoising_input_passes",
    "denoising_prefilter",
    "denoising_quality",
    "denoising_use_gpu",
    "use_preview_denoising",
    "preview_denoiser",
];
const CYCLES_PATHS: &[&str] = &[
    "max_bounces",
    "diffuse_bounces",
    "glossy_bounces",
    "transmission_bounces",
    "volume_bounces",
    "transparent_max_bounces",
    "sample_clamp_direct",
    "sample_clamp_indirect",
    "caustics_reflective",
    "caustics_refractive",
    "blur_glossy",
];

/// The named attributes of `owner` that exist, as JSON.
fn grab(owner: &Obj<'_>, names: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for name in names {
        if let Ok(v) = owner.getattr(*name) {
            out.insert((*name).into(), py_to_json(&v));
        }
    }
    out
}

/// Every render engine that can be selected: the built-in ones and any
/// registered by an add-on (Cycles, V-Ray, ...). The engine property's own
/// enum only lists the engines built into Blender itself.
fn engines(bpy: &Obj<'_>, render: &Obj<'_>) -> Vec<String> {
    let mut out: Vec<String> = [eevee_id(render), "BLENDER_WORKBENCH"]
        .map(String::from)
        .into();
    let builtin = render
        .path("bl_rna.properties")
        .and_then(|props| props.get_item("engine"))
        .and_then(|p| p.g("enum_items"))
        .and_then(|items| items.each())
        .unwrap_or_default();
    let registered = bpy
        .path("types.RenderEngine")
        .and_then(|base| base.call_method0("__subclasses__"))
        .and_then(|list| list.each())
        .unwrap_or_default();
    for item in builtin {
        out.extend(item.string("identifier").ok());
    }
    for engine in registered {
        out.extend(engine.string("bl_idname").ok());
    }
    out.sort();
    out.dedup();
    out
}

/// Reads the requested groups of the active scene's render configuration.
fn read(py: Python<'_>, groups: &[&str]) -> Result<(Value, Vec<String>), OpErr> {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let render = scene.g("render")?;
    let engine = render.string("engine")?;
    let cycles = scene.opt("cycles").ok().flatten();
    let eevee = scene.opt("eevee").ok().flatten();
    let want = |g: &str| groups.contains(&g);
    let mut out = Map::new();
    let mut warnings = Vec::new();

    if want("engine") {
        let camera = scene.opt("camera")?.and_then(|c| c.string("name").ok());
        out.insert(
            "engine".into(),
            json!({
                "engine": engine,
                "engines": engines(&bpy, &render),
                "blender": bpy.path("app.version_string")?.extract::<String>()?,
                "camera": camera,
            }),
        );
    }
    if want("device") {
        let mut device = cycles
            .as_ref()
            .map(|c| grab(c, &["device", "feature_set"]))
            .unwrap_or_default();
        let prefs = bpy
            .path("context.preferences.addons")
            .and_then(|addons| addons.call_method1("get", ("cycles",)))
            .ok()
            .filter(|a| !a.is_none())
            .and_then(|a| a.g("preferences").ok());
        if let Some(prefs) = prefs {
            let kind = prefs.string("compute_device_type").unwrap_or_default();
            if let Ok(list) = prefs.g("devices").and_then(|d| d.each()) {
                let devices: Vec<Value> = list
                    .iter()
                    .map(|d| {
                        json!({
                            "name": d.string("name").unwrap_or_default(),
                            "type": d.string("type").unwrap_or_default(),
                            "use": d.b("use").unwrap_or(false),
                        })
                    })
                    .collect();
                device.insert("devices".into(), Value::Array(devices));
            }
            if device.get("device") == Some(&json!("GPU")) && matches!(kind.as_str(), "" | "NONE") {
                warnings.push(
                    "Cycles device is GPU but no compute device type is enabled in the preferences: the render uses the CPU."
                        .to_string(),
                );
            }
            device.insert("compute_device_type".into(), json!(kind));
        }
        out.insert("device".into(), Value::Object(device));
    }
    if want("frame") {
        let mut frame = grab(
            &scene,
            &["frame_current", "frame_start", "frame_end", "frame_step"],
        );
        frame.extend(grab(&render, &["fps", "fps_base"]));
        out.insert("frame".into(), Value::Object(frame));
    }
    if want("resolution") {
        let (x, y, pct) = (
            render.i("resolution_x")?,
            render.i("resolution_y")?,
            render.i("resolution_percentage")?,
        );
        out.insert(
            "resolution".into(),
            json!({
                "x": x, "y": y, "percentage": pct,
                "effective": [x * pct / 100, y * pct / 100],
                "pixel_aspect": [render.f("pixel_aspect_x")?, render.f("pixel_aspect_y")?],
            }),
        );
    }
    if want("region") {
        let on = render.b("use_border")?;
        let (x0, x1) = (render.f("border_min_x")?, render.f("border_max_x")?);
        // Blender's border has a bottom-left origin; the tool speaks top-left.
        let (y0, y1) = (
            1.0 - render.f("border_max_y")?,
            1.0 - render.f("border_min_y")?,
        );
        let rect = [x0, y0, x1, y1].map(|v| (v * 1e4_f64).round() / 1e4);
        out.insert(
            "region".into(),
            json!({
                "enabled": on,
                "rect": rect,
                "crop_to_region": render.b("use_crop_to_border")?,
            }),
        );
    }
    if want("output") {
        let image = render.g("image_settings")?;
        let mut output = grab(
            &render,
            &["filepath", "film_transparent", "use_file_extension"],
        );
        output.extend(grab(
            &image,
            &[
                "file_format",
                "color_mode",
                "color_depth",
                "compression",
                "quality",
            ],
        ));
        out.insert("output".into(), Value::Object(output));
    }
    if want("sampling") {
        let sampling = match engine.as_str() {
            "CYCLES" => cycles.as_ref().map(|c| grab(c, CYCLES_SAMPLING)),
            "BLENDER_WORKBENCH" => scene
                .opt("display")
                .ok()
                .flatten()
                .map(|d| grab(&d, &["render_aa"])),
            _ => eevee.as_ref().map(|e| grab(e, EEVEE_SAMPLING)),
        };
        out.insert(
            "sampling".into(),
            Value::Object(sampling.unwrap_or_default()),
        );
    }
    if want("denoise") {
        let denoise = match (engine.as_str(), cycles.as_ref()) {
            ("CYCLES", Some(c)) => grab(c, CYCLES_DENOISE),
            _ => Map::new(),
        };
        out.insert("denoise".into(), Value::Object(denoise));
    }
    if want("light_paths") {
        let paths = match (engine.as_str(), cycles.as_ref()) {
            ("CYCLES", Some(c)) => grab(c, CYCLES_PATHS),
            _ => Map::new(),
        };
        out.insert("light_paths".into(), Value::Object(paths));
    }
    if want("color") {
        let view = scene.g("view_settings")?;
        let mut color = grab(&view, &["view_transform", "look", "exposure", "gamma"]);
        if let Ok(display) = scene.path("display_settings.display_device") {
            color.insert("display_device".into(), py_to_json(&display));
        }
        out.insert("color".into(), Value::Object(color));
    }
    if want("passes") {
        let mut on: Vec<String> = Vec::new();
        let layer = bpy.path("context.view_layer")?;
        let mut owners = vec![layer.clone()];
        owners.extend(layer.opt("cycles").ok().flatten());
        for owner in owners {
            if let Ok(props) = owner.path("bl_rna.properties").and_then(|p| p.each()) {
                for p in props {
                    let id = p.string("identifier").unwrap_or_default();
                    if id.starts_with("use_pass_") && owner.b(&id).unwrap_or(false) {
                        on.push(id);
                    }
                }
            }
        }
        on.sort();
        on.dedup();
        out.insert("passes".into(), json!(on));
    }
    Ok((Value::Object(out), warnings))
}

fn flatten(prefix: &str, v: &Value, out: &mut Map<String, Value>) {
    match v {
        Value::Object(map) => {
            for (k, child) in map {
                let key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten(&key, child, out);
            }
        }
        _ => {
            out.insert(prefix.to_string(), v.clone());
        }
    }
}

fn lines(v: &Value) -> String {
    let Value::Object(groups) = v else {
        return String::new();
    };
    groups
        .iter()
        .map(|(group, body)| {
            let mut flat = Map::new();
            flatten("", body, &mut flat);
            let items: Vec<String> = flat
                .iter()
                .map(|(k, v)| {
                    let v = match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    if k.is_empty() { v } else { format!("{k}={v}") }
                })
                .collect();
            if items.is_empty() {
                format!("{group}: n/a for this engine")
            } else {
                format!("{group}: {}", items.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn settings(py: Python<'_>, a: &RenderArgs) -> OpResult {
    let groups: Vec<&str> = match &a.fields {
        None => GROUPS.to_vec(),
        Some(names) => {
            let mut picked = Vec::new();
            for name in names {
                match GROUPS.iter().find(|g| g.eq_ignore_ascii_case(name.trim())) {
                    Some(g) => picked.push(*g),
                    None => {
                        return Err(invalid(format!(
                            "unknown settings group '{name}'. Groups: {}",
                            GROUPS.join(", ")
                        )));
                    }
                }
            }
            picked
        }
    };
    let (data, warnings) = read(py, &groups)?;
    let mut text = lines(&data);
    for w in &warnings {
        text.push_str(&format!("\nwarning: {w}"));
    }
    Ok(Reply {
        text,
        data: Some(json!({"settings": data, "warnings": warnings})),
        blobs: Vec::new(),
    })
}

/// A Cycles-only field: applied when the Cycles properties exist, with a
/// warning when another engine is active, reported as unsupported otherwise.
fn cycles_only<'py>(
    cycles: &Option<Obj<'py>>,
    engine: &str,
    field: &str,
    out: &mut Outcome,
) -> Option<Obj<'py>> {
    match cycles {
        None => {
            out.unsupported
                .push(format!("{field}: Cycles is not available in this Blender"));
            None
        }
        Some(c) => {
            if engine != "CYCLES" {
                out.warnings.push(format!(
                    "{field} is stored but has no effect while the engine is {engine}"
                ));
            }
            Some(c.clone())
        }
    }
}

#[derive(Default)]
struct Outcome {
    applied: Vec<Value>,
    unsupported: Vec<String>,
    warnings: Vec<String>,
}

fn same(asked: &Value, got: &Value) -> bool {
    match (asked.as_f64(), got.as_f64()) {
        (Some(x), Some(y)) => (x - y).abs() <= 1e-3 * x.abs().max(1.0),
        _ => asked == got,
    }
}

/// Sets `owner.attr` through the validating writer, reads it back, and notes
/// when Blender kept something other than what was asked.
fn put(
    py: Python<'_>,
    owner: &Obj<'_>,
    attr: &str,
    value: Value,
    field: &str,
    property: &str,
    out: &mut Outcome,
) -> Result<(), OpErr> {
    let old = owner
        .getattr(attr)
        .map(|v| py_to_json(&v))
        .unwrap_or(Value::Null);
    assign(py, owner, attr, &value)?;
    let got = owner
        .getattr(attr)
        .map(|v| py_to_json(&v))
        .unwrap_or(Value::Null);
    if !same(&value, &got) {
        out.warnings
            .push(format!("{field}: asked for {value}, Blender kept {got}"));
    }
    out.applied
        .push(json!({"field": field, "property": property, "from": old, "value": got}));
    Ok(())
}

fn engine_id(bpy: &Obj<'_>, render: &Obj<'_>, name: &str) -> Result<String, OpErr> {
    let wanted = name.trim().to_uppercase();
    let wanted = match wanted.as_str() {
        "EEVEE" | "BLENDER_EEVEE" | "BLENDER_EEVEE_NEXT" => eevee_id(render),
        "WORKBENCH" => "BLENDER_WORKBENCH",
        other => other,
    };
    let available = engines(bpy, render);
    available
        .iter()
        .find(|e| e.eq_ignore_ascii_case(wanted))
        .cloned()
        .ok_or_else(|| {
            invalid(format!(
                "unknown engine '{name}'. Available: {}",
                available.join(", ")
            ))
        })
}

pub fn configure(py: Python<'_>, a: &RenderArgs) -> OpResult {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let render = scene.g("render")?;
    let view = scene.g("view_settings")?;
    let mut out = Outcome::default();
    let mut touched = false;

    if let Some(name) = &a.engine {
        touched = true;
        let id = engine_id(&bpy, &render, name)?;
        put(
            py,
            &render,
            "engine",
            json!(id),
            "engine",
            "scene.render.engine",
            &mut out,
        )?;
    }
    let engine = render.string("engine")?;
    let cycles = scene.opt("cycles").ok().flatten();
    let eevee = scene.opt("eevee").ok().flatten();

    if let Some(device) = &a.device {
        touched = true;
        if let Some(c) = cycles_only(&cycles, &engine, "device", &mut out) {
            put(
                py,
                &c,
                "device",
                json!(device.trim().to_uppercase()),
                "device",
                "scene.cycles.device",
                &mut out,
            )?;
        }
    }
    if let Some([w, h]) = a.resolution {
        touched = true;
        if w < 4 || h < 4 {
            return Err(invalid("resolution must be at least 4x4"));
        }
        put(
            py,
            &render,
            "resolution_x",
            json!(w),
            "resolution",
            "scene.render.resolution_x",
            &mut out,
        )?;
        put(
            py,
            &render,
            "resolution_y",
            json!(h),
            "resolution",
            "scene.render.resolution_y",
            &mut out,
        )?;
    }
    if let Some(pct) = a.percentage {
        touched = true;
        if !(1..=1000).contains(&pct) {
            return Err(invalid("percentage must be between 1 and 1000"));
        }
        put(
            py,
            &render,
            "resolution_percentage",
            json!(pct),
            "percentage",
            "scene.render.resolution_percentage",
            &mut out,
        )?;
    }
    if let Some(name) = &a.camera {
        touched = true;
        let camera = lookup::object(py, name)?;
        if camera.string("type")? != "CAMERA" {
            return Err(invalid(format!(
                "'{name}' is a {}, not a camera",
                camera.string("type")?
            )));
        }
        let old = scene
            .opt("camera")?
            .and_then(|c| c.string("name").ok())
            .map_or(Value::Null, Value::String);
        scene.setattr("camera", camera)?;
        out.applied.push(
            json!({"field": "camera", "property": "scene.camera", "from": old, "value": name}),
        );
    }
    if let Some(n) = a.samples {
        touched = true;
        if n == 0 {
            return Err(invalid("samples must be at least 1"));
        }
        match engine.as_str() {
            "CYCLES" => match &cycles {
                Some(c) => put(
                    py,
                    c,
                    "samples",
                    json!(n),
                    "samples",
                    "scene.cycles.samples",
                    &mut out,
                )?,
                None => out
                    .unsupported
                    .push("samples: Cycles is not available".into()),
            },
            "BLENDER_WORKBENCH" => out.unsupported.push(
                "samples: BLENDER_WORKBENCH has no sample count (see settings display.render_aa)"
                    .into(),
            ),
            _ => match &eevee {
                Some(e) if e.hasattr("taa_render_samples")? => put(
                    py,
                    e,
                    "taa_render_samples",
                    json!(n),
                    "samples",
                    "scene.eevee.taa_render_samples",
                    &mut out,
                )?,
                _ => out
                    .unsupported
                    .push("samples: this EEVEE has no taa_render_samples".into()),
            },
        }
    }
    if let Some(on) = a.denoise {
        touched = true;
        if let Some(c) = cycles_only(&cycles, &engine, "denoise", &mut out) {
            put(
                py,
                &c,
                "use_denoising",
                json!(on),
                "denoise",
                "scene.cycles.use_denoising",
                &mut out,
            )?;
        }
    }
    if let Some(t) = a.adaptive_threshold {
        touched = true;
        if let Some(c) = cycles_only(&cycles, &engine, "adaptive_threshold", &mut out) {
            if !(0.0..=1.0).contains(&t) {
                return Err(invalid(
                    "adaptive_threshold must be between 0 and 1 (0 turns adaptive sampling off)",
                ));
            }
            put(
                py,
                &c,
                "use_adaptive_sampling",
                json!(t > 0.0),
                "adaptive_threshold",
                "scene.cycles.use_adaptive_sampling",
                &mut out,
            )?;
            if t > 0.0 {
                put(
                    py,
                    &c,
                    "adaptive_threshold",
                    json!(t),
                    "adaptive_threshold",
                    "scene.cycles.adaptive_threshold",
                    &mut out,
                )?;
            }
        }
    }
    if let Some(t) = a.time_limit {
        touched = true;
        if let Some(c) = cycles_only(&cycles, &engine, "time_limit", &mut out) {
            if t < 0.0 {
                return Err(invalid(
                    "time_limit is in seconds and cannot be negative (0 = none)",
                ));
            }
            put(
                py,
                &c,
                "time_limit",
                json!(t),
                "time_limit",
                "scene.cycles.time_limit",
                &mut out,
            )?;
        }
    }
    if let Some(n) = a.max_bounces {
        touched = true;
        if let Some(c) = cycles_only(&cycles, &engine, "max_bounces", &mut out) {
            put(
                py,
                &c,
                "max_bounces",
                json!(n),
                "max_bounces",
                "scene.cycles.max_bounces",
                &mut out,
            )?;
        }
    }
    if let Some(on) = a.film_transparent {
        touched = true;
        put(
            py,
            &render,
            "film_transparent",
            json!(on),
            "film_transparent",
            "scene.render.film_transparent",
            &mut out,
        )?;
    }
    if let Some([x0, y0, x1, y1]) = a.region {
        touched = true;
        if [x0, y0, x1, y1]
            .iter()
            .any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
            || x0 >= x1
            || y0 >= y1
        {
            return Err(invalid(
                "region is [x0, y0, x1, y1] in 0..1 from the top-left with x0 < x1 and y0 < y1",
            ));
        }
        let full = x0 <= 0.0 && y0 <= 0.0 && x1 >= 1.0 && y1 >= 1.0;
        put(
            py,
            &render,
            "use_border",
            json!(!full),
            "region",
            "scene.render.use_border",
            &mut out,
        )?;
        if !full {
            for (attr, v) in [
                ("border_min_x", x0),
                ("border_max_x", x1),
                // Blender's border starts at the bottom-left.
                ("border_min_y", 1.0 - y1),
                ("border_max_y", 1.0 - y0),
            ] {
                put(
                    py,
                    &render,
                    attr,
                    json!(v),
                    "region",
                    &format!("scene.render.{attr}"),
                    &mut out,
                )?;
            }
        }
    }
    if let Some(vt) = &a.view_transform {
        touched = true;
        put(
            py,
            &view,
            "view_transform",
            json!(vt),
            "view_transform",
            "scene.view_settings.view_transform",
            &mut out,
        )?;
    }
    if let Some(ev) = a.exposure {
        touched = true;
        put(
            py,
            &view,
            "exposure",
            json!(ev),
            "exposure",
            "scene.view_settings.exposure",
            &mut out,
        )?;
    }
    if let Some([start, end, step]) = a.frames {
        touched = true;
        if start > end || step < 1 {
            return Err(invalid(
                "frames is [start, end, step] with start <= end and step >= 1",
            ));
        }
        put(
            py,
            &scene,
            "frame_start",
            json!(start),
            "frames",
            "scene.frame_start",
            &mut out,
        )?;
        put(
            py,
            &scene,
            "frame_end",
            json!(end),
            "frames",
            "scene.frame_end",
            &mut out,
        )?;
        put(
            py,
            &scene,
            "frame_step",
            json!(step),
            "frames",
            "scene.frame_step",
            &mut out,
        )?;
    }
    if let Some(path) = &a.output {
        touched = true;
        put(
            py,
            &render,
            "filepath",
            json!(path),
            "output",
            "scene.render.filepath",
            &mut out,
        )?;
    }
    if let Some(raw) = &a.settings {
        for (path, value) in raw {
            touched = true;
            let (head, key) = split_path(path);
            let owner = match head {
                Some(h) => resolve(&scene, h)?,
                None => scene.clone(),
            };
            let property = format!("scene.{path}");
            put(py, &owner, key, value.clone(), path, &property, &mut out)?;
        }
    }
    if !touched {
        return Err(invalid(
            "nothing to configure: give engine, device, resolution, percentage, camera, samples, denoise, adaptive_threshold, time_limit, max_bounces, film_transparent, region, view_transform, exposure, frames, output or settings",
        ));
    }

    let (after, mut warnings) = read(py, GROUPS)?;
    warnings.extend(out.warnings);
    let changes: Vec<String> = out
        .applied
        .iter()
        .filter(|item| item["from"] != item["value"])
        .map(|item| {
            format!(
                "  {}: {} -> {}",
                item["property"].as_str().unwrap_or(""),
                item["from"],
                item["value"]
            )
        })
        .collect();
    let mut text = if changes.is_empty() {
        "Render settings already matched; nothing changed.".to_string()
    } else {
        format!("Render settings changed:\n{}", changes.join("\n"))
    };
    for u in &out.unsupported {
        text.push_str(&format!("\nunsupported: {u}"));
    }
    for w in &warnings {
        text.push_str(&format!("\nwarning: {w}"));
    }
    Ok(Reply {
        text,
        data: Some(json!({
            "effective": after,
            "applied": out.applied,
            "unsupported": out.unsupported,
            "warnings": warnings,
            "changed": changes.len(),
        })),
        blobs: Vec::new(),
    })
}
