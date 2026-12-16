//! Poly Pizza: low-poly models, CC0 or CC-BY. Every request needs the API
//! key of a Poly Pizza app.

use super::{
    AssetKind, Fetched, check_model_refs, download, encode, get_json_with, host_of, http_status,
    redact, valid_id,
};
use anyhow::{anyhow, bail};
use bmcp_proto::app_dir;
use serde_json::Value;

const API: &str = "https://api.poly.pizza/v1.1";
/// The most results Poly Pizza returns per page.
const PAGE: usize = 32;
/// Search pages fetched at most for one call.
const MAX_PAGES: usize = 4;
/// Poly Pizza's file host, which also expects the key.
const CDN: &str = "static.poly.pizza";
pub const KEY_HELP: &str = "Add it in Blender (sidebar N > MCP > Model Libraries) or set BMCP_POLYPIZZA_KEY. Keys come from https://poly.pizza/settings/api.";

fn get(url: &str, key: Option<&str>) -> anyhow::Result<Value> {
    let key = key.ok_or_else(|| anyhow!("Poly Pizza needs an API key. {KEY_HELP}"))?;
    get_json_with(url, &[("x-auth-token", key)]).map_err(|e| match http_status(&e) {
        Some(401 | 403) => anyhow!("Poly Pizza refused the API key. {KEY_HELP}"),
        Some(429) => anyhow!("Poly Pizza's rate limit was reached; try again later"),
        _ => e,
    })
}

/// One line per model, in Poly Pizza's order.
pub fn search(query: &str, limit: usize, key: Option<&str>) -> anyhow::Result<String> {
    let query = query.trim();
    if query.is_empty() {
        bail!("Poly Pizza search needs words to look for, e.g. \"tree\"");
    }
    let mut lines: Vec<String> = Vec::new();
    let mut total = 0usize;
    for page in 0..MAX_PAGES {
        let url = format!(
            "{API}/search/{}?Limit={}&Page={page}",
            encode(query),
            PAGE.min(limit)
        );
        let reply = match get(&url, key) {
            Ok(v) => v,
            // An empty search can come back as 404.
            Err(e) if http_status(&e) == Some(404) => break,
            Err(e) => return Err(e),
        };
        let results = reply
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("unexpected reply from Poly Pizza"))?;
        total = reply
            .get("total")
            .and_then(Value::as_u64)
            .map_or(0, |t| t as usize);
        lines.extend(results.iter().map(line));
        if lines.len() >= limit || lines.len() >= total || results.is_empty() {
            break;
        }
    }
    if lines.is_empty() {
        return Ok(format!(
            "No Poly Pizza models match '{query}'. Try other or fewer words."
        ));
    }
    let shown = lines.len().min(limit);
    lines.truncate(shown);
    if total.max(shown) > shown {
        lines.push(format!(
            "... {} more; refine the query.",
            total.max(shown) - shown
        ));
    }
    lines.push(
        "Import one with action=import, source=polypizza and its id (the first column). CC-BY models need credit: the import reply gives the line to use."
            .into(),
    );
    Ok(lines.join("\n"))
}

/// id | title | author | licence | triangles | category | animated
fn line(m: &Value) -> String {
    let text = |p: &str| m.pointer(p).and_then(Value::as_str).unwrap_or("?");
    let mut parts = vec![
        text("/ID").to_string(),
        text("/Title").to_string(),
        format!("by {}", text("/Creator/Username")),
        text("/Licence").to_string(),
    ];
    if let Some(tris) = m.get("Tri Count").and_then(Value::as_u64) {
        parts.push(format!("{tris} tris"));
    }
    parts.push(text("/Category").to_string());
    if m.get("Animated").and_then(Value::as_bool) == Some(true) {
        parts.push("animated".into());
    }
    parts.join(" | ")
}

