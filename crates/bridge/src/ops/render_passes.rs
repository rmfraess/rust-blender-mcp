//! The parts of a render around the render itself: view layers, light
//! groups, pass indices, cameras and viewpoints for cells, and the files a
//! cell writes besides its main output (pass PNGs, a passes EXR, exposure
//! variants), each with its size and SHA-256.

use super::render::{Prepared, object, set_format};
use super::util::UsersCollection;
use crate::error::{OpErr, invalid};
use crate::px::{Obj, Px, Saved, bpy};
use crate::{kwargs, lookup};
use bmcp_geom::pixels::{self, Samples};
use bmcp_proto::files::{self, Part};
use bmcp_proto::render::{self as names, FileFormat, PassKind, PassSpec, WantedPass};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use serde_json::{Value, json};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// One pass a cell must have: written as a PNG when `pass_format=png`, and
/// looked for in the render result either way.
pub struct PngPass {
    /// File suffix: the pass name, prefixed with the view layer when several render.
    pub label: String,
    /// Where the pass is in the render result.
    pub wanted: WantedPass,
    pub kind: PassKind,
}

/// The files written next to each output besides the beauty.
pub struct Extras {
    pub pass_png: bool,
    /// Every requested pass of every rendered view layer.
    pub png: Vec<PngPass>,
    /// Write `<stem>_passes.exr` (passes in EXR, beauty in another format).
    pub passes_exr: bool,
    pub exposures: Vec<f64>,
    pub exposure_format: &'static FileFormat,
    /// Switch formats for exposures (the main output is not display-referred).
    pub exposure_switch: bool,
    pub color_depth: Option<u8>,
    /// Mist start and end from the world, for the mist PNG.
    pub mist: Option<(f64, f64)>,
}

impl Extras {
    /// The pass PNGs, when `pass_format=png`.
    fn pngs(&self) -> &[PngPass] {
        if self.pass_png { &self.png } else { &[] }
    }

    /// Endings of the extra files of a cell, for `names::cell_stems`.
    pub fn suffixes(&self) -> Vec<String> {
        let labels: Vec<String> = self.pngs().iter().map(|p| p.label.clone()).collect();
        names::derived_suffixes(&labels, self.passes_exr, &self.exposures)
    }

    /// Files a verified skip_existing cell must also have.
    pub fn expected_files(&self, stem: &str) -> Vec<(String, &'static FileFormat)> {
        let png = names::file_format("png").expect("format");
        let mut out: Vec<(String, &'static FileFormat)> = self
            .pngs()
            .iter()
            .map(|p| (names::pass_file(stem, &p.label), png))
            .collect();
        if self.passes_exr {
            out.push((
                names::passes_exr(stem),
                names::file_format("exr_multilayer").expect("format"),
            ));
        }
        for ev in &self.exposures {
            out.push((
                format!(
                    "{stem}{}{}",
                    names::exposure_suffix(*ev),
                    self.exposure_format.ext
                ),
                self.exposure_format,
            ));
        }
        out
    }
}

/// Builds the extras plan and checks exposures.
#[allow(clippy::too_many_arguments)]
pub fn extras<'py>(
    _render: &Obj<'py>,
    engine: &str,
    passes: &[&'static PassSpec],
    pass_png: bool,
    passes_exr: bool,
    light_groups: &[String],
    layers: &[Obj<'py>],
    exposures: &[f64],
    color_depth: Option<u8>,
    current: Option<&'static FileFormat>,
    scene: &Obj<'py>,
) -> Result<Extras, OpErr> {
    if exposures.len() > 16 {
        return Err(invalid("exposures takes at most 16 values"));
    }
    if let Some(bad) = exposures.iter().find(|e| !e.is_finite() || e.abs() > 20.0) {
        return Err(invalid(format!(
            "exposure {bad} is out of range: give stops between -20 and 20"
        )));
    }
    let exposures = names::normalize_exposures(exposures);
    let layer_names: Vec<String> = layers
        .iter()
        .map(|l| l.string("name"))
        .collect::<PyResult<_>>()?;
    let mut png = Vec::new();
    for vl in &layer_names {
        let prefix = |label: &str| {
            if layer_names.len() > 1 {
                format!("{}_{label}", names::sanitize(vl))
            } else {
                label.to_string()
            }
        };
        for spec in passes {
            png.push(PngPass {
                label: prefix(spec.name),
                wanted: WantedPass {
                    pass: spec.name.to_string(),
                    view_layer: vl.clone(),
                    candidates: spec
                        .layer_names(engine)
                        .into_iter()
                        .map(String::from)
                        .collect(),
                },
                kind: spec.kind,
            });
        }
        for group in light_groups {
            let pass = format!("lg_{group}");
            png.push(PngPass {
                label: prefix(&pass),
                wanted: WantedPass {
                    pass,
                    view_layer: vl.clone(),
                    candidates: vec![format!("Combined_{group}")],
                },
                kind: PassKind::Color,
            });
        }
    }
    let mist = scene
        .opt("world")?
        .and_then(|w| w.g("mist_settings").ok())
        .and_then(|m| Some((m.f("start").ok()?, m.f("depth").ok()?)))
        .map(|(start, depth)| (start, start + depth));
    let display = current.filter(|f| f.display && f.name != "mp4");
    Ok(Extras {
        pass_png,
        png,
        passes_exr,
        exposures,
        exposure_format: display.unwrap_or(names::file_format("png").expect("format")),
        exposure_switch: display.is_none(),
        color_depth,
        mist,
    })
}

/// View layers that render, in order.
pub fn rendered_layers<'py>(scene: &Obj<'py>) -> PyResult<Vec<Obj<'py>>> {
    let mut out = Vec::new();
    for vl in scene.g("view_layers")?.each()? {
        if vl.b("use")? {
            out.push(vl);
        }
    }
    Ok(out)
}

