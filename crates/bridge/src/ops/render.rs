//! Final renders: a still or an animation, from one camera or several
//! (cameras, saved viewpoints), with extra passes, light groups, exposure
//! variants, progress and cancellation between cells and frames. The same
//! code runs inside the editing Blender (action=run) and in background job
//! workers (action=start, see `worker`).

use super::look::eevee_id;
use super::render_passes::{self as passes, Extras};
use super::render_pose as pose;
use crate::error::{OpErr, OpResult, describe, invalid};
use crate::px::{Obj, Px, Saved, bpy};
use crate::transport::Job;
use crate::{ctx, kwargs, lookup, runtime};
use bmcp_proto::files::{self, Part};
use bmcp_proto::render::{self as names, FileFormat, PassSpec};
use bmcp_proto::{Blob, RenderAction, RenderArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

static SERIAL: AtomicU64 = AtomicU64::new(0);

/// Where progress and per-cell results go: the client connection for
/// action=run, stdout lines for a background worker.
pub trait Sink {
    fn progress(&self, fraction: f32, message: String);
    /// A cell changed state (running, then succeeded, skipped or failed).
    fn cell(&self, _event: &Value) {}
    /// Directory for preview PNGs of outputs the server cannot decode.
    fn preview_dir(&self) -> Option<&str> {
        None
    }
}

struct ConnSink<'a>(&'a Job);

impl Sink for ConnSink<'_> {
    fn progress(&self, fraction: f32, message: String) {
        self.0.conn.progress(self.0.id, fraction, message);
    }
}

/// Prefix of the machine-readable lines a background worker prints.
pub const EVENT_PREFIX: &str = "BMCP_EVENT ";

struct PrintSink {
    preview_dir: Option<String>,
}

fn print_event(v: &Value) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{EVENT_PREFIX}{v}");
    let _ = out.flush();
}

impl Sink for PrintSink {
    fn progress(&self, fraction: f32, message: String) {
        print_event(&json!({"event": "progress", "fraction": fraction, "message": message}));
    }
    fn cell(&self, event: &Value) {
        let mut e = event.clone();
        e["event"] = json!("cell");
        print_event(&e);
    }
    fn preview_dir(&self) -> Option<&str> {
        self.preview_dir.as_deref()
    }
}

pub fn run(py: Python<'_>, job: &Job, a: &RenderArgs) -> OpResult {
    match a.action {
        RenderAction::Run => run_with(py, a, &ConnSink(job), pose::Caller::Reply),
        RenderAction::Settings => super::render_cfg::settings(py, a),
        RenderAction::Configure => super::render_cfg::configure(py, a),
        RenderAction::Start => plan(py, a),
        RenderAction::Buffer => super::buffer::run(py, a),
        other => Err(invalid(format!(
            "render action={} is answered by the server, not by Blender",
            serde_json::to_value(other)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default()
        ))),
    }
}

/// Background worker entry: renders what `args_json` (RenderArgs) asks in
/// the file this Blender opened, printing progress and cell events.
pub fn worker(py: Python<'_>, args_json: &str, preview_dir: Option<String>) -> PyResult<()> {
    let a: RenderArgs = serde_json::from_str(args_json).map_err(|e| {
        pyo3::exceptions::PyValueError::new_err(format!("bad render arguments: {e}"))
    })?;
    let sink = PrintSink { preview_dir };
    match run_with(py, &a, &sink, pose::Caller::Worker) {
        Ok(reply) => {
            print_event(&json!({"event": "done", "text": reply.text, "data": reply.data}));
            Ok(())
        }
        Err(e) => {
            let message = e.message(py);
            print_event(&json!({"event": "error", "message": message}));
            Err(pyo3::exceptions::PyRuntimeError::new_err(message))
        }
    }
}

/// Renders with temporary settings, then puts the scene back as it was.
/// Puts temporary settings back when dropped, so a panic inside a render
/// (caught by the runtime) does not leave them in the scene either.
struct Restore<'py> {
    saved: Saved<'py>,
    groups: Vec<(Obj<'py>, Obj<'py>)>,
}

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        std::mem::take(&mut self.saved).restore();
        passes::remove_light_groups(std::mem::take(&mut self.groups));
    }
}

fn run_with(py: Python<'_>, a: &RenderArgs, sink: &dyn Sink, caller: pose::Caller) -> OpResult {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let frame0 = scene.i("frame_current")?;
    let subframe0 = scene.f("frame_subframe")?;
    let frame_kwargs = kwargs!(py, "subframe" => subframe0);
    let ov = ctx::enter(py)?;
    let mut temp = Restore {
        saved: Saved::default(),
        groups: Vec::new(),
    };
    let result = render(
        py,
        sink,
        a,
        caller,
        &scene,
        &mut temp.saved,
        &mut temp.groups,
    );
    drop(temp);
    if scene.i("frame_current").unwrap_or(frame0) != frame0
        || scene.f("frame_subframe").unwrap_or(subframe0) != subframe0
    {
        let _ = scene.call_method("frame_set", (frame0,), Some(&frame_kwargs));
    }
    ov.exit();
    result
}

/// action=start, inside the editing Blender: checks every argument against
/// the scene and returns the cells and outputs a worker will render, and
/// the free space where they go. Nothing is rendered or kept.
fn plan(py: Python<'_>, a: &RenderArgs) -> OpResult {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let mut temp = Restore {
        saved: Saved::default(),
        groups: Vec::new(),
    };
    let result = (|| {
        let p = prepare(
            py,
            a,
            pose::Caller::Plan,
            &scene,
            &mut temp.saved,
            &mut temp.groups,
        )?;
        let render = scene.g("render")?;
        let mut cells = Vec::new();
        for c in &p.cells {
            cells.push(json!({
                "camera": c.name,
                "viewpoint": c.viewpoint.as_ref().map(|(n, _)| n),
                "output": planned_output(&bpy, &render, &p, c)?,
            }));
        }
        let target = p
            .dir
            .clone()
            .or_else(|| p.output.clone())
            .unwrap_or_else(|| std::env::temp_dir().to_string_lossy().into_owned());
        let free = passes::free_bytes(py, &target);
        let text = format!(
            "Planned {} cell(s) with {}{}.",
            cells.len(),
            p.engine,
            if p.passes.is_empty() {
                String::new()
            } else {
                format!(
                    ", passes {}",
                    p.passes
                        .iter()
                        .map(|s| s.name)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        );
        Ok(Reply {
            text,
            data: Some(json!({
                "engine": p.engine,
                "blender": bpy.getattr("app")?.getattr("binary_path")?.extract::<String>()?,
                "cells": cells,
                "output_dir": p.dir,
                "output": p.output,
                "file_format": render.path("image_settings.file_format")?.extract::<String>()?,
                "passes": p.passes.iter().map(|s| s.name).collect::<Vec<_>>(),
                "light_groups": p.light_groups,
                "legend": p.legend,
                "warnings": p.warnings,
                "keyed_pose": p.keyed_pose,
                "disk": {"path": target, "free_bytes": free},
            })),
            blobs: Vec::new(),
        })
    })();
    drop(temp);
    result
}

fn planned_output<'py>(
    bpy: &Obj<'py>,
    render: &Obj<'py>,
    p: &Prepared<'py>,
    c: &Cell<'py>,
) -> Result<Value, OpErr> {
    Ok(if p.movie {
        json!(c.output)
    } else if p.frames.is_some() {
        json!(format!("{}####", c.output))
    } else {
        json!(
            still_output_path(bpy, render, &c.output)?
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| c.output.clone())
        )
    })
}

