//! In-process bridge between Blender and the rust-blender-mcp server.
//!
//! Loaded by Blender as a native Python module. All tool logic lives here and
//! talks to bpy through PyO3 on Blender's main thread.

mod ctx;
mod error;
mod guard;
mod lookup;
mod ops;
mod prof;
mod px;
mod rna;
mod runtime;
mod snapshot;
mod transport;

use bmcp_proto::InstanceFile;
use px::{Px, bpy};
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use runtime::{RUNTIME, Runtime, lock};
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

const ACTIVE_MARK: &str = "_bmcp_bridge_pipe";

fn io_err(e: impl std::fmt::Display) -> PyErr {
    PyRuntimeError::new_err(e.to_string())
}

fn start_inner(py: Python<'_>, headless: bool) -> PyResult<String> {
    if let Some(rt) = lock(&RUNTIME).as_ref() {
        return Ok(rt.shared.pipe.clone());
    }
    // The module can be loaded twice in one Blender (installed extension plus
    // a launch that injects it): the first copy to start wins.
    let sys = py.import("sys")?;
    if let Ok(pipe) = sys.getattr(ACTIVE_MARK).and_then(|p| p.extract::<String>()) {
        return Ok(pipe);
    }
    let bpy = bpy(py)?;
    let version = bpy.path("app.version_string")?.extract::<String>()?;
    let tid: u64 = py
        .import("threading")?
        .getattr("get_ident")?
        .call0()?
        .extract()?;
    runtime::set_main_thread(tid);

    let dir = bmcp_proto::instances_dir();
    std::fs::create_dir_all(&dir).map_err(io_err)?;
    let started = transport::start(version.clone(), headless).map_err(io_err)?;
    let info_path = dir.join(format!("{}.json", std::process::id()));
    let info = InstanceFile {
        pid: std::process::id(),
        pipe: started.shared.pipe.clone(),
        token: started.shared.token.clone(),
        blender_version: version,
        bridge_version: env!("CARGO_PKG_VERSION").into(),
        headless,
        started_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        capabilities: bmcp_proto::BRIDGE_CAPABILITIES
            .iter()
            .map(|c| c.to_string())
            .collect(),
        tcp: started.shared.tcp.map(|a| a.to_string()),
    };
    write_private(
        &info_path,
        &serde_json::to_vec_pretty(&info).map_err(io_err)?,
    )
    .map_err(io_err)?;

    let mut timer = None;
    if !headless {
        let f = wrap_pyfunction!(tick, py)?.into_any();
        let kw = kwargs!(py, "first_interval" => 0.05, "persistent" => true);
        bpy.path("app.timers.register")?.call((&f,), Some(&kw))?;
        timer = Some(f.unbind());
    }
    py.import("atexit")?
        .getattr("register")?
        .call1((wrap_pyfunction!(stop, py)?,))?;

    let pipe = started.shared.pipe.clone();
    sys.setattr(ACTIVE_MARK, &pipe)?;
    runtime::reset_ui_state();
    *lock(&RUNTIME) = Some(Runtime {
        shared: started.shared,
        rx: started.rx,
        timer,
        info_path,
    });
    Ok(pipe)
}

/// Starts the bridge. Interactive sessions are served from a timer; pass
/// headless=True when the caller will run serve_forever().
#[pyfunction]
#[pyo3(signature = (headless=false))]
fn start(py: Python<'_>, headless: bool) -> PyResult<String> {
    start_inner(py, headless)
}

/// Stops the bridge and removes its instance file. Safe to call twice.
#[pyfunction]
fn stop(py: Python<'_>) -> PyResult<()> {
    let Some(rt) = lock(&RUNTIME).take() else {
        return Ok(());
    };
    rt.shared.shutdown.store(true, Ordering::SeqCst);
    runtime::reset_ui_state();
    let _ = py.import("sys")?.delattr(ACTIVE_MARK);
    transport::poke(&rt.shared);
    let _ = std::fs::remove_file(&rt.info_path);
    if let Some(timer) = rt.timer {
        let timers = bpy(py)?.path("app.timers")?;
        let f = timer.bind(py);
        if timers.call_method1("is_registered", (f,))?.is_truthy()? {
            timers.call_method1("unregister", (f,))?;
        }
    }
    if !rt.shared.headless {
        ctx::redraw_ui_sidebar(py);
    }
    Ok(())
}

