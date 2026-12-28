//! Mesh processing in one call: cleanup, reduction, shading, hulls and
//! booleans. Topology edits go through bmesh, heavier ones through a
//! temporary modifier.

use crate::error::{OpErr, OpResult, describe, invalid};
use crate::ops::io::call_op;
use crate::ops::mesh::{Borrowed, read};
use crate::ops::modifier::apply_one;
use crate::ops::scene::{evaluated_counts, mesh_counts};
use crate::ops::util::{matrix, object_mode, rad, remove_orphans, select_only, update};
use crate::ops::uv::loop_triangles;
use crate::px::{Obj, Px, bpy, foreach_set_bool};
use crate::rna::assign;
use crate::transport::JobKey;
use crate::{kwargs, lookup, runtime};
use bmcp_geom::{Gaps, Solid, Surface, surface};
use bmcp_proto::{MeshEditArgs, MeshEditOp, Reply};
use pyo3::exceptions::PyKeyboardInterrupt;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PySet};
use serde_json::{Value, json};
use std::ffi::CStr;

/// Defines pick(bm, domain, indices, slots, lo, hi, mw): the vertices, edges
/// and faces a MeshSelect matches, each list sorted by index.
const PICK: &CStr = cr#"
def pick(bm, domain, indices, slots, lo, hi, mw):
    seqs = {"VERT": bm.verts, "EDGE": bm.edges, "FACE": bm.faces}
    for seq in seqs.values():
        seq.ensure_lookup_table()
    seq = seqs[domain]
    bad = [i for i in indices if i >= len(seq)]
    if bad:
        raise ValueError("%s indices out of range (the mesh has %d): %s" % (domain.lower(), len(seq), bad[:10]))
    wanted = set(indices)
    def center(e):
        if domain == "FACE":
            return e.calc_center_median()
        if domain == "EDGE":
            return (e.verts[0].co + e.verts[1].co) / 2
        return e.co
    def inside(e):
        if lo is None:
            return True
        p = center(e)
        if mw is not None:
            p = mw @ p
        return all(lo[i] <= p[i] <= hi[i] for i in range(3))
    def material(e):
        if slots is None:
            return True
        faces = [e] if domain == "FACE" else e.link_faces
        return any(f.material_index in slots for f in faces)
    chosen = [e for e in seq if (not wanted or e.index in wanted) and material(e) and inside(e)]
    if domain == "FACE":
        faces = chosen
        edges = {e for f in faces for e in f.edges}
        verts = {v for f in faces for v in f.verts}
    elif domain == "EDGE":
        edges = set(chosen)
        verts = {v for e in edges for v in e.verts}
        faces = [f for f in bm.faces if all(e in edges for e in f.edges)]
    else:
        verts = set(chosen)
        edges = [e for e in bm.edges if all(v in verts for v in e.verts)]
        faces = [f for f in bm.faces if all(v in verts for v in f.verts)]
    key = lambda e: e.index
    return sorted(verts, key=key), sorted(edges, key=key), sorted(faces, key=key)
"#;

/// Turns the faces that are not in `before` to match their neighbours.
/// Recalculating every normal would undo ones that point inward on purpose.
const ORIENT_NEW: &CStr = cr#"
bm.normal_update()
for face in [f for f in bm.faces if f not in before]:
    for loop in face.loops:
        kept = [l for l in loop.edge.link_loops if l.face in before]
        if kept:
            # Faces that agree walk their shared edge in opposite directions.
            if kept[0].vert == loop.vert:
                face.normal_flip()
            break
"#;

/// A MeshSelect resolved for one object.
struct Pick<'py> {
    domain: &'static str,
    indices: Vec<usize>,
    /// Material slots whose faces match.
    slots: Option<Vec<usize>>,
    bounds: Option<([f64; 3], [f64; 3])>,
    /// World matrix, when bounds are in world space.
    matrix: Option<Obj<'py>>,
}

/// How many elements of each kind a selection picked.
#[derive(Clone, Copy)]
struct Picked {
    verts: usize,
    edges: usize,
    faces: usize,
}

impl Picked {
    fn describe(&self) -> String {
        format!(
            "{} face(s), {} edge(s), {} vert(s)",
            self.faces, self.edges, self.verts
        )
    }
}

struct Bm<'py> {
    bm: Obj<'py>,
    ops: Obj<'py>,
    /// Globals for eval: bm, bmesh, and V, E, F (the selected vertices,
    /// edges and faces, or all of them).
    scope: Bound<'py, PyDict>,
}

impl<'py> Bm<'py> {
    fn py(&self) -> Python<'py> {
        self.bm.py()
    }

    /// A Python expression over the bmesh (named bm) and the selection (V,
    /// E, F): element filters that would otherwise cost one call per element.
    fn eval(&self, expr: &CStr) -> PyResult<Obj<'py>> {
        // As globals, so lambdas and nested scopes can see it too.
        self.py().eval(expr, Some(&self.scope), None)
    }

    /// Makes a value visible to eval under this name.
    fn set(&self, name: &str, value: impl IntoPyObject<'py>) -> PyResult<()> {
        self.scope.set_item(name, value)
    }

    fn op(&self, name: &str, kw: &Bound<'py, PyDict>) -> Result<Obj<'py>, OpErr> {
        self.ops
            .getattr(name)?
            .call((&self.bm,), Some(kw))
            .map_err(|e| {
                invalid(format!(
                    "bmesh.ops.{name} failed: {}",
                    describe(self.py(), &e)
                ))
            })
    }

    /// Fills V, E and F with what the selection matches (everything without
    /// one) and reports the counts of a real selection.
    fn pick(&self, pick: Option<&Pick<'py>>) -> Result<Option<Picked>, OpErr> {
        let py = self.py();
        let Some(p) = pick else {
            self.set("V", self.eval(c"list(bm.verts)")?)?;
            self.set("E", self.eval(c"list(bm.edges)")?)?;
            self.set("F", self.eval(c"list(bm.faces)")?)?;
            return Ok(None);
        };
        py.run(PICK, Some(&self.scope), None)?;
        let (lo, hi) = match p.bounds {
            Some((lo, hi)) => (Some(lo.to_vec()), Some(hi.to_vec())),
            None => (None, None),
        };
        let got = self
            .scope
            .get_item("pick")?
            .ok_or_else(|| invalid("the selection helper is missing"))?
            .call1((
                &self.bm,
                p.domain,
                p.indices.clone(),
                p.slots.clone(),
                lo,
                hi,
                p.matrix.clone(),
            ))
            .map_err(|e| invalid(format!("select failed: {}", describe(py, &e))))?;
        let (v, e, f) = (got.get_item(0)?, got.get_item(1)?, got.get_item(2)?);
        let picked = Picked {
            verts: v.len()?,
            edges: e.len()?,
            faces: f.len()?,
        };
        self.set("V", v)?;
        self.set("E", e)?;
        self.set("F", f)?;
        Ok(Some(picked))
    }
}

/// Runs f on a bmesh of the mesh, with V, E and F set from the selection,
/// and writes the result back. Fails when a selection matches nothing.
fn with_bmesh<'py>(
    py: Python<'py>,
    mesh: &Obj<'py>,
    pick: Option<&Pick<'py>>,
    f: impl FnOnce(&Bm<'py>) -> Result<(), OpErr>,
) -> Result<Option<Picked>, OpErr> {
    let bmesh = py.import("bmesh")?;
    let bm = bmesh.getattr("new")?.call0()?;
    bm.call_method1("from_mesh", (mesh,))?;
    let scope = PyDict::new(py);
    scope.set_item("bm", &bm)?;
    scope.set_item("bmesh", &bmesh)?;
    let handle = Bm {
        bm: bm.clone(),
        ops: bmesh.getattr("ops")?,
        scope,
    };
    let result = handle.pick(pick).and_then(|picked| {
        if let (Some(p), Some(n)) = (pick, picked) {
            let count = match p.domain {
                "VERT" => n.verts,
                "EDGE" => n.edges,
                _ => n.faces,
            };
            if count == 0 {
                return Err(invalid(format!(
                    "select matched no {} on '{}'",
                    p.domain.to_lowercase(),
                    mesh.string("name")?
                )));
            }
        }
        f(&handle).map(|_| picked)
    });
    if result.is_ok() {
        bm.call_method1("to_mesh", (mesh,))?;
    }
    bm.call_method0("free")?;
    let picked = result?;
    mesh.call_method0("update")?;
    Ok(picked)
}

/// Adds a modifier at the top of the stack and applies it.
fn through_modifier(
    py: Python<'_>,
    o: &Obj<'_>,
    kind: &str,
    props: &[(&str, Value)],
) -> Result<(), OpErr> {
    const NAME: &str = "_bmcp_edit";
    let mods = o.g("modifiers")?;
    let m = mods.call_method1("new", (NAME, kind))?;
    for (k, v) in props {
        assign(py, &m, k, v)?;
    }
    let last = mods.len()? - 1;
    if last > 0 {
        mods.call_method1("move", (last, 0))?;
    }
    apply_one(py, o, NAME)?;
    let left = mods.call_method1("get", (NAME,))?;
    if !left.is_none() {
        mods.call_method1("remove", (left,))?;
        return Err(invalid(format!(
            "the {kind} modifier could not be applied to '{}' (is the mesh empty?)",
            o.string("name")?
        )));
    }
    Ok(())
}

fn shade(mesh: &Obj<'_>, smooth: bool) -> PyResult<()> {
    let polys = mesh.g("polygons")?;
    foreach_set_bool(&polys, "use_smooth", &vec![smooth as u8; polys.len()?])?;
    mesh.call_method0("update")?;
    Ok(())
}

fn direction(mode: Option<&str>) -> Result<&'static str, OpErr> {
    Ok(match mode.unwrap_or("POSITIVE_X").to_uppercase().as_str() {
        "POSITIVE_X" | "+X" | "X" => "X",
        "NEGATIVE_X" | "-X" => "-X",
        "POSITIVE_Y" | "+Y" | "Y" => "Y",
        "NEGATIVE_Y" | "-Y" => "-Y",
        "POSITIVE_Z" | "+Z" | "Z" => "Z",
        "NEGATIVE_Z" | "-Z" => "-Z",
        other => {
            return Err(invalid(format!(
                "unknown symmetrize mode '{other}' (POSITIVE_X, NEGATIVE_X, POSITIVE_Y, NEGATIVE_Y, POSITIVE_Z, NEGATIVE_Z)"
            )));
        }
    })
}