/// Saves the scene's image settings, then switches them to `fmt`.
/// Remembered in an order that restores the media type before the format.
pub(crate) fn set_format<'py>(
    render: &Obj<'py>,
    saved: &mut Saved<'py>,
    fmt: &FileFormat,
) -> PyResult<()> {
    let image = render.g("image_settings")?;
    let media_ok = !image.hasattr("media_type")? || image.string("media_type")? == fmt.media;
    if image.string("file_format")? == fmt.blender && media_ok {
        return Ok(());
    }
    // The format setter can change these properties. Restore them after
    // restoring the original media type and format.
    for attr in ["color_mode", "color_depth", "views_format", "exr_codec"] {
        if image.hasattr(attr)? {
            saved.remember(&image, attr)?;
        }
    }
    // Formats without a linear colour space report an invalid name.
    let linear = !image.hasattr("has_linear_colorspace")? || image.b("has_linear_colorspace")?;
    if linear && let Ok(colorspace) = image.g("linear_colorspace_settings") {
        saved.remember(&colorspace, "name")?;
    }
    saved.remember(&image, "file_format")?;
    if image.hasattr("media_type")? {
        saved.set(&image, "media_type", fmt.media)?;
    }
    if image.string("file_format")? != fmt.blender {
        image.setattr("file_format", fmt.blender)?;
    }
    if fmt.name == "mp4" {
        let ffmpeg = render.g("ffmpeg")?;
        saved.set(&ffmpeg, "format", "MPEG4")?;
        saved.set(&ffmpeg, "codec", "H264")?;
    }
    Ok(())
}

fn png_format() -> &'static FileFormat {
    names::file_format("png").expect("png is a format")
}

fn set_png<'py>(render: &Obj<'py>, saved: &mut Saved<'py>) -> PyResult<()> {
    set_format(render, saved, png_format())
}

pub(crate) fn still_output_path(
    bpy: &Obj<'_>,
    render: &Obj<'_>,
    path: &str,
) -> PyResult<Option<PathBuf>> {
    // Blender may expand templates or generate a different file for each
    // view. Only report an exact path when we can resolve it.
    if render.b("use_multiview")? || path.contains(['{', '}']) || path.ends_with(['/', '\\']) {
        return Ok(None);
    }
    let absolute: String = bpy.path("path.abspath")?.call1((path,))?.extract()?;
    let expected = render.string("file_extension")?;
    let images = bpy.path("path.extensions_image")?;
    let resolved = names::resolve_still(&absolute, &expected, |ext| {
        images.contains(ext).unwrap_or(false)
    });
    Ok(std::path::absolute(resolved).ok())
}

fn file_stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    Some((meta.len(), meta.modified().ok()?))
}

fn preview<'py>(
    bpy: &Obj<'py>,
    scene: &Obj<'py>,
    render: &Obj<'py>,
    path: &str,
) -> Result<Blob, String> {
    let written = save_preview(bpy, scene, render, path);
    let bytes = written.and_then(|_| {
        std::fs::read(path).map_err(|e| format!("could not read the PNG preview ({e})"))
    });
    let _ = std::fs::remove_file(path);
    Ok(Blob {
        name: "render".into(),
        mime: "image/png".into(),
        bytes: bytes?,
    })
}

/// Saves the render result as an 8-bit PNG, as it looks on screen.
fn save_preview<'py>(
    bpy: &Obj<'py>,
    scene: &Obj<'py>,
    render: &Obj<'py>,
    path: &str,
) -> Result<(), String> {
    let py = bpy.py();
    let mut saved = Saved::default();
    let written = (|| {
        set_png(render, &mut saved)?;
        saved.set(&render.g("image_settings")?, "color_depth", "8")?;
        bpy.path("data.images")?
            .call_method1("get", ("Render Result",))?
            .call_method(
                "save_render",
                (),
                Some(&kwargs!(py, "filepath" => path, "scene" => scene)),
            )
    })();
    saved.restore();
    written.map(|_| ()).map_err(|e| describe(py, &e))
}

/// One camera or viewpoint to render.
pub(crate) struct Cell<'py> {
    /// Position among the cells, as the worker's events number them.
    pub index: usize,
    /// Camera or viewpoint name, as reported.
    pub name: String,
    /// File stem of the cell, unique among the cells.
    pub stem: String,
    pub camera: Option<Obj<'py>>,
    pub viewpoint: Option<(String, Value)>,
    /// Requested output: a file path for a still or movie, a prefix for frames.
    pub output: String,
}

/// Everything checked and set up before the first cell renders.
pub(crate) struct Prepared<'py> {
    /// The requested output, made absolute when it was blend-relative.
    pub output: Option<String>,
    pub engine: String,
    pub passes: Vec<&'static PassSpec>,
    pub cells: Vec<Cell<'py>>,
    /// Output directory when rendering several cells.
    pub dir: Option<String>,
    pub light_groups: Vec<String>,
    pub legend: Value,
    pub extras: Extras,
    pub frames: Option<[i32; 3]>,
    pub movie: bool,
    /// Explicit resolution, re-applied after a viewpoint sets its own.
    pub resolution: Option<[u32; 2]>,
    /// What could not be done as asked (a pass this Blender does not have).
    pub warnings: Vec<String>,
    /// Animated properties compared with their keys (render_pose).
    pub keyed_pose: Option<Value>,
}

fn upper(s: &str) -> String {
    s.trim().to_uppercase()
}

