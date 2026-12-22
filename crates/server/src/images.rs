//! Turns the PNG tiles the bridge renders into one labelled, compressed image.

use anyhow::Context;
use image::{DynamicImage, ImageReader, Rgb, RgbImage, imageops::FilterType};
use std::io::Cursor;

/// 5x7 bitmap font, one row per byte, most significant of 5 bits on the left.
const GLYPHS: &[(char, [u8; 7])] = &[
    ('A', [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11]),
    ('B', [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E]),
    ('C', [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E]),
    ('D', [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E]),
    ('E', [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F]),
    ('F', [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10]),
    ('G', [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F]),
    ('H', [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11]),
    ('I', [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E]),
    ('J', [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C]),
    ('K', [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11]),
    ('L', [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F]),
    ('M', [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11]),
    ('N', [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11]),
    ('O', [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E]),
    ('P', [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10]),
    ('Q', [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D]),
    ('R', [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11]),
    ('S', [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E]),
    ('T', [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04]),
    ('U', [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E]),
    ('V', [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04]),
    ('W', [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11]),
    ('X', [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11]),
    ('Y', [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04]),
    ('Z', [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F]),
    ('0', [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E]),
    ('1', [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E]),
    ('2', [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F]),
    ('3', [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E]),
    ('4', [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02]),
    ('5', [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E]),
    ('6', [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E]),
    ('7', [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08]),
    ('8', [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E]),
    ('9', [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C]),
    ('-', [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00]),
    ('_', [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F]),
    ('.', [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C]),
    (':', [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00]),
    ('/', [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10]),
    ('+', [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00]),
];

const SCALE: u32 = 2;
const BAR: u32 = 7 * SCALE + 8;

fn draw_text(img: &mut RgbImage, x0: u32, y0: u32, text: &str, color: Rgb<u8>) {
    let mut x = x0;
    for ch in text.to_uppercase().chars() {
        if let Some((_, rows)) = GLYPHS.iter().find(|(c, _)| *c == ch) {
            for (ry, row) in rows.iter().enumerate() {
                for cx in 0..5u32 {
                    if row & (0x10 >> cx) != 0 {
                        for dy in 0..SCALE {
                            for dx in 0..SCALE {
                                let (px, py) = (x + cx * SCALE + dx, y0 + ry as u32 * SCALE + dy);
                                if px < img.width() && py < img.height() {
                                    img.put_pixel(px, py, color);
                                }
                            }
                        }
                    }
                }
            }
        }
        x += 6 * SCALE;
    }
}

fn to_jpeg(img: &RgbImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::with_capacity((img.width() * img.height() / 4) as usize);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode_image(img)?;
    Ok(out)
}

/// Drops the alpha channel by compositing over a grey checkerboard, so a
/// render with a transparent background does not come out as black.
pub(crate) fn flatten(img: DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let cell = (rgba.width().max(rgba.height()) / 48).max(8);
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let p = rgba.get_pixel(x, y).0;
        let a = p[3] as u32;
        if a == 255 {
            return Rgb([p[0], p[1], p[2]]);
        }
        let back: u32 = if (x / cell + y / cell).is_multiple_of(2) {
            150
        } else {
            110
        };
        let mix = |c: u8| ((c as u32 * a + back * (255 - a)) / 255) as u8;
        Rgb([mix(p[0]), mix(p[1]), mix(p[2])])
    })
}

fn fit(img: RgbImage, max_side: u32) -> RgbImage {
    let (w, h) = img.dimensions();
    let longest = w.max(h);
    if longest <= max_side {
        return img;
    }
    let k = max_side as f32 / longest as f32;
    let (nw, nh) = (
        ((w as f32 * k).round() as u32).max(1),
        ((h as f32 * k).round() as u32).max(1),
    );
    DynamicImage::ImageRgb8(img)
        .resize_exact(nw, nh, FilterType::Triangle)
        .to_rgb8()
}

/// Columns and rows of the near-square grid that holds n tiles.
pub fn sheet_grid(n: u32) -> (u32, u32) {
    let cols = (f64::from(n.max(1))).sqrt().ceil() as u32;
    (cols, n.max(1).div_ceil(cols))
}

/// Lays labelled tiles out on a near-square grid. Returns JPEG bytes.
pub fn contact_sheet(tiles: &[(String, Vec<u8>)], max_side: u32) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(!tiles.is_empty(), "no views to compose");
    let (cols, rows) = sheet_grid(tiles.len() as u32);
    let (mut width, mut height) = (1, 1);
    for (_, bytes) in tiles {
        let (w, h) = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()?
            .into_dimensions()
            .context("reading the dimensions of a view")?;
        width = width.max(w);
        height = height.max(h);
    }

    // Work at preview scale and decode one tile at a time. Keep labels at
    // their native size when there is room to draw them.
    let gap = 4u32;
    let longest = (u64::from(cols) * (u64::from(width) + u64::from(gap)))
        .max(u64::from(rows) * (u64::from(height) + u64::from(BAR + gap)))
        + u64::from(gap);
    let scale = (f64::from(max_side) / longest as f64).min(1.0);
    let scaled = |n: u32| (f64::from(n) * scale).floor() as u32;
    let gap = scaled(gap).max(1);
    let tw = scaled(width).max(1);
    let cell_height = scaled(height.saturating_add(BAR)).max(1);
    let bar = if cell_height >= BAR * 2 { BAR } else { 0 };
    let th = cell_height - bar;
    let (cw, ch) = (tw + gap, cell_height + gap);
    let mut sheet = RgbImage::from_pixel(cols * cw + gap, rows * ch + gap, Rgb([24, 24, 28]));
    for (i, (label, bytes)) in tiles.iter().enumerate() {
        let (c, r) = (i as u32 % cols, i as u32 / cols);
        let (x, y) = (gap + c * cw, gap + r * ch);
        if bar > 0 {
            let chars = tw.saturating_sub(8) / (6 * SCALE);
            let label: String = label.chars().take(chars as usize).collect();
            draw_text(&mut sheet, x + 4, y + 4, &label, Rgb([235, 235, 235]));
        }
        let tile = flatten(image::load_from_memory(bytes).context("decoding a view")?);
        let scale =
            (f64::from(tw) / f64::from(tile.width())).min(f64::from(th) / f64::from(tile.height()));
        let tile_limit = (f64::from(tile.width().max(tile.height())) * scale) as u32;
        let tile = fit(tile, tile_limit);
        image::imageops::replace(
            &mut sheet,
            &tile,
            (x + (tw - tile.width()) / 2) as i64,
            (y + bar) as i64,
        );
    }
    to_jpeg(&fit(sheet, max_side), 88)
}

pub(crate) fn to_png(img: &RgbImage) -> anyhow::Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

fn fill(img: &mut RgbImage, x0: i64, y0: i64, w: i64, h: i64, color: Rgb<u8>) {
    let (iw, ih) = (i64::from(img.width()), i64::from(img.height()));
    for y in y0.max(0)..(y0 + h).min(ih) {
        for x in x0.max(0)..(x0 + w).min(iw) {
            img.put_pixel(x as u32, y as u32, color);
        }
    }
}

/// Width in pixels of a label drawn by draw_text.
fn text_width(text: &str) -> u32 {
    (text.chars().count() as u32 * 6).saturating_sub(1) * SCALE
}

/// Marks each (name, x, y) with a cross and its name on a dark tag, kept
/// inside the picture. Returns PNG bytes.
pub fn draw_labels(bytes: &[u8], labels: &[(String, f64, f64)]) -> anyhow::Result<Vec<u8>> {
    let mut img = flatten(image::load_from_memory(bytes).context("decoding a view")?);
    let (iw, ih) = (i64::from(img.width()), i64::from(img.height()));
    let marker = Rgb([255, 214, 10]);
    let dark = Rgb([16, 16, 20]);
    for (name, x, y) in labels {
        let (x, y) = (x.round() as i64, y.round() as i64);
        // A cross with a dark outline reads on any background.
        fill(&mut img, x - 6, y - 2, 13, 5, dark);
        fill(&mut img, x - 2, y - 6, 5, 13, dark);
        fill(&mut img, x - 5, y - 1, 11, 3, marker);
        fill(&mut img, x - 1, y - 5, 3, 11, marker);
        let max_chars = ((iw - 8).max(6) / i64::from(6 * SCALE)) as usize;
        let text: String = name.chars().take(max_chars).collect();
        let (tw, th) = (i64::from(text_width(&text)) + 6, i64::from(7 * SCALE) + 6);
        // Beside the marker, or above or below it when neither side has room.
        let (tx, ty) = if x + 9 + tw <= iw {
            (x + 9, y - th / 2)
        } else if x - 9 - tw >= 0 {
            (x - 9 - tw, y - th / 2)
        } else if y + 9 + th <= ih {
            (x - tw / 2, y + 9)
        } else {
            (x - tw / 2, y - 9 - th)
        };
        let tx = tx.clamp(0, (iw - tw).max(0));
        let ty = ty.clamp(0, (ih - th).max(0));
        fill(&mut img, tx, ty, tw, th, dark);
        draw_text(
            &mut img,
            tx as u32 + 3,
            ty as u32 + 3,
            &text,
            Rgb([245, 245, 245]),
        );
    }
    to_png(&img)
}

