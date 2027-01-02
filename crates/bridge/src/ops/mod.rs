pub mod animate;
pub mod asset;
pub mod backup;
pub mod bake;
pub mod batch;
pub mod budget;
pub mod buffer;
pub mod camera_path;
pub mod check;
pub mod cloth;
pub mod curve_spec;
pub mod dedupe;
pub mod docs;
pub mod exec;
pub mod filediff;
pub mod heavy;
pub mod identity;
pub mod inspect;
pub mod inventory;
pub mod io;
pub mod library;
pub mod look;
pub mod look_sheets;
pub mod material;
pub mod material_inv;
pub mod measure;
pub mod merge;
pub mod mesh;
pub mod mesh_edit;
pub mod modifier;
pub mod nodes;
pub mod object;
pub mod object_admin;
pub mod render;
pub mod render_cfg;
pub mod render_passes;
pub mod render_pose;
pub mod rig_check;
pub mod scatter;
pub mod scene;
pub mod scene_inventory;
pub mod set;
pub mod stage;
pub mod stat;
pub mod swap;
pub mod util;
pub mod uv;
pub mod weight_transfer;

use crate::error::{OpErr, OpResult, invalid};
use crate::px::{Px, bpy};
use crate::transport::Job;
use crate::{ctx, prof, runtime, snapshot};
use bmcp_proto::{
    AnimateAction, FileAction, InspectAction, MeasureAction, MeshEditOp, NodesAction, Op, Reply,
};
use pyo3::exceptions::PyKeyboardInterrupt;
use pyo3::prelude::*;

/// Turns a panic in an operation into an ordinary failure, so the caller still
/// rolls back and does its bookkeeping instead of unwinding past it.
pub fn contain_panics(f: impl FnOnce() -> OpResult) -> OpResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|panic| {
        let msg = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "unknown panic".into());
        Err(OpErr::Fail(bmcp_proto::Failure::new(
            bmcp_proto::FailKind::Internal,
            format!("bridge bug: {msg}"),
        )))
    })
}

/// Runs a scene-changing operation as one undo step, rolls it back if it
/// fails, and appends what changed to the reply.
pub fn transaction(py: Python<'_>, label: &str, f: impl FnOnce() -> OpResult) -> OpResult {
    let before = snapshot::take(py)?;
    prof::mark("snapshot");
    let ov = ctx::enter(py)?;
    ctx::ensure_baseline(py)?;
    prof::mark("context");
    let result = contain_panics(f);
    prof::mark("op");
    let shield = runtime::shield(py);
    let outcome = match result {
        Ok(_) if shield.cancelled => Err(PyKeyboardInterrupt::new_err("cancelled").into()),
        result => result,
    };
    let outcome = match outcome {
        Ok(reply) => {
            runtime::scene_changed();
            let _ = bpy(py).and_then(|b| b.path("context.view_layer")?.call_method0("update"));
            prof::mark("update");
            ctx::undo_push(py, &format!("MCP: {label}"));
            prof::mark("undo_push");
            Ok(reply)
        }
        Err(e) => {
            let rolled_back = ctx::rollback(py);
            if rolled_back.is_err() {
                runtime::scene_changed();
            }
            let mut failure = e.into_failure(py);
            failure.message.push('\n');
            failure
                .message
                .push_str(rolled_back.map_or_else(|why| why, |()| "The scene was rolled back."));
            Err(OpErr::Fail(failure))
        }
    };
    ov.exit();
    let mut reply = outcome?;
    let after = snapshot::take(py)?;
    prof::mark("snapshot2");
    if let Some(d) = snapshot::diff(&before, &after) {
        reply.text.push_str(&format!("\nchanges:\n{d}\n"));
    }
    Ok(reply)
}

pub fn dispatch(py: Python<'_>, job: &Job) -> OpResult {
    run_op(py, job, &job.op)
}

/// Runs one operation the way a call of its own would: as a transaction
/// when it changes the scene.
pub fn run_op(py: Python<'_>, job: &Job, op: &Op) -> OpResult {
    match op {
        Op::Batch(a) => batch::run(py, job, a),
        // The save comes after the merge's undo step, so a failed save
        // leaves an undoable merge and the saved file is the merged scene.
        Op::File(a) if a.action == FileAction::Merge => {
            let reply = transaction(py, "merge", || merge::merge(py, a))?;
            merge::save(py, a, reply)
        }
        op => match undo_label(op) {
            Some(label) => transaction(py, label, || run_body(py, job, op)),
            None => run_body(py, job, op),
        },
    }
}