/// Unkeyed changes compared with their keys. A failure here is said and does
/// not stop the render.
fn keyed_pose(a: &RenderArgs, scene: &Obj<'_>, caller: pose::Caller) -> pose::Scan {
    let ask = pose::Ask {
        // A range wins over frame, as render() sets it.
        frames: match (a.frame, a.frames) {
            (_, Some(range)) => pose::Frames::Range(range),
            (Some(f), None) => pose::Frames::Still(f),
            (None, None) => pose::Frames::Current,
        },
        skip_existing: a.skip_existing,
        job: caller == pose::Caller::Plan,
    };
    // Viewpoints detach their camera's keys: those are not compared.
    let detached: Vec<String> = passes::viewpoints(scene, &a.viewpoints)
        .unwrap_or_default()
        .iter()
        .filter_map(|(_, vp)| vp["camera"].as_str().map(String::from))
        .collect();
    pose::scan(scene, ask, &detached).unwrap_or_else(|e| pose::Scan {
        data: None,
        warnings: vec![format!(
            "could not check for unkeyed changes that the keys replace ({e}); the render is not affected"
        )],
    })
}

/// Validates every argument against the scene and applies the temporary
/// settings (recorded in `saved`, light groups in `groups`).
fn prepare<'py>(
    py: Python<'py>,
    a: &RenderArgs,
    caller: pose::Caller,
    scene: &Obj<'py>,
    saved: &mut Saved<'py>,
    groups: &mut Vec<(Obj<'py>, Obj<'py>)>,
) -> Result<Prepared<'py>, OpErr> {
    let render = scene.g("render")?;
    if let Some(frames) = a.frames {
        names::check_frames(frames).map_err(invalid)?;
    }
    // Before any temporary setting: unkeyed changes the keys will replace in
    // the frames this renders.
    let keyed = if caller == pose::Caller::Worker {
        // Compared when the job was planned.
        pose::Scan::default()
    } else {
        keyed_pose(a, scene, caller)
    };
    // The comparison turns any error into a warning, a cancel included.
    if runtime::cancelled() {
        return Err(pyo3::exceptions::PyKeyboardInterrupt::new_err("cancelled").into());
    }
    if let Some(engine) = &a.engine {
        let id = match upper(engine).as_str() {
            "EEVEE" | "BLENDER_EEVEE" | "BLENDER_EEVEE_NEXT" => eevee_id(&render).to_string(),
            "WORKBENCH" => "BLENDER_WORKBENCH".to_string(),
            other => other.to_string(),
        };
        saved.set(&render, "engine", id).map_err(|_| {
            invalid(format!(
                "unknown render engine '{engine}' (CYCLES, EEVEE, WORKBENCH)"
            ))
        })?;
    }
    let engine = render.string("engine")?;
    let cycles = engine == "CYCLES";
    // Blend-relative paths (//) resolve against this file here, not against
    // a worker's snapshot; other relative paths against this process's
    // directory, so that planning and the worker write to the same place.
    let output: Option<String> = match &a.output {
        Some(o) if o.starts_with("//") => Some(
            bpy(py)?
                .path("path.abspath")?
                .call1((o.as_str(),))?
                .extract::<String>()?
                .replace('\\', "/"),
        ),
        Some(o) => Some(files::absolute_output(o)),
        None => None,
    };
    let need_cycles = |what: &str| -> Result<(), OpErr> {
        if cycles {
            Ok(())
        } else {
            Err(invalid(format!(
                "{what} needs the CYCLES engine (the engine is {engine}); add engine=\"CYCLES\" or leave {what} out"
            )))
        }
    };
    if let Some(samples) = a.samples {
        if cycles {
            saved.set(&scene.g("cycles")?, "samples", samples)?;
        } else if let Ok(eevee) = scene.g("eevee") {
            saved.try_set(&eevee, "taa_render_samples", samples);
        }
    }
    if let Some(device) = &a.device {
        need_cycles("device")?;
        passes::set_device(py, scene, &upper(device), saved)?;
    }
    if let Some(limit) = a.time_limit {
        need_cycles("time_limit")?;
        if !limit.is_finite() || limit < 0.0 {
            return Err(invalid("time_limit must be 0 (no limit) or more seconds"));
        }
        saved.set(&scene.g("cycles")?, "time_limit", limit)?;
    }
    if let Some(denoise) = a.denoise {
        need_cycles("denoise")?;
        saved.set(&scene.g("cycles")?, "use_denoising", denoise)?;
    }
    if let Some([w, h]) = a.resolution {
        saved.set(&render, "resolution_x", w.max(4))?;
        saved.set(&render, "resolution_y", h.max(4))?;
        saved.set(&render, "resolution_percentage", 100)?;
    }
    if let Some([x0, y0, x1, y1]) = a.region {
        let inside = [x0, y0, x1, y1]
            .iter()
            .all(|v| v.is_finite() && (0.0..=1.0).contains(v));
        if !inside || x1 <= x0 || y1 <= y0 {
            return Err(invalid(
                "region must be [x0, y0, x1, y1] within 0..1 (top-left origin) with x1 > x0 and y1 > y0",
            ));
        }
        saved.set(&render, "use_border", true)?;
        saved.set(&render, "border_min_x", x0)?;
        saved.set(&render, "border_max_x", x1)?;
        saved.set(&render, "border_min_y", 1.0 - y1)?;
        saved.set(&render, "border_max_y", 1.0 - y0)?;
    }
    if let Some(crop) = a.crop_to_region {
        saved.set(&render, "use_crop_to_border", crop)?;
    }

    // Formats: the main output, then how passes are written.
    let requested = a
        .file_format
        .as_deref()
        .map(names::file_format)
        .transpose()
        .map_err(invalid)?;
    let (pass_list, lg_pass) = names::resolve_passes(&a.passes, &engine).map_err(invalid)?;
    let lg_mode = a.light_groups.as_deref().map(|m| m.trim().to_lowercase());
    if let Some(mode) = &lg_mode {
        if !matches!(mode.as_str(), "per_light" | "per_collection") {
            return Err(invalid(format!(
                "unknown light_groups '{mode}' (per_light, per_collection)"
            )));
        }
        need_cycles("light_groups")?;
    }
    let any_passes = !pass_list.is_empty() || lg_pass || lg_mode.is_some();
    let pass_png = match a.pass_format.as_deref().map(|f| f.trim().to_lowercase()) {
        None => false,
        Some(f) if f == "png" => true,
        Some(f) if matches!(f.as_str(), "exr_multilayer" | "exr" | "multilayer") => false,
        Some(f) => {
            return Err(invalid(format!(
                "unknown pass_format '{f}' (exr_multilayer, png)"
            )));
        }
    };
    let movie = requested.is_some_and(|f| f.name == "mp4");
    if movie {
        if a.frames.is_none() {
            return Err(invalid(
                "file_format=mp4 is for animations: give frames [start, end, step], or use png/jpeg for a still",
            ));
        }
        if any_passes {
            return Err(invalid(
                "passes need an image format (png, exr_multilayer, ...): an mp4 holds only the beauty",
            ));
        }
        if !a.exposures.is_empty() {
            return Err(invalid(
                "exposures are saved from stills or frames, not from an mp4",
            ));
        }
    }
    let multilayer = names::file_format("exr_multilayer").expect("format");
    // The passes EXR is the output itself unless the output path asks for
    // another format: then it goes next to it as <stem>_passes.exr.
    let exr_output = output.as_deref().is_none_or(|o| {
        names::strip_ext(o).len() == o.len() || o.to_ascii_lowercase().ends_with(".exr")
    });
    let main_format = match requested {
        Some(f) => Some(f),
        None if any_passes && !pass_png && exr_output => Some(multilayer),
        None if output.is_none() => Some(png_format()),
        None => None,
    };
    if let Some(f) = main_format {
        set_format(&render, saved, f)?;
    }
    let image = render.g("image_settings")?;
    let current = names::format_from_blender(&image.string("file_format")?);
    if let Some(depth) = a.color_depth {
        match current {
            Some(f) => names::check_depth(f, depth).map_err(invalid)?,
            None if ![8u8, 16, 32].contains(&depth) => {
                return Err(invalid("color_depth must be 8, 16 or 32"));
            }
            None => {}
        }
        saved
            .set(&image, "color_depth", depth.to_string())
            .map_err(|_| {
                invalid(format!(
                    "color_depth {depth} is not available for {}",
                    image.string("file_format").unwrap_or_default()
                ))
            })?;
    } else if any_passes && current == Some(multilayer) {
        // Depth, positions and cryptomatte ids need full floats.
        saved.set(&image, "color_depth", "32")?;
    }

    // Passes on every view layer that renders.
    let layers = passes::rendered_layers(scene)?;
    if layers.is_empty() {
        return Err(invalid(
            "no view layer is enabled for rendering (scene view_layer_action=list shows them)",
        ));
    }
    let mut warnings: Vec<String> = keyed.warnings;
    let mut available: Vec<&'static PassSpec> = Vec::new();
    for spec in pass_list {
        let (prop, _) = spec.for_engine(&engine).expect("resolved for the engine");
        let mut found = true;
        for vl in &layers {
            let (target, attr) = match prop.strip_prefix("cycles.") {
                Some(rest) => (vl.g("cycles")?, rest),
                None => (vl.clone(), prop),
            };
            // A Blender version without the property cannot render the pass.
            if target.hasattr(attr)? {
                saved.set(&target, attr, true)?;
            } else {
                found = false;
            }
        }
        if found {
            available.push(spec);
        } else {
            warnings.push(format!(
                "pass {}: this Blender has no view layer property {prop}, so it is not rendered",
                spec.name
            ));
        }
    }
    let pass_list = available;
    let mut light_groups = Vec::new();
    if let Some(mode) = &lg_mode {
        light_groups = passes::make_light_groups(py, scene, &layers, mode, saved, groups)?;
    }
    if lg_pass || lg_mode.is_some() {
        for vl in &layers {
            for lg in vl.g("lightgroups")?.each()? {
                let name = lg.string("name")?;
                if !light_groups.contains(&name) {
                    light_groups.push(name);
                }
            }
        }
        if light_groups.is_empty() {
            return Err(invalid(
                "pass light_groups: the view layers have no light groups; add light_groups=\"per_light\" or \"per_collection\"",
            ));
        }
    }
    let legend = match a.index_passes.as_deref().map(|s| s.trim().to_lowercase()) {
        Some(mode) if mode == "auto" => passes::assign_indices(py, scene, saved)?,
        Some(mode) => {
            return Err(invalid(format!("unknown index_passes '{mode}' (auto)")));
        }
        None if pass_list.iter().any(|p| p.kind == names::PassKind::Index) => {
            passes::existing_indices(scene)?
        }
        None => json!({}),
    };

    let extras = passes::extras(
        &render,
        &engine,
        &pass_list,
        pass_png,
        any_passes && !pass_png && current != Some(multilayer),
        &light_groups,
        &layers,
        &a.exposures,
        a.color_depth,
        current,
        scene,
    )?;

    // Cells: cameras, then viewpoints; or the one scene camera.
    let mut cells = Vec::new();
    if (!a.cameras.is_empty() || !a.viewpoints.is_empty()) && a.camera.is_some() {
        return Err(invalid(
            "give camera (one) or cameras/viewpoints (several), not both",
        ));
    }
    for cam in passes::cameras(py, scene, &a.cameras)? {
        cells.push(Cell {
            index: cells.len(),
            name: cam.string("name")?,
            stem: String::new(),
            camera: Some(cam),
            viewpoint: None,
            output: String::new(),
        });
    }
    for (name, vp) in passes::viewpoints(scene, &a.viewpoints)? {
        cells.push(Cell {
            index: cells.len(),
            name: name.clone(),
            stem: String::new(),
            camera: None,
            viewpoint: Some((name, vp)),
            output: String::new(),
        });
    }
    let multi = !cells.is_empty();
    if !multi {
        if let Some(cam) = &a.camera {
            let cam = lookup::object(py, cam)?;
            if cam.string("type")? != "CAMERA" {
                return Err(invalid(format!(
                    "'{}' is not a camera",
                    cam.string("name")?
                )));
            }
            saved.set(scene, "camera", &cam)?;
        }
        let camera = scene.g("camera")?;
        if camera.is_none() {
            return Err(invalid("the scene has no camera to render from"));
        }
        cells.push(Cell {
            index: 0,
            name: camera.string("name")?,
            stem: String::new(),
            camera: None,
            viewpoint: None,
            output: String::new(),
        });
    }

    // Outputs.
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let ext = if movie {
        ".mp4".to_string()
    } else {
        render.string("file_extension")?
    };
    let mut dir = None;
    if multi {
        let d = match &output {
            Some(o) if names::strip_ext(o).len() != o.len() => {
                return Err(invalid(format!(
                    "with cameras or viewpoints, output is a directory (one file per camera), not a file: {o}"
                )));
            }
            Some(o) => o.clone(),
            None => std::env::temp_dir()
                .join(format!("bmcp_render_{}_{serial}", std::process::id()))
                .to_string_lossy()
                .replace('\\', "/"),
        };
        let stems = names::cell_stems(
            &cells.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
            &extras.suffixes(),
        );
        for (cell, stem) in cells.iter_mut().zip(stems) {
            cell.output = if a.frames.is_some() && !movie {
                names::join(&d, &format!("{stem}_"))
            } else {
                names::cell_output(&d, &stem, &ext)
            };
            cell.stem = stem;
        }
        dir = Some(d);
    } else {
        cells[0].stem = names::sanitize(&cells[0].name);
        let temp = |tag: &str, ext: &str| {
            std::env::temp_dir()
                .join(format!("bmcp_{tag}_{}_{serial}{ext}", std::process::id()))
                .to_string_lossy()
                .replace('\\', "/")
        };
        cells[0].output = match (&output, a.frames.is_some(), movie) {
            // A prefix for frames: an image extension on it is dropped.
            (Some(o), true, false) => names::strip_ext(o).to_string(),
            (Some(o), _, _) => o.clone(),
            (None, true, true) => temp("anim", ".mp4"),
            (None, true, false) => temp("anim", "_"),
            (None, false, _) => temp("render", ".png"),
        };
    }

    Ok(Prepared {
        output,
        engine,
        passes: pass_list,
        cells,
        dir,
        light_groups,
        legend,
        extras,
        frames: a.frames,
        movie,
        resolution: a.resolution,
        warnings,
        keyed_pose: keyed.data,
    })
}

