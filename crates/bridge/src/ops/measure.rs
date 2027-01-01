//! Spatial questions answered with numbers: bounds, distances, ray casts
//! and intersections, all in world space with modifiers applied.

use crate::error::{OpErr, OpResult, describe, invalid};
use crate::lookup;
use crate::ops::budget::{Budget, REPLY_BYTES, more_line};
use crate::ops::io::unless_cancelled;
use crate::ops::look::{Bounds, bounds, pick_targets};
use crate::ops::util::{matrix, translation, update};
use crate::px::{Obj, Px, bpy, foreach_get_i32, num};
use bmcp_geom::closest_segments;
use bmcp_proto::{MeasureAction, MeasureArgs, RaySpec, Reply};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use serde_json::{Value, json};
use std::collections::HashMap;

type V3 = [f64; 3];
const DOWN: V3 = [0.0, 0.0, -1.0];
/// Most rays one call casts: batches, sampling grids and vertex probes.
const MAX_RAYS: usize = 20_000;
/// Most samples surface_sample takes; the spacing widens to stay under it.
const MAX_SAMPLES: usize = 2500;

fn p3(v: &[f64]) -> String {
    format!("({}, {}, {})", num(v[0]), num(v[1]), num(v[2]))
}

/// A number rounded for structured data, finite or null.
pub(crate) fn r6(v: f64) -> Value {
    if v.is_finite() {
        // Adding 0.0 turns -0.0 into 0.0.
        json!((v * 1e6).round() / 1e6 + 0.0)
    } else {
        Value::Null
    }
}

pub(crate) fn j3(v: &[f64]) -> Value {
    json!([r6(v[0]), r6(v[1]), r6(v[2])])
}

fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// A direction scaled to length 1, refused when it is zero.
pub(crate) fn unit(d: V3, what: &str) -> Result<V3, OpErr> {
    let len = dot(d, d).sqrt();
    if !len.is_finite() || len < 1e-12 {
        return Err(invalid(format!("{what} must not be zero")));
    }
    Ok([d[0] / len, d[1] / len, d[2] / len])
}

pub(crate) fn depsgraph(py: Python<'_>) -> PyResult<Obj<'_>> {
    bpy(py)?
        .path("context")?
        .call_method0("evaluated_depsgraph_get")
}

fn one_bounds(py: Python<'_>, o: &Obj<'_>) -> Result<Bounds, OpErr> {
    bounds(py, std::slice::from_ref(o))?.ok_or_else(|| {
        invalid(format!(
            "'{}' has no bounds",
            o.string("name").unwrap_or_default()
        ))
    })
}

/// Runs f on a temporary bmesh of the evaluated surface in world space.
fn with_world_bmesh<'py, T>(
    py: Python<'py>,
    o: &Obj<'py>,
    dg: &Obj<'py>,
    f: impl FnOnce(&Obj<'py>, &Bound<'py, PyDict>) -> Result<T, OpErr>,
) -> Result<T, OpErr> {
    let name = o.string("name")?;
    let bm = py.import("bmesh")?.getattr("new")?.call0()?;
    let built = (|| -> Result<T, OpErr> {
        bm.call_method1("from_object", (o, dg)).map_err(|e| {
            invalid(format!(
                "'{name}' ({}) has no surface to measure: {}",
                o.string("type").unwrap_or_default(),
                describe(py, &e)
            ))
        })?;
        bm.call_method1("transform", (o.g("matrix_world")?,))?;
        // Ray hits report face normals: bring them into world space too.
        bm.call_method0("normal_update")?;
        if bm.g("faces")?.len()? == 0 {
            return Err(invalid(format!("'{name}' has no faces to measure")));
        }
        let locals = PyDict::new(py);
        locals.set_item("bm", &bm)?;
        f(&bm, &locals)
    })();
    let _ = bm.call_method0("free");
    built
}

fn coords(py: Python<'_>, locals: &Bound<'_, PyDict>) -> PyResult<Vec<f64>> {
    py.eval(c"[c for v in bm.verts for c in v.co]", Some(locals), None)?
        .extract()
}

/// The edges of the evaluated surface in world space.
fn world_edges<'py>(py: Python<'py>, o: &Obj<'py>, dg: &Obj<'py>) -> Result<Vec<[V3; 2]>, OpErr> {
    let flat: Vec<f64> = with_world_bmesh(py, o, dg, |_, locals| {
        Ok(py
            .eval(
                c"[c for e in bm.edges for v in e.verts for c in v.co]",
                Some(locals),
                None,
            )?
            .extract()?)
    })?;
    Ok(flat
        .as_chunks::<6>()
        .0
        .iter()
        .map(|c| [[c[0], c[1], c[2]], [c[3], c[4], c[5]]])
        .collect())
}

/// A BVH tree of the evaluated surface in world space, plus its vertices.
pub(crate) fn world_tree<'py>(
    py: Python<'py>,
    o: &Obj<'py>,
    dg: &Obj<'py>,
) -> Result<(Obj<'py>, Vec<f64>), OpErr> {
    with_world_bmesh(py, o, dg, |bm, locals| {
        let coords = coords(py, locals)?;
        let tree = py
            .import("mathutils.bvhtree")?
            .getattr("BVHTree")?
            .call_method1("FromBMesh", (bm,))?;
        Ok((tree, coords))
    })
}

/// What was read of an object, or None when it has no surface. A cancel is
/// not taken for that: it ends the call.
fn surface<T>(py: Python<'_>, read: Result<T, OpErr>) -> Result<Option<T>, OpErr> {
    Ok(unless_cancelled(py, read)?.ok())
}

/// World-space points of an object: its evaluated vertices, or the corners
/// of its bounds when it has no surface. At most MAX_RAYS of them.
pub(crate) fn world_points(
    py: Python<'_>,
    o: &Obj<'_>,
    dg: &Obj<'_>,
    from_tree: Option<&[f64]>,
) -> Result<Vec<V3>, OpErr> {
    let flat = match from_tree {
        Some(c) => Some(c.to_vec()),
        None => surface(
            py,
            with_world_bmesh(py, o, dg, |_, locals| Ok(coords(py, locals)?)),
        )?,
    };
    let mut pts: Vec<V3> = match flat {
        Some(c) => c.as_chunks::<3>().0.to_vec(),
        None => match bounds(py, std::slice::from_ref(o))? {
            Some(b) => b.corners,
            None => vec![translation(o)?],
        },
    };
    if pts.len() > MAX_RAYS {
        // Keep the lowest points: they decide contact with what is below.
        pts.sort_by(|a, b| a[2].total_cmp(&b[2]));
        pts.truncate(MAX_RAYS);
    }
    Ok(pts)
}

