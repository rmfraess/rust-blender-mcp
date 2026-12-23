//! UV unwrapping, packing, projection, transforms, transfer and audits.

use crate::error::{OpErr, OpResult, invalid};
use crate::ops::io::{call_op, op_kwargs};
use crate::ops::mesh::read;
use crate::ops::util::{matrix, mode_set, object_mode, rad, select_only};
use crate::px::{
    Obj, Px, bpy, foreach_get_bool, foreach_get_f32, foreach_get_i32, foreach_set_f32, num,
};
use crate::{kwargs, lookup};
use bmcp_geom::{
    analyze, island_directions, normal_sums, planar_basis, planar_uvs, rotate_islands, spread,
    texel_density, transform_uvs, uv_audit, uv_islands, uv_overlaps_checked,
};
use bmcp_proto::{FailKind, Failure, Reply, UvArgs, UvMethod};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};

fn unwrap(py: Python<'_>, a: &UvArgs, o: &Obj<'_>) -> Result<(), OpErr> {
    let margin = a.margin.unwrap_or(0.01).clamp(0.0, 0.5);
    let (path, base) = match a.method {
        UvMethod::Smart => (
            "uv.smart_project",
            json!({"angle_limit": rad(a.angle_limit.unwrap_or(66.0)), "island_margin": margin}),
        ),
        UvMethod::Unwrap => (
            "uv.unwrap",
            json!({"method": "ANGLE_BASED", "margin": margin}),
        ),
        UvMethod::Cube => ("uv.cube_project", json!({"scale_to_bounds": true})),
        UvMethod::Cylinder => ("uv.cylinder_project", json!({"scale_to_bounds": true})),
        UvMethod::Sphere => ("uv.sphere_project", json!({"scale_to_bounds": true})),
        UvMethod::Lightmap => (
            "uv.lightmap_pack",
            json!({"PREF_CONTEXT": "ALL_FACES", "PREF_MARGIN_DIV": (margin * 10.0).clamp(0.001, 1.0)}),
        ),
        UvMethod::Pack => ("uv.pack_islands", json!({"margin": margin})),
        UvMethod::Planar
        | UvMethod::Transform
        | UvMethod::Transfer
        | UvMethod::Audit
        | UvMethod::Align => {
            unreachable!("handled without operators")
        }
    };
    let ops = bpy(py)?.g("ops")?;
    let kw = op_kwargs(py, &ops.path(path)?, base.as_object().unwrap(), &Map::new())?;
    let sel = select_only(py, std::slice::from_ref(o))?;
    let run = || -> Result<(), OpErr> {
        mode_set(py, "EDIT")?;
        let res = call_op(py, "mesh.select_all", &kwargs!(py, "action" => "SELECT"))
            .and_then(|_| call_op(py, path, &kw));
        let back = mode_set(py, "OBJECT");
        res.and(back)
    };
    let res = run();
    sel.restore();
    res
}

/// Vertex positions of a mesh object in world space.
fn world_points(o: &Obj<'_>, co: &[f32]) -> PyResult<Vec<[f64; 3]>> {
    let m = matrix(o)?;
    Ok(co
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| {
            let (x, y, z) = (p[0] as f64, p[1] as f64, p[2] as f64);
            let row = |r: &Vec<f64>| r[0] * x + r[1] * y + r[2] * z + r[3];
            [row(&m[0]), row(&m[1]), row(&m[2])]
        })
        .collect())
}

fn write_uvs(mesh: &Obj<'_>, uv: &[f32]) -> PyResult<()> {
    let layer = mesh.path("uv_layers.active")?;
    foreach_set_f32(&layer.g("uv")?, "vector", uv)?;
    mesh.call_method0("update")?;
    Ok(())
}

