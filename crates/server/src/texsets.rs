//! Texture sets: image work on texture files that needs no Blender. Packing
//! channels, inverting, height to normal, resizing, making tileable and
//! changing bit depth all run here, on the server, and write a PNG that
//! Blender (or anything else) can load.

use anyhow::{Context, Result, anyhow, bail};
use bmcp_proto::MaterialArgs;
use image::imageops::FilterType;
use image::{DynamicImage, ImageBuffer, ImageFormat, Luma, LumaA, Rgb, Rgba};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Largest side accepted, and largest pixel count (8192 x 8192).
const MAX_SIDE: u32 = 16384;
const MAX_PIXELS: u64 = 8192 * 8192;

/// An image as floating point planes in 0..1, with what it was on disk.
#[derive(Debug, Clone, PartialEq)]
pub struct Tex {
    pub w: u32,
    pub h: u32,
    /// RGBA per pixel, row by row from the top.
    pub px: Vec<[f32; 4]>,
    /// 16 bits per channel on disk (else 8).
    pub sixteen: bool,
    /// Channels on disk: 1 grey, 2 grey and alpha, 3 RGB, 4 RGBA.
    pub channels: u8,
}

impl Tex {
    pub fn new(w: u32, h: u32, fill: [f32; 4], channels: u8, sixteen: bool) -> Self {
        Self {
            w,
            h,
            px: vec![fill; (w as usize) * (h as usize)],
            sixteen,
            channels,
        }
    }

    fn at(&self, x: i64, y: i64) -> [f32; 4] {
        // Wraps around: texture sets tile.
        let x = x.rem_euclid(self.w as i64) as usize;
        let y = y.rem_euclid(self.h as i64) as usize;
        self.px[y * self.w as usize + x]
    }

    fn colour_channels(&self) -> usize {
        if self.channels <= 2 { 1 } else { 3 }
    }
}

pub fn luma(p: [f32; 4]) -> f32 {
    0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]
}

fn check_size(w: u32, h: u32, what: &str) -> Result<()> {
    if w == 0 || h == 0 {
        bail!("{what} has no pixels");
    }
    if w > MAX_SIDE || h > MAX_SIDE || u64::from(w) * u64::from(h) > MAX_PIXELS {
        bail!(
            "{what} is {w}x{h}; texture_set handles up to {MAX_SIDE} per side and 8192x8192 pixels in all"
        );
    }
    Ok(())
}

pub fn load(path: &str) -> Result<Tex> {
    // The format comes from the bytes, not the extension.
    let reader = || -> Result<image::ImageReader<std::io::BufReader<std::fs::File>>> {
        image::ImageReader::open(path)
            .with_context(|| format!("cannot open {path}"))?
            .with_guessed_format()
            .with_context(|| format!("cannot read {path}"))
    };
    let (w, h) = reader()?
        .into_dimensions()
        .with_context(|| format!("{path} is not a PNG or JPEG image"))?;
    check_size(w, h, path)?;
    let img = reader()?
        .decode()
        .with_context(|| format!("{path} is not a PNG or JPEG image"))?;
    let color = img.color();
    let sixteen = color.bytes_per_pixel() / color.channel_count() >= 2;
    let channels = color.channel_count();
    let rgba = img.into_rgba32f();
    Ok(Tex {
        w,
        h,
        px: rgba.pixels().map(|p| p.0).collect(),
        sixteen,
        channels,
    })
}

fn q16(v: f32) -> u16 {
    (v.clamp(0.0, 1.0) * 65535.0).round() as u16
}

fn q8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// The image as it will be written: quantised to its bit depth and channels.
fn encode(t: &Tex) -> DynamicImage {
    let (w, h) = (t.w, t.h);
    let px = &t.px;
    macro_rules! build {
        ($pix:ident, $q:ident, $n:literal, $f:expr) => {
            DynamicImage::from(ImageBuffer::from_fn(w, h, |x, y| {
                let p = px[(y * w + x) as usize];
                let f: [f32; $n] = $f(p);
                $pix(f.map($q))
            }))
        };
    }
    match (t.channels, t.sixteen) {
        (1, false) => build!(Luma, q8, 1, |p: [f32; 4]| [p[0]]),
        (2, false) => build!(LumaA, q8, 2, |p: [f32; 4]| [p[0], p[3]]),
        (3, false) => build!(Rgb, q8, 3, |p: [f32; 4]| [p[0], p[1], p[2]]),
        (_, false) => build!(Rgba, q8, 4, |p: [f32; 4]| p),
        (1, true) => build!(Luma, q16, 1, |p: [f32; 4]| [p[0]]),
        (2, true) => build!(LumaA, q16, 2, |p: [f32; 4]| [p[0], p[3]]),
        (3, true) => build!(Rgb, q16, 3, |p: [f32; 4]| [p[0], p[1], p[2]]),
        (_, true) => build!(Rgba, q16, 4, |p: [f32; 4]| p),
    }
}

