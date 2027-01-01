//! file action=merge: assemble the open scene from collections of other
//! .blend files. Which collection comes in under which name is planned here
//! (pure, tested), then carried out by a small Python helper.

use super::util::py_helper;
use crate::error::{OpErr, OpResult, invalid};
use crate::lookup::glob;
use bmcp_proto::{FileAction, FileArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Value, json};
use std::ffi::CStr;

const PY: &CStr = crate::py_source!("merge.py");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    Rename,
    Replace,
    Skip,
}

impl Conflict {
    pub fn parse(s: Option<&str>) -> Result<Self, String> {
        match s.unwrap_or("rename").trim().to_ascii_lowercase().as_str() {
            "rename" => Ok(Self::Rename),
            "replace" => Ok(Self::Replace),
            "skip" => Ok(Self::Skip),
            other => Err(format!(
                "unknown on_conflict '{other}' (rename, replace, skip)"
            )),
        }
    }
}

/// What happens to one incoming collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Brought in under this name.
    Bring(String),
    /// Brought in under its own name after the existing one is removed.
    Replace,
    /// Brought in (linked) next to a local one of the same name: linked data
    /// keeps its library's names.
    LinkBeside,
    Skip(String),
}

/// One incoming collection: which source, its name, linked or appended.
#[derive(Debug, Clone)]
pub struct Incoming {
    pub source: usize,
    pub name: String,
    pub link: bool,
}

/// "Name.001", "Name.002", ... : the first that is not taken.
pub fn unique_name(name: &str, taken: &dyn Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    (1..)
        .map(|i| format!("{name}.{i:03}"))
        .find(|n| !taken(n))
        .expect("an unused name exists")
}

/// Decides every incoming collection against the local collections and the
/// ones planned before it. A clash between two sources follows the same
/// rule: with replace, the later source wins.
pub fn plan(existing: &[String], incoming: &[Incoming], rule: Conflict) -> Vec<Decision> {
    let mut out: Vec<Decision> = Vec::with_capacity(incoming.len());
    // Names in use: local collections, then what each kept decision brings.
    let mut used: Vec<String> = existing.to_vec();
    for (i, inc) in incoming.iter().enumerate() {
        let local_clash = existing.iter().any(|n| n == &inc.name);
        let earlier = (0..i).rev().find(|j| {
            matches!(&out[*j], Decision::Bring(n) if n == &inc.name)
                || (matches!(out[*j], Decision::Replace | Decision::LinkBeside)
                    && incoming[*j].name == inc.name)
        });
        if !local_clash && earlier.is_none() {
            used.push(inc.name.clone());
            out.push(Decision::Bring(inc.name.clone()));
            continue;
        }
        let decision = match rule {
            Conflict::Skip => Decision::Skip(match earlier {
                Some(j) => format!(
                    "'{}' already comes from source {}",
                    inc.name,
                    incoming[j].source + 1
                ),
                None => format!("the scene already has a collection '{}'", inc.name),
            }),
            Conflict::Replace => {
                if let Some(j) = earlier {
                    out[j] = Decision::Skip(format!(
                        "replaced by '{}' from source {}",
                        inc.name,
                        inc.source + 1
                    ));
                }
                Decision::Replace
            }
            Conflict::Rename if inc.link => Decision::LinkBeside,
            Conflict::Rename => {
                let name = unique_name(&inc.name, &|n| used.iter().any(|u| u == n));
                used.push(name.clone());
                Decision::Bring(name)
            }
        };
        out.push(decision);
    }
    out
}

fn bad(py: Python<'_>, e: OpErr) -> String {
    e.message(py)
}