/// Flat projection along an axis, in world space so neighbouring objects
/// with the same physical scale line up.
fn planar(py: Python<'_>, a: &UvArgs, o: &Obj<'_>) -> Result<String, OpErr> {
    if let Some([u, v]) = a.physical_scale
        && !(u > 0.0 && v > 0.0)
    {
        return Err(invalid(
            "physical_scale must be two positive sizes in metres, e.g. [1, 1]",
        ));
    }
    let mesh = o.g("data")?;
    let m = read(&mesh, false)?;
    let co = world_points(o, &m.co)?;
    let (sum, abs) = normal_sums(&m, &co);
    let dominant = |n: [f64; 3]| {
        let i = (0..3).max_by(|x, y| n[*x].total_cmp(&n[*y])).unwrap_or(2);
        let mut d = [0.0; 3];
        // Look from the side the faces point to (front is -Y).
        d[i] = if sum[i] < 0.0 { -1.0 } else { 1.0 };
        (d, ["X", "Y", "Z"][i])
    };
    let axis = a.axis.as_deref().unwrap_or("auto").to_ascii_lowercase();
    let (normal, said) = match axis.as_str() {
        "x" => ([1.0, 0.0, 0.0], "X".to_string()),
        "y" => ([0.0, -1.0, 0.0], "Y".to_string()),
        "z" => ([0.0, 0.0, 1.0], "Z".to_string()),
        "auto" => {
            let (d, name) = dominant(abs);
            (d, format!("{name} (auto)"))
        }
        "normal" => {
            let l = (sum[0] * sum[0] + sum[1] * sum[1] + sum[2] * sum[2]).sqrt();
            let total = abs[0] + abs[1] + abs[2];
            if l > 1e-6 * total.max(1e-12) {
                (
                    sum,
                    format!(
                        "the average normal ({}, {}, {})",
                        num(sum[0] / l),
                        num(sum[1] / l),
                        num(sum[2] / l)
                    ),
                )
            } else {
                let (d, name) = dominant(abs);
                (
                    d,
                    format!("{name} (the normals cancel out, so the main axis)"),
                )
            }
        }
        other => {
            return Err(invalid(format!(
                "unknown axis '{other}' (x, y, z, auto, normal)"
            )));
        }
    };
    let (u, v) = planar_basis(normal);
    let tile = if let Some(size) = a.physical_scale {
        let (meters_per_unit, _) = world_unit(py)?;
        Some(size.map(|meters| meters / meters_per_unit))
    } else {
        None
    };
    let uv = planar_uvs(&co, &m.loop_verts, u, v, tile).ok_or_else(|| {
        invalid(format!(
            "'{}' is flat along {said}: the projection has no extent; pick another axis",
            o.string("name").unwrap_or_default()
        ))
    })?;
    write_uvs(&mesh, &uv)?;
    Ok(match a.physical_scale {
        Some([su, sv]) => format!(
            "planar along {said}, one tile = {} x {} m",
            num(su),
            num(sv)
        ),
        None => format!("planar along {said}, fitted to 0-1"),
    })
}

fn transform(a: &UvArgs, o: &Obj<'_>) -> Result<String, OpErr> {
    let scale = a.scale.unwrap_or([1.0, 1.0]);
    if scale.iter().any(|s| *s == 0.0 || !s.is_finite()) {
        return Err(invalid("scale must be two non-zero numbers [u, v]"));
    }
    let offset = a.offset.unwrap_or([0.0, 0.0]);
    let pivot = a.pivot.unwrap_or([0.5, 0.5]);
    let rotation = a.rotation.unwrap_or(0.0);
    let mesh = o.g("data")?;
    let layer = mesh.path("uv_layers.active")?;
    let n = mesh.g("loops")?.len()?;
    let mut uv = foreach_get_f32(&layer.g("uv")?, "vector", n * 2)?;
    transform_uvs(&mut uv, scale, rad(rotation), offset, pivot);
    write_uvs(&mesh, &uv)?;
    let mut said = Vec::new();
    if a.scale.is_some() {
        said.push(format!("scaled {} x {}", num(scale[0]), num(scale[1])));
    }
    if a.rotation.is_some() {
        said.push(format!("rotated {} deg", num(rotation)));
    }
    if a.offset.is_some() {
        said.push(format!("offset ({}, {})", num(offset[0]), num(offset[1])));
    }
    Ok(format!(
        "{} about ({}, {})",
        said.join(", "),
        num(pivot[0]),
        num(pivot[1])
    ))
}

fn transfer(py: Python<'_>, source: &Obj<'_>, o: &Obj<'_>) -> Result<String, OpErr> {
    let ops = bpy(py)?.g("ops")?;
    let kw = op_kwargs(
        py,
        &ops.path("object.data_transfer")?,
        json!({
            "data_type": "UV",
            "use_object_transform": true,
            "loop_mapping": "POLYINTERP_NEAREST",
            "layers_select_src": "ACTIVE",
            "layers_select_dst": "ACTIVE",
        })
        .as_object()
        .unwrap(),
        &Map::new(),
    )?;
    let sel = select_only(py, &[source.clone(), o.clone()])?;
    let res = call_op(py, "object.data_transfer", &kw);
    sel.restore();
    res?;
    Ok(format!(
        "UVs copied from {} (nearest face, interpolated)",
        source.string("name")?
    ))
}