/// Downloads a model (cached per id).
pub fn fetch(id: &str, key: Option<&str>) -> anyhow::Result<Fetched> {
    valid_id(id, "Poly Pizza id")?;
    let info = get(&format!("{API}/model/{id}"), key).map_err(|e| match http_status(&e) {
        Some(404) => anyhow!("no Poly Pizza model with id '{id}'; search first"),
        _ => e,
    })?;
    let url = info
        .get("Download")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Poly Pizza gives no download for model {id}"))?;
    let host = host_of(url)
        .ok_or_else(|| anyhow!("Poly Pizza's download of {id} is not an https link"))?;
    let file = cache_name(url).ok_or_else(|| {
        anyhow!(
            "Poly Pizza's download of {id} is not a glTF file: {}",
            redact(url)
        )
    })?;
    // Named after the download, so a re-uploaded model gets a new file. A
    // finished download is renamed into place, so an existing file is whole.
    let dest = app_dir()
        .join("assets")
        .join("polypizza")
        .join(id)
        .join(file);
    if !dest.is_file() {
        // The key goes to Poly Pizza's own file host only, as its API asks.
        let key = key.unwrap_or_default();
        let headers: &[(&str, &str)] = if host == CDN {
            &[("x-auth-token", key)]
        } else {
            &[]
        };
        download(url, &dest, None, headers)?;
    }
    check_model_refs(&dest)?;
    let attribution = info
        .get("Attribution")
        .and_then(Value::as_str)
        .filter(|a| !a.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            let text = |p: &str| info.pointer(p).and_then(Value::as_str).unwrap_or("?");
            format!(
                "\"{}\" by {}, {} (https://poly.pizza/m/{id})",
                text("/Title"),
                text("/Creator/Username"),
                text("/Licence")
            )
        });
    Ok(Fetched {
        kind: AssetKind::Model,
        summary: format!("Poly Pizza {id}: {attribution}"),
        files: vec![("model".into(), dest)],
    })
}

/// The cache file name of a download: its own name when that is plain and
/// ends in .glb or .gltf.
fn cache_name(url: &str) -> Option<String> {
    let name = redact(url).rsplit('/').next()?;
    let (stem, ext) = name.rsplit_once('.')?;
    let ext = ext.to_ascii_lowercase();
    let plain = !stem.is_empty()
        && stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    (plain && matches!(ext.as_str(), "glb" | "gltf")).then(|| format!("{stem}.{ext}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn search_line_follows_the_api_example() {
        // The model example of https://poly.pizza/apispec/v1.1.yaml.
        let m = json!({
            "ID": "52s3JpUSjmX",
            "Title": "Fish",
            "Tri Count": 274,
            "Creator": {"Username": "jeremy"},
            "Category": "Animals",
            "Licence": "CC-BY 3.0",
            "Animated": false
        });
        assert_eq!(
            line(&m),
            "52s3JpUSjmX | Fish | by jeremy | CC-BY 3.0 | 274 tris | Animals"
        );
        let mut animated = m.clone();
        animated["Animated"] = json!(true);
        assert!(line(&animated).ends_with("| Animals | animated"));
    }

    #[test]
    fn downloads_are_cached_under_their_own_plain_gltf_name() {
        assert_eq!(
            cache_name("https://static.poly.pizza/2e6df40d-305c-4ebe.glb").as_deref(),
            Some("2e6df40d-305c-4ebe.glb")
        );
        assert_eq!(
            cache_name("https://static.poly.pizza/a.GLTF?x=1").as_deref(),
            Some("a.gltf")
        );
        assert_eq!(cache_name("https://static.poly.pizza/a.zip"), None);
        assert_eq!(cache_name("https://static.poly.pizza/noext"), None);
        assert_eq!(cache_name("https://static.poly.pizza/a%2F..%2Fb.glb"), None);
        assert_eq!(cache_name("https://static.poly.pizza/.glb"), None);
    }

    #[test]
    fn missing_key_fails_before_any_request() {
        let e = search("tree", 5, None).unwrap_err().to_string();
        assert!(e.contains("BMCP_POLYPIZZA_KEY"), "{e}");
        let e = fetch("abc", None).err().unwrap().to_string();
        assert!(e.contains("BMCP_POLYPIZZA_KEY"), "{e}");
    }
}
