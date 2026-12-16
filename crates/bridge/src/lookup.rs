//! Name resolution with errors that tell the model what does exist.

use crate::error::{OpErr, invalid};
use crate::px::{Obj, Px, bpy};
use pyo3::prelude::*;

pub const KINDS: &[(&str, &str)] = &[
    ("object", "objects"),
    ("mesh", "meshes"),
    ("material", "materials"),
    ("world", "worlds"),
    ("collection", "collections"),
    ("image", "images"),
    ("node_group", "node_groups"),
    ("group", "node_groups"),
    ("action", "actions"),
    ("armature", "armatures"),
    ("camera", "cameras"),
    ("light", "lights"),
    ("curve", "curves"),
    ("scene", "scenes"),
    ("text", "texts"),
    ("texture", "textures"),
];

/// Case-insensitive glob with * and ?.
pub fn glob(pattern: &str, text: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let text = text.to_lowercase();
    let mut pattern = pattern.chars();
    let mut text = text.chars();
    let mut retry = None;
    while let Some(c) = text.clone().next() {
        match pattern.clone().next() {
            Some('*') => {
                pattern.next();
                retry = Some((pattern.clone(), text.clone()));
            }
            Some(p) if p == '?' || p == c => {
                pattern.next();
                text.next();
            }
            _ => {
                let Some((after_star, consumed)) = &mut retry else {
                    return false;
                };
                consumed.next();
                pattern = after_star.clone();
                text = consumed.clone();
            }
        }
    }
    pattern.all(|c| c == '*')
}

/// Gets collection[name], or fails listing the closest names.
pub fn by_name<'py>(coll: &Obj<'py>, what: &str, name: &str) -> Result<Obj<'py>, OpErr> {
    let found = coll.call_method1("get", (name,))?;
    if !found.is_none() {
        return Ok(found);
    }
    let needle = name.to_lowercase();
    let mut names: Vec<String> = Vec::new();
    for item in coll.each()? {
        names.push(item.string("name")?);
    }
    let mut close: Vec<&String> = names
        .iter()
        .filter(|n| {
            let l = n.to_lowercase();
            l.contains(&needle) || needle.contains(&l)
        })
        .collect();
    if close.is_empty() {
        close = names.iter().collect();
    }
    let total = close.len();
    let shown: Vec<String> = close.into_iter().take(15).cloned().collect();
    let hint = if shown.is_empty() {
        format!("there are no {what}s")
    } else if total > shown.len() {
        format!("available: {} ... ({total} total)", shown.join(", "))
    } else {
        format!("available: {}", shown.join(", "))
    };
    Err(invalid(format!("no {what} named '{name}'; {hint}")))
}

pub fn object<'py>(py: Python<'py>, name: &str) -> Result<Obj<'py>, OpErr> {
    by_name(&bpy(py)?.path("data.objects")?, "object", name)
}

/// Resolves names and globs to scene objects, in order, without duplicates.
pub fn objects<'py>(py: Python<'py>, patterns: &[String]) -> Result<Vec<Obj<'py>>, OpErr> {
    if patterns.is_empty() {
        return Err(invalid(
            "objects is empty: give object names or globs such as \"Wall*\"",
        ));
    }
    let bpy = bpy(py)?;
    let data = bpy.path("data.objects")?;
    let mut out: Vec<Obj<'py>> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for pattern in patterns {
        let exact = data.call_method1("get", (pattern.as_str(),))?;
        if !exact.is_none() {
            if seen.insert(pattern.clone()) {
                out.push(exact);
            }
            continue;
        }
        if !pattern.contains(['*', '?']) {
            return Err(by_name(&data, "object", pattern).err().unwrap());
        }
        let mut any = false;
        for o in bpy.path("context.scene.objects")?.each()? {
            let name = o.string("name")?;
            if glob(pattern, &name) {
                any = true;
                if seen.insert(name) {
                    out.push(o);
                }
            }
        }
        if !any {
            return Err(invalid(format!(
                "no object in the scene matches '{pattern}'"
            )));
        }
    }
    Ok(out)
}

/// Like objects, but every match must be a mesh.
pub fn meshes<'py>(py: Python<'py>, patterns: &[String]) -> Result<Vec<Obj<'py>>, OpErr> {
    let found = objects(py, patterns)?;
    for o in &found {
        let kind = o.string("type")?;
        if kind != "MESH" {
            return Err(invalid(format!(
                "'{}' is a {kind}, not a mesh (object action=convert turns it into one)",
                o.string("name")?
            )));
        }
    }
    Ok(found)
}

/// Resolves "kind:Name", "scene", or a path under bpy.data.
pub fn target<'py>(py: Python<'py>, target: &str) -> Result<Obj<'py>, OpErr> {
    let bpy = bpy(py)?;
    let target = target.trim();
    if target == "scene" {
        return Ok(bpy.path("context.scene")?);
    }
    if let Some((kind, name)) = target.split_once(':')
        && let Some((_, coll)) = KINDS.iter().find(|(k, _)| *k == kind.trim())
    {
        return by_name(&bpy.path("data")?.g(coll)?, kind.trim(), name.trim());
    }
    let path = target.strip_prefix("bpy.data.").unwrap_or(target);
    bpy.g("data")?.call_method1("path_resolve", (path,)).map_err(|e| {
        let is_object = bpy
            .path("data.objects")
            .and_then(|o| o.call_method1("get", (target,)))
            .is_ok_and(|o| !o.is_none());
        if is_object {
            return invalid(format!(
                "'{target}' is an object: write it as \"object:{target}\""
            ));
        }
        invalid(format!(
            "cannot resolve '{target}' ({}). Use kind:Name (object, mesh, material, ...) or a path under bpy.data.",
            crate::error::describe(py, &e)
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::glob;

    #[test]
    fn globs_handle_unicode_and_repeated_wildcards() {
        assert!(glob("WÄLL**.00?", "wäll.001"));
        assert!(glob("*ab*ac", "ababac"));
        assert!(glob("**", ""));
        assert!(!glob("?", "éé"));
        assert!(!glob(&format!("{}b", "*a".repeat(64)), &"a".repeat(128)));
    }
}
