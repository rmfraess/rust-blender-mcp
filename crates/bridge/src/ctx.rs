//! UI context for code that runs from a timer, where bpy.context has no
//! window or area and most operators would fail their poll.

use crate::kwargs;
use crate::ops::util::object_mode;
use crate::px::{Obj, Px, bpy};
use crate::runtime::lock;
use pyo3::exceptions::PyKeyboardInterrupt;
use pyo3::prelude::*;

pub struct Override<'py> {
    cm: Option<Obj<'py>>,
}

/// Picks the largest 3D viewport of the first window and enters a
/// temp_override on it. A no-op in background mode.
pub fn enter(py: Python<'_>) -> PyResult<Override<'_>> {
    let bpy = bpy(py)?;
    let context = bpy.g("context")?;
    let windows = context.path("window_manager.windows")?.each()?;
    let Some(window) = windows.into_iter().next() else {
        return Ok(Override { cm: None });
    };
    let screen = window.g("screen")?;
    let mut best: Option<(i64, Obj<'_>)> = None;
    for area in screen.g("areas")?.each()? {
        if area.string("type")? == "VIEW_3D" {
            let size = area.i("width")? * area.i("height")?;
            if best.as_ref().is_none_or(|(s, _)| size > *s) {
                best = Some((size, area));
            }
        }
    }
    let kw = kwargs!(py, "window" => &window, "screen" => &screen);
    if let Some((_, area)) = best {
        for region in area.g("regions")?.each()? {
            if region.string("type")? == "WINDOW" {
                kw.set_item("region", region)?;
                break;
            }
        }
        kw.set_item("area", area)?;
    }
    let cm = context.kw("temp_override", &kw)?;
    cm.call_method0("__enter__")?;
    Ok(Override { cm: Some(cm) })
}

impl Override<'_> {
    pub fn exit(self) {
        drop(self);
    }
}

impl Drop for Override<'_> {
    fn drop(&mut self) {
        if let Some(cm) = &self.cm {
            let py = cm.py();
            // The script may have closed the window or loaded another file.
            let _ = cm.call_method1("__exit__", (py.None(), py.None(), py.None()));
        }
    }
}

/// Tags only the 3D Viewport sidebar (`UI`) regions across all open windows
/// for repaint, avoiding full scene redraws. Best-effort and a no-op in
/// background mode.
pub fn redraw_ui_sidebar(py: Python<'_>) {
    let _ = redraw_ui_sidebar_inner(py);
}

fn redraw_ui_sidebar_inner(py: Python<'_>) -> PyResult<()> {
    let bpy = bpy(py)?;
    if bpy
        .path("app.background")?
        .extract::<bool>()
        .unwrap_or(false)
    {
        return Ok(());
    }
    let Some(wm) = bpy.g("context")?.opt("window_manager")? else {
        return Ok(());
    };
    for window in wm.g("windows")?.each()? {
        let Some(screen) = window.opt("screen")? else {
            continue;
        };
        for area in screen.g("areas")?.each()? {
            if area.string("type")? == "VIEW_3D" {
                for region in area.g("regions")?.each()? {
                    if region.string("type")? == "UI" {
                        let _ = region.call_method0("tag_redraw");
                    }
                }
            }
        }
    }
    Ok(())
}

static BASELINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Where the running call started, for its rollback.
#[derive(Clone)]
struct Start {
    mode: String,
    /// Whether going back to here would restore the whole file: undo was on,
    /// the mode saved whole-file steps and the active step, where listed, is one.
    whole: bool,
    /// None before Blender 5.3, which does not list its undo steps.
    step: Option<Option<Step>>,
}

static START: std::sync::Mutex<Option<Start>> = std::sync::Mutex::new(None);

/// An entry of the undo history. A new step can get the address of a freed one,
/// so the name is compared too.
#[derive(Clone, PartialEq)]
struct Step {
    address: usize,
    name: String,
    /// A step of Blender's global undo, which holds the whole file.
    whole: bool,
}

/// The active undo step, as far as this Blender tells.
fn active_step(py: Python<'_>) -> Option<Option<Step>> {
    let stack = bpy(py)
        .and_then(|b| b.path("context.window_manager.undo_stack"))
        .ok()?;
    let read = || -> PyResult<Step> {
        let step = stack.g("steps")?.get_item(stack.i("active_index")?)?;
        Ok(Step {
            address: step.call_method0("as_pointer")?.extract()?,
            name: step.string("name")?,
            whole: step.string("type")? == "GLOBAL_UNDO",
        })
    };
    Some(read().ok())
}

fn mode(py: Python<'_>) -> String {
    bpy(py)
        .and_then(|b| b.path("context.mode")?.extract())
        .unwrap_or_default()
}

/// Whether an undo step saved in this mode holds the whole file. Each Edit mode
/// has steps of its own kind, holding only what is edited; so do strokes in
/// Sculpt, Texture Paint and Particle Edit, and paint under a curve brush.
fn saves_whole_file(py: Python<'_>, mode: &str) -> bool {
    let paint = match mode {
        "OBJECT" | "POSE" => return true,
        "PAINT_WEIGHT" => "weight_paint",
        "PAINT_VERTEX" => "vertex_paint",
        _ => return false,
    };
    let curve = || -> PyResult<bool> {
        let settings = bpy(py)?.path("context.tool_settings")?.g(paint)?;
        match settings.opt("brush")? {
            Some(brush) => Ok(brush.string("stroke_method")? == "CURVE"),
            None => Ok(false),
        }
    };
    !curve().unwrap_or(true)
}