/// Writes a PNG through a temporary file, so a reader never sees half of it.
pub fn save_png(t: &Tex, path: &Path) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let tmp = path.with_extension(format!("tmp{}.png", std::process::id()));
    let written = encode(t)
        .save_with_format(&tmp, ImageFormat::Png)
        .with_context(|| format!("cannot write {}", tmp.display()))
        .and_then(|()| {
            std::fs::rename(&tmp, path)
                .with_context(|| format!("cannot move {} to {}", tmp.display(), path.display()))
        });
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Where one output channel of a packed image comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum ChannelSource {
    Constant(f32),
    File {
        path: String,
        /// 0..=3 for r, g, b, a; 4 for luma.
        channel: usize,
        invert: bool,
    },
}

const CHANNEL_NAMES: [&str; 4] = ["r", "g", "b", "a"];

fn channel_index(name: &str) -> Option<usize> {
    match name.trim().to_ascii_lowercase().as_str() {
        "r" | "red" => Some(0),
        "g" | "green" => Some(1),
        "b" | "blue" => Some(2),
        "a" | "alpha" => Some(3),
        "luma" | "l" | "grey" | "gray" => Some(4),
        _ => None,
    }
}

/// Reads the `channels` argument of pack: output channel to source.
pub fn parse_channels(map: &Map<String, Value>) -> Result<[Option<ChannelSource>; 4]> {
    let mut out: [Option<ChannelSource>; 4] = Default::default();
    for (key, value) in map {
        let Some(slot) = channel_index(key).filter(|i| *i < 4) else {
            bail!("unknown output channel '{key}' (r, g, b, a)");
        };
        let source = match value {
            Value::Number(n) => {
                let v = n.as_f64().unwrap_or(f64::NAN);
                if !(0.0..=1.0).contains(&v) {
                    bail!("channels.{key}: a constant must be between 0 and 1");
                }
                ChannelSource::Constant(v as f32)
            }
            Value::String(path) => ChannelSource::File {
                path: path.clone(),
                channel: 4,
                invert: false,
            },
            Value::Object(o) => {
                let path = o
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("channels.{key} needs a path"))?;
                let channel = match o.get("channel").and_then(Value::as_str) {
                    None => 4,
                    Some(c) => channel_index(c).ok_or_else(|| {
                        anyhow!("channels.{key}.channel '{c}' is not r, g, b, a or luma")
                    })?,
                };
                ChannelSource::File {
                    path: path.to_string(),
                    channel,
                    invert: o.get("invert").and_then(Value::as_bool).unwrap_or(false),
                }
            }
            _ => bail!(
                "channels.{key} must be a file path, a constant 0-1 or {{\"path\", \"channel\", \"invert\"}}"
            ),
        };
        out[slot] = Some(source);
    }
    if !out
        .iter()
        .any(|s| matches!(s, Some(ChannelSource::File { .. })))
    {
        bail!(
            "pack needs at least one image in channels, e.g. {{\"r\": \"ao.png\", \"g\": \"roughness.png\", \"b\": \"metallic.png\"}}"
        );
    }
    Ok(out)
}

fn pick(p: [f32; 4], channel: usize) -> f32 {
    if channel == 4 { luma(p) } else { p[channel] }
}

/// Packs the planes into one image. Every input must already have the same size.
pub fn pack(sources: &[Option<ChannelSource>; 4], images: &[(String, Tex)]) -> Result<Tex> {
    let first = &images
        .first()
        .ok_or_else(|| anyhow!("pack needs at least one image"))?
        .1;
    let (w, h) = (first.w, first.h);
    let alpha = sources[3].is_some();
    let sixteen = images.iter().any(|(_, t)| t.sixteen);
    let mut out = Tex::new(
        w,
        h,
        [0.0, 0.0, 0.0, 1.0],
        if alpha { 4 } else { 3 },
        sixteen,
    );
    for (slot, source) in sources.iter().enumerate() {
        match source {
            None => {}
            Some(ChannelSource::Constant(v)) => out.px.iter_mut().for_each(|p| p[slot] = *v),
            Some(ChannelSource::File {
                path,
                channel,
                invert,
            }) => {
                let (_, t) = images
                    .iter()
                    .find(|(p, _)| p == path)
                    .ok_or_else(|| anyhow!("{path} was not loaded"))?;
                if (t.w, t.h) != (w, h) {
                    bail!("{path} is {}x{}, not {w}x{h}", t.w, t.h);
                }
                for (o, p) in out.px.iter_mut().zip(&t.px) {
                    let v = pick(*p, *channel);
                    o[slot] = if *invert { 1.0 - v } else { v };
                }
            }
        }
    }
    Ok(out)
}

