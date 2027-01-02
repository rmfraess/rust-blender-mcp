//! measure action=check profile=rig: constraints that lack their target, bone
//! or vertex group, vertices without deform weight, and vertices that more
//! bones move than an engine takes. Reads only, in Edit Mode too.

use crate::error::{OpResult, invalid};
use crate::kwargs;
use crate::lookup;
use crate::ops::inventory::{check_cancel, depsgraph};
use crate::px::{Obj, Px, bpy};
use bmcp_proto::{CheckArgs, Reply};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PySet};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::ffi::CStr;

/// The loop over every vertex. Weights are only reachable one by one, and
/// bmesh in Python is the fastest way to them. Each modifier is its deform
/// groups, its mask group and whether that is inverted. Like Blender, one acts
/// unless the mask weight is 0, or 1 when inverted, and ignores its mask on a
/// mesh without weights. Mask -1, inverted, acts everywhere.
const SCAN: &CStr = cr#"
def scan(bm, modifiers, limit, top):
    layer = bm.verts.layers.deform.active
    masked = layer is not None and any(mask >= 0 for _, mask, _ in modifiers)
    known = deform = set().union(*(groups for groups, _, _ in modifiers))
    by_acting = {}
    out = bare = other_only = over = most = 0
    bare_at, over_at = [], []
    for i, v in enumerate(bm.verts):
        n = 0
        other = False
        if masked:
            weights = v[layer]
            acting = tuple([weights.get(mask, 0) != invert for _, mask, invert in modifiers])
            if True not in acting:
                out += 1
                continue
            deform = by_acting.get(acting)
            if deform is None:
                deform = set().union(*(m[0] for m, on in zip(modifiers, acting) if on))
                by_acting[acting] = deform
        if layer is not None:
            for group, weight in v[layer].items():
                if weight > 0:
                    if group in deform:
                        n += 1
                    elif group not in known:
                        other = True
        if n == 0:
            bare += 1
            other_only += other
            if len(bare_at) < top:
                bare_at.append(i)
        elif n > limit:
            over += 1
            if len(over_at) < top:
                over_at.append(i)
        if n > most:
            most = n
    return len(bm.verts), out, bare, other_only, bare_at, over, over_at, most
"#;

/// What scan returns.
type Weights = (
    usize,
    usize,
    usize,
    usize,
    Vec<usize>,
    usize,
    Vec<usize>,
    usize,
);

/// Of an Armature modifier: its deform bones, its mask group ("" for none) and
/// whether that is inverted.
type Skin = (HashSet<String>, String, bool);

/// Blender makes an IK constraint without a target on purpose
/// (`pose.ik_add(with_targets=False)`), and one whose target was deleted looks
/// the same.
const NO_IK_TARGET: &str =
    "no target, which is only right if the chain is meant to be posed by hand";

/// The bones of an armature object. In Edit Mode `bones` still has those from
/// before it.
fn bones<'py>(rig: &Obj<'py>) -> PyResult<Obj<'py>> {
    let data = rig.g("data")?;
    let live = data.b("is_editmode")?;
    data.g(if live { "edit_bones" } else { "bones" })
}

/// Says so when `target` lacks the bone or vertex group `name`. Blender
/// ignores the name on targets that have neither.
fn missing(target: &Obj<'_>, name: &str) -> PyResult<Option<String>> {
    let (what, all) = match target.string("type")?.as_str() {
        "ARMATURE" => ("bone", bones(target)?),
        "MESH" | "LATTICE" => ("vertex group", target.g("vertex_groups")?),
        _ => return Ok(None),
    };
    let found = all.call_method1("get", (name,))?;
    let target = target.string("name")?;
    Ok(found
        .is_none()
        .then(|| format!("no {what} '{name}' in '{target}'")))
}