/// How far two images are apart. Channel values are on a 0..1 scale.
#[derive(Debug, Clone, PartialEq)]
pub struct Difference {
    pub width: u32,
    pub height: u32,
    /// Mean absolute difference over every channel of every pixel.
    pub mae: f64,
    /// Root mean square difference over every channel of every pixel.
    pub rmse: f64,
    /// Largest difference of any channel.
    pub max_diff: f64,
    /// Pixels where some channel differs by more than 2/255.
    pub changed_pixels: u64,
    pub changed_pixel_pct: f64,
    /// The right image was resampled to the size of the left one.
    pub resized: bool,
    /// Factor the heatmap multiplies the difference by.
    pub gain: f64,
}

/// Black through red and yellow to white.
fn heat(t: f64) -> Rgb<u8> {
    let t = t.clamp(0.0, 1.0) * 3.0;
    let c = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Rgb([c(t), c(t - 1.0), c(t - 2.0)])
}

/// Compares two images and lays them out as [left | right | difference],
/// each panel labelled, the whole at most max_side wide. Returns the
/// metrics and the composite as PNG bytes.
pub fn compare(
    left: (&str, &[u8]),
    right: (&str, &[u8]),
    max_side: u32,
) -> anyhow::Result<(Difference, Vec<u8>)> {
    let a = flatten(image::load_from_memory(left.1).context("decoding the left image")?);
    let mut b = flatten(image::load_from_memory(right.1).context("decoding the right image")?);
    let (w, h) = a.dimensions();
    let resized = b.dimensions() != (w, h);
    if resized {
        b = DynamicImage::ImageRgb8(b)
            .resize_exact(w, h, FilterType::Triangle)
            .to_rgb8();
    }
    let mut peak = vec![0u8; (w * h) as usize];
    let (mut sum, mut sq, mut max, mut changed) = (0u64, 0u64, 0u8, 0u64);
    for (i, (pa, pb)) in a.pixels().zip(b.pixels()).enumerate() {
        let mut p = 0u8;
        for c in 0..3 {
            let d = pa.0[c].abs_diff(pb.0[c]);
            sum += u64::from(d);
            sq += u64::from(d) * u64::from(d);
            p = p.max(d);
        }
        if p > 2 {
            changed += 1;
        }
        max = max.max(p);
        peak[i] = p;
    }
    let samples = (u64::from(w) * u64::from(h) * 3).max(1) as f64;
    let pixels = (u64::from(w) * u64::from(h)).max(1) as f64;
    // Amplify so the largest difference is bright, but not past 32x, so
    // noise does not look like a change.
    let gain = if max == 0 {
        1.0
    } else {
        (255.0 / f64::from(max)).clamp(1.0, 32.0)
    };
    let diff = RgbImage::from_fn(w, h, |x, y| {
        heat(f64::from(peak[(y * w + x) as usize]) * gain / 255.0)
    });
    let metrics = Difference {
        width: w,
        height: h,
        mae: sum as f64 / samples / 255.0,
        rmse: (sq as f64 / samples).sqrt() / 255.0,
        max_diff: f64::from(max) / 255.0,
        changed_pixels: changed,
        changed_pixel_pct: changed as f64 * 100.0 / pixels,
        resized,
        gain,
    };

    let gap = 4u32;
    let panel = ((max_side.saturating_sub(4 * gap)) / 3).max(16);
    let panels = [
        (left.0.to_string(), a),
        (right.0.to_string(), b),
        (format!("diff x{}", gain.round()), diff),
    ];
    let panels: Vec<(String, RgbImage)> = panels
        .into_iter()
        .map(|(label, img)| (label, fit(img, panel)))
        .collect();
    let (pw, ph) = panels[0].1.dimensions();
    let bar = if pw >= 6 * SCALE * 4 { BAR } else { 0 };
    let mut sheet = RgbImage::from_pixel(3 * pw + 4 * gap, ph + bar + 2 * gap, Rgb([24, 24, 28]));
    for (i, (label, img)) in panels.iter().enumerate() {
        let x = gap + i as u32 * (pw + gap);
        if bar > 0 {
            let chars = pw.saturating_sub(8) / (6 * SCALE);
            let label: String = label.chars().take(chars as usize).collect();
            draw_text(&mut sheet, x + 4, gap + 4, &label, Rgb([235, 235, 235]));
        }
        image::imageops::replace(&mut sheet, img, i64::from(x), i64::from(gap + bar));
    }
    Ok((metrics, to_png(&sheet)?))
}

/// What the server adds to look's pictures: the labels the bridge projected,
/// drawn on their views, and for view=compare the difference metrics and
/// composite in place of the two images. Returns a line for the text.
pub fn look_overlays(
    tiles: &mut Vec<(String, Vec<u8>)>,
    data: &mut Option<serde_json::Value>,
    max_side: u32,
) -> anyhow::Result<Option<String>> {
    use serde_json::{Value, json};
    let Some(Value::Object(map)) = data else {
        return Ok(None);
    };
    // Overlay and stats come first: labels go on the composited picture.
    let review = crate::review::look_review(tiles, map)?;
    if map.contains_key("compare") {
        anyhow::ensure!(tiles.len() == 2, "compare needs two images");
        let (metrics, png) = compare(
            (&tiles[0].0, &tiles[0].1),
            (&tiles[1].0, &tiles[1].1),
            max_side,
        )?;
        let round = |v: f64| (v * 1e6).round() / 1e6;
        if let Some(Value::Object(c)) = map.get_mut("compare") {
            c.insert("size".into(), json!([metrics.width, metrics.height]));
            c.insert("mae".into(), json!(round(metrics.mae)));
            c.insert("rmse".into(), json!(round(metrics.rmse)));
            c.insert("max_diff".into(), json!(round(metrics.max_diff)));
            c.insert("changed_pixels".into(), json!(metrics.changed_pixels));
            c.insert(
                "changed_pixel_pct".into(),
                json!(round(metrics.changed_pixel_pct)),
            );
            c.insert("resized".into(), json!(metrics.resized));
            c.insert("heatmap_gain".into(), json!(round(metrics.gain)));
        }
        let line = format!(
            "{}x{}{}: MAE {:.5}, RMSE {:.5}, max diff {:.4} (0..1), {:.3}% of pixels changed (> 2/255). Heatmap x{}.",
            metrics.width,
            metrics.height,
            if metrics.resized {
                " (right image resampled to the left one's size)"
            } else {
                ""
            },
            metrics.mae,
            metrics.rmse,
            metrics.max_diff,
            metrics.changed_pixel_pct,
            metrics.gain.round()
        );
        *tiles = vec![("compare".into(), png)];
        return Ok(Some(line));
    }
    if let Some(Value::Array(labels)) = map.get("labels") {
        for (view, bytes) in tiles.iter_mut() {
            let marks: Vec<(String, f64, f64)> = labels
                .iter()
                .filter(|l| l["view"] == view.as_str() && l["in_view"] == true)
                .filter_map(|l| {
                    Some((
                        l["object"].as_str()?.to_string(),
                        l["x"].as_f64()?,
                        l["y"].as_f64()?,
                    ))
                })
                .collect();
            if !marks.is_empty() {
                *bytes = draw_labels(bytes, &marks)?;
            }
        }
    }
    Ok(review)
}

/// Shrinks one image for preview. Returns JPEG bytes.
pub fn preview(bytes: &[u8], max_side: u32) -> anyhow::Result<Vec<u8>> {
    // A JPEG that already fits goes out as it is.
    if image::guess_format(bytes).ok() == Some(image::ImageFormat::Jpeg)
        && let Ok((w, h)) =
            image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Jpeg)
                .into_dimensions()
        && w.max(h) <= max_side
    {
        return Ok(bytes.to_vec());
    }
    let img = flatten(image::load_from_memory(bytes).context("decoding the image")?);
    to_jpeg(&fit(img, max_side), 88)
}

/// The pixels a normalized crop [x0, y0, x1, y1] (top-left origin) covers
/// in an image of `full` size: half-open [x0, y0, x1, y1], at least 1x1.
pub fn crop_rect(full: [u32; 2], [x0, y0, x1, y1]: [f32; 4]) -> [u32; 4] {
    let px = ((x0 * full[0] as f32).floor() as u32).min(full[0].saturating_sub(1));
    let py = ((y0 * full[1] as f32).floor() as u32).min(full[1].saturating_sub(1));
    let pw = (((x1 - x0) * full[0] as f32).round() as u32)
        .max(1)
        .min(full[0].saturating_sub(px));
    let ph = (((y1 - y0) * full[1] as f32).round() as u32)
        .max(1)
        .min(full[1].saturating_sub(py));
    [px, py, px + pw, py + ph]
}

