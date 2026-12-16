//! Asset libraries: Poly Haven (CC0 HDRIs, PBR textures, models) here,
//! Sketchfab and Poly Pizza (models) in their own modules. Search and
//! download. Network access lives here in the server, never inside Blender.

pub mod polypizza;
pub mod sketchfab;

use anyhow::{Context, anyhow, bail};
use bmcp_proto::app_dir;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const API: &str = "https://api.polyhaven.com";
const MAX_FILE: u64 = 1 << 30;

/// The library an asset comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AssetSource {
    /// CC0 HDRIs, PBR textures and models. No account needed.
    #[default]
    Polyhaven,
    /// User-made models, each with its own licence. Search is open;
    /// import needs an API token.
    Sketchfab,
    /// Low-poly models, CC0 or CC-BY. Needs an API key.
    Polypizza,
}

impl AssetSource {
    pub fn name(self) -> &'static str {
        match self {
            AssetSource::Polyhaven => "Poly Haven",
            AssetSource::Sketchfab => "Sketchfab",
            AssetSource::Polypizza => "Poly Pizza",
        }
    }
}

/// API credentials for the libraries that need them.
#[derive(Clone, Default)]
pub struct AssetKeys {
    pub sketchfab: Option<String>,
    pub polypizza: Option<String>,
}

impl AssetKeys {
    /// These keys, with the ones saved from Blender filling the gaps. Read on
    /// each use, so a key added in the panel works at once.
    pub fn or_saved(&self) -> Self {
        let saved = bmcp_proto::keys::load(&bmcp_proto::keys::file());
        Self {
            sketchfab: self.sketchfab.clone().or(saved.sketchfab),
            polypizza: self.polypizza.clone().or(saved.polypizza),
        }
    }
}

impl std::fmt::Debug for AssetKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = |k: &Option<String>| if k.is_some() { "<redacted>" } else { "none" };
        f.debug_struct("AssetKeys")
            .field("sketchfab", &shown(&self.sketchfab))
            .field("polypizza", &shown(&self.polypizza))
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AssetKind {
    Hdri,
    Texture,
    Model,
}

impl AssetKind {
    fn list_name(self) -> &'static str {
        match self {
            AssetKind::Hdri => "hdris",
            AssetKind::Texture => "textures",
            AssetKind::Model => "models",
        }
    }
    fn from_type(n: i64) -> Option<Self> {
        Some(match n {
            0 => AssetKind::Hdri,
            1 => AssetKind::Texture,
            2 => AssetKind::Model,
            _ => return None,
        })
    }
}

/// Environment variables that hold library credentials. They are removed from
/// the environment of every Blender this server starts.
pub const KEY_VARS: [&str; 2] = ["BMCP_SKETCHFAB_TOKEN", "BMCP_POLYPIZZA_KEY"];

/// Plain requests: HTTPS only, redirects followed.
fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| build_agent(10))
}

/// Requests that carry credentials: HTTPS only and no redirects, so a key is
/// only ever sent to the host it was meant for.
fn auth_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| build_agent(0))
}

fn build_agent(max_redirects: u32) -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(concat!("rust-blender-mcp/", env!("CARGO_PKG_VERSION")))
        .timeout_global(Some(Duration::from_secs(600)))
        .https_only(true)
        .max_redirects(max_redirects)
        .build()
        .into()
}

