//! Bulk mesh access. Geometry crosses the Python boundary as whole buffers,
//! never element by element.

use crate::error::{OpErr, OpResult, invalid};
use crate::lookup;
use crate::px::{
    Obj, Px, bpy, foreach_get_f32, foreach_get_i32, foreach_set_bool, foreach_set_f32,
    foreach_set_i32, num,
};
use bmcp_geom::MeshData;
use bmcp_proto::{MeshGetArgs, MeshSetArgs, Reply};
use pyo3::prelude::*;

/// Reads the raw arrays of a mesh in a handful of calls.
pub fn read(mesh: &Obj<'_>, with_uv: bool) -> PyResult<MeshData> {
    let verts = mesh.g("vertices")?;
    let edges = mesh.g("edges")?;
    let loops = mesh.g("loops")?;
    let polys = mesh.g("polygons")?;
    let (nv, ne, nl, np) = (verts.len()?, edges.len()?, loops.len()?, polys.len()?);
    let uv = match (with_uv, mesh.path("uv_layers.active")) {
        (true, Ok(layer)) if !layer.is_none() => {
            Some(foreach_get_f32(&layer.g("uv")?, "vector", nl * 2)?)
        }
        _ => None,
    };
    Ok(MeshData {
        co: foreach_get_f32(&verts, "co", nv * 3)?,
        edges: foreach_get_i32(&edges, "vertices", ne * 2)?,
        loop_verts: foreach_get_i32(&loops, "vertex_index", nl)?,
        loop_edges: foreach_get_i32(&loops, "edge_index", nl)?,
        loop_start: foreach_get_i32(&polys, "loop_start", np)?,
        uv,
    })
}

/// A mesh to read: the object's own data, or a temporary evaluated copy that
/// must be released with done().
pub struct Borrowed<'py> {
    pub mesh: Obj<'py>,
    pub object: Obj<'py>,
    evaluated: Option<Obj<'py>>,
}

impl<'py> Borrowed<'py> {
    pub fn get(py: Python<'py>, object: &Obj<'py>, evaluated: bool) -> Result<Self, OpErr> {
        let kind = object.string("type")?;
        if evaluated {
            let depsgraph = bpy(py)?
                .path("context")?
                .call_method0("evaluated_depsgraph_get")?;
            let ev = object.call_method1("evaluated_get", (&depsgraph,))?;
            let mesh = ev.call_method0("to_mesh").map_err(|_| {
                invalid(format!(
                    "'{}' ({kind}) has no mesh representation",
                    object.string("name").unwrap_or_default()
                ))
            })?;
            if mesh.is_none() {
                return Err(invalid(format!(
                    "'{}' ({kind}) has no mesh representation",
                    object.string("name")?
                )));
            }
            return Ok(Self {
                mesh,
                object: object.clone(),
                evaluated: Some(ev),
            });
        }
        if kind != "MESH" {
            return Err(invalid(format!(
                "'{}' is a {kind}, not a mesh; pass evaluated=true to read its converted geometry",
                object.string("name")?
            )));
        }
        if object.string("mode").unwrap_or_default() == "EDIT" {
            // Edit-mode changes live in the edit mesh until flushed.
            let _ = object.call_method0("update_from_editmode");
        }
        Ok(Self {
            mesh: object.g("data")?,
            object: object.clone(),
            evaluated: None,
        })
    }

    pub fn done(self) {
        if let Some(ev) = self.evaluated {
            let _ = ev.call_method0("to_mesh_clear");
        }
    }
}

fn fmt_f(v: f32) -> String {
    num(v as f64)
}

pub fn get(py: Python<'_>, a: &MeshGetArgs) -> OpResult {
    let object = lookup::object(py, &a.object)?;
    let borrowed = Borrowed::get(py, &object, a.evaluated)?;
    let result = get_inner(a, &borrowed);
    borrowed.done();
    result
}

