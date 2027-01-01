//! Sketchfab: user-made models, each with its own licence. Search needs
//! no account; downloading needs the API token of a Sketchfab account.

use super::{
    AssetKind, Fetched, MAX_FILE, check_model_refs, download, encode, get_json, get_json_with,
    http_status, megabytes, unique, valid_id,
};
use anyhow::{Context, anyhow, bail};
use bmcp_proto::app_dir;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};

const API: &str = "https://api.sketchfab.com/v3";
/// The most results Sketchfab returns per page.
const PAGE: usize = 24;
/// Search pages fetched at most for one call.
const MAX_PAGES: usize = 5;
/// Files an archive may hold.
const MAX_ENTRIES: usize = 10_000;
pub const TOKEN_HELP: &str = "Add it in Blender (sidebar N > MCP > Model Libraries) or set BMCP_SKETCHFAB_TOKEN. The token is on https://sketchfab.com/settings/password.";

/// One line per downloadable model, in Sketchfab's relevance order.
pub fn search(query: &str, limit: usize, has_token: bool) -> anyhow::Result<String> {
    if query.trim().is_empty() {
        bail!("Sketchfab search needs words to look for, e.g. \"wooden chair\"");
    }
    let mut url = Some(format!(
        "{API}/search?type=models&downloadable=true&count={}&q={}",
        PAGE.min(limit),
        encode(query.trim())
    ));
    let mut lines: Vec<String> = Vec::new();
    // Consecutive pages can overlap: list each model once.
    let mut seen = std::collections::HashSet::new();
    let mut more = false;
    for _ in 0..MAX_PAGES {
        let Some(u) = url.take() else { break };
        let page = get_json(&u)?;
        let results = page
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("unexpected reply from Sketchfab"))?;
        lines.extend(
            results
                .iter()
                .filter(|m| seen.insert(text(m, "/uid").to_string()))
                .map(line),
        );
        // Only follow pages of the same API.
        let next = page
            .get("next")
            .and_then(Value::as_str)
            .filter(|n| n.starts_with(API))
            .map(String::from);
        more = next.is_some() || lines.len() > limit;
        if lines.len() >= limit || results.is_empty() {
            break;
        }
        url = next;
    }
    if lines.is_empty() {
        return Ok(format!(
            "No downloadable Sketchfab models match '{query}'. Try other or fewer words."
        ));
    }
    lines.truncate(limit);
    if more {
        lines.push("... more on Sketchfab; refine the query.".into());
    }
    lines.push(
        "Import one with action=import, source=sketchfab and its uid (the first column). Licences vary: credit the author where the licence asks (CC Attribution and its variants)."
            .into(),
    );
    if !has_token {
        lines.push(format!(
            "Importing needs a Sketchfab API token. {TOKEN_HELP}"
        ));
    }
    Ok(lines.join("\n"))
}

fn text<'a>(v: &'a Value, pointer: &str) -> &'a str {
    v.pointer(pointer).and_then(Value::as_str).unwrap_or("?")
}

/// uid | name | author | licence | faces | download size | animated
fn line(m: &Value) -> String {
    let mut parts = vec![
        text(m, "/uid").to_string(),
        text(m, "/name").to_string(),
        format!("by {}", text(m, "/user/username")),
        text(m, "/license/label").to_string(),
    ];
    if let Some(faces) = m.get("faceCount").and_then(Value::as_u64) {
        parts.push(format!("{faces} faces"));
    }
    if let Some(size) = m
        .pointer("/archives/glb/size")
        .or_else(|| m.pointer("/archives/gltf/size"))
        .and_then(Value::as_u64)
    {
        parts.push(megabytes(size));
    }
    if m.get("animationCount").and_then(Value::as_u64).unwrap_or(0) > 0 {
        parts.push("animated".into());
    }
    parts.join(" | ")
}

