//! object action=transfer_weights: gives garments the bone weights of the
//! nearest body surface, smoothed over the garment.

use crate::error::{OpErr, OpResult, invalid};
use crate::lookup;
use crate::ops::inventory::check_cancel;
use crate::ops::object::{Shared, guard_shared, with_notes};
use crate::ops::util::update;
use crate::px::Obj;
use bmcp_proto::{ObjectArgs, Reply};
use pyo3::prelude::*;
use pyo3::types::{PyCFunction, PyDict, PyList};
use serde_json::{Value, json};
use std::ffi::CStr;

/// plan() checks everything and computes the weights without a change to the
/// scene, write() stores them. stop() raises once the call was cancelled.
const TRANSFER: &CStr = cr#"
import bmesh, bpy, json
import numpy as np

class Refused(Exception):
    pass

# The bones cannot move the geometry these make as the weights say.
MULTIPLY = {'ARRAY', 'MIRROR', 'REMESH', 'SCREW', 'SKIN'}

def active(m):
    return m.show_viewport or m.show_render

def rigs(o):
    """The armatures that move `o`. One that is there twice moves it twice."""
    found = [m for m in o.modifiers if m.type == 'ARMATURE' and m.object]
    for m in found:
        if not active(m) or not m.use_vertex_groups or m.vertex_group:
            raise Refused(f"Armature modifier '{m.name}' of '{o.name}' is off, does not use vertex groups or is limited to one: the weights cannot work as they say")
    return [m.object for m in found] + [o.parent] * (o.parent_type == 'ARMATURE')

def unread(o):
    return [m.name for m in o.modifiers if m.type != 'ARMATURE' and active(m)]

def moved(a, b, size):
    """Whether two matrices differ: rotation and scale, or the place for a bone of `size`."""
    off = np.abs(np.array(a) - np.array(b))
    return max(off[:3, :3].max(), off[:3, 3].max() / max(1, size)) > 1e-4

def points(o):
    """The vertices in world space, without modifiers."""
    if o.type != 'MESH' or not o.data.vertices:
        raise Refused(f"'{o.name}' is not a mesh with vertices")
    keys = o.data.shape_keys
    for k in keys.key_blocks[1:] if keys else ():
        if not k.mute and (k == o.active_shape_key if o.show_only_shape_key else k.value):
            raise Refused(f"'{o.name}' shows shape key '{k.name}', but weights are copied between the basis shapes: mute it")
    for m in o.modifiers:
        if m.type in MULTIPLY and active(m):
            raise Refused(f"modifier '{m.name}' of '{o.name}' makes geometry that the weights of this mesh do not fit: apply or remove it first")
    m = np.array(o.matrix_world, float)
    size = np.linalg.svd(m[:3, :3], compute_uv=False) if np.isfinite(m).all() else [0]
    if size[-1] <= 1e-7 * size[0]:
        raise Refused(f"the scale of '{o.name}' is zero or no number")
    co = np.empty(len(o.data.vertices) * 3, np.float32)
    o.data.vertices.foreach_get('co', co)
    if not np.isfinite(co).all():
        raise Refused(f"'{o.name}' has coordinates that are no numbers")
    return co.reshape(-1, 3) @ m[:3, :3].T + m[:3, 3]

def weights(o, column, stop):
    """One row per vertex, one column per group in {group index: column}."""
    W = np.zeros((len(o.data.vertices), len(column)), np.float32)
    for i, v in enumerate(o.data.vertices):
        if i % 4096 == 0:
            stop()
        for g in v.groups:
            if g.group in column:
                W[i, column[g.group]] = g.weight
    return W

def places(P):
    """For each vertex one that stands for all at its place, so that UV seams
    and touching shells do not tear."""
    to = np.arange(len(P))
    bm = bmesh.new()
    try:
        for p in P.tolist():
            bm.verts.new(p)
        bm.verts.index_update()
        near = 1e-5 * float(np.linalg.norm(np.ptp(P, axis=0)))
        for a, b in bmesh.ops.find_doubles(bm, verts=bm.verts[:], dist=near)['targetmap'].items():
            to[a.index] = b.index
    finally:
        bm.free()
    return to

