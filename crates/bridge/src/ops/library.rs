//! Blender's own asset library, for the assets tool: marking datablocks as
//! assets, the catalogs of a library (its blender_assets.cats.txt), and the
//! assets of other .blend files, listed without opening them or imported
//! one at a time. User preferences are only read, to find the library that
//! holds a file.

use super::util::py_helper;
use crate::error::{OpErr, OpResult, invalid};
use crate::px::{Px, bpy};
use bmcp_proto::{LibraryAction, LibraryArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};
use std::ffi::CStr;
use std::path::{Path, PathBuf};

const PY: &CStr = crate::py_source!("library.py");

pub const CATS_FILE: &str = "blender_assets.cats.txt";

const CATS_HEADER: &str = "# This is an Asset Catalog Definition file for Blender.\n#\n# Empty lines and lines starting with `#` will be ignored.\n# The first non-ignored line should be the version indicator.\n# Other lines are of the format \"UUID:catalog/path/for/assets:simple catalog name\"\n\nVERSION 1\n\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalog {
    pub uuid: String,
    pub path: String,
    pub simple: String,
}

impl Catalog {
    fn json(&self) -> Value {
        json!({"uuid": self.uuid, "path": self.path, "simple_name": self.simple})
    }
}

/// "  Furniture//Chairs/ " -> "Furniture/Chairs". Colons and empty paths
/// cannot be stored in a catalog file.
pub fn normalize_catalog(path: &str) -> Result<String, String> {
    let parts: Vec<&str> = path
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return Err("the catalog path is empty".into());
    }
    let joined = parts.join("/");
    if joined.contains(':') || joined.contains('\n') {
        return Err(format!(
            "catalog path '{joined}' cannot contain ':' or line breaks"
        ));
    }
    Ok(joined)
}

/// The simple name Blender derives from a path: "Furniture/Chairs" ->
/// "Furniture-Chairs".
pub fn simple_name(path: &str) -> String {
    path.replace('/', "-")
}

/// The catalogs of a catalog definition file. Comments, blank lines, the
/// version line and malformed lines are skipped.
pub fn parse_cats(text: &str) -> Vec<Catalog> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("VERSION"))
        .filter_map(|l| {
            let mut it = l.splitn(3, ':');
            let uuid = it.next()?.trim().to_string();
            let path = it.next()?.trim().to_string();
            let simple = it.next().unwrap_or("").trim().to_string();
            (uuid.len() == 36 && !path.is_empty()).then_some(Catalog { uuid, path, simple })
        })
        .collect()
}

/// The file text with one more catalog: the header for a new file, else the
/// old text with a line appended.
pub fn with_catalog(text: Option<&str>, c: &Catalog) -> String {
    let mut out = match text {
        Some(t) if !t.trim().is_empty() => {
            let mut t = t.to_string();
            if !t.ends_with('\n') {
                t.push('\n');
            }
            t
        }
        _ => CATS_HEADER.to_string(),
    };
    out.push_str(&format!("{}:{}:{}\n", c.uuid, c.path, c.simple));
    out
}

/// A random (version 4) UUID.
pub fn new_uuid() -> Result<String, String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| format!("no randomness for a UUID: {e}"))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    ))
}

/// Where Blender keeps the catalogs of a file: the deepest asset library
/// of the preferences that contains it, else the file's own folder.
pub fn library_root(blend: &Path, libraries: &[PathBuf]) -> PathBuf {
    libraries
        .iter()
        .filter(|root| !root.as_os_str().is_empty() && blend.starts_with(root))
        .max_by_key(|root| root.components().count())
        .cloned()
        .unwrap_or_else(|| blend.parent().map(Path::to_path_buf).unwrap_or_default())
}

fn absolute(p: &str) -> PathBuf {
    let p = PathBuf::from(p);
    std::fs::canonicalize(&p).unwrap_or_else(|_| {
        if p.is_absolute() {
            p
        } else {
            std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
        }
    })
}

/// The catalog file for a .blend (default: the open one).
fn cats_file(py: Python<'_>, blend: Option<&str>) -> Result<PathBuf, OpErr> {
    let bpy = bpy(py)?;
    let blend = match blend {
        Some(p) => absolute(p),
        None => {
            let current: String = bpy.path("data.filepath")?.extract()?;
            if current.is_empty() {
                return Err(invalid(
                    "the open file has never been saved, so it has no asset library folder; save it first (catalogs live in blender_assets.cats.txt next to it) or pass path",
                ));
            }
            absolute(&current)
        }
    };
    let mut roots = Vec::new();
    for lib in bpy
        .path("context.preferences.filepaths.asset_libraries")?
        .each()?
    {
        let raw: String = lib.string("path")?;
        let abs: String = bpy.path("path.abspath")?.call1((raw,))?.extract()?;
        if !abs.is_empty() {
            roots.push(absolute(&abs));
        }
    }
    Ok(library_root(&blend, &roots).join(CATS_FILE))
}