/// "Name" by author, licence (url), with a reminder when credit is required.
fn credit(info: &Value) -> String {
    let author = info
        .pointer("/user/displayName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| text(info, "/user/username"));
    let licence = text(info, "/license/label");
    let mut out = format!(
        "\"{}\" by {author}, {licence} ({})",
        text(info, "/name"),
        text(info, "/viewerUrl")
    );
    if licence.contains("Attribution") {
        out.push_str(". Credit the author when you use it");
    }
    if licence.contains("NonCommercial") {
        out.push_str(". Not for commercial use");
    }
    out
}

/// A model already downloaded into `root`, as a .glb or an unpacked .gltf.
fn cached_model(root: &Path) -> Option<PathBuf> {
    let glb = root.join("model.glb");
    if glb.is_file() {
        return Some(glb);
    }
    find_gltf(&root.join("gltf"), 4)
}

/// The .gltf inside an unpacked archive, preferring scene.gltf.
fn find_gltf(dir: &Path, depth: u32) -> Option<PathBuf> {
    let scene = dir.join("scene.gltf");
    if scene.is_file() {
        return Some(scene);
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    if let Some(found) = entries.iter().find(|p| {
        p.is_file()
            && p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("gltf"))
    }) {
        return Some(found.clone());
    }
    if depth == 0 {
        return None;
    }
    entries
        .iter()
        .filter(|p| p.is_dir())
        .find_map(|p| find_gltf(p, depth - 1))
}

/// Unpacks a downloaded glTF archive into `dest` through a private staging
/// folder, so `dest` only appears once everything is written. Entries that
/// would land outside it are refused, and so are archives over MAX_ENTRIES
/// files or MAX_FILE bytes. If another import published `dest` first, that
/// copy is kept.
fn unpack(archive: &Path, dest: &Path) -> anyhow::Result<()> {
    let partial = unique(dest, "part");
    let result = unpack_into(archive, &partial).and_then(|()| {
        if !dest.exists() {
            std::fs::rename(&partial, dest)?;
        }
        Ok(())
    });
    if partial.exists() {
        let _ = std::fs::remove_dir_all(&partial);
    }
    if result.is_err() && dest.is_dir() {
        // Another import won the race: its copy is complete.
        return Ok(());
    }
    result
}

fn unpack_into(archive: &Path, partial: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(partial)?;
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?)
        .context("the Sketchfab download is not a zip archive")?;
    if zip.len() > MAX_ENTRIES {
        bail!("the archive holds more than {MAX_ENTRIES} files");
    }
    let mut budget = MAX_FILE;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let Some(rel) = entry.enclosed_name() else {
            bail!(
                "the archive has an unsafe path: {}",
                entry.name().unwrap_or_default()
            );
        };
        let target = partial.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&target)?;
            continue;
        }
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut out = std::fs::File::create(&target)?;
        let written = std::io::copy(&mut (&mut entry).take(budget + 1), &mut out)?;
        if written > budget {
            bail!("the archive unpacks to more than {}", megabytes(MAX_FILE));
        }
        budget -= written;
    }
    Ok(())
}

/// The cache folder of one revision of a model: a new upload of the same uid
/// gets a fresh folder instead of the old files.
fn revision_dir(uid: &str, info: &Value) -> PathBuf {
    let revision: String = info
        .get("updatedAt")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    app_dir()
        .join("assets")
        .join("sketchfab")
        .join(uid)
        .join(if revision.is_empty() {
            "unknown".into()
        } else {
            revision
        })
}

/// The url and size Sketchfab offers for one download format.
fn link(links: &Value, format: &str) -> Option<(String, Option<u64>)> {
    let entry = links.get(format)?;
    let url = entry.get("url")?.as_str()?;
    // The links are short-lived signed URLs; never follow anything but https.
    super::host_of(url)
        .is_some()
        .then(|| (url.to_string(), entry.get("size").and_then(Value::as_u64)))
}