/// Picks the layer to work on: the named one (created when the method writes
/// a fresh layout) or the active one.
fn prepare_layer(py: Python<'_>, a: &UvArgs, o: &Obj<'_>) -> Result<(), OpErr> {
    let name = o.string("name")?;
    let mesh = o.g("data")?;
    if mesh.g("polygons")?.len()? == 0 {
        return Err(invalid(format!("'{name}' has no faces to unwrap")));
    }
    let keeps = matches!(
        a.method,
        UvMethod::Pack | UvMethod::Transform | UvMethod::Align
    );
    let verb = match a.method {
        UvMethod::Pack => "pack",
        UvMethod::Align => "align",
        _ => "transform",
    };
    let layers = mesh.g("uv_layers")?;
    if let Some(layer) = &a.layer {
        let found = layers.call_method1("get", (layer.as_str(),))?;
        let found = if !found.is_none() {
            found
        } else if keeps {
            return Err(invalid(format!(
                "'{name}' has no UV layer '{layer}' to {verb}"
            )));
        } else {
            layers.call_method("new", (), Some(&kwargs!(py, "name" => layer.as_str())))?
        };
        if found.is_none() {
            return Err(invalid(format!(
                "'{name}' cannot take another UV layer (the limit is 8)"
            )));
        }
        if found.string("name")? != *layer {
            layers.call_method1("remove", (&found,))?;
            return Err(invalid(format!(
                "'{name}' cannot create UV layer '{layer}' with that exact name. Check for an attribute conflict or a long name."
            )));
        }
        layers.setattr("active", &found)?;
    } else if layers.len()? == 0 {
        if keeps {
            return Err(invalid(format!(
                "'{name}' has no UVs to {verb}; unwrap it first"
            )));
        }
        layers.call_method("new", (), Some(&kwargs!(py, "name" => "UVMap")))?;
    }
    Ok(())
}

pub fn run(py: Python<'_>, a: &UvArgs) -> OpResult {
    if a.method == UvMethod::Audit {
        return audit(py, a);
    }
    if a.method == UvMethod::Transform
        && a.scale.is_none()
        && a.offset.is_none()
        && a.rotation.is_none()
    {
        return Err(invalid(
            "transform needs scale [u, v], offset [u, v] or rotation (degrees)",
        ));
    }
    if a.method == UvMethod::Align {
        return align(py, a);
    }
    object_mode(py)?;
    let mut objs = lookup::meshes(py, &a.objects)?;
    let source = match (&a.method, &a.source) {
        (UvMethod::Transfer, None) => {
            return Err(invalid("transfer needs the source object to copy UVs from"));
        }
        (UvMethod::Transfer, Some(s)) => {
            let src = lookup::meshes(py, std::slice::from_ref(s))?
                .into_iter()
                .next()
                .ok_or_else(|| invalid(format!("no mesh object '{s}'")))?;
            let src_name = src.string("name")?;
            if src.path("data.uv_layers")?.len()? == 0 {
                return Err(invalid(format!(
                    "source '{src_name}' has no UVs to transfer; unwrap it first"
                )));
            }
            objs.retain(|o| o.string("name").is_ok_and(|n| n != src_name));
            if objs.is_empty() {
                return Err(invalid("transfer needs target objects besides the source"));
            }
            Some(src)
        }
        _ => None,
    };
    let mut lines = Vec::new();
    let mut done_data = std::collections::HashSet::new();
    for o in &objs {
        let name = o.string("name")?;
        // Objects that share one mesh share its UVs: handle them once.
        if let Ok(data_name) = o.g("data").and_then(|d| d.string("name"))
            && !done_data.insert(data_name.clone())
        {
            lines.push(format!(
                "{name}: shares mesh '{data_name}' with an object handled above, already done"
            ));
            continue;
        }
        prepare_layer(py, a, o)?;
        let how = match a.method {
            UvMethod::Planar => Some(planar(py, a, o)?),
            UvMethod::Transform => Some(transform(a, o)?),
            UvMethod::Transfer => Some(transfer(py, source.as_ref().unwrap(), o)?),
            _ => {
                unwrap(py, a, o)?;
                None
            }
        };
        let mesh = o.g("data")?;
        let layer = mesh
            .path("uv_layers.active")
            .and_then(|l| l.string("name"))
            .unwrap_or_default();
        let stats = analyze(&read(&mesh, true)?);
        let mut line = format!("{name}: layer {layer}, {} faces", stats.faces);
        if let Some(how) = how {
            line.push_str(&format!(", {how}"));
        }
        if let Some(uv) = &stats.uv {
            if uv.collapsed_faces > 0 {
                line.push_str(&format!(", {} faces without UV area", uv.collapsed_faces));
            }
            if uv.outside > 0 {
                line.push_str(&format!(", {} corners outside 0-1", uv.outside));
            }
            if uv.collapsed_faces == 0 && uv.outside == 0 {
                line.push_str(", all inside 0-1");
            }
        }
        lines.push(line);
    }
    Ok(Reply::text(format!(
        "{:?} UVs:\n{}",
        a.method,
        lines.join("\n")
    )))
}

