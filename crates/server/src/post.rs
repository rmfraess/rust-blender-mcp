//! render action=post: post-processing of saved images. A background Blender
//! runs the compositor (OIDN denoise, glare, lens dispersion, sharpening) and
//! its colour management (view transform, look, exposure, gamma); numpy in it
//! adds the vignette and the exposure variants. The server checks the
//! arguments, expands globs, applies a .cube LUT to the display images, and
//! reports each output with its size and sha256, and for a PNG the sha256
//! of its decoded pixels.

use anyhow::{Context, bail, ensure};
use bmcp_proto::{PostEffects, RenderArgs};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const WORKER: &str = include_str!("post_worker.py");
/// A .cube table is text; 128 MiB is a 128-point 3D LUT with room to spare.
const MAX_LUT_BYTES: u64 = 128 << 20;
/// A post-processing Blender that runs longer than this is hung.
const WORKER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const FORMATS: [&str; 3] = ["exr", "png", "jpg"];
const GLARES: [&str; 5] = ["fog_glow", "streaks", "bloom", "ghosts", "simple_star"];
const PREFILTERS: [&str; 3] = ["none", "fast", "accurate"];
/// Inputs holding scene-linear light; anything else is a display image.
const LINEAR: [&str; 2] = ["exr", "hdr"];
/// Extensions that mark a denoise guide as a file rather than a pass name.
const IMAGE_EXTENSIONS: [&str; 9] = [
    "exr", "hdr", "png", "jpg", "jpeg", "tif", "tiff", "webp", "bmp",
];
const MAX_EXPOSURES: usize = 16;
/// Blender's view exposure range.
const MAX_EV: f32 = 32.0;
const SHEET_TILES: usize = 64;
const SHEET_SIDE: u32 = 2048;

static NEXT: AtomicU64 = AtomicU64::new(1);

/// The checked options of one call, shared by every input.
#[derive(Debug)]
pub struct Options {
    denoise: bool,
    albedo: Option<String>,
    normal: Option<String>,
    prefilter: &'static str,
    effects: Map<String, Value>,
    view_transform: Option<String>,
    look: Option<String>,
    exposure: f32,
    gamma: f32,
    lut: Option<(PathBuf, Lut)>,
    exposures: Option<Vec<f32>>,
    format: Option<&'static str>,
    /// view_transform, look, gamma or lut asked for: the result is a display image.
    display: bool,
    suffix: String,
    output_dir: Option<PathBuf>,
}

fn pick(value: &str, field: &str, valid: &'static [&'static str]) -> anyhow::Result<&'static str> {
    let v = value.trim().to_ascii_lowercase();
    valid
        .iter()
        .copied()
        .find(|k| *k == v)
        .with_context(|| format!("unknown {field} '{value}' ({})", valid.join(", ")))
}

fn unit(v: Option<f32>, field: &str) -> anyhow::Result<Option<f32>> {
    if let Some(x) = v {
        ensure!(
            x.is_finite() && (0.0..=1.0).contains(&x),
            "{field} must be within 0..1, got {x}"
        );
    }
    Ok(v)
}

fn effects(fx: &PostEffects) -> anyhow::Result<Map<String, Value>> {
    let mut out = Map::new();
    let glare = fx
        .glare
        .as_deref()
        .map(|g| pick(g, "glare", &GLARES))
        .transpose()?;
    if glare.is_none() && (fx.threshold.is_some() || fx.strength.is_some()) {
        bail!("effects.threshold and effects.strength need effects.glare");
    }
    if let Some(g) = glare {
        out.insert("glare".into(), json!(g));
        if let Some(t) = fx.threshold {
            ensure!(
                t.is_finite() && t >= 0.0,
                "effects.threshold must be 0 or more, got {t}"
            );
            out.insert("threshold".into(), json!(t));
        }
        if let Some(s) = unit(fx.strength, "effects.strength")? {
            out.insert("strength".into(), json!(s));
        }
    }
    for (key, v) in [
        ("dispersion", fx.dispersion),
        ("sharpen", fx.sharpen),
        ("vignette", fx.vignette),
    ] {
        if let Some(x) = unit(v, &format!("effects.{key}"))?.filter(|x| *x > 0.0) {
            out.insert(key.into(), json!(x));
        }
    }
    if let Some(r) = unit(fx.roundness, "effects.roundness")? {
        ensure!(
            fx.vignette.is_some(),
            "effects.roundness shapes the vignette: give effects.vignette too"
        );
        out.insert("roundness".into(), json!(r));
    }
    Ok(out)
}

