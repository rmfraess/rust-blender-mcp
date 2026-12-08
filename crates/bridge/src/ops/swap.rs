//! object action=swap_prototype: what collection-instance empties and
//! Geometry Nodes instancers instance.

use super::util::py_helper;
use crate::error::OpResult;
use crate::px::{Obj, Px};
use bmcp_proto::{ObjectArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};
use std::ffi::CStr;

const PY: &CStr = crate::py_source!("swap.py");

fn counts(v: &Value) -> String {
    let Some(m) = v.as_object().filter(|m| !m.is_empty()) else {
        return "none".into();
    };
    m.iter()
        .map(|(k, n)| format!("{k} x{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn run(py: Python<'_>, a: &ObjectArgs, objs: &[Obj<'_>]) -> OpResult {
    let names: Vec<String> = objs
        .iter()
        .map(|o| o.string("name"))
        .collect::<PyResult<_>>()?;
    let done = py_helper(
        py,
        PY,
        "run",
        &json!({
            "objects": names,
            "prototype": a.prototype,
            "from_prototype": a.from_prototype,
            "socket": a.socket,
            "dry_run": a.dry_run,
        }),
    )?;
    let changes = done["changes"].as_array().cloned().unwrap_or_default();
    let skipped = done["skipped"].as_array().cloned().unwrap_or_default();
    let mut text = format!(
        "{} {} instancer(s) to '{}' among {} object(s). Instanced before: {}. After: {}.",
        if a.dry_run { "Would swap" } else { "Swapped" },
        changes.len(),
        a.prototype.as_deref().unwrap_or(""),
        names.len(),
        counts(&done["before"]),
        counts(&done["after"]),
    );
    for c in changes.iter().take(50) {
        text.push_str(&format!(
            "\n  {}{}: {} -> {}",
            c["object"].as_str().unwrap_or(""),
            c["input"]
                .as_str()
                .map(|i| format!(" ({i})"))
                .unwrap_or_default(),
            c["from"].as_str().unwrap_or("nothing"),
            c["to"].as_str().unwrap_or("")
        ));
    }
    if changes.len() > 50 {
        text.push_str(&format!("\n  ... and {} more", changes.len() - 50));
    }
    for s in &skipped {
        text.push_str(&format!(
            "\n  skipped {}: {}",
            s["object"].as_str().unwrap_or(""),
            s["reason"].as_str().unwrap_or("")
        ));
    }
    if a.dry_run {
        text.push_str("\nNothing was changed (dry_run).");
    }
    let mut data: Map<String, Value> = done.as_object().cloned().unwrap_or_default();
    data.insert("swapped".into(), json!(changes.len()));
    Ok(Reply {
        text,
        data: Some(Value::Object(data)),
        blobs: Vec::new(),
    })
}