/// Corners whose shading normal leaves the face normal: smooth shading or
/// custom normals.
fn corner_normal_stats(mesh: &Obj<'_>) -> Option<(usize, usize)> {
    let nl = mesh.g("loops").ok()?.len().ok()?;
    let np = mesh.g("polygons").ok()?.len().ok()?;
    let corners = foreach_get_f32(&mesh.g("corner_normals").ok()?, "vector", nl * 3).ok()?;
    let faces = foreach_get_f32(&mesh.g("polygon_normals").ok()?, "vector", np * 3).ok()?;
    let starts = crate::px::foreach_get_i32(&mesh.g("polygons").ok()?, "loop_start", np).ok()?;
    let (mut smooth, mut flat) = (0, 0);
    for f in 0..np {
        let start = starts[f] as usize;
        let end = starts.get(f + 1).map(|s| *s as usize).unwrap_or(nl);
        let n = &faces[f * 3..f * 3 + 3];
        for c in start..end {
            let k = &corners[c * 3..c * 3 + 3];
            let d = n[0] * k[0] + n[1] * k[1] + n[2] * k[2];
            if d < 0.99985 {
                smooth += 1;
            } else {
                flat += 1;
            }
        }
    }
    Some((smooth, flat))
}

fn audit(py: Python<'_>, a: &UvArgs) -> OpResult {
    let objs = if a.objects.is_empty() {
        bpy(py)?
            .path("context.scene.objects")?
            .each()?
            .into_iter()
            .filter(|o| o.string("type").is_ok_and(|t| t == "MESH"))
            .collect()
    } else {
        lookup::meshes(py, &a.objects)?
    };
    if objs.is_empty() {
        return Ok(Reply::text("No mesh objects to audit."));
    }
    if a.edge.is_some() {
        one_mesh_for_edge(objs.len())?;
    }
    let (unit_scale, unit_label) = world_unit(py)?;
    let mut lines = Vec::new();
    let mut report = Vec::new();
    let mut problems = 0usize;
    for o in objs.iter().take(500) {
        if crate::runtime::cancelled() {
            return Err(audit_cancelled());
        }
        let name = o.string("name")?;
        if o.string("mode").unwrap_or_default() == "EDIT" {
            let _ = o.call_method0("update_from_editmode");
        }
        let mesh = o.g("data")?;
        let layers = mesh.g("uv_layers")?;
        let names: Vec<String> = layers
            .each()?
            .iter()
            .map(|l| l.string("name"))
            .collect::<PyResult<_>>()?;
        let layer = match &a.layer {
            Some(l) => {
                let found = layers.call_method1("get", (l.as_str(),))?;
                (!found.is_none()).then_some(found)
            }
            None => layers.opt("active")?,
        };
        let mut data = read(&mesh, false)?;
        if let Some(l) = &layer {
            data.uv = Some(foreach_get_f32(
                &l.g("uv")?,
                "vector",
                data.loop_verts.len() * 2,
            )?);
        }
        let faces = data.faces();
        let has_custom = mesh.b("has_custom_normals").unwrap_or(false);
        let corners = corner_normal_stats(&mesh);
        let mut issues = Vec::new();
        let (mut coverage, mut outside) = (0.0, false);
        let mut entry = Map::new();
        entry.insert("object".into(), json!(name));
        entry.insert("faces".into(), json!(faces));
        entry.insert("layers".into(), json!(names));
        entry.insert(
            "layer".into(),
            match &layer {
                Some(l) => json!(l.string("name")?),
                None => Value::Null,
            },
        );
        entry.insert("has_uv".into(), json!(layer.is_some()));
        match uv_audit(&data) {
            Some(u) => {
                entry.insert("coverage".into(), json!((u.coverage * 1e4).round() / 1e4));
                entry.insert("zero_area_faces".into(), json!(u.zero_area_faces));
                entry.insert("flipped_faces".into(), json!(u.flipped_faces));
                entry.insert("outside_corners".into(), json!(u.outside_corners));
                entry.insert("islands".into(), json!(u.islands));
                entry.insert("islands_outside".into(), json!(u.islands_outside));
                if u.zero_area_faces > 0 {
                    issues.push(format!("{} zero-area UV faces", u.zero_area_faces));
                }
                if u.islands_outside > 0 {
                    issues.push(format!(
                        "{} of {} islands outside 0-1",
                        u.islands_outside, u.islands
                    ));
                }
                if u.flipped_faces > 0 {
                    issues.push(format!("{} mirrored UV faces", u.flipped_faces));
                }
                (coverage, outside) = (u.coverage, u.islands_outside > 0);
                lines.push(format!(
                    "{name}: layer {}{}, {faces} faces, {} islands, coverage {}%",
                    entry["layer"].as_str().unwrap_or_default(),
                    if names.len() > 1 {
                        format!(" of {}", names.len())
                    } else {
                        String::new()
                    },
                    u.islands,
                    num(u.coverage * 100.0)
                ));
            }
            None => {
                issues.push(match &a.layer {
                    Some(l) => format!("no UV layer '{l}'"),
                    None => "no UV layer".into(),
                });
                lines.push(format!("{name}: {faces} faces"));
            }
        }
        if data.uv.is_some() {
            let co = world_points(o, &data.co)?;
            let unit = (unit_scale, unit_label);
            let tris = loop_triangles(&mesh)?;
            texel_and_direction(
                a,
                o,
                &data,
                &co,
                &tris,
                unit,
                &mut entry,
                &mut issues,
                lines.last_mut(),
            )?;
            let found = overlap_report(&data, &tris, &mut entry, &mut issues, lines.last_mut())?;
            // Area above 1 is explained by UVs outside the square, or by
            // overlaps found that add up to the excess.
            let explained = found.is_some_and(|area| outside || coverage - area <= 1.0001);
            if coverage > 1.0001 && !explained {
                issues.push("UV area above 1: tiling or overlaps".into());
            }
        }
        entry.insert("has_custom_normals".into(), json!(has_custom));
        if let Some((smooth, flat)) = corners {
            entry.insert(
                "corner_normals".into(),
                json!({"smooth_corners": smooth, "flat_corners": flat}),
            );
        }
        if has_custom {
            issues.push("custom split normals".into());
        }
        if !issues.is_empty() {
            problems += 1;
            let last = lines.last_mut().unwrap();
            last.push_str(&format!(" | {}", issues.join(", ")));
        }
        entry.insert("issues".into(), json!(issues));
        report.push(Value::Object(entry));
    }
    let mut text = format!(
        "UV audit of {} mesh(es), {problems} with findings:\n{}",
        report.len(),
        lines.join("\n")
    );
    if objs.len() > 500 {
        text.push_str(&format!("\n... {} more not audited", objs.len() - 500));
    }
    Ok(Reply {
        text,
        data: Some(json!({"objects": report})),
        blobs: Vec::new(),
    })
}