/// GET through the agent that fits the headers. With credentials, anything
/// but a 2xx reply (a redirect included) is an error.
fn call(url: &str, headers: &[(&str, &str)]) -> anyhow::Result<ureq::http::Response<ureq::Body>> {
    let mut request = if headers.is_empty() {
        agent()
    } else {
        auth_agent()
    }
    .get(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request
        .call()
        // This error names the whole URL, signature included.
        .map_err(|e| match e {
            ureq::Error::RequireHttpsOnly(_) => {
                anyhow::anyhow!("redirected to an address that is not https")
            }
            e => e.into(),
        })
        .with_context(|| format!("requesting {}", redact(url)))?;
    if !response.status().is_success() {
        bail!(
            "{} answered {}; requests that carry credentials do not follow redirects",
            redact(url),
            response.status()
        );
    }
    Ok(response)
}

fn get_json(url: &str) -> anyhow::Result<Value> {
    get_json_with(url, &[])
}

/// GET with extra headers (credentials). Header values never appear in errors.
fn get_json_with(url: &str, headers: &[(&str, &str)]) -> anyhow::Result<Value> {
    let text = call(url, headers)?.body_mut().read_to_string()?;
    serde_json::from_str(&text).with_context(|| format!("parsing the reply of {}", redact(url)))
}

/// A URL without its query, which for signed download links is a credential.
fn redact(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// The host of an https URL.
fn host_of(url: &str) -> Option<String> {
    let uri: ureq::http::Uri = url.parse().ok()?;
    (uri.scheme_str() == Some("https")).then(|| uri.host().map(str::to_ascii_lowercase))?
}

/// A sibling of `path` that no other download, in this process or another,
/// uses at the same time.
fn unique(path: &Path, suffix: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{name}.{}-{n}.{suffix}", std::process::id()))
}

/// The HTTP status of a failed request, if that is why it failed.
fn http_status(e: &anyhow::Error) -> Option<u16> {
    e.chain()
        .find_map(|c| match c.downcast_ref::<ureq::Error>() {
            Some(ureq::Error::StatusCode(code)) => Some(*code),
            _ => None,
        })
}

/// Percent-encodes everything but unreserved characters, for a query value
/// or a path segment.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Ids become cache directory names and URL path segments: keep them plain.
fn valid_id(id: &str, what: &str) -> anyhow::Result<()> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("'{id}' is not a valid {what}");
    }
    Ok(())
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

/// Downloads into a private temporary file and renames it into place, so
/// `dest` only ever holds a whole file. A reply shorter or longer than the
/// size the library announced is refused.
fn download(
    url: &str,
    dest: &Path,
    expected: Option<u64>,
    headers: &[(&str, &str)],
) -> anyhow::Result<()> {
    if let (Ok(meta), Some(size)) = (std::fs::metadata(dest), expected)
        && meta.len() == size
    {
        return Ok(());
    }
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut response = call(url, headers).context("downloading")?;
    let partial = unique(dest, "part");
    let written = write_body(
        &mut response.body_mut().with_config().limit(MAX_FILE).reader(),
        &partial,
        expected,
    )
    .and_then(|()| Ok(std::fs::rename(&partial, dest)?))
    // Windows refuses to replace a file another program has open. If that
    // file is already the announced size, it is the one wanted.
    .or_else(|e| match std::fs::metadata(dest) {
        Ok(meta) if Some(meta.len()) == expected => {
            let _ = std::fs::remove_file(&partial);
            Ok(())
        }
        _ => Err(e),
    })
    .with_context(|| format!("downloading {}", redact(url)));
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written
}

fn write_body(
    body: &mut impl std::io::Read,
    partial: &Path,
    expected: Option<u64>,
) -> anyhow::Result<()> {
    let mut out = std::fs::File::create(partial)?;
    let written = std::io::copy(body, &mut out)?;
    out.sync_all()?;
    if let Some(size) = expected
        && written != size
    {
        bail!("got {written} bytes where {size} were announced");
    }
    Ok(())
}

/// Checks that every file a .gltf or .glb names (buffers and images) is
/// embedded or lies inside the model's own folder, so a downloaded model
/// cannot make Blender read other files on this machine.
fn check_model_refs(model: &Path) -> anyhow::Result<()> {
    let is_glb = model
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("glb"));
    let json: Value = if is_glb {
        serde_json::from_slice(&glb_json(model)?)
    } else {
        serde_json::from_slice(&std::fs::read(model)?)
    }
    .with_context(|| format!("{} is not valid glTF", model.display()))?;
    let dir = model.parent().context("model path has no folder")?;
    let root = dir.canonicalize()?;
    for list in ["buffers", "images"] {
        for item in json
            .get(list)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(uri) = item.get("uri").and_then(Value::as_str) else {
                continue;
            };
            // Blender decodes a data: URI only when it is base64, and opens
            // any other one as a file path.
            if uri.starts_with("data:") && uri.contains(";base64,") {
                continue;
            }
            let path = percent_decode(uri)
                .filter(|p| !p.contains([':', '\\']))
                .filter(|p| {
                    let p = Path::new(p);
                    !p.is_absolute()
                        && p.components().all(|c| {
                            use std::path::Component::{CurDir, Normal};
                            matches!(c, Normal(_) | CurDir)
                        })
                })
                .with_context(|| format!("the model refers to a file outside its folder: {uri}"))?;
            let target = dir.join(&path).canonicalize().with_context(|| {
                format!("the model needs {path}, which the download does not have")
            })?;
            if !target.starts_with(&root) || !target.is_file() {
                bail!("the model refers to a file outside its folder: {uri}");
            }
        }
    }
    Ok(())
}