/// Flips the chosen channels (r, g, b, a) to 1 - value.
pub fn invert(t: &Tex, which: [bool; 4]) -> Tex {
    let mut out = t.clone();
    let grey = t.channels <= 2;
    for p in &mut out.px {
        for (c, flip) in which.iter().enumerate() {
            // A grey image stores one value in r, g and b.
            if *flip || (grey && c < 3 && which[..3].iter().any(|f| *f)) {
                p[c] = 1.0 - p[c];
            }
        }
    }
    out
}

/// Tangent-space normal map from a height map (its luma) with a Sobel
/// filter; borders wrap, as texture sets tile. OpenGL puts +Y up in green,
/// DirectX down.
pub fn height_to_normal(t: &Tex, strength: f32, directx: bool) -> Tex {
    let mut out = Tex::new(t.w, t.h, [0.5, 0.5, 1.0, 1.0], 3, t.sixteen);
    let hgt = |x: i64, y: i64| luma(t.at(x, y));
    for y in 0..t.h as i64 {
        for x in 0..t.w as i64 {
            // Slope to the right and down the rows.
            let sx = (hgt(x + 1, y - 1) + 2.0 * hgt(x + 1, y) + hgt(x + 1, y + 1))
                - (hgt(x - 1, y - 1) + 2.0 * hgt(x - 1, y) + hgt(x - 1, y + 1));
            let sy = (hgt(x - 1, y + 1) + 2.0 * hgt(x, y + 1) + hgt(x + 1, y + 1))
                - (hgt(x - 1, y - 1) + 2.0 * hgt(x, y - 1) + hgt(x + 1, y - 1));
            // Image rows run down, so the slope towards +Y (up) is -sy.
            let (nx, ny, nz) = (-sx * strength, sy * strength, 1.0f32);
            let len = (nx * nx + ny * ny + nz * nz).sqrt();
            let (nx, mut ny, nz) = (nx / len, ny / len, nz / len);
            if directx {
                ny = -ny;
            }
            out.px[(y as u32 * t.w + x as u32) as usize] =
                [nx * 0.5 + 0.5, ny * 0.5 + 0.5, nz * 0.5 + 0.5, 1.0];
        }
    }
    out
}

/// The power of two nearest to n (ties go up), at least 1.
pub fn nearest_pow2(n: u32) -> u32 {
    if n <= 1 {
        return 1;
    }
    let up = n.next_power_of_two();
    let down = up / 2;
    if n - down < up - n { down } else { up }
}

pub fn filter(name: Option<&str>) -> Result<FilterType> {
    Ok(
        match name.unwrap_or("lanczos").to_ascii_lowercase().as_str() {
            "nearest" => FilterType::Nearest,
            "linear" | "bilinear" | "triangle" => FilterType::Triangle,
            "cubic" | "bicubic" | "catmull_rom" => FilterType::CatmullRom,
            "lanczos" | "lanczos3" => FilterType::Lanczos3,
            other => bail!("unknown filter '{other}' (nearest, linear, cubic, lanczos)"),
        },
    )
}

pub fn resize(t: &Tex, w: u32, h: u32, f: FilterType) -> Tex {
    if (t.w, t.h) == (w, h) {
        return t.clone();
    }
    let buf: ImageBuffer<Rgba<f32>, Vec<f32>> =
        ImageBuffer::from_fn(t.w, t.h, |x, y| Rgba(t.px[(y * t.w + x) as usize]));
    let out = image::imageops::resize(&buf, w, h, f);
    Tex {
        w,
        h,
        px: out
            .pixels()
            .map(|p| p.0.map(|v| v.clamp(0.0, 1.0)))
            .collect(),
        sixteen: t.sixteen,
        channels: t.channels,
    }
}

/// How visible the seams are when the image tiles: the mean absolute
/// difference between the left and right columns and between the top and
/// bottom rows, over the colour channels (0 = seamless).
pub fn seam_error(t: &Tex) -> f64 {
    let n = t.colour_channels();
    let diff = |a: [f32; 4], b: [f32; 4]| -> f64 {
        (0..n).map(|c| f64::from((a[c] - b[c]).abs())).sum::<f64>() / n as f64
    };
    let (w, h) = (t.w as i64, t.h as i64);
    let cols: f64 = (0..h)
        .map(|y| diff(t.at(0, y), t.at(w - 1, y)))
        .sum::<f64>()
        / h as f64;
    let rows: f64 = (0..w)
        .map(|x| diff(t.at(x, 0), t.at(x, h - 1)))
        .sum::<f64>()
        / w as f64;
    (cols + rows) / 2.0
}