fn get_inner(a: &MeshGetArgs, b: &Borrowed<'_>) -> OpResult {
    let want = |k: &str| a.include.iter().any(|i| i.eq_ignore_ascii_case(k));
    let mut d = read(&b.mesh, want("uvs"))?;
    if a.world {
        let m: Vec<Vec<f64>> = b.object.g("matrix_world")?.extract()?;
        for i in 0..d.verts() {
            let p = d.point(i);
            for (r, row) in m.iter().take(3).enumerate() {
                d.co[i * 3 + r] = (row[0] * p[0] + row[1] * p[1] + row[2] * p[2] + row[3]) as f32;
            }
        }
    }
    let (nv, nf, nl) = (d.verts(), d.faces(), d.corners());
    let mut min = [f32::MAX; 3];
    let mut max = [f32::MIN; 3];
    for i in 0..nv {
        for k in 0..3 {
            min[k] = min[k].min(d.co[i * 3 + k]);
            max[k] = max[k].max(d.co[i * 3 + k]);
        }
    }
    let mut out = format!(
        "{}{}: {nv} verts, {} edges, {nf} faces, {} tris, {nl} corners | {} space\n",
        b.object.string("name")?,
        if a.evaluated {
            " (modifiers applied)"
        } else {
            ""
        },
        d.edges.len() / 2,
        nl.saturating_sub(2 * nf),
        if a.world { "world" } else { "object" }
    );
    if nv > 0 {
        out.push_str(&format!(
            "bounds min ({}, {}, {}) max ({}, {}, {})\n",
            fmt_f(min[0]),
            fmt_f(min[1]),
            fmt_f(min[2]),
            fmt_f(max[0]),
            fmt_f(max[1]),
            fmt_f(max[2])
        ));
    }
    let layers: Vec<String> = b
        .mesh
        .g("uv_layers")?
        .each()?
        .iter()
        .filter_map(|l| l.string("name").ok())
        .collect();
    if !layers.is_empty() {
        out.push_str(&format!("uv layers: {}\n", layers.join(", ")));
    }
    let mats: Vec<String> = b
        .mesh
        .g("materials")?
        .each()?
        .iter()
        .map(|m| {
            if m.is_none() {
                "<empty>".into()
            } else {
                m.string("name").unwrap_or_default()
            }
        })
        .collect();
    if !mats.is_empty() {
        out.push_str(&format!("materials: {}\n", mats.join(", ")));
    }
    let count = a.count.unwrap_or(500).clamp(1, 20_000);
    let page = |total: usize| -> std::ops::Range<usize> {
        a.start.min(total)..a.start.saturating_add(count).min(total)
    };
    let mut section = |name: &str, total: usize, body: String| {
        let r = page(total);
        out.push_str(&format!(
            "{name} {}..{} of {total}: [{body}]\n",
            r.start, r.end
        ));
    };
    if want("verts") {
        let body: Vec<String> = page(nv)
            .map(|i| {
                format!(
                    "[{},{},{}]",
                    fmt_f(d.co[i * 3]),
                    fmt_f(d.co[i * 3 + 1]),
                    fmt_f(d.co[i * 3 + 2])
                )
            })
            .collect();
        section("verts", nv, body.join(","));
    }
    if want("normals") {
        let n = foreach_get_f32(&b.mesh.g("vertices")?, "normal", nv * 3)?;
        let body: Vec<String> = page(nv)
            .map(|i| {
                format!(
                    "[{},{},{}]",
                    fmt_f(n[i * 3]),
                    fmt_f(n[i * 3 + 1]),
                    fmt_f(n[i * 3 + 2])
                )
            })
            .collect();
        section("normals", nv, body.join(","));
    }
    if want("edges") {
        let ne = d.edges.len() / 2;
        let body: Vec<String> = page(ne)
            .map(|i| format!("[{},{}]", d.edges[i * 2], d.edges[i * 2 + 1]))
            .collect();
        section("edges", ne, body.join(","));
    }
    if want("faces") {
        let body: Vec<String> = page(nf)
            .map(|i| {
                format!(
                    "[{}]",
                    d.face(i)
                        .map(|c| d.loop_verts[c].to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                )
            })
            .collect();
        section("faces", nf, body.join(","));
    }
    if want("uvs") {
        match &d.uv {
            Some(uv) => {
                let body: Vec<String> = page(nl)
                    .map(|i| format!("[{},{}]", fmt_f(uv[i * 2]), fmt_f(uv[i * 2 + 1])))
                    .collect();
                section("uvs (per face corner)", nl, body.join(","));
            }
            None => out.push_str("uvs: the mesh has no UV layer\n"),
        }
    }
    Ok(Reply::text(out))
}

pub fn set(py: Python<'_>, a: &MeshSetArgs) -> OpResult {
    let nv = a.verts.len();
    if nv == 0 {
        return Err(invalid("verts is empty"));
    }
    let mut loop_verts: Vec<i32> = Vec::new();
    let mut loop_start: Vec<i32> = Vec::with_capacity(a.faces.len());
    for (i, f) in a.faces.iter().enumerate() {
        if f.len() < 3 {
            return Err(invalid(format!(
                "face {i} has {} vertices; a face needs at least 3",
                f.len()
            )));
        }
        if let Some(bad) = f.iter().find(|v| **v as usize >= nv) {
            return Err(invalid(format!(
                "face {i} uses vertex {bad}, but there are only {nv} vertices (0-{})",
                nv - 1
            )));
        }
        loop_start.push(loop_verts.len() as i32);
        loop_verts.extend(f.iter().map(|v| *v as i32));
    }
    if let Some((i, _)) = a
        .edges
        .iter()
        .enumerate()
        .find(|(_, e)| e[0] as usize >= nv || e[1] as usize >= nv)
    {
        return Err(invalid(format!(
            "edge {i} uses a vertex index outside 0-{}",
            nv - 1
        )));
    }
    if !a.uvs.is_empty() && a.uvs.len() != loop_verts.len() {
        return Err(invalid(format!(
            "uvs has {} entries but the faces have {} corners; give one [u, v] per face corner",
            a.uvs.len(),
            loop_verts.len()
        )));
    }

    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    let existing = data.g("objects")?.call_method1("get", (&a.object,))?;
    let (object, mesh, created) = if existing.is_none() {
        let mesh = data.g("meshes")?.call_method1("new", (&a.object,))?;
        let object = data.g("objects")?.call_method1("new", (&a.object, &mesh))?;
        let coll = match &a.collection {
            Some(c) => lookup::by_name(&data.g("collections")?, "collection", c)?,
            None => bpy.path("context.scene.collection")?,
        };
        coll.g("objects")?.call_method1("link", (&object,))?;
        if let Some(loc) = a.location {
            object.setattr("location", loc.to_vec())?;
        }
        (object, mesh, true)
    } else {
        if existing.string("type")? != "MESH" {
            return Err(invalid(format!(
                "'{}' exists and is a {}, not a mesh",
                a.object,
                existing.string("type")?
            )));
        }
        if existing.string("mode").unwrap_or_default() == "EDIT" {
            return Err(invalid(format!(
                "'{}' is in edit mode; leave edit mode first",
                a.object
            )));
        }
        let mesh = existing.g("data")?;
        if mesh.opt("shape_keys")?.is_some() {
            return Err(invalid(format!(
                "'{}' has shape keys, which would keep showing the old shape over the new geometry; remove them first",
                a.object
            )));
        }
        mesh.call_method0("clear_geometry")?;
        (existing, mesh, false)
    };

    let flat: Vec<f32> = a.verts.iter().flatten().copied().collect();
    let verts = mesh.g("vertices")?;
    verts.call_method1("add", (nv,))?;
    foreach_set_f32(&verts, "co", &flat)?;
    if !a.edges.is_empty() {
        let edges = mesh.g("edges")?;
        edges.call_method1("add", (a.edges.len(),))?;
        let flat: Vec<i32> = a.edges.iter().flatten().map(|v| *v as i32).collect();
        foreach_set_i32(&edges, "vertices", &flat)?;
    }
    if !loop_start.is_empty() {
        let loops = mesh.g("loops")?;
        loops.call_method1("add", (loop_verts.len(),))?;
        foreach_set_i32(&loops, "vertex_index", &loop_verts)?;
        let polys = mesh.g("polygons")?;
        polys.call_method1("add", (loop_start.len(),))?;
        foreach_set_i32(&polys, "loop_start", &loop_start)?;
        if a.smooth {
            foreach_set_bool(&polys, "use_smooth", &vec![1u8; loop_start.len()])?;
        }
    }
    mesh.call_method(
        "update",
        (),
        Some(&crate::kwargs!(py, "calc_edges" => true)),
    )?;
    // Before validation, which may drop faces: it keeps the UVs of the rest.
    if !a.uvs.is_empty() {
        let layers = mesh.g("uv_layers")?;
        let layer = match layers.path("active") {
            Ok(l) if !l.is_none() => l,
            _ => layers.call_method("new", (), Some(&crate::kwargs!(py, "name" => "UVMap")))?,
        };
        let flat: Vec<f32> = a.uvs.iter().flatten().copied().collect();
        foreach_set_f32(&layer.g("uv")?, "vector", &flat)?;
    }
    let fixed: bool = mesh.call_method0("validate")?.extract().unwrap_or(false);
    if let Some(name) = &a.material {
        let mat = lookup::by_name(&data.g("materials")?, "material", name)?;
        let mats = mesh.g("materials")?;
        let used = mats
            .each()?
            .iter()
            .position(|m| !m.is_none() && m.eq(&mat).unwrap_or(false));
        let slot = match used {
            Some(i) => i,
            None => {
                mats.call_method1("append", (mat,))?;
                mats.len()? - 1
            }
        };
        // New faces use the first slot, which may hold another material.
        let polys = mesh.g("polygons")?;
        if slot > 0 {
            foreach_set_i32(&polys, "material_index", &vec![slot as i32; polys.len()?])?;
        }
    }
    let mut text = format!(
        "{} mesh {}: {} verts, {} edges, {} faces.",
        if created {
            "Created"
        } else {
            "Replaced geometry of"
        },
        object.string("name")?,
        mesh.g("vertices")?.len()?,
        mesh.g("edges")?.len()?,
        mesh.g("polygons")?.len()?
    );
    if fixed {
        text.push_str(" Blender's validation removed or repaired invalid geometry (duplicate or degenerate faces).");
    }
    Ok(Reply::text(text))
}