/// Points the scene at a cell's camera or viewpoint; everything it changes
/// is restored with the rest of the render's temporary settings.
fn enter_cell<'py>(
    py: Python<'py>,
    scene: &Obj<'py>,
    p: &Prepared<'py>,
    cell: &Cell<'py>,
    saved: &mut Saved<'py>,
) -> Result<Vec<String>, OpErr> {
    let mut skipped = Vec::new();
    if let Some(cam) = &cell.camera {
        saved.set(scene, "camera", cam)?;
    }
    if let Some((_, vp)) = &cell.viewpoint {
        skipped = passes::apply_viewpoint(py, scene, vp, saved)?;
        if let Some([w, h]) = p.resolution {
            let render = scene.g("render")?;
            saved.set(&render, "resolution_x", w.max(4))?;
            saved.set(&render, "resolution_y", h.max(4))?;
            saved.set(&render, "resolution_percentage", 100)?;
        }
    }
    if scene.g("camera")?.is_none() {
        return Err(invalid("the scene has no camera to render from"));
    }
    Ok(skipped)
}

fn canvas(render: &Obj<'_>) -> PyResult<[i64; 2]> {
    let pct = render.i("resolution_percentage")?;
    Ok([
        render.i("resolution_x")? * pct / 100,
        render.i("resolution_y")? * pct / 100,
    ])
}