/// The same measure between neighbouring pixels inside the image: what a
/// seam that does not show would score.
pub fn interior_error(t: &Tex) -> f64 {
    let n = t.colour_channels();
    let (w, h) = (t.w as i64, t.h as i64);
    if w < 2 || h < 2 {
        return 0.0;
    }
    let diff = |a: [f32; 4], b: [f32; 4]| -> f64 {
        (0..n).map(|c| f64::from((a[c] - b[c]).abs())).sum::<f64>() / n as f64
    };
    let (mx, my) = (w / 2, h / 2);
    let cols: f64 = (0..h)
        .map(|y| diff(t.at(mx - 1, y), t.at(mx, y)))
        .sum::<f64>()
        / h as f64;
    let rows: f64 = (0..w)
        .map(|x| diff(t.at(x, my - 1), t.at(x, my)))
        .sum::<f64>()
        / w as f64;
    (cols + rows) / 2.0
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Makes an image tile: a copy offset by half its size (whose borders join
/// up, since they were the middle of the image) shows through along the
/// borders, blended into the original over `blend` of the width and height.
pub fn seamless(t: &Tex, blend: f32) -> Tex {
    let (w, h) = (t.w as i64, t.h as i64);
    let bx = (blend * t.w as f32).max(1.0);
    let by = (blend * t.h as f32).max(1.0);
    let mut out = t.clone();
    for y in 0..h {
        for x in 0..w {
            let dx = x.min(w - 1 - x) as f32;
            let dy = y.min(h - 1 - y) as f32;
            let keep = smoothstep(dx / bx).min(smoothstep(dy / by));
            let shifted = t.at(x + w / 2, y + h / 2);
            let orig = t.at(x, y);
            let mut p = [0.0; 4];
            for c in 0..4 {
                p[c] = orig[c] * keep + shifted[c] * (1.0 - keep);
            }
            out.px[(y * w + x) as usize] = p;
        }
    }
    out
}

fn path_s(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn default_output(input: &str, suffix: &str) -> PathBuf {
    let p = Path::new(input);
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "texture".into());
    p.with_file_name(format!("{stem}_{suffix}.png"))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn describe(path: &str, t: &Tex) -> Value {
    json!({
        "path": path,
        "width": t.w,
        "height": t.h,
        "bits": if t.sixteen { 16 } else { 8 },
        "channels": t.channels,
    })
}

/// Runs one texture_set call: returns the reply text and its data.
pub fn run(a: &MaterialArgs) -> Result<(String, Value)> {
    let mode = a
        .mode
        .as_deref()
        .ok_or_else(|| {
            anyhow!("texture_set needs mode: pack, invert, height_to_normal, resize, seamless, to_8bit or to_16bit")
        })?
        .trim()
        .to_ascii_lowercase();
    let mut data = Map::new();
    data.insert("mode".into(), json!(mode));
    let source = || -> Result<(&str, Tex)> {
        let s = a
            .source
            .as_deref()
            .ok_or_else(|| anyhow!("texture_set mode={mode} needs source: the image file"))?;
        Ok((s, load(s)?))
    };
    let mut inputs: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let (result, first_input, suffix): (Tex, String, String) = match mode.as_str() {
        "pack" => {
            let sources = parse_channels(&a.channels)?;
            let mut images: Vec<(String, Tex)> = Vec::new();
            for s in sources.iter().flatten() {
                if let ChannelSource::File { path, .. } = s
                    && !images.iter().any(|(p, _)| p == path)
                {
                    images.push((path.clone(), load(path)?));
                }
            }
            let sizes: Vec<(u32, u32)> = images.iter().map(|(_, t)| (t.w, t.h)).collect();
            let differ = sizes.iter().any(|s| *s != sizes[0]);
            if let Some([w, h]) = a.size {
                check_size(w, h, "size")?;
                let f = filter(a.filter.as_deref())?;
                for (p, t) in &mut images {
                    if (t.w, t.h) != (w, h) {
                        notes.push(format!("{p} resized from {}x{}", t.w, t.h));
                        *t = resize(t, w, h, f);
                    }
                }
            } else if differ {
                let list: Vec<String> = images
                    .iter()
                    .map(|(p, t)| format!("{p} {}x{}", t.w, t.h))
                    .collect();
                bail!(
                    "the inputs differ in size ({}); pass size [width, height] to resize them all",
                    list.join(", ")
                );
            }
            let mut mapping = Map::new();
            for (slot, s) in sources.iter().enumerate() {
                let said = match s {
                    None => continue,
                    Some(ChannelSource::Constant(v)) => format!("constant {v}"),
                    Some(ChannelSource::File {
                        path,
                        channel,
                        invert,
                    }) => format!(
                        "{path} ({}{})",
                        if *channel == 4 {
                            "luma"
                        } else {
                            CHANNEL_NAMES[*channel]
                        },
                        if *invert { ", inverted" } else { "" }
                    ),
                };
                mapping.insert(CHANNEL_NAMES[slot].into(), json!(said));
            }
            for (slot, s) in sources.iter().enumerate().take(3) {
                if s.is_none() {
                    notes.push(format!("{} not given: 0", CHANNEL_NAMES[slot]));
                }
            }
            data.insert("mapping".into(), Value::Object(mapping));
            inputs = images.iter().map(|(p, _)| p.clone()).collect();
            data.insert(
                "inputs".into(),
                Value::Array(images.iter().map(|(p, t)| describe(p, t)).collect()),
            );
            let packed = pack(&sources, &images)?;
            (packed, inputs[0].clone(), "packed".into())
        }
        "invert" => {
            let (s, t) = source()?;
            let which = if a.channels.is_empty() {
                [true, true, true, false]
            } else {
                let mut w = [false; 4];
                for (k, v) in &a.channels {
                    let i = channel_index(k)
                        .filter(|i| *i < 4)
                        .ok_or_else(|| anyhow!("unknown channel '{k}' to invert (r, g, b, a)"))?;
                    w[i] = v.as_bool().unwrap_or(true);
                }
                w
            };
            let flipped: Vec<&str> = (0..4)
                .filter(|i| which[*i])
                .map(|i| CHANNEL_NAMES[i])
                .collect();
            data.insert("inverted".into(), json!(flipped));
            inputs.push(s.into());
            data.insert("inputs".into(), json!([describe(s, &t)]));
            (invert(&t, which), s.into(), "inverted".into())
        }
        "height_to_normal" => {
            let (s, t) = source()?;
            let strength = a.strength.unwrap_or(1.0);
            if !strength.is_finite() || strength <= 0.0 {
                bail!("strength must be a positive number");
            }
            let directx = match a
                .normal_format
                .as_deref()
                .unwrap_or("opengl")
                .to_ascii_lowercase()
                .as_str()
            {
                "opengl" | "gl" => false,
                "directx" | "dx" => true,
                other => bail!("unknown normal_format '{other}' (opengl, directx)"),
            };
            data.insert("strength".into(), json!(strength));
            data.insert(
                "normal_format".into(),
                json!(if directx { "directx" } else { "opengl" }),
            );
            inputs.push(s.into());
            data.insert("inputs".into(), json!([describe(s, &t)]));
            (
                height_to_normal(&t, strength as f32, directx),
                s.into(),
                "normal".into(),
            )
        }
        "resize" => {
            let (s, t) = source()?;
            let [w, h] = a.size.unwrap_or([nearest_pow2(t.w), nearest_pow2(t.h)]);
            check_size(w, h, "size")?;
            let f = filter(a.filter.as_deref())?;
            data.insert("from".into(), json!([t.w, t.h]));
            data.insert("to".into(), json!([w, h]));
            inputs.push(s.into());
            data.insert("inputs".into(), json!([describe(s, &t)]));
            (resize(&t, w, h, f), s.into(), format!("{w}x{h}"))
        }
        "seamless" => {
            let (s, t) = source()?;
            let blend = a.blend.unwrap_or(0.15);
            if !(blend > 0.0 && blend <= 0.5) {
                bail!("blend must be above 0 and at most 0.5");
            }
            let out = seamless(&t, blend as f32);
            data.insert(
                "seam_error".into(),
                json!({
                    "before": round(seam_error(&t)),
                    "after": round(seam_error(&out)),
                    "interior": round(interior_error(&t)),
                }),
            );
            inputs.push(s.into());
            data.insert("inputs".into(), json!([describe(s, &t)]));
            (out, s.into(), "seamless".into())
        }
        "to_8bit" | "to_16bit" => {
            let (s, mut t) = source()?;
            inputs.push(s.into());
            data.insert("inputs".into(), json!([describe(s, &t)]));
            t.sixteen = mode == "to_16bit";
            let suffix = if t.sixteen { "16bit" } else { "8bit" };
            (t, s.into(), suffix.into())
        }
        other => bail!(
            "unknown texture_set mode '{other}' (pack, invert, height_to_normal, resize, seamless, to_8bit, to_16bit)"
        ),
    };
    let output = match &a.output {
        Some(o) => PathBuf::from(o),
        None => default_output(&first_input, &suffix),
    };
    if !output
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
    {
        bail!("texture_set writes PNG files: output must end in .png");
    }
    if let Some(i) = inputs.iter().find(|i| same_file(Path::new(i), &output)) {
        bail!("output {} would overwrite the input {i}", output.display());
    }
    save_png(&result, &output)?;
    let size = std::fs::metadata(&output)?.len();
    let sha = sha256_file(&output)?;
    let out_s = path_s(&output);
    let mut out_info = describe(&out_s, &result);
    out_info["bytes"] = json!(size);
    out_info["sha256"] = json!(sha);
    data.insert("output".into(), out_info);
    if !notes.is_empty() {
        data.insert("notes".into(), json!(notes));
    }
    let mut text = format!(
        "texture_set {mode}: wrote {out_s} ({}x{}, {}-bit, {} channel(s), {size} bytes, sha256 {sha}).",
        result.w,
        result.h,
        if result.sixteen { 16 } else { 8 },
        result.channels
    );
    if let Some(Value::Object(m)) = data.get("mapping") {
        let parts: Vec<String> = m
            .iter()
            .map(|(k, v)| format!("{k} = {}", v.as_str().unwrap_or("")))
            .collect();
        text.push_str(&format!(" {}.", parts.join(", ")));
    }
    if let Some(e) = data.get("seam_error") {
        text.push_str(&format!(
            " Seam error {} before, {} after (neighbouring pixels inside: {}).",
            e["before"], e["after"], e["interior"]
        ));
    }
    if !notes.is_empty() {
        text.push_str(&format!(" Notes: {}.", notes.join("; ")));
    }
    Ok((text, Value::Object(data)))
}

fn round(v: f64) -> f64 {
    (v * 1e5).round() / 1e5
}

/// Turns the assign argument into the textures of a material set call:
/// {"roughness": "g"} becomes {"roughness": {"image": path, "channel": "g"}}.
pub fn assign_textures(assign: &Map<String, Value>, image: &str) -> Result<Map<String, Value>> {
    const INPUTS: [&str; 6] = [
        "base_color",
        "roughness",
        "metallic",
        "normal",
        "emission",
        "alpha",
    ];
    let mut out = Map::new();
    for (input, channel) in assign {
        if !INPUTS.contains(&input.as_str()) {
            bail!(
                "assign: unknown material input '{input}' ({})",
                INPUTS.join(", ")
            );
        }
        let c = channel
            .as_str()
            .ok_or_else(|| anyhow!("assign.{input} must be rgb, r, g, b or a"))?
            .trim()
            .to_ascii_lowercase();
        let value = match c.as_str() {
            "rgb" | "color" | "colour" => json!(image),
            "r" | "g" | "b" | "a" => json!({"image": image, "channel": c}),
            other => bail!("assign.{input}: '{other}' is not rgb, r, g, b or a"),
        };
        out.insert(input.clone(), value);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grey(w: u32, h: u32, f: impl Fn(u32, u32) -> f32) -> Tex {
        let mut t = Tex::new(w, h, [0.0, 0.0, 0.0, 1.0], 1, false);
        for y in 0..h {
            for x in 0..w {
                let v = f(x, y);
                t.px[(y * w + x) as usize] = [v, v, v, 1.0];
            }
        }
        t
    }

    fn file(path: &str, channel: usize, invert: bool) -> Option<ChannelSource> {
        Some(ChannelSource::File {
            path: path.into(),
            channel,
            invert,
        })
    }

    #[test]
    fn pack_puts_each_source_in_its_channel() {
        let ao = grey(4, 4, |_, _| 0.25);
        let rough = grey(4, 4, |x, _| x as f32 / 3.0);
        let mut metal = Tex::new(4, 4, [0.1, 0.9, 0.3, 1.0], 3, true);
        metal.px[0] = [0.0, 0.5, 1.0, 1.0];
        let images = vec![
            ("ao.png".to_string(), ao),
            ("rough.png".to_string(), rough),
            ("metal.png".to_string(), metal),
        ];
        let sources = [
            file("ao.png", 4, false),
            file("rough.png", 0, true),
            file("metal.png", 1, false),
            None,
        ];
        let out = pack(&sources, &images).unwrap();
        assert_eq!((out.w, out.h, out.channels), (4, 4, 3));
        assert!(out.sixteen, "a 16-bit input makes a 16-bit result");
        assert!((out.px[0][0] - 0.25).abs() < 1e-6);
        assert!((out.px[0][1] - 1.0).abs() < 1e-6, "inverted 0 is 1");
        assert!((out.px[3][1] - 0.0).abs() < 1e-6, "inverted 1 is 0");
        assert!((out.px[0][2] - 0.5).abs() < 1e-6, "green of the metal map");
        assert!((out.px[5][2] - 0.9).abs() < 1e-6);

        let with_alpha = [
            Some(ChannelSource::Constant(1.0)),
            None,
            None,
            file("ao.png", 4, false),
        ];
        let out = pack(&with_alpha, &images).unwrap();
        assert_eq!(out.channels, 4);
        assert_eq!(out.px[7], [1.0, 0.0, 0.0, 0.25]);
    }

    #[test]
    fn pack_arguments_are_checked() {
        let parse = |v: Value| parse_channels(v.as_object().unwrap());
        let ok = parse(json!({"r": "ao.png", "G": {"path": "r.png", "channel": "a", "invert": true}, "b": 0.5}))
            .unwrap();
        assert_eq!(ok[0], file("ao.png", 4, false));
        assert_eq!(ok[1], file("r.png", 3, true));
        assert_eq!(ok[2], Some(ChannelSource::Constant(0.5)));
        assert!(ok[3].is_none());
        for bad in [
            json!({"x": "a.png"}),
            json!({"r": 2}),
            json!({"r": 0.5}),
            json!({"r": {"path": "a.png", "channel": "q"}}),
            json!({"r": true}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
        let images = [("a.png".to_string(), grey(2, 2, |_, _| 0.0))];
        let mismatched = vec![
            images[0].clone(),
            ("b.png".to_string(), grey(3, 2, |_, _| 0.0)),
        ];
        assert!(
            pack(
                &[file("a.png", 4, false), file("b.png", 4, false), None, None],
                &mismatched
            )
            .is_err()
        );
    }

    #[test]
    fn invert_flips_only_the_chosen_channels() {
        let t = Tex::new(1, 1, [0.2, 0.4, 0.6, 0.8], 4, false);
        let all = invert(&t, [true, true, true, false]);
        assert!((all.px[0][0] - 0.8).abs() < 1e-6 && (all.px[0][3] - 0.8).abs() < 1e-6);
        let green = invert(&t, [false, true, false, false]);
        assert_eq!(green.px[0][0], 0.2);
        assert!((green.px[0][1] - 0.6).abs() < 1e-6);
        // A grey map stores its value three times: flipping it flips all three.
        let g = grey(1, 1, |_, _| 0.3);
        let flipped = invert(&g, [true, false, false, false]);
        assert!(flipped.px[0][..3].iter().all(|v| (v - 0.7).abs() < 1e-6));
    }

    #[test]
    fn sobel_normals_lean_away_from_the_slope() {
        // Height rising to the right: the surface faces left, red below 0.5.
        let ramp_x = grey(8, 8, |x, _| (x as f32 / 7.0).min(1.0));
        let n = height_to_normal(&ramp_x, 1.0, false);
        let p = n.px[(4 * 8 + 4) as usize];
        assert!(p[0] < 0.45, "{p:?}");
        assert!((p[1] - 0.5).abs() < 1e-4, "{p:?}");
        assert!(p[2] > 0.5);
        // Height rising towards the top row: the surface faces down. OpenGL
        // keeps +Y up in green, so green drops; DirectX flips it.
        let ramp_up = grey(8, 8, |_, y| 1.0 - y as f32 / 7.0);
        let gl = height_to_normal(&ramp_up, 1.0, false).px[(4 * 8 + 4) as usize];
        let dx = height_to_normal(&ramp_up, 1.0, true).px[(4 * 8 + 4) as usize];
        assert!(gl[1] < 0.45, "{gl:?}");
        assert!(dx[1] > 0.55, "{dx:?}");
        assert!((gl[1] + dx[1] - 1.0).abs() < 1e-5);
        // Flat height is a flat normal, and normals have unit length.
        let flat = height_to_normal(&grey(4, 4, |_, _| 0.5), 3.0, false);
        assert!(flat.px.iter().all(|p| p[..3] == [0.5, 0.5, 1.0]));
        let len = |p: [f32; 4]| {
            let v = [p[0] * 2.0 - 1.0, p[1] * 2.0 - 1.0, p[2] * 2.0 - 1.0];
            (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
        };
        assert!((len(p) - 1.0).abs() < 1e-4);
        // More strength leans further.
        let strong = height_to_normal(&ramp_x, 4.0, false).px[(4 * 8 + 4) as usize];
        assert!(strong[0] < p[0]);
    }

    #[test]
    fn powers_of_two_and_filters() {
        assert_eq!(nearest_pow2(1000), 1024);
        assert_eq!(nearest_pow2(700), 512);
        assert_eq!(nearest_pow2(768), 1024, "ties go up");
        assert_eq!(nearest_pow2(512), 512);
        assert_eq!(nearest_pow2(3), 4);
        assert_eq!(nearest_pow2(1), 1);
        assert!(filter(Some("Lanczos")).is_ok() && filter(None).is_ok());
        assert!(filter(Some("box")).is_err());
        let t = grey(6, 3, |x, _| x as f32 / 5.0);
        let r = resize(&t, 8, 4, filter(Some("linear")).unwrap());
        assert_eq!((r.w, r.h, r.px.len()), (8, 4, 32));
        assert!(
            r.px.iter()
                .all(|p| p.iter().all(|v| (0.0..=1.0).contains(v)))
        );
        assert!(r.px[0][0] < r.px[7][0], "the gradient survives");
    }

    #[test]
    fn seamless_blend_removes_the_seam() {
        // A ramp across the image: tiling it shows a hard edge.
        let t = grey(64, 32, |x, y| {
            (x as f32 / 63.0) * 0.8 + (y as f32 / 31.0) * 0.2
        });
        let before = seam_error(&t);
        assert!(before > 0.4, "{before}");
        let out = seamless(&t, 0.25);
        let after = seam_error(&out);
        assert!(after < before / 10.0, "before {before}, after {after}");
        assert!(after <= interior_error(&t) * 3.0 + 1e-6);
        // The middle of the image is left as it was.
        assert_eq!(
            out.px[(16 * 64 + 32) as usize],
            t.px[(16 * 64 + 32) as usize]
        );
        // An image that already tiles scores zero.
        assert_eq!(seam_error(&grey(8, 8, |_, _| 0.4)), 0.0);
    }

    #[test]
    fn files_round_trip_with_their_depth_and_checksum() {
        let dir = std::env::temp_dir().join(format!("bmcp_texsets_{}", std::process::id()));
        let path = dir.join("grad16.png");
        let mut t = grey(5, 3, |x, _| x as f32 / 4.0);
        t.sixteen = true;
        save_png(&t, &path).unwrap();
        let back = load(path.to_str().unwrap()).unwrap();
        assert_eq!(
            (back.w, back.h, back.channels, back.sixteen),
            (5, 3, 1, true)
        );
        assert!((back.px[4][0] - 1.0).abs() < 1e-6 && (back.px[2][0] - 0.5).abs() < 1e-4);
        let sha = sha256_file(&path).unwrap();
        assert_eq!(sha.len(), 64);
        assert_eq!(sha, sha256_file(&path).unwrap());
        // The empty input hashes to the well-known value.
        let empty = dir.join("empty");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            sha256_file(&empty).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        // A whole call: 8-bit copy next to the input, never over it.
        let args = |v: Value| -> MaterialArgs { serde_json::from_value(v).unwrap() };
        let src = path.to_str().unwrap();
        let (text, data) = run(&args(
            json!({"action": "texture_set", "mode": "to_8bit", "source": src}),
        ))
        .unwrap();
        assert!(text.contains("8-bit"), "{text}");
        assert_eq!(data["output"]["bits"], 8);
        assert!(
            data["output"]["path"]
                .as_str()
                .unwrap()
                .ends_with("grad16_8bit.png")
        );
        assert!(
            run(&args(
                json!({"action": "texture_set", "mode": "invert", "source": src, "output": src})
            ))
            .is_err()
        );
        assert!(
            run(&args(
                json!({"action": "texture_set", "mode": "invert", "source": src, "output": "x.jpg"})
            ))
            .is_err()
        );
        assert!(
            run(&args(
                json!({"action": "texture_set", "mode": "blur", "source": src})
            ))
            .is_err()
        );
        assert!(run(&args(json!({"action": "texture_set"}))).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn assign_maps_inputs_to_image_channels() {
        let m = assign_textures(
            json!({"roughness": "g", "metallic": "B", "normal": "rgb"})
                .as_object()
                .unwrap(),
            "/t/orm.png",
        )
        .unwrap();
        assert_eq!(
            m["roughness"],
            json!({"image": "/t/orm.png", "channel": "g"})
        );
        assert_eq!(
            m["metallic"],
            json!({"image": "/t/orm.png", "channel": "b"})
        );
        assert_eq!(m["normal"], json!("/t/orm.png"));
        assert!(assign_textures(json!({"ao": "r"}).as_object().unwrap(), "x").is_err());
        assert!(assign_textures(json!({"roughness": "x"}).as_object().unwrap(), "x").is_err());
    }
}