/// Where a ray met a surface.
pub(crate) struct Hit {
    pub object: String,
    pub face: i64,
    pub point: V3,
    pub normal: V3,
    pub distance: f64,
}

impl Hit {
    fn json(&self, material: Option<String>) -> Value {
        json!({
            "object": self.object,
            "face_index": self.face,
            "point": j3(&self.point),
            "normal": j3(&self.normal),
            "distance": r6(self.distance),
            "material": material,
        })
    }
}

/// World-space BVH trees of some objects, cast against as one surface.
pub(crate) struct Surfaces<'py> {
    pub trees: Vec<(String, Obj<'py>)>,
    /// Named objects with no surface (lights, empties, curves without depth).
    pub skipped: Vec<String>,
    /// Highest point of all of them.
    pub top: f64,
}

impl<'py> Surfaces<'py> {
    pub fn build(py: Python<'py>, objs: &[Obj<'py>], dg: &Obj<'py>) -> Result<Self, OpErr> {
        let mut trees = Vec::new();
        let mut skipped = Vec::new();
        let mut top = f64::MIN;
        for o in objs {
            let name = o.string("name")?;
            match surface(py, world_tree(py, o, dg))? {
                Some((t, c)) => {
                    for z in c.iter().skip(2).step_by(3) {
                        top = top.max(*z);
                    }
                    trees.push((name, t));
                }
                None => skipped.push(name),
            }
        }
        Ok(Self {
            trees,
            skipped,
            top,
        })
    }

    pub fn names(&self) -> Vec<&str> {
        self.trees.iter().map(|(n, _)| n.as_str()).collect()
    }

    /// The nearest hit along a unit direction.
    pub fn cast(&self, origin: V3, dir: V3, max: Option<f64>) -> PyResult<Option<Hit>> {
        let mut best: Option<Hit> = None;
        for (name, tree) in &self.trees {
            let hit = match max {
                Some(m) => tree.call_method1("ray_cast", (origin.to_vec(), dir.to_vec(), m))?,
                None => tree.call_method1("ray_cast", (origin.to_vec(), dir.to_vec()))?,
            };
            let at = hit.get_item(0)?;
            if at.is_none() {
                continue;
            }
            let d: f64 = hit.get_item(3)?.extract()?;
            if best.as_ref().is_some_and(|b| b.distance <= d) {
                continue;
            }
            let p: Vec<f64> = at.extract()?;
            let n: Vec<f64> = hit.get_item(1)?.extract()?;
            best = Some(Hit {
                object: name.clone(),
                face: hit.get_item(2)?.extract()?,
                point: [p[0], p[1], p[2]],
                normal: [n[0], n[1], n[2]],
                distance: d,
            });
        }
        Ok(best)
    }

    /// The highest surface point on the vertical line through x, y.
    pub fn below(&self, x: f64, y: f64) -> PyResult<Option<Hit>> {
        if self.trees.is_empty() {
            return Ok(None);
        }
        self.cast([x, y, self.top + 1.0], DOWN, None)
    }
}

/// What rays are cast against: the whole scene, or only some objects.
enum Caster<'py> {
    Scene { scene: Obj<'py>, dg: Obj<'py> },
    Objects(Surfaces<'py>),
}

impl<'py> Caster<'py> {
    fn new(py: Python<'py>, objects: &[String], dg: &Obj<'py>) -> Result<Self, OpErr> {
        if objects.is_empty() {
            return Ok(Caster::Scene {
                scene: bpy(py)?.path("context.scene")?,
                dg: dg.clone(),
            });
        }
        let s = Surfaces::build(py, &lookup::objects(py, objects)?, dg)?;
        if s.trees.is_empty() {
            return Err(invalid(format!(
                "none of {} has a surface a ray can hit",
                s.skipped.join(", ")
            )));
        }
        Ok(Caster::Objects(s))
    }

    /// The first hit a render would show: objects hidden from rendering are
    /// looked through. `dir` is a unit vector.
    fn cast_rendered(
        &self,
        py: Python<'_>,
        origin: V3,
        dir: V3,
        max: Option<f64>,
    ) -> Result<Option<Hit>, OpErr> {
        let (mut from, mut travelled) = (origin, 0.0);
        for _ in 0..64 {
            if max.is_some_and(|m| travelled >= m) {
                break;
            }
            let Some(mut hit) = self.cast(from, dir, max.map(|m| m - travelled))? else {
                break;
            };
            if !lookup::object(py, &hit.object)?.b("hide_render")? {
                hit.distance += travelled;
                return Ok(Some(hit));
            }
            let step = hit.distance + 1e-4;
            travelled += step;
            from = std::array::from_fn(|i| from[i] + dir[i] * step);
        }
        Ok(None)
    }

    fn cast(&self, origin: V3, dir: V3, max: Option<f64>) -> PyResult<Option<Hit>> {
        let (scene, dg) = match self {
            Caster::Objects(s) => return s.cast(origin, dir, max),
            Caster::Scene { scene, dg } => (scene, dg),
        };
        let py = scene.py();
        let hit = match max {
            Some(m) => scene.call_method(
                "ray_cast",
                (dg, origin.to_vec(), dir.to_vec()),
                Some(&crate::kwargs!(py, "distance" => m)),
            )?,
            None => scene.call_method1("ray_cast", (dg, origin.to_vec(), dir.to_vec()))?,
        };
        if !hit.get_item(0)?.is_truthy()? {
            return Ok(None);
        }
        let p: Vec<f64> = hit.get_item(1)?.extract()?;
        let n: Vec<f64> = hit.get_item(2)?.extract()?;
        let point = [p[0], p[1], p[2]];
        let d = [p[0] - origin[0], p[1] - origin[1], p[2] - origin[2]];
        Ok(Some(Hit {
            object: hit.get_item(4)?.string("name")?,
            face: hit.get_item(3)?.extract()?,
            point,
            normal: [n[0], n[1], n[2]],
            distance: dot(d, d).sqrt(),
        }))
    }
}

/// Material index per face and material name per slot of one object.
type FaceMaterials = (Vec<i32>, Vec<Option<String>>);

/// Material names per face of evaluated objects, looked up once per object.
struct Materials<'py> {
    dg: Obj<'py>,
    cache: HashMap<String, Option<FaceMaterials>>,
}

impl<'py> Materials<'py> {
    fn new(dg: &Obj<'py>) -> Self {
        Self {
            dg: dg.clone(),
            cache: HashMap::new(),
        }
    }