/// The pixel size an output must have, when it is the whole canvas.
fn expected_size(render: &Obj<'_>) -> PyResult<Option<[u32; 2]>> {
    if render.b("use_border")? && render.b("use_crop_to_border")? {
        return Ok(None);
    }
    let [w, h] = canvas(render)?;
    Ok(Some([w as u32, h as u32]))
}

fn render<'py>(
    py: Python<'py>,
    sink: &dyn Sink,
    a: &RenderArgs,
    caller: pose::Caller,
    scene: &Obj<'py>,
    saved: &mut Saved<'py>,
    groups: &mut Vec<(Obj<'py>, Obj<'py>)>,
) -> OpResult {
    let bpy = bpy(py)?;
    let render = scene.g("render")?;
    let p = prepare(py, a, caller, scene, saved, groups)?;
    if let Some(f) = a.frame {
        scene.call_method1("frame_set", (f,))?;
    }
    if let Some(dir) = &p.dir {
        std::fs::create_dir_all(dir)
            .map_err(|e| invalid(format!("could not create the output directory {dir}: {e}")))?;
    }
    saved.set(&render, "use_file_extension", true)?;
    saved.remember(&render, "filepath")?;
    let started = Instant::now();
    let multi = p.dir.is_some();
    let total = p.cells.len();
    let mut cell_results = Vec::new();
    let mut blobs = Vec::new();
    let mut notes = Vec::new();
    let mut warnings = p.warnings.clone();
    let mut text = String::new();
    let mut data = json!({});
    let mut last_frame = None;
    for (i, cell) in p.cells.iter().enumerate() {
        if runtime::cancelled() {
            break;
        }
        if multi {
            sink.progress(
                i as f32 / total as f32,
                format!("{} ({}/{total})", cell.name, i + 1),
            );
        }
        let cell_started = Instant::now();
        let mut record = json!({
            "camera": cell.name,
            "viewpoint": cell.viewpoint.as_ref().map(|(n, _)| n),
        });
        sink.cell(&json!({"index": i, "camera": cell.name, "state": "running"}));
        let attempt = (|| -> Result<(Outcome, [i64; 2]), OpErr> {
            let skipped = enter_cell(py, scene, &p, cell, saved)?;
            if !skipped.is_empty() {
                warnings.push(format!(
                    "viewpoint {}: could not restore {}",
                    cell.name,
                    skipped.join(", ")
                ));
            }
            let size = canvas(&render)?;
            record["scene_camera"] = json!(scene.g("camera")?.string("name")?);
            let outcome = if p.movie {
                render_movie(py, &bpy, scene, &render, &p, cell, a.skip_existing)
            } else if let Some(frames) = p.frames {
                render_frames(
                    py,
                    &bpy,
                    scene,
                    &render,
                    &p,
                    cell,
                    frames,
                    a.skip_existing,
                    sink,
                    multi,
                )
            } else {
                render_still(py, &bpy, scene, &render, &p, cell, a.skip_existing, sink)
            }?;
            Ok((outcome, size))
        })();
        let (outcome, [w, h]) = match attempt {
            Ok(o) => o,
            Err(e) if multi => {
                // One failed camera does not stop the others.
                let message = e.message(py);
                files::remove_parts(&cell.output);
                record["state"] = json!("failed");
                record["error"] = json!(message);
                record["elapsed_s"] = json!(round2(cell_started.elapsed().as_secs_f64()));
                sink.cell(
                    &json!({"index": i, "camera": cell.name, "state": "failed", "error": message}),
                );
                notes.push(format!("{}: {message}", cell.name));
                cell_results.push(record);
                continue;
            }
            Err(e) => return Err(e),
        };
        if let Value::Object(fields) = &outcome.record {
            for (k, v) in fields {
                record[k] = v.clone();
            }
        }
        record["canvas_size"] = json!([w, h]);
        record["elapsed_s"] = json!(round2(cell_started.elapsed().as_secs_f64()));
        if !outcome.warnings.is_empty() {
            record["warnings"] = json!(outcome.warnings);
            let from = if multi {
                format!("{}: ", cell.name)
            } else {
                String::new()
            };
            for w in &outcome.warnings {
                let w = format!("{from}{w}");
                if !warnings.contains(&w) {
                    warnings.push(w);
                }
            }
        }
        last_frame = outcome.last_frame.or(last_frame);
        let mut event = record.clone();
        event["index"] = json!(i);
        sink.cell(&event);
        if !multi {
            text = outcome.text;
            data = outcome.data;
        }
        if a.preview_size != Some(0)
            && outcome.rendered
            && !runtime::cancelled()
            && blobs.len() < 16
        {
            let temp = std::env::temp_dir()
                .join(format!(
                    "bmcp_preview_{}_{}.png",
                    std::process::id(),
                    SERIAL.fetch_add(1, Ordering::Relaxed)
                ))
                .to_string_lossy()
                .replace('\\', "/");
            match preview(&bpy, scene, &render, &temp) {
                Ok(mut blob) => {
                    blob.name = cell.name.clone();
                    blobs.push(blob);
                }
                Err(error) => notes.push(format!("preview unavailable: {error}")),
            }
        }
        cell_results.push(record);
    }

    // Cells a cancel kept from starting are reported, not left out.
    for cell in p.cells.iter().skip(cell_results.len()) {
        cell_results.push(json!({
            "camera": cell.name,
            "viewpoint": cell.viewpoint.as_ref().map(|(n, _)| n),
            "state": "cancelled",
        }));
    }
    let engine = &p.engine;
    if multi {
        let count = |state: &str| cell_results.iter().filter(|c| c["state"] == state).count();
        text = format!(
            "Rendered {} of {} cell(s) with {engine} in {:.1} s to {}/",
            count("succeeded"),
            total,
            started.elapsed().as_secs_f64(),
            p.dir.as_deref().unwrap_or("")
        );
        let skipped = count("skipped");
        if skipped > 0 {
            text.push_str(&format!(" ({skipped} skipped: verified output exists)"));
        }
        let failed = count("failed");
        if failed > 0 {
            text.push_str(&format!(" ({failed} failed)"));
        }
        let cancelled = count("cancelled");
        if cancelled > 0 {
            text.push_str(&format!(" ({cancelled} cancelled)"));
        }
        let [w, h] = canvas(&render)?;
        data = json!({
            "engine": engine,
            "canvas_size": [w, h],
            "file_format": render.path("image_settings.file_format")?.extract::<String>()?,
            "output_dir": p.dir,
        });
        for c in &cell_results {
            text.push_str(&format!(
                "\n  {}: {}{}",
                c["camera"].as_str().unwrap_or("?"),
                c["state"].as_str().unwrap_or("?"),
                c["output"]
                    .as_str()
                    .map(|o| format!(" -> {o}"))
                    .unwrap_or_default()
            ));
        }
    }
    data["cells"] = json!(cell_results);
    if let Some(keyed) = &p.keyed_pose {
        data["keyed_pose"] = keyed.clone();
    }
    if !p.passes.is_empty() {
        data["passes"] = json!(p.passes.iter().map(|s| s.name).collect::<Vec<_>>());
        data["pass_format"] = json!(if p.extras.pass_png {
            "png"
        } else {
            "exr_multilayer"
        });
    }
    if !p.light_groups.is_empty() {
        data["light_groups"] = json!(p.light_groups);
    }
    if p.legend.as_object().is_some_and(|m| !m.is_empty()) {
        data["legend"] = p.legend.clone();
        if let Some(m) = p.legend.as_object() {
            for (pass, ids) in m {
                let n = ids.as_object().map_or(0, |o| o.len());
                text.push_str(&format!("\nlegend {pass}: {n} id(s)"));
            }
        }
    }
    if !p.extras.exposures.is_empty() {
        data["exposures"] = json!(p.extras.exposures);
    }
    if !notes.is_empty() {
        text.push_str(&format!("\nNotes: {}", notes.join("; ")));
    }
    if !warnings.is_empty() {
        text.push_str(&format!("\nWarnings: {}", warnings.join("; ")));
        data["warnings"] = json!(warnings);
    }
    data["last_frame"] = json!(last_frame);
    data["elapsed_s"] = json!(started.elapsed().as_secs_f64());
    Ok(Reply {
        text,
        data: Some(data),
        blobs,
    })
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// What one cell produced.
struct Outcome {
    /// Fields merged into the cell's record.
    record: Value,
    /// Reply text and data when only one cell renders (the legacy reply).
    text: String,
    data: Value,
    last_frame: Option<i32>,
    /// A fresh render result exists (for the preview).
    rendered: bool,
    /// What could not be done as asked (a pass the render result lacks).
    warnings: Vec<String>,
}

/// Renders through a temporary name. Blender gets the complete name of the
/// part file (`use_file_extension` off, so it cannot swap an extension),
/// and the file takes its final name only when the render has finished: a
/// final name never holds a half-written image, and what a killed render
/// leaves behind is recognizable. Without a known final path (templates,
/// multiview) Blender names the file. `run` tells whether Blender finished.
fn render_into<'py>(
    render: &Obj<'py>,
    expected: Option<&Path>,
    requested: &str,
    run: impl FnOnce() -> Result<bool, OpErr>,
) -> Result<bool, OpErr> {
    let part = expected.map(Part::new);
    let mut local = Saved::default();
    let result = (|| -> Result<bool, OpErr> {
        match &part {
            Some(p) => {
                local.set(render, "use_file_extension", false)?;
                render.setattr("filepath", p.path().to_string_lossy().replace('\\', "/"))?;
            }
            None => render.setattr("filepath", requested)?,
        }
        run()
    })();
    local.restore();
    let finished = result?;
    if finished
        && let Some(p) = part
        && p.path().is_file()
    {
        p.commit().map_err(invalid)?;
    }
    Ok(finished)
}