/// A background Blender starts with an empty undo history, so there would be
/// nothing to roll back to. Record the current state once, before the first
/// change (and again after a file is loaded). An error means that the call was
/// cancelled meanwhile: the state may not be recorded, so nothing may change.
/// Every call that may be rolled back comes through here before it changes
/// anything, so where it starts is noted too.
pub fn ensure_baseline(py: Python<'_>) -> PyResult<()> {
    use std::sync::atomic::Ordering;
    let background = bpy(py)
        .and_then(|b| b.path("app.background")?.extract::<bool>())
        .unwrap_or(false);
    if background && !BASELINE.load(Ordering::SeqCst) && undo_push(py, "MCP baseline") {
        BASELINE.store(true, Ordering::SeqCst);
    }
    if crate::runtime::cancelled() {
        return Err(PyKeyboardInterrupt::new_err("cancelled"));
    }
    let mode = mode(py);
    let step = active_step(py);
    let whole = undo_records(py)
        && saves_whole_file(py, &mode)
        && step
            .as_ref()
            .is_none_or(|s| s.as_ref().is_some_and(|s| s.whole));
    *lock(&START) = Some(Start { mode, whole, step });
    Ok(())
}

pub fn reset_baseline() {
    BASELINE.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// Adds an undo step for everything done since the previous one. An edit is
/// committed or rolled back under a runtime::shield.
pub fn undo_push(py: Python<'_>, message: &str) -> bool {
    bpy(py)
        .and_then(|b| {
            let kw = kwargs!(py, "message" => message);
            b.path("ops.ed.undo_push")?.call((), Some(&kw))
        })
        .and_then(|result| result.contains("FINISHED"))
        .unwrap_or(false)
}

/// Whether an undo step is saved at all. With global undo off or no steps kept,
/// undo_push still finishes but saves nothing, and undo then steps back over
/// earlier work.
fn undo_records(py: Python<'_>) -> bool {
    bpy(py)
        .and_then(|b| {
            let edit = b.path("context.preferences.edit")?;
            Ok(edit.g("use_global_undo")?.is_truthy()? && edit.i("undo_steps")? > 0)
        })
        .unwrap_or(false)
}

const NOT_ROLLED_BACK: &str = "Rollback was not possible: partial changes may remain.";
const RECORDED: &str =
    "Rollback was not possible: partial changes may remain, now recorded as an undo step.";

/// Blender 5.3 crashes saving a step in Particle Edit on an object that is
/// disabled in viewports.
fn push_would_crash(py: Python<'_>) -> bool {
    mode(py) == "PARTICLE"
        && bpy(py)
            .and_then(|b| b.path("context.object.hide_viewport")?.is_truthy())
            .unwrap_or(true)
}

/// Discards uncommitted changes by snapshotting them and stepping back. Ok only
/// when that is known to have brought the whole file back; otherwise what to
/// tell the caller.
///
/// A call that began in Object Mode returns there first: a snapshot taken in
/// Edit Mode holds the edited data only, and stepping back from it leaves the
/// rest of the file as the call left it. A snapshot that is not stepped back
/// from stays as a step, so that undoing a later edit does not take the failed
/// call's changes, or the call before it, along.
pub fn rollback(py: Python<'_>) -> Result<(), &'static str> {
    // Without undo nothing can be taken back, so nothing is touched.
    if !undo_records(py) {
        return Err(NOT_ROLLED_BACK);
    }
    let start = lock(&START).clone();
    if start.as_ref().is_some_and(|s| s.mode == "OBJECT") {
        let _ = object_mode(py);
    }
    if push_would_crash(py) || !undo_push(py, "MCP failed step") {
        return Err(NOT_ROLLED_BACK);
    }
    if start.is_some_and(|s| step_back(py, &s)) {
        Ok(())
    } else {
        Err(RECORDED)
    }
}

/// From the snapshot to where the call started, where that restores all of it.
fn step_back(py: Python<'_>, start: &Start) -> bool {
    let pushed_whole = match active_step(py) {
        Some(step) => step.is_some_and(|s| s.whole),
        None => saves_whole_file(py, &mode(py)),
    };
    if !(start.whole && pushed_whole && history(py, "undo")) {
        return false;
    }
    // A script that saved a step or loaded a file leaves this somewhere else.
    let arrived = start.step.is_none() || active_step(py) == start.step;
    let reached = mode(py);
    // In another mode, the step before was left without a step of its own. The
    // mode is all there is to restore if the call began in Object Mode and that
    // step holds the whole file; otherwise go forward again.
    let restored = arrived
        && (reached == start.mode
            || (start.mode == "OBJECT"
                && saves_whole_file(py, &reached)
                && object_mode(py).is_ok()));
    if !restored {
        history(py, "redo");
    }
    restored
}

/// Runs bpy.ops.ed.undo or redo.
fn history(py: Python<'_>, operator: &str) -> bool {
    bpy(py)
        .and_then(|b| b.path("ops.ed")?.g(operator)?.call0())
        .and_then(|result| result.contains("FINISHED"))
        .unwrap_or(false)
}