/// The scene's cameras matching names or globs, in order, without duplicates.
pub fn cameras<'py>(
    py: Python<'py>,
    scene: &Obj<'py>,
    patterns: &[String],
) -> Result<Vec<Obj<'py>>, OpErr> {
    let mut out: Vec<Obj<'py>> = Vec::new();
    if patterns.is_empty() {
        return Ok(out);
    }
    let all: Vec<Obj<'py>> = scene
        .g("objects")?
        .each()?
        .into_iter()
        .filter(|o| o.string("type").is_ok_and(|t| t == "CAMERA"))
        .collect();
    let list = || {
        let n: Vec<String> = all.iter().filter_map(|c| c.string("name").ok()).collect();
        if n.is_empty() {
            "the scene has no cameras".to_string()
        } else {
            format!("cameras: {}", n.join(", "))
        }
    };
    for pattern in patterns {
        let mut any = false;
        for cam in &all {
            let name = cam.string("name")?;
            if name == *pattern || lookup::glob(pattern, &name) {
                any = true;
                if !out
                    .iter()
                    .any(|o| o.string("name").ok() == Some(name.clone()))
                {
                    out.push(cam.clone());
                }
            }
        }
        if !any {
            let hint = match lookup::object(py, pattern) {
                Ok(o) => format!("'{}' is a {}, not a camera", pattern, o.string("type")?),
                Err(_) => format!("no camera matches '{pattern}'"),
            };
            return Err(invalid(format!("{hint}; {}", list())));
        }
    }
    Ok(out)
}