/// Downloads a model (cached per uid and revision), as .glb when Sketchfab
/// offers one and as unpacked glTF otherwise.
pub fn fetch(uid: &str, token: Option<&str>) -> anyhow::Result<Fetched> {
    valid_id(uid, "Sketchfab uid")?;
    let info = get_json(&format!("{API}/models/{uid}")).map_err(|e| match http_status(&e) {
        Some(404) => anyhow!("no Sketchfab model with uid '{uid}'; search first"),
        _ => e,
    })?;
    let root = revision_dir(uid, &info);
    let model = match cached_model(&root) {
        Some(path) => path,
        None => {
            if info.get("isDownloadable").and_then(Value::as_bool) == Some(false) {
                bail!("the author of Sketchfab model {uid} does not allow downloads");
            }
            let token = token.ok_or_else(|| {
                anyhow!("importing from Sketchfab needs an API token. {TOKEN_HELP}")
            })?;
            let auth = format!("Token {token}");
            let links = get_json_with(
                &format!("{API}/models/{uid}/download"),
                &[("Authorization", &auth)],
            )
            .map_err(|e| match http_status(&e) {
                Some(401) => anyhow!("Sketchfab refused the API token. {TOKEN_HELP}"),
                Some(403) => {
                    anyhow!("Sketchfab does not let this account download model {uid}")
                }
                Some(429) => anyhow!("Sketchfab's download limit was reached; try again later"),
                _ => e,
            })?;
            if let Some((url, size)) = link(&links, "glb") {
                let dest = root.join("model.glb");
                download(&url, &dest, size, &[])?;
                dest
            } else if let Some((url, size)) = link(&links, "gltf") {
                let archive = unique(&root.join("gltf.zip"), "zip");
                download(&url, &archive, size, &[])?;
                let dir = root.join("gltf");
                let unpacked = unpack(&archive, &dir);
                let _ = std::fs::remove_file(&archive);
                unpacked?;
                find_gltf(&dir, 4)
                    .ok_or_else(|| anyhow!("the Sketchfab archive of {uid} has no .gltf file"))?
            } else {
                bail!("Sketchfab offers no glTF download of model {uid}");
            }
        }
    };
    check_model_refs(&model)?;
    Ok(Fetched {
        kind: AssetKind::Model,
        summary: format!("Sketchfab {uid}: {}.", credit(&info)),
        files: vec![("model".into(), model)],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({
            "uid": "87aef8adf8bd4f3a9d0e2aabc912ee3d",
            "name": "Wooden desk",
            "user": {"username": "maker", "displayName": "The Maker"},
            "license": {"label": "CC Attribution"},
            "viewerUrl": "https://sketchfab.com/3d-models/x",
            "faceCount": 49184,
            "animationCount": 1,
            "archives": {"glb": {"size": 113_180_128}, "gltf": {"size": 1}}
        })
    }

    #[test]
    fn search_line_shows_licence_size_and_animation() {
        assert_eq!(
            line(&sample()),
            "87aef8adf8bd4f3a9d0e2aabc912ee3d | Wooden desk | by maker | CC Attribution | 49184 faces | 113.2 MB | animated"
        );
        assert_eq!(line(&json!({"uid": "a"})), "a | ? | by ? | ?");
    }

    #[test]
    fn credit_asks_for_attribution_only_when_the_licence_does() {
        let c = credit(&sample());
        assert!(c.starts_with("\"Wooden desk\" by The Maker, CC Attribution (https://"));
        assert!(c.ends_with("Credit the author when you use it"));
        let mut cc0 = sample();
        let mut nc = sample();
        nc["license"]["label"] = json!("CC Attribution-NonCommercial");
        assert!(credit(&nc).ends_with("Not for commercial use"));
        cc0["license"]["label"] = json!("CC0 Public Domain");
        assert!(!credit(&cc0).contains("Credit"));
    }

    #[test]
    fn links_must_be_https() {
        let links = json!({
            "glb": {"url": "http://example.com/a.glb", "size": 3},
            "gltf": {"url": "https://example.com/a.zip", "size": 5}
        });
        assert_eq!(link(&links, "glb"), None);
        assert_eq!(
            link(&links, "gltf"),
            Some(("https://example.com/a.zip".into(), Some(5)))
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bmcp-sketchfab-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, data) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut zip, data).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn unpack_finds_the_scene_and_refuses_escaping_paths() {
        let dir = scratch("unpack");
        let good = dir.join("good.zip");
        write_zip(
            &good,
            &[
                ("scene.bin", b"bin"),
                ("textures/base.png", b"png"),
                ("scene.gltf", b"{}"),
            ],
        );
        let out = dir.join("gltf");
        unpack(&good, &out).unwrap();
        assert_eq!(find_gltf(&out, 4), Some(out.join("scene.gltf")));
        assert!(out.join("textures/base.png").is_file());
        assert_eq!(cached_model(&dir), Some(out.join("scene.gltf")));

        let bad = dir.join("bad.zip");
        write_zip(&bad, &[("../escaped.gltf", b"{}")]);
        let out2 = dir.join("bad");
        assert!(unpack(&bad, &out2).is_err());
        assert!(!dir.join("escaped.gltf").exists());
        assert!(!out2.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archives_with_too_many_files_are_refused() {
        let dir = scratch("entries");
        let zip_path = dir.join("many.zip");
        let names: Vec<String> = (0..=MAX_ENTRIES).map(|i| format!("f{i}")).collect();
        let entries: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
        write_zip(&zip_path, &entries);
        let out = dir.join("gltf");
        let e = unpack(&zip_path, &out).unwrap_err();
        assert!(e.to_string().contains("more than"), "{e}");
        assert!(!out.exists());
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "staging left behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_already_published_copy_is_kept() {
        let dir = scratch("race");
        let zip_path = dir.join("a.zip");
        write_zip(&zip_path, &[("scene.gltf", b"{}")]);
        let out = dir.join("gltf");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("scene.gltf"), "first").unwrap();
        unpack(&zip_path, &out).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("scene.gltf")).unwrap(),
            "first"
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            2,
            "staging left behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_revision_gets_its_own_folder() {
        let a = revision_dir("u1", &json!({"updatedAt": "2024-07-07T13:58:01.049209"}));
        let b = revision_dir("u1", &json!({"updatedAt": "2025-01-01T00:00:00"}));
        assert_ne!(a, b);
        assert!(a.ends_with("u1/20240707T135801049209"), "{}", a.display());
        assert!(revision_dir("u1", &json!({})).ends_with("u1/unknown"));
        assert!(revision_dir("u1", &json!({"updatedAt": "../.."})).ends_with("u1/unknown"));
    }

    #[test]
    fn nested_gltf_is_found() {
        let dir = scratch("nested");
        std::fs::create_dir_all(dir.join("gltf/source/model")).unwrap();
        std::fs::write(dir.join("gltf/source/model/thing.gltf"), "{}").unwrap();
        assert_eq!(
            cached_model(&dir),
            Some(dir.join("gltf/source/model/thing.gltf"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
