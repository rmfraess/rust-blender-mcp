//! Runs a script as one transaction: output captured, the value of a trailing
//! expression returned, an undo step on success, a rollback on failure, and a
//! diff of what changed.

use crate::error::{OpErr, OpResult, denied, describe, invalid};
use crate::px::{Obj, Px, bpy};
use crate::transport::Job;
use crate::{ctx, guard, runtime, snapshot};
use bmcp_proto::{ExecArgs, ExecPolicy, FailKind, Failure, Reply};
use pyo3::exceptions::PyKeyboardInterrupt;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static COUNTER: AtomicU64 = AtomicU64::new(1);
const DEFAULT_TIMEOUT_S: f64 = 300.0;
const DEFAULT_MAX_OUTPUT: usize = 8000;

/// Keeps the head and the tail of long output.
pub fn clip(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max * 2 / 3).collect();
    let tail: String = s.chars().skip(count - max / 3).collect();
    format!(
        "{head}\n... [{} characters omitted] ...\n{tail}",
        count - max
    )
}

fn namespace<'py>(py: Python<'py>, policy: ExecPolicy) -> PyResult<Bound<'py, PyDict>> {
    let ns = PyDict::new(py);
    let bpy = bpy(py)?;
    let mathutils = py.import("mathutils")?;
    ns.set_item("__name__", "__main__")?;
    if policy == ExecPolicy::Guarded {
        ns.set_item("__builtins__", guard::builtins(py)?)?;
    } else {
        ns.set_item("__builtins__", py.import("builtins")?)?;
    }
    ns.set_item("C", bpy.g("context")?)?;
    ns.set_item("D", bpy.g("data")?)?;
    ns.set_item("bpy", bpy)?;
    ns.set_item("bmesh", py.import("bmesh")?)?;
    ns.set_item("math", py.import("math")?)?;
    for name in ["Vector", "Matrix", "Euler", "Quaternion", "Color"] {
        ns.set_item(name, mathutils.getattr(name)?)?;
    }
    ns.set_item("mathutils", mathutils)?;
    Ok(ns)
}

fn traceback(py: Python<'_>, e: &PyErr) -> String {
    let fmt = || -> PyResult<String> {
        let parts = py
            .import("traceback")?
            .getattr("format_exception")?
            .call1((e.value(py),))?;
        let lines: Vec<String> = parts.extract()?;
        Ok(lines.concat())
    };
    fmt().unwrap_or_else(|_| describe(py, e))
}

struct Capture<'py> {
    sys: Obj<'py>,
    old_out: Obj<'py>,
    old_err: Obj<'py>,
    buf: Obj<'py>,
}

impl<'py> Capture<'py> {
    fn start(py: Python<'py>) -> PyResult<Self> {
        let sys = py.import("sys")?.into_any();
        let buf = py.import("io")?.getattr("StringIO")?.call0()?;
        let old_out = sys.g("stdout")?;
        let old_err = sys.g("stderr")?;
        sys.setattr("stdout", &buf)?;
        sys.setattr("stderr", &buf)?;
        Ok(Self {
            sys,
            old_out,
            old_err,
            buf,
        })
    }

    fn finish(self) -> String {
        self.buf
            .call_method0("getvalue")
            .and_then(|v| v.extract())
            .unwrap_or_default()
    }
}

impl Drop for Capture<'_> {
    fn drop(&mut self) {
        let _ = self.sys.setattr("stdout", &self.old_out);
        let _ = self.sys.setattr("stderr", &self.old_err);
    }
}

/// What run refuses before executing anything: the policy, the timeout, a
/// syntax error, and under the guarded policy a forbidden construct. Lets a
/// batch reject a script without running it.
pub fn precheck(py: Python<'_>, job: &Job, a: &ExecArgs) -> Result<(), OpErr> {
    if job.conn.policy == ExecPolicy::Off {
        return Err(denied(
            "Python execution is disabled (server started with --exec off).",
        ));
    }
    if Duration::try_from_secs_f64(a.timeout_s.unwrap_or(DEFAULT_TIMEOUT_S)).is_err() {
        return Err(invalid(
            "timeout_s must be a non-negative number of seconds within the supported duration",
        ));
    }
    let tree = match py
        .import("ast")?
        .call_method1("parse", (&a.code, "<mcp:check>"))
    {
        Ok(t) => t,
        Err(e) => {
            let only = py
                .import("traceback")?
                .getattr("format_exception_only")?
                .call1((e.value(py),))?;
            let text = only.extract::<Vec<String>>()?.concat();
            return Err(invalid(text.trim_end().to_string()));
        }
    };
    if job.conn.policy == ExecPolicy::Guarded
        && let Err(msg) = guard::check(py, &tree)?
    {
        return Err(denied(msg));
    }
    Ok(())
}