/// Brings the collections in. Runs inside the call's undo step.
pub fn merge(py: Python<'_>, a: &FileArgs) -> OpResult {
    if a.sources.is_empty() {
        return Err(invalid(
            "merge needs sources: [{\"path\": \"a.blend\", \"collections\": [\"Set*\"], \"mode\": \"append\"}]",
        ));
    }
    let rule = Conflict::parse(a.on_conflict.as_deref()).map_err(invalid)?;
    if let Some(s) = &a.save_as
        && !s.to_ascii_lowercase().ends_with(".blend")
    {
        return Err(invalid("save_as must end in .blend"));
    }
    let mut incoming: Vec<Incoming> = Vec::new();
    for (i, s) in a.sources.iter().enumerate() {
        if !s.path.to_ascii_lowercase().ends_with(".blend") {
            return Err(invalid(format!("sources[{i}].path must be a .blend file")));
        }
        let link = match s
            .mode
            .as_deref()
            .unwrap_or("append")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "append" => false,
            "link" => true,
            other => {
                return Err(invalid(format!(
                    "sources[{i}].mode '{other}' is not append or link"
                )));
            }
        };
        let listed = py_helper(py, PY, "list_collections", &json!({"path": s.path}))
            .map_err(|e| invalid(format!("sources[{i}]: {}", bad(py, e))))?;
        let listed = listed.as_array().cloned().unwrap_or_default();
        let mut names: Vec<(String, bool)> = listed
            .iter()
            .filter_map(|c| Some((c["name"].as_str()?.to_string(), c["top"] == true)))
            .collect();
        // Blender lists them in no promised order; the report should not vary.
        names.sort();
        let chosen: Vec<String> = if s.collections.is_empty() {
            names
                .iter()
                .filter(|(_, top)| *top)
                .map(|(n, _)| n.clone())
                .collect()
        } else {
            for pat in &s.collections {
                if !names.iter().any(|(n, _)| glob(pat, n)) {
                    let all: Vec<&str> = names.iter().map(|(n, _)| n.as_str()).collect();
                    return Err(invalid(format!(
                        "sources[{i}]: no collection of {} matches '{pat}'. It has: {}",
                        s.path,
                        if all.is_empty() {
                            "none".into()
                        } else {
                            all.join(", ")
                        }
                    )));
                }
            }
            names
                .iter()
                .filter(|(n, _)| s.collections.iter().any(|p| glob(p, n)))
                .map(|(n, _)| n.clone())
                .collect()
        };
        if chosen.is_empty() {
            return Err(invalid(format!(
                "sources[{i}]: {} has no collections",
                s.path
            )));
        }
        incoming.extend(chosen.into_iter().map(|name| Incoming {
            source: i,
            name,
            link,
        }));
    }
    let existing: Vec<String> = py_helper(py, PY, "local_collections", &json!({}))?
        .as_array()
        .map(|v| {
            v.iter()
                .filter_map(|n| n.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if let Some(t) = &a.collection
        && rule == Conflict::Replace
        && incoming.iter().any(|i| &i.name == t)
    {
        return Err(invalid(format!(
            "'{t}' is both the target collection and a collection to replace"
        )));
    }
    let decisions = plan(&existing, &incoming, rule);
    let mut sources = Vec::new();
    let mut skipped = Vec::new();
    let mut replace = Vec::new();
    for (i, s) in a.sources.iter().enumerate() {
        let mut bring = Vec::new();
        for (inc, d) in incoming
            .iter()
            .zip(&decisions)
            .filter(|(inc, _)| inc.source == i)
        {
            match d {
                Decision::Bring(as_name) => bring.push(json!({
                    "name": inc.name,
                    "as": as_name,
                    "action": if as_name == &inc.name { "new" } else { "renamed" },
                })),
                Decision::LinkBeside => bring.push(json!({
                    "name": inc.name, "as": inc.name, "action": "linked_beside"})),
                Decision::Replace => {
                    if existing.contains(&inc.name) && !replace.contains(&inc.name) {
                        replace.push(inc.name.clone());
                    }
                    bring.push(json!({"name": inc.name, "as": inc.name, "action": "replaced"}));
                }
                Decision::Skip(why) => skipped.push(json!({
                    "source": s.path, "name": inc.name, "reason": why})),
            }
        }
        sources.push(json!({
            "path": s.path,
            "mode": if incoming.iter().any(|x| x.source == i && x.link) { "link" } else { "append" },
            "bring": bring,
        }));
    }
    let done = py_helper(
        py,
        PY,
        "execute",
        &json!({"sources": sources, "replace": replace, "collection": a.collection}),
    )?;
    let brought = done["brought"].as_array().cloned().unwrap_or_default();
    let failed: Vec<&Value> = brought
        .iter()
        .filter(|b| b.get("error").is_some())
        .collect();
    if !failed.is_empty() {
        return Err(invalid(format!(
            "could not load: {}",
            failed
                .iter()
                .map(|b| format!(
                    "{} from {}",
                    b["name"].as_str().unwrap_or(""),
                    b["source"].as_str().unwrap_or("")
                ))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let target = done["target"].as_str().unwrap_or("").to_string();
    let mut lines = Vec::new();
    for b in &brought {
        let (name, as_name) = (
            b["name"].as_str().unwrap_or(""),
            b["as"].as_str().unwrap_or(""),
        );
        lines.push(format!(
            "  {} {name}{} ({} object(s)) from {}{}",
            if b["mode"] == "link" {
                "linked"
            } else {
                "appended"
            },
            if name != as_name {
                format!(" as {as_name}")
            } else {
                String::new()
            },
            b["objects"],
            b["source"].as_str().unwrap_or(""),
            match b["action"].as_str() {
                Some("replaced") => format!(
                    ", replacing the scene's own ({} object(s) removed)",
                    b.get("replaced_objects").cloned().unwrap_or(json!(0))
                ),
                Some("linked_beside") => ", next to a local collection of the same name".into(),
                _ => String::new(),
            }
        ));
    }
    for s in &skipped {
        lines.push(format!(
            "  skipped {} from {}: {}",
            s["name"].as_str().unwrap_or(""),
            s["source"].as_str().unwrap_or(""),
            s["reason"].as_str().unwrap_or("")
        ));
    }
    let text = format!(
        "Merged {} collection(s) from {} file(s) into '{target}' (on_conflict={}){}:\n{}",
        brought.len(),
        a.sources.len(),
        format!("{rule:?}").to_lowercase(),
        if skipped.is_empty() {
            String::new()
        } else {
            format!(", {} skipped", skipped.len())
        },
        lines.join("\n")
    );
    Ok(Reply {
        text,
        data: Some(json!({
            "target_collection": target,
            "on_conflict": format!("{rule:?}").to_lowercase(),
            "brought": brought,
            "skipped": skipped,
        })),
        blobs: Vec::new(),
    })
}

/// After the merge's undo step: save_as atomically, and with cold_reopen
/// prove the file opens in a fresh Blender.
pub fn save(py: Python<'_>, a: &FileArgs, mut reply: Reply) -> OpResult {
    let Some(path) = &a.save_as else {
        return Ok(reply);
    };
    let fail = |what: &str, e: OpErr| {
        let mut failure = e.into_failure(py);
        failure.message = format!(
            "the merge is done (one undo step) but {what}: {}",
            failure.message
        );
        OpErr::Fail(failure)
    };
    let saved = super::io::file(
        py,
        &FileArgs {
            action: FileAction::SaveAs,
            path: Some(path.clone()),
            atomic: true,
            compress: a.compress,
            no_thumbnail: a.no_thumbnail,
            ..Default::default()
        },
    )
    .map_err(|e| fail(&format!("saving it to {path} did not finish"), e))?;
    reply.text.push('\n');
    reply.text.push_str(&saved.text);
    let mut data = reply.data.take().unwrap_or_else(|| json!({}));
    data["saved"] = saved.data.unwrap_or(Value::Null);
    if a.cold_reopen {
        let checked = super::io::file(
            py,
            &FileArgs {
                action: FileAction::Validate,
                path: Some(path.clone()),
                cold_reopen: true,
                ..Default::default()
            },
        )
        .map_err(|e| {
            fail(
                &format!("the check of {path}, where it is saved, failed"),
                e,
            )
        })?;
        reply.text.push('\n');
        reply.text.push_str(&checked.text);
        data["validated"] = checked.data.unwrap_or(Value::Null);
    }
    reply.data = Some(data);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inc(source: usize, name: &str, link: bool) -> Incoming {
        Incoming {
            source,
            name: name.into(),
            link,
        }
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn conflict_rules_parse() {
        assert_eq!(Conflict::parse(None), Ok(Conflict::Rename));
        assert_eq!(Conflict::parse(Some(" Replace ")), Ok(Conflict::Replace));
        assert_eq!(Conflict::parse(Some("skip")), Ok(Conflict::Skip));
        assert!(Conflict::parse(Some("merge")).is_err());
    }

    #[test]
    fn unique_names_follow_blenders_numbering() {
        let taken = names(&["Set", "Set.001"]);
        let f = |n: &str| taken.iter().any(|t| t == n);
        assert_eq!(unique_name("Set", &f), "Set.002");
        assert_eq!(unique_name("Other", &f), "Other");
    }

    #[test]
    fn rename_keeps_everything_under_free_names() {
        let existing = names(&["Furniture", "Lights"]);
        let incoming = [
            inc(0, "Furniture", false),
            inc(0, "Plants", false),
            inc(1, "Plants", false),
            inc(1, "Lights", true),
        ];
        let d = plan(&existing, &incoming, Conflict::Rename);
        assert_eq!(
            d,
            vec![
                Decision::Bring("Furniture.001".into()),
                Decision::Bring("Plants".into()),
                Decision::Bring("Plants.001".into()),
                Decision::LinkBeside,
            ]
        );
    }

    #[test]
    fn skip_keeps_what_is_there_first() {
        let existing = names(&["Furniture"]);
        let incoming = [
            inc(0, "Furniture", false),
            inc(0, "Plants", false),
            inc(1, "Plants", false),
        ];
        let d = plan(&existing, &incoming, Conflict::Skip);
        assert!(matches!(&d[0], Decision::Skip(why) if why.contains("already has")));
        assert_eq!(d[1], Decision::Bring("Plants".into()));
        assert!(matches!(&d[2], Decision::Skip(why) if why.contains("source 1")));
    }

    #[test]
    fn replace_lets_the_last_one_win() {
        let existing = names(&["Furniture"]);
        let incoming = [
            inc(0, "Furniture", false),
            inc(0, "Plants", false),
            inc(1, "Plants", true),
            inc(1, "Doors", false),
        ];
        let d = plan(&existing, &incoming, Conflict::Replace);
        assert_eq!(d[0], Decision::Replace);
        assert!(
            matches!(&d[1], Decision::Skip(why) if why.contains("replaced by 'Plants' from source 2"))
        );
        assert_eq!(d[2], Decision::Replace);
        assert_eq!(d[3], Decision::Bring("Doors".into()));
    }
}