/// Longest lists of overlapping pairs and self overlaps in a reply.
const OVERLAP_LIST: usize = 20;

fn audit_cancelled() -> OpErr {
    OpErr::Fail(Failure::new(FailKind::Cancelled, "uv audit was cancelled"))
}

/// Share of the 0-1 square as a percentage for a sentence.
fn percent(area: f64) -> String {
    if area > 0.0 && area * 100.0 < 0.0005 {
        "<0.001".to_string()
    } else {
        num(area * 100.0)
    }
}

/// Says that stacked copies may be meant, without exempting them.
const STACKING_ADVISORY: &str = "advisory: stacked, mirrored or folded copies can be deliberate (shared texture space), and this check cannot tell; every detected overlap counts as a finding. Bakes and lightmaps need them apart";

/// Real UV overlaps for audit: every intersection with area, between
/// islands and inside one, is an issue, whatever made it. Areas are
/// pairwise sums, never union areas. Returns their total when the whole
/// layer was compared.
fn overlap_report(
    data: &bmcp_geom::MeshData,
    tris: &[i32],
    entry: &mut Map<String, Value>,
    issues: &mut Vec<String>,
    line: Option<&mut String>,
) -> Result<Option<f64>, OpErr> {
    let Some(o) = uv_overlaps_checked(data, tris, None, &mut crate::runtime::cancelled) else {
        return Ok(None);
    };
    if o.cancelled {
        return Err(audit_cancelled());
    }
    let sum = |list: &[bmcp_geom::IslandOverlap]| list.iter().fold(0.0, |a, x| a + x.pairwise_area);
    entry.insert(
        "uv_overlap".into(),
        json!({
            "complete": o.complete(),
            "incomplete_reason": o.incomplete,
            "valid_triangles": o.valid_triangles,
            "unchecked_triangles": o.unchecked_triangles,
            "overlapping_pairs": o.overlaps.len(),
            "self_overlapping_islands": o.self_overlaps.len(),
            "pairwise_overlap_area": o.pairwise_overlap_area,
            "pairs": o.overlaps.iter().take(OVERLAP_LIST).map(|x| json!({
                "islands": [x.faces.0, x.faces.1],
                "pairwise_area": x.pairwise_area,
            })).collect::<Vec<_>>(),
            "self_overlaps": o.self_overlaps.iter().take(OVERLAP_LIST).map(|x| json!({
                "island": x.faces.0,
                "pairwise_area": x.pairwise_area,
            })).collect::<Vec<_>>(),
            "list_limit": OVERLAP_LIST,
            "pairs_listed": o.overlaps.len().min(OVERLAP_LIST),
            "pairs_truncated": o.overlaps.len() > OVERLAP_LIST,
            "self_overlaps_listed": o.self_overlaps.len().min(OVERLAP_LIST),
            "self_overlaps_truncated": o.self_overlaps.len() > OVERLAP_LIST,
            "islands_named_by": "lowest face index",
            "areas": "pairwise: triangle-pair intersection areas summed, so spots under three or more layers count more than once; not union areas. On an incomplete scan, only what was found",
            "compared": "Blender's triangles in raw UV coordinates: UDIM tiles and wrapped repeats are not folded together",
        }),
    );
    // A stopped scan bounds the counts from below; the rounded area is only
    // what was found.
    let (floor, areas) = if o.complete() {
        ("", "pairwise overlap areas sum to")
    } else {
        (
            "at least ",
            "pairwise overlap areas found so far sum to approximately",
        )
    };
    if !o.overlaps.is_empty() {
        issues.push(format!(
            "UV overlaps: {floor}{} island pair(s); their {areas} {}% of the UV square",
            o.overlaps.len(),
            percent(sum(&o.overlaps))
        ));
    }
    if !o.self_overlaps.is_empty() {
        issues.push(format!(
            "{floor}{} UV island(s) overlap themselves; {areas} {}% of the UV square",
            o.self_overlaps.len(),
            percent(sum(&o.self_overlaps))
        ));
    }
    if let Some(why) = &o.incomplete {
        issues.push(format!("UV overlap check incomplete: {why}"));
    }
    // Lists are cut to the largest OVERLAP_LIST; the counts and areas
    // above cover every overlap found. Separate from an incomplete scan.
    let mut notes = Vec::new();
    for (count, what) in [
        (o.overlaps.len(), "overlapping island pairs"),
        (o.self_overlaps.len(), "self-overlapping islands"),
    ] {
        if count > OVERLAP_LIST {
            notes.push(format!(
                "list truncated: shows the {OVERLAP_LIST} largest of {count} {what}; all {count} count in the totals"
            ));
        }
    }
    if !o.overlaps.is_empty() || !o.self_overlaps.is_empty() {
        notes.push(STACKING_ADVISORY.to_string());
    }
    if !notes.is_empty() {
        if let Some(line) = line {
            line.push_str(&format!("; {}", notes.join("; ")));
        }
        entry.insert("notes".into(), json!(notes));
    }
    Ok(o.complete().then_some(o.pairwise_overlap_area))
}