/// The JSON chunk of a binary glTF, read without loading the rest.
fn glb_json(path: &Path) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut head = [0u8; 20];
    file.read_exact(&mut head)
        .context("the .glb is truncated")?;
    let word = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
    if &head[0..4] != b"glTF" || word(16) != 0x4E4F_534A {
        bail!("{} is not a binary glTF file", path.display());
    }
    let len = word(12) as u64;
    if len > 64 << 20 {
        bail!(
            "the .glb's JSON chunk is implausibly large ({})",
            megabytes(len)
        );
    }
    let mut json = vec![0u8; len as usize];
    file.read_exact(&mut json)
        .context("the .glb is truncated")?;
    Ok(json)
}

/// Decodes %XX escapes; None for malformed escapes or non-UTF-8 results.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|i| i.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    }
}

/// One line per match, most downloaded first.
pub fn search(kind: AssetKind, query: &str, limit: usize) -> anyhow::Result<String> {
    static CACHE: Mutex<Vec<(AssetKind, Value)>> = Mutex::new(Vec::new());
    let cached = CACHE
        .lock()
        .unwrap()
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, v)| v.clone());
    let list = match cached {
        Some(v) => v,
        None => {
            let v = get_json(&format!("{API}/assets?t={}", kind.list_name()))?;
            CACHE.lock().unwrap().push((kind, v.clone()));
            v
        }
    };
    let assets = list
        .as_object()
        .ok_or_else(|| anyhow!("unexpected reply from Poly Haven"))?;
    let tokens: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect();
    let mut hits: Vec<(i64, String)> = Vec::new();
    for (id, a) in assets {
        let cats = text_of(
            a.get("categories")
                .or_else(|| a.get("category"))
                .unwrap_or(&Value::Null),
        );
        let tags = text_of(a.get("tags").unwrap_or(&Value::Null));
        let name = a.get("name").and_then(|n| n.as_str()).unwrap_or(id);
        let hay = format!("{id} {name} {cats} {tags}").to_lowercase();
        if tokens.iter().all(|t| hay.contains(t)) {
            let downloads = a
                .get("download_count")
                .and_then(|d| d.as_i64())
                .unwrap_or(0);
            let tags_short: String = tags.chars().take(70).collect();
            hits.push((downloads, format!("{id} | {name} | {cats} | {tags_short}")));
        }
    }
    if hits.is_empty() {
        return Ok(format!(
            "No Poly Haven {} match '{query}'. Try fewer or broader words.",
            kind.list_name()
        ));
    }
    hits.sort_by_key(|a| std::cmp::Reverse(a.0));
    let total = hits.len();
    let mut out: Vec<String> = hits.into_iter().take(limit).map(|(_, line)| line).collect();
    if total > limit {
        out.push(format!("... {} more; refine the query.", total - limit));
    }
    out.push("Import one with action=import and its id (the first column).".into());
    Ok(out.join("\n"))
}

