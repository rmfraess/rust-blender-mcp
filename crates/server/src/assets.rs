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
/// only ever sent to the host it was meant for. Also for requests that must
/// not be answered by another host.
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

/// What a Poly Haven texture search can ask for beyond words.
#[derive(Debug, Clone, Copy, Default)]
pub struct TextureOptions {
    /// Bounds on the width in metres, both inclusive.
    pub min_width: Option<f64>,
    pub max_width: Option<f64>,
    /// Add one picture of the first hits' thumbnails.
    pub sheet: bool,
}

impl TextureOptions {
    pub fn asked(&self) -> bool {
        self.min_width.is_some() || self.max_width.is_some() || self.sheet
    }

    fn check(&self) -> anyhow::Result<()> {
        for (name, value) in [("min_width", self.min_width), ("max_width", self.max_width)] {
            if let Some(v) = value
                && !(v.is_finite() && v >= 0.0)
            {
                bail!("{name} must be a width in metres, 0 or more, not {v}");
            }
        }
        if let (Some(min), Some(max)) = (self.min_width, self.max_width)
            && min > max
        {
            bail!("min_width {min} is larger than max_width {max}");
        }
        Ok(())
    }
}

/// Width and height in metres, to the millimetre, from the `dimensions` Poly
/// Haven gives in millimetres. The rounding takes off float noise such as
/// 1299.996, so what is printed is also what the width bounds compare.
fn dimensions(asset: &Value) -> Option<[f64; 2]> {
    let [width, height] = asset.get("dimensions")?.as_array()?.as_slice() else {
        return None;
    };
    let metres = |v: &Value| {
        let mm = v.as_f64()?.round();
        (mm.is_finite() && mm >= 1.0).then_some(mm / 1000.0)
    };
    Some([metres(width)?, metres(height)?])
}

/// Metres without trailing zeros: 80, 1.3, 0.265.
fn metres(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn size_text(size: Option<[f64; 2]>) -> String {
    match size {
        Some([w, h]) => format!("{} x {} m", metres(w), metres(h)),
        None => "size unknown".into(),
    }
}

/// An asset on a line of a search reply.
struct Hit {
    id: String,
    size: Option<[f64; 2]>,
    thumbnail: Option<String>,
}

/// The reply for one kind's asset list, one line per match and the most
/// downloaded first, with the assets on those lines in the same order.
fn matches(
    kind: AssetKind,
    list: &Value,
    query: &str,
    limit: usize,
    options: TextureOptions,
) -> anyhow::Result<(String, Vec<Hit>)> {
    let assets = list
        .as_object()
        .ok_or_else(|| anyhow!("unexpected reply from Poly Haven"))?;
    let tokens: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect();
    let texture = kind == AssetKind::Texture;
    let mut hits: Vec<(i64, Hit, String)> = Vec::new();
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
            let hit = Hit {
                id: id.clone(),
                size: texture.then(|| dimensions(a)).flatten(),
                thumbnail: a
                    .get("thumbnail_url")
                    .and_then(Value::as_str)
                    .map(String::from),
            };
            let size = if texture {
                format!("{} | ", size_text(hit.size))
            } else {
                String::new()
            };
            let columns = format!("{size}{name} | {cats} | {tags_short}");
            hits.push((downloads, hit, columns));
        }
    }
    if hits.is_empty() {
        let text = format!(
            "No Poly Haven {} match '{query}'. Try fewer or broader words.",
            kind.list_name()
        );
        return Ok((text, Vec::new()));
    }

    // Before the limit, so that a hit left out does not take a place.
    let matched = hits.len();
    let mut unknown = 0;
    if options.min_width.is_some() || options.max_width.is_some() {
        let min = options.min_width.unwrap_or(0.0);
        let max = options.max_width.unwrap_or(f64::INFINITY);
        hits.retain(|(_, hit, _)| match hit.size {
            Some([width, _]) => (min..=max).contains(&width),
            None => {
                unknown += 1;
                false
            }
        });
    }
    let unknown =
        (unknown > 0).then(|| format!("{unknown} of unknown size left out by the width filter."));
    if hits.is_empty() {
        let range = match (options.min_width, options.max_width) {
            (Some(min), Some(max)) => format!("from {min} to {max} m"),
            (Some(min), None) => format!("of at least {min} m"),
            (None, max) => format!("of at most {} m", max.unwrap_or_default()),
        };
        let mut text = format!(
            "Poly Haven textures matching '{query}': {matched}, none with a width {range}. Widen min_width or max_width."
        );
        if let Some(note) = unknown {
            text.push('\n');
            text.push_str(&note);
        }
        return Ok((text, Vec::new()));
    }

    hits.sort_by_key(|a| std::cmp::Reverse(a.0));
    let total = hits.len();
    let mut out = Vec::new();
    let mut shown = Vec::new();
    for (i, (_, hit, columns)) in hits.into_iter().take(limit).enumerate() {
        // The numbers are what the cells of the sheet carry. The id stays
        // the first column.
        let number = if options.sheet {
            format!("{} | ", i + 1)
        } else {
            String::new()
        };
        out.push(format!("{} | {number}{columns}", hit.id));
        shown.push(hit);
    }
    if total > limit {
        out.push(format!("... {} more; refine the query.", total - limit));
    }
    out.extend(unknown);
    out.push("Import one with action=import and its id (the first column).".into());
    Ok((out.join("\n"), shown))
}