/// Encodes one rendered image (PNG/JPEG/BMP/etc.), optionally cropping to a
/// normalized [x0, y0, x1, y1] rectangle (top-left origin), as a scaled JPEG.
/// Returns (jpeg_bytes, full_size, preview_size).
pub fn crop_preview(
    bytes: &[u8],
    crop: Option<[f32; 4]>,
    max_side: u32,
) -> anyhow::Result<(Vec<u8>, [u32; 2], [u32; 2])> {
    let mut img = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .decode()
        .context("decoding rendered image")?;
    let full = [img.width(), img.height()];
    if let Some([x0, y0, x1, y1]) = crop {
        anyhow::ensure!(
            (0.0..=1.0).contains(&x0)
                && (0.0..=1.0).contains(&y0)
                && (0.0..=1.0).contains(&x1)
                && (0.0..=1.0).contains(&y1)
                && x1 > x0
                && y1 > y0,
            "crop must be [x0, y0, x1, y1] within 0..1 with x1 > x0 and y1 > y0"
        );
        let [px, py, x_end, y_end] = crop_rect(full, [x0, y0, x1, y1]);
        img = img.crop_imm(px, py, x_end - px, y_end - py);
    }
    let flat = fit(flatten(img), max_side.max(1));
    let preview_size = [flat.width(), flat.height()];
    Ok((to_jpeg(&flat, 85)?, full, preview_size))
}

/// Decoded bytes one call may spend on `pixels_sha256` (1 GiB): files past
/// it are reported as not hashed instead of being read or decoded.
pub const PIXEL_BUDGET: u64 = 1 << 30;

/// What the PNG decoder may allocate beyond the pixels themselves (an ICC
/// profile, text chunks, row buffers): the PNG crate's own default.
const DECODER_ALLOWANCE: u64 = 64 << 20;

/// PNG chunks that change how the stored samples display: colour space,
/// transfer, primaries, significant bits and HDR metadata. Their data is
/// hashed in this order whatever the order in the file. The ICC profile is
/// hashed decompressed (its name and compression are left out) and EXIF only
/// through its orientation; text, time and other metadata are left out.
const DISPLAY_CHUNKS: [&[u8; 4]; 7] = [
    b"cICP", b"sRGB", b"gAMA", b"cHRM", b"sBIT", b"mDCV", b"cLLI",
];

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// The decoded-pixel hash of one PNG.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PixelHash {
    pub sha256: String,
    pub width: u32,
    pub height: u32,
    /// The decoded sample layout: gray8, gray_alpha8, rgb8, rgba8 or their
    /// 16-bit forms.
    pub format: &'static str,
}

/// Why a file has no pixel hash. `current_sha256` is set when the file on
/// disk no longer has the sha256 that was recorded for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PixelSkip {
    pub note: String,
    pub current_sha256: Option<String>,
}

impl From<String> for PixelSkip {
    fn from(note: String) -> Self {
        Self {
            note,
            current_sha256: None,
        }
    }
}

impl From<&str> for PixelSkip {
    fn from(note: &str) -> Self {
        note.to_string().into()
    }
}

pub type Pixels = Result<PixelHash, PixelSkip>;

/// Pixel hashes already computed, by the file sha256 they belong to: a
/// render job's outputs are decoded once however often they are polled
/// (while the cache holds fewer than `MAX` entries).
#[derive(Default)]
pub struct PixelCache(std::sync::Mutex<std::collections::HashMap<String, PixelHash>>);

impl PixelCache {
    const MAX: usize = 4096;

    fn get(&self, sha: &str) -> Option<PixelHash> {
        self.0.lock().ok()?.get(&sha.to_ascii_lowercase()).cloned()
    }

    fn put(&self, sha: &str, hash: &PixelHash) {
        if let Ok(mut map) = self.0.lock() {
            if map.len() >= Self::MAX {
                map.clear();
            }
            map.insert(sha.to_ascii_lowercase(), hash.clone());
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn budget_used_up() -> String {
    format!(
        "this call's {PIXEL_BUDGET}-byte pixel budget is used up; hash fewer or smaller files per call"
    )
}

/// What a PNG's chunks say about how its samples display: the first of
/// each display chunk, the iCCP chunk and the eXIf chunk. Fixed size, so a
/// file of many chunks costs no memory beyond its bytes.
#[derive(Default)]
struct PngMeta<'a> {
    display: [Option<&'a [u8]>; DISPLAY_CHUNKS.len()],
    iccp: Option<&'a [u8]>,
    /// The first eXIf chunk's orientation, parsed once: `None` before an
    /// eXIf is seen, `Some(None)` for one without a valid orientation.
    exif: Option<Option<image::metadata::Orientation>>,
}

/// Walks a PNG's chunks in constant extra space, checking that every chunk
/// fits and that IEND ends the file. A display chunk or iCCP repeated with
/// other data, or an eXIf repeated with another orientation, is refused:
/// which one applies is unclear. Identical repeats count once.
fn png_meta(bytes: &[u8]) -> Result<PngMeta<'_>, String> {
    use image::metadata::Orientation;
    let mut meta = PngMeta::default();
    let mut at = PNG_SIGNATURE.len();
    fn keep<'a>(slot: &mut Option<&'a [u8]>, data: &'a [u8], kind: &[u8]) -> Result<(), String> {
        match *slot {
            None => {
                *slot = Some(data);
                Ok(())
            }
            Some(first) if first == data => Ok(()),
            Some(_) => Err(format!(
                "the PNG repeats its {} chunk with different data",
                String::from_utf8_lossy(kind)
            )),
        }
    }
    while at < bytes.len() {
        let header = bytes
            .get(at..at + 8)
            .ok_or("the PNG ends inside a chunk header")?;
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let end = at
            .checked_add(12)
            .and_then(|e| e.checked_add(len))
            .filter(|&e| e <= bytes.len())
            .ok_or("the PNG ends inside a chunk")?;
        let kind = &header[4..8];
        let data = &bytes[at + 8..end - 4];
        if let Some(i) = DISPLAY_CHUNKS.iter().position(|c| c.as_slice() == kind) {
            keep(&mut meta.display[i], data, kind)?;
        } else if kind == b"iCCP" {
            keep(&mut meta.iccp, data, kind)?;
        } else if kind == b"eXIf" {
            let orientation = Orientation::from_exif_chunk(data);
            match meta.exif {
                None => meta.exif = Some(orientation),
                Some(first) if first != orientation => {
                    return Err("the PNG has two eXIf chunks with different orientations".into());
                }
                Some(_) => {}
            }
        } else if kind == b"IEND" {
            return Ok(meta);
        }
        at = end;
    }
    Err("the PNG has no IEND chunk".into())
}

/// SHA-256 of a PNG's decoded pixels. 8- and 16-bit samples are kept as
/// stored (16-bit big-endian, as in the file), palettes and transparency
/// keys are expanded by the decoder, nothing is converted or colour
/// managed, and the samples stay in stored order: EXIF orientation (read
/// with the image crate) is hashed as a value, not applied. The hash covers
/// a version tag, the sample format, width, height, orientation, the
/// display chunks, the decompressed ICC profile and the samples. `budget`
/// is the decoded size this call may still spend; it is reduced only by an
/// image that was decoded.
pub fn pixels_sha256(bytes: &[u8], budget: &mut u64) -> Result<PixelHash, String> {
    use image::{ColorType, ImageDecoder, codecs::png::PngDecoder, metadata::Orientation};
    use sha2::{Digest, Sha256};
    if *budget == 0 {
        return Err(budget_used_up());
    }
    if !bytes.starts_with(PNG_SIGNATURE) {
        return Err("not a PNG file".into());
    }
    let meta = png_meta(bytes)?;
    let mut limits = image::Limits::no_limits();
    limits.max_alloc = Some(budget.saturating_add(DECODER_ALLOWANCE));
    let mut decoder = PngDecoder::with_limits(Cursor::new(bytes), limits)
        .map_err(|e| format!("cannot decode the PNG: {e}"))?;
    if decoder.is_apng().map_err(|e| e.to_string())? {
        return Err("an animated PNG: only single images are hashed".into());
    }
    let total = decoder.total_bytes();
    if total > *budget {
        return Err(format!(
            "decoding needs {total} bytes, more than the {} left of this call's {PIXEL_BUDGET}-byte pixel budget",
            *budget
        ));
    }
    let (width, height) = decoder.dimensions();
    let color = decoder.color_type();
    let format = match color {
        ColorType::L8 => "gray8",
        ColorType::La8 => "gray_alpha8",
        ColorType::Rgb8 => "rgb8",
        ColorType::Rgba8 => "rgba8",
        ColorType::L16 => "gray16",
        ColorType::La16 => "gray_alpha16",
        ColorType::Rgb16 => "rgb16",
        ColorType::Rgba16 => "rgba16",
        other => return Err(format!("unexpected decoded sample format {other:?}")),
    };
    // The decoder drops an iCCP it cannot read: such a chunk is kept raw.
    let icc = decoder.icc_profile().map_err(|e| e.to_string())?;
    let raw_iccp = meta.iccp;
    // An eXIf after the image data is not seen by the decoder, so the walk
    // above finds it wherever it is.
    let orientation = meta.exif.flatten().unwrap_or(Orientation::NoTransforms);
    let size = usize::try_from(total).map_err(|_| "the image is too large to decode")?;
    let mut samples = vec![0u8; size];
    decoder
        .read_image(&mut samples)
        .map_err(|e| format!("cannot decode the PNG: {e}"))?;
    *budget -= total;
    if color.bytes_per_pixel() / color.channel_count() == 2 {
        // The decoder hands out native-endian samples; hash the file's order.
        for pair in samples.chunks_exact_mut(2) {
            let be = u16::from_ne_bytes([pair[0], pair[1]]).to_be_bytes();
            pair.copy_from_slice(&be);
        }
    }
    let mut hasher = Sha256::new();
    let mut field = |tag: &[u8], data: &[u8]| {
        hasher.update(tag);
        hasher.update((data.len() as u64).to_be_bytes());
        hasher.update(data);
    };
    field(b"bmcp-pixels-v2", format.as_bytes());
    field(
        b"size",
        &[width.to_be_bytes(), height.to_be_bytes()].concat(),
    );
    field(b"orientation", &[orientation.to_exif()]);
    for (kind, data) in DISPLAY_CHUNKS.iter().zip(meta.display) {
        if let Some(data) = data {
            field(kind.as_slice(), data);
        }
    }
    match (&icc, raw_iccp) {
        (Some(profile), _) => field(b"icc", profile),
        (None, Some(raw)) => field(b"iCCP-unread", raw),
        (None, None) => {}
    }
    field(b"samples", &samples);
    Ok(PixelHash {
        sha256: hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        width,
        height,
        format,
    })
}

fn is_png_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
}