/// The undo step name of operations that run as a transaction; None for
/// those that only read or manage the undo history themselves.
fn undo_label(op: &Op) -> Option<&'static str> {
    Some(match op {
        Op::Nodes(a) if matches!(a.action, NodesAction::Apply) => "nodes",
        Op::File(a) if a.action == FileAction::Import => "import",
        Op::MeshEdit(a) if a.op == MeshEditOp::SetGeometry => "mesh_set",
        Op::Asset(_) => "asset",
        Op::Object(_) if op.mutates() => "object",
        Op::Library(a) if op.mutates() && a.action != bmcp_proto::LibraryAction::Catalogs => {
            "assets"
        }
        Op::Set(_) => "set",
        Op::Modifier(a) if !matches!(a.action, bmcp_proto::ModifierAction::List) => "modifier",
        // A manifest writes a file, not the scene: no undo step, no revision.
        Op::Material(a) if op.mutates() && a.action != bmcp_proto::MaterialAction::Manifest => {
            "material"
        }
        Op::MeshEdit(_) => "mesh_edit",
        Op::Uv(_) if op.mutates() => "uv",
        Op::Bake(_) => "bake",
        Op::Render(a) if matches!(a.action, bmcp_proto::RenderAction::Configure) => "render",
        Op::Animate(a) if !matches!(a.action, AnimateAction::Get) => "animate",
        Op::Stage(_) if op.mutates() => "stage",
        Op::Scene(_) if op.mutates() => "view_layer",
        Op::File(a) if a.action == FileAction::Dedupe && op.mutates() => "dedupe",
        Op::File(a)
            if matches!(a.action, FileAction::Relink | FileAction::Purge) && op.mutates() =>
        {
            "file"
        }
        _ => return None,
    })
}

/// The work of an operation without the transaction around it.
pub fn run_body(py: Python<'_>, job: &Job, op: &Op) -> OpResult {
    match op {
        Op::Ping => Ok(Reply::text("pong")),
        Op::Shutdown => Ok(Reply::text("shutting down")),
        Op::Exec(a) => exec::run(py, job, a),
        Op::Scene(a) if a.view_layer_action.is_none() => scene::run(py, a),
        Op::Scene(a) => scene::view_layers(py, a),
        Op::Inspect(a) => match a.action {
            InspectAction::Datablock if a.target.trim().is_empty() => Err(invalid(
                "inspect needs target: \"kind:Name\" or a path under bpy.data",
            )),
            InspectAction::Datablock => inspect::run(py, a),
            InspectAction::Docs if a.query.trim().is_empty() => Err(invalid(
                "inspect docs needs query: an operator, a type, a member or search words",
            )),
            InspectAction::Docs => docs::run(py, &a.to_docs()),
            InspectAction::Mesh if a.object.trim().is_empty() => {
                Err(invalid("inspect mesh needs object: the mesh object's name"))
            }
            InspectAction::Mesh => mesh::get(py, &a.to_mesh_get()),
        },
        Op::Look(a) => look::run(py, a),
        Op::Render(a) => render::run(py, job, a),
        Op::Nodes(a) => nodes::run(py, a),
        Op::File(a) if a.action == FileAction::Merge => {
            merge::merge(py, a).and_then(|reply| merge::save(py, a, reply))
        }
        Op::File(a) => io::file(py, a),
        Op::Library(a) => library::run(py, a),
        Op::Undo(a) => io::undo(py, a),
        Op::Asset(a) => asset::run(py, a),
        Op::Object(a) => object::run(py, a),
        Op::Set(a) => set::run(py, a),
        Op::Modifier(a) if matches!(a.action, bmcp_proto::ModifierAction::List) => {
            let ov = ctx::enter(py)?;
            let result = modifier::list(py, a);
            ov.exit();
            result
        }
        Op::Modifier(a) => modifier::run(py, a),
        Op::Material(a) => material::run(py, a),
        Op::MeshEdit(a) if a.op == MeshEditOp::SetGeometry => mesh::set(py, &a.to_set_geometry()),
        Op::MeshEdit(a) => mesh_edit::run(py, a),
        Op::Uv(a) => uv::run(py, a),
        Op::Bake(a) => bake::run(py, a),
        Op::Animate(a) => animate::run(py, a),
        Op::Stage(a) => stage::run(py, a),
        Op::Measure(a) if a.action == MeasureAction::Check => check::run(py, &a.to_check()),
        Op::Measure(a) => {
            let ov = ctx::enter(py)?;
            let result = measure::run(py, a);
            ov.exit();
            result
        }
        Op::Batch(_) => Err(crate::error::invalid(
            "a batch cannot contain another batch",
        )),
    }
}