def smooth(o, P, W, steps, stop):
    """Moves each vertex halfway to the mean of its neighbours, `steps` times."""
    to, E = places(P), np.empty(len(o.data.edges) * 2, np.int32)
    o.data.edges.foreach_get('vertices', E)
    E = np.unique(np.sort(to[E.reshape(-1, 2)], axis=1), axis=0)
    E = E[E[:, 0] != E[:, 1]]
    a, b = np.r_[E[:, 0], E[:, 1]], np.r_[E[:, 1], E[:, 0]]
    count = np.bincount(a, minlength=len(P))
    for _ in range(steps):
        for k in np.flatnonzero(W.any(0)):
            stop()
            w = W[:, k]
            W[:, k] = np.where(count, (w + np.bincount(a, w[b], len(P)) / np.maximum(count, 1)) / 2, w)
    return W[to]

def limited(W, limit):
    """The columns and values of the `limit` largest weights of each row that
    matter, with sum 1."""
    K = np.argsort(-W, axis=1, kind='stable')[:, :limit].copy()
    S = np.take_along_axis(W, K, 1)
    S[:, 1:][S[:, 1:] < 0.001] = 0
    return K, S / S.sum(1, keepdims=True)

def plan(body, garments, limit, steps, overwrite, own_mesh, stop):
    from mathutils.bvhtree import BVHTree
    if bpy.context.mode != 'OBJECT':
        raise Refused(f"Blender is in {bpy.context.mode} mode: transfer_weights needs Object Mode")
    if body in garments:
        raise Refused(f"'{body.name}' is the body: it cannot be a garment too")
    B, found = points(body), rigs(body)
    if len(found) != 1:
        raise Refused(f"'{body.name}' needs one armature, it has {', '.join(r.name for r in found) or 'none'}")
    rig = found[0]
    bones = {b.name for b in rig.data.bones if b.use_deform}
    if rig.data.pose_position == 'POSE':
        for b in rig.pose.bones:
            # A bendy bone also has a curve, which matrix_channel does not show.
            bends = range(b.bone.bbone_segments + 1) if b.bone.bbone_segments > 1 else ()
            if b.name in bones and (moved(b.matrix_channel, np.eye(4), b.bone.length) or any(
                    moved(b.bbone_segment_matrix(i), b.bbone_segment_matrix(i, rest=True), b.bone.length) for i in bends)):
                raise Refused(f"'{rig.name}' is posed (bone '{b.name}'), but meshes are compared at rest: clear the pose or set pose_position of the armature data to REST")
    groups = [g for g in body.vertex_groups if g.name in bones]
    WB = weights(body, {g.index: k for k, g in enumerate(groups)}, stop)
    total = WB.sum(1)
    body.data.calc_loop_triangles()
    T = np.empty(len(body.data.loop_triangles) * 3, np.int32)
    body.data.loop_triangles.foreach_get('vertices', T)
    T = T.reshape(-1, 3)
    T = T[(total[T] > 1e-6).all(1)]
    # Each triangle starts with its longest edge.
    edge = np.linalg.norm(B[np.roll(T, -1, 1)] - B[T], axis=2)
    T = np.take_along_axis(T, (edge.argmax(1)[:, None] + [0, 1, 2]) % 3, 1)
    if not len(T):
        raise Refused(f"no face of '{body.name}' has weights of deform bones of '{rig.name}'")
    WB /= np.maximum(total, 1e-6)[:, None]
    if not own_mesh and len({body.data, *(o.data for o in garments)}) <= len(garments):
        raise Refused("some of these objects or the body share one mesh: use shared_policy=make_single_user to give each its own mesh")
    reach = 0.05 * np.linalg.norm(np.ptp(B[T].reshape(-1, 3), axis=0))
    tree = BVHTree.FromPolygons(B.tolist(), T.tolist(), all_triangles=True)
    todo, rows, lines = [], [], []
    for o in garments:
        if any(i.library or i.override_library for i in (o, o.data) if i):
            raise Refused(f"'{o.name}' is linked from another file: make it local first")
        if o.parent_type == 'BONE':
            raise Refused(f"'{o.name}' is parented to a bone, which would move it twice: clear the parent first")
        P, mine = points(o), rigs(o)
        if mine and mine != [rig]:
            raise Refused(f"'{o.name}' follows {', '.join(r.name for r in mine)}, but it must follow {rig.name} once, as the body does")
        ours = [g for g in o.vertex_groups if g.name in bones]
        old = weights(o, {g.index: k for k, g in enumerate(ours)}, stop) > 0
        used, replaced = old.any(0), int(old.any(1).sum())
        del old
        if replaced and not overwrite:
            raise Refused(f"'{o.name}' already has bone weights on {replaced} vertices: options.overwrite=true replaces them")
        at, gap, face = np.empty(P.shape), np.empty(len(P)), np.empty(len(P), int)
        for i, p in enumerate(P.tolist()):
            if i % 4096 == 0:
                stop()
            at[i], _, face[i], gap[i] = tree.find_nearest(p)
        if gap.min() > reach:
            raise Refused(f"'{o.name}' is not on '{body.name}': its closest vertex is {gap.min():.3g} m away")
        # The place in the triangle, or on its longest edge if it is very thin.
        corner = T[face]
        a, u, v = B[corner[:, 0]], B[corner[:, 1]] - B[corner[:, 0]], B[corner[:, 2]] - B[corner[:, 0]]
        uu, uv, vv, pu, pv = ((x * y).sum(1) for x, y in ((u, u), (u, v), (v, v), (at - a, u), (at - a, v)))
        area = uu * vv - uv * uv
        flat = area <= 1e-8 * uu * uu
        t = np.where(flat, 0, (uu * pv - uv * pu) / np.where(flat, 1, area))
        s = (pu - t * uv) / np.where(uu, uu, 1)
        share = np.clip(np.stack([1 - s - t, s, t], 1), 0, 1).astype(np.float32)
        share /= share.sum(1, keepdims=True)
        W = sum(WB[corner[:, j]] * share[:, j, None] for j in range(3))
        K, S = limited(smooth(o, P, W, steps, stop) if steps else W, limit)
        del W
        most = (S > 0).sum(1)
        if not np.isfinite(S).all() or S.min() < 0 or abs(S.sum(1) - 1).max() > 1e-5 or most.min() < 1 or most.max() > limit:
            raise Refused(f"the weights computed for '{o.name}' are not valid, nothing was written")
        kept = {groups[k].name for k in np.unique(K[S > 0])}
        for g, old in zip(ours, used):
            if g.lock_weight and (old or g.name in kept):
                raise Refused(f"'{o.name}' has the locked vertex group '{g.name}', which this would change: unlock it first")
        todo.append((o, K, S))
        rows.append(row := {'object': o.name, 'vertices': len(P), 'bones': len(kept), 'most_influences': int(most.max()),
               'closest_m': round(float(gap.min()), 5), 'furthest_m': round(float(gap.max()), 5), 'replaced_vertices': replaced,
               'modifier_added': not mine, 'modifiers_not_read': unread(o)})
        lines.append(f"{o.name}: {len(P)} vertices, {row['bones']} bones of '{rig.name}', {row['closest_m']} to {row['furthest_m']} m from '{body.name}'"
                     + f', old bone weights of {replaced} vertices replaced' * bool(replaced) + ', added an Armature modifier' * (not mine)
                     + ', read without modifiers ' * bool(row['modifiers_not_read']) + ', '.join(row['modifiers_not_read']))
    stop()
    if unread(body):
        lines.append(f"{body.name}: read without modifiers {', '.join(unread(body))}")
    bare = int((total <= 1e-6).sum())
    if bare:
        lines.append(f"{body.name}: the faces at {bare} vertices without bone weight were left out")
    report = {'body': body.name, 'armature': rig.name, 'max_influences': limit, 'smooth_steps': steps,
              'body_modifiers_not_read': unread(body), 'body_vertices_without_weight': bare, 'garments': rows}
    return (rig, [g.name for g in groups], bones, todo), '\n  '.join(lines), json.dumps(report)