/// Checks everything but the files.
pub fn options(a: &RenderArgs) -> anyhow::Result<Options> {
    let denoise = a.denoise.unwrap_or(false);
    if !denoise && (a.albedo.is_some() || a.normal.is_some() || a.prefilter.is_some()) {
        bail!("albedo, normal and prefilter only apply with denoise=true");
    }
    let prefilter = match &a.prefilter {
        Some(p) => pick(p, "prefilter", &PREFILTERS)?,
        None => "accurate",
    };
    let effects = match &a.effects {
        Some(fx) => effects(fx)?,
        None => Map::new(),
    };
    let format = a
        .file_format
        .as_deref()
        .map(|f| match f.trim().to_ascii_lowercase().as_str() {
            "jpeg" => Ok("jpg"),
            other => pick(other, "file_format", &FORMATS),
        })
        .transpose()?;
    ensure!(
        a.color_depth.is_none(),
        "color_depth does not apply to post: png is 16-bit, jpeg 8-bit and exr half float"
    );
    let exposure = a.exposure.unwrap_or(0.0);
    ensure!(
        exposure.is_finite() && exposure.abs() <= MAX_EV,
        "exposure must be within -{MAX_EV}..{MAX_EV} EV, got {exposure}"
    );
    let gamma = a.gamma.unwrap_or(1.0);
    ensure!(
        gamma.is_finite() && gamma > 0.0 && gamma <= 5.0,
        "gamma must be within 0..5 (above 0), got {gamma}"
    );
    // Shared with action=run; empty means a single output.
    let exposures: Option<Vec<f32>> =
        (!a.exposures.is_empty()).then(|| a.exposures.iter().map(|e| *e as f32).collect());
    if let Some(evs) = &exposures {
        ensure!(
            evs.len() <= MAX_EXPOSURES,
            "exposures takes at most {MAX_EXPOSURES} EV offsets, got {}",
            evs.len()
        );
        let mut labels = HashSet::new();
        for ev in evs {
            ensure!(
                ev.is_finite() && (exposure + ev).abs() <= MAX_EV,
                "exposure + each exposures offset must stay within -{MAX_EV}..{MAX_EV} EV, got {ev}"
            );
            ensure!(labels.insert(ev_label(*ev)), "exposures lists {ev} twice");
        }
    }
    let display_only = [
        ("view_transform", a.view_transform.is_some()),
        ("look", a.look.is_some()),
        ("gamma", a.gamma.is_some()),
        ("lut", a.lut.is_some()),
    ];
    if format == Some("exr")
        && let Some((name, _)) = display_only.iter().find(|(_, set)| *set)
    {
        bail!(
            "{name} shapes a display image, but exr output keeps scene-linear light: use file_format png or jpeg, or leave {name} out"
        );
    }
    let lut = match &a.lut {
        Some(p) => {
            let path = absolute(Path::new(p))?;
            let len = std::fs::metadata(&path)
                .with_context(|| format!("reading the LUT {}", path.display()))?
                .len();
            ensure!(
                len <= MAX_LUT_BYTES,
                "the LUT {} is {} MiB: over the {} MiB limit",
                path.display(),
                len >> 20,
                MAX_LUT_BYTES >> 20
            );
            let bytes = std::fs::read(&path)
                .with_context(|| format!("reading the LUT {}", path.display()))?;
            // Tools write titles in any encoding and some start with a BOM.
            let text = String::from_utf8_lossy(&bytes);
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            let lut = Lut::parse(text).with_context(|| format!("LUT {}", path.display()))?;
            Some((path, lut))
        }
        None => None,
    };
    let suffix = a.suffix.clone().unwrap_or_else(|| "_post".into());
    ensure!(
        !suffix.contains(['/', '\\']) && suffix != "." && suffix != "..",
        "suffix '{suffix}' must not contain a path separator: use output_dir for another folder"
    );
    let busy = denoise
        || !effects.is_empty()
        || a.exposure.is_some()
        || exposures.is_some()
        || display_only.iter().any(|(_, set)| *set)
        || format.is_some();
    ensure!(
        busy,
        "post has nothing to do: give denoise, effects, view_transform, look, exposure, gamma, exposures, lut or file_format"
    );
    Ok(Options {
        denoise,
        albedo: a.albedo.clone(),
        normal: a.normal.clone(),
        prefilter,
        effects,
        view_transform: a.view_transform.clone(),
        look: a.look.clone(),
        exposure,
        gamma,
        lut,
        exposures,
        format,
        display: display_only.iter().any(|(_, set)| *set),
        suffix,
        output_dir: a
            .output_dir
            .as_deref()
            .map(Path::new)
            .map(absolute)
            .transpose()?,
    })
}

/// Fields that only action=post reads: set with another action they would
/// be ignored without a word.
pub fn stray_fields(a: &RenderArgs) -> Vec<&'static str> {
    [
        ("files", a.files.is_some()),
        ("output_dir", a.output_dir.is_some()),
        ("suffix", a.suffix.is_some()),
        ("albedo", a.albedo.is_some()),
        ("normal", a.normal.is_some()),
        ("prefilter", a.prefilter.is_some()),
        ("look", a.look.is_some()),
        ("gamma", a.gamma.is_some()),
        ("lut", a.lut.is_some()),
        ("effects", a.effects.is_some()),
        ("sheet", a.sheet),
    ]
    .into_iter()
    .filter_map(|(name, set)| set.then_some(name))
    .collect()
}

fn absolute(p: &Path) -> anyhow::Result<PathBuf> {
    std::path::absolute(p).with_context(|| format!("resolving {}", p.display()))
}