/// Tolerance on texture direction that audit and align report against.
const DIRECTION_TOLERANCE_DEG: f64 = 3.0;

/// The world direction of align and audit: `direction`, or the edge between
/// two vertices of the object. None when neither is given.
fn world_direction(a: &UvArgs, o: &Obj<'_>, co: &[[f64; 3]]) -> Result<Option<[f64; 3]>, OpErr> {
    let d = match (a.direction, a.edge) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                "give direction [x, y, z] or edge [v0, v1], not both",
            ));
        }
        (Some(d), None) => d,
        (None, Some([v0, v1])) => {
            let n = co.len();
            if v0 >= n || v1 >= n {
                return Err(invalid(format!(
                    "edge [{v0}, {v1}] names a vertex '{}' does not have (it has {n}, indices 0-{})",
                    o.string("name")?,
                    n.saturating_sub(1)
                )));
            }
            let (p, q) = (co[v0], co[v1]);
            [q[0] - p[0], q[1] - p[1], q[2] - p[2]]
        }
        (None, None) => return Ok(None),
    };
    let l = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    if !l.is_finite() || l < 1e-12 {
        return Err(invalid(
            "the direction has no length: give a non-zero direction or two distinct vertices",
        ));
    }
    Ok(Some([d[0] / l, d[1] / l, d[2] / l]))
}