/// What a constraint lacks. Its `is_valid` stays true when only the bone or
/// vertex group is gone.
fn problems(c: &Obj<'_>, kind: &str) -> PyResult<Vec<String>> {
    let mut out = Vec::new();
    if kind == "ARMATURE" {
        let slots = c.g("targets")?.each()?;
        if slots.is_empty() {
            out.push("no targets".into());
        }
        for (i, slot) in slots.iter().enumerate() {
            let bone = slot.string("subtarget")?;
            let problem = match slot.opt("target")? {
                None => Some("no armature".into()),
                Some(_) if bone.is_empty() => Some("no bone set".into()),
                Some(rig) => missing(&rig, &bone)?,
            };
            out.extend(problem.map(|p| format!("target {}: {p}", i + 1)));
        }
    }
    // With an evaluation time of its own, an action ignores its target.
    let timed = kind == "ACTION" && c.b("use_eval_time")?;
    // A pivot without a target turns around its own offset.
    if c.hasattr("target")? && kind != "PIVOT" && !timed && c.opt("target")?.is_none() {
        out.push(
            if kind == "IK" {
                NO_IK_TARGET
            } else {
                "no target"
            }
            .into(),
        );
    }
    let custom = c.string("owner_space")? == "CUSTOM" || c.string("target_space")? == "CUSTOM";
    if custom && c.opt("space_object")?.is_none() {
        out.push("custom space: no object".into());
    }
    for (used, target, name, label) in [
        (!timed, "target", "subtarget", ""),
        (true, "pole_target", "pole_subtarget", "pole target: "),
        (custom, "space_object", "space_subtarget", "custom space: "),
    ] {
        if !used || !c.hasattr(name)? {
            continue;
        }
        let name = c.string(name)?;
        if let Some(target) = c.opt(target)?
            && !name.is_empty()
        {
            out.extend(missing(&target, &name)?.map(|p| format!("{label}{p}")));
        }
    }
    Ok(out)
}

/// The weights of a mesh object, and whether they are of its evaluated mesh:
/// Blender does not evaluate objects that are disabled or outside the view
/// layer.
fn weights(
    py: Python<'_>,
    scan: &Obj<'_>,
    o: &Obj<'_>,
    skins: &[Skin],
    evaluated: bool,
    (limit, top): (usize, usize),
) -> PyResult<(Weights, bool)> {
    let bmesh = py.import("bmesh")?;
    let mut source = o.clone();
    if evaluated {
        source = o.call_method1("evaluated_get", (depsgraph(py)?,))?;
    }
    let evaluated = source.b("is_evaluated")?;
    let modifiers = PyList::empty(py);
    let all = source.g("vertex_groups")?.each()?;
    for (bones, mask, invert) in skins {
        let groups = PySet::empty(py)?;
        // A mask that the mesh does not have limits nothing.
        let mut mask_at = -1;
        for g in &all {
            let (name, index) = (g.string("name")?, g.i("index")?);
            if bones.contains(&name) {
                groups.add(index)?;
            }
            if name == *mask {
                mask_at = index;
            }
        }
        modifiers.append((groups, mask_at, *invert || mask_at < 0))?;
    }
    // In Edit Mode the live weights are in Blender's own bmesh: never freed here.
    let data = o.g("data")?;
    let editing = !evaluated && data.b("is_editmode")?;
    let bm = if editing {
        bmesh.call_method1("from_edit_mesh", (&data,))?
    } else {
        bmesh.call_method0("new")?
    };
    let result = (|| {
        if !editing {
            let mesh = if evaluated {
                source.call_method0("to_mesh")?
            } else {
                data
            };
            let plain = kwargs!(py, "face_normals" => false, "vertex_normals" => false);
            bm.call_method("from_mesh", (mesh,), Some(&plain))?;
        }
        scan.call1((&bm, modifiers, limit, top))?.extract()
    })();
    // Both run whatever failed before them.
    let freed = (!editing).then(|| bm.call_method0("free")).transpose();
    let cleared = evaluated
        .then(|| source.call_method0("to_mesh_clear"))
        .transpose();
    let weights = result?;
    freed?;
    cleared?;
    Ok((weights, evaluated))
}

/// "vertices 1, 2" or "first 20: 1, 2, ..." for a sample of `total`.
fn sample(at: &[usize], total: usize) -> String {
    let list: Vec<String> = at.iter().map(usize::to_string).collect();
    if at.len() < total {
        format!("first {}: {}", at.len(), list.join(", "))
    } else {
        format!("vertices {}", list.join(", "))
    }
}

/// The row of a mesh whose weights are not checked.
fn skip(name: &str, reason: &str) -> (String, Value) {
    (
        format!("info  {name}: weights not checked, {reason}"),
        json!({"object": name, "reason": reason}),
    )
}

