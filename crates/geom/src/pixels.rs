//! Render pass pixels: a reader for the scanline OpenEXR files Blender
//! writes, the conversions that turn a float pass into PNG samples, and a
//! small PNG encoder. Compression is delegated to the caller (the bridge
//! uses Python's zlib), so nothing here needs a dependency.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};

/// One channel of an EXR part. pixel_type: 0 uint, 1 half, 2 float.
#[derive(Debug, Clone, PartialEq)]
pub struct ExrChannel {
    pub name: String,
    pub pixel_type: i32,
}

/// The attributes of one EXR part this reader uses.
#[derive(Debug, Clone, Default)]
pub struct ExrHeader {
    pub name: Option<String>,
    pub channels: Vec<ExrChannel>,
    /// xmin, ymin, xmax, ymax (inclusive).
    pub data_window: [i32; 4],
    pub compression: u8,
    pub chunk_count: Option<usize>,
    pub kind: Option<String>,
    /// Every string attribute (Blender stores cryptomatte manifests here).
    pub strings: Vec<(String, String)>,
}

impl ExrHeader {
    pub fn width(&self) -> usize {
        (i64::from(self.data_window[2]) - i64::from(self.data_window[0]) + 1).clamp(0, 1 << 20)
            as usize
    }
    pub fn height(&self) -> usize {
        (i64::from(self.data_window[3]) - i64::from(self.data_window[1]) + 1).clamp(0, 1 << 20)
            as usize
    }
}

/// Decoded channels, each `width * height` values, top row first.
pub struct ExrImage {
    pub headers: Vec<ExrHeader>,
    pub width: usize,
    pub height: usize,
    pub channels: HashMap<String, Vec<f32>>,
}

/// Decompresses one zlib block: (data, expected length) -> bytes.
pub type Inflate<'a> = dyn FnMut(&[u8], usize) -> Result<Vec<u8>, String> + 'a;
/// Compresses bytes into a zlib stream.
pub type Deflate<'a> = dyn FnMut(&[u8]) -> Result<Vec<u8>, String> + 'a;

const NONE: u8 = 0;
const ZIPS: u8 = 2;
const ZIP: u8 = 3;

fn lines_per_block(compression: u8) -> Result<usize, String> {
    Ok(match compression {
        NONE | ZIPS | 1 => 1,
        ZIP => 16,
        other => {
            return Err(format!(
                "EXR compression {other} is not supported here (use NONE, ZIP or ZIPS)"
            ));
        }
    })
}

fn read_exact<R: Read + ?Sized>(r: &mut R, n: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)
        .map_err(|e| format!("truncated EXR: {e}"))?;
    Ok(buf)
}

fn read_i32<R: Read + ?Sized>(r: &mut R) -> Result<i32, String> {
    let b = read_exact(r, 4)?;
    Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_cstr<R: Read + ?Sized>(r: &mut R) -> Result<String, String> {
    let mut out = Vec::new();
    loop {
        let b = read_exact(r, 1)?[0];
        if b == 0 {
            break;
        }
        out.push(b);
        if out.len() > 4096 {
            return Err("EXR attribute name too long".into());
        }
    }
    String::from_utf8(out).map_err(|_| "EXR attribute name is not UTF-8".into())
}

fn parse_channels(v: &[u8]) -> Result<Vec<ExrChannel>, String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < v.len() && v[i] != 0 {
        let end = i + v[i..]
            .iter()
            .position(|&b| b == 0)
            .ok_or("bad EXR channel list")?;
        let name = String::from_utf8_lossy(&v[i..end]).into_owned();
        let at = end + 1;
        let f = v.get(at..at + 16).ok_or("bad EXR channel list")?;
        let pixel_type = i32::from_le_bytes([f[0], f[1], f[2], f[3]]);
        let xs = i32::from_le_bytes([f[8], f[9], f[10], f[11]]);
        let ys = i32::from_le_bytes([f[12], f[13], f[14], f[15]]);
        if xs != 1 || ys != 1 {
            return Err(format!("EXR channel {name} is subsampled"));
        }
        if !(0..=2).contains(&pixel_type) {
            return Err(format!("EXR channel {name} has an unknown pixel type"));
        }
        out.push(ExrChannel { name, pixel_type });
        i = at + 16;
    }
    Ok(out)
}