    fn load(&self, name: &str) -> PyResult<Option<FaceMaterials>> {
        let py = self.dg.py();
        let o = bpy(py)?
            .path("data.objects")?
            .call_method1("get", (name,))?;
        if o.is_none() || o.string("type")? != "MESH" {
            return Ok(None);
        }
        let slots: Vec<Option<String>> = o
            .g("material_slots")?
            .each()?
            .iter()
            .map(|s| {
                s.opt("material")
                    .ok()
                    .flatten()
                    .and_then(|m| m.string("name").ok())
            })
            .collect();
        if slots.is_empty() {
            return Ok(Some((Vec::new(), slots)));
        }
        let ev = o.call_method1("evaluated_get", (&self.dg,))?;
        let me = ev.call_method0("to_mesh")?;
        let polys = me.g("polygons");
        let idx = polys.and_then(|p| foreach_get_i32(&p, "material_index", p.len()?));
        let _ = ev.call_method0("to_mesh_clear");
        Ok(Some((idx?, slots)))
    }

    fn of(&mut self, hit: &Hit) -> Option<String> {
        if !self.cache.contains_key(&hit.object) {
            let loaded = self.load(&hit.object).ok().flatten();
            self.cache.insert(hit.object.clone(), loaded);
        }
        let (idx, slots) = self.cache.get(&hit.object)?.as_ref()?;
        let slot = match idx.get(usize::try_from(hit.face).ok()?) {
            Some(i) => usize::try_from(*i).ok()?,
            None => 0,
        };
        slots.get(slot.min(slots.len().saturating_sub(1)))?.clone()
    }
}

/// Distance, the point it was measured from, the point on the surface.
type Closest = (f64, [f64; 3], [f64; 3]);

/// Closest approach from sampled points onto a surface.
fn nearest(tree: &Obj<'_>, coords: &[f64]) -> PyResult<Option<Closest>> {
    let n = coords.len() / 3;
    let step = (n / 20_000).max(1);
    let mut best: Option<Closest> = None;
    for i in (0..n).step_by(step) {
        let p = [coords[i * 3], coords[i * 3 + 1], coords[i * 3 + 2]];
        let hit = tree.call_method1("find_nearest", (p.to_vec(),))?;
        let loc = hit.get_item(0)?;
        if loc.is_none() {
            continue;
        }
        let d: f64 = hit.get_item(3)?.extract()?;
        if best.as_ref().is_none_or(|(bd, _, _)| d < *bd) {
            let q: Vec<f64> = loc.extract()?;
            best = Some((d, p, [q[0], q[1], q[2]]));
        }
    }
    Ok(best)
}

fn distance(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let objs = lookup::objects(py, &a.objects)?;
    if objs.len() != 2 {
        return Err(invalid(format!(
            "distance takes exactly two objects, got {}",
            objs.len()
        )));
    }
    let dg = depsgraph(py)?;
    let (na, nb) = (objs[0].string("name")?, objs[1].string("name")?);
    let (oa, ob) = (translation(&objs[0])?, translation(&objs[1])?);
    let origin_d =
        ((oa[0] - ob[0]).powi(2) + (oa[1] - ob[1]).powi(2) + (oa[2] - ob[2]).powi(2)).sqrt();
    let (ba, bb) = (one_bounds(py, &objs[0])?, one_bounds(py, &objs[1])?);
    let gap: Vec<f64> = (0..3)
        .map(|i| (ba.min[i] - bb.max[i]).max(bb.min[i] - ba.max[i]).max(0.0))
        .collect();
    let mut lines = vec![
        format!("{na} to {nb}"),
        format!(
            "origins: {} apart, offset {}",
            num(origin_d),
            p3(&[ob[0] - oa[0], ob[1] - oa[1], ob[2] - oa[2]])
        ),
        format!(
            "bounding boxes: gap {} (0 on an axis means they overlap there)",
            p3(&gap)
        ),
    ];
    let first = unless_cancelled(py, world_tree(py, &objs[0], &dg))?;
    let second = unless_cancelled(py, world_tree(py, &objs[1], &dg))?;
    match (first, second) {
        (Ok((ta, ca)), Ok((tb, cb))) => {
            let touching = ta.call_method1("overlap", (&tb,))?.len()?;
            if touching > 0 {
                lines.push(format!(
                    "surfaces: intersecting ({touching} triangle pairs cross)"
                ));
            } else {
                let ab = nearest(&tb, &ca)?;
                let ba_ = nearest(&ta, &cb)?.map(|(d, from, to)| (d, to, from));
                let best = match (ab, ba_) {
                    (Some(x), Some(y)) => Some(if x.0 <= y.0 { x } else { y }),
                    (x, y) => x.or(y),
                };
                // Two edges can pass closer than any vertex comes to a face.
                let within = best.as_ref().map_or(f64::MAX, |b| b.0);
                let best = closest_segments(
                    &world_edges(py, &objs[0], &dg)?,
                    &world_edges(py, &objs[1], &dg)?,
                    within,
                )
                .or(best);
                if let Some((d, on_a, on_b)) = best {
                    lines.push(format!(
                        "surfaces: {} apart at the closest point, {} on {na} and {} on {nb}",
                        num(d),
                        p3(&on_a),
                        p3(&on_b)
                    ));
                }
            }
        }
        (Err(e), _) | (_, Err(e)) => {
            let msg = match e {
                OpErr::Fail(f) => f.message,
                OpErr::Py(e) => describe(py, &e),
            };
            lines.push(format!("surfaces: not measured ({msg})"));
        }
    }
    Ok(Reply::text(lines.join("\n")))
}

fn hit_line(h: &Hit, material: &Option<String>) -> String {
    let mut line = format!(
        "{} at {}, {} away, normal {}, face {}",
        h.object,
        p3(&h.point),
        num(h.distance),
        p3(&h.normal),
        h.face
    );
    if let Some(m) = material {
        line.push_str(&format!(", material {m}"));
    }
    line
}