fn deg(r: f64) -> f64 {
    (r.to_degrees() * 1000.0).round() / 1000.0
}

/// An edge is two vertex indices of one mesh.
fn one_mesh_for_edge(n: usize) -> Result<(), OpErr> {
    if n == 1 {
        return Ok(());
    }
    Err(invalid(format!(
        "edge holds vertex indices of one mesh, but {n} objects match; give one object or use direction"
    )))
}

/// World units in metres, and how the density in them is called: the scene's
/// unit scale, or Blender units when the scene has no unit system.
fn world_unit(py: Python<'_>) -> Result<(f64, &'static str), OpErr> {
    let units = bpy(py)?.path("context.scene.unit_settings")?;
    let scale = units.f("scale_length")?;
    Ok(
        if units.string("system")? == "NONE" || !(scale.is_finite() && scale > 0.0) {
            (1.0, "units per UV unit")
        } else {
            (scale, "m per UV unit")
        },
    )
}

/// The corners of the triangles Blender tessellates a mesh's faces into,
/// three per triangle.
pub fn loop_triangles(mesh: &Obj<'_>) -> PyResult<Vec<i32>> {
    let _ = mesh.call_method0("calc_loop_triangles");
    let tris = mesh.g("loop_triangles")?;
    foreach_get_i32(&tris, "loops", tris.len()? * 3)
}

/// Texel density and, with a direction, island orientation for audit.
#[allow(clippy::too_many_arguments)]
fn texel_and_direction(
    a: &UvArgs,
    o: &Obj<'_>,
    data: &bmcp_geom::MeshData,
    co: &[[f64; 3]],
    tris: &[i32],
    (scale, label): (f64, &str),
    entry: &mut Map<String, Value>,
    issues: &mut Vec<String>,
    line: Option<&mut String>,
) -> Result<(), OpErr> {
    let mut said = Vec::new();
    if let Some((lo, mid, hi)) = spread(&texel_density(data, co, tris)) {
        let (lo, mid, hi) = (lo * scale, mid * scale, hi * scale);
        let r = |v: f64| (v * 1e6).round() / 1e6;
        entry.insert(
            "texel_density".into(),
            json!({"min": r(lo), "median": r(mid), "max": r(hi), "unit": label}),
        );
        said.push(format!(
            "{} {label} (min {}, max {})",
            num(mid),
            num(lo),
            num(hi)
        ));
    }
    if let Some(d) = world_direction(a, o, co)?
        && let Some(islands) = uv_islands(data)
    {
        let dirs = island_directions(data, co, &islands, d);
        let measured: Vec<_> = dirs.iter().flatten().collect();
        let off: Vec<f64> = measured.iter().map(|i| i.angle.abs()).collect();
        let worst = off.iter().copied().fold(0.0f64, f64::max);
        let over = measured
            .iter()
            .filter(|i| (i.angle.abs() + i.spread).to_degrees() > DIRECTION_TOLERANCE_DEG)
            .count();
        entry.insert(
            "orientation".into(),
            json!({
                "direction": d,
                "islands": dirs.len(),
                "islands_measured": measured.len(),
                "max_deg": deg(worst),
                "islands_over_tolerance": over,
                "tolerance_deg": DIRECTION_TOLERANCE_DEG,
                "per_island": measured.iter().take(100).map(|i| json!({
                    "island": i.island, "faces": i.faces,
                    "angle_deg": deg(i.angle), "spread_deg": deg(i.spread),
                })).collect::<Vec<_>>(),
            }),
        );
        if measured.is_empty() {
            said.push("the direction is perpendicular to every island".into());
        } else {
            said.push(format!("direction off +U by up to {} deg", num(deg(worst))));
        }
        if over > 0 {
            issues.push(format!(
                "{over} of {} islands more than {DIRECTION_TOLERANCE_DEG} deg off the direction",
                measured.len()
            ));
        }
    }
    if let Some(l) = line
        && !said.is_empty()
    {
        l.push_str(&format!(", {}", said.join(", ")));
    }
    Ok(())
}