/// Defines extrude(bm, faces, distance, delta, individual), returning how
/// many faces were moved.
const EXTRUDE: &CStr = cr#"
from mathutils import Vector

def extrude(bm, faces, distance, delta, individual):
    if individual:
        new = bmesh.ops.extrude_discrete_faces(bm, faces=faces)["faces"]
        bm.normal_update()
        for f in new:
            vec = Vector(delta) if delta is not None else f.normal * distance
            bmesh.ops.translate(bm, verts=list(f.verts), vec=vec)
        return len(new)
    geom = bmesh.ops.extrude_face_region(bm, geom=faces)["geom"]
    # The region op leaves the original faces in place: drop them.
    bmesh.ops.delete(bm, geom=faces, context="FACES")
    verts = [g for g in geom if isinstance(g, bmesh.types.BMVert)]
    top = set(g for g in geom if isinstance(g, bmesh.types.BMFace))
    bm.normal_update()
    if delta is not None:
        bmesh.ops.translate(bm, verts=verts, vec=Vector(delta))
    else:
        moves = []
        for v in verts:
            n = Vector()
            for f in v.link_faces:
                if f in top:
                    n += f.normal
            if n.length > 0:
                moves.append((v, n.normalized() * distance))
        for v, m in moves:
            v.co += m
    return len(top)
"#;

/// Defines capture(me) and restore(me): custom split normals parked in a
/// corner attribute that bmesh carries through topology edits. For edits that
/// rebuild the mesh (decimate), source(o) keeps an unmodified copy to transfer
/// them back from, and drop(k) removes it.
const NORMALS: &CStr = cr#"
import bpy

NAME = "_bmcp_normals"

def source(o):
    k = o.copy()
    k.data = o.data.copy()
    k.modifiers.clear()
    bpy.context.scene.collection.objects.link(k)
    return k

def drop(k):
    me = k.data
    bpy.data.objects.remove(k)
    if me.users == 0:
        bpy.data.meshes.remove(me)

def capture(me):
    buf = [0.0] * (3 * len(me.loops))
    me.corner_normals.foreach_get("vector", buf)
    old = me.attributes.get(NAME)
    if old is not None:
        me.attributes.remove(old)
    me.attributes.new(NAME, "FLOAT_VECTOR", "CORNER").data.foreach_set("vector", buf)

def restore(me):
    a = me.attributes.get(NAME)
    if a is None:
        return False
    buf = [0.0] * (3 * len(a.data))
    a.data.foreach_get("vector", buf)
    me.attributes.remove(me.attributes[NAME])
    me.normals_split_custom_set([buf[i:i + 3] for i in range(0, len(buf), 3)])
    return bool(me.has_custom_normals)
"#;

/// Copies custom normals from `source` onto `o` by nearest face corner.
fn transfer_normals(py: Python<'_>, o: &Obj<'_>, source: &Obj<'_>) -> Result<(), OpErr> {
    const NAME: &str = "_bmcp_normals";
    let mods = o.g("modifiers")?;
    let m = mods.call_method1("new", (NAME, "DATA_TRANSFER"))?;
    m.setattr("object", source)?;
    m.setattr("use_object_transform", false)?;
    m.setattr("use_loop_data", true)?;
    m.setattr("data_types_loops", PySet::new(py, ["CUSTOM_NORMAL"])?)?;
    m.setattr("loop_mapping", "POLYINTERP_NEAREST")?;
    let last = mods.len()? - 1;
    if last > 0 {
        mods.call_method1("move", (last, 0))?;
    }
    apply_one(py, o, NAME)?;
    let left = mods.call_method1("get", (NAME,))?;
    if !left.is_none() {
        mods.call_method1("remove", (left,))?;
        return Err(invalid("could not carry the custom normals over"));
    }
    Ok(())
}

fn normals_call<'py>(py: Python<'py>, func: &str, mesh: &Obj<'py>) -> Result<Obj<'py>, OpErr> {
    let scope = PyDict::new(py);
    py.run(NORMALS, Some(&scope), None)?;
    scope
        .get_item(func)?
        .ok_or_else(|| invalid("the normals helper is missing"))?
        .call1((mesh,))
        .map_err(|e| {
            invalid(format!(
                "could not keep the custom normals: {}",
                describe(py, &e)
            ))
        })
}

/// Ops that understand select, and the domain a selection defaults to.
fn select_domain(op: MeshEditOp) -> Option<&'static str> {
    use MeshEditOp::*;
    match op {
        Bevel | SetSharp => Some("EDGE"),
        // Loose edges and vertices have no face to be selected by.
        DeleteLoose => Some("VERT"),
        Merge | Normals | Flip | Triangulate | Quads | FillHoles | Degenerate | Dissolve
        | ShadeSmooth | ShadeFlat | Symmetrize | Extrude | Inset | SetFaceMaterial => Some("FACE"),
        Decimate | Subdivide | Remesh | ShadeAuto | ConvexHull | Boolean | SeparateLoose
        | SeparateMaterial | SetGeometry => None,
    }
}

/// Ops whose custom normals preserve_normals can carry over.
fn keeps_normals(op: MeshEditOp) -> bool {
    use MeshEditOp::*;
    matches!(
        op,
        Triangulate | Dissolve | Quads | Merge | Degenerate | ShadeSmooth | ShadeAuto | Decimate
    )
}

fn parse_domain(domain: &str) -> Result<&'static str, OpErr> {
    Ok(match domain.to_lowercase().as_str() {
        "face" | "faces" | "polygon" | "polygons" => "FACE",
        "edge" | "edges" => "EDGE",
        "vert" | "verts" | "vertex" | "vertices" => "VERT",
        other => {
            return Err(invalid(format!(
                "unknown select domain '{other}' (face, edge, vert)"
            )));
        }
    })
}

/// The material slots of o that hold this material (by name, else by slot
/// number).
fn slots_of(o: &Obj<'_>, wanted: &str) -> Result<Vec<usize>, OpErr> {
    let mut names = Vec::new();
    for slot in o.g("material_slots")?.each()? {
        names.push(match slot.opt("material")? {
            Some(m) => m.string("name")?,
            None => String::new(),
        });
    }
    let found: Vec<usize> = (0..names.len()).filter(|&i| names[i] == wanted).collect();
    if !found.is_empty() {
        return Ok(found);
    }
    if let Ok(i) = wanted.parse::<usize>()
        && i < names.len()
    {
        return Ok(vec![i]);
    }
    let listed: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{i}: {}", if n.is_empty() { "(empty)" } else { n }))
        .collect();
    Err(invalid(format!(
        "'{}' has no material slot '{wanted}'; slots: {}",
        o.string("name")?,
        if listed.is_empty() {
            "none".into()
        } else {
            listed.join(", ")
        }
    )))
}

fn resolve_pick<'py>(a: &MeshEditArgs, o: &Obj<'py>) -> Result<Option<Pick<'py>>, OpErr> {
    let Some(sel) = &a.select else {
        return Ok(None);
    };
    let default = select_domain(a.op).unwrap_or("FACE");
    let domain = match &sel.domain {
        Some(d) => parse_domain(d)?,
        None => default,
    };
    let slots = sel
        .material
        .as_deref()
        .map(|m| slots_of(o, m))
        .transpose()?;
    let bounds = sel.bounds.map(|[p, q]| {
        let lo = [p[0].min(q[0]), p[1].min(q[1]), p[2].min(q[2])];
        let hi = [p[0].max(q[0]), p[1].max(q[1]), p[2].max(q[2])];
        (lo, hi)
    });
    let matrix = match sel.space.as_deref().map(str::to_lowercase).as_deref() {
        None | Some("world") | Some("global") => Some(o.g("matrix_world")?),
        Some("local") | Some("object") => None,
        Some(other) => {
            return Err(invalid(format!(
                "unknown select space '{other}' (world, local)"
            )));
        }
    };
    Ok(Some(Pick {
        domain,
        indices: sel.indices.clone().unwrap_or_default(),
        slots,
        bounds,
        matrix,
    }))
}

/// The slot of o holding this material, added when missing. An object
/// without slots first gets an empty one, so the other faces keep showing
/// no material.
fn material_slot(py: Python<'_>, o: &Obj<'_>, name: &str) -> Result<usize, OpErr> {
    let mat = lookup::by_name(&bpy(py)?.path("data.materials")?, "material", name)?;
    let mat_name = mat.string("name")?;
    let slots = o.g("material_slots")?.each()?;
    for (i, slot) in slots.iter().enumerate() {
        if let Some(m) = slot.opt("material")?
            && m.string("name")? == mat_name
        {
            return Ok(i);
        }
    }
    let mats = o.path("data.materials")?;
    if slots.is_empty() {
        mats.call_method1("append", (py.None(),))?;
    }
    mats.call_method1("append", (&mat,))?;
    Ok(o.g("material_slots")?.len()? - 1)
}

/// The boolean solver identifier this Blender knows for a name: FAST is
/// called FLOAT since Blender 4.5.
fn boolean_solver(py: Python<'_>, want: Option<&str>) -> Result<String, OpErr> {
    let prop = bpy(py)?
        .path("types.BooleanModifier.bl_rna.properties")?
        .get_item("solver")?;
    let known: Vec<String> = prop
        .g("enum_items")?
        .each()?
        .iter()
        .map(|i| i.string("identifier"))
        .collect::<PyResult<_>>()?;
    let want = want.unwrap_or("EXACT").to_uppercase();
    let candidates: &[&str] = match want.as_str() {
        "FAST" | "FLOAT" => &["FLOAT", "FAST"],
        other => &[other],
    };
    candidates
        .iter()
        .find(|c| known.iter().any(|k| k == *c))
        .map(|c| c.to_string())
        .ok_or_else(|| {
            invalid(format!(
                "unknown boolean solver '{want}' ({})",
                known.join(", ")
            ))
        })
}

fn boolean_operation(mode: Option<&str>) -> Result<&'static str, OpErr> {
    Ok(match mode.unwrap_or("difference").to_uppercase().as_str() {
        "UNION" => "UNION",
        "DIFFERENCE" | "SUBTRACT" => "DIFFERENCE",
        "INTERSECT" | "INTERSECTION" => "INTERSECT",
        other => {
            return Err(invalid(format!(
                "unknown boolean mode '{other}' (union, difference, intersect)"
            )));
        }
    })
}