def write(plan, stop):
    rig, names, bones, todo = plan
    for o, K, S in todo:
        for g in o.vertex_groups:
            if g.name in bones:
                g.remove(list(range(len(K))))
        K[S == 0] = -1
        for k in np.unique(K[S > 0]):
            stop()
            g = o.vertex_groups.get(names[k]) or o.vertex_groups.new(name=names[k])
            for i, j in np.argwhere(K == k).tolist():
                g.add((i,), S[i, j], 'REPLACE')
        if not rigs(o):
            o.modifiers.new('Armature', 'ARMATURE').object = rig
"#;

pub(super) fn run(
    py: Python<'_>,
    a: &ObjectArgs,
    garments: &[Obj<'_>],
    shared: Shared,
) -> OpResult {
    let (mut limit, mut steps, mut overwrite) = (4, 10, false);
    for (key, v) in &a.options {
        let whole = |min: u64, max: u64| {
            let n = v.as_u64().filter(|n| (min..=max).contains(n));
            n.ok_or_else(|| invalid(format!("options.{key} is a whole number, {min} to {max}")))
        };
        match key.as_str() {
            "max_influences" => limit = whole(1, 1000)?,
            "smooth_steps" => steps = whole(0, 100)?,
            "overwrite" if v.is_boolean() => overwrite = v == true,
            "overwrite" => return Err(invalid("options.overwrite is true or false")),
            _ => {
                return Err(invalid(format!(
                    "unknown option '{key}' (max_influences, smooth_steps, overwrite)"
                )));
            }
        }
    }
    let bodies = match a.surface.is_empty() {
        true => Vec::new(),
        false => lookup::objects(py, &a.surface)?,
    };
    let [body] = &bodies[..] else {
        return Err(invalid("surface must name the one body to copy from"));
    };
    if shared == Shared::Reject {
        guard_shared(py, garments, shared, "transfer_weights")?;
    }
    update(py);

    let scope = PyDict::new(py);
    py.run(TRANSFER, Some(&scope), None)?;
    let scope = scope.as_any();
    let stop = PyCFunction::new_closure(py, None, None, |_, _| check_cancel(0, 1))?;
    let refused = scope.get_item("Refused")?;
    let garment_list = PyList::new(py, garments)?;
    let own_mesh = shared == Shared::Copy;
    let args = (body, garment_list, limit, steps, overwrite, own_mesh, &stop);
    let (plan, lines, report): (Obj<'_>, String, String) = scope
        .get_item("plan")?
        .call1(args)
        .map_err(|e| match e.matches(py, &refused) {
            Ok(true) => invalid(e.value(py).to_string()),
            _ => OpErr::Py(e),
        })?
        .extract()?;
    let (mut notes, mut done) = (Vec::new(), "Dry run, nothing was written. Would copy");
    if !a.dry_run {
        notes = guard_shared(py, garments, shared, "transfer_weights")?;
        scope.get_item("write")?.call1((plan, &stop))?;
        done = "Copied";
    }
    let mut data: Value = serde_json::from_str(&report).unwrap_or_default();
    data["dry_run"] = json!(a.dry_run);
    let reply = Reply {
        text: format!(
            "{done} the bone weights of the nearest surface, with {steps} smoothing steps and at most {limit} bones per vertex:\n  {lines}\nThis suits close garments. Look at loose areas (long skirts, wide sleeves, cloaks) in a few poses: they can stretch or follow the wrong bone."
        ),
        data: Some(data),
        ..Default::default()
    };
    with_notes(notes, Ok(reply))
}