/// Saved viewpoints matching names or globs, in order.
pub fn viewpoints(scene: &Obj<'_>, patterns: &[String]) -> Result<Vec<(String, Value)>, OpErr> {
    let mut out: Vec<(String, Value)> = Vec::new();
    if patterns.is_empty() {
        return Ok(out);
    }
    let saved = super::stage::read_viewpoints(scene)?;
    for pattern in patterns {
        let mut any = false;
        for (name, vp) in &saved {
            if name == pattern || lookup::glob(pattern, name) {
                any = true;
                if !out.iter().any(|(n, _)| n == name) {
                    out.push((name.clone(), vp.clone()));
                }
            }
        }
        if !any {
            let names: Vec<&String> = saved.keys().collect();
            return Err(invalid(if names.is_empty() {
                format!(
                    "no viewpoint '{pattern}': none are saved (stage viewpoint_action=save saves one)"
                )
            } else {
                format!(
                    "no viewpoint matches '{pattern}'; saved: {}",
                    names
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }));
        }
    }
    Ok(out)
}

/// Loads a viewpoint for one render, remembering everything it changes.
pub fn apply_viewpoint<'py>(
    py: Python<'py>,
    scene: &Obj<'py>,
    vp: &Value,
    saved: &mut Saved<'py>,
) -> Result<Vec<String>, OpErr> {
    let cam_name = vp["camera"]
        .as_str()
        .ok_or_else(|| invalid("the saved viewpoint has no camera"))?;
    let cam = lookup::object(py, cam_name).map_err(|_| {
        invalid(format!(
            "the viewpoint's camera '{cam_name}' no longer exists; save the viewpoint again"
        ))
    })?;
    saved.remember(scene, "camera")?;
    // The local transform as stored (a matrix would not bring back the
    // same euler angles); the rotation mode is restored first.
    for key in [
        "location",
        "rotation_euler",
        "rotation_quaternion",
        "rotation_axis_angle",
        "scale",
        "rotation_mode",
    ] {
        saved.remember(&cam, key)?;
    }
    if cam.string("type")? == "CAMERA" {
        let data = cam.g("data")?;
        for key in [
            "type",
            "sensor_fit",
            "lens",
            "ortho_scale",
            "sensor_width",
            "sensor_height",
            "shift_x",
            "shift_y",
            "clip_start",
            "clip_end",
        ] {
            saved.remember(&data, key)?;
        }
        let dof = data.g("dof")?;
        for key in ["use_dof", "focus_distance", "aperture_fstop"] {
            saved.remember(&dof, key)?;
        }
    }
    // Keys and constraints would move the camera away from the saved view.
    for holder in [Some(cam.clone()), cam.opt("data")?].into_iter().flatten() {
        if let Some(anim) = holder.opt("animation_data")?
            && anim.opt("action")?.is_some()
        {
            if anim.hasattr("action_slot")? {
                saved.remember(&anim, "action_slot")?;
            }
            saved.set(&anim, "action", py.None())?;
        }
    }
    for constraint in cam.g("constraints")?.each()? {
        saved.set(&constraint, "mute", true)?;
    }
    let render = scene.g("render")?;
    for key in ["resolution_x", "resolution_y", "resolution_percentage"] {
        saved.remember(&render, key)?;
    }
    // Restored in reverse: the view transform comes back before its look.
    let view = scene.g("view_settings")?;
    for key in ["look", "view_transform", "exposure"] {
        saved.remember(&view, key)?;
    }
    super::stage::restore(py, scene, vp)
}

/// Cycles device: CPU, or GPU when a compute device is enabled in the
/// preferences (which are only read).
pub fn set_device<'py>(
    py: Python<'py>,
    scene: &Obj<'py>,
    device: &str,
    saved: &mut Saved<'py>,
) -> Result<(), OpErr> {
    let cycles = scene.g("cycles")?;
    match device {
        "CPU" => {}
        "GPU" => {
            let prefs = cycles_prefs(py)?;
            let kind = prefs
                .as_ref()
                .and_then(|p| p.string("compute_device_type").ok())
                .unwrap_or_else(|| "NONE".into());
            let active = prefs
                .as_ref()
                .and_then(|p| p.call_method0("has_active_device").ok())
                .and_then(|v| v.extract::<bool>().ok())
                .unwrap_or(false);
            if kind == "NONE" || kind.is_empty() || !active {
                return Err(invalid(format!(
                    "device=GPU: no GPU compute device is enabled (compute device type {kind}); enable one in Preferences > System > Cycles Render Devices, or use device=CPU"
                )));
            }
        }
        other => return Err(invalid(format!("unknown device '{other}' (CPU, GPU)"))),
    }
    saved.set(&cycles, "device", device)?;
    Ok(())
}