const THUMBNAIL_HOST: &str = "cdn.polyhaven.com";
const THUMBNAIL_MAX: u64 = 2 << 20;
/// The agents' own timeout is meant for large downloads.
const THUMBNAIL_TIMEOUT: Duration = Duration::from_secs(20);
const SHEET_TILES: usize = 16;
/// Sides of a picture the sheet takes; 256 px is asked for. The download cap
/// does not bound what one decodes to. A narrower cell would cut the longest
/// label, and 4 x 4 larger ones would be shrunk until it is cut too.
const THUMBNAIL_SIDES: std::ops::RangeInclusive<u32> = 224..=400;

/// A thumbnail link asking for JPEG, which this build can decode; None
/// unless it is an https link to Poly Haven's CDN.
fn jpeg_thumbnail(url: &str) -> Option<String> {
    if host_of(url).as_deref() != Some(THUMBNAIL_HOST) {
        return None;
    }
    let url = url.split('#').next()?;
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let mut params: Vec<&str> = query
        .split('&')
        .filter(|p| !p.is_empty() && p.split('=').next() != Some("format"))
        .collect();
    params.push("format=jpeg");
    Some(format!("{base}?{}", params.join("&")))
}

/// One thumbnail, held in memory.
fn thumbnail(url: &str) -> anyhow::Result<Vec<u8>> {
    // No redirects: the picture comes from the CDN or not at all.
    let mut response = auth_agent()
        .get(url)
        .config()
        .timeout_global(Some(THUMBNAIL_TIMEOUT))
        .build()
        .call()?;
    if !response.status().is_success() {
        bail!("answered {}", response.status());
    }
    Ok(response
        .body_mut()
        .with_config()
        .limit(THUMBNAIL_MAX)
        .read_to_vec()?)
}

/// The labelled tiles of the hits whose picture could be had, each under its
/// line number, and the ids of those without one.
fn labelled_tiles<'a>(
    hits: &'a [Hit],
    fetch: &(dyn Fn(&str) -> anyhow::Result<Vec<u8>> + Sync),
) -> (Vec<(String, Vec<u8>)>, Vec<&'a str>) {
    let load = |hit: &Hit| -> Option<Vec<u8>> {
        let bytes = fetch(&jpeg_thumbnail(hit.thumbnail.as_deref()?)?).ok()?;
        // The size from the header, before anything is decoded.
        let (width, height) = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .ok()?
            .into_dimensions()
            .ok()?;
        if !THUMBNAIL_SIDES.contains(&width) || !THUMBNAIL_SIDES.contains(&height) {
            return None;
        }
        // One picture that does not decode would fail the whole sheet.
        image::load_from_memory(&bytes).ok()?;
        Some(bytes)
    };
    let mut pictures = Vec::with_capacity(hits.len());
    // Side by side, but not all at once.
    for group in hits.chunks(8) {
        std::thread::scope(|scope| {
            let handles: Vec<_> = group.iter().map(|hit| scope.spawn(|| load(hit))).collect();
            pictures.extend(handles.into_iter().map(|h| h.join().ok().flatten()));
        });
    }
    let mut tiles = Vec::new();
    let mut failed = Vec::new();
    for (i, (hit, picture)) in hits.iter().zip(pictures).enumerate() {
        let Some(bytes) = picture else {
            failed.push(hit.id.as_str());
            continue;
        };
        // Short: a label is cut at about 20 characters.
        let size = match hit.size {
            Some([w, h]) => format!("{}x{}m", metres(w), metres(h)),
            None => size_text(None),
        };
        tiles.push((format!("{}: {size}", i + 1), bytes));
    }
    (tiles, failed)
}