fn not_png(path: &std::path::Path) -> PixelSkip {
    format!(
        "{} is not a PNG; only PNG files get a pixel hash",
        path.file_name().unwrap_or_default().to_string_lossy()
    )
    .into()
}

/// The pixel hash of `bytes` read from `path`, given only when they are
/// the file `recorded` (its sha256) describes: a file changed since then is
/// reported with its current sha256, never hashed in its place.
pub fn pixels_of_bytes(
    path: &std::path::Path,
    bytes: &[u8],
    recorded: Option<&str>,
    cache: Option<&PixelCache>,
    budget: &mut u64,
) -> Pixels {
    if !is_png_path(path) {
        return Err(not_png(path));
    }
    let Some(recorded) = recorded else {
        return Err("no file sha256 was recorded for it".into());
    };
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(recorded) {
        return Err(PixelSkip {
            note: format!(
                "the file changed after its sha256 was recorded (recorded sha256={}, current sha256={actual})",
                recorded.to_ascii_lowercase()
            ),
            current_sha256: Some(actual),
        });
    }
    if let Some(hit) = cache.and_then(|c| c.get(&actual)) {
        return Ok(hit);
    }
    let hash = pixels_sha256(bytes, budget)?;
    if let Some(c) = cache {
        c.put(&actual, &hash);
    }
    Ok(hash)
}