pub fn cycles_prefs(py: Python<'_>) -> PyResult<Option<Obj<'_>>> {
    let addons = bpy(py)?.path("context.preferences.addons")?;
    let entry = addons.call_method1("get", ("cycles",))?;
    if entry.is_none() {
        return Ok(None);
    }
    Ok(Some(entry.g("preferences")?))
}

/// Creates one light group per light or per collection of lights on every
/// rendered view layer, assigns the lights (and the world), and returns the
/// group names. Created groups go to `groups` for removal afterwards.
pub fn make_light_groups<'py>(
    _py: Python<'py>,
    scene: &Obj<'py>,
    layers: &[Obj<'py>],
    mode: &str,
    saved: &mut Saved<'py>,
    groups: &mut Vec<(Obj<'py>, Obj<'py>)>,
) -> Result<Vec<String>, OpErr> {
    let mut lights: Vec<Obj<'py>> = scene
        .g("objects")?
        .each()?
        .into_iter()
        .filter(|o| {
            o.string("type").is_ok_and(|t| t == "LIGHT") && !o.b("hide_render").unwrap_or(true)
        })
        .collect();
    lights.sort_by_key(|o| o.string("name").unwrap_or_default());
    if lights.is_empty() {
        return Err(invalid(
            "light_groups: the scene has no lights that render (the world alone needs no groups)",
        ));
    }
    // What each light belongs to: its own name, or its first collection.
    let mut bases: Vec<String> = Vec::new();
    let mut of_light: Vec<usize> = Vec::new();
    let holders = UsersCollection::new(scene.py())?;
    for light in &lights {
        let base = if mode == "per_light" {
            light.string("name")?
        } else {
            holders
                .names(light)?
                .into_iter()
                .next()
                .unwrap_or_else(|| "Scene".into())
        };
        let at = bases.iter().position(|b| *b == base).unwrap_or_else(|| {
            bases.push(base);
            bases.len() - 1
        });
        of_light.push(at);
    }
    // Different sources can sanitize alike: their groups stay apart.
    let world = scene.opt("world")?;
    if world.is_some() {
        bases.push("world".into());
    }
    let names_used = names::group_names(&bases);
    let mut assign: Vec<(Obj<'py>, String)> = lights
        .into_iter()
        .zip(of_light)
        .map(|(light, at)| (light, names_used[at].clone()))
        .collect();
    if let Some(world) = world {
        assign.push((world, names_used[names_used.len() - 1].clone()));
    }
    for vl in layers {
        let coll = vl.g("lightgroups")?;
        for name in &names_used {
            if coll.call_method1("get", (name.as_str(),))?.is_none() {
                let lg = coll.call_method("add", (), Some(&kwargs!(vl.py(), "name" => name)))?;
                groups.push((vl.clone(), lg));
            }
        }
    }
    for (id, name) in &assign {
        saved.set(id, "lightgroup", name)?;
    }
    Ok(names_used)
}

pub fn remove_light_groups(groups: Vec<(Obj<'_>, Obj<'_>)>) {
    for (vl, lg) in groups.into_iter().rev() {
        let removed = vl
            .g("lightgroups")
            .and_then(|c| c.call_method1("remove", (&lg,)));
        if removed.is_err() {
            let _ = remove_light_group_by_operator(&vl, &lg);
        }
    }
}

/// Blender 4.2 can only remove the active group, through an operator.
fn remove_light_group_by_operator<'py>(vl: &Obj<'py>, lg: &Obj<'py>) -> PyResult<()> {
    let name = lg.string("name")?;
    let mut index = None;
    for (i, group) in vl.g("lightgroups")?.each()?.iter().enumerate() {
        if group.string("name")? == name {
            index = Some(i);
        }
    }
    let Some(index) = index else {
        return Ok(());
    };
    vl.setattr("active_lightgroup_index", index)?;
    let bpy = bpy(vl.py())?;
    let context = bpy
        .g("context")?
        .kw("temp_override", &kwargs!(vl.py(), "view_layer" => vl))?;
    context.call_method0("__enter__")?;
    let done = bpy
        .path("ops.scene")?
        .call_method0("view_layer_remove_lightgroup");
    context.call_method1("__exit__", (vl.py().None(), vl.py().None(), vl.py().None()))?;
    done.map(drop)
}

fn renderable(o: &Obj<'_>) -> bool {
    o.string("type").is_ok_and(|t| {
        matches!(
            t.as_str(),
            "MESH" | "CURVE" | "SURFACE" | "META" | "FONT" | "CURVES" | "POINTCLOUD" | "VOLUME"
        )
    }) && !o.b("hide_render").unwrap_or(true)
}

/// index_passes=auto: pass_index 1, 2, ... for rendered objects and their
/// materials, sorted by name. Returns the legend per pass.
pub fn assign_indices<'py>(
    _py: Python<'py>,
    scene: &Obj<'py>,
    saved: &mut Saved<'py>,
) -> Result<Value, OpErr> {
    let mut objects: Vec<(String, Obj<'py>)> = Vec::new();
    for o in scene.g("objects")?.each()? {
        if renderable(&o) {
            objects.push((o.string("name")?, o));
        }
    }
    objects.sort_by(|a, b| a.0.cmp(&b.0));
    let mut materials: Vec<(String, Obj<'py>)> = Vec::new();
    for (_, o) in &objects {
        for slot in o.g("material_slots")?.each()? {
            if let Some(m) = slot.opt("material")? {
                let name = m.string("name")?;
                if !materials.iter().any(|(n, _)| *n == name) {
                    materials.push((name, m));
                }
            }
        }
    }
    materials.sort_by(|a, b| a.0.cmp(&b.0));
    let mut legend = |items: &[(String, Obj<'py>)]| -> Value {
        let mut ids = Vec::new();
        let mut next = 1;
        for (name, id) in items {
            // Linked datablocks cannot change: they keep their index.
            if saved.set(id, "pass_index", next).is_ok() {
                ids.push((next.to_string(), json!(name)));
                next += 1;
            }
        }
        object(ids)
    };
    let objects_legend = legend(&objects);
    let materials_legend = legend(&materials);
    Ok(json!({"object_index": objects_legend, "material_index": materials_legend}))
}

/// The legend of pass indices already set in the scene.
pub fn existing_indices(scene: &Obj<'_>) -> Result<Value, OpErr> {
    let mut objects: std::collections::BTreeMap<i64, Vec<String>> = Default::default();
    let mut materials: std::collections::BTreeMap<i64, Vec<String>> = Default::default();
    for o in scene.g("objects")?.each()? {
        if !renderable(&o) {
            continue;
        }
        let name = o.string("name")?;
        let i = o.i("pass_index")?;
        if i > 0 {
            objects.entry(i).or_default().push(name);
        }
        for slot in o.g("material_slots")?.each()? {
            if let Some(m) = slot.opt("material")? {
                let (n, i) = (m.string("name")?, m.i("pass_index")?);
                let e = materials.entry(i).or_default();
                if i > 0 && !e.contains(&n) {
                    e.push(n);
                }
            }
        }
    }
    let to_json = |m: std::collections::BTreeMap<i64, Vec<String>>| {
        object(
            m.into_iter()
                .filter(|(i, _)| *i > 0)
                .map(|(i, n)| (i.to_string(), json!(n.join(", ")))),
        )
    };
    Ok(json!({"object_index": to_json(objects), "material_index": to_json(materials)}))
}

/// Free bytes on the file system of `path` (its nearest existing ancestor).
pub fn free_bytes(py: Python<'_>, path: &str) -> Option<u64> {
    let p = files::existing_ancestor(Path::new(path))?;
    py.import("shutil")
        .ok()?
        .call_method1("disk_usage", (p.to_string_lossy().into_owned(),))
        .ok()?
        .getattr("free")
        .ok()?
        .extract()
        .ok()
}

pub fn sha256_file(py: Python<'_>, path: &Path) -> Result<String, OpErr> {
    let mut f = std::fs::File::open(path)
        .map_err(|e| invalid(format!("cannot read {}: {e}", path.display())))?;
    let hasher = py.import("hashlib")?.call_method0("sha256")?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| invalid(format!("cannot read {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.call_method1("update", (PyBytes::new(py, &buf[..n]),))?;
    }
    Ok(hasher.call_method0("hexdigest")?.extract()?)
}

/// skip_existing's check of one file (see names::verify_output).
pub fn verified(path: &Path, format: &FileFormat, expect: Option<[u32; 2]>) -> Result<(), String> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let size = f.metadata().map_err(|e| e.to_string())?.len();
    let mut head = vec![0u8; size.min(64 << 10) as usize];
    f.read_exact(&mut head).map_err(|e| e.to_string())?;
    let mut tail = vec![0u8; size.min(16) as usize];
    f.seek(SeekFrom::End(-(tail.len() as i64)))
        .map_err(|e| e.to_string())?;
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;
    names::verify_output(format, &head, &tail, size, expect)
}

/// Warnings for the requested passes a multilayer EXR does not hold, read
/// from the channel names in its header.
pub fn check_exr_passes(path: &Path, x: &Extras) -> Vec<String> {
    if x.png.is_empty() {
        return Vec::new();
    }
    let channels = std::fs::File::open(path)
        .map_err(|e| e.to_string())
        .and_then(|f| pixels::read_exr_headers(&mut std::io::BufReader::new(f)))
        .map(|(headers, _)| {
            headers
                .iter()
                .flat_map(|h| h.channels.iter().map(|c| c.name.clone()))
                .collect::<Vec<String>>()
        });
    match channels {
        Ok(channels) => {
            let wanted: Vec<WantedPass> = x.png.iter().map(|p| p.wanted.clone()).collect();
            names::check_passes(&channels, &wanted).1
        }
        Err(e) => vec![format!(
            "could not check the passes in {}: {e}",
            path.display()
        )],
    }
}

fn file_record(py: Python<'_>, path: &str) -> Result<Value, OpErr> {
    let bytes = std::fs::metadata(path)
        .map(|m| m.len())
        .map_err(|e| invalid(format!("{path} was not written: {e}")))?;
    Ok(json!({"path": path, "bytes": bytes, "sha256": sha256_file(py, Path::new(path))?}))
}

fn render_result<'py>(py: Python<'py>) -> Result<Obj<'py>, OpErr> {
    let image = bpy(py)?
        .path("data.images")?
        .call_method1("get", ("Render Result",))?;
    if image.is_none() {
        return Err(invalid("there is no render result to save passes from"));
    }
    Ok(image)
}

fn save_render<'py>(py: Python<'py>, scene: &Obj<'py>, path: &str) -> Result<(), OpErr> {
    render_result(py)?.call_method(
        "save_render",
        (),
        Some(&kwargs!(py, "filepath" => path, "scene" => scene)),
    )?;
    Ok(())
}