/// The solver for one target, and whether it replaces the one asked for:
/// Blender 5.3's MANIFOLD adds instead of removing, and the reverse, when
/// exactly one of the two objects is mirrored.
fn target_solver(solver: String, o: &Obj<'_>, cutter: &Obj<'_>) -> PyResult<(String, bool)> {
    if solver == "MANIFOLD" && (determinant(o)? < 0.0) != (determinant(cutter)? < 0.0) {
        return Ok(("EXACT".into(), true));
    }
    Ok((solver, false))
}

/// The world matrix of o without its translation.
fn linear(o: &Obj<'_>) -> PyResult<[[f64; 3]; 3]> {
    let m = matrix(o)?;
    Ok(std::array::from_fn(|i| std::array::from_fn(|j| m[i][j])))
}

fn determinant(o: &Obj<'_>) -> PyResult<f64> {
    let [a, b, c] = linear(o)?;
    Ok(
        a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
            + a[2] * (b[0] * c[1] - b[1] * c[0]),
    )
}

/// The evaluated surface of o in world space, or why it is not known. With
/// `live` its modifiers must have been evaluated. A cancel stays an error.
fn evaluated_surface(py: Python<'_>, o: &Obj<'_>, live: bool) -> PyResult<Result<Surface, String>> {
    let got = (|| -> Result<Option<Surface>, OpErr> {
        if live {
            let depsgraph = bpy(py)?.path("context.evaluated_depsgraph_get")?.call0()?;
            let evaluated = o.call_method1("evaluated_get", (depsgraph,))?;
            if !evaluated.b("is_evaluated")? {
                return Err(invalid(
                    "Blender does not evaluate it (disabled in viewports or in an excluded collection)",
                ));
            }
        }
        let borrowed = Borrowed::get(py, o, true)?;
        let data = read(&borrowed.mesh, false)
            .and_then(|data| Ok((data, loop_triangles(&borrowed.mesh)?)));
        borrowed.done();
        let (data, tris) = data?;
        Ok(surface(&data, &tris, linear(o)?))
    })();
    let got = match got {
        Ok(Some(s)) => Ok(s),
        Ok(None) => Err("a position is not finite or the scale is zero".into()),
        Err(OpErr::Py(e)) if e.is_instance_of::<PyKeyboardInterrupt>(py) => return Err(e),
        Err(e) => Err(e.message(py)),
    };
    // The flag also shows a cancel whose exception was lost while reading.
    Ok(unless_interrupted(py, Ok(got))?.and_then(|s| s))
}

/// What a boolean did to one target.
struct Verdict {
    data: Value,
    text: String,
    /// The geometry changed; None when that is not known.
    changed: Option<bool>,
    /// The target was not changed, or not the way the operation should.
    failed: bool,
}

/// A number with so many significant digits.
fn sig(v: f64, count: i32) -> String {
    if v == 0.0 {
        return "0".into();
    }
    let digits = count - 1 - v.abs().log10().floor() as i32;
    if !(0..=count + 5).contains(&digits) {
        let short = format!("{v:.*e}", count as usize - 1);
        return format!("{:e}", short.parse().unwrap_or(v));
    }
    let s = format!("{v:.*}", digits as usize);
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').into()
    } else {
        s
    }
}

/// Compares a target before and after a boolean. `unit` is the length of one
/// Blender unit in metres.
fn boolean_verdict(
    operation: &str,
    before: &Result<Surface, String>,
    after: &Result<Surface, String>,
    unit: f64,
) -> Verdict {
    let (b, a) = match (before, after) {
        (Ok(b), Ok(a)) => (b, a),
        (Err(e), _) | (_, Err(e)) => {
            return Verdict {
                data: json!({"changed": null, "checked": false, "reason": e, "before": null, "after": null, "warnings": []}),
                text: format!("; result not checked: {e}"),
                changed: None,
                failed: false,
            };
        }
    };
    let changed = !b.same_as(a);
    let mut warnings = Vec::new();
    if !changed {
        warnings.push(format!(
            "the geometry did not change: the cutter {}",
            match operation {
                "UNION" => "added nothing",
                _ => "removed nothing",
            }
        ));
    }
    let (reason, facts, text) = match (&b.solid, &a.solid) {
        (Ok(sb), Ok(sa)) if !b.is_empty() => {
            // A target that was inside out may come back either way round.
            let (vb, va) = if sb.volume < 0.0 {
                (-sb.volume, sa.volume.abs())
            } else {
                (sb.volume, sa.volume)
            };
            let noise = a.volume_noise;
            let same_volume = (va - vb).abs() <= noise;
            if changed {
                if operation == "UNION" && sa.pieces > sb.pieces {
                    warnings.push(format!(
                        "the union left more solid pieces than before ({} -> {}): a part is not joined",
                        sb.pieces, sa.pieces
                    ));
                }
                match operation {
                    "UNION" | "DIFFERENCE" if same_volume => warnings.push(
                        "the volume change is too small to judge at this size or distance from the object origin".into(),
                    ),
                    "UNION" if va < vb => warnings.push("the union lowered the volume".into()),
                    "DIFFERENCE" if va > vb => {
                        warnings.push("the subtraction raised the volume".into());
                    }
                    _ => {}
                }
                if va < -noise {
                    warnings.push("the result is inside out".into());
                }
            }
            let cubic = unit.powi(3);
            let facts = |s: &Solid, v: f64| {
                json!({
                    "volume": format!("{:.6e}", v * cubic).parse::<f64>().unwrap_or(v * cubic),
                    "pieces": s.pieces,
                    "cavities": s.cavities,
                    "through_holes": s.holes,
                })
            };
            let mut text = format!("; volume {}", sig(vb * cubic, 4));
            if !same_volume {
                // As many digits as it takes to tell the two apart.
                let (b, a) = (4..=17)
                    .map(|n| (sig(vb * cubic, n), sig(va * cubic, n)))
                    .find(|(b, a)| b != a)
                    .unwrap_or_default();
                text = format!("; volume {b} -> {a}");
            }
            text.push_str(" m3");
            if !same_volume && vb > 0.0 {
                let percent = (va - vb) / vb * 1e2;
                let sign = if va > vb { "+" } else { "" };
                let short = match (percent * 1e2).round() / 1e2 {
                    0.0 => sig(percent, 2),
                    rounded => sig(rounded, 4),
                };
                text.push_str(&format!(" ({sign}{short}%)"));
            }
            for (what, b, a) in [
                ("solid pieces", sb.pieces, sa.pieces),
                ("sealed cavities", sb.cavities, sa.cavities),
                ("through-holes", sb.holes, sa.holes),
            ] {
                if a != b {
                    text.push_str(&format!(", {what} {b} -> {a}"));
                } else if a > 0 {
                    text.push_str(&format!(", {what} {a}"));
                }
            }
            (None, [facts(sb, vb), facts(sa, va)], text)
        }
        (sb, sa) => {
            if let (Ok(sb), Err(g)) = (sb, sa)
                && g.open_edges + g.crowded_edges == 0
            {
                warnings.push(format!(
                    "the result now {}: the {} probably faces inward",
                    open_because(g),
                    if sb.volume < 0.0 { "target" } else { "cutter" }
                ));
            }
            let why = match (sb, sa) {
                (Err(g), _) => format!("the target {}", open_because(g)),
                (_, Err(g)) => format!("the result {}", open_because(g)),
                _ => "the target had no faces".into(),
            };
            let text = format!("; volume and holes not checked: {why}");
            (Some(why), [Value::Null, Value::Null], text)
        }
    };
    let [facts_before, facts_after] = facts;
    let warned: String = warnings.iter().map(|w| format!("; WARNING: {w}")).collect();
    Verdict {
        failed: !warnings.is_empty(),
        data: json!({
            "changed": changed,
            "checked": reason.is_none(),
            "reason": reason,
            "before": facts_before,
            "after": facts_after,
            "warnings": warnings,
        }),
        text: format!("{warned}{text}"),
        changed: Some(changed),
    }
}

fn open_because(g: &Gaps) -> String {
    if g.open_edges > 0 {
        format!("is open ({} boundary edge(s))", g.open_edges)
    } else if g.crowded_edges > 0 {
        format!(
            "is not closed ({} edge(s) shared by three or more faces)",
            g.crowded_edges
        )
    } else if g.inward_pieces > 0 {
        format!("has {} piece(s) facing inward", g.inward_pieces)
    } else {
        format!(
            "has faces pointing opposite ways ({} edge(s))",
            g.flipped_edges
        )
    }
}

/// What one edit did besides changing counts.
#[derive(Default)]
struct Done {
    picked: Option<Picked>,
    /// Some when preserve_normals was asked: whether custom normals were
    /// carried over (false: the mesh had none).
    normals: Option<bool>,
    /// The modifier left on the object by a non-destructive boolean.
    modifier: Option<String>,
    /// The solver a boolean used, and whether it replaced the one asked for.
    solver: Option<(String, bool)>,
    /// Elements changed, for ops that do not change counts.
    changed: Option<usize>,
    /// The mesh had custom normals that the edit rebuilt without being asked
    /// to keep them.
    normals_changed: bool,
}

fn one(
    py: Python<'_>,
    a: &MeshEditArgs,
    o: &Obj<'_>,
    cutter: Option<&Obj<'_>>,
) -> Result<Done, OpErr> {
    let mesh = o.g("data")?;
    let pick = resolve_pick(a, o)?;
    let custom = mesh.b("has_custom_normals")?;
    let had_normals = a.preserve_normals && custom;
    // Decimate rebuilds the mesh, so corners cannot be matched by index.
    let rebuilt = a.op == MeshEditOp::Decimate;
    let mut source = None;
    if had_normals {
        if rebuilt {
            source = Some(normals_call(py, "source", o)?);
        } else {
            normals_call(py, "capture", &mesh)?;
        }
    }
    let mut done = Done::default();
    let mut edited = edit(py, a, o, cutter, pick.as_ref(), &mut done);
    if let Some(k) = source {
        if edited.is_ok() {
            edited = transfer_normals(py, o, &k);
        }
        normals_call(py, "drop", &k)?;
    }
    edited?;
    if a.preserve_normals {
        let mesh = o.g("data")?;
        done.normals = Some(
            had_normals
                && if rebuilt {
                    mesh.b("has_custom_normals")?
                } else {
                    normals_call(py, "restore", &mesh)?.is_truthy()?
                },
        );
    } else {
        done.normals_changed = rebuilt && custom;
    }
    Ok(done)
}