/// method=align: rotates islands so the direction runs along +U.
fn align(py: Python<'_>, a: &UvArgs) -> OpResult {
    if a.direction.is_none() && a.edge.is_none() {
        return Err(invalid(
            "align needs direction [x, y, z] (world space) or edge [v0, v1] (two vertex indices of one object)",
        ));
    }
    object_mode(py)?;
    let objs = lookup::meshes(py, &a.objects)?;
    if a.edge.is_some() {
        one_mesh_for_edge(objs.len())?;
    }
    let mut lines = Vec::new();
    let mut report = Vec::new();
    let mut done_data = std::collections::HashSet::new();
    for o in &objs {
        let name = o.string("name")?;
        // Objects that share one mesh share its UVs: align them once.
        if let Ok(data_name) = o.g("data").and_then(|d| d.string("name"))
            && !done_data.insert(data_name.clone())
        {
            lines.push(format!(
                "{name}: shares mesh '{data_name}' with an object handled above, already done"
            ));
            continue;
        }
        prepare_layer(py, a, o)?;
        let mesh = o.g("data")?;
        let layer = mesh.path("uv_layers.active")?;
        let mut m = read(&mesh, false)?;
        let mut uv = foreach_get_f32(&layer.g("uv")?, "vector", m.loop_verts.len() * 2)?;
        m.uv = Some(uv.clone());
        let co = world_points(o, &m.co)?;
        let d = world_direction(a, o, &co)?.expect("checked above");
        let islands = uv_islands(&m).expect("the mesh has UVs");
        let n = islands.iter().max().map(|x| *x as usize + 1).unwrap_or(0);
        // The islands holding selected faces, or all of them.
        let nf = m.faces();
        let selected = foreach_get_bool(&mesh.g("polygons")?, "select", nf)?;
        let mut chosen = vec![false; n];
        for (f, isl) in islands.iter().enumerate() {
            if selected[f] != 0 {
                chosen[*isl as usize] = true;
            }
        }
        let by_selection = chosen.iter().any(|c| *c);
        if !by_selection {
            chosen = vec![true; n];
        }
        let before = island_directions(&m, &co, &islands, d);
        let rotations: Vec<Option<f64>> = (0..n)
            .map(|i| {
                if !chosen[i] {
                    return None;
                }
                before[i].as_ref().map(|b| -b.angle)
            })
            .collect();
        rotate_islands(&m, &mut uv, &islands, &rotations);
        write_uvs(&mesh, &uv)?;
        m.uv = Some(uv);
        let after = island_directions(&m, &co, &islands, d);
        let rotated: Vec<usize> = (0..n).filter(|i| rotations[*i].is_some()).collect();
        let skipped = (0..n)
            .filter(|i| chosen[*i] && before[*i].is_none())
            .count();
        let (mut residual, mut worst_face) = (0.0f64, 0.0f64);
        let mut turned = Vec::new();
        for i in &rotated {
            if let Some(x) = &after[*i] {
                residual = residual.max(x.angle.abs() + x.spread);
                worst_face = worst_face.max(x.angle.abs() + x.max_spread);
            }
            turned.push(json!({
                "island": i,
                "rotated_deg": deg(rotations[*i].unwrap_or(0.0)),
                "residual_deg": after[*i].as_ref().map(|x| deg(x.angle.abs() + x.spread)),
            }));
        }
        let within = residual.to_degrees() <= DIRECTION_TOLERANCE_DEG;
        let mut line = format!(
            "{name}: layer {}, {} of {n} island(s) rotated{}, residual {} deg{}",
            layer.string("name")?,
            rotated.len(),
            if by_selection {
                " (selected faces)"
            } else {
                ""
            },
            num(deg(residual)),
            if rotated.is_empty() {
                String::new()
            } else if within {
                format!(" (within {DIRECTION_TOLERANCE_DEG})")
            } else {
                format!(
                    " (OVER {DIRECTION_TOLERANCE_DEG}: the islands are distorted; unwrap again or split them)"
                )
            }
        );
        if skipped > 0 {
            line.push_str(&format!(
                ", {skipped} island(s) left alone (the direction is perpendicular to them)"
            ));
        }
        lines.push(line);
        report.push(json!({
            "object": name,
            "islands": n,
            "rotated": rotated.len(),
            "skipped_perpendicular": skipped,
            "by_selection": by_selection,
            "residual_deg": deg(residual),
            "max_face_deg": deg(worst_face),
            "within_tolerance": within,
            "tolerance_deg": DIRECTION_TOLERANCE_DEG,
            "direction": d,
            "per_island": turned.into_iter().take(100).collect::<Vec<_>>(),
        }));
    }
    Ok(Reply {
        text: format!(
            "Aligned UV islands to the direction along +U:\n{}",
            lines.join("\n")
        ),
        data: Some(json!({"objects": report})),
        blobs: Vec::new(),
    })
}
