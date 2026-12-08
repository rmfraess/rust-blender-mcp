//! render action=buffer: the layers and passes of the last foreground
//! render with their statistics, optionally written out per pass.

use super::util::py_helper;
use crate::error::{OpResult, invalid};
use bmcp_proto::{RenderArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Value, json};
use std::ffi::CStr;

const PY: &CStr = crate::py_source!("buffer.py");

fn short(v: &Value) -> String {
    match v.as_f64() {
        Some(f) => crate::px::num(f),
        None => "-".into(),
    }
}

pub fn run(py: Python<'_>, a: &RenderArgs) -> OpResult {
    if let Some(out) = &a.output {
        let lower = out.to_ascii_lowercase();
        if lower.ends_with(".exr") || lower.ends_with(".png") {
            return Err(invalid(
                "for buffer, output is a directory: every pass is written there as <layer>_<pass>.exr or .png",
            ));
        }
    }
    let done = py_helper(
        py,
        PY,
        "run",
        &json!({"output": a.output, "passes": a.passes, "file_format": a.file_format}),
    )?;
    let passes = done["passes"].as_array().cloned().unwrap_or_default();
    let mut lines = Vec::new();
    for p in &passes {
        let chans: Vec<String> = p["stats"]
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(c, s)| {
                        format!(
                            "{c} {}..{} mean {}",
                            short(&s["min"]),
                            short(&s["max"]),
                            short(&s["mean"])
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut line = format!(
            "  {} {}x{}: {}",
            p["name"].as_str().unwrap_or(""),
            p["size"][0],
            p["size"][1],
            chans.join("; ")
        );
        if let Some(bg) = p.get("background_pixels").and_then(Value::as_u64)
            && bg > 0
        {
            line.push_str(&format!(" ({bg} background pixel(s) left out)"));
        }
        if let Some(f) = p["file"].as_str() {
            line.push_str(&format!(" -> {f} ({} bytes)", p["bytes"]));
        }
        lines.push(line);
    }
    let written = done["written"].as_u64().unwrap_or(0);
    let mut text = format!(
        "Render result: {} pass(es){}:\n{}",
        passes.len(),
        if written > 0 {
            format!(
                ", {written} written as {} to {}",
                done["format"].as_str().unwrap_or(""),
                done["output"].as_str().unwrap_or("")
            )
        } else {
            String::new()
        },
        lines.join("\n")
    );
    if a.output.is_none() && !a.passes.is_empty() {
        text.push_str("\nNothing was written: pass output (a directory) to write the passes.");
    }
    Ok(Reply {
        text,
        data: Some(done),
        blobs: Vec::new(),
    })
}