/// Adds the sheet of the first hits' thumbnails to a search reply. A picture
/// that cannot be had is left out and its asset named: the search does not
/// fail for it.
fn with_sheet(
    mut text: String,
    hits: &[Hit],
    fetch: &(dyn Fn(&str) -> anyhow::Result<Vec<u8>> + Sync),
) -> (String, Option<Vec<u8>>) {
    let (tiles, failed) = labelled_tiles(&hits[..hits.len().min(SHEET_TILES)], fetch);
    let failed = (!failed.is_empty()).then(|| failed.join(", "));
    if tiles.is_empty() {
        text.push_str(&format!(
            "\nNo sheet: no thumbnail could be loaded ({}).",
            failed.unwrap_or_default()
        ));
        return (text, None);
    }
    // Room for 4 x 4 thumbnails of 256 px at full size.
    let sheet = match crate::images::contact_sheet(&tiles, 2048) {
        Ok(sheet) => sheet,
        Err(e) => {
            text.push_str(&format!("\nNo sheet: {e:#}."));
            return (text, None);
        }
    };
    text.push_str("\nSheet pictures from Poly Haven (polyhaven.com); each is labelled with its line number and size.");
    if hits.len() > SHEET_TILES {
        text.push_str(&format!(
            " The sheet shows the first {SHEET_TILES} of the {} lines.",
            hits.len()
        ));
    }
    if let Some(ids) = failed {
        text.push_str(&format!(
            "\nNot in the sheet, the thumbnail could not be loaded: {ids}."
        ));
    }
    (text, Some(sheet))
}

fn asset_list(kind: AssetKind) -> anyhow::Result<Value> {
    static CACHE: Mutex<Vec<(AssetKind, Value)>> = Mutex::new(Vec::new());
    let cached = CACHE
        .lock()
        .unwrap()
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, v)| v.clone());
    Ok(match cached {
        Some(v) => v,
        None => {
            let v = get_json(&format!("{API}/assets?t={}", kind.list_name()))?;
            CACHE.lock().unwrap().push((kind, v.clone()));
            v
        }
    })
}