/// Reads one header. `first` is its first attribute name when the caller
/// already consumed it.
fn read_header<R: Read + ?Sized>(r: &mut R, first: Option<String>) -> Result<ExrHeader, String> {
    let mut h = ExrHeader::default();
    let mut next = first;
    let mut window = false;
    loop {
        let name = match next.take() {
            Some(n) => n,
            None => read_cstr(r)?,
        };
        if name.is_empty() {
            break;
        }
        let kind = read_cstr(r)?;
        let size = read_i32(r)?;
        if !(0..=(64 << 20)).contains(&size) {
            return Err(format!("EXR attribute {name} has a bad size"));
        }
        let value = read_exact(r, size as usize)?;
        match (name.as_str(), kind.as_str()) {
            ("channels", "chlist") => h.channels = parse_channels(&value)?,
            ("compression", _) if !value.is_empty() => h.compression = value[0],
            ("dataWindow", "box2i") if value.len() == 16 => {
                for (k, v) in h.data_window.iter_mut().enumerate() {
                    *v = i32::from_le_bytes(value[k * 4..k * 4 + 4].try_into().unwrap());
                }
                window = true;
            }
            ("chunkCount", "int") if value.len() == 4 => {
                h.chunk_count =
                    Some(i32::from_le_bytes(value[..4].try_into().unwrap()).max(0) as usize)
            }
            (_, "string") => {
                let text = String::from_utf8_lossy(&value).into_owned();
                match name.as_str() {
                    "name" => h.name = Some(text.clone()),
                    "type" => h.kind = Some(text.clone()),
                    _ => {}
                }
                h.strings.push((name, text));
            }
            _ => {}
        }
    }
    if !window || h.channels.is_empty() {
        return Err("EXR header without dataWindow or channels".into());
    }
    Ok(h)
}

/// Reads the headers of an EXR file. Returns them and whether it is multipart.
pub fn read_exr_headers<R: Read + ?Sized>(r: &mut R) -> Result<(Vec<ExrHeader>, bool), String> {
    let magic = read_exact(r, 4)?;
    if magic != [0x76, 0x2f, 0x31, 0x01] {
        return Err("not an OpenEXR file".into());
    }
    let version = read_i32(r)? as u32;
    let (tiled, deep, multipart) = (
        version & 0x200 != 0,
        version & 0x800 != 0,
        version & 0x1000 != 0,
    );
    if tiled || deep {
        return Err("tiled and deep EXR files are not supported here".into());
    }
    let mut headers = vec![read_header(r, None)?];
    if multipart {
        loop {
            let name = read_cstr(r)?;
            if name.is_empty() {
                break;
            }
            headers.push(read_header(r, Some(name))?);
        }
    }
    for h in &headers {
        if h.kind.as_deref().is_some_and(|k| k != "scanlineimage") {
            return Err(format!(
                "EXR part {} is a {}; only scanline images are supported here",
                h.name.as_deref().unwrap_or("?"),
                h.kind.as_deref().unwrap_or("?")
            ));
        }
    }
    Ok((headers, multipart))
}

fn half_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) as u32) << 31;
    let exp = ((h >> 10) & 0x1f) as u32;
    let mant = (h & 0x3ff) as u32;
    let bits = match (exp, mant) {
        (0, 0) => sign,
        (0, _) => {
            // Subnormal: normalise it.
            let mut e = 127 - 15 + 1;
            let mut m = mant;
            while m & 0x400 == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | ((e as u32) << 23) | ((m & 0x3ff) << 13)
        }
        (0x1f, 0) => sign | 0x7f80_0000,
        (0x1f, _) => sign | 0x7fc0_0000 | (mant << 13),
        _ => sign | ((exp + 127 - 15) << 23) | (mant << 13),
    };
    f32::from_bits(bits)
}

/// Undoes the predictor and byte interleaving of ZIP-compressed EXR blocks.
pub fn exr_unpredict(data: &mut Vec<u8>) {
    for i in 1..data.len() {
        data[i] = data[i - 1].wrapping_add(data[i]).wrapping_sub(128);
    }
    let half = data.len().div_ceil(2);
    let mut out = Vec::with_capacity(data.len());
    for i in 0..half {
        out.push(data[i]);
        if half + i < data.len() {
            out.push(data[half + i]);
        }
    }
    *data = out;
}