fn raycast(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let single;
    let rays: &[RaySpec] = if a.rays.is_empty() {
        single = [RaySpec {
            origin: a
                .origin
                .ok_or_else(|| invalid("raycast needs origin [x, y, z] or rays"))?,
            direction: None,
            max_distance: None,
        }];
        &single
    } else {
        &a.rays
    };
    if rays.len() > MAX_RAYS {
        return Err(invalid(format!(
            "{} rays is too many for one call (at most {MAX_RAYS})",
            rays.len()
        )));
    }
    let dg = depsgraph(py)?;
    let caster = Caster::new(py, &a.objects, &dg)?;
    let mut materials = Materials::new(&dg);
    let mut results = Vec::with_capacity(rays.len());
    let mut lines = Vec::new();
    let mut hits = 0;
    for (i, r) in rays.iter().enumerate() {
        let dir = unit(
            r.direction.or(a.direction).unwrap_or(DOWN),
            if a.rays.is_empty() {
                "direction".to_string()
            } else {
                format!("the direction of ray {i}")
            }
            .as_str(),
        )?;
        let max = r.max_distance.or(a.max_distance);
        let hit = caster.cast(r.origin, dir, max)?;
        let mut entry = json!({"ray": i, "origin": j3(&r.origin), "direction": j3(&dir)});
        match &hit {
            Some(h) => {
                hits += 1;
                let material = materials.of(h);
                if a.rays.is_empty() {
                    lines.push(format!(
                        "Hit {} at {}, {} from the origin, surface normal {}, face {}{}.",
                        h.object,
                        p3(&h.point),
                        num(h.distance),
                        p3(&h.normal),
                        h.face,
                        material
                            .as_ref()
                            .map(|m| format!(", material {m}"))
                            .unwrap_or_default()
                    ));
                } else if i < 50 {
                    lines.push(format!("{i}: {}", hit_line(h, &material)));
                }
                entry["hit"] = json!(true);
                if let (Value::Object(e), Value::Object(h)) = (&mut entry, h.json(material)) {
                    e.extend(h);
                }
            }
            None => {
                if a.rays.is_empty() {
                    lines.push(format!("No hit from {} along {}.", p3(&r.origin), p3(&dir)));
                } else if i < 50 {
                    lines.push(format!("{i}: no hit from {}", p3(&r.origin)));
                }
                entry["hit"] = json!(false);
            }
        }
        results.push(entry);
    }
    if !a.rays.is_empty() {
        let mut head = format!(
            "{} ray(s): {hits} hit, {} missed.",
            rays.len(),
            rays.len() - hits
        );
        if rays.len() > 50 {
            head.push_str(" The first 50 are listed; all are in the structured data.");
        }
        lines.insert(0, head);
    }
    Ok(Reply {
        text: lines.join("\n"),
        data: Some(json!({
            "rays": rays.len(),
            "hits": hits,
            "misses": rays.len() - hits,
            "results": results,
        })),
        ..Default::default()
    })
}

/// The region a grid covers: explicit bounds, or the bounds of the targets.
fn region(py: Python<'_>, a: &MeasureArgs) -> Result<Vec<V3>, OpErr> {
    if let Some([lo, hi]) = a.bounds {
        let mut corners = Vec::with_capacity(8);
        for x in [lo[0], hi[0]] {
            for y in [lo[1], hi[1]] {
                for z in [lo[2], hi[2]] {
                    corners.push([x, y, z]);
                }
            }
        }
        return Ok(corners);
    }
    let objs = pick_targets(py, &a.objects)?;
    match bounds(py, &objs)? {
        Some(b) => Ok(b.corners),
        None => Err(invalid(
            "nothing to sample: give objects or bounds [[x, y, z], [x, y, z]]",
        )),
    }
}

/// Positions of a centred grid of n steps covering lo..hi.
fn axis(lo: f64, hi: f64, n: usize, step: f64) -> Vec<f64> {
    let start = (lo + hi) / 2.0 - step * (n as f64 - 1.0) / 2.0;
    (0..n).map(|i| start + step * i as f64).collect()
}