/// The reply text, and the JPEG sheet when one was asked for and could be
/// made.
pub fn search(
    kind: AssetKind,
    query: &str,
    limit: usize,
    options: TextureOptions,
) -> anyhow::Result<(String, Option<Vec<u8>>)> {
    options.check()?;
    let (text, hits) = matches(kind, &asset_list(kind)?, query, limit, options)?;
    Ok(if options.sheet && !hits.is_empty() {
        with_sheet(text, &hits, &thumbnail)
    } else {
        (text, None)
    })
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

/// The import reply's line. A texture's real size comes with it.
fn summary(kind: AssetKind, id: &str, resolution: &str, info: &Value) -> String {
    let size = match kind {
        AssetKind::Texture => format!(", {}", size_text(dimensions(info))),
        _ => String::new(),
    };
    format!("Poly Haven {id} at {resolution}{size}.")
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
        summary: summary(kind, id, &resolution, &info),
        files: jobs
            .into_iter()
            .map(|(role, _, path, _)| (role, path))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A texture list as the API gives it: sizes in millimetres. The first
    /// is the most downloaded.
    fn textures(sizes: &[(&str, Value)]) -> Value {
        let list = sizes.iter().enumerate().map(|(i, (id, size))| {
            let asset = json!({
                "name": id,
                "tags": ["mud"],
                "download_count": 1000 - i as i64,
                "dimensions": size,
                "thumbnail_url": format!("https://cdn.polyhaven.com/t/{id}.png?width=256&format=webp&v=1"),
            });
            (id.to_string(), asset)
        });
        Value::Object(list.collect())
    }

    fn widths(min_width: Option<f64>, max_width: Option<f64>) -> TextureOptions {
        TextureOptions {
            min_width,
            max_width,
            sheet: false,
        }
    }

    fn ids(hits: &[Hit]) -> Vec<&str> {
        hits.iter().map(|h| h.id.as_str()).collect()
    }

    #[test]
    fn sizes_are_given_in_metres_and_never_as_zero() {
        let size =
            |dimensions: Value| size_text(super::dimensions(&json!({"dimensions": dimensions})));
        assert_eq!(
            size(json!([1299.996018409729, 1299.996018409729])),
            "1.3 x 1.3 m"
        );
        assert_eq!(size(json!([80000, 80000.20599365234])), "80 x 80 m");
        assert_eq!(size(json!([1000, 500])), "1 x 0.5 m");
        assert_eq!(
            size(json!([100.00000149011612, 99.99999403953552])),
            "0.1 x 0.1 m"
        );
        assert_eq!(size(json!([252.9498182468769, 4])), "0.253 x 0.004 m");
        for bad in [
            json!(null),
            json!("1000 x 1000"),
            json!([]),
            json!([1000]),
            json!([1000, 1000, 1000]),
            json!([1000, "1000"]),
            json!([0, 1000]),
            json!([1000, -5]),
            json!([0.2, 1000]),
        ] {
            assert_eq!(size(bad.clone()), "size unknown", "{bad}");
        }
        assert_eq!(size_text(super::dimensions(&json!({}))), "size unknown");
    }

    #[test]
    fn texture_lines_carry_the_size_and_other_kinds_do_not() {
        let list = textures(&[("a", json!([2000, 1000]))]);
        let (text, _) = matches(AssetKind::Texture, &list, "mud", 20, Default::default()).unwrap();
        assert_eq!(
            text,
            "a | 2 x 1 m | a |  | mud\nImport one with action=import and its id (the first column)."
        );
        for kind in [AssetKind::Hdri, AssetKind::Model] {
            let (text, _) = matches(kind, &list, "mud", 20, Default::default()).unwrap();
            assert_eq!(
                text,
                "a | a |  | mud\nImport one with action=import and its id (the first column)."
            );
        }
    }

    #[test]
    fn widths_are_filtered_before_the_limit_and_bounds_are_inclusive() {
        let list = textures(&[
            ("wide", json!([80000, 80000])),
            ("noisy", json!([1299.996018409729, 1299.996018409729])),
            ("over", json!([1300.00002, 4000])),
            ("small", json!([500, 9000])),
        ]);
        let find =
            |options, limit| matches(AssetKind::Texture, &list, "mud", limit, options).unwrap();
        let (text, hits) = find(widths(None, Some(3.0)), 2);
        assert_eq!(ids(&hits), ["noisy", "over"], "{text}");
        assert!(text.contains("... 1 more"), "{text}");
        let (_, hits) = find(widths(Some(1.3), Some(1.3)), 20);
        assert_eq!(ids(&hits), ["noisy", "over"]);
        let (_, hits) = find(widths(Some(1.3), None), 20);
        assert_eq!(ids(&hits), ["wide", "noisy", "over"]);
        let (_, hits) = find(widths(None, Some(1.299)), 20);
        assert_eq!(ids(&hits), ["small"], "the first dimension only");
        let (_, hits) = find(widths(None, Some(1.2999995)), 20);
        assert_eq!(ids(&hits), ["small"], "a bound just under 1.3 m");
    }

    #[test]
    fn unknown_sizes_are_left_out_of_a_filter_and_counted() {
        let list = textures(&[
            ("none", json!(null)),
            ("zero", json!([0, 0])),
            ("known", json!([2000, 2000])),
        ]);
        let find = |options| matches(AssetKind::Texture, &list, "mud", 20, options).unwrap();
        let (text, hits) = find(widths(None, Some(3.0)));
        assert_eq!(ids(&hits), ["known"]);
        assert!(text.contains("2 of unknown size left out"), "{text}");
        let (text, hits) = find(Default::default());
        assert_eq!(hits.len(), 3);
        assert!(text.contains("none | size unknown |"), "{text}");
        assert!(!text.contains("left out"), "{text}");

        let (text, hits) = find(widths(Some(5.0), Some(9.0)));
        assert!(hits.is_empty());
        assert!(
            text.starts_with(
                "Poly Haven textures matching 'mud': 3, none with a width from 5 to 9 m."
            ),
            "{text}"
        );
        assert!(text.contains("2 of unknown size left out"), "{text}");
        assert!(!text.contains("No Poly Haven"), "{text}");
        let (text, _) = matches(
            AssetKind::Texture,
            &list,
            "brick",
            20,
            widths(None, Some(3.0)),
        )
        .unwrap();
        assert!(
            text.starts_with("No Poly Haven textures match 'brick'"),
            "{text}"
        );
    }

    #[test]
    fn bad_width_bounds_are_refused() {
        for (min, max, wanted) in [
            (Some(-1.0), None, "min_width must be"),
            (None, Some(-0.5), "max_width must be"),
            (Some(f64::NAN), None, "min_width must be"),
            (None, Some(f64::INFINITY), "max_width must be"),
            (
                Some(2.0),
                Some(1.0),
                "min_width 2 is larger than max_width 1",
            ),
        ] {
            let e = widths(min, max).check().unwrap_err().to_string();
            assert!(e.contains(wanted), "{e}");
        }
        assert!(widths(Some(0.0), Some(0.0)).check().is_ok());
    }

    #[test]
    fn thumbnails_are_asked_for_as_jpeg_from_the_cdn_only() {
        let base = "https://cdn.polyhaven.com/t/a.png";
        for (given, wanted) in [
            (
                "?width=256&height=256&format=webp&v=bd",
                "?width=256&height=256&v=bd&format=jpeg",
            ),
            ("?format=webp&width=256", "?width=256&format=jpeg"),
            ("?width=256", "?width=256&format=jpeg"),
            ("", "?format=jpeg"),
            ("?v=1#x", "?v=1&format=jpeg"),
        ] {
            assert_eq!(
                jpeg_thumbnail(&format!("{base}{given}")),
                Some(format!("{base}{wanted}"))
            );
        }
        for bad in [
            "http://cdn.polyhaven.com/a.png",
            "https://example.com/a.png",
            "https://cdn.polyhaven.com.example.com/a.png",
            "https://cdn.polyhaven.com@example.com/a.png",
            "https://example.com/?u=https://cdn.polyhaven.com/a.png",
            "cdn.polyhaven.com/a.png",
        ] {
            assert_eq!(jpeg_thumbnail(bad), None, "{bad}");
        }
    }

    fn picture() -> Vec<u8> {
        let grey = image::RgbImage::from_pixel(256, 256, image::Rgb([90, 90, 90]));
        crate::images::to_png(&grey).unwrap()
    }

    fn sheet_search(count: usize) -> (String, Vec<Hit>) {
        let names: Vec<String> = (1..=count).map(|i| format!("mud_{i}")).collect();
        let sizes: Vec<(&str, Value)> = names
            .iter()
            .map(|n| (n.as_str(), json!([1000, 500])))
            .collect();
        let options = TextureOptions {
            sheet: true,
            ..Default::default()
        };
        matches(AssetKind::Texture, &textures(&sizes), "mud", 100, options).unwrap()
    }

    /// Columns and rows of 260 x 282 cells, read back from the sheet's size.
    fn cells(jpeg: &[u8]) -> (u32, u32) {
        let sheet = image::load_from_memory(jpeg).unwrap();
        ((sheet.width() - 4) / 260, (sheet.height() - 4) / 282)
    }

    #[test]
    fn a_picture_that_fails_is_named_and_the_others_keep_their_numbers() {
        let (text, hits) = sheet_search(6);
        assert!(text.starts_with("mud_1 | 1 | 1 x 0.5 m |"), "{text}");
        assert!(text.contains("\nmud_6 | 6 |"), "{text}");
        assert!(text.ends_with("(the first column)."), "{text}");
        let fetch = |url: &str| {
            assert!(url.ends_with("format=jpeg"), "{url}");
            if url.contains("/mud_2.") {
                bail!("unreachable");
            }
            if url.contains("/mud_4.") {
                return Ok(b"not a picture".to_vec());
            }
            Ok(picture())
        };
        let (out, sheet) = with_sheet(text.clone(), &hits, &fetch);
        assert!(out.starts_with(&text), "{out}");
        assert!(out.contains("Poly Haven (polyhaven.com)"), "{out}");
        assert!(out.ends_with("could not be loaded: mud_2, mud_4."), "{out}");
        assert!(!out.contains("first 16"), "{out}");
        // Four pictures lie on two rows of two.
        assert_eq!(cells(&sheet.unwrap()), (2, 2));
    }

    fn png(width: u32, height: u32, grey: u8) -> Vec<u8> {
        let flat = image::RgbImage::from_pixel(width, height, image::Rgb([grey; 3]));
        crate::images::to_png(&flat).unwrap()
    }

    /// The number in the id a thumbnail link of `textures` names.
    fn mud_number(url: &str) -> usize {
        let (_, name) = url.split_once("/mud_").unwrap();
        name.split_once('.').unwrap().0.parse().unwrap()
    }

    #[test]
    fn a_tile_keeps_the_line_number_size_and_picture_of_its_hit() {
        let list = textures(&[
            ("mud_1", json!([1000, 500])),
            ("mud_2", json!([2000, 2000])),
            ("mud_3", json!([1300, 1300])),
            ("mud_4", json!([3000, 3000])),
            ("mud_5", json!([80000, 80000])),
            ("mud_6", json!(null)),
        ]);
        let (_, hits) = matches(AssetKind::Texture, &list, "mud", 20, Default::default()).unwrap();
        let own = |n: usize| png(256, 256, 10 * n as u8);
        let (tiles, failed) = labelled_tiles(&hits, &|url| match mud_number(url) {
            2 | 4 => bail!("unreachable"),
            n => Ok(own(n)),
        });
        assert_eq!(failed, ["mud_2", "mud_4"]);
        let wanted = [
            ("1: 1x0.5m", own(1)),
            ("3: 1.3x1.3m", own(3)),
            ("5: 80x80m", own(5)),
            ("6: size unknown", own(6)),
        ]
        .map(|(label, picture)| (label.to_string(), picture));
        assert_eq!(tiles, wanted);
    }

    #[test]
    fn pictures_too_large_or_too_small_for_the_sheet_are_left_out() {
        let sides = [
            (401, 256),
            (256, 401),
            (223, 256),
            (256, 223),
            (400, 400),
            (224, 224),
        ];
        let (text, hits) = sheet_search(sides.len());
        let fetch = |url: &str| {
            let (width, height) = sides[mud_number(url) - 1];
            Ok(png(width, height, 90))
        };
        let (tiles, failed) = labelled_tiles(&hits, &fetch);
        assert_eq!(failed, ["mud_1", "mud_2", "mud_3", "mud_4"]);
        let labels: Vec<&str> = tiles.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, ["5: 1x0.5m", "6: 1x0.5m"]);
        let (out, sheet) = with_sheet(text, &hits, &fetch);
        assert!(
            out.ends_with("could not be loaded: mud_1, mud_2, mud_3, mud_4."),
            "{out}"
        );
        assert!(sheet.is_some());

        // The narrowest cells with the highest pictures are not shrunk: 224 px
        // hold 18 characters, such as "16: 12.657x12.656m".
        let (text, hits) = sheet_search(16);
        let (_, sheet) = with_sheet(text, &hits, &|_| Ok(png(224, 400, 90)));
        let sheet = image::load_from_memory(&sheet.unwrap()).unwrap();
        assert_eq!(sheet.width(), 4 * (224 + 4) + 4);
    }

    #[test]
    fn without_any_picture_the_text_still_comes() {
        let (text, hits) = sheet_search(3);
        let (out, sheet) = with_sheet(text.clone(), &hits, &|_| bail!("offline"));
        assert!(sheet.is_none());
        assert!(out.starts_with(&text), "{out}");
        assert!(
            out.ends_with("No sheet: no thumbnail could be loaded (mud_1, mud_2, mud_3)."),
            "{out}"
        );
    }

    #[test]
    fn a_sheet_holds_the_first_sixteen_hits() {
        let (text, hits) = sheet_search(19);
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let (out, sheet) = with_sheet(text, &hits, &|url| {
            assert!(!url.contains("/mud_17."), "{url}");
            asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(picture())
        });
        assert_eq!(asked.into_inner(), 16);
        assert!(
            out.contains("The sheet shows the first 16 of the 19 lines."),
            "{out}"
        );
        // Sixteen thumbnails of 256 px are not shrunk.
        let sheet = sheet.unwrap();
        assert_eq!(cells(&sheet), (4, 4));
        assert_eq!(
            image::load_from_memory(&sheet).unwrap().width(),
            4 * 260 + 4
        );
    }

    #[test]
    fn the_import_line_gives_a_textures_real_size() {
        let info = json!({"dimensions": [1299.996018409729, 1299.996018409729]});
        assert_eq!(
            summary(AssetKind::Texture, "brown_mud", "2k", &info),
            "Poly Haven brown_mud at 2k, 1.3 x 1.3 m."
        );
        assert_eq!(
            summary(AssetKind::Texture, "x", "1k", &json!({})),
            "Poly Haven x at 1k, size unknown."
        );
        assert_eq!(
            summary(AssetKind::Model, "chair", "1k", &info),
            "Poly Haven chair at 1k."
        );
    }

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