/// Timer callback: runs queued requests on the main thread.
#[pyfunction]
fn tick(py: Python<'_>) -> Option<f64> {
    runtime::tick(py)
}

/// Background mode entry point: starts the bridge and serves until shutdown.
#[pyfunction]
#[pyo3(signature = (exit_when_orphaned=true))]
fn serve_forever(py: Python<'_>, exit_when_orphaned: bool) -> PyResult<()> {
    start_inner(py, true)?;
    let res = runtime::serve_forever(py, exit_when_orphaned);
    stop(py)?;
    res
}

/// Background render worker: renders what a render-arguments JSON asks in
/// the file this Blender opened, printing progress and per-cell events as
/// `BMCP_EVENT {json}` lines on stdout. Used by render action=start.
#[pyfunction]
#[pyo3(signature = (args, preview_dir=None))]
fn render_job(py: Python<'_>, args: &str, preview_dir: Option<String>) -> PyResult<()> {
    ops::render::worker(py, args, preview_dir)
}

/// One-line description of the bridge state.
#[pyfunction]
fn status() -> String {
    match lock(&RUNTIME).as_ref() {
        Some(rt) => format!(
            "running on {}{} ({} connection(s))",
            rt.shared.pipe,
            rt.shared
                .tcp
                .map(|a| format!(" and tcp {a}"))
                .unwrap_or_default(),
            rt.shared.connections.load(Ordering::SeqCst)
        ),
        None => "stopped".into(),
    }
}

/// Open MCP connections, or None when the bridge is stopped.
#[pyfunction]
fn connection_count() -> Option<usize> {
    lock(&RUNTIME)
        .as_ref()
        .map(|rt| rt.shared.connections.load(Ordering::SeqCst))
}

/// Recent MCP calls, newest first: (started_unix, tool_name, status, duration_ms, error_preview).
#[pyfunction]
fn history() -> Vec<(u64, &'static str, &'static str, u64, String)> {
    runtime::history()
}

/// Clears the recent MCP call history and refreshes the MCP sidebar.
#[pyfunction]
fn clear_history(py: Python<'_>) {
    runtime::clear_history();
    ctx::redraw_ui_sidebar(py);
}

#[pymodule]
fn bmcp_bridge(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(start, m)?)?;
    m.add_function(wrap_pyfunction!(stop, m)?)?;
    m.add_function(wrap_pyfunction!(tick, m)?)?;
    m.add_function(wrap_pyfunction!(serve_forever, m)?)?;
    m.add_function(wrap_pyfunction!(status, m)?)?;
    m.add_function(wrap_pyfunction!(connection_count, m)?)?;
    m.add_function(wrap_pyfunction!(history, m)?)?;
    m.add_function(wrap_pyfunction!(clear_history, m)?)?;
    m.add_function(wrap_pyfunction!(render_job, m)?)?;
    m.add_function(wrap_pyfunction!(saved_keys, m)?)?;
    m.add_function(wrap_pyfunction!(save_key, m)?)?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}

/// Whether a Sketchfab and a Poly Pizza key are saved. The keys themselves
/// never go back to Python.
#[pyfunction]
fn saved_keys() -> (bool, bool) {
    let keys = bmcp_proto::keys::load(&bmcp_proto::keys::file());
    (keys.sketchfab.is_some(), keys.polypizza.is_some())
}

/// Saves the key of one library; an empty key removes it.
#[pyfunction]
fn save_key(library: &str, key: &str) -> PyResult<()> {
    let path = bmcp_proto::keys::file();
    let mut keys = bmcp_proto::keys::load(&path);
    let value = Some(key.trim().to_string()).filter(|k| !k.is_empty());
    match library {
        "sketchfab" => keys.sketchfab = value,
        "polypizza" => keys.polypizza = value,
        _ => {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "unknown library '{library}'"
            )));
        }
    }
    Ok(bmcp_proto::keys::save(&path, &keys)?)
}

/// Writes the instance file, which holds the token, readable by this user only.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)
}