fn edit<'py>(
    py: Python<'py>,
    a: &MeshEditArgs,
    o: &Obj<'py>,
    cutter: Option<&Obj<'py>>,
    pick: Option<&Pick<'py>>,
    done: &mut Done,
) -> Result<(), OpErr> {
    let mesh = o.g("data")?;
    let (_, _, tris) = mesh_counts(&mesh)?;
    let need_distance = |what: &str| {
        a.distance
            .ok_or_else(|| invalid(format!("{what} needs distance")))
    };
    match a.op {
        MeshEditOp::Merge => {
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                let kw =
                    kwargs!(py, "verts" => b.eval(c"V")?, "dist" => a.distance.unwrap_or(1e-4));
                b.op("remove_doubles", &kw).map(|_| ())
            })?
        }
        MeshEditOp::Normals => {
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                b.op(
                    "recalc_face_normals",
                    &kwargs!(py, "faces" => b.eval(c"F")?),
                )
                .map(|_| ())
            })?
        }
        MeshEditOp::Flip => {
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                b.op("reverse_faces", &kwargs!(py, "faces" => b.eval(c"F")?))
                    .map(|_| ())
            })?
        }
        MeshEditOp::Triangulate => {
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                b.op("triangulate", &kwargs!(py, "faces" => b.eval(c"F")?))
                    .map(|_| ())
            })?
        }
        MeshEditOp::Quads => {
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                let limit = rad(a.angle.unwrap_or(40.0));
                let kw = kwargs!(py,
                    "faces" => b.eval(c"F")?,
                    "angle_face_threshold" => limit,
                    "angle_shape_threshold" => limit);
                b.op("join_triangles", &kw).map(|_| ())
            })?
        }
        MeshEditOp::FillHoles => {
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                b.set("before", b.eval(c"set(bm.faces)")?)?;
                let kw = kwargs!(py, "edges" => b.eval(c"E")?, "sides" => 0);
                b.op("holes_fill", &kw)?;
                py.run(ORIENT_NEW, Some(&b.scope), None)?;
                Ok(())
            })?
        }
        MeshEditOp::DeleteLoose => {
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                let edges = b.eval(c"[e for e in E if not e.link_faces]")?;
                b.op(
                    "delete",
                    &kwargs!(py, "geom" => edges, "context" => "EDGES"),
                )?;
                let verts = b.eval(c"[v for v in V if v.is_valid and not v.link_edges]")?;
                b.op(
                    "delete",
                    &kwargs!(py, "geom" => verts, "context" => "VERTS"),
                )
                .map(|_| ())
            })?
        }
        MeshEditOp::Degenerate => {
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                let kw =
                    kwargs!(py, "edges" => b.eval(c"E")?, "dist" => a.distance.unwrap_or(1e-4));
                b.op("dissolve_degenerate", &kw).map(|_| ())
            })?
        }
        MeshEditOp::Dissolve => {
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                let kw = kwargs!(py,
                    "angle_limit" => rad(a.angle.unwrap_or(5.0)),
                    "verts" => b.eval(c"V")?,
                    "edges" => b.eval(c"E")?);
                b.op("dissolve_limit", &kw).map(|_| ())
            })?
        }
        MeshEditOp::ConvexHull => {
            with_bmesh(py, &mesh, None, |b| {
                // Keep only the points, then wrap them.
                b.eval(c"(lambda cos: (bm.clear(), [bm.verts.new(c) for c in cos]))([v.co.copy() for v in bm.verts])")?;
                b.op(
                    "convex_hull",
                    &kwargs!(py, "input" => b.eval(c"list(bm.verts)")?),
                )?;
                let inside = b.eval(c"[v for v in bm.verts if not v.link_faces]")?;
                b.op(
                    "delete",
                    &kwargs!(py, "geom" => inside, "context" => "VERTS"),
                )?;
                b.op(
                    "recalc_face_normals",
                    &kwargs!(py, "faces" => b.eval(c"list(bm.faces)")?),
                )
                .map(|_| ())
            })?;
        }
        MeshEditOp::Symmetrize => {
            let dir = direction(a.mode.as_deref())?;
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                let kw = kwargs!(py,
                    "input" => b.eval(c"V + E + F")?,
                    "direction" => dir,
                    "dist" => a.distance.unwrap_or(1e-4));
                b.op("symmetrize", &kw).map(|_| ())
            })?
        }
        MeshEditOp::ShadeSmooth | MeshEditOp::ShadeFlat => {
            let smooth = a.op == MeshEditOp::ShadeSmooth;
            if pick.is_none() {
                shade(&mesh, smooth)?;
            } else {
                done.picked = with_bmesh(py, &mesh, pick, |b| {
                    b.set("SMOOTH", smooth)?;
                    b.eval(c"[setattr(f, 'smooth', SMOOTH) for f in F]")?;
                    Ok(())
                })?;
            }
        }
        MeshEditOp::ShadeAuto => {
            shade(&mesh, true)?;
            mesh.call_method(
                "set_sharp_from_angle",
                (),
                Some(&kwargs!(py, "angle" => rad(a.angle.unwrap_or(30.0)))),
            )
            .map_err(|e| {
                invalid(format!(
                    "auto smooth is not available: {}",
                    describe(py, &e)
                ))
            })?;
        }
        MeshEditOp::Decimate => {
            if let Some(angle) = a.angle {
                return through_modifier(
                    py,
                    o,
                    "DECIMATE",
                    &[
                        ("decimate_type", json!("DISSOLVE")),
                        ("angle_limit", json!(rad(angle))),
                    ],
                );
            }
            let ratio = match (a.ratio, a.target_tris) {
                (Some(r), _) => r,
                (None, Some(t)) if tris > 0 => t as f64 / tris as f64,
                _ => return Err(invalid("decimate needs ratio, target_tris or angle")),
            };
            if ratio >= 1.0 {
                return Ok(());
            }
            through_modifier(py, o, "DECIMATE", &[("ratio", json!(ratio.max(0.0)))])?;
        }
        MeshEditOp::Subdivide => {
            let levels = a.levels.unwrap_or(1).clamp(1, 6);
            let simple = a
                .mode
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("simple"));
            through_modifier(
                py,
                o,
                "SUBSURF",
                &[
                    ("levels", json!(levels)),
                    (
                        "subdivision_type",
                        json!(if simple { "SIMPLE" } else { "CATMULL_CLARK" }),
                    ),
                ],
            )?;
        }
        MeshEditOp::Remesh => {
            let size = match a.voxel_size {
                Some(s) if s > 0.0 => s,
                Some(_) => return Err(invalid("voxel_size must be positive")),
                None => {
                    // The modifier works in the object's own units: undo the scale.
                    let d: Vec<f64> = o.g("dimensions")?.extract()?;
                    let s: Vec<f64> = o.g("scale")?.extract()?;
                    let local = d
                        .iter()
                        .zip(&s)
                        .map(|(d, s)| d / s.abs().max(1e-9))
                        .fold(0.0, f64::max);
                    (local / 64.0).max(1e-4)
                }
            };
            through_modifier(
                py,
                o,
                "REMESH",
                &[("mode", json!("VOXEL")), ("voxel_size", json!(size))],
            )?;
        }
        // Routed to mesh::set before it gets here.
        MeshEditOp::SetGeometry => {
            return Err(invalid("set_geometry is handled by the dispatcher"));
        }
        MeshEditOp::Boolean => {
            let cutter =
                cutter.ok_or_else(|| invalid("boolean needs other: the object to combine with"))?;
            let solver = boolean_solver(py, a.solver.as_deref())?;
            let (solver, replaced) = target_solver(solver, o, cutter)?;
            let props = [
                ("operation", json!(boolean_operation(a.mode.as_deref())?)),
                ("object", json!(cutter.string("name")?)),
                ("solver", json!(solver)),
            ];
            done.solver = Some((solver, replaced));
            if a.keep_modifier {
                let m = o
                    .g("modifiers")?
                    .call_method1("new", ("Boolean", "BOOLEAN"))?;
                for (k, v) in &props {
                    assign(py, &m, k, v)?;
                }
                cutter.setattr("display_type", "WIRE")?;
                cutter.setattr("hide_render", true)?;
                done.modifier = Some(m.string("name")?);
            } else {
                through_modifier(py, o, "BOOLEAN", &props)?;
            }
        }
        MeshEditOp::Extrude => {
            if a.distance.is_none() && a.delta.is_none() {
                return Err(invalid("extrude needs distance or delta"));
            }
            let mut moved = 0;
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                py.run(EXTRUDE, Some(&b.scope), None)?;
                let f = b
                    .scope
                    .get_item("extrude")?
                    .ok_or_else(|| invalid("the extrude helper is missing"))?;
                moved = f
                    .call1((
                        &b.bm,
                        b.eval(c"F")?,
                        a.distance.unwrap_or(0.0),
                        a.delta.map(|d| d.to_vec()),
                        a.individual,
                    ))
                    .map_err(|e| invalid(format!("extrude failed: {}", describe(py, &e))))?
                    .extract()?;
                Ok(())
            })?;
            done.changed = Some(moved);
        }
        MeshEditOp::Inset => {
            let thickness = need_distance("inset")?;
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                let kw = kwargs!(py,
                    "faces" => b.eval(c"F")?,
                    "thickness" => thickness,
                    "depth" => a.depth.unwrap_or(0.0),
                    "use_even_offset" => true);
                let name = if a.individual {
                    "inset_individual"
                } else {
                    "inset_region"
                };
                b.op(name, &kw).map(|_| ())
            })?
        }
        MeshEditOp::Bevel => {
            let width = need_distance("bevel")?;
            let verts_only = pick.is_some_and(|p| p.domain == "VERT");
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                let geom = if verts_only {
                    b.eval(c"V")?
                } else {
                    b.eval(c"V + E")?
                };
                let kw = kwargs!(py,
                    "geom" => geom,
                    "offset" => width,
                    "offset_type" => "OFFSET",
                    "segments" => a.segments.unwrap_or(1).clamp(1, 100),
                    "profile" => a.profile.unwrap_or(0.5).clamp(0.0, 1.0),
                    "affect" => if verts_only { "VERTICES" } else { "EDGES" },
                    "clamp_overlap" => true);
                b.op("bevel", &kw).map(|_| ())
            })?
        }
        MeshEditOp::SetFaceMaterial => {
            let name = a
                .material
                .as_deref()
                .ok_or_else(|| invalid("set_face_material needs material: a material name"))?;
            let slot = material_slot(py, o, name)?;
            let mut n = 0;
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                b.set("SLOT", slot)?;
                n = b
                    .eval(c"len([setattr(f, 'material_index', SLOT) for f in F if f.material_index != SLOT])")?
                    .extract()?;
                Ok(())
            })?;
            done.changed = Some(n);
        }
        MeshEditOp::SetSharp => {
            let clear = match a.mode.as_deref().map(str::to_lowercase).as_deref() {
                None | Some("mark") | Some("sharp") => false,
                Some("clear") | Some("unmark") | Some("smooth") => true,
                Some(other) => {
                    return Err(invalid(format!(
                        "unknown set_sharp mode '{other}' (mark, clear)"
                    )));
                }
            };
            let mut n = 0;
            done.picked = with_bmesh(py, &mesh, pick, |b| {
                b.set("SMOOTH", clear)?;
                b.set("LIMIT", a.angle.map(rad))?;
                n = b
                    .eval(c"len([setattr(e, 'smooth', SMOOTH) for e in E if e.smooth != SMOOTH and (LIMIT is None or (len(e.link_faces) == 2 and e.calc_face_angle(0.0) > LIMIT))])")?
                    .extract()?;
                Ok(())
            })?;
            done.changed = Some(n);
        }
        MeshEditOp::SeparateLoose | MeshEditOp::SeparateMaterial => {
            let mode = if a.op == MeshEditOp::SeparateLoose {
                "LOOSE"
            } else {
                "MATERIAL"
            };
            let sel = select_only(py, std::slice::from_ref(o))?;
            let res = (|| -> Result<(), OpErr> {
                call_op(py, "object.mode_set", &kwargs!(py, "mode" => "EDIT"))?;
                let sep = call_op(py, "mesh.separate", &kwargs!(py, "type" => mode));
                let _ = call_op(py, "object.mode_set", &kwargs!(py, "mode" => "OBJECT"));
                sep
            })();
            sel.restore();
            res?;
        }
    }
    Ok(())
}