/// True when the beauty itself is a multilayer EXR holding the passes.
fn passes_in_beauty(p: &Prepared<'_>, format: Option<&FileFormat>) -> bool {
    !p.extras.pass_png
        && !p.extras.png.is_empty()
        && format.is_some_and(|f| f.name == "exr_multilayer")
}

#[allow(clippy::too_many_arguments)]
fn render_still<'py>(
    py: Python<'py>,
    bpy: &Obj<'py>,
    scene: &Obj<'py>,
    render: &Obj<'py>,
    p: &Prepared<'py>,
    cell: &Cell<'py>,
    skip_existing: bool,
    sink: &dyn Sink,
) -> Result<Outcome, OpErr> {
    let op = bpy.path("ops.render.render")?;
    let path = &cell.output;
    let expected = still_output_path(bpy, render, path)?;
    let engine = &p.engine;
    let [w, h] = canvas(render)?;
    let mut data = json!({
        "engine": engine,
        "camera": scene.g("camera")?.string("name")?,
        "canvas_size": [w, h],
        "region": region_json(render)?,
        "file_format": render.path("image_settings.file_format")?.extract::<String>()?,
        "requested_output": path,
    });
    let format = names::format_from_blender(
        &render
            .path("image_settings.file_format")?
            .extract::<String>()?,
    );
    if skip_existing
        && let (Some(out), Some(fmt)) = (expected.as_deref(), format)
        && passes::verified(out, fmt, expected_size(render)?).is_ok()
        && p.extras
            .expected_files(&names::strip_ext(&out.to_string_lossy()).replace('\\', "/"))
            .iter()
            .all(|(f, fmt)| passes::verified(Path::new(f), fmt, None).is_ok())
    {
        let written = out.display().to_string();
        let bytes = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
        let sha = passes::sha256_file(py, out)?;
        let text = format!("Skipped {written}: a verified output exists ({bytes} bytes).");
        data["output"] = json!({"path": written, "size_bytes": bytes});
        data["skipped"] = json!(true);
        return Ok(Outcome {
            record: json!({"state": "skipped", "output": written, "bytes": bytes, "sha256": sha}),
            text,
            data,
            last_frame: None,
            rendered: false,
            warnings: Vec::new(),
        });
    }
    let before = expected.as_deref().and_then(file_stamp);
    let frame = scene.g("frame_current")?.extract::<i32>()?;
    let started = Instant::now();
    let finished = render_into(render, expected.as_deref(), path, || {
        Ok(op
            .call((), Some(&kwargs!(py, "write_still" => true)))?
            .contains("FINISHED")?)
    })?;
    if !finished {
        return Err(invalid("Blender did not finish rendering the frame"));
    }
    let mut text = format!(
        "Rendered frame {frame} with a {w}x{h} canvas using {engine} in {:.1} s.",
        started.elapsed().as_secs_f64()
    );
    let mut record = json!({"state": "succeeded"});
    let mut warnings = Vec::new();
    let output = match expected
        .as_deref()
        .and_then(|path| file_stamp(path).map(|stamp| (path, stamp)))
    {
        Some((out, after)) if Some(after) != before => {
            let written = out.display().to_string();
            text.push_str(&format!(" Saved to {written}."));
            let sha = passes::sha256_file(py, out)?;
            record["output"] = json!(written);
            record["bytes"] = json!(after.0);
            record["sha256"] = json!(sha);
            data["output"] = json!({"path": written, "size_bytes": after.0});
            if passes_in_beauty(p, format) {
                warnings.extend(passes::check_exr_passes(out, &p.extras));
            }
            Some(written)
        }
        _ => {
            text.push_str(&format!(" Could not confirm a new output file for {path}."));
            data["output"] = Value::Null;
            None
        }
    };
    let stem = names::strip_ext(output.as_deref().unwrap_or(path)).replace('\\', "/");
    let (files, extra_notes) = passes::write_extras(py, scene, render, p, &stem)?;
    warnings.extend(extra_notes);
    if !files.is_empty() {
        text.push_str(&format!(" Also wrote {} file(s):", files.len()));
        for f in &files {
            text.push_str(&format!(
                "\n  {} {}",
                f["pass"].as_str().or(f["kind"].as_str()).unwrap_or("file"),
                f["path"].as_str().unwrap_or("")
            ));
            if let (Some(near), Some(far)) = (f["near"].as_f64(), f["far"].as_f64()) {
                text.push_str(&format!(" (near {near:.3}, far {far:.3})"));
            }
        }
        record["files"] = json!(files);
        data["files"] = json!(files);
    }
    if let (Some(dir), Some(fmt)) = (sink.preview_dir(), format)
        && !matches!(fmt.name, "png" | "jpeg")
    {
        let file = names::join(dir, &format!("{}.png", cell.stem));
        if save_preview(bpy, scene, render, &file).is_ok() {
            record["preview"] = json!(file);
        }
    }
    Ok(Outcome {
        record,
        text,
        data,
        last_frame: Some(frame),
        rendered: true,
        warnings,
    })
}