/// [`pixels_of_bytes`] for a file on disk. A cached hash of the recorded
/// sha256 is used without reading the file again; a file larger than the
/// budget left is not read.
pub fn pixels_of_file(
    path: &std::path::Path,
    recorded: Option<&str>,
    cache: Option<&PixelCache>,
    budget: &mut u64,
) -> Pixels {
    if !is_png_path(path) {
        return Err(not_png(path));
    }
    if let (Some(c), Some(sha)) = (cache, recorded)
        && let Some(hit) = c.get(sha)
    {
        return Ok(hit);
    }
    let size = std::fs::metadata(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .len();
    if *budget == 0 {
        return Err(budget_used_up().into());
    }
    if size > *budget {
        return Err(format!(
            "the file ({size} bytes) is larger than the {} bytes left of this call's pixel budget",
            *budget
        )
        .into());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    pixels_of_bytes(path, &bytes, recorded, cache, budget)
}

/// Size, sha256 and pixel hash of a file this call has just written,
/// reading it at most once. A PNG within the budget is read whole and its
/// bytes are returned for reuse; anything else, and a PNG past the budget,
/// is hashed by `stream` (size and sha256) without being loaded.
pub fn output_hashes(
    path: &std::path::Path,
    budget: &mut u64,
    stream: impl Fn(&std::path::Path) -> anyhow::Result<(u64, String)>,
) -> anyhow::Result<(u64, String, Pixels, Option<Vec<u8>>)> {
    use anyhow::Context;
    if !is_png_path(path) {
        let (size, sha) = stream(path)?;
        return Ok((size, sha, Err(not_png(path)), None));
    }
    let size = std::fs::metadata(path)
        .with_context(|| format!("reading {}", path.display()))?
        .len();
    if *budget == 0 || size > *budget {
        let (size, sha) = stream(path)?;
        let note = if *budget == 0 {
            budget_used_up()
        } else {
            format!(
                "the file ({size} bytes) is larger than the {} bytes left of this call's pixel budget",
                *budget
            )
        };
        return Ok((size, sha, Err(note.into()), None));
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let sha = sha256_hex(&bytes);
    let pixels = pixels_sha256(&bytes, budget).map_err(PixelSkip::from);
    Ok((bytes.len() as u64, sha, pixels, Some(bytes)))
}

/// One phrase for a reply's text: `pixels_sha256=<hash>`, or why there is
/// none.
pub fn pixels_text(pixels: &Pixels) -> String {
    match pixels {
        Ok(h) => format!("pixels_sha256={}", h.sha256),
        Err(skip) => format!("no pixels_sha256: {}", skip.note),
    }
}

/// Writes a pixel hash, or why there is none, into a reply entry that
/// carries a file sha256: `pixels_sha256`, `pixel_size` and `pixel_format`,
/// or `pixels_sha256: null` with `pixels_note` (and `current_sha256` when
/// the file changed). Fields of the other case are removed. The entry's
/// `sha256` is left as recorded.
pub fn annotate(entry: &mut serde_json::Value, pixels: &Pixels) {
    let Some(obj) = entry.as_object_mut() else {
        return;
    };
    match pixels {
        Ok(h) => {
            obj.insert("pixels_sha256".into(), serde_json::json!(h.sha256));
            obj.insert("pixel_size".into(), serde_json::json!([h.width, h.height]));
            obj.insert("pixel_format".into(), serde_json::json!(h.format));
            obj.remove("pixels_note");
            obj.remove("current_sha256");
        }
        Err(skip) => {
            obj.insert("pixels_sha256".into(), serde_json::Value::Null);
            obj.insert("pixels_note".into(), serde_json::json!(skip.note));
            obj.remove("pixel_size");
            obj.remove("pixel_format");
            match &skip.current_sha256 {
                Some(sha) => obj.insert("current_sha256".into(), serde_json::json!(sha)),
                None => obj.remove("current_sha256"),
            };
        }
    }
}

/// Adds pixel hashes to the finished cells of a render reply or job status
/// (`cells[].output` and the pass files in `cells[].files[]`), next to each
/// recorded `sha256`. Entries without a file sha256 are left alone. With
/// `unavailable`, every entry gets that note instead (a remote Blender's
/// files are not on this disk). Returns one text line per hashed cell.
pub fn annotate_cells(
    data: &mut serde_json::Value,
    cache: Option<&PixelCache>,
    unavailable: Option<&str>,
) -> Vec<String> {
    let mut budget = PIXEL_BUDGET;
    let mut lines = Vec::new();
    let Some(cells) = data.get_mut("cells").and_then(|c| c.as_array_mut()) else {
        return lines;
    };
    let hash = |path: &str, sha: &str, budget: &mut u64| -> Pixels {
        match unavailable {
            Some(why) => Err(why.into()),
            None if path.ends_with('#') => {
                Err("an animation's output pattern is not one file".into())
            }
            None => pixels_of_file(std::path::Path::new(path), Some(sha), cache, budget),
        }
    };
    for cell in cells.iter_mut() {
        if !matches!(cell["state"].as_str(), None | Some("succeeded" | "skipped")) {
            continue;
        }
        if let (Some(path), Some(sha)) = (cell["output"].as_str(), cell["sha256"].as_str()) {
            let result = hash(path, sha, &mut budget);
            let camera = cell["camera"].as_str().unwrap_or("?").to_string();
            lines.push(match &result {
                Ok(h) => format!("pixels_sha256 {camera}: {}", h.sha256),
                Err(skip) if skip.current_sha256.is_some() => {
                    format!("WARNING {camera}: {}; no pixels_sha256", skip.note)
                }
                Err(skip) => format!("pixels_sha256 {camera}: none ({})", skip.note),
            });
            annotate(cell, &result);
        }
        for file in cell
            .get_mut("files")
            .and_then(|f| f.as_array_mut())
            .into_iter()
            .flatten()
        {
            if let (Some(path), Some(sha)) = (file["path"].as_str(), file["sha256"].as_str()) {
                let result = hash(path, sha, &mut budget);
                annotate(file, &result);
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};
    use serde_json::{Value, json};

    fn png(img: DynamicImage) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn transparent_pixels_become_a_checkerboard() {
        let mut img = RgbaImage::from_pixel(64, 64, Rgba([0, 0, 0, 0]));
        img.put_pixel(1, 1, Rgba([200, 10, 10, 255]));
        let flat = flatten(DynamicImage::ImageRgba8(img));
        assert_eq!(flat.get_pixel(1, 1).0, [200, 10, 10]);
        assert_eq!(flat.get_pixel(0, 0).0, [150, 150, 150]);
        assert_eq!(flat.get_pixel(8, 0).0, [110, 110, 110]);
    }

    #[test]
    fn sheets_and_previews_decode_as_jpeg() {
        let tile = png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            40,
            30,
            Rgb([10, 200, 30]),
        )));
        let sheet = contact_sheet(
            &[("front".into(), tile.clone()), ("top".into(), tile.clone())],
            2048,
        )
        .unwrap();
        let decoded = image::load_from_memory(&sheet).unwrap();
        assert!(decoded.width() > 80 && decoded.height() > 30);
        let small_sheet = contact_sheet(
            &[("front".into(), tile.clone()), ("top".into(), tile.clone())],
            32,
        )
        .unwrap();
        let decoded = image::load_from_memory(&small_sheet).unwrap();
        assert!((25..=32).contains(&decoded.width().max(decoded.height())));
        let jpeg = preview(&tile, 64).unwrap();
        assert_eq!(
            preview(&jpeg, 64).unwrap(),
            jpeg,
            "a fitting JPEG passes through"
        );
        let small = preview(&tile, 20).unwrap();
        let decoded = image::load_from_memory(&small).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (20, 15));
    }

    #[test]
    fn sheets_lay_views_on_a_near_square_labelled_grid() {
        assert_eq!(sheet_grid(1), (1, 1));
        assert_eq!(sheet_grid(3), (2, 2));
        assert_eq!(sheet_grid(4), (2, 2));
        assert_eq!(sheet_grid(5), (3, 2));
        assert_eq!(sheet_grid(24), (5, 5));
        // Three viewpoints of different shapes: wide, tall and square.
        let tile = |w, h| {
            png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
                w,
                h,
                Rgb([10, 120, 200]),
            )))
        };
        let tiles = vec![
            ("HERO".to_string(), tile(160, 90)),
            ("KITCHEN".to_string(), tile(90, 160)),
            ("TOP".to_string(), tile(100, 100)),
        ];
        let sheet = contact_sheet(&tiles, 4096).unwrap();
        let img = image::load_from_memory(&sheet).unwrap().to_rgb8();
        // Two columns of cells as wide as the widest tile, two rows as tall
        // as the tallest one plus its label bar.
        assert_eq!(img.width(), 2 * (160 + 4) + 4);
        assert_eq!(img.height(), 2 * (160 + BAR + 4) + 4);
        // Each of the three cells has a label (light pixels in its bar);
        // the fourth cell stays empty.
        let lit = |x0: u32, y0: u32| {
            (y0..y0 + BAR)
                .flat_map(|y| (x0..x0 + 160).map(move |x| (x, y)))
                .any(|(x, y)| img.get_pixel(x, y).0[0] > 180)
        };
        let (cw, ch) = (164, 160 + BAR + 4);
        assert!(lit(4, 4) && lit(4 + cw, 4) && lit(4, 4 + ch));
        assert!(!lit(4 + cw, 4 + ch));
    }

    #[test]
    fn labels_are_drawn_where_the_bridge_projected_them() {
        let tile = png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            128,
            64,
            Rgb([40, 40, 40]),
        )));
        let marked = draw_labels(&tile, &[("Cube".into(), 20.0, 24.0)]).unwrap();
        let img = image::load_from_memory(&marked).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (128, 64));
        assert_eq!(img.get_pixel(20, 24).0, [255, 214, 10], "the marker");
        assert_eq!(img.get_pixel(2, 2).0, [40, 40, 40], "untouched");
        assert_eq!(img.get_pixel(40, 24).0, [16, 16, 20], "the tag");
        // A label at the right edge flips to the left of its marker.
        let edge = draw_labels(&tile, &[("Cube".into(), 126.0, 24.0)]).unwrap();
        let img = image::load_from_memory(&edge).unwrap().to_rgb8();
        assert_eq!(img.get_pixel(126, 24).0, [255, 214, 10]);
        assert_eq!(img.get_pixel(100, 24).0, [16, 16, 20]);
    }

    #[test]
    fn comparisons_measure_and_lay_out_three_panels() {
        let a = RgbImage::from_pixel(40, 30, Rgb([100, 100, 100]));
        let mut b = a.clone();
        b.put_pixel(0, 0, Rgb([200, 100, 100]));
        b.put_pixel(1, 0, Rgb([101, 100, 100]));
        let (pa, pb) = (
            png(DynamicImage::ImageRgb8(a)),
            png(DynamicImage::ImageRgb8(b)),
        );
        let (same, _) = compare(("a", &pa), ("a", &pa), 1024).unwrap();
        assert_eq!((same.mae, same.rmse, same.max_diff), (0.0, 0.0, 0.0));
        assert_eq!(same.changed_pixels, 0);
        let (d, sheet) = compare(("a", &pa), ("b", &pb), 1024).unwrap();
        let samples = 40.0 * 30.0 * 3.0;
        assert!((d.mae - 101.0 / samples / 255.0).abs() < 1e-12);
        assert!((d.rmse - ((10000.0 + 1.0) / samples).sqrt() / 255.0).abs() < 1e-12);
        assert!((d.max_diff - 100.0 / 255.0).abs() < 1e-12);
        assert_eq!(d.changed_pixels, 1, "a 1/255 change is noise");
        assert!((d.changed_pixel_pct - 100.0 / 1200.0).abs() < 1e-9);
        assert!(!d.resized);
        let sheet = image::load_from_memory(&sheet).unwrap();
        assert!(sheet.width() > 3 * 40 && sheet.height() > 30);

        let small = png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            20,
            15,
            Rgb([100, 100, 100]),
        )));
        let (r, _) = compare(("a", &pa), ("small", &small), 1024).unwrap();
        assert!(r.resized && r.mae < 1e-9);
    }

    #[test]
    fn crop_rects_are_half_open_pixels_inside_the_image() {
        assert_eq!(crop_rect([96, 64], [0.0, 0.0, 0.5, 0.5]), [0, 0, 48, 32]);
        assert_eq!(crop_rect([96, 64], [0.0, 0.0, 1.0, 1.0]), [0, 0, 96, 64]);
        assert_eq!(
            crop_rect([100, 50], [0.25, 0.5, 0.75, 1.0]),
            [25, 25, 75, 50]
        );
        assert_eq!(
            crop_rect([10, 10], [0.999, 0.999, 1.0, 1.0]),
            [9, 9, 10, 10],
            "at least one pixel"
        );
        assert_eq!(crop_rect([10, 10], [1.0, 1.0, 1.0, 1.0]), [9, 9, 10, 10]);
        // 16-bit pass PNGs decode for previews too.
        let mut img = image::ImageBuffer::<image::Luma<u16>, Vec<u16>>::new(8, 4);
        img.put_pixel(1, 1, image::Luma([65535]));
        let bytes = png(DynamicImage::ImageLuma16(img));
        let (_, full, prev) = crop_preview(&bytes, Some([0.0, 0.0, 0.5, 0.5]), 64).unwrap();
        assert_eq!((full, prev), ([8, 4], [4, 2]));
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// `png` with a chunk added right after IHDR (or before IEND).
    fn with_chunk(png: &[u8], kind: &[u8; 4], data: &[u8], at_end: bool) -> Vec<u8> {
        let mut chunk = (data.len() as u32).to_be_bytes().to_vec();
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(data);
        let crc = crc32(&chunk[4..]);
        chunk.extend_from_slice(&crc.to_be_bytes());
        let at = if at_end { png.len() - 12 } else { 33 };
        [&png[..at], &chunk[..], &png[at..]].concat()
    }

    fn rgba(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        png(DynamicImage::ImageRgba8(RgbaImage::from_fn(
            w,
            h,
            |x, y| Rgba(f(x, y)),
        )))
    }

    fn px(bytes: &[u8]) -> Result<PixelHash, String> {
        let mut budget = PIXEL_BUDGET;
        pixels_sha256(bytes, &mut budget)
    }

    #[test]
    fn metadata_chunks_change_the_file_hash_but_not_the_pixel_hash() {
        let plain = rgba(5, 3, |x, y| [x as u8 * 40, y as u8 * 60, 7, 255]);
        let a = with_chunk(&plain, b"tEXt", b"Date\x002026/01/01 10:00:00", false);
        let b = with_chunk(&plain, b"tEXt", b"Date\x002026/01/02 11:30:00", true);
        let b = with_chunk(&b, b"tIME", &[7, 234, 1, 2, 11, 30, 0], false);
        assert_ne!(sha256_hex(&a), sha256_hex(&b));
        let (ha, hb) = (px(&a).unwrap(), px(&b).unwrap());
        assert_eq!(ha, hb);
        assert_eq!(ha, px(&plain).unwrap());
        assert_eq!((ha.width, ha.height, ha.format), (5, 3, "rgba8"));
        assert_eq!(ha.sha256.len(), 64);
    }

    #[test]
    fn one_changed_sample_changes_the_pixel_hash() {
        let a = rgba(4, 4, |_, _| [100, 100, 100, 255]);
        let b = rgba(4, 4, |x, y| {
            [100, 100, if (x, y) == (3, 2) { 101 } else { 100 }, 255]
        });
        assert_ne!(px(&a).unwrap().sha256, px(&b).unwrap().sha256);
    }

    #[test]
    fn shape_and_sample_format_are_part_of_the_hash() {
        let row = |w, h| {
            png(DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |_, _| {
                Rgb([9, 8, 7])
            })))
        };
        assert_ne!(
            px(&row(2, 1)).unwrap().sha256,
            px(&row(1, 2)).unwrap().sha256
        );
        // Grey 0..=255 as rgb8 vs the same bytes as gray8 of three times the width.
        let grey = png(DynamicImage::ImageLuma8(image::GrayImage::from_fn(
            6,
            1,
            |x, _| image::Luma([[9u8, 8, 7][x as usize % 3]]),
        )));
        let g = px(&grey).unwrap();
        assert_eq!(g.format, "gray8");
        assert_ne!(g.sha256, px(&row(2, 1)).unwrap().sha256);
    }

    #[test]
    fn sixteen_bit_samples_are_hashed_unreduced_in_file_order() {
        let img = |low: u16| {
            png(DynamicImage::ImageRgba16(image::ImageBuffer::from_fn(
                2,
                1,
                |x, _| Rgba([0x1234, 0xabcd, 0x0100 + low * x as u16, 0xffff]),
            )))
        };
        let (a, b) = (px(&img(0)).unwrap(), px(&img(1)).unwrap());
        assert_eq!(a.format, "rgba16");
        // The two differ only in the low byte of one 16-bit sample.
        assert_ne!(a.sha256, b.sha256);
        let mut pre = Vec::new();
        let mut field = |tag: &[u8], data: &[u8]| {
            pre.extend_from_slice(tag);
            pre.extend_from_slice(&(data.len() as u64).to_be_bytes());
            pre.extend_from_slice(data);
        };
        field(b"bmcp-pixels-v2", b"rgba16");
        field(b"size", &[0, 0, 0, 2, 0, 0, 0, 1]);
        field(b"orientation", &[1]);
        let samples: Vec<u8> = [
            0x1234u16, 0xabcd, 0x0100, 0xffff, 0x1234, 0xabcd, 0x0101, 0xffff,
        ]
        .iter()
        .flat_map(|v| v.to_be_bytes())
        .collect();
        field(b"samples", &samples);
        assert_eq!(b.sha256, sha256_hex(&pre));
    }

    #[test]
    fn colour_chunks_and_transparency_keys_count_text_does_not() {
        let plain = png(DynamicImage::ImageRgb8(RgbImage::from_fn(3, 2, |x, _| {
            Rgb([x as u8, 50, 60])
        })));
        let base = px(&plain).unwrap();
        for (kind, data) in [
            (b"gAMA", &[0u8, 0, 0xb1, 0x8f][..]),
            (b"sRGB", &[0u8][..]),
            (b"cICP", &[1u8, 13, 0, 1][..]),
            (b"iCCP", &b"p\0\0x"[..]),
        ] {
            let tagged = px(&with_chunk(&plain, kind, data, false)).unwrap();
            assert_ne!(
                tagged.sha256,
                base.sha256,
                "{}",
                String::from_utf8_lossy(kind)
            );
        }
        let g1 = with_chunk(&plain, b"gAMA", &[0, 0, 0xb1, 0x8f], false);
        let g2 = with_chunk(&plain, b"gAMA", &[0, 1, 0x86, 0xa0], false);
        assert_ne!(px(&g1).unwrap().sha256, px(&g2).unwrap().sha256);
        // tRNS becomes an alpha channel in the decoded samples.
        let keyed = px(&with_chunk(&plain, b"tRNS", &[0, 1, 0, 50, 0, 60], false)).unwrap();
        assert_eq!(keyed.format, "rgba8");
        assert_ne!(keyed.sha256, base.sha256);
        let texts = with_chunk(&plain, b"zTXt", b"Comment\0\0x", false);
        assert_eq!(px(&texts).unwrap(), base);
    }

    #[test]
    fn unusable_inputs_get_no_pixel_hash() {
        let good = rgba(4, 4, |_, _| [1, 2, 3, 255]);
        let err = |b: &[u8]| px(b).unwrap_err();
        assert!(err(b"v/1\x01 not an exr").contains("not a PNG"));
        assert!(err(&good[..good.len() - 12]).contains("no IEND"));
        assert!(err(&good[..40]).contains("ends inside a chunk"));
        let mut bad_crc = good.clone();
        let idat = bad_crc.windows(4).position(|w| w == b"IDAT").unwrap();
        bad_crc[idat + 6] ^= 0xff;
        assert!(err(&bad_crc).contains("cannot decode"), "{}", err(&bad_crc));
        let animated = with_chunk(&good, b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0], false);
        assert!(
            err(&animated).contains("animated PNG"),
            "{}",
            err(&animated)
        );
    }

    #[test]
    fn the_decode_budget_is_checked_before_decoding() {
        let img = rgba(10, 10, |_, _| [0, 0, 0, 255]);
        let mut budget = 399;
        let e = pixels_sha256(&img, &mut budget).unwrap_err();
        assert!(e.contains("decoding needs 400 bytes"), "{e}");
        assert_eq!(budget, 399);
        let mut budget = 1000;
        pixels_sha256(&img, &mut budget).unwrap();
        assert_eq!(budget, 600);
    }

    #[test]
    fn pixel_hashes_pair_only_with_the_recorded_file() {
        let img = rgba(2, 2, |_, _| [5, 6, 7, 255]);
        let sha = sha256_hex(&img);
        let p = std::path::Path::new("shot.PNG");
        let mut budget = PIXEL_BUDGET;
        let ok = pixels_of_bytes(p, &img, Some(&sha.to_uppercase()), None, &mut budget).unwrap();
        assert_eq!(ok, px(&img).unwrap());
        let stale = "0".repeat(64);
        let e = pixels_of_bytes(p, &img, Some(&stale), None, &mut budget).unwrap_err();
        assert!(
            e.note.contains(&format!(
                "changed after its sha256 was recorded (recorded sha256={stale}, current sha256={sha})"
            )),
            "{e:?}"
        );
        assert_eq!(e.current_sha256.as_deref(), Some(sha.as_str()));
        let e = pixels_of_bytes(p, &img, None, None, &mut budget).unwrap_err();
        assert!(
            e.note.contains("no file sha256") && e.current_sha256.is_none(),
            "{e:?}"
        );
        let e = pixels_of_bytes(
            std::path::Path::new("shot.exr"),
            &img,
            Some(&sha),
            None,
            &mut budget,
        )
        .unwrap_err();
        assert!(e.note.contains("shot.exr is not a PNG"), "{e:?}");
    }

    #[test]
    fn job_outputs_are_decoded_once_and_cells_annotated() {
        let dir = std::env::temp_dir().join(format!("bmcp_pixels_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let p = dir.join(name);
            std::fs::write(&p, bytes).unwrap();
            p.to_string_lossy().into_owned()
        };
        let beauty = rgba(3, 3, |x, _| [x as u8, 0, 0, 255]);
        let pass = rgba(3, 3, |_, y| [0, y as u8, 0, 255]);
        let (a, z) = (write("a.png", &beauty), write("a_z.png", &pass));
        let changed = write("b.png", &beauty);
        let exr = write("c.exr", b"v/1\x01");
        let mut data = json!({"cells": [
            {"camera": "A", "state": "succeeded", "output": a, "sha256": sha256_hex(&beauty),
             "files": [{"kind": "pass", "pass": "z", "path": z, "sha256": sha256_hex(&pass)},
                       {"kind": "pass", "pass": "q", "path": z}]},
            {"camera": "B", "state": "skipped", "output": changed, "sha256": sha256_hex(b"before")},
            {"camera": "C", "state": "succeeded", "output": exr, "sha256": "ab"},
            {"camera": "D", "state": "failed", "output": a, "sha256": sha256_hex(&beauty)},
            {"camera": "E", "state": "running", "output": a},
            {"camera": "F", "output": format!("{a}####"), "sha256": "cd"},
        ]});
        let cache = PixelCache::default();
        let lines = annotate_cells(&mut data, Some(&cache), None);
        let c = &data["cells"];
        assert_eq!(c[0]["pixels_sha256"], json!(px(&beauty).unwrap().sha256));
        assert_eq!(c[0]["pixel_size"], json!([3, 3]));
        assert_eq!(c[0]["pixel_format"], "rgba8");
        assert_eq!(
            c[0]["files"][0]["pixels_sha256"],
            json!(px(&pass).unwrap().sha256)
        );
        assert!(c[0]["files"][1].get("pixels_sha256").is_none());
        assert_eq!(c[1]["pixels_sha256"], Value::Null);
        assert!(
            c[1]["pixels_note"]
                .as_str()
                .unwrap()
                .contains("changed after")
        );
        assert_eq!(c[1]["current_sha256"], json!(sha256_hex(&beauty)));
        assert_eq!(c[1]["sha256"], json!(sha256_hex(b"before")));
        assert!(c[2]["pixels_note"].as_str().unwrap().contains("not a PNG"));
        assert!(c[3].get("pixels_sha256").is_none() && c[4].get("pixels_sha256").is_none());
        assert!(
            c[5]["pixels_note"]
                .as_str()
                .unwrap()
                .contains("output pattern")
        );
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines[0].starts_with("pixels_sha256 A: ") && lines[0].len() == 64 + 17);
        assert!(
            lines[1].starts_with("WARNING B: the file changed"),
            "{}",
            lines[1]
        );

        // A second status reads nothing: the hashed files may be gone.
        std::fs::remove_file(&a).unwrap();
        std::fs::remove_file(&z).unwrap();
        let mut again = data.clone();
        annotate_cells(&mut again, Some(&cache), None);
        assert_eq!(again["cells"][0]["pixels_sha256"], c[0]["pixels_sha256"]);
        assert_eq!(
            again["cells"][0]["files"][0]["pixels_sha256"],
            c[0]["files"][0]["pixels_sha256"]
        );
        // Without the cache the missing file is reported, not hashed.
        let mut uncached = data.clone();
        annotate_cells(&mut uncached, None, None);
        assert!(
            uncached["cells"][0]["pixels_note"]
                .as_str()
                .unwrap()
                .contains("cannot read")
        );
        assert_eq!(uncached["cells"][0]["pixels_sha256"], Value::Null);
        // The earlier hash's shape goes with it.
        assert!(uncached["cells"][0].get("pixel_size").is_none());
        assert!(uncached["cells"][0].get("pixel_format").is_none());

        let mut remote = data.clone();
        annotate_cells(&mut remote, None, Some("on another machine"));
        assert_eq!(remote["cells"][0]["pixels_note"], "on another machine");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn annotate_replaces_the_fields_of_the_other_case() {
        let hash = px(&rgba(2, 1, |_, _| [1, 1, 1, 255])).unwrap();
        let mut entry = json!({"sha256": "ab", "pixels_note": "old", "current_sha256": "cd"});
        annotate(&mut entry, &Ok(hash.clone()));
        assert_eq!(entry["pixels_sha256"], json!(hash.sha256));
        assert!(entry.get("pixels_note").is_none() && entry.get("current_sha256").is_none());
        let changed = PixelSkip {
            note: "changed".into(),
            current_sha256: Some("ef".into()),
        };
        annotate(&mut entry, &Err(changed));
        assert_eq!(entry["pixels_sha256"], Value::Null);
        assert_eq!(entry["current_sha256"], "ef");
        assert!(entry.get("pixel_size").is_none() && entry.get("pixel_format").is_none());
        annotate(&mut entry, &Err("not a PNG".into()));
        assert!(entry.get("current_sha256").is_none());
        assert_eq!(entry["pixels_note"], "not a PNG");
        assert_eq!(entry["sha256"], "ab");
        assert_eq!(
            pixels_text(&Ok(hash.clone())),
            format!("pixels_sha256={}", hash.sha256)
        );
        assert_eq!(pixels_text(&Err("x".into())), "no pixels_sha256: x");
    }

    #[test]
    fn written_outputs_are_read_at_most_once_and_only_within_the_budget() {
        let dir = std::env::temp_dir().join(format!("bmcp_outhash_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = rgba(4, 4, |x, y| [x as u8, y as u8, 9, 255]);
        let png_path = dir.join("o.png");
        std::fs::write(&png_path, &img).unwrap();
        let exr_path = dir.join("o.exr");
        std::fs::write(&exr_path, b"v/1\x01").unwrap();
        let streamed = std::cell::Cell::new(0);
        let stream = |p: &std::path::Path| {
            streamed.set(streamed.get() + 1);
            let bytes = std::fs::read(p)?;
            Ok((bytes.len() as u64, sha256_hex(&bytes)))
        };
        let sha = sha256_hex(&img);

        let mut budget = PIXEL_BUDGET;
        let (size, got, pixels, bytes) = output_hashes(&png_path, &mut budget, stream).unwrap();
        assert_eq!(
            (size, got.as_str(), streamed.get()),
            (img.len() as u64, sha.as_str(), 0)
        );
        assert_eq!(pixels.unwrap(), px(&img).unwrap());
        assert_eq!(bytes.as_deref(), Some(&img[..]));
        assert_eq!(budget, PIXEL_BUDGET - 64);

        // Past the budget the file is streamed for its sha256, not loaded.
        let mut budget = img.len() as u64 - 1;
        let (size, got, pixels, bytes) = output_hashes(&png_path, &mut budget, stream).unwrap();
        assert_eq!(
            (size, got.as_str(), streamed.get()),
            (img.len() as u64, sha.as_str(), 1)
        );
        assert!(bytes.is_none());
        let note = pixels.unwrap_err().note;
        assert!(
            note.contains(&format!(
                "the file ({} bytes) is larger than the {budget} bytes left",
                img.len()
            )),
            "{note}"
        );
        assert_eq!(budget, img.len() as u64 - 1);

        let mut budget = 0;
        let (_, got, pixels, bytes) = output_hashes(&png_path, &mut budget, stream).unwrap();
        assert_eq!((got.as_str(), streamed.get()), (sha.as_str(), 2));
        assert!(bytes.is_none() && pixels.unwrap_err().note.contains("budget is used up"));

        let mut budget = PIXEL_BUDGET;
        let (_, got, pixels, bytes) = output_hashes(&exr_path, &mut budget, stream).unwrap();
        assert_eq!((got, streamed.get()), (sha256_hex(b"v/1\x01"), 3));
        assert!(bytes.is_none() && pixels.unwrap_err().note.contains("not a PNG"));
        assert!(output_hashes(&dir.join("gone.png"), &mut budget, stream).is_err());

        // Files past the budget left are not read for a recorded pair either.
        let mut budget = 10;
        let e = pixels_of_file(&png_path, Some(&sha), None, &mut budget).unwrap_err();
        assert!(e.note.contains("is larger than the 10 bytes left"), "{e:?}");
        let mut budget = 0;
        let e = pixels_of_file(&png_path, Some(&sha), None, &mut budget).unwrap_err();
        assert!(e.note.contains("budget is used up"), "{e:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // Round-2 tests that compile against round 1 too (only `pixels_sha256`,
    // `px`, `rgba`, `with_chunk` and `crc32`), so they show its behaviour.

    /// A big-endian EXIF block: IFD0 with `orientation` (if any) and a DateTime.
    fn exif(orientation: Option<u16>, date: &str) -> Vec<u8> {
        let n: u16 = 1 + u16::from(orientation.is_some());
        let data_at = 8 + 2 + 12 * u32::from(n) + 4;
        let mut out = b"MM\0*".to_vec();
        out.extend_from_slice(&8u32.to_be_bytes());
        out.extend_from_slice(&n.to_be_bytes());
        if let Some(o) = orientation {
            out.extend_from_slice(&0x0112u16.to_be_bytes());
            out.extend_from_slice(&3u16.to_be_bytes());
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(&o.to_be_bytes());
            out.extend_from_slice(&[0, 0]);
        }
        out.extend_from_slice(&0x0132u16.to_be_bytes());
        out.extend_from_slice(&2u16.to_be_bytes());
        out.extend_from_slice(&20u32.to_be_bytes());
        out.extend_from_slice(&data_at.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        let mut text = date.as_bytes().to_vec();
        text.resize(20, 0);
        out.extend_from_slice(&text);
        out
    }

    /// A zlib stream holding `data` in one stored (uncompressed) block.
    fn zlib_stored(data: &[u8]) -> Vec<u8> {
        let len = data.len() as u16;
        let mut out = vec![0x78, 0x01, 0x01];
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(data);
        let (mut a, mut b) = (1u32, 0u32);
        for &x in data {
            a = (a + u32::from(x)) % 65521;
            b = (b + a) % 65521;
        }
        out.extend_from_slice(&((b << 16) | a).to_be_bytes());
        out
    }

    fn iccp(name: &str, profile: &[u8]) -> Vec<u8> {
        [name.as_bytes(), &[0, 0], &zlib_stored(profile)].concat()
    }

    #[test]
    fn exif_dates_are_ignored_and_orientation_counts() {
        let plain = rgba(3, 2, |x, y| [x as u8 * 50, y as u8 * 90, 5, 255]);
        let base = px(&plain).unwrap();
        let tagged = |o, date: &str, at_end| {
            px(&with_chunk(&plain, b"eXIf", &exif(o, date), at_end)).unwrap()
        };
        let first = tagged(Some(1), "2026:12:21 01:00:00", false);
        let second = tagged(Some(1), "2026:12:21 01:00:01", false);
        assert_eq!(first, second, "the DateTime alone differs");
        assert_eq!(first, base, "orientation 1 is the default");
        assert_eq!(tagged(None, "2026:12:21 01:00:00", false), base);
        let turned = tagged(Some(6), "2026:12:21 01:00:00", false);
        assert_ne!(turned.sha256, base.sha256, "orientation 6 displays rotated");
        assert_ne!(
            turned.sha256,
            tagged(Some(3), "2026:12:21 01:00:00", false).sha256
        );
        // An eXIf after the image data counts the same, date still ignored.
        assert_eq!(tagged(Some(6), "1999:01:01 00:00:00", true), turned);
    }

    #[test]
    fn colour_chunk_order_and_icc_profile_names_are_ignored() {
        let plain = rgba(3, 2, |x, _| [x as u8, 50, 60, 255]);
        let gama: &[u8] = &[0, 0, 0xb1, 0x8f];
        let chrm: &[u8] = &[
            0, 0, 0x7a, 0x26, 0, 0, 0x80, 0x84, 0, 0, 0xfa, 0, 0, 0, 0x80, 0xe8, 0, 0, 0x75, 0x30,
            0, 0, 0xea, 0x60, 0, 0, 0x3a, 0x98, 0, 0, 0x17, 0x70,
        ];
        let one = with_chunk(
            &with_chunk(&plain, b"cHRM", chrm, false),
            b"gAMA",
            gama,
            false,
        );
        let two = with_chunk(
            &with_chunk(&plain, b"gAMA", gama, false),
            b"cHRM",
            chrm,
            false,
        );
        assert_ne!(one, two);
        assert_eq!(px(&one).unwrap(), px(&two).unwrap());
        let profile = b"not a real ICC profile, only its bytes count".repeat(3);
        let a = px(&with_chunk(
            &plain,
            b"iCCP",
            &iccp("ICC profile", &profile),
            false,
        ))
        .unwrap();
        let b = px(&with_chunk(
            &plain,
            b"iCCP",
            &iccp("sRGB built-in", &profile),
            false,
        ))
        .unwrap();
        assert_eq!(a, b);
        assert_ne!(a.sha256, px(&plain).unwrap().sha256);
        let mut other = profile.clone();
        other[5] ^= 1;
        let c = px(&with_chunk(
            &plain,
            b"iCCP",
            &iccp("ICC profile", &other),
            false,
        ))
        .unwrap();
        assert_ne!(a.sha256, c.sha256);
    }

    /// A PNG with the metadata of a Blender render: an ICC profile and text.
    fn blender_like() -> Vec<u8> {
        let plain = rgba(64, 48, |x, y| [x as u8, y as u8, 7, 255]);
        let mut png = with_chunk(&plain, b"iCCP", &iccp("ICC profile", &[7u8; 3000]), false);
        for i in 0..11 {
            png = with_chunk(
                &png,
                b"tEXt",
                format!("Key{i}\0value {i}").as_bytes(),
                false,
            );
        }
        png
    }

    #[test]
    fn zero_and_tight_budgets_are_reported_as_budget_limits() {
        let png = blender_like();
        let mut budget = 0;
        let e = pixels_sha256(&png, &mut budget).unwrap_err();
        assert!(e.contains("budget is used up"), "{e}");
        assert_eq!(budget, 0);
        for left in [1u64, 200, 12287] {
            let mut budget = left;
            let e = pixels_sha256(&png, &mut budget).unwrap_err();
            assert!(
                e.contains(&format!(
                    "decoding needs 12288 bytes, more than the {left} left"
                )),
                "{left}: {e}"
            );
            assert_eq!(budget, left);
        }
        let mut budget = 12288;
        pixels_sha256(&png, &mut budget).unwrap();
        assert_eq!(budget, 0);
    }

    #[test]
    fn a_failed_decode_spends_no_budget() {
        let good = rgba(10, 10, |x, _| [x as u8, 1, 2, 255]);
        // Keep only the zlib header of the image data, with a valid CRC.
        let idat = good.windows(4).position(|w| w == b"IDAT").unwrap() - 4;
        let len = u32::from_be_bytes(good[idat..idat + 4].try_into().unwrap()) as usize;
        let mut chunk = 2u32.to_be_bytes().to_vec();
        chunk.extend_from_slice(b"IDAT");
        chunk.extend_from_slice(&good[idat + 8..idat + 10]);
        let crc = crc32(&chunk[4..]);
        chunk.extend_from_slice(&crc.to_be_bytes());
        let cut = [&good[..idat], &chunk[..], &good[idat + 12 + len..]].concat();
        let mut budget = 1000;
        let e = pixels_sha256(&cut, &mut budget).unwrap_err();
        assert!(e.contains("cannot decode"), "{e}");
        assert_eq!(budget, 1000);
    }

    // Round-3 tests: they use only `pixels_sha256` and the test helpers, so
    // they compile against round 2 too and show its behaviour.

    /// Bytes this thread has asked the allocator for, for tests that bound
    /// an operation's memory. Other threads' allocations are not counted.
    mod allocated {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;

        thread_local! {
            static BYTES: Cell<usize> = const { Cell::new(0) };
        }

        fn count(n: usize) {
            let _ = BYTES.try_with(|b| b.set(b.get().saturating_add(n)));
        }

        pub struct Counting;

        // SAFETY: every call is forwarded unchanged to the system allocator;
        // counting touches only a const-initialised thread-local.
        unsafe impl GlobalAlloc for Counting {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                count(layout.size());
                unsafe { System.alloc(layout) }
            }
            unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
                count(layout.size());
                unsafe { System.alloc_zeroed(layout) }
            }
            unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
                count(new_size);
                unsafe { System.realloc(ptr, layout, new_size) }
            }
            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                unsafe { System.dealloc(ptr, layout) }
            }
        }

        #[global_allocator]
        static COUNTING: Counting = Counting;

        /// Bytes allocated on this thread while `f` runs.
        pub fn during<T>(f: impl FnOnce() -> T) -> (T, usize) {
            let before = BYTES.with(Cell::get);
            let out = f();
            (out, BYTES.with(Cell::get) - before)
        }
    }

    /// `png` with `n` empty IDAT chunks after its image data: still a valid
    /// PNG of the same pixels, 12 bytes per chunk.
    fn with_empty_idats(png: &[u8], n: usize) -> Vec<u8> {
        let mut empty = 0u32.to_be_bytes().to_vec();
        empty.extend_from_slice(b"IDAT");
        empty.extend_from_slice(&crc32(b"IDAT").to_be_bytes());
        let at = png.len() - 12;
        [&png[..at], &empty.repeat(n), &png[at..]].concat()
    }

    #[test]
    fn many_empty_chunks_cost_no_memory_per_chunk() {
        let plain = rgba(4, 4, |x, y| [x as u8, y as u8, 3, 255]);
        let padded = with_empty_idats(&plain, 4096);
        assert_eq!(padded.len(), plain.len() + 4096 * 12);
        let (base, base_bytes) = allocated::during(|| px(&plain));
        let (got, padded_bytes) = allocated::during(|| px(&padded));
        assert_eq!(got.unwrap(), base.unwrap(), "the same pixels");
        // Anything proportional to the chunk count (8 bytes or more per
        // chunk) would exceed this; the decoder's own buffers do not.
        let extra = padded_bytes.saturating_sub(base_bytes);
        assert!(
            extra < 16 * 1024,
            "{extra} more bytes allocated for 4096 empty chunks ({base_bytes} without)"
        );
        // A used-up budget is answered before the chunks are walked.
        let mut budget = 0;
        let (e, spent) = allocated::during(|| pixels_sha256(&padded, &mut budget));
        assert!(e.unwrap_err().contains("budget is used up"));
        assert!(
            spent < 1024,
            "{spent} bytes allocated to refuse a used-up budget"
        );
    }

    #[test]
    fn repeated_display_chunks_count_once_or_are_refused() {
        let plain = rgba(3, 2, |x, _| [x as u8, 50, 60, 255]);
        let gama = |png: &[u8], v: u8| with_chunk(png, b"gAMA", &[0, 0, 0xb1, v], false);
        let once = px(&gama(&plain, 0x8f)).unwrap();
        assert_eq!(px(&gama(&gama(&plain, 0x8f), 0x8f)).unwrap(), once);
        let e = px(&gama(&gama(&plain, 0x8f), 0x90)).unwrap_err();
        assert!(
            e.contains("repeats its gAMA chunk with different data"),
            "{e}"
        );
        let two_exif = with_chunk(
            &with_chunk(
                &plain,
                b"eXIf",
                &exif(Some(1), "2026:12:21 01:00:00"),
                false,
            ),
            b"eXIf",
            &exif(Some(6), "2026:12:21 01:00:00"),
            true,
        );
        let e = px(&two_exif).unwrap_err();
        assert!(
            e.contains("two eXIf chunks with different orientations"),
            "{e}"
        );
        let same_turn = with_chunk(
            &with_chunk(
                &plain,
                b"eXIf",
                &exif(Some(1), "2026:12:21 01:00:00"),
                false,
            ),
            b"eXIf",
            &exif(Some(1), "1999:01:01 00:00:00"),
            true,
        );
        assert_eq!(px(&same_turn).unwrap(), px(&plain).unwrap());
        // An eXIf without an orientation is seen: a later one that turns the
        // image conflicts with it, one without an orientation does not.
        let unturned = with_chunk(&plain, b"eXIf", &exif(None, "2026:12:21 01:00:00"), false);
        let e = px(&with_chunk(
            &unturned,
            b"eXIf",
            &exif(Some(6), "2026:12:21 01:00:00"),
            true,
        ))
        .unwrap_err();
        assert!(
            e.contains("two eXIf chunks with different orientations"),
            "{e}"
        );
        let twice = with_chunk(&unturned, b"eXIf", &exif(None, "1999:01:01 00:00:00"), true);
        assert_eq!(px(&twice).unwrap(), px(&plain).unwrap());
    }
}
