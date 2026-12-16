//! Mesh processing in one call: cleanup, reduction, shading, hulls and
//! booleans. Topology edits go through bmesh, heavier ones through a
//! temporary modifier.

use crate::error::{OpErr, OpResult, describe, invalid};
use crate::ops::io::call_op;
use crate::ops::modifier::apply_one;
use crate::ops::scene::{evaluated_counts, mesh_counts};
use crate::ops::util::{object_mode, rad, remove_orphans, select_only, update};
use crate::px::{Obj, Px, bpy, foreach_set_bool};
use crate::rna::assign;
use crate::{kwargs, lookup};
use bmcp_proto::{MeshEditArgs, MeshEditOp, Reply};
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
        indices: sel.indices.clone(),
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

/// What one edit did besides changing counts.
#[derive(Default)]
struct Done {
    picked: Option<Picked>,
    /// Some when preserve_normals was asked: whether custom normals were
    /// carried over (false: the mesh had none).
    normals: Option<bool>,
    /// The modifier left on the object by a non-destructive boolean.
    modifier: Option<String>,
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
            let props = [
                ("operation", json!(boolean_operation(a.mode.as_deref())?)),
                ("object", json!(cutter.string("name")?)),
                ("solver", json!(boolean_solver(py, a.solver.as_deref())?)),
            ];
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
                    .eval(c"len([setattr(f, 'material_index', SLOT) for f in F])")?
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
                    .eval(c"len([setattr(e, 'smooth', SMOOTH) for e in E if LIMIT is None or (len(e.link_faces) == 2 and e.calc_face_angle(0.0) > LIMIT)])")?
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
    let mut lines = Vec::new();
    let mut report = Vec::new();
    let mut edited_data = std::collections::HashSet::new();
    for o in &objs {
        let name = o.string("name")?;
        let mesh = o.g("data")?;
        // Objects that share one mesh are edited once, not once per object.
        if let Ok(data_name) = mesh.string("name")
            && !edited_data.insert(data_name.clone())
        {
            lines.push(format!(
                "{name}: shares mesh '{data_name}' with an object edited above, already done"
            ));
            continue;
        }
        let before = mesh_counts(&mesh)?;
        let done = one(py, a, o, cutter.as_ref())?;
        let mesh = o.g("data")?;
        let after = mesh_counts(&mesh)?;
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
                if quiet { "" } else { " (counts unchanged)" }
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
        lines.push(line);
        report.push(json!({
            "name": name,
            "before": {"verts": before.0, "faces": before.1, "tris": before.2},
            "after": {"verts": after.0, "faces": after.1, "tris": after.2},
            "selected": done.picked.map(|p| json!({"verts": p.verts, "edges": p.edges, "faces": p.faces})),
            "changed": done.changed,
            "custom_normals_preserved": done.normals,
            "modifier": done.modifier,
            "evaluated": evaluated,
        }));
    }
    let mut removed = None;
    if let Some(c) = &cutter {
        let name = c.string("name")?;
        if a.keep_modifier {
            lines.push(format!(
                "Kept the cutter {name} (shown as wire, hidden from renders): moving it updates the result."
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
    Ok(Reply {
        text: format!("{:?}:\n{}", a.op, lines.join("\n")),
        data: Some(json!({
            "op": format!("{:?}", a.op),
            "objects": report,
            "removed_cutter": removed,
        })),
        ..Default::default()
    })
}