#[allow(clippy::too_many_arguments)]
fn render_frames<'py>(
    py: Python<'py>,
    bpy: &Obj<'py>,
    scene: &Obj<'py>,
    render: &Obj<'py>,
    p: &Prepared<'py>,
    cell: &Cell<'py>,
    [start, end, step]: [i32; 3],
    skip_existing: bool,
    sink: &dyn Sink,
    multi: bool,
) -> Result<Outcome, OpErr> {
    let op = bpy.path("ops.render.render")?;
    let step = step.max(1);
    names::check_frames([start, end, step]).map_err(invalid)?;
    let count = (i64::from(end) - i64::from(start)) / i64::from(step) + 1;
    let prefix = cell.output.clone();
    let format = names::format_from_blender(
        &render
            .path("image_settings.file_format")?
            .extract::<String>()?,
    );
    let [w, h] = canvas(render)?;
    let started = Instant::now();
    let (mut done, mut skipped) = (0i64, 0i64);
    let mut last_frame = None;
    let mut files = Vec::new();
    let mut warnings = Vec::new();
    let mut stopped: Option<String> = None;
    let mut cancelled = false;
    let mut checked = false;
    let progress = |done: i64, f: i32| {
        sink.cell(&json!({
            "index": cell.index, "camera": cell.name, "state": "running",
            "frames_done": done, "frames_total": count,
        }));
        if !multi {
            sink.progress(
                done as f32 / count as f32,
                format!("frame {f} ({done}/{count})"),
            );
        }
    };
    progress(0, start);
    for f in (start..=end).step_by(step as usize) {
        if runtime::cancelled() {
            cancelled = true;
            break;
        }
        scene.call_method1("frame_set", (f,))?;
        let frame_path = format!("{prefix}{f:04}");
        let expected = still_output_path(bpy, render, &frame_path)?;
        let stem = names::strip_ext(
            &expected
                .as_ref()
                .map(|e| e.to_string_lossy().into_owned())
                .unwrap_or_else(|| frame_path.clone()),
        )
        .replace('\\', "/");
        if skip_existing
            && let (Some(out), Some(fmt)) = (expected.as_deref(), format)
            && passes::verified(out, fmt, expected_size(render)?).is_ok()
            && p.extras
                .expected_files(&stem)
                .iter()
                .all(|(f, fmt)| passes::verified(Path::new(f), fmt, None).is_ok())
        {
            skipped += 1;
            done += 1;
            progress(done, f);
            continue;
        }
        let finished = render_into(render, expected.as_deref(), &frame_path, || {
            Ok(op
                .call((), Some(&kwargs!(py, "write_still" => true)))?
                .contains("FINISHED")?)
        })?;
        if !finished {
            stopped = Some(format!("Blender did not finish rendering frame {f}"));
            break;
        }
        done += 1;
        last_frame = Some(f);
        if let Some(out) = expected.as_deref().filter(|o| o.is_file()) {
            files.push(json!({
                "frame": f,
                "path": out.display().to_string(),
                "bytes": std::fs::metadata(out).map(|m| m.len()).unwrap_or(0),
            }));
            if !checked && passes_in_beauty(p, format) {
                warnings.extend(passes::check_exr_passes(out, &p.extras));
                checked = true;
            }
        }
        let (extra, notes) = passes::write_extras(py, scene, render, p, &stem)?;
        for note in notes {
            if !warnings.contains(&note) {
                warnings.push(note);
            }
        }
        files.extend(extra.into_iter().map(|mut e| {
            e["frame"] = json!(f);
            e
        }));
        progress(done, f);
    }
    let engine = &p.engine;
    let mut text = format!(
        "Rendered {done} of {count} frames with a {w}x{h} canvas using {engine} in {:.1} s to {prefix}####.",
        started.elapsed().as_secs_f64()
    );
    if skipped > 0 {
        text.push_str(&format!(
            " {skipped} frame(s) skipped: verified output exists."
        ));
    }
    if done < count {
        text.push_str(" Rendering stopped before all frames finished.");
    }
    let data = json!({
        "engine": engine,
        "camera": scene.g("camera")?.string("name")?,
        "canvas_size": [w, h],
        "region": region_json(render)?,
        "file_format": render.path("image_settings.file_format")?.extract::<String>()?,
        "frames_requested": count,
        "frames_rendered": done,
        "frames_skipped": skipped,
        "output_prefix": prefix,
    });
    let state = if done >= count {
        if skipped == done {
            "skipped"
        } else {
            "succeeded"
        }
    } else if cancelled {
        "cancelled"
    } else {
        "failed"
    };
    let mut record = json!({
        "state": state,
        "output": format!("{prefix}####"),
        "frames_rendered": done - skipped,
        "frames_skipped": skipped,
        "files": files,
    });
    if state == "failed" {
        record["error"] = json!(stopped.unwrap_or_else(|| "rendering stopped early".into()));
    }
    // Formats the server cannot decode get a PNG of the last frame rendered.
    if last_frame.is_some()
        && let (Some(dir), Some(fmt)) = (sink.preview_dir(), format)
        && !matches!(fmt.name, "png" | "jpeg")
    {
        let file = names::join(dir, &format!("{}.png", cell.stem));
        if save_preview(bpy, scene, render, &file).is_ok() {
            record["preview"] = json!(file);
        }
    }
    Ok(Outcome {
        record,
        text,
        data,
        last_frame,
        rendered: last_frame.is_some(),
        warnings,
    })
}