fn check_args(a: &MeshEditArgs) -> Result<(), OpErr> {
    if a.select
        .as_ref()
        .and_then(|s| s.indices.as_ref())
        .is_some_and(Vec::is_empty)
    {
        return Err(invalid(
            "select.indices is empty. Omit indices to select by other criteria.",
        ));
    }
    if a.select.is_some() && select_domain(a.op).is_none() {
        return Err(invalid(format!(
            "select does not work with {:?}: it acts on the whole mesh. It works with merge, normals, flip, triangulate, quads, fill_holes, delete_loose, degenerate, dissolve, shade_smooth, shade_flat, symmetrize, extrude, inset, bevel, set_face_material and set_sharp",
            a.op
        )));
    }
    if a.preserve_normals && !keeps_normals(a.op) {
        return Err(invalid(format!(
            "preserve_normals does not work with {:?}; it works with triangulate, dissolve, quads, merge, degenerate, decimate, shade_smooth and shade_auto",
            a.op
        )));
    }
    if a.keep_modifier && a.op != MeshEditOp::Boolean {
        return Err(invalid("keep_modifier only applies to boolean"));
    }
    Ok(())
}

/// Defines snapshot(o) and compare(before, after, limit): how far an edit
/// moved the surface of a mesh, in world space and within a fixed budget.
const SHAPE: &CStr = cr#"
import time

import numpy as np
from mathutils import Vector
from mathutils.bvhtree import BVHTree

# Work budget. Meshes over MAX_TRIS triangles or MAX_VERTS vertices (loose
# ones included) are not read, and one request reads at most REQUEST_TRIS
# before-edit triangles and REQUEST_VERTS vertices in all. At most MAX_SAMPLES surface
# points are looked up in each direction and at most RAYS rays are cast per
# mesh per view.
MAX_TRIS = 2000000
MAX_VERTS = 6000000
REQUEST_TRIS = 4000000
REQUEST_VERTS = 12000000
MAX_SAMPLES = 60000
PER_PART = 8
MAX_PASSES = 64
RAYS = 16384
SPENT = [0, 0]

# Time budget of one request, over all its objects: only time spent in here
# counts, not the edits. A step inside numpy or Blender cannot be interrupted;
# MAX_TRIS, MAX_VERTS and MAX_CORNERS_SQ bound how far one can overrun. The last
# is the sum of corners squared over all faces: triangulating one large face
# takes time quadratic in its corners.
MAX_CORNERS_SQ = 5e9
BUDGET_S = 5.0
CLOCK = time.perf_counter
LEFT = [BUDGET_S]
DEADLINE = [0.0]


class OutOfTime(Exception):
    pass


def tick():
    if CLOCK() >= DEADLINE[0]:
        raise OutOfTime


def timed(f):
    """f on what is left of the time budget; the reason when that runs out."""
    def run(*args):
        start = CLOCK()
        DEADLINE[0] = start + LEFT[0]
        try:
            tick()
            return f(*args)
        except OutOfTime:
            return "the check reached its time limit of %g s" % BUDGET_S
        finally:
            LEFT[0] -= CLOCK() - start
    return run


@timed
def snapshot(o, before=True):
    """World-space vertices and triangles of the mesh, or why it is not read."""
    me = o.data
    # Counted, not triangulated: a mesh over a limit costs nothing.
    t = len(me.loops) - 2 * len(me.polygons)
    if t > MAX_TRIS:
        return "%d triangles is over the %d the check reads" % (t, MAX_TRIS)
    nv = len(me.vertices)
    if nv > MAX_VERTS:
        return "%d vertices is over the %d the check reads" % (nv, MAX_VERTS)
    corners = np.zeros(len(me.polygons), np.int32)
    me.polygons.foreach_get("loop_total", corners)
    if (corners.astype(np.float64) ** 2).sum() > MAX_CORNERS_SQ:
        return "faces with up to %d corners take too long to triangulate" % corners.max()
    if before:
        if SPENT[0] + t > REQUEST_TRIS or SPENT[1] + nv > REQUEST_VERTS:
            return "this request already used its check budget of %d triangles and %d vertices" % (
                REQUEST_TRIS, REQUEST_VERTS)
        SPENT[0] += t
        SPENT[1] += nv
    me.calc_loop_triangles()
    tick()
    co = np.empty(nv * 3, np.float32)
    me.vertices.foreach_get("co", co)
    tri = np.empty(t * 3, np.int32)
    me.loop_triangles.foreach_get("vertices", tri)
    tick()
    m = np.array(o.matrix_world, np.float64)
    if not np.isfinite(m).all():
        return "the object transform is not finite"
    tri = tri.reshape(-1, 3)
    used = np.unique(tri)
    tick()
    # Only vertices of faces are kept: loose ones are never transformed.
    co = co.reshape(-1, 3)[used].astype(np.float64) @ m[:3, :3].T + m[:3, 3]
    bad = int((~np.isfinite(co)).any(axis=1).sum())
    if bad:
        return "%d vertex position(s) are not finite" % bad
    tick()
    tri = np.searchsorted(used, tri).astype(np.int64)
    return {"co": co, "tri": tri, "used": np.arange(len(used))}


def parts(n, tri):
    """Loose part label of each vertex, or None past the pass budget."""
    lab = np.arange(n)
    a = np.concatenate([tri[:, 0], tri[:, 1]])
    b = np.concatenate([tri[:, 1], tri[:, 2]])
    for _ in range(MAX_PASSES):
        tick()
        la, lb = lab[a], lab[b]
        if (la == lb).all():
            return lab
        m = np.minimum(la, lb)
        np.minimum.at(lab, la, m)
        np.minimum.at(lab, lb, m)
        for _ in range(MAX_PASSES):
            tick()
            nxt = lab[lab]
            if (nxt == lab).all():
                break
            lab = nxt
    return None


def sizes(p, lab):
    """Per label: twice the farthest point from the part's centroid."""
    tick()
    keys, inv = np.unique(lab, return_inverse=True)
    tick()
    cnt = np.bincount(inv)
    cen = np.stack([np.bincount(inv, p[:, i]) for i in range(3)], 1) / cnt[:, None]
    far = np.zeros(len(keys))
    np.maximum.at(far, inv, np.sqrt(((p - cen[inv]) ** 2).sum(axis=1)))
    return keys, 2.0 * far


def tree(co, tri):
    # BVHTree stores 32-bit floats: callers pass coordinates near the origin.
    tick()
    co, tri = co.tolist(), tri.tolist()
    tick()
    return BVHTree.FromPolygons(co, tri, all_triangles=True)


def nearest(t, pts):
    out = np.empty(len(pts))
    for i, p in enumerate(pts.tolist()):
        tick()
        hit = t.find_nearest(p)
        out[i] = np.inf if hit[0] is None else hit[3]
    return out


def pick(lab):
    """Indices of at most MAX_SAMPLES points: one per part first, then up to
    PER_PART per part, then an even stride over the rest."""
    n = len(lab)
    if n <= MAX_SAMPLES:
        return np.arange(n)
    order = np.argsort(lab, kind="stable")
    sl = lab[order]
    start = np.r_[0, np.flatnonzero(sl[1:] != sl[:-1]) + 1]
    rank = np.arange(n) - np.repeat(start, np.diff(np.r_[start, n]))
    taken = []
    room = MAX_SAMPLES
    for lo, hi in ((0, 1), (1, PER_PART), (PER_PART, None)):
        tier = order[(rank >= lo) & ((rank < hi) if hi else True)]
        if room <= 0 or len(tier) == 0:
            continue
        if len(tier) > room:
            tier = tier[np.linspace(0, len(tier) - 1, room).astype(np.int64)]
        taken.append(tier)
        room -= len(tier)
    return np.sort(np.concatenate(taken))


def dilate(m):
    d = m.copy()
    d[1:, :] |= m[:-1, :]
    d[:-1, :] |= m[1:, :]
    d[:, 1:] |= m[:, :-1]
    d[:, :-1] |= m[:, 1:]
    return d


def silhouettes(tb, ta, pts):
    """Per world axis: silhouette pixels gained or lost beyond one pixel, over
    the old silhouette's area; None when the view is too thin or the old
    silhouette covers too few pixels to judge."""
    lo, hi = pts.min(axis=0), pts.max(axis=0)
    out = []
    for k in range(3):
        u, v = [i for i in range(3) if i != k]
        eu, ev = hi[u] - lo[u], hi[v] - lo[v]
        if not min(eu, ev) > 0:
            out.append(None)
            continue
        # Pixel centres, at most RAYS of them, with a margin of one pixel.
        px = float(np.sqrt((eu * ev) / RAYS)) * 1.05
        nu, nv = int(np.ceil(eu / px)) + 2, int(np.ceil(ev / px)) + 2
        while nu * nv > RAYS:
            px *= 1.02
            nu, nv = int(np.ceil(eu / px)) + 2, int(np.ceil(ev / px)) + 2
        if min(nu, nv) < 8:
            out.append(None)
            continue
        d = Vector((0.0, 0.0, 0.0))
        d[k] = -1.0
        o = Vector((0.0, 0.0, 0.0))
        o[k] = hi[k] + (hi[k] - lo[k]) + 1.0
        masks = []
        for t in (tb, ta):
            mask = np.zeros((nu, nv), bool)
            for i in range(nu):
                o[u] = lo[u] + (i - 0.5) * px
                for j in range(nv):
                    tick()
                    o[v] = lo[v] + (j - 0.5) * px
                    mask[i, j] = t.ray_cast(o, d)[0] is not None
            masks.append(mask)
        mb, ma = masks
        area = int(mb.sum())
        if area < 16:
            out.append(None)
            continue
        out.append(int((mb & ~dilate(ma)).sum() + (ma & ~dilate(mb)).sum()) / area)
    return out


