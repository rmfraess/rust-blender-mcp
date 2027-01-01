//! Mesh validation against a target (general, game, print). The
//! analysis itself is pure Rust in bmcp-geom; this file gathers the buffers
//! and turns numbers into advice.

use crate::error::{OpErr, OpResult};
use crate::lookup;
use crate::ops::mesh::{Borrowed, read};
use crate::ops::stat;
use crate::px::{Obj, Px, bpy, num};
use crate::rna::floats;
use bmcp_geom::analyze;
use bmcp_proto::{CheckArgs, CheckProfile, Reply};
use pyo3::prelude::*;

const GAME_TRIS: usize = 100_000;

fn targets<'py>(py: Python<'py>, names: &[String]) -> Result<Vec<Obj<'py>>, OpErr> {
    if !names.is_empty() {
        return lookup::objects(py, names);
    }
    let mut visible = Vec::new();
    for o in bpy(py)?.path("context.scene.objects")?.each()? {
        if o.string("type")? == "MESH"
            && o.call_method0("visible_get")
                .and_then(|s| s.is_truthy())
                .unwrap_or(true)
        {
            visible.push(o);
        }
    }
    Ok(visible)
}

fn audit_scene(py: Python<'_>, a: &CheckArgs) -> OpResult {
    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    let abspath_fn = bpy.path("path.abspath")?;
    let objects = if a.objects.is_empty() {
        bpy.path("context.scene.objects")?.each()?
    } else {
        lookup::objects(py, &a.objects)?
    };

    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut info = Vec::new();

    // 1. Missing external images & broken linked libraries. Paths are
    // gathered first and stat'ed together off the main thread.
    let mut external: Vec<(String, String)> = Vec::new();
    for img in data.g("images")?.each()? {
        let source = img.string("source").unwrap_or_default();
        if matches!(source.as_str(), "GENERATED" | "VIEWER") || !img.g("packed_file")?.is_none() {
            continue;
        }
        let raw = img.string("filepath").unwrap_or_default();
        if raw.is_empty() {
            continue;
        }
        let abs: String = abspath_fn.call1((&raw,))?.extract().unwrap_or(raw.clone());
        external.push((
            format!("missing image '{}': {raw}", img.string("name")?),
            abs,
        ));
    }
    for lib in data.g("libraries")?.each()? {
        let raw = lib.string("filepath").unwrap_or_default();
        if raw.is_empty() {
            continue;
        }
        let abs: String = abspath_fn.call1((&raw,))?.extract().unwrap_or(raw.clone());
        external.push((
            format!("missing library '{}': {raw}", lib.string("name")?),
            abs,
        ));
    }
    let checked = stat::check(py, external.iter().map(|e| e.1.clone()).collect());
    for (message, abs) in external {
        if !checked.is_file(&abs) {
            errors.push(message);
        }
    }

    // 2. Materials: missing output node and sRGB data maps
    let non_color_targets = [
        "normal",
        "roughness",
        "metallic",
        "metalness",
        "height",
        "displacement",
        "bump",
        "alpha",
        "opacity",
        "ao",
    ];
    for mat in data.g("materials")?.each()? {
        if mat.i("users").unwrap_or(0) == 0 {
            continue;
        }
        let mat_name = mat.string("name")?;
        if !mat.b("use_nodes").unwrap_or(false) {
            continue;
        }
        let Ok(tree) = mat.g("node_tree") else {
            continue;
        };
        if tree.is_none() {
            continue;
        }
        let nodes = tree.g("nodes")?.each()?;
        let has_output = nodes.iter().any(|n| {
            let t = n.string("type").unwrap_or_default();
            let id = n.string("bl_idname").unwrap_or_default();
            t == "OUTPUT_MATERIAL" || id.contains("OutputMaterial")
        });
        if !has_output {
            warnings.push(format!("material '{mat_name}' has no output node"));
        }
        for link in tree.g("links")?.each()? {
            let Ok(from_node) = link.g("from_node") else {
                continue;
            };
            if from_node.string("type").unwrap_or_default() != "TEX_IMAGE" {
                continue;
            }
            let Ok(img) = from_node.g("image") else {
                continue;
            };
            if img.is_none() {
                continue;
            }
            let to_name = link
                .g("to_socket")
                .and_then(|s| s.string("name"))
                .unwrap_or_default()
                .to_lowercase();
            let to_node_type = link
                .g("to_node")
                .and_then(|n| n.string("type"))
                .unwrap_or_default();
            let is_data = to_node_type == "NORMAL_MAP"
                || to_node_type == "BUMP"
                || to_node_type == "DISPLACEMENT"
                || non_color_targets.iter().any(|k| to_name.contains(k));
            if is_data {
                let cs = img
                    .path("colorspace_settings.name")
                    .and_then(|v| v.extract::<String>())
                    .unwrap_or_default();
                if cs.eq_ignore_ascii_case("sRGB") {
                    warnings.push(format!(
                        "material '{mat_name}': data image '{}' linked to '{to_name}' uses sRGB (expected Non-Color)",
                        img.string("name")?
                    ));
                }
            }
        }
    }

    // 3. Per-object checks: empty material slots, viewport-vs-render mismatch, negative scale
    let mut vis_mismatch = Vec::new();
    let mut empty_slots = Vec::new();
    let mut neg_scale = Vec::new();
    for obj in &objects {
        let name = obj.string("name")?;
        let hide_vp = obj.b("hide_viewport").unwrap_or(false)
            || obj
                .call_method0("hide_get")
                .and_then(|v| v.is_truthy())
                .unwrap_or(false);
        let hide_ren = obj.b("hide_render").unwrap_or(false);
        if hide_vp != hide_ren {
            vis_mismatch.push(format!(
                "{name} (viewport={}, render={})",
                if hide_vp { "hidden" } else { "visible" },
                if hide_ren { "hidden" } else { "visible" }
            ));
        }
        if let Ok(slots) = obj.g("material_slots") {
            let empties = slots
                .each()?
                .iter()
                .filter(|s| s.g("material").map(|m| m.is_none()).unwrap_or(false))
                .count();
            if empties > 0 {
                empty_slots.push(format!("{name} ({empties} empty slot(s))"));
            }
        }
        if let Ok(m) = obj.g("matrix_world")?.extract::<Vec<Vec<f64>>>() {
            let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
                - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
                + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
            if det < 0.0 {
                neg_scale.push(name);
            }
        }
    }
    if !empty_slots.is_empty() {
        warnings.push(format!("empty material slots: {}", empty_slots.join(", ")));
    }
    if !vis_mismatch.is_empty() {
        warnings.push(format!(
            "viewport/render visibility mismatch ({}): {}",
            vis_mismatch.len(),
            vis_mismatch
                .iter()
                .take(20)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !neg_scale.is_empty() {
        warnings.push(format!("negative scale: {}", neg_scale.join(", ")));
    }

    // 4. Orphan summary
    let mut orphan_parts = Vec::new();
    for kind in ["meshes", "materials", "images", "node_groups", "actions"] {
        if let Ok(coll) = data.g(kind) {
            let n = coll
                .each()?
                .iter()
                .filter(|item| item.i("users").unwrap_or(1) == 0)
                .count();
            if n > 0 {
                orphan_parts.push(format!("{n} {kind}"));
            }
        }
    }
    if !orphan_parts.is_empty() {
        info.push(format!("orphan datablocks: {}", orphan_parts.join(", ")));
    }

    let mut out = format!(
        "Scene audit ({} object(s){}):\n",
        objects.len(),
        checked.line()
    );
    for e in &errors {
        out.push_str(&format!("  ERROR {e}\n"));
    }
    for w in &warnings {
        out.push_str(&format!("  WARN  {w}\n"));
    }
    for i in &info {
        out.push_str(&format!("  info  {i}\n"));
    }
    if errors.is_empty() && warnings.is_empty() {
        out.push_str("  ok\n");
    }
    out.push_str(&format!(
        "Total: {} error(s), {} warning(s). Profile Scene.\n",
        errors.len(),
        warnings.len()
    ));
    Ok(Reply::text(out))
}

/// Whether a material's node tree (or a node group in it) has an image
/// texture node with an image.
fn samples_image(tree_owner: &Obj<'_>, depth: usize) -> bool {
    let Ok(Some(tree)) = tree_owner.opt("node_tree") else {
        return false;
    };
    let Ok(nodes) = tree.g("nodes").and_then(|n| n.each()) else {
        return false;
    };
    nodes.iter().any(|n| match n.string("type").as_deref() {
        Ok("TEX_IMAGE") => n.opt("image").is_ok_and(|i| i.is_some()),
        Ok("GROUP") => depth < 8 && samples_image(n, depth + 1),
        _ => false,
    })
}

pub fn run(py: Python<'_>, a: &CheckArgs) -> OpResult {
    if a.profile == CheckProfile::Scene {
        return audit_scene(py, a);
    }
    if a.profile == CheckProfile::Heavy {
        return crate::ops::heavy::run(py, a);
    }
    if a.profile == CheckProfile::Rig {
        return crate::ops::rig_check::run(py, a);
    }
    let objects = targets(py, &a.objects)?;
    if objects.is_empty() {
        return Ok(Reply::text("No mesh objects to check."));
    }
    let evaluated = a.evaluated.unwrap_or(true);
    let unit: f64 = bpy(py)?
        .path("context.scene.unit_settings.scale_length")?
        .extract()?;
    let game = a.profile == CheckProfile::Game;
    let print = a.profile == CheckProfile::Print;
    let budget = a.max_tris.or(match a.profile {
        CheckProfile::Game => Some(GAME_TRIS),
        _ => None,
    });
    let mut out = String::new();
    let (mut errors, mut warnings, mut total_tris) = (0usize, 0usize, 0usize);

    for object in &objects {
        let borrowed = Borrowed::get(py, object, evaluated)?;
        let data = read(&borrowed.mesh, true);
        let materials: Vec<Obj<'_>> = borrowed
            .mesh
            .g("materials")
            .and_then(|m| m.each())
            .unwrap_or_default();
        let slots: Vec<bool> = materials.iter().map(|m| m.is_none()).collect();
        // Plain-colour materials do not read UVs, so collapsed UVs there are
        // often on purpose.
        let untextured = materials.iter().any(|m| !m.is_none())
            && !materials.iter().any(|m| samples_image(m, 0));
        borrowed.done();
        let s = analyze(&data?);
        total_tris += s.tris;

        let m: Vec<Vec<f64>> = object.g("matrix_world")?.extract()?;
        let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
        let scale = floats(&object.g("scale")?).unwrap_or_default();
        let dims = floats(&object.g("dimensions")?).unwrap_or_else(|| vec![0.0; 3]);
        let mods = object.g("modifiers")?.len()?;

        let mut err: Vec<String> = Vec::new();
        let mut warn: Vec<String> = Vec::new();
        let mut info: Vec<String> = Vec::new();
        if s.nonmanifold_edges > 0 {
            err.push(format!(
                "{} non-manifold edges (three or more faces share an edge)",
                s.nonmanifold_edges
            ));
        }
        if s.flipped_edges > 0 {
            err.push(format!("{} edges between faces that point opposite ways (flipped normals; recalculate outside)", s.flipped_edges));
        } else if s.closed && s.volume * det < 0.0 {
            err.push("inside-out: every normal points inward (flip normals)".into());
        }
        if s.boundary_edges > 0 {
            let msg = format!("{} boundary edges: the surface is open", s.boundary_edges);
            if print {
                err.push(format!("not watertight, {msg}"))
            } else {
                info.push(msg)
            }
        }
        if s.degenerate_faces > 0 {
            warn.push(format!("{} zero-area faces", s.degenerate_faces));
        }
        if s.zero_length_edges > 0 {
            warn.push(format!("{} zero-length edges", s.zero_length_edges));
        }
        if s.duplicate_verts > 0 {
            warn.push(format!(
                "{} vertices share a position with another (merge by distance)",
                s.duplicate_verts
            ));
        }
        if s.loose_verts > 0 || s.wire_edges > 0 {
            warn.push(format!(
                "loose geometry: {} vertices, {} edges not part of any face",
                s.loose_verts, s.wire_edges
            ));
        }
        if det < 0.0 {
            warn.push(
                "negative scale: normals flip when the transform is applied or exported".into(),
            );
        }
        if game {
            if s.ngons > 0 {
                warn.push(format!(
                    "{} n-gons (faces with 5+ sides): engines triangulate them unpredictably",
                    s.ngons
                ));
            }
            match &s.uv {
                None => warn.push("no UV map".into()),
                Some(uv) => {
                    if uv.collapsed_faces > 0 && untextured {
                        info.push(format!(
                            "{} faces have no area in UV space (no material here samples an image texture)",
                            uv.collapsed_faces
                        ));
                    } else if uv.collapsed_faces > 0 {
                        warn.push(format!(
                            "{} faces have no area in UV space",
                            uv.collapsed_faces
                        ));
                    }
                    if uv.outside > 0 {
                        info.push(format!(
                            "{} face corners have UVs outside 0-1 (fine if the texture tiles)",
                            uv.outside
                        ));
                    }
                }
            }
            if scale.iter().any(|v| (v - 1.0).abs() > 1e-4) {
                warn.push(format!(
                    "unapplied scale ({}, {}, {}): apply it before export",
                    num(scale[0]),
                    num(scale[1]),
                    num(scale[2])
                ));
            }
            if slots.iter().any(|empty| *empty) {
                warn.push("empty material slot".into());
            }
        }
        if let Some(limit) = budget
            && s.tris > limit
        {
            let msg = format!("{} triangles exceeds the budget of {limit}", s.tris);
            warn.push(msg);
        }
        if print {
            if s.shells > 1 {
                warn.push(format!(
                    "{} separate shells: slicers may treat them as separate parts",
                    s.shells
                ));
            }
            let mm: Vec<String> = dims.iter().map(|d| num(d * unit * 1000.0)).collect();
            info.push(format!("size {} x {} x {} mm", mm[0], mm[1], mm[2]));
            if s.watertight() {
                info.push(format!(
                    "volume {} cm3",
                    num((s.volume * det).abs() * unit.powi(3) * 1e6)
                ));
            }
        }
        if !evaluated && mods > 0 {
            info.push(format!("{mods} modifier(s) not included (evaluated=false)"));
        }

        out.push_str(&format!(
            "{}: {}v {}e {}f {}t | {} x {} x {} | {} shell(s) | {}\n",
            object.string("name")?,
            s.verts,
            s.edges,
            s.faces,
            s.tris,
            num(dims[0]),
            num(dims[1]),
            num(dims[2]),
            s.shells,
            if s.watertight() {
                "watertight"
            } else if s.closed {
                "closed"
            } else {
                "open"
            }
        ));
        for e in &err {
            out.push_str(&format!("  ERROR {e}\n"));
        }
        for w in &warn {
            out.push_str(&format!("  WARN  {w}\n"));
        }
        for i in &info {
            out.push_str(&format!("  info  {i}\n"));
        }
        if err.is_empty() && warn.is_empty() {
            out.push_str("  ok\n");
        }
        errors += err.len();
        warnings += warn.len();
    }
    out.push_str(&format!(
        "{} object(s), {total_tris} triangles in total: {errors} error(s), {warnings} warning(s). Profile {:?}{}.\n",
        objects.len(),
        a.profile,
        budget.map(|b| format!(", budget {b} triangles per object")).unwrap_or_default()
    ));
    Ok(Reply::text(out))
}