pub fn run(py: Python<'_>, job: &Job, a: &ExecArgs) -> OpResult {
    let policy = job.conn.policy;
    if policy == ExecPolicy::Off {
        return Err(denied(
            "Python execution is disabled (server started with --exec off).",
        ));
    }
    let max_output = a.max_output.unwrap_or(DEFAULT_MAX_OUTPUT).max(200);
    let timeout = a.timeout_s.unwrap_or(DEFAULT_TIMEOUT_S);
    let limit = Duration::try_from_secs_f64(timeout).map_err(|_| {
        invalid("timeout_s must be a non-negative number of seconds within the supported duration")
    })?;
    let filename = format!("<mcp:{}>", COUNTER.fetch_add(1, Ordering::Relaxed));
    let ast = py.import("ast")?;
    let builtins = py.import("builtins")?;
    let compile = builtins.getattr("compile")?;

    let tree = match ast.call_method1("parse", (&a.code, &filename)) {
        Ok(t) => t,
        Err(e) => {
            let only = py
                .import("traceback")?
                .getattr("format_exception_only")?
                .call1((e.value(py),))?;
            let text = only.extract::<Vec<String>>()?.concat();
            return Err(Failure::new(FailKind::Python, clip(&text, max_output)).into());
        }
    };
    if policy == ExecPolicy::Guarded
        && let Err(msg) = guard::check(py, &tree)?
    {
        return Err(denied(msg));
    }

    // A trailing expression is evaluated separately so its value can be returned.
    let body = tree.g("body")?;
    let n = body.len()?;
    let mut tail = None;
    if n > 0 {
        let last = body.get_item(n - 1)?;
        if last.type_name() == "Expr" {
            body.call_method0("pop")?;
            let expr = ast.getattr("Expression")?.call1((last.g("value")?,))?;
            tail = Some(compile.call1((expr, &filename, "eval"))?);
        }
    }
    let main = compile.call1((&tree, &filename, "exec"))?;

    crate::prof::mark("parse");
    let before = if a.read_only {
        None
    } else {
        Some(snapshot::take(py)?)
    };
    crate::prof::mark("snapshot");
    let ns = namespace(py, policy)?;
    crate::prof::mark("namespace");
    let ov = ctx::enter(py)?;
    if !a.read_only {
        ctx::ensure_baseline(py)?;
    }
    let capture = Capture::start(py)?;
    // Lets tracebacks show the offending source line.
    let linecache = py.import("linecache")?.getattr("cache")?;
    let lines = a.code.split_inclusive('\n').collect::<Vec<_>>();
    linecache.set_item(&filename, (a.code.len(), py.None(), lines, &filename))?;
    let watchdog = (!limit.is_zero()).then(|| runtime::watchdog(job, limit));

    let outcome = (|| -> PyResult<Option<String>> {
        builtins.getattr("exec")?.call1((&main, &ns))?;
        if let Some(code) = &tail {
            let value = builtins.getattr("eval")?.call1((code, &ns))?;
            if !value.is_none() {
                return Ok(Some(value.repr()?.to_string()));
            }
        }
        Ok(None)
    })();
    drop(watchdog);
    runtime::clear_interrupt(py);
    crate::prof::mark("run");
    // Inside an atomic batch the batch commits, and shields that.
    let shield = (!a.read_only).then(|| runtime::shield(py));
    let outcome = match outcome {
        Ok(_) if shield.as_ref().is_some_and(|s| s.cancelled) => {
            Err(PyKeyboardInterrupt::new_err("cancelled"))
        }
        outcome => outcome,
    };

    let label = a.label.as_deref().unwrap_or("script");
    let mut rolled_back = false;
    if !a.read_only {
        match &outcome {
            Ok(_) => {
                runtime::scene_changed();
                let _ = bpy(py).and_then(|b| b.path("context.view_layer")?.call_method0("update"));
                crate::prof::mark("update");
                ctx::undo_push(py, &format!("MCP: {label}"));
                crate::prof::mark("undo_push");
            }
            Err(_) => {
                rolled_back = ctx::rollback(py);
                if !rolled_back {
                    runtime::scene_changed();
                }
            }
        }
    }
    ov.exit();
    let stdout = capture.finish();
    match outcome {
        Ok(value) => {
            let _ = linecache.del_item(&filename);
            let mut text = String::new();
            if !stdout.trim().is_empty() {
                text.push_str(stdout.trim_end());
                text.push('\n');
            }
            if let Some(v) = value {
                text.push_str(&format!("=> {v}\n"));
            }
            let mut text = clip(&text, max_output);
            if let Some(before) = before {
                let after = snapshot::take(py)?;
                crate::prof::mark("snapshot2");
                match snapshot::diff(&before, &after) {
                    Some(d) => text.push_str(&format!("changes:\n{d}\n")),
                    // The snapshot cannot see every change, so the file is
                    // marked changed anyway; queries belong in read_only.
                    None => text.push_str(
                        "changes: none detected (file marked as changed; use read_only=true for queries)\n",
                    ),
                }
            }
            if text.is_empty() {
                text.push_str("ok (no output)\n");
            }
            Ok(Reply::text(text))
        }
        Err(e) => {
            let interrupted = e.is_instance_of::<PyKeyboardInterrupt>(py);
            let mut text = if interrupted {
                format!("Script interrupted (cancelled or exceeded the {timeout} s timeout).\n")
            } else {
                traceback(py, &e)
            };
            let _ = linecache.del_item(&filename);
            if !stdout.trim().is_empty() {
                text.push_str(&format!(
                    "output before the error:\n{}\n",
                    stdout.trim_end()
                ));
            }
            if !a.read_only {
                text.push_str(if rolled_back {
                    "The scene was rolled back to its state before this call.\n"
                } else {
                    "Rollback was not possible: partial changes may remain.\n"
                });
            }
            let kind = if interrupted {
                FailKind::Cancelled
            } else {
                FailKind::Python
            };
            Err(OpErr::Fail(Failure::new(kind, clip(&text, max_output))))
        }
    }
}
