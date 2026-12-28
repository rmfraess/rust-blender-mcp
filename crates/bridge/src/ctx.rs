//! UI context for code that runs from a timer, where bpy.context has no
//! window or area and most operators would fail their poll.

use crate::kwargs;
use crate::px::{Obj, Px, bpy};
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

static BASELINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A background Blender starts with an empty undo history, so there would be
/// nothing to roll back to. Record the current state once, before the first
/// change (and again after a file is loaded). An error means that the call was
/// cancelled meanwhile: the state may not be recorded, so nothing may change.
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

/// Discards uncommitted changes by snapshotting them and stepping back.
pub fn rollback(py: Python<'_>) -> bool {
    if !undo_push(py, "MCP failed step") {
        return false;
    }
    bpy(py)
        .and_then(|b| b.path("ops.ed.undo")?.call0())
        .and_then(|result| result.contains("FINISHED"))
        .unwrap_or(false)
}