def compare(b, a, limit):
    """How far the mesh after an edit is from before, in world space."""
    r = next((x for x in (b, a) if isinstance(x, str)), None) or measure(b, a, limit)
    return {"checked": False, "reason": r} if isinstance(r, str) else r


@timed
def measure(b, a, limit):
    if len(b["tri"]) == 0:
        return {"checked": False, "reason": "the mesh had no faces"}
    pb = b["co"][b["used"]]
    # Both meshes relative to the old bounding-box centre, in float64, so the
    # 32-bit BVH keeps its precision far from the world origin.
    origin = (pb.min(axis=0) + pb.max(axis=0)) / 2.0
    cb = b["co"] - origin
    ca = a["co"] - origin
    pb = cb[b["used"]]
    _, whole = sizes(pb, np.zeros(len(pb), np.int64))
    size = float(whole[0])
    if not size > 0:
        return {"checked": False, "reason": "the mesh has no extent"}
    lab = parts(len(cb), b["tri"])
    tick()
    nparts = None if lab is None else int(len(np.unique(lab[b["used"]])))
    tick()
    if lab is None:
        lab = np.zeros(len(cb), np.int64)
    if (
        len(a["tri"]) == len(b["tri"])
        and np.array_equal(a["tri"], b["tri"])
        and np.array_equal(ca[a["used"]], pb)
    ):
        return {"checked": True, "unchanged": True, "parts": nparts}
    if len(a["tri"]) == 0:
        return {"checked": True, "gone": True, "parts": nparts}
    # Surface points: the vertices and the triangle centroids, so a face that
    # disappears while its corners stay on other faces is still seen.
    tri = b["tri"]
    pts = np.r_[pb, cb[tri].mean(axis=1)]
    plab = np.r_[lab[b["used"]], lab[tri[:, 0]]]
    tick()
    idx = pick(plab)
    tb, ta = tree(cb, tri), tree(ca, a["tri"])
    dist = nearest(ta, pts[idx])
    keys, part_size = sizes(pb, lab[b["used"]])
    seen = np.zeros(len(keys), bool)
    seen[np.searchsorted(keys, plab[idx])] = True
    worst = np.zeros(len(keys))
    np.maximum.at(worst, np.searchsorted(keys, plab[idx]), dist)
    tick()
    ok = part_size > 0
    rel = np.where(ok, worst / np.where(ok, part_size, 1.0), 0.0)
    top = np.argsort(-rel, kind="stable")[:5]
    la = parts(len(ca), a["tri"])
    tick()
    after_parts = None if la is None else int(len(np.unique(la[a["used"]])))
    apts = ca[a["used"]]
    ja = pick(np.zeros(len(apts), np.int64))
    spike = nearest(tb, apts[ja])
    return {
        "checked": True,
        "parts": nparts,
        "parts_after": after_parts,
        "damaged": int((rel > limit).sum()),
        "unsampled_parts": int((~seen).sum()) if nparts is not None else 0,
        "worst": [(float(rel[i]), float(part_size[i] / size)) for i in top],
        "spike": float(spike.max() / size),
        "silhouette": silhouettes(tb, ta, np.r_[pb, apts]),
        "sampled": int(len(idx)),
        "points": int(len(pts)),
        "sampled_after": int(len(ja)),
        "points_after": int(len(apts)),
    }
"#;

/// A loose part lost its shape when a point of its old surface lies farther
/// than this share of the part's own size from the new surface.
const PART_LIMIT: f64 = 0.05;
/// New vertices farther than this share of the object's size from the old
/// surface.
const SPIKE_LIMIT: f64 = 0.05;
/// Silhouette pixels gained or lost beyond a one-pixel margin, over the old
/// silhouette's area.
const SILHOUETTE_LIMIT: f64 = 0.02;

/// What the shape check measured for one object.
#[derive(Debug, Clone, Default, PartialEq)]
struct ShapeCheck {
    /// Why the shape was not compared.
    unchecked: Option<String>,
    /// The edit left the mesh exactly as it was.
    unchanged: bool,
    /// The edit left no faces.
    gone: bool,
    /// Loose parts before and after the edit; None past the budget.
    parts: Option<usize>,
    parts_after: Option<usize>,
    /// Parts over PART_LIMIT, among the sampled ones.
    damaged: usize,
    /// Parts with no sampled point.
    unsampled_parts: usize,
    /// (distance over the part's size, part's size over the object's), worst
    /// first.
    worst: Vec<(f64, f64)>,
    spike: f64,
    /// Along world X, Y and Z; None when a view was too thin or too sparse to
    /// judge.
    silhouette: [Option<f64>; 3],
    /// Old surface points (vertices and triangle centroids) looked up, of all.
    sampled: usize,
    points: usize,
    /// New vertices looked up, of all.
    sampled_after: usize,
    points_after: usize,
}

impl ShapeCheck {
    /// Every part, point and view was measured.
    fn complete(&self) -> bool {
        self.parts.is_some()
            && self.parts_after.is_some()
            && self.unsampled_parts == 0
            && self.sampled == self.points
            && self.sampled_after == self.points_after
            && self.silhouette.iter().all(Option::is_some)
    }
}

/// The value, or why the check failed: that never stops the edit. A cancel
/// is no failure of the check: it stays an error and ends the call.
fn unless_interrupted<T>(py: Python<'_>, r: PyResult<T>) -> PyResult<Result<T, String>> {
    let r = match r {
        Err(e) if e.is_instance_of::<PyKeyboardInterrupt>(py) => return Err(e),
        r => r.map_err(|e| describe(py, &e)),
    };
    // A client cancel sets its flag before its exception, which can be late
    // or lost on the way. Wait until it has been raised (interrupt holds the
    // lock until then; no job has this key), so it cannot hit the rollback.
    if runtime::cancelled() {
        if let Some((shared, _)) = runtime::handles() {
            let (conn, id) = (u64::MAX, u64::MAX);
            py.detach(|| shared.interrupt(JobKey { conn, id }, false));
        }
        runtime::clear_interrupt(py);
        return Err(PyKeyboardInterrupt::new_err("cancelled"));
    }
    Ok(r)
}

/// The shape helper, compiled once per request; its triangle budget spans
/// the request.
fn shape_scope(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    let scope = PyDict::new(py);
    py.run(SHAPE, Some(&scope), None)?;
    Ok(scope)
}

/// The snapshot taken before an edit, or why there is none.
struct ShapeBefore<'py> {
    scope: Bound<'py, PyDict>,
    mesh: Obj<'py>,
}

fn shape_before<'py>(
    py: Python<'py>,
    scope: &Result<Bound<'py, PyDict>, String>,
    o: &Obj<'py>,
) -> PyResult<Result<ShapeBefore<'py>, String>> {
    let scope = match scope {
        Ok(s) => s.clone(),
        Err(e) => return Ok(Err(e.clone())),
    };
    let mesh = scope
        .as_any()
        .get_item("snapshot")
        .and_then(|f| f.call1((o, true)));
    Ok(unless_interrupted(py, mesh)?.map(|mesh| ShapeBefore { scope, mesh }))
}

fn shape_after<'py>(
    py: Python<'py>,
    before: Result<ShapeBefore<'py>, String>,
    o: &Obj<'py>,
) -> PyResult<ShapeCheck> {
    let measure = |b: ShapeBefore<'py>| -> PyResult<ShapeCheck> {
        // A mesh the check refused before the edit is not read after it.
        if let Ok(reason) = b.mesh.extract::<String>() {
            return Ok(ShapeCheck {
                unchecked: Some(reason),
                ..Default::default()
            });
        }
        let scope = b.scope.as_any();
        let after = scope.get_item("snapshot")?.call1((o, false))?;
        let r = scope
            .get_item("compare")?
            .call1((&b.mesh, after, PART_LIMIT))?;
        read_shape(&r)
    };
    let measured = match before {
        Ok(b) => unless_interrupted(py, measure(b))?,
        Err(e) => Err(e),
    };
    Ok(measured.unwrap_or_else(|e| ShapeCheck {
        unchecked: Some(format!("the check failed: {e}")),
        ..Default::default()
    }))
}

fn read_shape(r: &Obj<'_>) -> PyResult<ShapeCheck> {
    let get = |k: &str| r.call_method1("get", (k,));
    if !get("checked")?.is_truthy()? {
        return Ok(ShapeCheck {
            unchecked: Some(get("reason")?.extract()?),
            ..Default::default()
        });
    }
    let parts = get("parts")?.extract()?;
    if get("unchanged")?.is_truthy()? || get("gone")?.is_truthy()? {
        return Ok(ShapeCheck {
            unchanged: get("unchanged")?.is_truthy()?,
            gone: get("gone")?.is_truthy()?,
            parts,
            ..Default::default()
        });
    }
    let silhouette: Vec<Option<f64>> = get("silhouette")?.extract()?;
    Ok(ShapeCheck {
        parts,
        parts_after: get("parts_after")?.extract()?,
        damaged: get("damaged")?.extract()?,
        unsampled_parts: get("unsampled_parts")?.extract()?,
        worst: get("worst")?.extract()?,
        spike: get("spike")?.extract()?,
        silhouette: [silhouette[0], silhouette[1], silhouette[2]],
        sampled: get("sampled")?.extract()?,
        points: get("points")?.extract()?,
        sampled_after: get("sampled_after")?.extract()?,
        points_after: get("points_after")?.extract()?,
        ..Default::default()
    })
}

/// Said with every clean result: the check cannot promise the shape was kept.
const WELDED: &str = "small welded details can still be lost";

fn pct(x: f64) -> String {
    format!("{:.1}%", x * 100.0)
}