fn surface_sample(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let dir = unit(a.direction.unwrap_or(DOWN), "direction")?;
    if let Some(s) = a.spacing
        && !(s.is_finite() && s > 0.0)
    {
        return Err(invalid("spacing must be a positive number of metres"));
    }
    let corners = region(py, a)?;
    let (u, v) = bmcp_geom::plane_basis(dir);
    let range = |axis: V3| {
        corners.iter().fold((f64::MAX, f64::MIN), |(lo, hi), c| {
            let d = dot(*c, axis);
            (lo.min(d), hi.max(d))
        })
    };
    let ((u0, u1), (v0, v1), (s0, s1)) = (range(u), range(v), range(dir));
    let (eu, ev) = (u1 - u0, v1 - v0);
    let mut step = a.spacing.unwrap_or((eu.max(ev) / 20.0).max(1e-6));
    let count = |step: f64, e: f64| ((e / step + 1e-9).floor() as usize).max(1);
    let requested = step;
    while count(step, eu) * count(step, ev) > MAX_SAMPLES {
        step *= 1.05;
    }
    let (nu, nv) = (count(step, eu), count(step, ev));
    let margin = 1e-3 * (eu + ev + (s1 - s0)).max(1.0);
    let start = s0 - margin;
    let max = a.max_distance.or(Some(s1 - s0 + 2.0 * margin));
    let dg = depsgraph(py)?;
    let caster = Caster::new(py, &a.objects, &dg)?;
    let mut points = Vec::new();
    let mut per_object: HashMap<String, usize> = HashMap::new();
    let (mut zmin, mut zmax, mut zsum) = (f64::MAX, f64::MIN, 0.0);
    let mut steepest: f64 = 0.0;
    for b in axis(v0, v1, nv, step) {
        for t in axis(u0, u1, nu, step) {
            let o: V3 = std::array::from_fn(|k| u[k] * t + v[k] * b + dir[k] * start);
            let Some(h) = caster.cast(o, dir, max)? else {
                continue;
            };
            let z = h.point[2];
            zmin = zmin.min(z);
            zmax = zmax.max(z);
            zsum += z;
            let facing = -dot(h.normal, dir) / dot(h.normal, h.normal).sqrt().max(1e-12);
            steepest = steepest.max(facing.abs().clamp(0.0, 1.0).acos().to_degrees());
            *per_object.entry(h.object.clone()).or_default() += 1;
            points.push(j3(&h.point));
        }
    }
    let samples = nu * nv;
    let hits = points.len();
    let mut objects: Vec<(String, usize)> = per_object.into_iter().collect();
    objects.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
    let mut text = format!(
        "Sampled {nu} x {nv} = {samples} rays along {}, spacing {}: {hits} hit, {} missed.",
        p3(&dir),
        num(step),
        samples - hits
    );
    if step > requested * 1.0001 {
        text.push_str(&format!(
            " (spacing widened from {} to stay within {MAX_SAMPLES} samples)",
            num(requested)
        ));
    }
    let z = if hits > 0 {
        let mean = zsum / hits as f64;
        text.push_str(&format!(
            "\nZ min {} max {} mean {}, steepest slope {} deg.\nHits: {}.",
            num(zmin),
            num(zmax),
            num(mean),
            num(steepest),
            objects
                .iter()
                .map(|(n, c)| format!("{n} {c}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        json!({"min": r6(zmin), "max": r6(zmax), "mean": r6(mean)})
    } else {
        Value::Null
    };
    Ok(Reply {
        text,
        data: Some(json!({
            "direction": j3(&dir),
            "spacing": r6(step),
            "grid": [nu, nv],
            "samples": samples,
            "hits": hits,
            "misses": samples - hits,
            "z": z,
            "max_slope_deg": if hits > 0 { r6(steepest) } else { Value::Null },
            "objects": objects.iter().map(|(n, c)| json!({"name": n, "hits": c})).collect::<Vec<_>>(),
            "points": points,
        })),
        ..Default::default()
    })
}

/// Vertices and polygons of the evaluated surface in world space.
fn world_mesh(
    py: Python<'_>,
    o: &Obj<'_>,
    dg: &Obj<'_>,
) -> Result<(Vec<f64>, Vec<Vec<usize>>), OpErr> {
    with_world_bmesh(py, o, dg, |_, locals| {
        py.eval(c"bm.verts.index_update()", Some(locals), None)?;
        let co = coords(py, locals)?;
        let faces: Vec<Vec<usize>> = py
            .eval(
                c"[[v.index for v in f.verts] for f in bm.faces]",
                Some(locals),
                None,
            )?
            .extract()?;
        Ok((co, faces))
    })
}

struct Extent {
    min: V3,
    max: V3,
}

impl Extent {
    fn new() -> Self {
        Self {
            min: [f64::MAX; 3],
            max: [f64::MIN; 3],
        }
    }
    fn add(&mut self, p: V3) {
        for (k, c) in p.into_iter().enumerate() {
            self.min[k] = self.min[k].min(c);
            self.max[k] = self.max[k].max(c);
        }
    }
}

/// True when every segment end meets exactly one other: closed outlines.
fn closed(segs: &[(V3, V3)]) -> bool {
    let mut ends: HashMap<[i64; 3], usize> = HashMap::new();
    for (a, b) in segs {
        for p in [a, b] {
            let key = p.map(|c| (c * 1e5).round() as i64);
            *ends.entry(key).or_default() += 1;
        }
    }
    !segs.is_empty() && ends.values().all(|n| n % 2 == 0)
}

fn section(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let origin = a
        .origin
        .ok_or_else(|| invalid("section needs origin (a point on the plane) [x, y, z]"))?;
    let normal = unit(a.direction.unwrap_or([0.0, 0.0, 1.0]), "direction")?;
    let objs: Vec<Obj<'_>> = pick_targets(py, &a.objects)?
        .into_iter()
        .filter(|o| !a.objects.is_empty() || o.string("type").is_ok_and(|t| t == "MESH"))
        .collect();
    if objs.is_empty() {
        return Ok(Reply::text("No mesh objects to cut."));
    }
    let dg = depsgraph(py)?;
    let (u, v) = bmcp_geom::plane_basis(normal);
    let mut all = Extent::new();
    let mut plane = ([f64::MAX; 2], [f64::MIN; 2]);
    let mut items = Vec::new();
    let mut lines = Vec::new();
    let mut skipped = Vec::new();
    let mut segment_list = Vec::new();
    let (mut total, mut perimeter) = (0usize, 0.0);
    for o in &objs {
        let name = o.string("name")?;
        // Bounds entirely on one side of the plane: nothing to cut.
        if let Some(b) = bounds(py, std::slice::from_ref(o))? {
            let sides: Vec<f64> = b
                .corners
                .iter()
                .map(|c| {
                    dot(
                        [c[0] - origin[0], c[1] - origin[1], c[2] - origin[2]],
                        normal,
                    )
                })
                .collect();
            if sides.iter().all(|s| *s > 1e-9) || sides.iter().all(|s| *s < -1e-9) {
                continue;
            }
        }
        let Some((co, faces)) = surface(py, world_mesh(py, o, &dg))? else {
            skipped.push(name);
            continue;
        };
        let segs = bmcp_geom::plane_section(&co, &faces, origin, normal);
        if segs.is_empty() {
            continue;
        }
        let mut ext = Extent::new();
        let mut length = 0.0;
        for (p, q) in &segs {
            let d = [q[0] - p[0], q[1] - p[1], q[2] - p[2]];
            length += dot(d, d).sqrt();
            for x in [*p, *q] {
                ext.add(x);
                all.add(x);
                let rel = [x[0] - origin[0], x[1] - origin[1], x[2] - origin[2]];
                for (k, axis) in [u, v].iter().enumerate() {
                    let c = dot(rel, *axis);
                    plane.0[k] = plane.0[k].min(c);
                    plane.1[k] = plane.1[k].max(c);
                }
            }
            if segment_list.len() < 2000 {
                segment_list.push(json!([j3(p), j3(q)]));
            }
        }
        let is_closed = closed(&segs);
        lines.push(format!(
            "{name}: {} segment(s), length {}, {}, from {} to {}",
            segs.len(),
            num(length),
            if is_closed { "closed" } else { "open" },
            p3(&ext.min),
            p3(&ext.max)
        ));
        items.push(json!({
            "name": name,
            "segments": segs.len(),
            "perimeter": r6(length),
            "closed": is_closed,
            "min": j3(&ext.min),
            "max": j3(&ext.max),
        }));
        total += segs.len();
        perimeter += length;
    }
    let mut text = format!(
        "Plane through {} with normal {} cuts {} of {} object(s): {total} segment(s), perimeter {}.",
        p3(&origin),
        p3(&normal),
        items.len(),
        objs.len(),
        num(perimeter)
    );
    let mut data = json!({
        "origin": j3(&origin),
        "normal": j3(&normal),
        "intersected": items.len(),
        "checked": objs.len(),
        "segments": total,
        "perimeter": r6(perimeter),
        "objects": items,
        "u_axis": j3(&u),
        "v_axis": j3(&v),
        "segment_list": segment_list,
        "truncated": total > 2000,
    });
    if total > 0 {
        text.push('\n');
        text.push_str(&lines.join("\n"));
        text.push_str(&format!(
            "\nSection bounds {} to {}; in the plane {} x {} along {} and {}.",
            p3(&all.min),
            p3(&all.max),
            num(plane.1[0] - plane.0[0]),
            num(plane.1[1] - plane.0[1]),
            p3(&u),
            p3(&v)
        ));
        data["min"] = j3(&all.min);
        data["max"] = j3(&all.max);
        data["plane_min"] = json!([r6(plane.0[0]), r6(plane.0[1])]);
        data["plane_max"] = json!([r6(plane.1[0]), r6(plane.1[1])]);
    }
    if !skipped.is_empty() {
        text.push_str(&format!("\nNot cut (no surface): {}.", skipped.join(", ")));
    }
    Ok(Reply {
        text,
        data: Some(data),
        ..Default::default()
    })
}

/// Angle in degrees between an object's local +Z and world +Z.
pub(crate) fn tilt_deg(o: &Obj<'_>) -> PyResult<f64> {
    let m = matrix(o)?;
    let z = [m[0][2], m[1][2], m[2][2]];
    let len = dot(z, z).sqrt();
    Ok(if len < 1e-12 {
        0.0
    } else {
        (z[2] / len).clamp(-1.0, 1.0).acos().to_degrees()
    })
}

/// Signed vertical clearance of points above a surface: the smallest one,
/// with the surface it was measured to, and how many points had none below.
pub(crate) fn clearance(
    surf: &Surfaces<'_>,
    pts: &[V3],
) -> PyResult<(Option<(f64, String)>, usize)> {
    let mut best: Option<(f64, String)> = None;
    let mut missing = 0;
    for p in pts {
        match surf.below(p[0], p[1])? {
            Some(h) => {
                let gap = p[2] - h.point[2];
                if best.as_ref().is_none_or(|(g, _)| gap < *g) {
                    best = Some((gap, h.object));
                }
            }
            None => missing += 1,
        }
    }
    Ok((best, missing))
}

/// One cast as a sentence, for the single-ray style outputs.
fn describe_cast(
    materials: &mut Materials<'_>,
    origin: V3,
    dir: V3,
    hit: Option<Hit>,
) -> Result<String, OpErr> {
    Ok(match hit {
        None => format!("No hit from {} along {}.", p3(&origin), p3(&dir)),
        Some(h) => {
            let material = materials
                .of(&h)
                .map(|m| format!(", material {m}"))
                .unwrap_or_default();
            format!(
                "Hit {} at {}, {} from the origin, surface normal {}, face {}{material}.",
                h.object,
                p3(&h.point),
                num(h.distance),
                p3(&h.normal),
                h.face
            )
        }
    })
}

/// Flood fill over shared edges: (faces, min, max) of every island of `obj`
/// in world space, the largest first.
const ISLANDS: &std::ffi::CStr = cr#"
import bmesh
bm = bmesh.new()
try:
    bm.from_object(obj, dg)
    bm.transform(obj.matrix_world)
    seen, out = set(), []
    for start in bm.faces:
        if start in seen:
            continue
        seen.add(start)
        stack, count = [start], 0
        lo, hi = [1e30] * 3, [-1e30] * 3
        while stack:
            face = stack.pop()
            count += 1
            for vert in face.verts:
                for k in range(3):
                    lo[k] = min(lo[k], vert.co[k])
                    hi[k] = max(hi[k], vert.co[k])
            for edge in face.edges:
                for linked in edge.link_faces:
                    if linked not in seen:
                        seen.add(linked)
                        stack.append(linked)
        out.append((count, lo, hi))
    out.sort(key=lambda island: -island[0])
finally:
    bm.free()
"#;

fn islands(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let objs = if a.objects.is_empty() {
        pick_targets(py, &[])?
            .into_iter()
            .filter(|o| o.string("type").is_ok_and(|t| t == "MESH"))
            .collect()
    } else {
        lookup::objects(py, &a.objects)?
    };
    if objs.is_empty() {
        return Ok(Reply::text("No mesh objects to inspect."));
    }
    let dg = depsgraph(py)?;
    let mut lines = Vec::new();
    for obj in &objs {
        let name = obj.string("name")?;
        if obj.string("type")? != "MESH" {
            continue;
        }
        let locals = PyDict::new(py);
        locals.set_item("obj", obj)?;
        locals.set_item("dg", &dg)?;
        py.run(ISLANDS, Some(&locals), None)?;
        let summary: Vec<(usize, Vec<f64>, Vec<f64>)> = locals
            .get_item("out")?
            .ok_or_else(|| invalid("islands produced no result"))?
            .extract()?;
        lines.push(format!("{name}: {} island(s)", summary.len()));
        for (idx, (faces, mn, mx)) in summary.iter().take(25).enumerate() {
            let sz = [mx[0] - mn[0], mx[1] - mn[1], mx[2] - mn[2]];
            lines.push(format!(
                "  #{}: {faces} face(s), min {} max {} size {}",
                idx + 1,
                p3(mn),
                p3(mx),
                p3(&sz)
            ));
        }
        if summary.len() > 25 {
            lines.push(format!("  ... ({} more island(s))", summary.len() - 25));
        }
    }
    Ok(Reply::text(lines.join("\n")))
}

fn nearest_points(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    if a.points.is_empty() {
        return Err(invalid(
            "nearest needs at least one world-space point in points",
        ));
    }
    let objs = if a.objects.is_empty() {
        pick_targets(py, &[])?
            .into_iter()
            .filter(|o| o.string("type").is_ok_and(|t| t == "MESH"))
            .collect()
    } else {
        lookup::objects(py, &a.objects)?
    };
    if objs.is_empty() {
        return Err(invalid("no mesh objects available to measure against"));
    }
    let dg = depsgraph(py)?;
    let mut trees = Vec::new();
    for obj in &objs {
        if let Some((tree, _)) = surface(py, world_tree(py, obj, &dg))? {
            trees.push((obj.string("name")?, tree));
        }
    }
    if trees.is_empty() {
        return Err(invalid("none of the target objects have measurable faces"));
    }
    struct NearestHit {
        dist: f64,
        name: String,
        point: Vec<f64>,
        normal: Vec<f64>,
        face: i64,
    }
    let mut lines = Vec::new();
    for pt in &a.points {
        let mut best: Option<NearestHit> = None;
        for (name, tree) in &trees {
            let hit = match a.max_distance {
                Some(d) => tree.call_method1("find_nearest", (pt.to_vec(), d))?,
                None => tree.call_method1("find_nearest", (pt.to_vec(),))?,
            };
            let loc = hit.get_item(0)?;
            if loc.is_none() {
                continue;
            }
            let dist: f64 = hit.get_item(3)?.extract()?;
            if best.as_ref().is_none_or(|b| dist < b.dist) {
                best = Some(NearestHit {
                    dist,
                    name: name.clone(),
                    point: loc.extract()?,
                    normal: hit.get_item(1)?.extract()?,
                    face: hit.get_item(2)?.extract()?,
                });
            }
        }
        match best {
            Some(h) => lines.push(format!(
                "{} -> {} at {}, dist {}, normal {}, face {}",
                p3(pt),
                h.name,
                p3(&h.point),
                num(h.dist),
                p3(&h.normal),
                h.face
            )),
            None => lines.push(format!("{} -> no surface within range", p3(pt))),
        }
    }
    Ok(Reply::text(lines.join("\n")))
}

fn camera_pick(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    if a.pixels.is_empty() {
        return Err(invalid(
            "camera_pick needs normalized [x, y] coordinates (0..1, top-left origin) in pixels",
        ));
    }
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let cam = match &a.camera {
        Some(name) => {
            let c = lookup::object(py, name)?;
            if c.string("type")? != "CAMERA" {
                return Err(invalid(format!("'{name}' is not a camera")));
            }
            c
        }
        None => {
            let c = scene.g("camera")?;
            if c.is_none() {
                return Err(invalid("the scene has no active camera"));
            }
            c
        }
    };
    let dg = depsgraph(py)?;
    let caster = Caster::new(py, &[], &dg)?;
    let mut materials = Materials::new(&dg);
    let locals = PyDict::new(py);
    locals.set_item("scene", &scene)?;
    locals.set_item("cam", &cam)?;
    let cam_name = cam.string("name")?;
    let mut lines = vec![format!("Camera pick via {cam_name}:")];
    for &[px, py_coord] in &a.pixels {
        if !(0.0..=1.0).contains(&px) || !(0.0..=1.0).contains(&py_coord) {
            return Err(invalid(format!(
                "pixel [{px}, {py_coord}] must be normalized in 0..1"
            )));
        }
        locals.set_item("px", px)?;
        locals.set_item("py_c", py_coord)?;
        let (origin, dir): (Vec<f64>, Vec<f64>) = py
            .eval(
                c"(lambda frame, mw: (
                    (lambda tr, br, bl, tl: (
                        (lambda p: (
                            (list(mw.translation), list((p - mw.translation).normalized()))
                            if cam.data.type != 'ORTHO'
                            else (list(p), list((mw.to_3x3() @ __import__('mathutils').Vector((0.0, 0.0, -1.0))).normalized()))
                        ))(tl.lerp(tr, px).lerp(bl.lerp(br, px), py_c))
                    ))(mw @ frame[0], mw @ frame[1], mw @ frame[2], mw @ frame[3])
                ))(cam.data.view_frame(scene=scene), cam.matrix_world)",
                Some(&locals),
                None,
            )?
            .extract()?;
        let origin = [origin[0], origin[1], origin[2]];
        let dir = [dir[0], dir[1], dir[2]];
        let hit = caster.cast_rendered(py, origin, dir, a.max_distance)?;
        let res = describe_cast(&mut materials, origin, dir, hit)?;
        lines.push(format!("  [{}, {}] -> {res}", num(px), num(py_coord)));
    }
    Ok(Reply::text(lines.join("\n")))
}

fn placement(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    if a.ground.is_empty() {
        return Err(invalid(
            "placement needs ground: the surface objects things should stand on",
        ));
    }
    let objs = lookup::objects(py, &a.objects)?;
    let dg = depsgraph(py)?;
    let ground_objs = lookup::objects(py, &a.ground)?;
    let ground = Surfaces::build(py, &ground_objs, &dg)?;
    if ground.trees.is_empty() {
        return Err(invalid(format!(
            "none of the ground objects ({}) has a surface",
            ground.skipped.join(", ")
        )));
    }
    let tol = a.tolerance.unwrap_or(0.01).abs();
    let max_tilt = a.max_tilt_deg.unwrap_or(1.0).abs();
    let exclude: Vec<(String, Bounds, Option<Obj<'_>>)> = if a.exclude.is_empty() {
        Vec::new()
    } else {
        lookup::objects(py, &a.exclude)?
            .iter()
            .map(|o| -> Result<_, OpErr> {
                Ok((
                    o.string("name")?,
                    one_bounds(py, o)?,
                    surface(py, world_tree(py, o, &dg))?.map(|(t, _)| t),
                ))
            })
            .collect::<Result<_, _>>()?
    };
    let ground_names = ground.names();
    let mut items = Vec::new();
    let mut flagged = Vec::new();
    let mut fine = Vec::new();
    let mut issue_count = 0;
    for o in &objs {
        let name = o.string("name")?;
        if ground_names.contains(&name.as_str()) {
            continue;
        }
        let tree = surface(py, world_tree(py, o, &dg))?;
        let pts = world_points(py, o, &dg, tree.as_ref().map(|(_, c)| c.as_slice()))?;
        let mut issues = Vec::new();
        let (gap, missing) = clearance(&ground, &pts)?;
        match &gap {
            None => issues.push("no ground beneath it".to_string()),
            Some((g, on)) if *g > tol => issues.push(format!("floating {} above {on}", num(*g))),
            Some((g, on)) if *g < -tol => issues.push(format!("sunk {} into {on}", num(-g))),
            _ => {}
        }
        if gap.is_some() && missing > 0 {
            issues.push(format!(
                "{missing} of {} point(s) overhang the ground",
                pts.len()
            ));
        }
        let tilt = tilt_deg(o)?;
        if tilt > max_tilt {
            issues.push(format!(
                "tilted {} deg from upright (max {})",
                num(tilt),
                num(max_tilt)
            ));
        }
        let mut hits = Vec::new();
        if !exclude.is_empty() {
            let b = one_bounds(py, o)?;
            for (ex, eb, etree) in &exclude {
                if *ex == name
                    || (0..2).any(|k| b.min[k] > eb.max[k] + tol || eb.min[k] > b.max[k] + tol)
                {
                    continue;
                }
                let Some(et) = etree else {
                    continue;
                };
                let crossing = match &tree {
                    Some((t, _)) => t.call_method1("overlap", (et,))?.len()? > 0,
                    None => false,
                };
                let kind = if crossing {
                    Some("crosses")
                } else {
                    let top = eb.max[2].max(b.max[2]) + 1.0;
                    let mut over = false;
                    for p in pts.iter().take(4000) {
                        let hit =
                            et.call_method1("ray_cast", (vec![p[0], p[1], top], DOWN.to_vec()))?;
                        if !hit.get_item(0)?.is_none() {
                            over = true;
                            break;
                        }
                    }
                    over.then_some("stands over")
                };
                if let Some(kind) = kind {
                    issues.push(format!("{kind} {ex}"));
                    hits.push(json!({"object": ex, "kind": kind.replace(' ', "_")}));
                }
            }
        }
        issue_count += issues.len();
        let ok = issues.is_empty();
        if ok {
            fine.push(name.clone());
        } else {
            flagged.push(format!("{name}: {}", issues.join("; ")));
        }
        items.push(json!({
            "name": name,
            "gap": gap.as_ref().map(|(g, _)| r6(*g)),
            "ground": gap.as_ref().map(|(_, on)| on.clone()),
            "tilt_deg": r6(tilt),
            "exclude": hits,
            "issues": issues,
            "ok": ok,
        }));
    }
    let mut text = format!(
        "Placement of {} object(s) on {}: {issue_count} issue(s) on {} object(s).",
        items.len(),
        ground_names.join(", "),
        flagged.len()
    );
    for f in &flagged {
        text.push('\n');
        text.push_str(f);
    }
    if !fine.is_empty() {
        text.push_str(&format!(
            "\nOK (gap within {}, tilt within {} deg{}): {}.",
            num(tol),
            num(max_tilt),
            if exclude.is_empty() {
                ""
            } else {
                ", clear of exclude"
            },
            fine.join(", ")
        ));
    }
    Ok(Reply {
        text,
        data: Some(json!({
            "checked": items.len(),
            "issues": issue_count,
            "tolerance": r6(tol),
            "max_tilt_deg": r6(max_tilt),
            "items": items,
        })),
        ..Default::default()
    })
}

fn overlaps(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let objs: Vec<Obj<'_>> = if a.objects.is_empty() {
        pick_targets(py, &[])?
            .into_iter()
            .filter(|o| o.string("type").is_ok_and(|t| t == "MESH"))
            .collect()
    } else {
        lookup::objects(py, &a.objects)?
    };
    if objs.len() < 2 {
        return Ok(Reply::text("Fewer than two objects: nothing can overlap."));
    }
    if objs.len() > 120 {
        return Err(invalid(format!(
            "{} objects is too many to compare pairwise; name the ones that matter",
            objs.len()
        )));
    }
    let dg = depsgraph(py)?;
    let names: Vec<String> = objs
        .iter()
        .map(|o| o.string("name"))
        .collect::<PyResult<_>>()?;
    let boxes: Vec<Bounds> = objs
        .iter()
        .map(|o| one_bounds(py, o))
        .collect::<Result<_, _>>()?;
    let mut trees: Vec<Option<Option<Obj<'_>>>> = vec![None; objs.len()];
    let mut found = Vec::new();
    let mut skipped = Vec::new();
    for i in 0..objs.len() {
        for j in i + 1..objs.len() {
            let apart = (0..3).any(|k| {
                boxes[i].min[k] > boxes[j].max[k] + 1e-6 || boxes[j].min[k] > boxes[i].max[k] + 1e-6
            });
            if apart {
                continue;
            }
            for k in [i, j] {
                if trees[k].is_none() {
                    let t = surface(py, world_tree(py, &objs[k], &dg))?.map(|(t, _)| t);
                    if t.is_none() && !skipped.contains(&names[k]) {
                        skipped.push(names[k].clone());
                    }
                    trees[k] = Some(t);
                }
            }
            if let (Some(Some(ta)), Some(Some(tb))) = (&trees[i], &trees[j]) {
                let n = ta.call_method1("overlap", (tb,))?.len()?;
                if n > 0 {
                    found.push(format!(
                        "{} x {}: {n} triangle pairs cross",
                        names[i], names[j]
                    ));
                }
            }
        }
    }
    let mut text = if found.is_empty() {
        format!("No intersecting surfaces among {} objects.", objs.len())
    } else {
        format!(
            "{} intersecting pair(s) among {} objects:\n{}",
            found.len(),
            objs.len(),
            found.join("\n")
        )
    };
    text.push_str("\nAn object entirely inside another does not count: only crossing surfaces do.");
    if !skipped.is_empty() {
        text.push_str(&format!(
            "\nNot checked (no surface): {}.",
            skipped.join(", ")
        ));
    }
    Ok(Reply::text(text))
}

pub fn run(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    update(py);
    match a.action {
        MeasureAction::Bounds => {
            let objs = if a.objects.is_empty() {
                pick_targets(py, &[])?
            } else {
                lookup::objects(py, &a.objects)?
            };
            if objs.is_empty() {
                return Ok(Reply::text("No visible objects."));
            }
            if a.offset >= objs.len() {
                return Err(invalid(format!(
                    "offset {} is past the last of {} object(s)",
                    a.offset,
                    objs.len()
                )));
            }
            // One line per object, up to limit (default 200) and the reply budget.
            let mut budget = Budget::new(REPLY_BYTES);
            let mut lines = Vec::new();
            for o in objs
                .iter()
                .skip(a.offset)
                .take(a.limit.unwrap_or(200).max(1))
            {
                let b = one_bounds(py, o)?;
                let line = format!(
                    "{}: min {} max {} size {}",
                    o.string("name")?,
                    p3(&b.min),
                    p3(&b.max),
                    p3(&b.size())
                );
                if !budget.take(line.len() + 1) {
                    break;
                }
                lines.push(line);
            }
            if let Some(more) = more_line(objs.len(), a.offset, lines.len(), budget.full()) {
                lines.push(more);
            }
            if objs.len() > 1 {
                let all = bounds(py, &objs)?.unwrap();
                lines.push(format!(
                    "all {}: min {} max {} size {} centre {}",
                    objs.len(),
                    p3(&all.min),
                    p3(&all.max),
                    p3(&all.size()),
                    p3(&all.center())
                ));
            }
            Ok(Reply::text(lines.join("\n")))
        }
        MeasureAction::Distance => distance(py, a),
        MeasureAction::Raycast => raycast(py, a),
        MeasureAction::Overlaps => overlaps(py, a),
        MeasureAction::SurfaceSample => surface_sample(py, a),
        MeasureAction::Section => section(py, a),
        MeasureAction::Placement => placement(py, a),
        // Routed to check::run before it gets here.
        MeasureAction::Check => Err(invalid("check is handled by the dispatcher")),
        MeasureAction::Islands => islands(py, a),
        MeasureAction::Nearest => nearest_points(py, a),
        MeasureAction::CameraPick => camera_pick(py, a),
    }
}