/// Saves the render result under a temporary name, then renames it.
fn save_committed<'py>(py: Python<'py>, scene: &Obj<'py>, path: &str) -> Result<(), OpErr> {
    let part = Part::new(Path::new(path));
    save_render(py, scene, &part.path().to_string_lossy())?;
    part.commit().map_err(invalid)
}

/// Writes bytes under a temporary name, then renames them into place.
fn write_atomic(path: &str, bytes: &[u8]) -> Result<(), OpErr> {
    let part = Part::new(Path::new(path));
    std::fs::write(part.path(), bytes).map_err(|e| invalid(format!("cannot write {path}: {e}")))?;
    part.commit().map_err(invalid)
}

fn hex(c: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

/// Writes the extras of one output whose path without extension is `stem`.
/// Returns a record per file and notes about passes that were missing.
pub fn write_extras<'py>(
    py: Python<'py>,
    scene: &Obj<'py>,
    render: &Obj<'py>,
    p: &Prepared<'py>,
    stem: &str,
) -> Result<(Vec<Value>, Vec<String>), OpErr> {
    let x = &p.extras;
    let mut files = Vec::new();
    let mut notes = Vec::new();
    let multilayer = names::file_format("exr_multilayer").expect("format");
    if x.passes_exr {
        let path = names::passes_exr(stem);
        let mut local = Saved::default();
        let result = (|| -> Result<(), OpErr> {
            set_format(render, &mut local, multilayer)?;
            let image = render.g("image_settings")?;
            // Depth and cryptomatte ids need full floats.
            local.set(&image, "color_depth", "32")?;
            save_committed(py, scene, &path)
        })();
        local.restore();
        result?;
        let mut rec = file_record(py, &path)?;
        rec["kind"] = json!("passes_exr");
        files.push(rec);
        notes.extend(check_exr_passes(Path::new(&path), x));
    }
    if x.pass_png && !x.png.is_empty() {
        let (written, missing) = write_pass_pngs(py, scene, render, p, stem)?;
        files.extend(written);
        notes.extend(missing);
    }
    if !x.exposures.is_empty() {
        let view = scene.g("view_settings")?;
        let base = view.f("exposure")?;
        for ev in &x.exposures {
            let path = format!(
                "{stem}{}{}",
                names::exposure_suffix(*ev),
                x.exposure_format.ext
            );
            let mut local = Saved::default();
            let result = (|| -> Result<(), OpErr> {
                if x.exposure_switch {
                    set_format(render, &mut local, x.exposure_format)?;
                    let depth = if x.color_depth == Some(16) { "16" } else { "8" };
                    local.set(&render.g("image_settings")?, "color_depth", depth)?;
                }
                local.set(&view, "exposure", base + ev)?;
                save_committed(py, scene, &path)
            })();
            local.restore();
            result?;
            let mut rec = file_record(py, &path)?;
            rec["kind"] = json!("exposure");
            rec["ev"] = json!(ev);
            files.push(rec);
        }
    }
    Ok((files, notes))
}