fn read_cats(file: &Path) -> Result<(Option<String>, Vec<Catalog>), OpErr> {
    match std::fs::read_to_string(file) {
        Ok(t) => {
            let cats = parse_cats(&t);
            Ok((Some(t), cats))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((None, Vec::new())),
        Err(e) => Err(invalid(format!("cannot read {}: {e}", file.display()))),
    }
}

/// The catalog with this path, added to the file when missing. Returns it
/// and whether it was created.
fn ensure_catalog(file: &Path, path: &str) -> Result<(Catalog, bool), OpErr> {
    let path = normalize_catalog(path).map_err(invalid)?;
    let (text, cats) = read_cats(file)?;
    if let Some(c) = cats.into_iter().find(|c| c.path == path) {
        return Ok((c, false));
    }
    let c = Catalog {
        uuid: new_uuid().map_err(invalid)?,
        simple: simple_name(&path),
        path,
    };
    let body = with_catalog(text.as_deref(), &c);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| invalid(format!("cannot create {}: {e}", dir.display())))?;
    }
    let tmp = file.with_extension(format!("txt.tmp{}", std::process::id()));
    std::fs::write(&tmp, body)
        .and_then(|()| std::fs::rename(&tmp, file))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            invalid(format!("cannot write {}: {e}", file.display()))
        })?;
    Ok((c, true))
}

fn catalog_of(cats: &[Catalog], id: &str) -> Value {
    if id.is_empty() || id == "00000000-0000-0000-0000-000000000000" {
        return Value::Null;
    }
    cats.iter()
        .find(|c| c.uuid == id)
        .map(|c| json!(c.path))
        .unwrap_or_else(|| json!(format!("(unknown catalog {id})")))
}

fn mark(py: Python<'_>, a: &LibraryArgs) -> OpResult {
    let mut args = json!({
        "targets": a.targets,
        "tags": a.tags,
        "description": a.description,
        "author": a.author,
        "preview": a.preview,
    });
    let mut catalog = None;
    if let Some(path) = &a.catalog {
        let file = cats_file(py, None)?;
        let (c, created) = ensure_catalog(&file, path)?;
        args["catalog_id"] = json!(c.uuid);
        catalog = Some((c, created, file));
    }
    let marked = py_helper(py, PY, "mark", &args)?;
    let list = marked.as_array().cloned().unwrap_or_default();
    let names: Vec<String> = list
        .iter()
        .map(|d| {
            format!(
                "{} {}",
                d["type"].as_str().unwrap_or(""),
                d["name"].as_str().unwrap_or("")
            )
        })
        .collect();
    let previews = list.iter().filter(|d| d["preview"] == true).count();
    let mut text = format!("Marked {} asset(s): {}.", list.len(), names.join(", "));
    let mut data = Map::new();
    if let Some((c, created, file)) = &catalog {
        text.push_str(&format!(
            " Catalog '{}' ({}){}.",
            c.path,
            c.uuid,
            if *created {
                format!(", created in {}", file.display())
            } else {
                String::new()
            }
        ));
        let mut cj = c.json();
        cj["created"] = json!(created);
        cj["file"] = json!(file.to_string_lossy());
        data.insert("catalog".into(), cj);
    }
    if !a.tags.is_empty() {
        text.push_str(&format!(" Tags: {}.", a.tags.join(", ")));
    }
    if a.preview != Some(false) {
        text.push_str(&format!(" Previews generated: {previews}."));
    }
    text.push_str(" Save the file to keep them.");
    data.insert("assets".into(), Value::Array(list));
    Ok(Reply {
        text,
        data: Some(Value::Object(data)),
        blobs: Vec::new(),
    })
}

fn unmark(py: Python<'_>, a: &LibraryArgs) -> OpResult {
    let done = py_helper(py, PY, "unmark", &json!({"targets": a.targets}))?;
    let list = done.as_array().cloned().unwrap_or_default();
    let cleared = list.iter().filter(|d| d["was_asset"] == true).count();
    Ok(Reply {
        text: format!(
            "Cleared the asset mark of {cleared} of {} datablock(s){}.",
            list.len(),
            if cleared < list.len() {
                " (the others were not assets)"
            } else {
                ""
            }
        ),
        data: Some(json!({"assets": list, "cleared": cleared})),
        blobs: Vec::new(),
    })
}