/// `*` matches any run of characters, `?` one character.
pub fn wildcard(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut i, mut j) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while j < n.len() {
        if i < p.len() && (p[i] == '?' || p[i] == n[j]) {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == '*' {
            star = Some((i, j));
            i += 1;
        } else if let Some((si, sj)) = star {
            i = si + 1;
            j = sj + 1;
            star = Some((si, sj + 1));
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

/// The input files, in the order given; each glob sorted by name. The flag
/// marks files named explicitly.
pub fn expand(patterns: &[String]) -> anyhow::Result<Vec<(PathBuf, bool)>> {
    ensure!(
        !patterns.is_empty(),
        "post needs files: image paths or globs"
    );
    let mut out: Vec<(PathBuf, bool)> = Vec::new();
    let mut seen = HashSet::new();
    for pattern in patterns {
        let path = absolute(Path::new(pattern.trim()))?;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dir = path.parent().unwrap_or(Path::new("/"));
        ensure!(
            !dir.to_string_lossy().contains(['*', '?']),
            "globs match file names only, not folders: {pattern}"
        );
        if !name.contains(['*', '?']) {
            ensure!(path.is_file(), "no file at {}", path.display());
            if seen.insert(path.clone()) {
                out.push((path, true));
            }
            continue;
        }
        let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .is_some_and(|n| wildcard(&name, &n.to_string_lossy()))
            })
            .collect();
        ensure!(!found.is_empty(), "no file matches {pattern}");
        found.sort();
        for p in found {
            if seen.insert(p.clone()) {
                out.push((p, false));
            }
        }
    }
    Ok(out)
}

/// The name part of an exposure variant: +1, -0.5, +0.
pub fn ev_label(ev: f32) -> String {
    let rounded = (ev * 1000.0).round() / 1000.0 + 0.0;
    if rounded >= 0.0 {
        format!("+{rounded}")
    } else {
        format!("{rounded}")
    }
}

fn extension(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_linear(p: &Path) -> bool {
    LINEAR.contains(&extension(p).as_str())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    pub path: PathBuf,
    pub ev: f32,
    pub format: &'static str,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub input: PathBuf,
    pub explicit: bool,
    pub linear: bool,
    pub outputs: Vec<Output>,
}

/// Where each input's results go. Files a glob picked up that are the
/// results of another input (a second run over the same folder) are left
/// out and returned apart.
pub fn plan(o: &Options, inputs: &[(PathBuf, bool)]) -> anyhow::Result<(Vec<Item>, Vec<PathBuf>)> {
    let items: Vec<Item> = inputs.iter().map(|(p, e)| item(o, p, *e)).collect();
    let produced: HashSet<&PathBuf> = items
        .iter()
        .flat_map(|i| i.outputs.iter().map(|o| &o.path))
        .collect();
    let (items, skipped): (Vec<Item>, Vec<Item>) = items
        .iter()
        .cloned()
        .partition(|i| i.explicit || !produced.contains(&i.input));
    ensure!(
        !items.is_empty(),
        "every file matched is a result of this call"
    );
    let inputs: HashSet<(PathBuf, String)> = items.iter().map(|i| identity(&i.input)).collect();
    let mut owners: std::collections::HashMap<(PathBuf, String), &Path> = Default::default();
    for it in &items {
        for out in &it.outputs {
            ensure!(
                !inputs.contains(&identity(&out.path)),
                "{} would overwrite an input: use another suffix or output_dir",
                out.path.display()
            );
            if let Some(other) = owners.insert(identity(&out.path), &it.input) {
                bail!(
                    "{} and {} would both write {}: process them separately or into another output_dir",
                    other.display(),
                    it.input.display(),
                    out.path.display()
                );
            }
        }
    }
    Ok((items, skipped.into_iter().map(|i| i.input).collect()))
}

fn item(o: &Options, input: &Path, explicit: bool) -> Item {
    let linear = is_linear(input);
    let format = o
        .format
        .unwrap_or(if linear && !o.display { "exr" } else { "png" });
    let dir = o
        .output_dir
        .clone()
        .or_else(|| input.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let variants: Vec<(f32, String)> = match &o.exposures {
        Some(evs) => evs
            .iter()
            .map(|ev| (*ev, format!("_ev{}", ev_label(*ev))))
            .collect(),
        None => vec![(0.0, String::new())],
    };
    let outputs = variants
        .into_iter()
        .map(|(ev, tag)| Output {
            path: dir.join(format!("{stem}{}{tag}.{format}", o.suffix)),
            ev,
            format,
        })
        .collect();
    Item {
        input: input.to_path_buf(),
        explicit,
        linear,
        outputs,
    }
}

/// A denoise guide for one input: a pass of the input, or a file. {name}
/// is the input's file stem; a relative file starts at the input's folder.
pub fn guide(value: Option<&str>, input: &Path, field: &str) -> anyhow::Result<Value> {
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(Value::Null);
    };
    let is_file = v.contains(['/', '\\'])
        || v.contains("{name}")
        || IMAGE_EXTENSIONS.contains(&extension(Path::new(v)).as_str());
    if !is_file {
        return Ok(json!({"pass": v}));
    }
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let p = PathBuf::from(v.replace("{name}", &stem));
    let p = if p.is_absolute() {
        p
    } else {
        input.parent().unwrap_or(Path::new(".")).join(p)
    };
    ensure!(
        p.is_file(),
        "{field} guide for {}: no file at {}",
        input.display(),
        p.display()
    );
    Ok(json!({"file": absolute(&p)?}))
}

/// A .cube LUT: 3D (red varies fastest) or 1D, with its input domain.
#[derive(Debug, Clone, PartialEq)]
pub struct Lut {
    size: usize,
    three_d: bool,
    min: [f32; 3],
    max: [f32; 3],
    table: Vec<[f32; 3]>,
}

impl Lut {
    pub fn parse(text: &str) -> anyhow::Result<Lut> {
        let (mut size3, mut size1) = (None, None);
        let (mut min, mut max) = ([0.0f32; 3], [1.0f32; 3]);
        let mut table: Vec<[f32; 3]> = Vec::new();
        let floats = |rest: &[&str], n: usize, line: usize| -> anyhow::Result<Vec<f32>> {
            ensure!(rest.len() == n, "line {line}: expected {n} numbers");
            rest.iter()
                .map(|t| {
                    t.parse::<f32>()
                        .ok()
                        .filter(|x| x.is_finite())
                        .with_context(|| format!("line {line}: '{t}' is not a number"))
                })
                .collect()
        };
        for (i, raw) in text.lines().enumerate() {
            let line = i + 1;
            let raw = raw.trim();
            if raw.is_empty() || raw.starts_with('#') || raw.starts_with("TITLE") {
                continue;
            }
            let words: Vec<&str> = raw
                .split('#')
                .next()
                .unwrap_or("")
                .split_whitespace()
                .collect();
            let Some(first) = words.first() else { continue };
            let rest = &words[1..];
            let size = |rest: &[&str]| -> anyhow::Result<usize> {
                ensure!(rest.len() == 1, "line {line}: expected one size");
                rest[0]
                    .parse()
                    .with_context(|| format!("line {line}: '{}' is not a size", rest[0]))
            };
            match *first {
                "LUT_3D_SIZE" => size3 = Some(size(rest)?),
                "LUT_1D_SIZE" => size1 = Some(size(rest)?),
                "DOMAIN_MIN" => min.copy_from_slice(&floats(rest, 3, line)?),
                "DOMAIN_MAX" => max.copy_from_slice(&floats(rest, 3, line)?),
                "LUT_1D_INPUT_RANGE" | "LUT_3D_INPUT_RANGE" => {
                    let r = floats(rest, 2, line)?;
                    (min, max) = ([r[0]; 3], [r[1]; 3]);
                }
                w if w.starts_with(|c: char| c.is_ascii_alphabetic()) => {}
                _ => {
                    ensure!(
                        size3.is_some() || size1.is_some(),
                        "line {line}: data before LUT_3D_SIZE or LUT_1D_SIZE"
                    );
                    let v = floats(&words, 3, line)?;
                    table.push([v[0], v[1], v[2]]);
                }
            }
        }
        let (size, three_d) = match (size3, size1) {
            (Some(_), Some(_)) => bail!("a 1D shaper together with a 3D table is not supported"),
            (Some(n), None) => {
                ensure!(
                    (2..=256).contains(&n),
                    "LUT_3D_SIZE must be 2..256, got {n}"
                );
                (n, true)
            }
            (None, Some(n)) => {
                ensure!(
                    (2..=65536).contains(&n),
                    "LUT_1D_SIZE must be 2..65536, got {n}"
                );
                (n, false)
            }
            (None, None) => bail!("no LUT_3D_SIZE or LUT_1D_SIZE: not a .cube LUT"),
        };
        let want = if three_d { size * size * size } else { size };
        ensure!(
            table.len() == want,
            "{} table rows, expected {want}",
            table.len()
        );
        ensure!(
            (0..3).all(|c| max[c] > min[c]),
            "DOMAIN_MAX must be above DOMAIN_MIN in every channel"
        );
        Ok(Lut {
            size,
            three_d,
            min,
            max,
            table,
        })
    }

    /// Position in the table along channel c: lower index, upper index, blend.
    fn at(&self, v: f32, c: usize) -> (usize, usize, f32) {
        let t = (v - self.min[c]) / (self.max[c] - self.min[c]);
        let t = if t.is_nan() { 0.0 } else { t.clamp(0.0, 1.0) };
        let x = t * (self.size - 1) as f32;
        let i = (x.floor() as usize).min(self.size - 1);
        (i, (i + 1).min(self.size - 1), x - i as f32)
    }

    /// Maps one colour, interpolating linearly between table entries.
    pub fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        let lerp = |a: f32, b: f32, f: f32| a + (b - a) * f;
        if !self.three_d {
            return std::array::from_fn(|c| {
                let (i, j, f) = self.at(rgb[c], c);
                lerp(self.table[i][c], self.table[j][c], f)
            });
        }
        let n = self.size;
        let (r0, r1, fr) = self.at(rgb[0], 0);
        let (g0, g1, fg) = self.at(rgb[1], 1);
        let (b0, b1, fb) = self.at(rgb[2], 2);
        let px = |r: usize, g: usize, b: usize| self.table[r + g * n + b * n * n];
        std::array::from_fn(|c| {
            let g_lo = lerp(px(r0, g0, b0)[c], px(r1, g0, b0)[c], fr);
            let g_hi = lerp(px(r0, g1, b0)[c], px(r1, g1, b0)[c], fr);
            let b_lo = lerp(g_lo, g_hi, fg);
            let g_lo = lerp(px(r0, g0, b1)[c], px(r1, g0, b1)[c], fr);
            let g_hi = lerp(px(r0, g1, b1)[c], px(r1, g1, b1)[c], fr);
            lerp(b_lo, lerp(g_lo, g_hi, fg), fb)
        })
    }

    /// Maps the colour channels of interleaved pixels, keeping alpha.
    fn map<T: Copy>(
        &self,
        px: &mut [T],
        channels: usize,
        to: impl Fn(T) -> f32,
        from: impl Fn(f32) -> T,
    ) {
        for p in px.chunks_exact_mut(channels) {
            let rgb = self.apply([to(p[0]), to(p[1]), to(p[2])]);
            for c in 0..3 {
                p[c] = from(rgb[c]);
            }
        }
    }

    /// Applies the LUT to a display image file in place, keeping its format
    /// and bit depth.
    pub fn apply_to_file(&self, path: &Path) -> anyhow::Result<()> {
        use image::DynamicImage as D;
        let mut img = image::open(path).with_context(|| format!("reading {}", path.display()))?;
        let to8 = |v: u8| f32::from(v) / 255.0;
        let from8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        let to16 = |v: u16| f32::from(v) / 65535.0;
        let from16 = |v: f32| (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
        match &mut img {
            D::ImageRgb8(b) => self.map(b, 3, to8, from8),
            D::ImageRgba8(b) => self.map(b, 4, to8, from8),
            D::ImageRgb16(b) => self.map(b, 3, to16, from16),
            D::ImageRgba16(b) => self.map(b, 4, to16, from16),
            other => bail!(
                "{}: a LUT needs an RGB image, not {:?}",
                path.display(),
                other.color()
            ),
        }
        let tmp = path.with_extension(format!("bmcp-tmp.{}", extension(path)));
        let written = (|| -> anyhow::Result<()> {
            let file = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
            if matches!(extension(path).as_str(), "jpg" | "jpeg") {
                image::codecs::jpeg::JpegEncoder::new_with_quality(file, 95)
                    .encode_image(&img.to_rgb8())?;
            } else {
                img.write_with_encoder(image::codecs::png::PngEncoder::new(file))?;
            }
            std::fs::rename(&tmp, path)?;
            Ok(())
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written.with_context(|| format!("writing {}", path.display()))
    }
}

pub fn sha256_file(path: &Path) -> anyhow::Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file =
        std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        hasher.update(&buf[..n]);
    }
    let hex = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((size, hex))
}

/// A folder of worker scratch files, removed when the call ends.
/// Where a path points, for telling that two spellings name one file: its
/// folder with `.` and `..` resolved (through the disk when the folder
/// exists) and its name in lower case, since most disks ignore case.
fn identity(path: &Path) -> (PathBuf, String) {
    let dir = path.parent().unwrap_or(Path::new(""));
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| {
        let mut out = PathBuf::new();
        for part in dir.components() {
            match part {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other),
            }
        }
        out
    });
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    (dir, name)
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Outcome {
    pub text: String,
    pub data: Value,
    /// The contact sheet as JPEG, when asked for.
    pub sheet: Option<Vec<u8>>,
    /// True when some input failed.
    pub failed: bool,
}

fn view(o: &Options, linear: bool) -> (Value, Value) {
    let default = if linear { "AgX" } else { "Standard" };
    let base = json!({"view_transform": default, "look": "None", "exposure": 0.0, "gamma": 1.0});
    let chosen = json!({
        "view_transform": o.view_transform.as_deref().unwrap_or(default),
        "look": o.look.as_deref().unwrap_or("None"),
        "exposure": o.exposure,
        "gamma": o.gamma,
    });
    (base, chosen)
}

fn summary(o: &Options) -> String {
    let mut parts = Vec::new();
    if o.denoise {
        parts.push(format!("denoise ({} prefilter)", o.prefilter));
    }
    for (k, v) in &o.effects {
        match v {
            Value::String(s) => parts.push(format!("{k} {s}")),
            v => parts.push(format!(
                "{k} {}",
                (v.as_f64().unwrap_or(0.0) * 1000.0).round() / 1000.0
            )),
        }
    }
    if let Some(v) = &o.view_transform {
        parts.push(format!("view {v}"));
    }
    if let Some(l) = &o.look {
        parts.push(format!("look {l}"));
    }
    if o.exposure != 0.0 {
        parts.push(format!("exposure {}", ev_label(o.exposure)));
    }
    if o.gamma != 1.0 {
        parts.push(format!("gamma {}", o.gamma));
    }
    if let Some(evs) = &o.exposures {
        parts.push(format!("{} exposures", evs.len()));
    }
    if let Some(f) = o.format {
        parts.push(format!("to {f}"));
    }
    if let Some((p, _)) = &o.lut {
        parts.push(format!(
            "lut {}",
            p.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    parts.join(", ")
}

fn name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Runs a whole post call: checks, one background Blender for every input,
/// the LUT, hashes and the optional contact sheet.
pub async fn run(blender: &Path, a: &RenderArgs, preview_size: u32) -> anyhow::Result<Outcome> {
    let started = Instant::now();
    let opts = options(a)?;
    let inputs = expand(a.files.as_deref().unwrap_or_default())?;
    let (items, skipped) = plan(&opts, &inputs)?;
    let mut cfg_items = Vec::with_capacity(items.len());
    for it in &items {
        let (default_view, chosen) = view(&opts, it.linear);
        cfg_items.push(json!({
            "input": it.input,
            "linear": it.linear,
            "albedo": guide(opts.albedo.as_deref(), &it.input, "albedo")?,
            "normal": guide(opts.normal.as_deref(), &it.input, "normal")?,
            "default_view": default_view,
            "view": chosen,
            "outputs": [],
        }));
    }
    for it in &items {
        for out in &it.outputs {
            if let Some(dir) = out.path.parent() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
            }
        }
    }
    let scratch = Scratch(std::env::temp_dir().join(format!(
        "bmcp_post_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )));
    std::fs::create_dir_all(&scratch.0)
        .with_context(|| format!("creating {}", scratch.0.display()))?;
    for (i, (it, cfg)) in items.iter().zip(cfg_items.iter_mut()).enumerate() {
        if a.sheet {
            cfg["before_preview"] = json!(scratch.0.join(format!("before_{i}.png")));
        }
        cfg["outputs"] = it
            .outputs
            .iter()
            .enumerate()
            .map(|(j, o)| {
                let preview = (a.sheet && o.format == "exr")
                    .then(|| scratch.0.join(format!("after_{i}_{j}.png")));
                json!({"path": o.path, "ev": o.ev, "format": o.format, "preview": preview})
            })
            .collect();
    }
    let cfg = json!({
        "tmp": scratch.0,
        "denoise": opts.denoise,
        "prefilter": opts.prefilter,
        "effects": opts.effects,
        "items": cfg_items,
    });
    // The script and its configuration go through files: a long list of
    // inputs would not fit on a Windows command line.
    let cfg_file = scratch.0.join("post_cfg.json");
    let script_file = scratch.0.join("post_worker.py");
    std::fs::write(&cfg_file, cfg.to_string())
        .with_context(|| format!("writing {}", cfg_file.display()))?;
    std::fs::write(
        &script_file,
        format!(
            "import json, sys\nwith open(sys.argv[sys.argv.index('--') + 1], encoding='utf-8') as f:\n    CFG = json.load(f)\n{WORKER}"
        ),
    )
    .with_context(|| format!("writing {}", script_file.display()))?;
    let mut cmd = tokio::process::Command::new(blender);
    for var in crate::assets::KEY_VARS {
        cmd.env_remove(var);
    }
    let run = cmd
        .args([
            "--background",
            "--factory-startup",
            "--python-exit-code",
            "1",
            "--python",
        ])
        .arg(&script_file)
        .arg("--")
        .arg(&cfg_file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(WORKER_TIMEOUT, run)
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "the post-processing Blender ran for over {} minutes and was stopped",
                WORKER_TIMEOUT.as_secs() / 60
            )
        })?
        .with_context(|| format!("starting Blender {}", blender.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut records: Vec<Value> = stdout
        .lines()
        .filter_map(|l| l.strip_prefix("BMCP_POST "))
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    if records.is_empty() {
        let log = format!("{stdout}{}", String::from_utf8_lossy(&output.stderr));
        if let Some((_, why)) = log
            .lines()
            .find_map(|l| l.split_once("RuntimeError: render action=post needs"))
        {
            bail!("render action=post needs{why}");
        }
        let tail: Vec<&str> = log.lines().rev().take(15).collect();
        bail!(
            "the post-processing Blender ended ({}) without a result:\n{}",
            output.status,
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    }
    let lut = opts.lut.as_ref().map(|(_, l)| l.clone());
    let sheet_wanted = a.sheet;
    let sheet_path = items
        .first()
        .and_then(|it| it.outputs.first())
        .and_then(|o| o.path.parent())
        .map(|d| d.join(format!("contact_sheet{}.jpg", opts.suffix)));
    let sheet_to = sheet_path.clone();
    let (records, sheet) = tokio::task::spawn_blocking(move || {
        let mut tiles: Vec<(String, Vec<u8>)> = Vec::new();
        let mut budget = crate::images::PIXEL_BUDGET;
        for rec in &mut records {
            let tiles = sheet_wanted.then_some(&mut tiles);
            if let Err(e) = finish_record(rec, lut.as_ref(), tiles, &mut budget) {
                rec["error"] = json!(format!("{e:#}"));
            }
        }
        let sheet = match &sheet_to {
            Some(path) if sheet_wanted && !tiles.is_empty() => {
                tiles.truncate(SHEET_TILES);
                Some(
                    crate::images::contact_sheet(&tiles, SHEET_SIDE).and_then(|jpeg| {
                        std::fs::write(path, &jpeg)
                            .with_context(|| format!("writing {}", path.display()))?;
                        Ok(jpeg)
                    }),
                )
            }
            _ => None,
        };
        (records, sheet)
    })
    .await?;
    drop(scratch);

    let failed = records.iter().filter(|r| r.get("error").is_some()).count()
        + items.len().saturating_sub(records.len());
    let mut lines = vec![format!(
        "Post-processed {} of {} file(s) in {:.1} s: {}.",
        records.len() - records.iter().filter(|r| r.get("error").is_some()).count(),
        items.len(),
        started.elapsed().as_secs_f64(),
        summary(&opts)
    )];
    if !skipped.is_empty() {
        lines.push(format!(
            "Skipped {} file(s) the globs matched that are results of this call.",
            skipped.len()
        ));
    }
    for rec in &records {
        let input = Path::new(rec["input"].as_str().unwrap_or(""));
        if let Some(err) = rec.get("error") {
            lines.push(format!(
                "FAILED {}: {}",
                input.display(),
                err.as_str().unwrap_or("")
            ));
            continue;
        }
        lines.push(format!(
            "{} {}x{} noise {}:",
            input.display(),
            rec["size"][0],
            rec["size"][1],
            rec["stats"]["noise"]
        ));
        for out in rec["outputs"].as_array().into_iter().flatten() {
            lines.push(format!(
                "  {} ({} bytes, sha256={}{}, mean {}, noise {})",
                name(Path::new(out["path"].as_str().unwrap_or(""))),
                out["size_bytes"],
                out["sha256"].as_str().unwrap_or(""),
                match (out["pixels_sha256"].as_str(), out["pixels_note"].as_str()) {
                    (Some(p), _) => format!(", pixels_sha256={p}"),
                    (None, Some(n)) if out["format"] == "png" => {
                        format!(", no pixels_sha256: {n}")
                    }
                    _ => String::new(),
                },
                out["stats"]["mean"],
                out["stats"]["noise"]
            ));
        }
    }
    let done: HashSet<u64> = records.iter().filter_map(|r| r["index"].as_u64()).collect();
    let mut data_files = records.clone();
    for (i, it) in items.iter().enumerate() {
        if !done.contains(&(i as u64)) {
            lines.push(format!(
                "FAILED {}: the Blender worker stopped before it ({})",
                it.input.display(),
                output.status
            ));
            data_files.push(
                json!({"input": it.input, "error": "the Blender worker stopped before this file"}),
            );
        }
    }
    for f in &mut data_files {
        if let Some(obj) = f.as_object_mut() {
            obj.remove("index");
        }
    }
    let sheet = match sheet {
        Some(Ok(jpeg)) => Some(jpeg),
        Some(Err(e)) => {
            lines.push(format!("No contact sheet: {e:#}"));
            None
        }
        None => None,
    };
    let sheet_file = sheet.as_ref().and(sheet_path);
    if let Some(p) = &sheet_file {
        lines.push(format!("Contact sheet: {}", p.display()));
    }
    let preview = match (&sheet, preview_size) {
        (Some(jpeg), side) if side > 0 => Some(crate::images::preview(jpeg, side)?),
        _ => None,
    };
    Ok(Outcome {
        text: lines.join("\n"),
        data: json!({
            "files": data_files,
            "skipped": skipped,
            "sheet": sheet_file,
            "elapsed_s": (started.elapsed().as_secs_f64() * 100.0).round() / 100.0,
        }),
        sheet: preview,
        failed: failed > 0,
    })
}

/// Applies the LUT to one input's display outputs, adds size, sha256 and the
/// pixel hash (from the same bytes, within `budget`), and collects its
/// contact sheet tiles.
fn finish_record(
    rec: &mut Value,
    lut: Option<&Lut>,
    tiles: Option<&mut Vec<(String, Vec<u8>)>>,
    budget: &mut u64,
) -> anyhow::Result<()> {
    if rec.get("error").is_some() {
        return Ok(());
    }
    let stem = Path::new(rec["input"].as_str().unwrap_or(""))
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut tiles = tiles;
    if let Some(t) = tiles.as_deref_mut()
        && let Some(p) = rec["before_preview"].as_str()
    {
        t.push((format!("{stem} before"), std::fs::read(p)?));
    }
    let several = rec["outputs"].as_array().is_some_and(|o| o.len() > 1);
    let all_exr = rec["outputs"]
        .as_array()
        .is_some_and(|o| o.iter().all(|x| x["format"] == "exr"));
    for out in rec["outputs"].as_array_mut().into_iter().flatten() {
        let path = PathBuf::from(out["path"].as_str().unwrap_or(""));
        let display = out["format"] != "exr";
        if display && let Some(l) = lut {
            l.apply_to_file(&path)?;
        }
        // A PNG within the pixel budget is read once for both hashes (and
        // its sheet tile); anything else is streamed for its sha256.
        let (size, sha, pixels, mut bytes) =
            crate::images::output_hashes(&path, budget, sha256_file)?;
        out["size_bytes"] = json!(size);
        out["sha256"] = json!(sha);
        crate::images::annotate(out, &pixels);
        if let Some(t) = tiles.as_deref_mut() {
            let label = if several {
                format!(
                    "{stem} ev{}",
                    ev_label(out["ev"].as_f64().unwrap_or(0.0) as f32)
                )
            } else {
                format!("{stem} after")
            };
            let tile = match (out.get("preview").and_then(Value::as_str), bytes.take()) {
                (Some(p), _) => std::fs::read(p)?,
                (None, Some(read)) => read,
                (None, None) => std::fs::read(&path)?,
            };
            t.push((label, tile));
        }
        if let Some(obj) = out.as_object_mut() {
            obj.remove("preview");
        }
    }
    if let Some(obj) = rec.as_object_mut() {
        obj.remove("before_preview");
        if all_exr {
            obj.remove("view");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_sees_through_dots_and_case() {
        let a = identity(Path::new("/no/such/x/../Shot.PNG"));
        assert_eq!(a, identity(Path::new("/no/such/shot.png")));
        assert_ne!(a, identity(Path::new("/no/such/other.png")));
        assert_ne!(a, identity(Path::new("/no/other/shot.png")));
    }

    fn args(v: Value) -> RenderArgs {
        let mut v = v;
        v["action"] = json!("post");
        serde_json::from_value(v).unwrap()
    }

    fn err(v: Value) -> String {
        format!("{:#}", options(&args(v)).unwrap_err())
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bmcp_post_test_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const IDENTITY_2: &str = "TITLE \"identity # 2\"\n# comment\nLUT_3D_SIZE 2\n\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";

    #[test]
    fn options_reject_bad_values_and_name_the_valid_ones() {
        assert!(err(json!({})).contains("nothing to do"));
        assert!(err(json!({"file_format": "tiff"})).contains("exr, png, jpg"));
        assert!(
            err(json!({"denoise": true, "prefilter": "best"})).contains("none, fast, accurate")
        );
        assert!(err(json!({"prefilter": "fast", "file_format": "png"})).contains("denoise=true"));
        assert!(
            err(json!({"albedo": "Denoising Albedo", "file_format": "png"}))
                .contains("denoise=true")
        );
        assert!(err(json!({"effects": {"glare": "sparkle"}})).contains("fog_glow, streaks"));
        assert!(err(json!({"effects": {"threshold": 2}})).contains("need effects.glare"));
        assert!(err(json!({"effects": {"vignette": 1.5}})).contains("within 0..1"));
        assert!(err(json!({"effects": {"sharpen": -0.1}})).contains("within 0..1"));
        assert!(err(json!({"effects": {"roundness": 0.5}})).contains("give effects.vignette"));
        assert!(
            err(json!({"effects": {"glare": "streaks", "threshold": -1}})).contains("0 or more")
        );
        assert!(err(json!({"gamma": 0})).contains("gamma"));
        assert!(err(json!({"exposure": 40})).contains("-32..32"));
        // exposures is shared with action=run: empty means one output.
        assert!(err(json!({"exposures": []})).contains("nothing to do"));
        assert!(err(json!({"exposures": vec![0.5; 17]})).contains("at most 16"));
        assert!(err(json!({"file_format": "png", "color_depth": 8})).contains("half float"));
        assert!(err(json!({"exposures": [1, 1.0]})).contains("twice"));
        assert!(err(json!({"exposure": 30, "exposures": [5]})).contains("stay within"));
        assert!(
            err(json!({"file_format": "exr", "look": "AgX - Punchy"}))
                .contains("look shapes a display image")
        );
        assert!(
            err(json!({"file_format": "exr", "view_transform": "AgX"}))
                .contains("file_format png or jpeg")
        );
        assert!(err(json!({"file_format": "png", "suffix": "../x"})).contains("path separator"));
        assert!(
            err(json!({"file_format": "png", "lut": "/nonexistent/x.cube"}))
                .contains("reading the LUT")
        );

        let ok = options(&args(json!({"denoise": true, "file_format": "JPEG",
            "effects": {"glare": "Fog_Glow", "strength": 0.5, "vignette": 0.3, "dispersion": 0}})))
        .unwrap();
        assert_eq!(ok.format, Some("jpg"));
        assert_eq!(ok.prefilter, "accurate");
        assert_eq!(ok.effects["glare"], "fog_glow");
        assert_eq!(ok.suffix, "_post");
        // A zero effect is no effect.
        assert!(ok.effects.get("dispersion").is_none());
        assert!(ok.effects.get("vignette").is_some());
    }

    #[test]
    fn post_only_fields_are_flagged_for_other_actions() {
        let a: RenderArgs = serde_json::from_value(json!({"action": "configure",
            "files": ["a.exr"], "lut": "x.cube", "sheet": true, "exposure": 1}))
        .unwrap();
        assert_eq!(stray_fields(&a), ["files", "lut", "sheet"]);
        assert!(stray_fields(&RenderArgs::default()).is_empty());
    }

    #[test]
    fn wildcards_match_whole_names() {
        assert!(wildcard("*.exr", "shot.exr"));
        assert!(wildcard("shot_??.exr", "shot_01.exr"));
        assert!(!wildcard("shot_??.exr", "shot_1.exr"));
        assert!(wildcard("*_*.png", "a_b_c.png"));
        assert!(!wildcard("*.exr", "shot.exr.png"));
        assert!(wildcard("*", "anything"));
        assert!(wildcard("a*b*c", "aXbYc"));
        assert!(!wildcard("a*b*c", "aXbY"));
    }

    #[test]
    fn globs_expand_sorted_and_plans_skip_earlier_results() {
        let dir = scratch("glob");
        for n in ["b.exr", "a.exr", "a_post.exr", "notes.txt"] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let pattern = dir.join("*.exr").to_string_lossy().into_owned();
        let files = expand(std::slice::from_ref(&pattern)).unwrap();
        let names: Vec<String> = files.iter().map(|(p, _)| name(p)).collect();
        assert_eq!(names, ["a.exr", "a_post.exr", "b.exr"]);
        assert!(files.iter().all(|(_, explicit)| !explicit));

        let o = options(&args(json!({"denoise": true}))).unwrap();
        let (items, skipped) = plan(&o, &files).unwrap();
        // a_post.exr is what a.exr produces: a rerun does not process it again.
        assert_eq!(skipped, [dir.join("a_post.exr")]);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].outputs[0].path, dir.join("a_post.exr"));
        assert_eq!(items[0].outputs[0].format, "exr");

        // Named explicitly, a result is an input and may not be overwritten.
        let named = vec![(dir.join("a.exr"), true), (dir.join("a_post.exr"), true)];
        assert!(format!("{:#}", plan(&o, &named).unwrap_err()).contains("overwrite an input"));

        assert!(
            format!(
                "{:#}",
                expand(&[dir.join("*.tif").to_string_lossy().into_owned()]).unwrap_err()
            )
            .contains("no file matches")
        );
        assert!(
            format!(
                "{:#}",
                expand(&[dir.join("missing.exr").to_string_lossy().into_owned()]).unwrap_err()
            )
            .contains("no file at")
        );
        let in_folder = dir.join("*").join("a.exr").to_string_lossy().into_owned();
        assert!(format!("{:#}", expand(&[in_folder]).unwrap_err()).contains("file names only"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plans_name_variants_pick_formats_and_refuse_collisions() {
        let o = options(&args(
            json!({"exposures": [-1, 0, 1.5], "output_dir": "/out", "suffix": "_g"}),
        ))
        .unwrap();
        let (items, _) = plan(&o, &[(PathBuf::from("/r/shot.exr"), true)]).unwrap();
        // `output_dir` is made absolute (`D:\out` on Windows): compare with joins on it.
        let out = o.output_dir.clone().unwrap();
        let paths: Vec<PathBuf> = items[0].outputs.iter().map(|o| o.path.clone()).collect();
        assert_eq!(
            paths,
            [
                out.join("shot_g_ev-1.exr"),
                out.join("shot_g_ev+0.exr"),
                out.join("shot_g_ev+1.5.exr"),
            ]
        );
        assert!(items[0].linear);

        // A view transform makes a display image; a PNG input stays a display image.
        let o = options(&args(json!({"view_transform": "Filmic"}))).unwrap();
        let (items, _) = plan(
            &o,
            &[
                (PathBuf::from("/r/a.exr"), true),
                (PathBuf::from("/r/b.png"), true),
            ],
        )
        .unwrap();
        assert_eq!(items[0].outputs[0].path, PathBuf::from("/r/a_post.png"));
        assert_eq!(items[1].outputs[0].format, "png");
        assert!(!items[1].linear);

        // Any display setting, even a neutral gamma, asks for a display image.
        let o = options(&args(json!({"gamma": 1.0}))).unwrap();
        let (items, _) = plan(&o, &[(PathBuf::from("/r/a.exr"), true)]).unwrap();
        assert_eq!(items[0].outputs[0].format, "png");

        // Two inputs with one stem cannot share an output folder.
        let o = options(&args(json!({"file_format": "png"}))).unwrap();
        let e = plan(
            &o,
            &[
                (PathBuf::from("/r/a.exr"), true),
                (PathBuf::from("/r/a.png"), true),
            ],
        )
        .unwrap_err();
        assert!(format!("{e:#}").contains("would both write"));
        // An empty suffix with the same format would replace the input.
        let o = options(&args(json!({"file_format": "png", "suffix": ""}))).unwrap();
        let e = plan(&o, &[(PathBuf::from("/r/a.png"), true)]).unwrap_err();
        assert!(format!("{e:#}").contains("overwrite an input"));
    }

    #[test]
    fn ev_labels_are_signed_and_short() {
        assert_eq!(ev_label(1.0), "+1");
        assert_eq!(ev_label(0.0), "+0");
        assert_eq!(ev_label(-0.0), "+0");
        assert_eq!(ev_label(-1.5), "-1.5");
        assert_eq!(ev_label(0.3333), "+0.333");
    }

    #[test]
    fn guides_are_passes_or_files_next_to_the_input() {
        let dir = scratch("guide");
        let input = dir.join("shot.exr");
        std::fs::write(&input, b"x").unwrap();
        std::fs::write(dir.join("shot_albedo.exr"), b"x").unwrap();
        assert_eq!(guide(None, &input, "albedo").unwrap(), Value::Null);
        assert_eq!(
            guide(Some("Denoising Albedo"), &input, "albedo").unwrap(),
            json!({"pass": "Denoising Albedo"})
        );
        assert_eq!(
            guide(Some("{name}_albedo.exr"), &input, "albedo").unwrap(),
            json!({"file": dir.join("shot_albedo.exr")})
        );
        let e = guide(Some("{name}_normal.exr"), &input, "normal").unwrap_err();
        assert!(format!("{e:#}").contains("normal guide"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cube_luts_parse_and_interpolate() {
        let id = Lut::parse(IDENTITY_2).unwrap();
        for rgb in [[0.0, 0.0, 0.0], [0.25, 0.5, 0.75], [1.0, 1.0, 1.0]] {
            let out = id.apply(rgb);
            for c in 0..3 {
                assert!((out[c] - rgb[c]).abs() < 1e-6, "{rgb:?} -> {out:?}");
            }
        }
        // Out of the domain clamps; NaN reads as the domain minimum.
        assert_eq!(id.apply([2.0, -1.0, f32::NAN]), [1.0, 0.0, 0.0]);

        // Inverting LUT with red varying fastest: entry (r, g, b) = (1-r, 1-g, 1-b).
        let mut text = String::from("LUT_3D_SIZE 3\nDOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\n");
        for b in 0..3 {
            for g in 0..3 {
                for r in 0..3 {
                    let f = |i: i32| 1.0 - f64::from(i) / 2.0;
                    text.push_str(&format!("{} {} {}\n", f(r), f(g), f(b)));
                }
            }
        }
        let inv = Lut::parse(&text).unwrap();
        let out = inv.apply([0.1, 0.6, 0.9]);
        for (o, want) in out.iter().zip([0.9, 0.4, 0.1]) {
            assert!((o - want).abs() < 1e-5, "{out:?}");
        }

        // A channel-swapping LUT shows the table order: red fastest.
        let mut swap = String::from("LUT_3D_SIZE 2\n");
        for b in 0..2 {
            for g in 0..2 {
                for r in 0..2 {
                    swap.push_str(&format!("{b} {g} {r}\n"));
                }
            }
        }
        assert_eq!(
            Lut::parse(&swap).unwrap().apply([1.0, 0.0, 0.0]),
            [0.0, 0.0, 1.0]
        );

        // 1D tables and an input range.
        let one = Lut::parse("LUT_1D_SIZE 3\nLUT_1D_INPUT_RANGE 0 2\n0 0 0\n0.25 0.5 1\n1 1 1\n")
            .unwrap();
        assert_eq!(one.apply([1.0, 1.0, 1.0]), [0.25, 0.5, 1.0]);
        assert_eq!(one.apply([0.5, 0.5, 0.5]), [0.125, 0.25, 0.5]);
    }

    #[test]
    fn broken_cube_files_say_what_is_wrong() {
        let e = |t: &str| format!("{:#}", Lut::parse(t).unwrap_err());
        assert!(e("0 0 0\n").contains("data before"));
        assert!(e("LUT_3D_SIZE 2\n0 0 0\n").contains("expected 8"));
        assert!(e("LUT_3D_SIZE 1\n0 0 0\n").contains("2..256"));
        assert!(e("LUT_3D_SIZE 2\n0 0 zero\n").contains("line 2"));
        assert!(e("LUT_3D_SIZE 2\n0 0\n").contains("expected 3 numbers"));
        assert!(e("hello\n").contains("not a .cube"));
        assert!(e("LUT_1D_SIZE 2\nLUT_3D_SIZE 2\n").contains("not supported"));
        assert!(
            e("LUT_1D_SIZE 2\nDOMAIN_MIN 1 0 0\nDOMAIN_MAX 1 1 1\n0 0 0\n1 1 1\n")
                .contains("above DOMAIN_MIN")
        );
    }

    #[test]
    fn luts_apply_to_png_and_jpeg_files_in_place() {
        let dir = scratch("lut");
        let mut text = String::from("LUT_3D_SIZE 2\n");
        for _ in 0..8 {
            text.push_str("0.5 0.25 1\n");
        }
        let flat = Lut::parse(&text).unwrap();
        let png = dir.join("a.png");
        image::DynamicImage::ImageRgba16(image::ImageBuffer::from_pixel(
            4,
            2,
            image::Rgba([0u16, 65535, 1000, 30000]),
        ))
        .save(&png)
        .unwrap();
        flat.apply_to_file(&png).unwrap();
        let back = image::open(&png).unwrap();
        assert_eq!(back.color(), image::ColorType::Rgba16);
        assert_eq!(
            back.to_rgba16().get_pixel(3, 1).0,
            [32768, 16384, 65535, 30000]
        );

        let jpg = dir.join("b.jpg");
        image::DynamicImage::ImageRgb8(image::ImageBuffer::from_pixel(
            8,
            8,
            image::Rgb([10u8, 200, 30]),
        ))
        .save(&jpg)
        .unwrap();
        flat.apply_to_file(&jpg).unwrap();
        let p = image::open(&jpg).unwrap().to_rgb8().get_pixel(4, 4).0;
        assert!(
            p[0].abs_diff(128) <= 3 && p[1].abs_diff(64) <= 3 && p[2] >= 250,
            "{p:?}"
        );
        assert!(!dir.join("b.bmcp-tmp.jpg").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sha256_matches_known_digests() {
        let dir = scratch("sha");
        let f = dir.join("abc.txt");
        std::fs::write(&f, b"abc").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap(),
            (
                3,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into()
            )
        );
        std::fs::write(&f, b"").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap().1,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_worker_is_valid_looking_python_with_its_entry_points() {
        for needle in [
            "CFG[\"items\"]",
            "BMCP_POST ",
            "CompositorNodeDenoise",
            "save_render",
            // GPU probing can crash or run out of memory on a busy machine.
            "compositor_denoise_device = \"CPU\"",
        ] {
            assert!(WORKER.contains(needle), "{needle}");
        }
    }

    #[test]
    fn tiny_negative_ev_rounds_to_plus_zero_and_is_deduplicated() {
        assert_eq!(ev_label(-0.0), "+0");
        assert_eq!(ev_label(-0.0004), "+0");
        let msg = err(serde_json::json!({"exposures": [0.0, -0.0004]}));
        assert!(msg.contains("twice"), "{msg}");
    }
}