pub fn run(py: Python<'_>, a: &CheckArgs) -> OpResult {
    let top = a.top.unwrap_or(20).max(1);
    let limit = a.max_influences.unwrap_or(4);
    if limit == 0 {
        return Err(invalid("max_influences must be at least 1"));
    }
    let evaluated = a.evaluated.unwrap_or(false);
    let objects = if a.objects.is_empty() {
        bpy(py)?.path("context.scene.objects")?.each()?
    } else {
        lookup::objects(py, &a.objects)?
    };
    let helper = PyDict::new(py);
    py.run(SCAN, Some(&helper), None)?;
    let scan = helper.as_any().get_item("scan")?;

    // Each row with its line of text.
    let (mut broken, mut modifiers) = (Vec::new(), Vec::new());
    let (mut meshes, mut skipped, mut as_base) = (Vec::new(), Vec::new(), Vec::new());
    let (mut constraints, mut mild, mut checked) = (0, 0, 0);
    let (mut vertices, mut masked_out, mut unweighted, mut over_limit) = (0, 0, 0, 0);
    let (mut bare_meshes, mut over_meshes) = (0, 0);
    for o in &objects {
        let name = o.string("name")?;
        let mut owners = vec![(None, o.clone())];
        if let Some(pose) = o.opt("pose")? {
            for b in pose.g("bones")?.each()? {
                owners.push((Some(b.string("name")?), b));
            }
        }
        for (bone, owner) in &owners {
            check_cancel(0, 1)?;
            for c in owner.g("constraints")?.each()? {
                constraints += 1;
                let kind = c.string("type")?;
                let problems = problems(&c, &kind)?;
                if problems.is_empty() {
                    continue;
                }
                let state = if c.b("mute")? {
                    Some("muted")
                } else {
                    (c.f("influence")? == 0.0).then_some("influence 0")
                };
                let warning = state.is_some() || problems == [NO_IK_TARGET];
                mild += usize::from(warning);
                let constraint = c.string("name")?;
                let line = format!(
                    "{} {name}, {}constraint '{constraint}' ({kind}{}): {}",
                    if warning { "WARN " } else { "ERROR" },
                    bone.as_ref()
                        .map(|b| format!("bone '{b}', "))
                        .unwrap_or_default(),
                    state.map(|s| format!(", {s}")).unwrap_or_default(),
                    problems.join("; ")
                );
                let severity = if warning { "warning" } else { "error" };
                broken.push((
                    line,
                    json!({"object": name, "bone": bone, "constraint": constraint, "type": kind,
                           "state": state, "severity": severity, "problems": problems}),
                ));
            }
        }

        if o.string("type")? != "MESH" {
            continue;
        }
        let (mut rigs, mut skins) = (Vec::new(), Vec::new());
        let mut reason = match o.opt("parent")? {
            Some(p) if o.string("parent_type")? == "BONE" => format!(
                "parented to bone '{}' of '{}'",
                o.string("parent_bone")?,
                p.string("name")?
            ),
            _ => "no Armature modifier".into(),
        };
        for m in o.g("modifiers")?.each()? {
            if m.string("type")? != "ARMATURE" {
                continue;
            }
            let off = !m.b("show_viewport")? && !m.b("show_render")?;
            match m.opt("object")? {
                _ if off => reason = "its Armature modifier is off".into(),
                Some(rig) if rig.string("type")? == "ARMATURE" => {
                    if !m.b("use_vertex_groups")? {
                        reason = "its Armature modifier uses no vertex groups".into();
                        continue;
                    }
                    rigs.push(rig.string("name")?);
                    let mut deform = HashSet::new();
                    for b in bones(&rig)?.each()? {
                        if b.b("use_deform")? {
                            deform.insert(b.string("name")?);
                        }
                    }
                    let invert = m.b("invert_vertex_group")?;
                    skins.push((deform, m.string("vertex_group")?, invert));
                }
                gone => {
                    // An object gone from its library is an empty without data.
                    let has = match gone {
                        Some(o) => format!("has a missing armature, '{}'", o.string("name")?),
                        None => "has no armature".into(),
                    };
                    let modifier = m.string("name")?;
                    modifiers.push((
                        format!("WARN  {name}: modifier '{modifier}' {has}"),
                        json!({"object": name, "modifier": modifier}),
                    ));
                    reason = format!("its Armature modifier {has}");
                }
            }
        }
        if rigs.is_empty() {
            skipped.push(skip(&name, &reason));
            continue;
        }
        let (w, read_evaluated) = weights(py, &scan, o, &skins, evaluated, (limit, top))?;
        let (verts, out, bare, other_only, bare_at, over, over_at, most) = w;
        if evaluated && !read_evaluated {
            as_base.push((
                format!(
                    "info  {name}: not evaluated in this view layer, so its base mesh was read"
                ),
                json!(name),
            ));
        }
        if verts == 0 {
            skipped.push(skip(&name, "no vertices"));
            continue;
        }
        if out == verts {
            let reason = "its Armature modifier mask leaves out every vertex";
            skipped.push(skip(&name, reason));
            continue;
        }
        checked += 1;
        vertices += verts;
        masked_out += out;
        unweighted += bare;
        over_limit += over;
        let mut lines = Vec::new();
        if bare > 0 {
            bare_meshes += 1;
            let other = if other_only > 0 {
                format!(" ({other_only} only in groups of no deform bone)")
            } else {
                String::new()
            };
            lines.push(format!(
                "ERROR {name}: {bare} of {verts} vertices without deform weight{other}; {}",
                sample(&bare_at, bare)
            ));
        }
        if over > 0 {
            over_meshes += 1;
            lines.push(format!(
                "WARN  {name}: {over} of {verts} vertices over {limit} influences (up to {most}); {}",
                sample(&over_at, over)
            ));
        }
        if !lines.is_empty() {
            let mut row = json!({"object": name, "armatures": rigs, "vertices": verts,
                       "unweighted": bare, "unweighted_in_other_groups": other_only,
                       "unweighted_sample": bare_at, "over_limit": over,
                       "over_limit_sample": over_at, "most_influences": most});
            if out > 0 {
                row["masked_out"] = json!(out);
            }
            meshes.push((lines.join("\n  "), row));
        }
    }
    // A cancel whose exception got lost in the last scan.
    check_cancel(0, 1)?;

    let errors = broken.len() - mild + bare_meshes;
    let warnings = mild + modifiers.len() + over_meshes;
    let mut totals = json!({
        "objects": objects.len(), "constraints": constraints, "broken_constraints": broken.len(),
        "meshes": checked, "vertices": vertices, "unweighted": unweighted,
        "over_limit": over_limit, "skipped_meshes": skipped.len(),
        "errors": errors, "warnings": warnings,
    });
    let mut left_out = String::new();
    if masked_out > 0 {
        totals["masked_out"] = json!(masked_out);
        left_out = format!(", {masked_out} of them left out by modifier masks");
    }
    let mut out = format!(
        "Rig check of {} object(s), {} mesh, at most {limit} influences: {constraints} constraint(s), {checked} skinned mesh(es) with {vertices} vertices{left_out}\n",
        objects.len(),
        if evaluated { "evaluated" } else { "base" },
    );
    // Errors first, so a short list keeps them.
    broken.sort_by_key(|(line, _)| !line.starts_with("ERROR"));
    meshes.sort_by_key(|(line, _)| !line.starts_with("ERROR"));
    let mut data = json!({
        "profile": "rig", "checked": constraints + checked > 0, "evaluated": evaluated,
        "max_influences": limit, "totals": totals,
    });
    let (mut shortened, mut notes) = (Vec::new(), String::new());
    for (key, rows) in [
        ("constraints", broken),
        ("modifiers_without_armature", modifiers),
        ("meshes", meshes),
        ("skipped_meshes", skipped),
        ("read_as_base", as_base),
    ] {
        let total = rows.len();
        if total > top {
            shortened.push(key);
            notes.push_str(&format!(
                "  list shortened: shows {top} of {total} {}; the totals count all\n",
                key.replace('_', " ")
            ));
        }
        let (lines, rows): (Vec<String>, Vec<Value>) = rows.into_iter().take(top).unzip();
        for line in lines {
            out.push_str(&format!("  {line}\n"));
        }
        data[key] = json!(rows);
    }
    data["shortened"] = json!(shortened);
    out.push_str(&notes);
    if constraints + checked == 0 {
        out.push_str("  Nothing was checked: no constraints and no skinned meshes here.\n");
    } else if errors + warnings == 0 {
        out.push_str("  ok\n");
    }
    out.push_str(&format!(
        "Total: {errors} error(s), {warnings} warning(s). Profile Rig.\n"
    ));
    Ok(Reply {
        text: out,
        data: Some(data),
        ..Default::default()
    })
}