fn render_movie<'py>(
    py: Python<'py>,
    bpy: &Obj<'py>,
    scene: &Obj<'py>,
    render: &Obj<'py>,
    p: &Prepared<'py>,
    cell: &Cell<'py>,
    skip_existing: bool,
) -> Result<Outcome, OpErr> {
    let [start, end, step] = p.frames.expect("movies need frames");
    names::check_frames([start, end, step]).map_err(invalid)?;
    // The complete file name: Blender is told not to add an extension or a
    // frame range to it.
    let target = std::path::absolute(names::movie_path(&cell.output))
        .map_err(|e| invalid(format!("bad movie path {}: {e}", cell.output)))?;
    let path = target.display().to_string();
    let movie = names::file_format("mp4").expect("format");
    let [w, h] = canvas(render)?;
    let data = |state: &str| -> PyResult<Value> {
        Ok(json!({
            "engine": p.engine,
            "camera": scene.g("camera")?.string("name")?,
            "canvas_size": [w, h],
            "file_format": "FFMPEG",
            "frames_requested": (i64::from(end) - i64::from(start)) / i64::from(step.max(1)) + 1,
            "state": state,
        }))
    };
    if skip_existing && passes::verified(&target, movie, None).is_ok() {
        let bytes = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
        let sha = passes::sha256_file(py, &target)?;
        let mut d = data("skipped")?;
        d["output"] = json!({"path": path, "size_bytes": bytes});
        return Ok(Outcome {
            record: json!({"state": "skipped", "output": path, "bytes": bytes, "sha256": sha}),
            text: format!("Skipped {path}: a verified movie exists ({bytes} bytes)."),
            data: d,
            last_frame: None,
            rendered: false,
            warnings: Vec::new(),
        });
    }
    // The movie writer takes the frame range from the scene.
    let mut local = Saved::default();
    let result = (|| -> Result<Outcome, OpErr> {
        // Remember all three first: setting one can push another.
        for attr in ["frame_end", "frame_start", "frame_step"] {
            local.remember(scene, attr)?;
        }
        scene.setattr("frame_start", start)?;
        scene.setattr("frame_end", end)?;
        scene.setattr("frame_step", step.max(1))?;
        let before = file_stamp(&target);
        let started = Instant::now();
        let op = bpy.path("ops.render.render")?;
        let finished = render_into(render, Some(&target), &path, || {
            Ok(op
                .call((), Some(&kwargs!(py, "animation" => true)))?
                .contains("FINISHED")?)
        })?;
        if !finished {
            return Err(invalid("Blender did not finish rendering the animation"));
        }
        let after = file_stamp(&target);
        let Some(stamp) = after.filter(|a| Some(*a) != before) else {
            return Err(invalid(format!(
                "the movie was not written to {path}; check that this Blender has FFmpeg"
            )));
        };
        let sha = passes::sha256_file(py, &target)?;
        let mut d = data("succeeded")?;
        d["output"] = json!({"path": path, "size_bytes": stamp.0});
        Ok(Outcome {
            record: json!({"state": "succeeded", "output": path, "bytes": stamp.0, "sha256": sha}),
            text: format!(
                "Rendered frames {start}-{end} to the movie {path} ({} bytes) with {} in {:.1} s.",
                stamp.0,
                p.engine,
                started.elapsed().as_secs_f64()
            ),
            data: d,
            last_frame: Some(end),
            rendered: false,
            warnings: Vec::new(),
        })
    })();
    local.restore();
    result
}

fn region_json(render: &Obj<'_>) -> PyResult<Value> {
    Ok(if render.b("use_border")? {
        let (x0, x1) = (render.f("border_min_x")?, render.f("border_max_x")?);
        let (y0, y1) = (render.f("border_min_y")?, render.f("border_max_y")?);
        json!({
            "min": [x0, y0],
            "max": [x1, y1],
            "origin": "bottom_left",
            "units": "normalized",
            "top_left": [x0, 1.0 - y1, x1, 1.0 - y0],
            "crop_to_region": render.b("use_crop_to_border")?,
        })
    } else {
        Value::Null
    })
}

/// A JSON object from pairs, for the small maps built here.
pub(crate) fn object(pairs: impl IntoIterator<Item = (String, Value)>) -> Value {
    Value::Object(pairs.into_iter().collect::<Map<String, Value>>())
}