fn catalogs(py: Python<'_>, a: &LibraryArgs) -> OpResult {
    let file = cats_file(py, a.path.as_deref())?;
    let created = match &a.catalog {
        Some(path) => Some(ensure_catalog(&file, path)?),
        None => None,
    };
    let (_, cats) = read_cats(&file)?;
    // Assets of the open file per catalog, when the catalogs are its own.
    let own = a.path.is_none() || cats_file(py, None).is_ok_and(|f| f == file);
    let local = if own {
        py_helper(py, PY, "local_assets", &json!({}))?
            .as_array()
            .cloned()
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let count = |id: &str| local.iter().filter(|d| d["catalog_id"] == id).count();
    let mut lines = Vec::new();
    let list: Vec<Value> = cats
        .iter()
        .map(|c| {
            let mut j = c.json();
            if own {
                j["assets"] = json!(count(&c.uuid));
                lines.push(format!(
                    "  {} ({}) {} asset(s)",
                    c.path,
                    c.uuid,
                    count(&c.uuid)
                ));
            } else {
                lines.push(format!("  {} ({})", c.path, c.uuid));
            }
            j
        })
        .collect();
    let orphan_ids: Vec<String> = local
        .iter()
        .filter_map(|d| d["catalog_id"].as_str())
        .filter(|id| *id != "00000000-0000-0000-0000-000000000000")
        .filter(|id| !cats.iter().any(|c| c.uuid == *id))
        .map(String::from)
        .collect();
    let mut text = match &created {
        Some((c, true)) => format!("Created catalog '{}' ({}). ", c.path, c.uuid),
        Some((c, false)) => format!("Catalog '{}' already exists ({}). ", c.path, c.uuid),
        None => String::new(),
    };
    text.push_str(&format!(
        "{} catalog(s) in {}{}",
        cats.len(),
        file.display(),
        if lines.is_empty() {
            ".".to_string()
        } else {
            format!(":\n{}", lines.join("\n"))
        }
    ));
    if !orphan_ids.is_empty() {
        text.push_str(&format!(
            "\n{} asset(s) point at catalogs this file does not define.",
            orphan_ids.len()
        ));
    }
    let mut data = json!({"file": file.to_string_lossy(), "catalogs": list});
    if let Some((c, made)) = created {
        let mut j = c.json();
        j["created"] = json!(made);
        data["catalog"] = j;
    }
    if own {
        let unassigned = local
            .iter()
            .filter(|d| {
                d["catalog_id"]
                    .as_str()
                    .is_none_or(|id| id == "00000000-0000-0000-0000-000000000000")
            })
            .count();
        data["unassigned"] = json!(unassigned);
        data["unknown_catalog_ids"] = json!(orphan_ids);
    }
    Ok(Reply {
        text,
        data: Some(data),
        blobs: Vec::new(),
    })
}

fn inspect_file(py: Python<'_>, a: &LibraryArgs) -> OpResult {
    let path = a
        .path
        .as_deref()
        .ok_or_else(|| invalid("inspect_file needs path: the .blend to read"))?;
    if !path.to_ascii_lowercase().ends_with(".blend") {
        return Err(invalid(
            "inspect_file reads .blend files: path must end in .blend",
        ));
    }
    let found = py_helper(
        py,
        PY,
        "inspect_file",
        &json!({"path": path, "id_type": a.id_type}),
    )?;
    let (_, cats) = read_cats(&cats_file(py, Some(path))?)?;
    let mut list = found.as_array().cloned().unwrap_or_default();
    let mut counts: Map<String, Value> = Map::new();
    let mut lines = Vec::new();
    for d in &mut list {
        let id = d["catalog_id"].as_str().unwrap_or("").to_string();
        d["catalog"] = catalog_of(&cats, &id);
        let kind = d["type"].as_str().unwrap_or("").to_string();
        let n = counts.get(&kind).and_then(Value::as_u64).unwrap_or(0);
        counts.insert(kind.clone(), json!(n + 1));
        if lines.len() < 200 {
            let tags: Vec<&str> = d["tags"]
                .as_array()
                .map(|t| t.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            lines.push(format!(
                "  {kind} {}{}{}",
                d["name"].as_str().unwrap_or(""),
                d["catalog"]
                    .as_str()
                    .map(|c| format!(" | catalog {c}"))
                    .unwrap_or_default(),
                if tags.is_empty() {
                    String::new()
                } else {
                    format!(" | tags {}", tags.join(", "))
                }
            ));
        }
    }
    let text = if list.is_empty() {
        format!(
            "{path} has no assets{}.",
            a.id_type
                .as_deref()
                .map(|t| format!(" of type {t}"))
                .unwrap_or_default()
        )
    } else {
        format!(
            "{} asset(s) in {path}{}:\n{}",
            list.len(),
            if list.len() > lines.len() {
                format!(" (first {})", lines.len())
            } else {
                String::new()
            },
            lines.join("\n")
        )
    };
    Ok(Reply {
        text,
        data: Some(
            json!({"path": path, "assets": list, "counts": counts, "catalogs": cats.iter().map(Catalog::json).collect::<Vec<_>>()}),
        ),
        blobs: Vec::new(),
    })
}

fn import_asset(py: Python<'_>, a: &LibraryArgs) -> OpResult {
    let done = py_helper(
        py,
        PY,
        "import_asset",
        &json!({
            "path": a.path,
            "name": a.name,
            "id_type": a.id_type,
            "link": a.link,
            "collection": a.collection,
            "instance": a.instance,
        }),
    )?;
    let kind = done["type"].as_str().unwrap_or("");
    let mut text = format!(
        "{} {kind} '{}' from {}",
        if done["linked"] == true {
            "Linked"
        } else {
            "Appended"
        },
        done["name"].as_str().unwrap_or(""),
        a.path.as_deref().unwrap_or("")
    );
    match kind {
        "object" => text.push_str(&format!(
            " into collection '{}'",
            done["collection"].as_str().unwrap_or("")
        )),
        "collection" => match done["instance"].as_str() {
            Some(e) => text.push_str(&format!(
                " ({} object(s)), shown by instance empty '{e}' in '{}'",
                done["objects"],
                done["collection"].as_str().unwrap_or("")
            )),
            None => text.push_str(&format!(
                " ({} object(s)) into '{}'",
                done["objects"],
                done["collection"].as_str().unwrap_or("")
            )),
        },
        _ => text.push_str(" (available as data; assign or use it with the other tools)"),
    }
    if done["reused"] == true {
        text.push_str("; it was already loaded, so the existing one is used");
    }
    text.push('.');
    Ok(Reply {
        text,
        data: Some(done),
        blobs: Vec::new(),
    })
}

pub fn run(py: Python<'_>, a: &LibraryArgs) -> OpResult {
    match a.action {
        LibraryAction::Mark => mark(py, a),
        LibraryAction::Unmark => unmark(py, a),
        LibraryAction::Catalogs => catalogs(py, a),
        LibraryAction::InspectFile => inspect_file(py, a),
        LibraryAction::ImportAsset => import_asset(py, a),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_paths_are_normalised_and_checked() {
        assert_eq!(
            normalize_catalog(" Furniture//Chairs/ ").unwrap(),
            "Furniture/Chairs"
        );
        assert_eq!(normalize_catalog("a\\b").unwrap(), "a/b");
        assert!(normalize_catalog(" / ").is_err());
        assert!(normalize_catalog("a:b").is_err());
        assert_eq!(simple_name("Furniture/Chairs"), "Furniture-Chairs");
    }

    #[test]
    fn catalog_files_parse_and_grow() {
        let c = Catalog {
            uuid: "0b8f1c1e-1111-4222-8333-444455556666".into(),
            path: "Furniture/Chairs".into(),
            simple: "Furniture-Chairs".into(),
        };
        let fresh = with_catalog(None, &c);
        assert!(fresh.starts_with("# This is an Asset Catalog Definition file"));
        assert!(fresh.contains("\nVERSION 1\n"));
        assert_eq!(parse_cats(&fresh), vec![c.clone()]);
        let d = Catalog {
            uuid: "1b8f1c1e-1111-4222-8333-444455556666".into(),
            path: "Lights".into(),
            simple: "Lights".into(),
        };
        let grown = with_catalog(Some(fresh.trim_end()), &d);
        assert_eq!(parse_cats(&grown), vec![c, d]);
        // Malformed lines and comments are skipped; a missing simple name is fine.
        let odd =
            "VERSION 1\n# x:y:z\nnot-a-uuid:Path:P\n2b8f1c1e-1111-4222-8333-444455556666:Plants\n";
        let cats = parse_cats(odd);
        assert_eq!(cats.len(), 1);
        assert_eq!(
            (cats[0].path.as_str(), cats[0].simple.as_str()),
            ("Plants", "")
        );
    }

    #[test]
    fn uuids_are_version_4_and_differ() {
        let a = new_uuid().unwrap();
        let b = new_uuid().unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
        assert!(matches!(&a[19..20], "8" | "9" | "a" | "b"));
    }

    #[test]
    fn the_deepest_library_holding_the_file_wins() {
        let libs = vec![
            PathBuf::from("/lib"),
            PathBuf::from("/lib/props"),
            PathBuf::from("/other"),
        ];
        assert_eq!(
            library_root(Path::new("/lib/props/chairs/a.blend"), &libs),
            PathBuf::from("/lib/props")
        );
        assert_eq!(
            library_root(Path::new("/lib/a.blend"), &libs),
            PathBuf::from("/lib")
        );
        assert_eq!(
            library_root(Path::new("/elsewhere/x/a.blend"), &libs),
            PathBuf::from("/elsewhere/x")
        );
        // "/library" is not inside "/lib".
        assert_eq!(
            library_root(Path::new("/library/a.blend"), &libs),
            PathBuf::from("/library")
        );
    }
}