/// "4k" or "4K" as 4; anything else is not a resolution.
fn kilo(text: &str) -> Option<i64> {
    let n = text.strip_suffix(['k', 'K'])?.parse().ok()?;
    (1..=32).contains(&n).then_some(n)
}

/// Picks the requested resolution, or the closest one the asset offers.
fn pick_resolution<'a>(
    levels: &'a serde_json::Map<String, Value>,
    wanted: &str,
) -> Option<(&'a String, &'a Value)> {
    let want = kilo(wanted)?;
    levels
        .iter()
        .filter_map(|level| Some((kilo(level.0)?, level)))
        .min_by_key(|(size, _)| (size - want).abs())
        .map(|(_, level)| level)
}

pub struct Fetched {
    pub kind: AssetKind,
    /// One line for the reply: where the asset came from, and its credit
    /// when the licence asks for one.
    pub summary: String,
    /// role -> local path
    pub files: Vec<(String, PathBuf)>,
}

/// Downloads everything needed for one asset into the cache.
pub fn fetch(id: &str, wanted: Option<&str>) -> anyhow::Result<Fetched> {
    valid_id(id, "Poly Haven id")?;
    let info = get_json(&format!("{API}/info/{id}"))
        .with_context(|| format!("no Poly Haven asset with id '{id}'; search first"))?;
    let kind = info
        .get("type")
        .and_then(|t| t.as_i64())
        .and_then(AssetKind::from_type)
        .ok_or_else(|| anyhow!("no Poly Haven asset with id '{id}'; search first"))?;
    if let Some(text) = wanted
        && kilo(text).is_none()
    {
        bail!("'{text}' is not a resolution: give 1k, 2k, 4k or 8k");
    }
    let files = get_json(&format!("{API}/files/{id}"))?;
    let root = app_dir().join("assets").join("polyhaven").join(id);
    let url_size = |v: &Value| -> Option<(String, Option<u64>)> {
        Some((
            v.get("url")?.as_str()?.to_string(),
            v.get("size").and_then(|s| s.as_u64()),
        ))
    };
    let file_name = |url: &str| url.rsplit('/').next().unwrap_or("file").to_string();
    let mut jobs: Vec<(String, String, PathBuf, Option<u64>)> = Vec::new();

    let resolution = match kind {
        AssetKind::Hdri => {
            let levels = files
                .get("hdri")
                .and_then(|h| h.as_object())
                .ok_or_else(|| anyhow!("asset has no HDRI files"))?;
            let (res, entry) = pick_resolution(levels, wanted.unwrap_or("2k"))
                .ok_or_else(|| anyhow!("asset has no usable resolution"))?;
            let (url, size) = entry
                .get("hdr")
                .or_else(|| entry.get("exr"))
                .and_then(url_size)
                .ok_or_else(|| anyhow!("asset has no HDR file"))?;
            jobs.push((
                "hdri".into(),
                url.clone(),
                root.join(res).join(file_name(&url)),
                size,
            ));
            res.clone()
        }
        AssetKind::Texture => {
            let mut res_used = String::new();
            for (key, role) in [
                ("Diffuse", "diffuse"),
                ("Rough", "rough"),
                ("nor_gl", "normal"),
                ("Displacement", "displacement"),
            ] {
                let Some(levels) = files.get(key).and_then(|m| m.as_object()) else {
                    continue;
                };
                let Some((res, entry)) = pick_resolution(levels, wanted.unwrap_or("2k")) else {
                    continue;
                };
                let Some((url, size)) = entry
                    .get("jpg")
                    .or_else(|| entry.get("png"))
                    .and_then(url_size)
                else {
                    continue;
                };
                jobs.push((
                    role.into(),
                    url.clone(),
                    root.join(res).join(file_name(&url)),
                    size,
                ));
                res_used = res.clone();
            }
            if !jobs.iter().any(|j| j.0 == "diffuse") {
                bail!("asset has no diffuse map");
            }
            res_used
        }
        AssetKind::Model => {
            let levels = files
                .get("gltf")
                .and_then(|g| g.as_object())
                .ok_or_else(|| anyhow!("asset has no glTF files"))?;
            let (res, entry) = pick_resolution(levels, wanted.unwrap_or("1k"))
                .ok_or_else(|| anyhow!("asset has no usable resolution"))?;
            let main = entry
                .get("gltf")
                .ok_or_else(|| anyhow!("asset has no glTF file"))?;
            let (url, size) = url_size(main).ok_or_else(|| anyhow!("asset has no glTF url"))?;
            let dir = root.join(res);
            jobs.push(("model".into(), url.clone(), dir.join(file_name(&url)), size));
            for (rel, f) in main
                .get("include")
                .and_then(|i| i.as_object())
                .into_iter()
                .flatten()
            {
                // Relative paths come from the API: keep them inside the cache directory.
                if rel
                    .split(['/', '\\'])
                    .any(|part| part == ".." || part.is_empty())
                    || Path::new(rel).is_absolute()
                {
                    continue;
                }
                if let Some((url, size)) = url_size(f) {
                    jobs.push((format!("include:{rel}"), url, dir.join(rel), size));
                }
            }
            res.clone()
        }
    };
    // A handful of files: fetch them side by side.
    let results: Vec<anyhow::Result<()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|(_, url, dest, size)| scope.spawn(move || download(url, dest, *size, &[])))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(anyhow!("download thread panicked")))
            })
            .collect()
    });
    for r in results {
        r?;
    }
    Ok(Fetched {
        kind,
        summary: format!("Poly Haven {id} at {resolution}."),
        files: jobs
            .into_iter()
            .map(|(role, _, path, _)| (role, path))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_keeps_only_unreserved_characters() {
        assert_eq!(encode("wooden chair"), "wooden%20chair");
        assert_eq!(encode("a/b?c&d=é"), "a%2Fb%3Fc%26d%3D%C3%A9");
        assert_eq!(encode("Shiba-Inu_2.0~"), "Shiba-Inu_2.0~");
    }

    #[test]
    fn ids_stay_plain() {
        assert!(valid_id("87aef8adf8bd4f3a9d0e2aabc912ee3d", "uid").is_ok());
        assert!(valid_id("brick_wall-02", "id").is_ok());
        for bad in ["", "../x", "a/b", "a b", "a.b"] {
            assert!(valid_id(bad, "id").is_err(), "{bad}");
        }
    }

    #[test]
    fn urls_lose_their_query_in_messages() {
        assert_eq!(
            redact("https://s3.example.com/a.glb?X-Amz-Signature=abc#x"),
            "https://s3.example.com/a.glb"
        );
        assert_eq!(
            host_of("https://Static.Poly.Pizza/a.glb").as_deref(),
            Some("static.poly.pizza")
        );
        assert_eq!(host_of("http://static.poly.pizza/a.glb"), None);
        assert_eq!(host_of("not a url"), None);
    }

    #[test]
    fn staging_names_never_repeat() {
        let p = Path::new("/cache/model.glb");
        let (a, b) = (unique(p, "part"), unique(p, "part"));
        assert_ne!(a, b);
        assert_eq!(a.parent(), p.parent());
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bmcp-assets-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn short_or_long_replies_are_refused() {
        let dir = scratch("body");
        let part = dir.join("x.part");
        assert!(write_body(&mut &b"12345"[..], &part, Some(5)).is_ok());
        let e = write_body(&mut &b"123"[..], &part, Some(5)).unwrap_err();
        assert!(e.to_string().contains("3 bytes where 5"), "{e}");
        assert!(write_body(&mut &b"123456"[..], &part, Some(5)).is_err());
        assert!(write_body(&mut &b"123"[..], &part, None).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn glb(json: &str) -> Vec<u8> {
        let mut chunk = json.as_bytes().to_vec();
        while !chunk.len().is_multiple_of(4) {
            chunk.push(b' ');
        }
        let mut out = b"glTF".to_vec();
        out.extend(2u32.to_le_bytes());
        out.extend((20 + chunk.len() as u32).to_le_bytes());
        out.extend((chunk.len() as u32).to_le_bytes());
        out.extend(0x4E4F_534Au32.to_le_bytes());
        out.extend(chunk);
        out
    }

    #[test]
    fn models_may_only_refer_to_files_in_their_folder() {
        let dir = scratch("refs");
        let model_dir = dir.join("model");
        std::fs::create_dir_all(model_dir.join("textures")).unwrap();
        std::fs::write(model_dir.join("scene.bin"), "b").unwrap();
        std::fs::write(model_dir.join("textures/base color.png"), "p").unwrap();
        std::fs::write(dir.join("secret.txt"), "s").unwrap();
        let check = |json: &str| {
            let gltf = model_dir.join("scene.gltf");
            std::fs::write(&gltf, json).unwrap();
            let as_gltf = check_model_refs(&gltf).map_err(|e| e.to_string());
            let glb_path = model_dir.join("scene.glb");
            std::fs::write(&glb_path, glb(json)).unwrap();
            let as_glb = check_model_refs(&glb_path).map_err(|e| e.to_string());
            assert_eq!(as_gltf.is_ok(), as_glb.is_ok(), "{as_gltf:?} {as_glb:?}");
            as_gltf
        };
        assert!(check(r#"{"buffers":[{"uri":"scene.bin"}],"images":[{"uri":"textures/base%20color.png"},{"uri":"data:image/png;base64,AA"},{"uri":"./textures/base%20color.png"},{"bufferView":0}]}"#).is_ok());
        for bad in [
            "../secret.txt",
            "%2E%2E/secret.txt",
            "/etc/passwd",
            "file:///etc/passwd",
            // Not base64, so Blender would open it as a path.
            "data:/../../secret.txt",
            "C:/Windows/win.ini",
            // A JSON-escaped backslash path.
            "textures\\\\..\\\\..\\\\secret.txt",
            "missing.png",
            "textures",
            "%ZZ",
        ] {
            let json = format!(r#"{{"images":[{{"uri":"{bad}"}}]}}"#);
            let e = check(&json).expect_err(&format!("{bad} was accepted"));
            assert!(!e.contains("not valid glTF"), "{bad}: {e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_glb_is_refused() {
        let dir = scratch("glb");
        let path = dir.join("bad.glb");
        std::fs::write(&path, b"glTF\x02\x00").unwrap();
        assert!(check_model_refs(&path).is_err());
        std::fs::write(&path, b"not a glb at all, long enough").unwrap();
        assert!(check_model_refs(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keys_never_show_in_debug_output() {
        let keys = AssetKeys {
            sketchfab: Some("secret-token".into()),
            polypizza: None,
        };
        let shown = format!("{keys:?}");
        assert!(!shown.contains("secret-token"), "{shown}");
        assert!(
            shown.contains("<redacted>") && shown.contains("none"),
            "{shown}"
        );
    }
}

#[cfg(test)]
#[test]
fn a_resolution_is_read_in_either_case_and_nothing_else_is_one() {
    assert_eq!(kilo("4k"), Some(4));
    assert_eq!(kilo("8K"), Some(8));
    for bad in ["4096", "high", "k", "0k", "-1k", ""] {
        assert_eq!(kilo(bad), None, "{bad}");
    }
}
