//! Texture baking with Cycles: high-poly detail onto a low-poly object, or
//! an object's own shading into an image.

use crate::error::{OpErr, OpResult, invalid};
use crate::ops::io::{call_op, op_kwargs};
use crate::ops::material::find_node;
use crate::ops::nodes;
use crate::ops::util::{object_mode, select_only};
use crate::px::{Obj, Px, Saved, bpy};
use crate::{kwargs, lookup};
use bmcp_proto::{BakeArgs, Blob, NodeSpec, Reply};
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use serde_json::{Map, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static SERIAL: AtomicU64 = AtomicU64::new(0);

/// Custom property of a baked image: the object it was baked for.
const BAKED_FOR: &str = "bmcp_bake";

fn kind_of(a: &BakeArgs) -> String {
    let raw = a
        .kind
        .clone()
        .unwrap_or_else(|| {
            if a.from.is_empty() {
                "diffuse"
            } else {
                "normal"
            }
            .into()
        })
        .trim()
        .to_uppercase()
        .replace([' ', '-'], "_");
    match raw.as_str() {
        "BASE_COLOR" | "COLOR" | "ALBEDO" => "DIFFUSE".into(),
        "EMISSION" => "EMIT".into(),
        "AMBIENT_OCCLUSION" => "AO".into(),
        "NORMALS" | "NORMAL_MAP" => "NORMAL".into(),
        _ => raw,
    }
}

pub fn run(py: Python<'_>, a: &BakeArgs) -> OpResult {
    let mut saved = Saved::default();
    let result = bake(py, a, &mut saved);
    saved.restore();
    result
}

fn bake<'py>(py: Python<'py>, a: &BakeArgs, saved: &mut Saved<'py>) -> OpResult {
    object_mode(py)?;
    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    let scene = bpy.path("context.scene")?;
    let target = lookup::object(py, &a.object)?;
    let tname = target.string("name")?;
    if target.string("type")? != "MESH" {
        return Err(invalid(format!("'{tname}' is not a mesh")));
    }
    let mesh = target.g("data")?;
    if mesh.g("uv_layers")?.len()? == 0 {
        return Err(invalid(format!(
            "'{tname}' has no UVs; unwrap it with the uv tool first"
        )));
    }
    let sources = if a.from.is_empty() {
        Vec::new()
    } else {
        lookup::objects(py, &a.from)?
    };
    if sources
        .iter()
        .any(|s| s.string("name").is_ok_and(|n| n == tname))
    {
        return Err(invalid("from must not contain the target object"));
    }
    let op = bpy.path("ops.object.bake")?;
    let kind = kind_of(a);
    let kinds: Vec<String> = op
        .call_method0("get_rna_type")?
        .g("properties")?
        .get_item("type")?
        .g("enum_items")?
        .each()?
        .iter()
        .filter_map(|i| i.string("identifier").ok())
        .collect();
    if !kinds.contains(&kind) {
        return Err(invalid(format!(
            "unknown bake kind '{kind}'. Kinds: {}",
            kinds.join(", ").to_lowercase()
        )));
    }
    let size = a.size.unwrap_or(1024).clamp(16, 16384);
    // Refuse an unusable output before the bake, which can take minutes.
    if let Some(path) = &a.output {
        let ext = std::path::Path::new(path)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !matches!(
            ext.as_str(),
            "png" | "jpg" | "jpeg" | "exr" | "tga" | "tif" | "tiff"
        ) {
            return Err(invalid(format!(
                "cannot save a bake as '.{ext}' (png, jpg, exr, tga, tif)"
            )));
        }
    }
    let is_data = !matches!(
        kind.as_str(),
        "DIFFUSE" | "COMBINED" | "EMIT" | "ENVIRONMENT" | "GLOSSY" | "TRANSMISSION"
    );
    let image_name = a
        .image
        .clone()
        .unwrap_or_else(|| format!("{tname}_{}", kind.to_lowercase()));
    let images = data.g("images")?;
    let old = images.call_method1("get", (image_name.as_str(),))?;
    if !old.is_none() {
        // Replacing an image empties every node that shows it: only an earlier
        // bake of this object, or an image nothing uses, may be replaced.
        let rebake = old
            .call_method1("get", (BAKED_FOR,))?
            .extract::<String>()
            .is_ok_and(|object| object == tname.as_str());
        if !rebake && old.g("users")?.extract::<i64>()? > 0 {
            return Err(invalid(format!(
                "image '{image_name}' already exists and is in use, so baking into it would replace its pixels: pass another image name"
            )));
        }
        images.call_method1("remove", (old,))?;
    }
    let img = images.call_method(
        "new",
        (),
        Some(&kwargs!(py,
            "name" => image_name.as_str(),
            "width" => size,
            "height" => size,
            "alpha" => false,
            "float_buffer" => false,
            "is_data" => is_data)),
    )?;
    img.set_item(BAKED_FOR, tname.as_str())?;

    // Every material of the target needs an active image node to bake into.
    // One node per image, so earlier bakes stay wired to their own result.
    let node_name = format!("Bake {image_name}");
    let node_name = node_name.as_str();
    let slots = mesh.g("materials")?;
    let mut materials: Vec<Obj<'py>> = Vec::new();
    for m in slots.each()? {
        if !m.is_none() && !materials.iter().any(|x| x.is(&m)) {
            materials.push(m);
        }
    }
    if materials.is_empty() {
        let made = data
            .g("materials")?
            .call_method1("new", (format!("{tname}_Baked"),))?;
        let _ = made.setattr("use_nodes", true);
        if slots.len()? == 0 {
            slots.call_method1("append", (&made,))?;
        } else {
            for i in 0..slots.len()? {
                slots.set_item(i, &made)?;
            }
        }
        materials.push(made);
    }
    for m in &materials {
        let _ = m.setattr("use_nodes", true);
        let tree = m.opt("node_tree")?.ok_or_else(|| {
            invalid(format!(
                "material '{}' has no node tree",
                m.string("name").unwrap_or_default()
            ))
        })?;
        let tree_nodes = tree.g("nodes")?;
        let mut node = tree_nodes.call_method1("get", (node_name,))?;
        if node.is_none() {
            node = tree_nodes.call_method1("new", ("ShaderNodeTexImage",))?;
            node.setattr("name", node_name)?;
            node.setattr("label", node_name)?;
            node.setattr("location", (-700.0, 500.0))?;
        }
        node.setattr("image", &img)?;
        for n in tree_nodes.each()? {
            n.setattr("select", false)?;
        }
        node.setattr("select", true)?;
        tree_nodes.setattr("active", &node)?;
    }

    let render = scene.g("render")?;
    saved
        .set(&render, "engine", "CYCLES")
        .map_err(|_| invalid("baking needs Cycles, which is not available in this Blender"))?;
    saved.set(
        &scene.g("cycles")?,
        "samples",
        a.samples.unwrap_or(16).max(1),
    )?;
    let mut base = Map::new();
    base.insert("type".into(), json!(kind));
    base.insert("target".into(), json!("IMAGE_TEXTURES"));
    base.insert("save_mode".into(), json!("INTERNAL"));
    base.insert("use_clear".into(), json!(true));
    base.insert("margin".into(), json!(a.margin.unwrap_or(16)));
    base.insert("use_selected_to_active".into(), json!(!sources.is_empty()));
    if !sources.is_empty() {
        let dims: Vec<f64> = target.g("dimensions")?.extract()?;
        let longest = dims.iter().cloned().fold(0.0, f64::max);
        base.insert(
            "cage_extrusion".into(),
            json!(a.extrusion.unwrap_or(longest * 0.02).max(0.0)),
        );
        base.insert("max_ray_distance".into(), json!(0.0));
    }
    if kind == "DIFFUSE" {
        base.insert("pass_filter".into(), json!(["COLOR"]));
    }
    let kw = op_kwargs(py, &op, &base, &Map::new())?;
    let mut selection = vec![target.clone()];
    selection.extend(sources.iter().cloned());
    let started = Instant::now();
    let sel = select_only(py, &selection)?;
    let res = call_op(py, "object.bake", &kw);
    sel.restore();
    res?;
    let seconds = started.elapsed().as_secs_f64();

    let mut text = format!(
        "Baked {} {}x{} for {tname}{} in {seconds:.1} s into image {}.",
        kind.to_lowercase(),
        size,
        size,
        if sources.is_empty() {
            String::new()
        } else {
            format!(" from {} object(s)", sources.len())
        },
        img.string("name")?
    );
    match &a.output {
        Some(path) => {
            let ext = std::path::Path::new(path)
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let format = match ext.as_str() {
                "png" => "PNG",
                "jpg" | "jpeg" => "JPEG",
                "exr" => "OPEN_EXR",
                "tga" => "TARGA",
                "tif" | "tiff" => "TIFF",
                other => {
                    return Err(invalid(format!(
                        "cannot save a bake as '.{other}' (png, jpg, exr, tga, tif)"
                    )));
                }
            };
            if let Some(dir) = std::path::Path::new(path)
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
            {
                std::fs::create_dir_all(dir)
                    .map_err(|e| invalid(format!("cannot create {}: {e}", dir.display())))?;
            }
            img.setattr("filepath_raw", path.as_str())?;
            img.setattr("file_format", format)?;
            img.call_method0("save")?;
            text.push_str(&format!(" Saved to {path}."));
        }
        None => {
            img.setattr("file_format", "PNG")?;
            let _ = img.call_method0("pack");
            text.push_str(" Packed in the .blend (give output to save a file).");
        }
    }

    let connect = a.connect.unwrap_or(!sources.is_empty());
    let input = match kind.as_str() {
        "NORMAL" => Some("Normal"),
        "DIFFUSE" => Some("Base Color"),
        "ROUGHNESS" => Some("Roughness"),
        "EMIT" => Some("Emission Color"),
        _ => None,
    };
    if connect && let Some(input) = input {
        let mut wired = 0;
        for m in &materials {
            let tree = m.g("node_tree")?;
            let Some(bsdf) = find_node(&tree, "ShaderNodeBsdfPrincipled")? else {
                continue;
            };
            let bsdf = bsdf.string("name")?;
            let spec = if kind == "NORMAL" {
                json!({
                    "nodes": [{"id": "Bake Normal Map", "type": "ShaderNodeNormalMap"}],
                    "links": [[node_name, "Color", "Bake Normal Map", "Color"],
                              ["Bake Normal Map", "Normal", bsdf, "Normal"]]})
            } else {
                json!({"links": [[node_name, "Color", bsdf, input]]})
            };
            let spec: NodeSpec = serde_json::from_value(spec).expect("bake spec is valid");
            let label = format!("material:{}", m.string("name")?);
            nodes::apply(py, &tree, &label, &spec, false)?;
            wired += 1;
        }
        if wired > 0 {
            text.push_str(&format!(" Connected to {input} in {wired} material(s)."));
        }
    } else {
        text.push_str(&format!(
            " The image sits in the \"{node_name}\" node of the material, not connected."
        ));
    }

    let mut blobs = Vec::new();
    if a.preview_size != Some(0) {
        let tmp = std::env::temp_dir()
            .join(format!(
                "bmcp_bake_{}_{}.png",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ))
            .to_string_lossy()
            .replace('\\', "/");
        let format = img.string("file_format")?;
        let wrote: Result<(), OpErr> = (|| {
            img.setattr("file_format", "PNG")?;
            let saved = img.call_method(
                "save",
                (),
                Some(&kwargs!(py, "filepath" => tmp.as_str(), "save_copy" => true)),
            );
            match saved {
                // Blender 4.2 accepts a temporary filepath but has no save_copy argument.
                Err(e) if e.is_instance_of::<PyTypeError>(py) => {
                    img.call_method("save", (), Some(&kwargs!(py, "filepath" => tmp.as_str())))?;
                }
                result => {
                    result?;
                }
            }
            Ok(())
        })();
        let _ = img.setattr("file_format", format);
        if wrote.is_ok()
            && let Ok(bytes) = std::fs::read(&tmp)
        {
            blobs.push(Blob {
                name: "bake".into(),
                mime: "image/png".into(),
                bytes,
            });
        }
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(Reply {
        text,
        data: None,
        blobs,
    })
}