/// The pass buffer read back: its pixels, the layer found for each wanted
/// pass, and warnings about the passes it lacks.
type PassBuffer = (pixels::ExrImage, Vec<Option<String>>, Vec<String>);

fn write_pass_pngs<'py>(
    py: Python<'py>,
    scene: &Obj<'py>,
    render: &Obj<'py>,
    p: &Prepared<'py>,
    stem: &str,
) -> Result<(Vec<Value>, Vec<String>), OpErr> {
    let x = &p.extras;
    let temp = std::env::temp_dir()
        .join(format!(
            "bmcp_passes_{}_{}.exr",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ))
        .to_string_lossy()
        .replace('\\', "/");
    let mut local = Saved::default();
    let saved_temp = (|| -> Result<(), OpErr> {
        set_format(
            render,
            &mut local,
            names::file_format("exr_multilayer").expect("format"),
        )?;
        let image = render.g("image_settings")?;
        local.set(&image, "color_depth", "32")?;
        local.set(&image, "exr_codec", "ZIP")?;
        save_render(py, scene, &temp)
    })();
    local.restore();
    if let Err(e) = saved_temp {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    let zlib = py.import("zlib")?;
    let read = (|| -> Result<PassBuffer, OpErr> {
        let file = std::fs::File::open(&temp)
            .map_err(|e| invalid(format!("cannot read the pass buffer: {e}")))?;
        let mut reader = std::io::BufReader::new(file);
        // What the render result really holds decides which layer a pass is.
        let (headers, _) = pixels::read_exr_headers(&mut reader).map_err(invalid)?;
        let channels: Vec<String> = headers
            .iter()
            .flat_map(|h| h.channels.iter().map(|c| c.name.clone()))
            .collect();
        let wanted: Vec<WantedPass> = x.png.iter().map(|p| p.wanted.clone()).collect();
        let (found, warnings) = names::check_passes(&channels, &wanted);
        let prefixes: Vec<String> = x
            .png
            .iter()
            .zip(&found)
            .filter_map(|(p, f)| Some(format!("{}.{}.", p.wanted.view_layer, f.as_ref()?)))
            .collect();
        reader
            .seek(SeekFrom::Start(0))
            .map_err(|e| invalid(format!("cannot read the pass buffer: {e}")))?;
        let mut inflate = |data: &[u8], len: usize| -> Result<Vec<u8>, String> {
            zlib.call_method1("decompress", (PyBytes::new(py, data), 15, len))
                .and_then(|b| {
                    Ok(b.cast_into::<PyBytes>()
                        .map_err(PyErr::from)?
                        .as_bytes()
                        .to_vec())
                })
                .map_err(|e| e.to_string())
        };
        let want = |name: &str| prefixes.iter().any(|p| name.starts_with(p.as_str()));
        let img = pixels::read_exr(&mut reader, &want, &mut inflate).map_err(invalid)?;
        Ok((img, found, warnings))
    })();
    let _ = std::fs::remove_file(&temp);
    let (img, found, warnings) = read?;
    let (w, h) = (img.width, img.height);
    let mut deflate = |data: &[u8]| -> Result<Vec<u8>, String> {
        zlib.call_method1("compress", (PyBytes::new(py, data), 6))
            .and_then(|b| {
                Ok(b.cast_into::<PyBytes>()
                    .map_err(PyErr::from)?
                    .as_bytes()
                    .to_vec())
            })
            .map_err(|e| e.to_string())
    };
    let mut files = Vec::new();
    let mut notes = warnings;
    for (pass, found) in x.png.iter().zip(&found) {
        let Some(found) = found else {
            continue;
        };
        let layer = format!("{}.{found}", pass.wanted.view_layer);
        let chan = |suffix: &str| img.channels.get(&format!("{layer}.{suffix}"));
        let chans =
            |list: &[&str]| -> Option<Vec<&Vec<f32>>> { list.iter().map(|s| chan(s)).collect() };
        let mut meta = json!({});
        let samples: Option<Samples> = match pass.kind {
            PassKind::Depth => chan("Z").map(|z| {
                let (s, range) = pixels::depth_gray(z);
                meta["near"] = json!(range.map(|r| r.0));
                meta["far"] = json!(range.map(|r| r.1));
                meta["mapping"] = json!("0 = near, 1 = far and background (metres)");
                s
            }),
            PassKind::Mist => chan("Z").map(|m| {
                if let Some((near, far)) = x.mist {
                    meta["near"] = json!(near);
                    meta["far"] = json!(far);
                }
                meta["mapping"] =
                    json!("mist as rendered: 0 at the world mist start, 1 at its end");
                pixels::unit_gray(m)
            }),
            PassKind::Normal => chans(&["X", "Y", "Z"]).map(|c| {
                meta["mapping"] = json!("rgb = xyz * 0.5 + 0.5");
                if pass.wanted.pass == "normal" {
                    meta["space"] = json!("world");
                }
                pixels::normal_rgb(c[0], c[1], c[2])
            }),
            PassKind::Data => chans(&["X", "Y", "Z"]).map(|c| {
                let slices: Vec<&[f32]> = c.iter().map(|v| v.as_slice()).collect();
                let (s, ranges) = pixels::data_rgb(&slices, w * h);
                meta["ranges"] = json!(ranges.iter().map(|r| [r.0, r.1]).collect::<Vec<_>>());
                meta["mapping"] = json!("each channel min..max to 0..1 (ranges per x, y, z)");
                s
            }),
            PassKind::Uv => chans(&["U", "V"]).map(|c| {
                meta["mapping"] = json!("red = u, green = v, clamped to 0..1");
                pixels::uv_rgb(c[0], c[1])
            }),
            PassKind::Color => chans(&["R", "G", "B"]).map(|c| {
                meta["mapping"] = json!("linear to sRGB curve, clamped");
                pixels::color_rgb(c[0], c[1], c[2], x.color_depth.unwrap_or(8))
            }),
            PassKind::Index => chan("X").map(|v| {
                let (s, counts) = pixels::index_rgb(v);
                let legend = p.legend.get(pass.wanted.pass.as_str());
                meta["ids"] = object(counts.iter().map(|(id, n)| {
                    (
                        id.to_string(),
                        json!({
                            "color": hex(pixels::id_color(*id)),
                            "pixels": n,
                            "name": legend.and_then(|l| l.get(id.to_string())).cloned(),
                        }),
                    )
                }));
                meta["colors"] = json!(counts.len());
                s
            }),
            PassKind::Crypto => chan("r").map(|v| {
                let (s, counts) = pixels::crypto_rgb(v);
                let manifest = crypto_manifest(&img, &layer);
                meta["ids"] = object(counts.iter().filter(|(b, _)| *b != 0).map(|(bits, n)| {
                    let name = manifest
                        .iter()
                        .find(|(_, hash)| pixels::crypto_bits(*hash) == *bits)
                        .map(|(name, _)| name.clone());
                    (
                        format!("{bits:08x}"),
                        json!({"color": hex(pixels::hash_color(*bits)), "pixels": n, "name": name}),
                    )
                }));
                meta["colors"] = json!(counts.len());
                meta["mapping"] = json!(
                    "strongest cryptomatte id as a flat colour; the EXR keeps the full matte"
                );
                s
            }),
        };
        let Some(samples) = samples else {
            notes.push(format!(
                "pass {} has no usable channels in {layer}",
                pass.wanted.pass
            ));
            continue;
        };
        let png = pixels::encode_png(w, h, &samples, &mut deflate).map_err(invalid)?;
        let path = names::pass_file(stem, &pass.label);
        write_atomic(&path, &png)?;
        let mut rec = file_record(py, &path)?;
        rec["kind"] = json!("pass");
        rec["pass"] = json!(pass.label);
        rec["layer"] = json!(layer);
        rec["bit_depth"] = json!(samples.depth);
        if let (Value::Object(r), Value::Object(m)) = (&mut rec, meta) {
            r.extend(m);
        }
        files.push(rec);
    }
    Ok((files, notes))
}

/// name -> hash of a cryptomatte layer, from the EXR's manifest attribute.
fn crypto_manifest(img: &pixels::ExrImage, layer: &str) -> Vec<(String, u32)> {
    // "ViewLayer.CryptoObject00" -> type name "ViewLayer.CryptoObject".
    let type_name = layer.trim_end_matches(|c: char| c.is_ascii_digit());
    let strings: Vec<&(String, String)> = img.headers.iter().flat_map(|h| &h.strings).collect();
    let Some(key) = strings
        .iter()
        .find(|(k, v)| k.starts_with("cryptomatte/") && k.ends_with("/name") && v == type_name)
        .map(|(k, _)| k.trim_end_matches("/name").to_string())
    else {
        return Vec::new();
    };
    let manifest = strings
        .iter()
        .find(|(k, _)| *k == format!("{key}/manifest"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("{}");
    serde_json::from_str::<serde_json::Map<String, Value>>(manifest)
        .map(|m| {
            m.into_iter()
                .filter_map(|(name, h)| Some((name, u32::from_str_radix(h.as_str()?, 16).ok()?)))
                .collect()
        })
        .unwrap_or_default()
}