fn round4(x: f64) -> f64 {
    (x * 1e4).round() / 1e4
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// What the check compares and what it cannot see, for the reply data.
fn shape_method() -> Value {
    json!({
        "compared": "the mesh before and after, in world space: per loose part, the farthest old vertex or triangle centre from the new surface over the part's size; new vertices against the old surface; silhouettes along world X, Y and Z; loose parts that disappeared",
        "limits": {
            "part_deviation": PART_LIMIT,
            "spike": SPIKE_LIMIT,
            "silhouette_change": SILHOUETTE_LIMIT,
            "silhouette_tolerance": "one pixel, at most 16384 pixels per view",
        },
        "not_detected": format!(
            "small welded details: detail smaller than {} of its loose part's size (a bolt welded onto a large body) whose silhouette change stays below the {} silhouette limit or within one pixel; and changes in unsampled points or unjudged views",
            pct(PART_LIMIT),
            pct(SILHOUETTE_LIMIT)
        ),
    })
}

/// The shape check as reply data, and the text added to the object's line.
fn shape_report(c: &ShapeCheck) -> (Value, String) {
    let unchecked = |reason: &str| {
        (
            json!({"checked": false, "reason": reason}),
            format!("; shape not checked: {reason}"),
        )
    };
    if let Some(reason) = &c.unchecked {
        return unchecked(reason);
    }
    if c.unchanged {
        return (
            json!({"checked": true, "lost": false, "unchanged": true, "complete": true, "parts": c.parts}),
            "; shape unchanged".to_string(),
        );
    }
    let finite = c
        .worst
        .iter()
        .flat_map(|(d, s)| [*d, *s])
        .chain([c.spike])
        .chain(c.silhouette.iter().flatten().copied())
        .all(f64::is_finite);
    if !finite {
        return unchecked("a measurement was not finite");
    }
    let mut reasons = Vec::new();
    let worst = c.worst.first().map_or(0.0, |w| w.0);
    if c.gone {
        reasons.push("no faces are left".to_string());
    }
    if let (Some(b), Some(a)) = (c.parts, c.parts_after)
        && a < b
    {
        reasons.push(format!(
            "{} of {b} disappeared",
            plural(b - a, "loose part", "loose parts")
        ));
    }
    if c.damaged > 0 {
        let of = c.parts.map(|n| format!(" of {n}")).unwrap_or_default();
        reasons.push(format!(
            "{}{of} moved more than {} of their size (worst {})",
            plural(c.damaged, "loose part", "loose parts"),
            pct(PART_LIMIT),
            pct(worst)
        ));
    }
    for (axis, s) in ["X", "Y", "Z"].iter().zip(&c.silhouette) {
        if let Some(s) = s
            && *s > SILHOUETTE_LIMIT
        {
            reasons.push(format!("the silhouette along {axis} changed {}", pct(*s)));
        }
    }
    if c.spike > SPIKE_LIMIT {
        reasons.push(format!(
            "new vertices lie up to {} of the object's size off the old surface",
            pct(c.spike)
        ));
    }
    // What was not measured, so a clean result is never read as complete.
    let mut gaps = Vec::new();
    if !c.gone {
        if c.sampled < c.points {
            gaps.push(format!(
                "{} of {} old surface points sampled",
                c.sampled, c.points
            ));
        }
        if c.sampled_after < c.points_after {
            gaps.push(format!(
                "{} of {} new vertices sampled",
                c.sampled_after, c.points_after
            ));
        }
        if c.parts.is_some() && c.parts_after.is_none() {
            gaps.push(
                "loose parts after the edit not separated (over budget), so disappeared parts were not counted"
                    .to_string(),
            );
        }
        match c.parts {
            None => gaps.push("loose parts not separated (over budget)".to_string()),
            Some(n) if c.unsampled_parts > 0 => gaps.push(format!(
                "{} of {n} not sampled",
                plural(c.unsampled_parts, "loose part", "loose parts")
            )),
            _ => {}
        }
        let unjudged: Vec<&str> = ["X", "Y", "Z"]
            .iter()
            .zip(&c.silhouette)
            .filter(|(_, s)| s.is_none())
            .map(|(a, _)| *a)
            .collect();
        if !unjudged.is_empty() {
            gaps.push(format!(
                "silhouette along {} not judged (view too thin or too sparse)",
                unjudged.join(", ")
            ));
        }
    }
    let lost = !reasons.is_empty();
    let complete = c.gone || c.complete();
    let silhouettes: Vec<f64> = c.silhouette.iter().flatten().copied().collect();
    let worst_parts: Vec<Value> = c
        .worst
        .iter()
        .map(|(d, s)| json!({"deviation": round4(*d), "size": round4(*s)}))
        .collect();
    let mut data = json!({
        "checked": true,
        "lost": lost,
        "complete": complete,
        "reasons": reasons,
        "gaps": gaps,
        "parts": c.parts,
        "parts_after": c.parts_after,
        "damaged_parts": c.damaged,
        "unsampled_parts": c.unsampled_parts,
        "max_part_deviation": round4(worst),
        "worst_parts": worst_parts,
        "spike": round4(c.spike),
        "silhouette_change": c.silhouette.iter().map(|s| s.map(round4)).collect::<Vec<_>>(),
        "sampled_points": c.sampled,
        "points": c.points,
        "sampled_new_vertices": c.sampled_after,
        "new_vertices": c.points_after,
    });
    if let (Some(d), Value::Object(m)) = (data.as_object_mut(), shape_method()) {
        d.extend(m);
    }
    let partial = if gaps.is_empty() {
        String::new()
    } else {
        format!("; partial check: {}", gaps.join("; "))
    };
    let text = if lost {
        format!(
            "; WARNING: shape lost: {}{partial}. Look at it before keeping it; undo, if available, restores the mesh",
            reasons.join("; ")
        )
    } else if !complete {
        format!(
            "; no shape loss found in what was checked (loose parts within {} of their size; {WELDED}){partial}. Look at it before relying on this",
            pct(worst)
        )
    } else {
        format!(
            "; no shape loss detected above the check thresholds (loose parts within {} of their size, silhouettes within {}); {WELDED}",
            pct(worst),
            pct(silhouettes.iter().copied().fold(0.0, f64::max))
        )
    };
    (data, text)
}

pub fn run(py: Python<'_>, a: &MeshEditArgs) -> OpResult {
    check_args(a)?;
    object_mode(py)?;
    let objs = lookup::meshes(py, &a.objects)?;
    let cutter = match (&a.other, a.op) {
        (Some(name), MeshEditOp::Boolean) => Some(lookup::object(py, name)?),
        _ => None,
    };
    if let Some(c) = &cutter {
        let cname = c.string("name")?;
        if objs
            .iter()
            .any(|o| o.string("name").is_ok_and(|n| n == cname))
        {
            return Err(invalid(format!("'{cname}' cannot be combined with itself")));
        }
    }
    update(py);
    // Decimate reports how much shape it lost; the helper is compiled once.
    let helper = (a.op == MeshEditOp::Decimate
        && (a.ratio.is_some() || a.target_tris.is_some() || a.angle.is_some()))
    .then(|| unless_interrupted(py, shape_scope(py)))
    .transpose()?;
    let mut lines = Vec::new();
    let mut report = Vec::new();
    let mut edited_data = std::collections::HashSet::new();
    // Targets a boolean left unchanged or changed the wrong way, and with
    // them those where that is not known.
    let mut failed: Vec<String> = Vec::new();
    let mut check: Vec<String> = Vec::new();
    for o in &objs {
        let name = o.string("name")?;
        let mesh = o.g("data")?;
        // Objects that share one mesh are edited once, not once per object. A
        // modifier belongs to its object.
        if !a.keep_modifier
            && let Ok(data_name) = mesh.string("name")
            && !edited_data.insert(data_name.clone())
        {
            lines.push(format!(
                "{name}: shares mesh '{data_name}' with an object edited above, already done"
            ));
            continue;
        }
        let before = mesh_counts(&mesh)?;
        // Read before the edit, so the check never sees its own changes.
        let shape = helper
            .as_ref()
            .map(|h| shape_before(py, h, o))
            .transpose()?;
        let solid = cutter
            .is_some()
            .then(|| evaluated_surface(py, o, a.keep_modifier))
            .transpose()?;
        let done = one(py, a, o, cutter.as_ref())?;
        let mesh = o.g("data")?;
        let after = mesh_counts(&mesh)?;
        let verdict = match solid {
            Some(b) => {
                update(py);
                let unit = bpy(py)?
                    .path("context.scene.unit_settings")?
                    .f("scale_length")?;
                let now = evaluated_surface(py, o, a.keep_modifier)?;
                let operation = boolean_operation(a.mode.as_deref())?;
                Some(boolean_verdict(operation, &b, &now, unit))
            }
            None => None,
        };
        let quiet = matches!(
            a.op,
            MeshEditOp::ShadeSmooth
                | MeshEditOp::ShadeFlat
                | MeshEditOp::ShadeAuto
                | MeshEditOp::Normals
                | MeshEditOp::Flip
                | MeshEditOp::SetFaceMaterial
                | MeshEditOp::SetSharp
        ) || done.modifier.is_some();
        let mut line = if before == after {
            format!(
                "{name}: {}v {}f {}t{}",
                after.0,
                after.1,
                after.2,
                match &verdict {
                    _ if quiet => "",
                    Some(v) if v.changed == Some(true) => " (counts unchanged, geometry changed)",
                    _ => " (counts unchanged)",
                }
            )
        } else {
            format!(
                "{name}: {}v {}f {}t -> {}v {}f {}t",
                before.0, before.1, before.2, after.0, after.1, after.2
            )
        };
        if let Some(p) = done.picked {
            line.push_str(&format!("; selected {}", p.describe()));
        }
        if let Some(n) = done.changed {
            line.push_str(&format!(
                "; {n} {} changed",
                match a.op {
                    MeshEditOp::SetSharp => "edge(s)",
                    _ => "face(s)",
                }
            ));
        }
        match done.normals {
            Some(true) => line.push_str("; custom normals preserved"),
            Some(false) => line.push_str("; no custom normals to preserve"),
            None if done.normals_changed => line.push_str(
                "; custom normals were not kept (preserve_normals=true carries them over)",
            ),
            None => {}
        }
        let shape = match shape {
            Some(b) => {
                let (data, text) = shape_report(&shape_after(py, b, o)?);
                line.push_str(&text);
                Some(data)
            }
            None => None,
        };
        let mut evaluated = Value::Null;
        if let Some(m) = &done.modifier {
            update(py);
            let e = evaluated_counts(py, o)?;
            line.push_str(&format!(
                "; added the modifier '{m}' without applying it (evaluated: {}v {}f {}t)",
                e.0, e.1, e.2
            ));
            evaluated = json!({"verts": e.0, "faces": e.1, "tris": e.2});
        }
        let mut boolean = Value::Null;
        if let (Some(v), Some((solver, replaced))) = (verdict, &done.solver) {
            line.push_str(&v.text);
            boolean = v.data;
            boolean["solver"] = json!(solver);
            boolean["solver_replaced"] = json!(replaced.then_some("MANIFOLD"));
            if *replaced {
                line.push_str(&format!(
                    "; used {solver}: MANIFOLD is wrong when only one of the two is mirrored"
                ));
            }
            if v.failed {
                failed.push(name.clone());
            }
            if v.failed || v.changed.is_none() {
                check.push(name.clone());
            }
        }
        lines.push(line);
        let mut row = json!({
            "name": name,
            "before": {"verts": before.0, "faces": before.1, "tris": before.2},
            "after": {"verts": after.0, "faces": after.1, "tris": after.2},
            "selected": done.picked.map(|p| json!({"verts": p.verts, "edges": p.edges, "faces": p.faces})),
            "changed": done.changed,
            "custom_normals_preserved": done.normals,
            "modifier": done.modifier,
            "evaluated": evaluated,
        });
        if let Some(s) = shape {
            row["shape"] = s;
        }
        if !boolean.is_null() {
            row["boolean"] = boolean;
        }
        report.push(row);
    }
    let mut removed = None;
    if let Some(c) = &cutter {
        let name = c.string("name")?;
        if a.keep_modifier {
            lines.push(format!(
                "Kept the cutter {name} (shown as wire, hidden from renders): moving it updates the result."
            ));
        } else if !check.is_empty() {
            lines.push(format!(
                "Kept the cutter {name}: check {}.",
                check.join(", ")
            ));
        } else if !a.keep_other {
            let data = c.opt("data")?;
            bpy(py)?.path("data.objects")?.call_method(
                "remove",
                (c,),
                Some(&kwargs!(py, "do_unlink" => true)),
            )?;
            remove_orphans(py, data.into_iter().collect());
            lines.push(format!("Removed the cutter {name}."));
            removed = Some(name);
        }
    }
    update(py);
    let mut data = json!({
        "op": format!("{:?}", a.op),
        "objects": report,
        "removed_cutter": removed,
    });
    if cutter.is_some() {
        data["failed_targets"] = json!(failed);
    }
    Ok(Reply {
        text: format!("{:?}:\n{}", a.op, lines.join("\n")),
        data: Some(data),
        ..Default::default()
    })
}

#[cfg(test)]
mod shape_tests {
    use super::*;

    fn kept() -> ShapeCheck {
        ShapeCheck {
            parts: Some(2),
            parts_after: Some(2),
            worst: vec![(0.01, 1.0), (0.0, 0.1)],
            spike: 0.001,
            silhouette: [Some(0.0), Some(0.001), Some(0.0)],
            sampled: 10,
            points: 10,
            sampled_after: 6,
            points_after: 6,
            ..Default::default()
        }
    }

    #[test]
    fn a_complete_clean_result_is_qualified_not_kept() {
        let (data, text) = shape_report(&kept());
        assert_eq!(data["checked"], true);
        assert_eq!(data["lost"], false);
        assert_eq!(data["complete"], true);
        assert_eq!(data["reasons"], json!([]));
        assert_eq!(data["gaps"], json!([]));
        assert_eq!(data["silhouette_change"], json!([0.0, 0.001, 0.0]));
        assert_eq!(data["limits"]["part_deviation"], PART_LIMIT);
        let blind = data["not_detected"].as_str().unwrap();
        assert!(blind.contains("welded"), "{blind}");
        assert!(blind.contains("below the 2.0% silhouette limit"), "{blind}");
        assert_eq!(
            text,
            "; no shape loss detected above the check thresholds (loose parts within 1.0% of their size, silhouettes within 0.1%); small welded details can still be lost"
        );
    }

    #[test]
    fn anything_unmeasured_makes_a_clean_result_partial() {
        let cases: [(ShapeCheck, &str); 6] = [
            (
                ShapeCheck {
                    sampled: 6,
                    ..kept()
                },
                "6 of 10 old surface points sampled",
            ),
            (
                ShapeCheck {
                    sampled_after: 3,
                    ..kept()
                },
                "3 of 6 new vertices sampled",
            ),
            (
                ShapeCheck {
                    unsampled_parts: 1,
                    ..kept()
                },
                "1 loose part of 2 not sampled",
            ),
            (
                ShapeCheck {
                    parts: None,
                    parts_after: None,
                    ..kept()
                },
                "loose parts not separated (over budget)",
            ),
            (
                ShapeCheck {
                    parts_after: None,
                    ..kept()
                },
                "loose parts after the edit not separated (over budget), so disappeared parts were not counted",
            ),
            (
                ShapeCheck {
                    silhouette: [None, Some(0.0), None],
                    ..kept()
                },
                "silhouette along X, Z not judged (view too thin or too sparse)",
            ),
        ];
        for (c, gap) in cases {
            let (data, text) = shape_report(&c);
            assert_eq!(data["lost"], false, "{text}");
            assert_eq!(data["complete"], false, "{text}");
            assert_eq!(data["gaps"], json!([gap]), "{text}");
            assert!(!text.contains("shape kept"), "{text}");
            assert!(
                text.contains("small welded details can still be lost"),
                "{text}"
            );
            assert!(
                text.starts_with("; no shape loss found in what was checked")
                    && text.contains(&format!("partial check: {gap}"))
                    && text.ends_with("Look at it before relying on this"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_collapsed_part_is_reported_as_lost() {
        let c = ShapeCheck {
            damaged: 1,
            worst: vec![(0.3, 0.05), (0.01, 1.0)],
            ..kept()
        };
        let (data, text) = shape_report(&c);
        assert_eq!(data["lost"], true);
        assert_eq!(data["damaged_parts"], 1);
        assert_eq!(data["max_part_deviation"], 0.3);
        assert_eq!(
            text,
            "; WARNING: shape lost: 1 loose part of 2 moved more than 5.0% of their size (worst 30.0%). Look at it before keeping it; undo, if available, restores the mesh"
        );
        // Without a part count (over budget) the count stands alone, and the
        // gap is named.
        let (_, text) = shape_report(&ShapeCheck {
            parts: None,
            damaged: 2,
            ..c
        });
        assert!(text.contains(": 2 loose parts moved"), "{text}");
        assert!(
            text.contains("partial check: loose parts not separated"),
            "{text}"
        );
    }

    #[test]
    fn disappeared_parts_are_lost() {
        let (data, text) = shape_report(&ShapeCheck {
            parts: Some(60001),
            parts_after: Some(60000),
            unsampled_parts: 1,
            ..kept()
        });
        assert_eq!(data["lost"], true);
        assert!(text.contains("1 loose part of 60001 disappeared"), "{text}");
        assert!(text.contains("1 loose part of 60001 not sampled"), "{text}");
    }

    #[test]
    fn limits_are_exceeded_only_above_them_and_shown_to_a_tenth() {
        let at = ShapeCheck {
            silhouette: [Some(SILHOUETTE_LIMIT), Some(0.0), Some(0.0)],
            spike: SPIKE_LIMIT,
            worst: vec![(PART_LIMIT, 1.0)],
            ..kept()
        };
        assert_eq!(shape_report(&at).0["lost"], false);
        let (data, text) = shape_report(&ShapeCheck {
            silhouette: [Some(0.0), Some(0.021), Some(0.0)],
            ..kept()
        });
        assert_eq!(data["lost"], true);
        assert!(
            text.contains("the silhouette along Y changed 2.1%"),
            "{text}"
        );
        let (data, text) = shape_report(&ShapeCheck {
            spike: 0.051,
            ..kept()
        });
        assert_eq!(data["lost"], true);
        assert!(text.contains("new vertices lie up to 5.1%"), "{text}");
    }

    #[test]
    fn non_finite_measurements_are_not_reported_as_kept() {
        for c in [
            ShapeCheck {
                worst: vec![(f64::NAN, 1.0)],
                ..kept()
            },
            ShapeCheck {
                worst: vec![(0.0, f64::INFINITY)],
                ..kept()
            },
            ShapeCheck {
                spike: f64::INFINITY,
                ..kept()
            },
            ShapeCheck {
                silhouette: [None, Some(f64::NAN), None],
                ..kept()
            },
        ] {
            let (data, text) = shape_report(&c);
            assert_eq!(
                data,
                json!({"checked": false, "reason": "a measurement was not finite"})
            );
            assert_eq!(text, "; shape not checked: a measurement was not finite");
        }
    }

    #[test]
    fn unchecked_unchanged_and_emptied_meshes() {
        let (data, text) = shape_report(&ShapeCheck {
            unchecked: Some("the mesh has no extent".into()),
            ..Default::default()
        });
        assert_eq!(
            data,
            json!({"checked": false, "reason": "the mesh has no extent"})
        );
        assert_eq!(text, "; shape not checked: the mesh has no extent");
        let (data, text) = shape_report(&ShapeCheck {
            unchanged: true,
            parts: Some(3),
            ..Default::default()
        });
        assert_eq!(
            (
                data["lost"].clone(),
                data["unchanged"].clone(),
                data["parts"].clone()
            ),
            (json!(false), json!(true), json!(3))
        );
        assert_eq!(text, "; shape unchanged");
        let (data, text) = shape_report(&ShapeCheck {
            gone: true,
            parts: Some(4),
            ..Default::default()
        });
        assert_eq!(data["lost"], true);
        assert_eq!(data["parts"], 4);
        assert_eq!(data["reasons"], json!(["no faces are left"]));
        assert!(
            text.starts_with("; WARNING: shape lost: no faces are left."),
            "{text}"
        );
    }
}

#[cfg(test)]
mod boolean_tests {
    use super::*;

    #[test]
    fn numbers_keep_their_significant_digits() {
        for (v, count, want) in [
            (0.0, 4, "0"),
            (0.007_440_95, 4, "0.007441"),
            (4.188, 4, "4.188"),
            (1200.0, 4, "1200"),
            (-50.0, 4, "-50"),
            (8e-12, 4, "8e-12"),
            (0.049_999_38, 5, "0.049999"),
            (-0.001_24, 2, "-0.0012"),
        ] {
            assert_eq!(sig(v, count), want);
        }
    }
}