/// Reads the channels `want` selects from a scanline EXR (single or
/// multipart; NONE, ZIPS or ZIP compressed). `inflate(data, expected_len)`
/// decompresses one zlib block.
pub fn read_exr<R: Read + Seek>(
    r: &mut R,
    want: &dyn Fn(&str) -> bool,
    inflate: &mut Inflate<'_>,
) -> Result<ExrImage, String> {
    let (headers, multipart) = read_exr_headers(r)?;
    let width = headers[0].width();
    let height = headers[0].height();
    let mut tables = Vec::with_capacity(headers.len());
    for h in &headers {
        let lpb = lines_per_block(h.compression).unwrap_or(1);
        let count = h.chunk_count.unwrap_or_else(|| h.height().div_ceil(lpb));
        if count > h.height().max(1) {
            return Err("EXR chunk count does not match the image".into());
        }
        let raw = read_exact(r, count * 8)?;
        let offsets: Vec<u64> = raw
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect();
        tables.push(offsets);
    }
    let mut channels: HashMap<String, Vec<f32>> = HashMap::new();
    for (part, h) in headers.iter().enumerate() {
        if !h.channels.iter().any(|c| want(&c.name)) {
            continue;
        }
        if h.width() != width || h.height() != height || h.data_window != headers[0].data_window {
            return Err("EXR parts with different data windows are not supported".into());
        }
        let lpb = lines_per_block(h.compression)?;
        let sizes: Vec<usize> = h
            .channels
            .iter()
            .map(|c| if c.pixel_type == 1 { 2 } else { 4 })
            .collect();
        let line_bytes: usize = sizes.iter().map(|s| s * width).sum();
        for c in &h.channels {
            if want(&c.name) {
                channels.insert(c.name.clone(), vec![0.0; width * height]);
            }
        }
        for &offset in &tables[part] {
            r.seek(SeekFrom::Start(offset))
                .map_err(|e| format!("EXR seek: {e}"))?;
            if multipart {
                let p = read_i32(r)?;
                if p as usize != part {
                    return Err("EXR chunk belongs to another part".into());
                }
            }
            let y = read_i32(r)?;
            let size = read_i32(r)?;
            let first = i64::from(y) - i64::from(h.data_window[1]);
            if first < 0 || first as usize >= height || size < 0 {
                return Err("EXR chunk outside the data window".into());
            }
            let lines = lpb.min(height - first as usize);
            let raw_len = lines * line_bytes;
            if size as usize > raw_len + raw_len / 2 + 1024 {
                return Err("EXR chunk is larger than its pixels".into());
            }
            let data = read_exact(r, size as usize)?;
            let data = if data.len() == raw_len {
                data
            } else if matches!(h.compression, ZIP | ZIPS) {
                let mut out = inflate(&data, raw_len)?;
                if out.len() != raw_len {
                    return Err("EXR block decompressed to the wrong size".into());
                }
                exr_unpredict(&mut out);
                out
            } else {
                return Err("EXR block has the wrong size".into());
            };
            let mut at = 0;
            for line in 0..lines {
                let row = (first as usize + line) * width;
                for (c, size) in h.channels.iter().zip(&sizes) {
                    let bytes = &data[at..at + size * width];
                    at += size * width;
                    let Some(dst) = channels.get_mut(&c.name) else {
                        continue;
                    };
                    let dst = &mut dst[row..row + width];
                    match c.pixel_type {
                        1 => {
                            for (d, b) in dst.iter_mut().zip(bytes.as_chunks::<2>().0.iter()) {
                                *d = half_to_f32(u16::from_le_bytes([b[0], b[1]]));
                            }
                        }
                        2 => {
                            for (d, b) in dst.iter_mut().zip(bytes.as_chunks::<4>().0.iter()) {
                                *d = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                            }
                        }
                        _ => {
                            for (d, b) in dst.iter_mut().zip(bytes.as_chunks::<4>().0.iter()) {
                                *d = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(ExrImage {
        headers,
        width,
        height,
        channels,
    })
}

/// Pass samples ready for PNG: interleaved, 0..65535, `channels` per pixel.
pub struct Samples {
    pub channels: u8,
    pub depth: u8,
    pub data: Vec<u16>,
}

fn q16(v: f32) -> u16 {
    if v.is_nan() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16
}

/// Depth beyond this is background (Cycles writes 1e10 where nothing is hit).
pub const BACKGROUND_DEPTH: f32 = 1.0e9;

/// Z pass to 16-bit grey: 0 at the nearest surface, 1 at the farthest one
/// and for the background. Returns the samples and (near, far) if anything
/// was hit.
pub fn depth_gray(z: &[f32]) -> (Samples, Option<(f32, f32)>) {
    let mut range: Option<(f32, f32)> = None;
    for &v in z {
        if v.is_finite() && (0.0..BACKGROUND_DEPTH).contains(&v) {
            range = Some(match range {
                None => (v, v),
                Some((a, b)) => (a.min(v), b.max(v)),
            });
        }
    }
    let data = z
        .iter()
        .map(|&v| match range {
            Some((near, far)) if v.is_finite() && (0.0..BACKGROUND_DEPTH).contains(&v) => {
                if far > near {
                    q16((v - near) / (far - near))
                } else {
                    0
                }
            }
            _ => 65535,
        })
        .collect();
    (
        Samples {
            channels: 1,
            depth: 16,
            data,
        },
        range,
    )
}

/// A 0..1 pass (mist) to 16-bit grey, clamped.
pub fn unit_gray(v: &[f32]) -> Samples {
    Samples {
        channels: 1,
        depth: 16,
        data: v.iter().map(|&x| q16(x)).collect(),
    }
}

/// Unit vectors to 16-bit RGB: -1..1 becomes 0..1.
pub fn normal_rgb(x: &[f32], y: &[f32], z: &[f32]) -> Samples {
    let mut data = Vec::with_capacity(x.len() * 3);
    for i in 0..x.len() {
        for c in [x[i], y[i], z[i]] {
            data.push(q16(c * 0.5 + 0.5));
        }
    }
    Samples {
        channels: 3,
        depth: 16,
        data,
    }
}

/// Up to three channels, each normalized to its own finite min..max.
/// Returns the samples and the range per channel.
pub fn data_rgb(chans: &[&[f32]], n: usize) -> (Samples, Vec<(f32, f32)>) {
    let ranges: Vec<(f32, f32)> = chans
        .iter()
        .take(3)
        .map(|c| {
            c.iter()
                .filter(|v| v.is_finite() && v.abs() < BACKGROUND_DEPTH)
                .fold(None, |acc: Option<(f32, f32)>, &v| {
                    Some(acc.map_or((v, v), |(a, b)| (a.min(v), b.max(v))))
                })
                .unwrap_or((0.0, 0.0))
        })
        .collect();
    let mut data = Vec::with_capacity(n * 3);
    for i in 0..n {
        for k in 0..3 {
            data.push(match (chans.get(k), ranges.get(k)) {
                (Some(c), Some(&(lo, hi))) if hi > lo => q16((c[i] - lo) / (hi - lo)),
                _ => 0,
            });
        }
    }
    (
        Samples {
            channels: 3,
            depth: 16,
            data,
        },
        ranges,
    )
}

/// U and V as red and green, clamped to 0..1, 16-bit.
pub fn uv_rgb(u: &[f32], v: &[f32]) -> Samples {
    let mut data = Vec::with_capacity(u.len() * 3);
    for i in 0..u.len() {
        data.extend([q16(u[i]), q16(v[i]), 0]);
    }
    Samples {
        channels: 3,
        depth: 16,
        data,
    }
}

/// The sRGB transfer curve of a linear value.
pub fn srgb(v: f32) -> f32 {
    let v = if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// A linear colour pass through the sRGB curve, at 8 or 16 bits.
pub fn color_rgb(r: &[f32], g: &[f32], b: &[f32], depth: u8) -> Samples {
    let mut data = Vec::with_capacity(r.len() * 3);
    for i in 0..r.len() {
        for c in [r[i], g[i], b[i]] {
            data.push(q16(srgb(c)));
        }
    }
    Samples {
        channels: 3,
        depth: if depth == 16 { 16 } else { 8 },
        data,
    }
}

fn hsv(h: f32, s: f32, v: f32) -> [u8; 3] {
    let i = (h * 6.0).floor();
    let f = h * 6.0 - i;
    let (p, q, t) = (v * (1.0 - s), v * (1.0 - f * s), v * (1.0 - (1.0 - f) * s));
    let (r, g, b) = match (i as i32).rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    [
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8,
    ]
}

/// The flat colour of a pass_index: black for 0, then hues spaced by the
/// golden ratio so neighbouring ids differ clearly.
pub fn id_color(id: u32) -> [u8; 3] {
    if id == 0 {
        return [0, 0, 0];
    }
    let h = (id as f32 * 0.618_034).fract();
    let s = if id.is_multiple_of(2) { 0.65 } else { 0.9 };
    let v = if (id / 2).is_multiple_of(2) {
        0.95
    } else {
        0.75
    };
    hsv(h, s, v)
}

/// The flat colour of a cryptomatte id (its float bits): black for none.
pub fn hash_color(bits: u32) -> [u8; 3] {
    if bits == 0 {
        return [0, 0, 0];
    }
    let mut x = bits.wrapping_add(0x9e37_79b9);
    x = (x ^ (x >> 16)).wrapping_mul(0x85eb_ca6b);
    x = (x ^ (x >> 13)).wrapping_mul(0xc2b2_ae35);
    x ^= x >> 16;
    let h = (x & 0xffff) as f32 / 65536.0;
    let s = 0.55 + ((x >> 16) & 0xff) as f32 / 255.0 * 0.4;
    let v = 0.7 + ((x >> 24) & 0xff) as f32 / 255.0 * 0.3;
    hsv(h, s, v)
}

/// Cryptomatte's uint32_to_float32: the float bits Blender stores for a
/// manifest hash.
pub fn crypto_bits(hash: u32) -> u32 {
    let exp = (hash >> 23) & 0xff;
    if exp == 0 || exp == 255 {
        hash ^ (1 << 23)
    } else {
        hash
    }
}

fn flat<K: Copy + Eq + std::hash::Hash + Ord>(
    keys: impl Iterator<Item = K>,
    color: impl Fn(K) -> [u8; 3],
    n: usize,
) -> (Samples, Vec<(K, u64)>) {
    let mut counts: HashMap<K, u64> = HashMap::new();
    let mut data = Vec::with_capacity(n * 3);
    for k in keys {
        *counts.entry(k).or_default() += 1;
        data.extend(color(k).map(|c| c as u16 * 257));
    }
    let mut counts: Vec<(K, u64)> = counts.into_iter().collect();
    counts.sort();
    (
        Samples {
            channels: 3,
            depth: 8,
            data,
        },
        counts,
    )
}

/// An index pass to flat 8-bit colours. Returns the samples and the pixel
/// count per id.
pub fn index_rgb(v: &[f32]) -> (Samples, Vec<(u32, u64)>) {
    flat(
        v.iter().map(|&x| {
            if x.is_finite() && x > 0.0 {
                x.round() as u32
            } else {
                0
            }
        }),
        id_color,
        v.len(),
    )
}

/// The strongest cryptomatte rank to flat 8-bit colours. Returns the
/// samples and the pixel count per id (float bits).
pub fn crypto_rgb(id: &[f32]) -> (Samples, Vec<(u32, u64)>) {
    flat(id.iter().map(|x| x.to_bits()), hash_color, id.len())
}

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[n] = c;
        n += 1;
    }
    t
}

/// Slicing-by-16 tables: table k advances a byte through k more zero bytes,
/// so sixteen input bytes fold into the checksum in one step.
const fn crc_tables() -> [[u32; 256]; 16] {
    let mut t = [[0u32; 256]; 16];
    t[0] = crc_table();
    let mut k = 1;
    while k < 16 {
        let mut n = 0;
        while n < 256 {
            let prev = t[k - 1][n];
            t[k][n] = t[0][(prev & 0xff) as usize] ^ (prev >> 8);
            n += 1;
        }
        k += 1;
    }
    t
}

static CRC: [[u32; 256]; 16] = crc_tables();

pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    let (words, tail) = data.as_chunks::<16>();
    for w in words {
        let lo = u32::from_le_bytes([w[0], w[1], w[2], w[3]]) ^ c;
        c = CRC[15][(lo & 0xff) as usize]
            ^ CRC[14][((lo >> 8) & 0xff) as usize]
            ^ CRC[13][((lo >> 16) & 0xff) as usize]
            ^ CRC[12][(lo >> 24) as usize];
        for i in 4..16 {
            c ^= CRC[15 - i][w[i] as usize];
        }
    }
    for &b in tail {
        c = CRC[0][((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    c ^ 0xffff_ffff
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

/// A zlib stream of stored (uncompressed) blocks: a fallback compressor.
pub fn zlib_store(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 16);
    out.extend([0x78, 0x01]);
    let mut blocks = data.chunks(65535).peekable();
    if blocks.peek().is_none() {
        out.extend([1, 0, 0, 0xff, 0xff]);
    }
    while let Some(block) = blocks.next() {
        out.push(u8::from(blocks.peek().is_none()));
        let len = block.len() as u16;
        out.extend(len.to_le_bytes());
        out.extend((!len).to_le_bytes());
        out.extend(block);
    }
    out.extend(adler32(data).to_be_bytes());
    out
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend(kind);
    out.extend(data);
    let crc = crc32(&out[start..]);
    out.extend(crc.to_be_bytes());
}

/// Encodes samples as a PNG (grey or RGB, 8 or 16 bits) with the Sub filter.
/// `deflate` turns the filtered rows into a zlib stream.
pub fn encode_png(
    width: usize,
    height: usize,
    s: &Samples,
    deflate: &mut Deflate<'_>,
) -> Result<Vec<u8>, String> {
    let ch = s.channels as usize;
    if s.data.len() != width * height * ch || !(ch == 1 || ch == 3) {
        return Err("pixel buffer does not match the image size".into());
    }
    let bytes_per_sample = if s.depth == 16 { 2 } else { 1 };
    let bpp = ch * bytes_per_sample;
    let row_len = width * bpp;
    let mut raw = Vec::with_capacity(height * (row_len + 1));
    let mut row = vec![0u8; row_len];
    for y in 0..height {
        let src = &s.data[y * width * ch..(y + 1) * width * ch];
        if s.depth == 16 {
            for (d, v) in row.as_chunks_mut::<2>().0.iter_mut().zip(src) {
                d.copy_from_slice(&v.to_be_bytes());
            }
        } else {
            for (d, &v) in row.iter_mut().zip(src) {
                *d = ((v as u32 * 255 + 32767) / 65535) as u8;
            }
        }
        raw.push(1);
        for i in 0..row_len {
            let left = if i >= bpp { row[i - bpp] } else { 0 };
            raw.push(row[i].wrapping_sub(left));
        }
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend((width as u32).to_be_bytes());
    ihdr.extend((height as u32).to_be_bytes());
    ihdr.extend([
        if s.depth == 16 { 16 } else { 8 },
        if ch == 3 { 2 } else { 0 },
        0,
        0,
        0,
    ]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &deflate(&raw)?);
    chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn attr(out: &mut Vec<u8>, name: &str, kind: &str, value: &[u8]) {
        out.extend(name.as_bytes());
        out.push(0);
        out.extend(kind.as_bytes());
        out.push(0);
        out.extend((value.len() as i32).to_le_bytes());
        out.extend(value);
    }

    fn header(out: &mut Vec<u8>, name: Option<&str>, chans: &[(&str, i32)], w: i32, h: i32) {
        let mut list = Vec::new();
        for (n, t) in chans {
            list.extend(n.as_bytes());
            list.push(0);
            list.extend(t.to_le_bytes());
            list.extend([0, 0, 0, 0]);
            list.extend(1i32.to_le_bytes());
            list.extend(1i32.to_le_bytes());
        }
        list.push(0);
        attr(out, "channels", "chlist", &list);
        attr(out, "compression", "compression", &[0]);
        let mut win = Vec::new();
        for v in [0, 0, w - 1, h - 1] {
            win.extend(v.to_le_bytes());
        }
        attr(out, "dataWindow", "box2i", &win);
        if let Some(n) = name {
            attr(out, "name", "string", n.as_bytes());
            attr(out, "type", "string", b"scanlineimage");
            attr(out, "chunkCount", "int", &h.to_le_bytes());
        }
        out.push(0);
    }

    /// An uncompressed EXR: per part, the channels (sorted) and a value
    /// function of (channel index, x, y).
    fn exr(parts: &[(&str, &[(&str, i32)])], w: i32, h: i32, multipart: bool) -> Vec<u8> {
        let mut out = vec![0x76, 0x2f, 0x31, 0x01];
        out.extend((2u32 | if multipart { 0x1000 } else { 0 }).to_le_bytes());
        for (name, chans) in parts {
            header(&mut out, multipart.then_some(*name), chans, w, h);
        }
        if multipart {
            out.push(0);
        }
        let table_at = out.len();
        out.resize(table_at + parts.len() * h as usize * 8, 0);
        for (p, (_, chans)) in parts.iter().enumerate() {
            for y in 0..h {
                let at = out.len() as u64;
                let slot = table_at + (p * h as usize + y as usize) * 8;
                out[slot..slot + 8].copy_from_slice(&at.to_le_bytes());
                if multipart {
                    out.extend((p as i32).to_le_bytes());
                }
                out.extend(y.to_le_bytes());
                let mut data = Vec::new();
                for (ci, (_, t)) in chans.iter().enumerate() {
                    for x in 0..w {
                        let v = (p * 100 + ci * 10) as f32 + x as f32 + y as f32 * 0.5;
                        match t {
                            1 => data.extend(f32_to_half(v).to_le_bytes()),
                            _ => data.extend(v.to_le_bytes()),
                        }
                    }
                }
                out.extend((data.len() as i32).to_le_bytes());
                out.extend(data);
            }
        }
        out
    }

    fn f32_to_half(v: f32) -> u16 {
        // Enough for the small integers and halves used here.
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        if v == 0.0 {
            return sign;
        }
        let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
        let mant = ((bits >> 13) & 0x3ff) as u16;
        sign | ((exp as u16) << 10) | mant
    }

    fn no_inflate(_: &[u8], _: usize) -> Result<Vec<u8>, String> {
        Err("unexpected".into())
    }

    #[test]
    fn reads_single_and_multipart_scanline_exr() {
        let single = exr(&[("", &[("B", 2), ("G", 1), ("R", 2)])], 4, 3, false);
        let img = read_exr(&mut Cursor::new(&single), &|n| n != "G", &mut no_inflate).unwrap();
        assert_eq!((img.width, img.height), (4, 3));
        assert!(!img.channels.contains_key("G"));
        assert_eq!(img.channels["B"][4 + 1], 1.5, "x=1, y=1");
        assert_eq!(img.channels["R"][2 * 4 + 3], 20.0 + 3.0 + 1.0);

        let multi = exr(
            &[
                ("ViewLayer.Combined", &[("ViewLayer.Combined.R", 2)]),
                ("ViewLayer.Depth", &[("ViewLayer.Depth.Z", 1)]),
            ],
            3,
            2,
            true,
        );
        let (headers, multipart) = read_exr_headers(&mut Cursor::new(&multi)).unwrap();
        assert!(multipart);
        assert_eq!(headers[1].name.as_deref(), Some("ViewLayer.Depth"));
        assert_eq!(headers[1].channels[0].pixel_type, 1);
        let img = read_exr(
            &mut Cursor::new(&multi),
            &|n| n.ends_with(".Z"),
            &mut no_inflate,
        )
        .unwrap();
        assert_eq!(img.channels.len(), 1);
        assert_eq!(
            img.channels["ViewLayer.Depth.Z"],
            [100.0, 101.0, 102.0, 100.5, 101.5, 102.5]
        );
        assert!(read_exr(&mut Cursor::new(&multi[..40]), &|_| true, &mut no_inflate).is_err());
        assert!(read_exr(&mut Cursor::new(b"PNG....."), &|_| true, &mut no_inflate).is_err());
    }

    #[test]
    fn zip_blocks_are_unpredicted_and_deinterleaved() {
        let original: Vec<u8> = (0..37u32).map(|i| (i * 7 % 251) as u8).collect();
        // The compressor's forward transform.
        let mut split: Vec<u8> = original.iter().step_by(2).copied().collect();
        split.extend(original.iter().skip(1).step_by(2));
        let mut predicted = split.clone();
        for i in (1..predicted.len()).rev() {
            predicted[i] = split[i].wrapping_sub(split[i - 1]).wrapping_add(128);
        }
        exr_unpredict(&mut predicted);
        assert_eq!(predicted, original);
    }

    #[test]
    fn halves_convert_exactly() {
        assert_eq!(half_to_f32(0x3c00), 1.0);
        assert_eq!(half_to_f32(0xc000), -2.0);
        assert_eq!(half_to_f32(0x3800), 0.5);
        assert_eq!(half_to_f32(0x0001), 2f32.powi(-24));
        assert!(half_to_f32(0x7c00).is_infinite());
        assert!(half_to_f32(0x7e00).is_nan());
    }

    #[test]
    fn passes_become_png_samples() {
        let (s, range) = depth_gray(&[2.0, 4.0, 3.0, 1.0e10]);
        assert_eq!(range, Some((2.0, 4.0)));
        assert_eq!(s.data, [0, 65535, 32768, 65535], "background is far");
        assert_eq!((s.channels, s.depth), (1, 16));
        let (s, range) = depth_gray(&[1.0e10, f32::INFINITY]);
        assert!(range.is_none() && s.data == [65535, 65535]);

        let n = normal_rgb(&[-1.0], &[0.0], &[1.0]);
        assert_eq!(n.data, [0, 32768, 65535]);
        let (d, ranges) = data_rgb(&[&[0.0, 10.0], &[5.0, 5.0]], 2);
        assert_eq!(ranges, [(0.0, 10.0), (5.0, 5.0)]);
        assert_eq!(d.data, [0, 0, 0, 65535, 0, 0]);
        assert_eq!(uv_rgb(&[0.25], &[2.0]).data, [16384, 65535, 0]);
        let c = color_rgb(&[0.0], &[0.214_041], &[1.0], 8);
        assert_eq!(c.depth, 8);
        assert!((c.data[1] as f32 / 65535.0 - 0.5).abs() < 0.001);

        let (idx, counts) = index_rgb(&[0.0, 1.0, 1.0, 2.0, 3.0]);
        assert_eq!(counts, [(0, 1), (1, 2), (2, 1), (3, 1)]);
        assert_eq!(&idx.data[..3], &[0, 0, 0]);
        let colors: std::collections::HashSet<[u8; 3]> = (1..=12).map(id_color).collect();
        assert_eq!(colors.len(), 12, "distinct id colours");
        assert_eq!(idx.data[3] as u32, id_color(1)[0] as u32 * 257);

        let manifest_hash = 0xa8fc_e865u32;
        let bits = crypto_bits(manifest_hash);
        let (cr, counts) = crypto_rgb(&[f32::from_bits(bits), 0.0]);
        assert_eq!(counts, [(0, 1), (bits, 1)]);
        assert_eq!(cr.data[..3], hash_color(bits).map(|c| c as u16 * 257));
        assert_eq!(
            crypto_bits(0x0000_1234),
            0x0080_1234,
            "denormal exponent flipped"
        );
        assert_eq!(crypto_bits(0x7f80_0001), 0x7f00_0001);
    }

    /// Inflates a stream of stored blocks (what zlib_store writes).
    fn unstore(z: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 2;
        loop {
            let last = z[i] & 1;
            let len = u16::from_le_bytes([z[i + 1], z[i + 2]]) as usize;
            out.extend(&z[i + 5..i + 5 + len]);
            i += 5 + len;
            if last == 1 {
                break;
            }
        }
        assert_eq!(&z[i..i + 4], &adler32(&out).to_be_bytes());
        out
    }

    #[test]
    fn png_encoding_round_trips_through_stored_zlib() {
        assert_eq!(crc32(b"IEND"), 0xae42_6082);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        let big: Vec<u8> = (0..200_000u32).map(|i| (i % 253) as u8).collect();
        assert_eq!(unstore(&zlib_store(&big)), big);
        assert_eq!(unstore(&zlib_store(&[])), Vec::<u8>::new());

        let s = Samples {
            channels: 3,
            depth: 16,
            data: (0..2 * 3 * 3).map(|i| i as u16 * 3000).collect(),
        };
        let png = encode_png(3, 2, &s, &mut |d| Ok(zlib_store(d))).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR"));
        assert_eq!(&png[16..24], &[0, 0, 0, 3, 0, 0, 0, 2]);
        assert_eq!(&png[24..26], &[16, 2], "16-bit RGB");
        assert!(png.ends_with(b"IEND\xaeB`\x82"));
        let idat_len = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
        assert_eq!(&png[37..41], b"IDAT");
        let raw = unstore(&png[41..41 + idat_len]);
        // Undo the Sub filter and compare with the samples.
        let row_len = 3 * 3 * 2;
        let mut decoded = Vec::new();
        for y in 0..2 {
            let line = &raw[y * (row_len + 1)..(y + 1) * (row_len + 1)];
            assert_eq!(line[0], 1);
            let mut row = line[1..].to_vec();
            for i in 6..row_len {
                row[i] = row[i].wrapping_add(row[i - 6]);
            }
            decoded.extend(
                row.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| u16::from_be_bytes([b[0], b[1]])),
            );
        }
        assert_eq!(decoded, s.data);
        let gray = Samples {
            channels: 1,
            depth: 8,
            data: vec![0, 65535, 32768, 257],
        };
        let png = encode_png(2, 2, &gray, &mut |d| Ok(zlib_store(d))).unwrap();
        assert_eq!(&png[24..26], &[8, 0], "8-bit grey");
        let bad = encode_png(3, 3, &gray, &mut |d| Ok(zlib_store(d)));
        assert!(bad.is_err());
    }
}

#[cfg(test)]
mod checksum_tests {
    use super::{adler32, crc32};

    fn crc_reference(data: &[u8]) -> u32 {
        !data.iter().fold(!0u32, |mut c, &b| {
            c ^= b as u32;
            for _ in 0..8 {
                c = (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg());
            }
            c
        })
    }

    fn adler_reference(data: &[u8]) -> u32 {
        let (a, b) = data.iter().fold((1u64, 0u64), |(a, b), &x| {
            let a = (a + x as u64) % 65521;
            (a, (b + a) % 65521)
        });
        ((b << 16) | a) as u32
    }

    /// Every length around the block and run sizes, on noise and on the
    /// all-0xff input that drives the sums highest.
    #[test]
    fn checksums_match_the_byte_by_byte_definitions() {
        let noise: Vec<u8> = (0..20_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let ones = vec![0xffu8; 20_000];
        for data in [&noise, &ones] {
            for len in (0..80).chain([5551, 5552, 5553, 11_104, 11_137, 20_000]) {
                let d = &data[..len];
                assert_eq!(crc32(d), crc_reference(d), "crc32 of {len} bytes");
                assert_eq!(adler32(d), adler_reference(d), "adler32 of {len} bytes");
            }
        }
    }
}
