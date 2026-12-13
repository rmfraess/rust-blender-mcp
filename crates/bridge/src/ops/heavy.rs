//! measure action=check profile=heavy: what makes a scene heavy to render.
//! Triangles come from the evaluated (viewport) depsgraph; render-time triangles are
//! estimated from the subdivision levels; memory from the formulas in
//! bmcp_geom. Reads only (images are loaded to learn their size).

use crate::error::OpResult;
use crate::lookup;
use crate::ops::dedupe;
use crate::ops::identity::mesh_print;
use crate::ops::inventory::{census, check_cancel, image_mem, render_extra_levels, used_images};
use crate::ops::object_admin::PROXY_MODIFIER;
use crate::ops::scene::mesh_counts;
use crate::ops::util::UsersCollection;
use crate::px::{Obj, Px, bpy};
use bmcp_geom::{Fnv, human_bytes as mb, megabytes, render_bytes, subdivision_factor};
use bmcp_proto::{CheckArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

const HEAVY_TRIS: usize = 100_000;

/// Names of the collections whose objects render: not excluded from the
/// active view layer and not disabled for render, nor any parent.
fn rendered_collections(py: Python<'_>) -> PyResult<HashSet<String>> {
    fn walk(lc: &Obj<'_>, parent: bool, out: &mut HashSet<String>) -> PyResult<()> {
        let coll = lc.g("collection")?;
        let on = parent && !lc.b("exclude")? && !coll.b("hide_render")?;
        if on {
            out.insert(coll.string("name_full")?);
        }
        for child in lc.g("children")?.each()? {
            walk(&child, on, out)?;
        }
        Ok(())
    }
    let mut out = HashSet::new();
    walk(
        &bpy(py)?.path("context.view_layer.layer_collection")?,
        true,
        &mut out,
    )?;
    Ok(out)
}

fn renders(o: &Obj<'_>, rendered: &HashSet<String>, colls: &UsersCollection<'_>) -> PyResult<bool> {
    if o.b("hide_render")? {
        return Ok(false);
    }
    Ok(colls.of(o)?.iter().any(|h| rendered.contains(&h.name_full)))
}

fn count(n: u64) -> String {
    match n {
        0..=9_999 => n.to_string(),
        10_000..=999_999 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

/// Triangles one object adds at render time.
struct Row {
    name: String,
    kind: String,
    own: u64,
    instanced: u64,
    instances: u64,
    /// Own triangles at render subdivision levels (estimated).
    render: u64,
    evaluated: bool,
    /// Ratio of a viewport-only proxy Decimate: own is what the viewport
    /// shows, render and the totals count the object unproxied.
    proxy: Option<f64>,
}

/// The ratio of the viewport-only Decimate that `object proxy` adds, if the
/// object has one that is on.
fn proxy_ratio(o: &Obj<'_>) -> PyResult<Option<f64>> {
    let m = o.g("modifiers")?.call_method1("get", (PROXY_MODIFIER,))?;
    if m.is_none() || m.string("type")? != "DECIMATE" || !m.b("show_viewport")? {
        return Ok(None);
    }
    Ok(Some(m.f("ratio")?).filter(|r| *r > 0.0 && *r <= 1.0))
}

pub fn run(py: Python<'_>, a: &CheckArgs) -> OpResult {
    let top = a.top.unwrap_or(20).max(1);
    let heavy = a.max_tris.unwrap_or(HEAVY_TRIS) as u64;
    let max_subdiv = a.max_subdiv.unwrap_or(2) as i64;
    let scope: Option<HashSet<String>> = if a.objects.is_empty() {
        None
    } else {
        Some(
            lookup::objects(py, &a.objects)?
                .iter()
                .map(|o| o.string("name"))
                .collect::<PyResult<_>>()?,
        )
    };
    let census = census(py)?;
    // Numbered copies of identical materials count as the same material,
    // as dedupe would merge them first.
    let dedupe::Plan {
        meshes: dup_meshes,
        images: dup_images,
        materials: dup_materials,
        mesh_hashes: mut prints,
        ..
    } = dedupe::plan(py, dedupe::KINDS)?;
    let rendered = rendered_collections(py)?;
    let colls = UsersCollection::new(py)?;
    let objects = bpy(py)?.path("context.scene.objects")?.each()?;

    let mut rows = Vec::new();
    let mut subdiv = Vec::new();
    let mut hidden = Vec::new();
    let mut render_only = Vec::new();
    let mut coincident: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut extra_render_tris = 0u64;
    for (step, o) in objects.iter().enumerate() {
        check_cancel(step, 128)?;
        let name = o.string("name")?;
        if scope.as_ref().is_some_and(|s| !s.contains(&name)) {
            continue;
        }
        let kind = o.string("type")?;
        let weight = census.objects.get(&name);
        let is_mesh = kind == "MESH";
        let extra = if is_mesh { render_extra_levels(o)? } else { 0 };
        let proxy = if is_mesh { proxy_ratio(o)? } else { None };
        let row = match weight {
            Some(w) => Row {
                // A proxy hides triangles only in the viewport: count them back.
                render: (w.own_tris as f64 / proxy.unwrap_or(1.0) * subdivision_factor(0, extra))
                    as u64,
                own: w.own_tris,
                instanced: w.instanced_tris,
                instances: w.instances,
                name: name.clone(),
                kind: kind.clone(),
                evaluated: true,
                proxy,
            },
            None => {
                // Not evaluated (hidden): the base mesh at render levels.
                let base = match (is_mesh, o.opt("data")?) {
                    (true, Some(m)) => mesh_counts(&m)?.2 as u64,
                    _ => 0,
                };
                let mut levels = 0;
                for m in o.g("modifiers")?.each()? {
                    if matches!(m.string("type")?.as_str(), "SUBSURF" | "MULTIRES")
                        && m.b("show_render")?
                    {
                        levels += m.i("render_levels")?;
                    }
                }
                Row {
                    render: (base as f64 * subdivision_factor(0, levels)) as u64,
                    own: base,
                    instanced: 0,
                    instances: 0,
                    name: name.clone(),
                    kind: kind.clone(),
                    evaluated: false,
                    proxy: None,
                }
            }
        };
        let renders_now = renders(o, &rendered, &colls)?;
        let visible = o
            .call_method0("visible_get")
            .and_then(|v| v.is_truthy())
            .unwrap_or(false);
        if renders_now {
            if row.evaluated {
                extra_render_tris += row.render.saturating_sub(row.own);
            } else {
                extra_render_tris += row.render;
            }
        }
        if renders_now && !visible && row.render.max(row.own) > heavy {
            hidden.push(json!({"object": name, "tris": row.render.max(row.own), "estimated": !row.evaluated}));
        }

        for m in o.g("modifiers")?.each()? {
            let mkind = m.string("type")?;
            let (show_render, show_viewport) = (m.b("show_render")?, m.b("show_viewport")?);
            if matches!(mkind.as_str(), "SUBSURF" | "MULTIRES") {
                let levels = m.i("render_levels")?;
                if show_render && levels > max_subdiv {
                    subdiv.push(json!({
                        "object": name, "modifier": m.string("name")?, "type": mkind,
                        "levels": m.i("levels")?, "render_levels": levels,
                    }));
                }
            } else if show_render && !show_viewport && renders_now {
                render_only
                    .push(json!({"object": name, "modifier": m.string("name")?, "type": mkind}));
            }
        }

        // Coincident duplicates: same data, materials, modifiers and transform.
        let data_key = match o.opt("data")? {
            Some(d) if is_mesh => {
                let mesh_name = d.string("name_full")?;
                let h = match prints.get(&mesh_name) {
                    Some(h) => *h,
                    None => {
                        let h = mesh_print(&d)?
                            .map(|p| p.hash())
                            .unwrap_or_else(|_| Fnv::default().str(&mesh_name).finish());
                        prints.insert(mesh_name, h);
                        h
                    }
                };
                let slots: Vec<String> = d
                    .g("materials")?
                    .each()?
                    .iter()
                    .map(|m| {
                        if m.is_none() {
                            Ok(String::new())
                        } else {
                            m.string("name_full")
                        }
                    })
                    .collect::<PyResult<_>>()?;
                Some(format!("mesh:{h:016x}:{}", slots.join(",")))
            }
            Some(d) => Some(format!("{kind}:{}", d.string("name_full")?)),
            None => o
                .opt("instance_collection")?
                .filter(|_| o.string("instance_type").is_ok_and(|t| t == "COLLECTION"))
                .map(|c| c.string("name_full").map(|n| format!("instance:{n}")))
                .transpose()?,
        };
        if let Some(data_key) = data_key {
            let m: Vec<Vec<f64>> = o.g("matrix_world")?.extract()?;
            let q: Vec<i64> = m
                .iter()
                .flatten()
                .map(|v| (v / 1e-5).round() as i64)
                .collect();
            let mut extra_key = Vec::new();
            for slot in o.g("material_slots")?.each()? {
                if slot.string("link")? == "OBJECT" {
                    extra_key.push(
                        slot.opt("material")?
                            .map(|m| m.string("name_full"))
                            .transpose()?
                            .unwrap_or_default(),
                    );
                }
            }
            for m in o.g("modifiers")?.each()? {
                extra_key.push(format!("{}:{}", m.string("type")?, m.string("name")?));
            }
            coincident
                .entry(format!("{data_key}|{q:?}|{}", extra_key.join(",")))
                .or_default()
                .push(name.clone());
        }
        rows.push(row);
    }

    // Totals over what renders in scope.
    let in_scope = |n: &String| scope.as_ref().is_none_or(|s| s.contains(n));
    let viewport_tris: u64 = rows
        .iter()
        .filter(|r| r.evaluated)
        .map(|r| r.own + r.instanced)
        .sum();
    let instances: u64 = rows.iter().map(|r| r.instances).sum();
    let render_tris = viewport_tris + extra_render_tris;
    let unique_tris = if scope.is_none() {
        census.unique_tris
    } else {
        rows.iter()
            .filter(|r| r.evaluated)
            .map(|r| r.own)
            .sum::<u64>()
    } + extra_render_tris;

    let mut images = Vec::new();
    let mut texture_bytes = 0u64;
    for img in used_images(py)? {
        let m = image_mem(&img)?;
        texture_bytes += m.bytes;
        images.push(m);
    }
    images.sort_by(|x, y| y.bytes.cmp(&x.bytes).then(x.name.cmp(&y.name)));
    let ram = render_bytes(unique_tris, instances, texture_bytes);

    let recoverable: u64 = dup_meshes.iter().chain(&dup_images).map(|g| g.bytes).sum();
    let coincident: Vec<Vec<String>> = coincident
        .into_values()
        .filter(|v| v.len() > 1 && v.iter().any(in_scope))
        .collect();

    rows.sort_by(|x, y| {
        (y.own + y.instanced)
            .cmp(&(x.own + x.instanced))
            .then(x.name.cmp(&y.name))
    });
    let heavy_objects: Vec<&Row> = rows
        .iter()
        .filter(|r| r.own.max(r.render) + r.instanced > heavy)
        .collect();

    // Text.
    let mut out = format!(
        "Heaviness of {} object(s){}:\n",
        rows.len(),
        if scope.is_some() {
            " (objects given)"
        } else {
            ""
        }
    );
    out.push_str(&format!(
        "totals: {} triangles in the viewport ({} unique), {} instance(s); about {} at render subdivision; textures {} in {} image(s); estimated render memory {}\n",
        count(viewport_tris),
        count(unique_tris.saturating_sub(extra_render_tris)),
        count(instances),
        count(render_tris),
        mb(texture_bytes),
        images.len(),
        mb(ram),
    ));
    out.push_str("top objects by triangles (own + instances):\n");
    for (i, r) in rows.iter().take(top).enumerate() {
        if r.own + r.instanced == 0 {
            break;
        }
        let mut line = format!("  {}. {} ({}): {}", i + 1, r.name, r.kind, count(r.own));
        if !r.evaluated {
            line.push_str(" (base mesh, not evaluated)");
        }
        if r.instances > 0 {
            line.push_str(&format!(
                " + {} in {} instance(s)",
                count(r.instanced),
                count(r.instances)
            ));
        }
        if r.render > r.own {
            line.push_str(&format!(", ~{} at render", count(r.render + r.instanced)));
        }
        if let Some(p) = r.proxy {
            line.push_str(&format!(
                " [viewport proxy decimate {p}: counted unproxied at render]"
            ));
        }
        out.push_str(&line);
        out.push('\n');
    }
    if !images.is_empty() {
        out.push_str("top images by memory:\n");
        for m in images.iter().take(top) {
            out.push_str(&format!(
                "  {} {}x{}{} {}{} {}{}\n",
                m.name,
                m.size[0],
                m.size[1],
                if m.tiles > 1 {
                    format!(" x{} tiles", m.tiles)
                } else {
                    String::new()
                },
                if m.channels <= 1 { "1ch" } else { "RGBA" },
                if !m.float {
                    " 8-bit"
                } else if m.half {
                    " half"
                } else {
                    " float"
                },
                mb(m.bytes),
                if m.missing {
                    " (MISSING: pixels unreadable)"
                } else {
                    ""
                },
            ));
        }
    }
    let mut warnings = 0;
    let mut warn = |out: &mut String, text: String| {
        warnings += 1;
        out.push_str(&format!("  WARN  {text}\n"));
    };
    if !heavy_objects.is_empty() {
        let names: Vec<String> = heavy_objects
            .iter()
            .take(top)
            .map(|r| format!("{} ({})", r.name, count(r.own.max(r.render) + r.instanced)))
            .collect();
        warn(
            &mut out,
            format!(
                "{} object(s) above {} triangles: {}",
                heavy_objects.len(),
                count(heavy),
                names.join(", ")
            ),
        );
    }
    if !dup_meshes.is_empty() {
        let merged: usize = dup_meshes.iter().map(|g| g.merge.len()).sum();
        warn(
            &mut out,
            format!(
                "{merged} mesh(es) are identical copies that are not shared, {} recoverable (file action=dedupe):",
                mb(dup_meshes.iter().map(|g| g.bytes).sum())
            ),
        );
        for g in dup_meshes.iter().take(top) {
            out.push_str(&format!(
                "        {} = {} ({} users, {} triangles each, {})\n",
                g.keep,
                g.merge
                    .iter()
                    .take(6)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
                    + if g.merge.len() > 6 { ", ..." } else { "" },
                g.users,
                count(g.tris),
                mb(g.bytes)
            ));
        }
    }
    if !dup_images.is_empty() {
        let lines: Vec<String> = dup_images
            .iter()
            .take(top)
            .map(|g| format!("{} = {} ({})", g.keep, g.merge.join(", "), mb(g.bytes)))
            .collect();
        warn(
            &mut out,
            format!(
                "images loaded more than once from the same file (file action=dedupe): {}",
                lines.join("; ")
            ),
        );
    }
    if !dup_materials.is_empty() {
        let lines: Vec<String> = dup_materials
            .iter()
            .take(top)
            .map(|g| format!("{} = {}", g.keep, g.merge.join(", ")))
            .collect();
        out.push_str(&format!(
            "  info  numbered material copies identical to their original (file action=dedupe): {}\n",
            lines.join("; ")
        ));
    }
    if !coincident.is_empty() {
        let extra: usize = coincident.iter().map(|g| g.len() - 1).sum();
        warn(
            &mut out,
            format!(
                "{extra} coincident duplicate object(s) (same data, materials, modifiers and transform; delete all but one):"
            ),
        );
        for g in coincident.iter().take(top) {
            out.push_str(&format!("        {}\n", g.join(" = ")));
        }
    }
    if !subdiv.is_empty() {
        let lines: Vec<String> = subdiv
            .iter()
            .take(top)
            .map(|s| {
                format!(
                    "{}:{} render {} (viewport {})",
                    s["object"].as_str().unwrap_or_default(),
                    s["modifier"].as_str().unwrap_or_default(),
                    s["render_levels"],
                    s["levels"]
                )
            })
            .collect();
        warn(
            &mut out,
            format!(
                "render subdivision above {max_subdiv} level(s) (each level is 4x the triangles): {}",
                lines.join(", ")
            ),
        );
    }
    if !hidden.is_empty() {
        let lines: Vec<String> = hidden
            .iter()
            .take(top)
            .map(|h| {
                format!(
                    "{} ({}{})",
                    h["object"].as_str().unwrap_or_default(),
                    count(h["tris"].as_u64().unwrap_or(0)),
                    if h["estimated"].as_bool().unwrap_or(false) {
                        ", estimated"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        warn(
            &mut out,
            format!(
                "hidden in the viewport but rendered, above {} triangles: {}",
                count(heavy),
                lines.join(", ")
            ),
        );
    }
    if !render_only.is_empty() {
        let lines: Vec<String> = render_only
            .iter()
            .take(top)
            .map(|r| {
                format!(
                    "{}:{} ({})",
                    r["object"].as_str().unwrap_or_default(),
                    r["modifier"].as_str().unwrap_or_default(),
                    r["type"].as_str().unwrap_or_default()
                )
            })
            .collect();
        out.push_str(&format!(
            "  info  modifiers enabled for render only, their triangles are not counted: {}\n",
            lines.join(", ")
        ));
    }
    let missing = images.iter().filter(|m| m.missing).count();
    if missing > 0 {
        warn(
            &mut out,
            format!(
                "{missing} image(s) could not be read (missing files): their memory is not counted"
            ),
        );
    }
    if warnings == 0 {
        out.push_str("  ok\n");
    }
    out.push_str(&format!(
        "Total: {warnings} warning(s). Profile Heavy (heavy above {} triangles, subdivision above {max_subdiv}; memory figures are estimates).\n",
        count(heavy)
    ));

    let top_rows: Vec<Value> = rows
        .iter()
        .take(top)
        .filter(|r| r.own + r.instanced > 0)
        .map(|r| {
            json!({
                "name": r.name, "type": r.kind, "tris": r.own, "instanced_tris": r.instanced,
                "instances": r.instances, "total_tris": r.own + r.instanced,
                "render_tris": r.render + r.instanced, "evaluated": r.evaluated,
                "proxy_ratio": r.proxy,
            })
        })
        .collect();
    let image_rows: Vec<Value> = images
        .iter()
        .take(top)
        .map(|m| {
            json!({
                "name": m.name, "size": m.size, "channels": m.channels, "float": m.float,
                "half": m.half, "tiles": m.tiles, "bytes": m.bytes, "mb": megabytes(m.bytes),
                "missing": m.missing,
            })
        })
        .collect();
    let dup_rows: Vec<Value> = dup_meshes
        .iter()
        .map(|g| {
            json!({"keep": g.keep, "duplicates": g.merge, "users": g.users,
                   "tris": g.tris, "bytes_recoverable": g.bytes, "mb_recoverable": megabytes(g.bytes)})
        })
        .collect();
    Ok(Reply {
        text: out,
        data: Some(json!({
            "profile": "heavy",
            "totals": {
                "objects": rows.len(),
                "viewport_tris": viewport_tris,
                "unique_tris": unique_tris.saturating_sub(extra_render_tris),
                "render_tris_estimate": render_tris,
                "instances": instances,
                "images": images.len(),
                "texture_bytes": texture_bytes,
                "texture_mb": megabytes(texture_bytes),
                "render_ram_bytes_estimate": ram,
                "render_ram_mb_estimate": megabytes(ram),
                "recoverable_bytes": recoverable,
                "recoverable_mb": megabytes(recoverable),
            },
            "top": top_rows,
            "images": image_rows,
            "heavy_objects": heavy_objects.iter().map(|r| r.name.clone()).collect::<Vec<_>>(),
            "duplicate_meshes": dup_rows,
            "duplicate_images": dup_images.iter().map(|g| json!({"keep": g.keep, "duplicates": g.merge, "bytes_recoverable": g.bytes})).collect::<Vec<_>>(),
            "duplicate_materials": dup_materials.iter().map(|g| json!({"keep": g.keep, "duplicates": g.merge})).collect::<Vec<_>>(),
            "coincident": coincident,
            "subdivision": subdiv,
            "hidden_rendered": hidden,
            "render_only_modifiers": render_only,
            "warnings": warnings,
        })),
        ..Default::default()
    })
}
