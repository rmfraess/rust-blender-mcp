//! Real UV overlaps: the area two triangles of a UV layer both cover,
//! measured by clipping one against the other. Triangles that only touch
//! (shared or abutting edges, corners) cover no common area and are not
//! overlaps.
//!
//! Every intersection with area is reported: between islands, and inside
//! one island (folds, bow-tie faces, badly split concave faces). Copies laid
//! on top of each other are reported too; whether that stacking is meant is
//! for the user to judge, not for this check.

use super::{MeshData, uv_islands};
use std::collections::HashMap;

/// Overlap between two islands, or of an island with itself. Islands are
/// named by their lowest face index.
#[derive(Debug, Clone, PartialEq)]
pub struct IslandOverlap {
    /// The two islands (the same one twice for an island overlapping itself).
    pub faces: (usize, usize),
    /// Intersection areas of the overlapping triangle pairs, summed, as a
    /// fraction of the 0-1 square. Where three or more layers meet, a spot
    /// counts once per pair: this is not the area of the union.
    pub pairwise_area: f64,
}

/// Overlap report of one UV layer.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct UvOverlap {
    /// Triangles with finite UVs taken into the comparison. Whether every
    /// pair of them was compared is `complete`.
    pub valid_triangles: usize,
    /// Triangles left out: non-finite UVs, corners outside the mesh, or a
    /// trailing partial triangle in the index list.
    pub unchecked_triangles: usize,
    /// Of those, the ones with corners outside the mesh or partial.
    pub bad_corner_triangles: usize,
    /// Why the result is not the whole layer; None when it is.
    pub incomplete: Option<String>,
    /// The caller's cancel check stopped the comparison.
    pub cancelled: bool,
    /// Overlaps between two islands, largest first. With `incomplete`
    /// they are the ones found before the stop.
    pub overlaps: Vec<IslandOverlap>,
    /// Islands overlapping themselves, largest first.
    pub self_overlaps: Vec<IslandOverlap>,
    /// `pairwise_area` of all of the above, summed (not a union area).
    pub pairwise_overlap_area: f64,
}

impl UvOverlap {
    pub fn complete(&self) -> bool {
        self.incomplete.is_none()
    }
}

/// Work limits of one overlap check. Past any of them the check stops and
/// says so instead of blocking Blender.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlapBudget {
    /// Triangle pairs whose bounding boxes are compared (and grid cells
    /// filled).
    pub candidates: usize,
    /// Triangle pairs clipped against each other.
    pub clips: usize,
    /// Distinct overlapping island pairs held in memory.
    pub pairs: usize,
}

impl OverlapBudget {
    /// The limits for `n` triangles: linear in `n` (a clean layout tests a
    /// few neighbours per triangle) with a floor for small meshes and a
    /// ceiling, so heaps of triangles on one spot stop instead of taking
    /// quadratic time.
    pub fn scaled(n: usize) -> Self {
        Self {
            candidates: n.saturating_mul(40).clamp(20_000_000, 100_000_000),
            clips: n.saturating_mul(16).clamp(2_000_000, 40_000_000),
            pairs: 200_000,
        }
    }
}

/// How often, in candidate pairs or grid cells, the cancel check runs.
const CANCEL_EVERY: usize = 1 << 16;

type P = [f64; 2];

/// Candidate pairs below which threads cost more than they save.
const PARALLEL_PAIRS: usize = 200_000;
/// Overlap hits held before they are summed; past this the serial scan, which
/// sums as it goes, takes over.
const PARALLEL_HITS: usize = 1 << 20;

type Hit = ((u32, u32), f64);

enum Scan {
    Done(HashMap<(u32, u32), f64>),
    /// What was found, and the candidate pairs tested.
    Cancelled(HashMap<(u32, u32), f64>, usize),
    OverBudget,
}

/// Threads for a grid whose cell `k` holds `start[k]..start[k + 1]`. One when
/// it is small, or when the candidate limit would stop it part way.
fn scan_workers(start: &[u32], split: usize, limit: usize) -> usize {
    let total = start.windows(2).fold(0usize, |sum, w| {
        let k = (w[1] - w[0]) as usize;
        sum.saturating_add(k.saturating_mul(k.saturating_sub(1)) / 2)
    });
    if total < split || total > limit {
        return 1;
    }
    std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
}

/// The grid scan on `workers` threads. Hits are summed in cell order, so the
/// areas are bit for bit those of the serial scan. `cancel` runs on the
/// calling thread only.
fn scan_parallel<'g>(
    workers: usize,
    cells: usize,
    cell: &(impl Fn(usize) -> (&'g [u32], (usize, usize)) + Sync),
    meets: &(impl Fn(u32, u32, (usize, usize)) -> bool + Sync),
    clip: &(impl Fn(u32, u32) -> Option<Hit> + Sync),
    budget: &OverlapBudget,
    cancel: &mut dyn FnMut() -> bool,
) -> Scan {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    // Many small chunks: triangles crowd some parts of the layout.
    let chunk = cells.div_ceil(workers * 64).max(1);
    let (next, clips, hits, tested) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    let (halt, over) = (AtomicBool::new(false), AtomicBool::new(false));
    let work = || {
        let mut found: Vec<(usize, Vec<Hit>)> = Vec::new();
        while !halt.load(Relaxed) {
            let n = next.fetch_add(1, Relaxed);
            if n * chunk >= cells {
                break;
            }
            let mut list = Vec::new();
            let mut pairs = 0usize;
            'chunk: for k in n * chunk..cells.min((n + 1) * chunk) {
                let (here, at) = cell(k);
                for (x, &i) in here.iter().enumerate() {
                    for &j in &here[x + 1..] {
                        pairs += 1;
                        if pairs.is_multiple_of(CANCEL_EVERY) && halt.load(Relaxed) {
                            break 'chunk;
                        }
                        if !meets(i, j, at) {
                            continue;
                        }
                        if clips.fetch_add(1, Relaxed) >= budget.clips {
                            over.store(true, Relaxed);
                            halt.store(true, Relaxed);
                            break 'chunk;
                        }
                        if let Some(hit) = clip(i, j) {
                            if hits.fetch_add(1, Relaxed) >= PARALLEL_HITS {
                                over.store(true, Relaxed);
                                halt.store(true, Relaxed);
                                break 'chunk;
                            }
                            list.push(hit);
                        }
                    }
                }
            }
            tested.fetch_add(pairs, Relaxed);
            if !list.is_empty() {
                found.push((n, list));
            }
        }
        found
    };
    let mut cancelled = false;
    let mut found = std::thread::scope(|s| {
        let threads: Vec<_> = (0..workers).map(|_| s.spawn(work)).collect();
        while !threads.iter().all(|t| t.is_finished()) {
            if !cancelled && cancel() {
                cancelled = true;
                halt.store(true, Relaxed);
            }
            std::thread::park_timeout(std::time::Duration::from_millis(1));
        }
        threads
            .into_iter()
            .flat_map(|t| t.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect::<Vec<_>>()
    });
    if over.load(Relaxed) && !cancelled {
        return Scan::OverBudget;
    }
    found.sort_unstable_by_key(|(n, _)| *n);
    let mut areas: HashMap<(u32, u32), f64> = HashMap::new();
    for (key, area) in found.into_iter().flat_map(|(_, list)| list) {
        if !areas.contains_key(&key) && areas.len() >= budget.pairs {
            return Scan::OverBudget;
        }
        *areas.entry(key).or_default() += area;
    }
    if cancelled {
        Scan::Cancelled(areas, tested.load(Relaxed))
    } else {
        Scan::Done(areas)
    }
}

/// Overlaps of the UV layer of `m` over Blender's triangles of its faces
/// (`tris`: three face corners per triangle, as `loop_triangles.loops`).
/// None without a UV layer.
pub fn uv_overlaps(m: &MeshData, tris: &[i32]) -> Option<UvOverlap> {
    uv_overlaps_checked(m, tris, None, &mut || false)
}

/// `uv_overlaps` with explicit work limits.
pub fn uv_overlaps_within(m: &MeshData, tris: &[i32], budget: OverlapBudget) -> Option<UvOverlap> {
    uv_overlaps_checked(m, tris, Some(budget), &mut || false)
}

/// `uv_overlaps` with optional limits (None: `OverlapBudget::scaled`) and a
/// cancel check polled during the comparison.
pub fn uv_overlaps_checked(
    m: &MeshData,
    tris: &[i32],
    budget: Option<OverlapBudget>,
    cancel: &mut dyn FnMut() -> bool,
) -> Option<UvOverlap> {
    overlaps_split(m, tris, budget, cancel, PARALLEL_PAIRS)
}

/// `uv_overlaps_checked`, scanning on several threads when the grid holds at
/// least `split` candidate pairs.
fn overlaps_split(
    m: &MeshData,
    tris: &[i32],
    budget: Option<OverlapBudget>,
    cancel: &mut dyn FnMut() -> bool,
    split: usize,
) -> Option<UvOverlap> {
    let uvs = m.uv.as_ref()?;
    let island = uv_islands(m)?;
    let mut out = UvOverlap::default();
    // Lowest face of each island names it.
    let mut first_face: Vec<usize> = Vec::new();
    for (f, &i) in island.iter().enumerate() {
        if i as usize >= first_face.len() {
            first_face.resize(i as usize + 1, f);
        }
    }
    let corners = m.corners().min(uvs.len() / 2);

    // Valid triangles, counter-clockwise, with their face.
    let (chunks, rest) = tris.as_chunks::<3>();
    if !rest.is_empty() {
        out.unchecked_triangles += 1;
        out.bad_corner_triangles += 1;
    }
    // Kept as f32, as the UVs are: a large mesh has millions of these.
    let mut tri: Vec<[[f32; 2]; 3]> = Vec::with_capacity(chunks.len());
    let mut tri_face: Vec<u32> = Vec::with_capacity(chunks.len());
    let mut face = 0;
    for t in chunks {
        let c = t.map(|i| usize::try_from(i).unwrap_or(usize::MAX));
        if c.iter().any(|i| *i >= corners) {
            out.unchecked_triangles += 1;
            out.bad_corner_triangles += 1;
            continue;
        }
        // Triangles come in face order: look at the last face and the one
        // after it before searching.
        let holds = |face: usize| {
            face > 0
                && m.loop_start
                    .get(face - 1)
                    .is_some_and(|s| *s as usize <= c[0])
                && m.loop_start.get(face).is_none_or(|s| *s as usize > c[0])
        };
        if !holds(face) {
            face = if holds(face + 1) {
                face + 1
            } else {
                m.loop_start.partition_point(|s| *s as usize <= c[0])
            };
        }
        let Some(f) = face.checked_sub(1).filter(|f| *f < island.len()) else {
            out.unchecked_triangles += 1;
            out.bad_corner_triangles += 1;
            continue;
        };
        let mut p = c.map(|c| [uvs[c * 2], uvs[c * 2 + 1]]);
        if !p.iter().flatten().all(|x| x.is_finite()) {
            out.unchecked_triangles += 1;
            continue;
        }
        out.valid_triangles += 1;
        let area = signed_area(&wide(&p));
        if area == 0.0 {
            // Covers nothing: cannot overlap anything.
            continue;
        }
        if area < 0.0 {
            p.swap(1, 2);
        }
        tri.push(p);
        tri_face.push(f as u32);
    }

    // Uniform grid over the triangles' bounds. Cells are no smaller than the
    // median triangle, so a heap of equal triangles takes one cell each, not
    // the whole grid.
    let n = tri.len();
    let budget = budget.unwrap_or_else(|| OverlapBudget::scaled(n));
    let bbox: Vec<[f32; 4]> = tri.iter().map(bounds).collect();
    // (island, island) -> summed intersection area of their triangle pairs.
    let mut pair_area: HashMap<(u32, u32), f64> = HashMap::new();
    let mut stopped = None;
    if n > 1 {
        let (mut lo, mut hi) = ([f64::MAX; 2], [f64::MIN; 2]);
        for b in &bbox {
            let b = b.map(f64::from);
            lo = [lo[0].min(b[0]), lo[1].min(b[1])];
            hi = [hi[0].max(b[2]), hi[1].max(b[3])];
        }
        let (w, h) = ((hi[0] - lo[0]).max(1e-12), (hi[1] - lo[1]).max(1e-12));
        let mut extent: Vec<f64> = bbox
            .iter()
            .map(|b| b.map(f64::from))
            .map(|b| (b[2] - b[0]).max(b[3] - b[1]))
            .collect();
        let mid = extent.len() / 2;
        let median = *extent.select_nth_unstable_by(mid, f64::total_cmp).1;
        let side = ((w * h) / n as f64).sqrt().max(median).max(1e-12);
        let gx = ((w / side).ceil() as usize).clamp(1, 2048);
        let gy = ((h / side).ceil() as usize).clamp(1, 2048);
        let cell = |x: f32, y: f32| {
            let (x, y) = (x as f64, y as f64);
            let cx = (((x - lo[0]) / w * gx as f64) as usize).min(gx - 1);
            let cy = (((y - lo[1]) / h * gy as f64) as usize).min(gy - 1);
            (cx, cy)
        };
        // Triangles by cell in one flat list: count, then fill.
        let mut start = vec![0u32; gx * gy + 1];
        let mut placed = 0usize;
        'place: for b in &bbox {
            let (x0, y0) = cell(b[0], b[1]);
            let (x1, y1) = cell(b[2], b[3]);
            for cy in y0..=y1 {
                for cx in x0..=x1 {
                    placed += 1;
                    if placed > budget.candidates {
                        stopped = Some(format!(
                            "stopped after placing {} triangle cells (limit {})",
                            placed - 1,
                            budget.candidates
                        ));
                        break 'place;
                    }
                    if placed.is_multiple_of(CANCEL_EVERY) && cancel() {
                        out.cancelled = true;
                        stopped = Some(format!("cancelled after placing {placed} triangle cells"));
                        break 'place;
                    }
                    start[cy * gx + cx + 1] += 1;
                }
            }
        }
        let mut grid = Vec::new();
        if stopped.is_none() {
            for k in 0..gx * gy {
                start[k + 1] += start[k];
            }
            grid = vec![0u32; placed];
            let mut end = start.clone();
            for (i, b) in bbox.iter().enumerate() {
                let (x0, y0) = cell(b[0], b[1]);
                let (x1, y1) = cell(b[2], b[3]);
                for cy in y0..=y1 {
                    for e in &mut end[cy * gx + x0..=cy * gx + x1] {
                        grid[*e as usize] = i as u32;
                        *e += 1;
                    }
                }
            }
        }
        // Whether a pair is this cell's to clip.
        let meets = |i: u32, j: u32, at: (usize, usize)| {
            let (a, b) = (&bbox[i as usize], &bbox[j as usize]);
            // Boxes that do not overlap cannot share area. Test a pair once:
            // in the cell holding the low corner of the boxes' common part.
            !(a[0] >= b[2] || b[0] >= a[2] || a[1] >= b[3] || b[1] >= a[3])
                && cell(a[0].max(b[0]), a[1].max(b[1])) == at
        };
        // The area a pair covers in common, under its two islands.
        let clip = |i: u32, j: u32| {
            let area = common_area(&wide(&tri[i as usize]), &wide(&tri[j as usize]));
            (area > 0.0).then(|| {
                let (fi, fj) = (tri_face[i as usize], tri_face[j as usize]);
                let (p, q) = (island[fi as usize], island[fj as usize]);
                ((p.min(q), p.max(q)), area)
            })
        };
        let workers = if stopped.is_none() {
            scan_workers(&start, split, budget.candidates)
        } else {
            1
        };
        let mut scanned = false;
        if workers > 1 {
            let cells = |k: usize| {
                let here = &grid[start[k] as usize..start[k + 1] as usize];
                (here, (k % gx, k / gx))
            };
            match scan_parallel(workers, gx * gy, &cells, &meets, &clip, &budget, cancel) {
                Scan::Done(areas) => {
                    pair_area = areas;
                    scanned = true;
                }
                Scan::Cancelled(areas, candidates) => {
                    pair_area = areas;
                    out.cancelled = true;
                    stopped = Some(format!(
                        "cancelled after testing {candidates} candidate triangle pairs"
                    ));
                }
                // The serial scan finds where to stop.
                Scan::OverBudget => {}
            }
        }
        let (mut candidates, mut clips) = (0usize, 0usize);
        if stopped.is_none() && !scanned {
            'scan: for cy in 0..gy {
                for cx in 0..gx {
                    let k = cy * gx + cx;
                    let here = &grid[start[k] as usize..start[k + 1] as usize];
                    for (k, &i) in here.iter().enumerate() {
                        for &j in &here[k + 1..] {
                            candidates += 1;
                            if candidates > budget.candidates {
                                stopped = Some(format!(
                                    "stopped after testing {} candidate triangle pairs (limit {})",
                                    candidates - 1,
                                    budget.candidates
                                ));
                                break 'scan;
                            }
                            if candidates.is_multiple_of(CANCEL_EVERY) && cancel() {
                                out.cancelled = true;
                                stopped = Some(format!(
                                    "cancelled after testing {candidates} candidate triangle pairs"
                                ));
                                break 'scan;
                            }
                            if !meets(i, j, (cx, cy)) {
                                continue;
                            }
                            clips += 1;
                            if clips > budget.clips {
                                stopped = Some(format!(
                                    "stopped after testing {} overlapping triangle pairs (limit {})",
                                    clips - 1,
                                    budget.clips
                                ));
                                break 'scan;
                            }
                            let Some((key, area)) = clip(i, j) else {
                                continue;
                            };
                            if !pair_area.contains_key(&key) && pair_area.len() >= budget.pairs {
                                stopped = Some(format!(
                                    "stopped at {} overlapping island pairs (limit {})",
                                    budget.pairs, budget.pairs
                                ));
                                break 'scan;
                            }
                            *pair_area.entry(key).or_default() += area;
                        }
                    }
                }
            }
        }
    }

    let mut left_out = Vec::new();
    let nonfinite = out.unchecked_triangles - out.bad_corner_triangles;
    if nonfinite > 0 {
        left_out.push(format!("{nonfinite} triangle(s) with non-finite UVs"));
    }
    if out.bad_corner_triangles > 0 {
        left_out.push(format!(
            "{} triangle(s) with corners outside the mesh",
            out.bad_corner_triangles
        ));
    }
    out.incomplete = match (stopped, left_out.is_empty()) {
        (None, true) => None,
        (Some(stop), true) => Some(stop),
        (None, false) => Some(format!("{} not checked", left_out.join(" and "))),
        (Some(stop), false) => Some(format!("{stop}; {} not checked", left_out.join(" and "))),
    };

    // Every island pair with area is a finding; the map holds at most
    // `budget.pairs` of them.
    for ((p, q), area) in pair_area {
        let o = IslandOverlap {
            faces: (first_face[p as usize], first_face[q as usize]),
            pairwise_area: area,
        };
        if p == q {
            out.self_overlaps.push(o);
        } else {
            out.overlaps.push(o);
        }
    }
    let largest = |a: &IslandOverlap, b: &IslandOverlap| {
        b.pairwise_area
            .total_cmp(&a.pairwise_area)
            .then(a.faces.cmp(&b.faces))
    };
    out.overlaps.sort_by(largest);
    out.self_overlaps.sort_by(largest);
    out.pairwise_overlap_area = out
        .overlaps
        .iter()
        .chain(&out.self_overlaps)
        .map(|o| o.pairwise_area)
        .fold(0.0, |a, b| a + b);
    Some(out)
}

fn signed_area(p: &[P]) -> f64 {
    let o = p[0];
    let mut s = 0.0;
    for k in 1..p.len().saturating_sub(1) {
        let (a, b) = (p[k], p[k + 1]);
        s += (a[0] - o[0]) * (b[1] - o[1]) - (b[0] - o[0]) * (a[1] - o[1]);
    }
    s / 2.0
}

fn wide(t: &[[f32; 2]; 3]) -> [P; 3] {
    t.map(|p| p.map(f64::from))
}

fn bounds(t: &[[f32; 2]; 3]) -> [f32; 4] {
    let [a, b, c] = *t;
    [
        a[0].min(b[0]).min(c[0]),
        a[1].min(b[1]).min(c[1]),
        a[0].max(b[0]).max(c[0]),
        a[1].max(b[1]).max(c[1]),
    ]
}

/// Area over half the perimeter: how thin a shape is (the radius of the
/// inscribed circle, for a triangle).
fn width(p: &[P]) -> f64 {
    let perimeter: f64 = (0..p.len())
        .map(|i| {
            let (a, b) = (p[i], p[(i + 1) % p.len()]);
            (b[0] - a[0]).hypot(b[1] - a[1])
        })
        .sum();
    2.0 * signed_area(p) / perimeter
}

/// Whether an edge of `a` (counter-clockwise) has all of `b` on its outer
/// side or exactly on its line.
fn apart(a: &[P; 3], b: &[P; 3]) -> bool {
    (0..3).any(|k| {
        let (e0, e1) = (a[k], a[(k + 1) % 3]);
        let d = [e1[0] - e0[0], e1[1] - e0[1]];
        b.iter()
            .all(|p| d[0] * (p[1] - e0[1]) - d[1] * (p[0] - e0[0]) <= 0.0)
    })
}

/// Area two counter-clockwise triangles both cover, or 0 when the common
/// part is no wider than float noise on UVs stored as f32 (touching or
/// abutting edges).
fn common_area(a: &[P; 3], b: &[P; 3]) -> f64 {
    // Neighbours meet along an edge line with one on each side: most pairs
    // of a clean layout, answered without clipping.
    if apart(a, b) || apart(b, a) {
        return 0.0;
    }
    // Work relative to a corner of `a`: UVs far from 0 lose precision.
    let o = a[0];
    let rel = |p: P| [p[0] - o[0], p[1] - o[1]];
    let clip = a.map(rel);
    // Each pass emits at most two points per input edge, so three passes
    // over a triangle need 24 slots even when float noise makes the sides
    // alternate.
    let mut poly = [[0.0; 2]; 24];
    let mut next = [[0.0; 2]; 24];
    for (k, p) in b.iter().enumerate() {
        poly[k] = rel(*p);
    }
    let mut len = 3;
    for k in 0..3 {
        let (e0, e1) = (clip[k], clip[(k + 1) % 3]);
        let side = |p: P| (e1[0] - e0[0]) * (p[1] - e0[1]) - (e1[1] - e0[1]) * (p[0] - e0[0]);
        let mut out = 0;
        for i in 0..len {
            let (p, q) = (poly[i], poly[(i + 1) % len]);
            let (sp, sq) = (side(p), side(q));
            if sp >= 0.0 {
                next[out] = p;
                out += 1;
            }
            if (sp >= 0.0) != (sq >= 0.0) {
                let t = sp / (sp - sq);
                next[out] = [p[0] + (q[0] - p[0]) * t, p[1] + (q[1] - p[1]) * t];
                out += 1;
            }
        }
        std::mem::swap(&mut poly, &mut next);
        len = out;
        if len < 3 {
            return 0.0;
        }
    }
    let poly = &poly[..len];
    let area = signed_area(poly);
    if area <= 0.0 {
        return 0.0;
    }
    // A common part narrower than a few f32 steps at these coordinates is
    // two edges touching.
    let reach = a
        .iter()
        .chain(b)
        .flatten()
        .fold(0.0f64, |m, x| m.max(x.abs()));
    let tolerance = (8.0 * f32::EPSILON as f64 * reach).max(1e-6);
    // A triangle thinner than that shares only thin parts even with an exact
    // copy of itself, so for thin triangles the limit follows their own
    // width, down to a quarter: below it a triangle is itself float noise.
    let thinner = width(a).min(width(b));
    let limit = thinner.clamp(tolerance, 4.0 * tolerance) / 4.0;
    if width(poly) <= limit {
        return 0.0;
    }
    area
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stacked, shifted and separate quads: many overlapping island pairs.
    fn crowd() -> (MeshData, Vec<i32>) {
        let mut m = MeshData::default();
        let mut uv = Vec::new();
        let mut tris = Vec::new();
        for f in 0..600i32 {
            let c = f * 4;
            m.loop_start.push(c);
            m.loop_verts.extend([c, c + 1, c + 2, c + 3]);
            m.loop_edges.extend([c, c + 1, c + 2, c + 3]);
            for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0)] {
                m.edges.extend([c + a, c + b]);
            }
            m.co.extend([0.0; 12]);
            let (u, v) = ((f % 23) as f32 * 0.037, (f % 31) as f32 * 0.029);
            uv.extend([u, v, u + 0.11, v, u + 0.11, v + 0.07, u, v + 0.07]);
            tris.extend([c, c + 1, c + 2, c, c + 2, c + 3]);
        }
        m.uv = Some(uv);
        (m, tris)
    }

    #[test]
    fn threads_report_bit_for_bit_what_one_thread_does() {
        let (m, tris) = crowd();
        let run = |budget, split| overlaps_split(&m, &tris, budget, &mut || false, split).unwrap();
        let one = run(None, usize::MAX);
        assert!(!one.overlaps.is_empty() && one.complete());
        assert_eq!(one, run(None, 0));
        // Limits that stop the scan stop it at the same pair.
        for budget in [
            OverlapBudget {
                candidates: 20_000_000,
                clips: 50,
                pairs: 200_000,
            },
            OverlapBudget {
                candidates: 20_000_000,
                clips: 2_000_000,
                pairs: 3,
            },
        ] {
            let one = run(Some(budget), usize::MAX);
            assert!(!one.complete());
            assert_eq!(one, run(Some(budget), 0));
        }
    }

    /// Quads, each with its own four vertices (its own island) unless
    /// `strip`, which joins neighbours along their shared edge. Each square
    /// is (u0, v0, u1, v1); the triangles split every quad along 0-2.
    fn quads(squares: &[[f32; 4]], strip: bool) -> (MeshData, Vec<i32>) {
        let joined: Vec<usize> = if strip {
            (1..squares.len()).collect()
        } else {
            Vec::new()
        };
        mixed(squares, &joined)
    }

    fn check(squares: &[[f32; 4]], strip: bool) -> UvOverlap {
        let (m, tris) = quads(squares, strip);
        uv_overlaps(&m, &tris).unwrap()
    }

    /// Quads like `quads`, each joined to the one before it (sharing that
    /// edge's vertices) only when its index is in `joined`.
    fn mixed(squares: &[[f32; 4]], joined: &[usize]) -> (MeshData, Vec<i32>) {
        let mut m = MeshData::default();
        let (mut uv, mut tris) = (Vec::new(), Vec::new());
        let (mut next_vert, mut right) = (0i32, (0i32, 0i32));
        for (i, s) in squares.iter().enumerate() {
            let (a, d) = if joined.contains(&i) {
                right
            } else {
                next_vert += 2;
                (next_vert - 2, next_vert - 1)
            };
            let (b, c) = (next_vert, next_vert + 1);
            next_vert += 2;
            let base = m.loop_verts.len() as i32;
            m.loop_start.push(base);
            m.loop_verts.extend([a, b, c, d]);
            uv.extend([s[0], s[1], s[2], s[1], s[2], s[3], s[0], s[3]]);
            tris.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
            right = (b, c);
        }
        m.uv = Some(uv);
        (m, tris)
    }

    fn mixed_check(squares: &[[f32; 4]], joined: &[usize]) -> UvOverlap {
        let (m, tris) = mixed(squares, joined);
        uv_overlaps(&m, &tris).unwrap()
    }

    /// Island pairs and their pairwise areas, rounded to 1e-6.
    fn found(list: &[IslandOverlap]) -> Vec<((usize, usize), f64)> {
        list.iter()
            .map(|x| (x.faces, (x.pairwise_area * 1e6).round() / 1e6))
            .collect()
    }

    #[test]
    fn partial_overlap_below_unit_area_is_found() {
        let o = check(&[[0.1, 0.1, 0.3, 0.3], [0.2, 0.1, 0.4, 0.3]], false);
        assert!(o.complete(), "{o:?}");
        assert_eq!(o.valid_triangles, 4);
        assert_eq!(found(&o.overlaps), vec![((0, 1), 0.02)], "{o:?}");
        assert!(o.self_overlaps.is_empty());
        assert!((o.pairwise_overlap_area - 0.02).abs() < 1e-7);
    }

    #[test]
    fn contained_island_is_an_overlap_whichever_comes_first() {
        for squares in [
            [[0.1, 0.1, 0.5, 0.5], [0.2, 0.2, 0.3, 0.3]],
            [[0.2, 0.2, 0.3, 0.3], [0.1, 0.1, 0.5, 0.5]],
        ] {
            let o = check(&squares, false);
            assert_eq!(found(&o.overlaps), vec![((0, 1), 0.01)], "{o:?}");
        }
    }

    #[test]
    fn touching_edges_corners_and_float_noise_are_not_overlaps() {
        let o = check(
            &[
                [0.1, 0.1, 0.3, 0.3],
                [0.3, 0.1, 0.5, 0.3],
                [0.5, 0.3, 0.7, 0.5],
                [0.7 - 1e-7, 0.3, 0.9, 0.5],
                // Far from the origin, where f32 steps are coarser.
                [100.25, 3.5, 100.5, 3.75],
                [100.5 - 2e-6, 3.5, 100.75, 3.75],
            ],
            false,
        );
        assert!(o.complete(), "{o:?}");
        assert!(o.overlaps.is_empty() && o.self_overlaps.is_empty(), "{o:?}");
        // Positive zero: an empty sum must not print as -0.
        assert!(o.pairwise_overlap_area == 0.0 && o.pairwise_overlap_area.is_sign_positive());
        // Neighbours in one island, and a valid split of a concave face.
        let o = check(
            &[
                [0.1, 0.1, 0.2, 0.2],
                [0.2, 0.1, 0.3, 0.2],
                [0.3, 0.1, 0.4, 0.2],
            ],
            true,
        );
        assert!(o.overlaps.is_empty() && o.self_overlaps.is_empty(), "{o:?}");
        let (m, tris) = concave_pair([0, 1, 2, 0, 2, 3]);
        let o = uv_overlaps(&m, &tris[..6]).unwrap();
        assert!(o.complete() && o.self_overlaps.is_empty(), "{o:?}");
    }

    #[test]
    fn thin_exact_and_contained_stacks_are_overlaps() {
        // Narrower than the edge tolerance, but real copies.
        let w = 2f32.powi(-19);
        let near = |got: f64, want: f64| (got - want).abs() < want * 0.01;
        for at in [0, 64] {
            let mut squares = vec![[0.0, 0.0, w, 1.0]; 64];
            squares.insert(at, [0.0, 0.0, 1.0, 1.0]);
            let o = check(&squares, false);
            assert!(o.complete() && o.self_overlaps.is_empty());
            assert_eq!(o.overlaps.len(), 65 * 64 / 2);
            assert!(
                near(o.pairwise_overlap_area, 2080.0 * w as f64),
                "{}",
                o.pairwise_overlap_area
            );
        }
        // One strip inside a square, wherever it meets the diagonal. A tip the
        // diagonal cuts off can be too thin to count, so the area may fall
        // slightly short.
        let square = [0.0, 0.0, 1.0, 1.0];
        for strip in [
            [0.5, 0.0, 0.5 + w, 1.0],
            [0.75, 0.125, 0.75 + w, 0.875],
            [0.0, 0.5, 1.0, 0.5 + w],
        ] {
            let area = ((strip[2] - strip[0]) * (strip[3] - strip[1])) as f64;
            for pair in [[square, strip], [strip, square]] {
                let o = check(&pair, false);
                assert_eq!(o.overlaps.len(), 1, "{strip:?} {o:?}");
                let share = o.overlaps[0].pairwise_area / area;
                assert!((0.95..1.001).contains(&share), "{strip:?} {share}");
            }
        }
        // A strip across many small faces, and strips half on each other.
        let mut squares: Vec<_> = (0..16)
            .map(|i| [i as f32 / 16.0, 0.0, (i + 1) as f32 / 16.0, 0.0625])
            .collect();
        squares.push([0.0, 0.03125, 1.0, 0.03125 + w]);
        let o = mixed_check(&squares, &(1..16).collect::<Vec<_>>());
        assert_eq!(o.overlaps.len(), 1, "{o:?}");
        let share = o.overlaps[0].pairwise_area / w as f64;
        assert!((0.95..1.001).contains(&share), "{share}");
        let o = check(&[[0.0, 0.0, w, 1.0], [w / 2.0, 0.0, w * 1.5, 1.0]], false);
        assert_eq!(o.overlaps.len(), 1, "{o:?}");
    }

    #[test]
    fn thin_faces_touching_with_float_noise_are_not_overlaps() {
        let w = 2f32.powi(-19);
        let noise = 2f32.powi(-23); // two f32 steps at 0.5
        let strip = [0.5, 0.0, 0.5 + w, 1.0];
        for other in [
            // A neighbouring strip and wide squares on either side.
            [0.5 + w - noise, 0.0, 0.5 + 2.0 * w, 1.0],
            [0.0, 0.0, 0.5 + noise, 1.0],
            [0.5 + w - noise, 0.0, 1.0, 1.0],
        ] {
            for pair in [[strip, other], [other, strip]] {
                let o = check(&pair, false);
                assert!(o.complete() && o.overlaps.is_empty(), "{other:?} {o:?}");
            }
        }
        // A face flattened to noise along a square's edge covers nothing.
        let (mut m, tris) = quads(&[[0.5, 0.5, 0.75, 0.75], [0.0; 4]], false);
        m.uv.as_mut().unwrap()[8..].copy_from_slice(&[
            0.5,
            0.5,
            0.75,
            0.5,
            0.625,
            0.5 + noise,
            0.5,
            0.5,
        ]);
        let o = uv_overlaps(&m, &tris).unwrap();
        assert!(o.complete() && o.overlaps.is_empty(), "{o:?}");
    }

    #[test]
    fn exact_and_mirrored_copies_are_overlaps() {
        let o = check(
            &[
                [0.1, 0.1, 0.3, 0.3],
                [0.3, 0.1, 0.1, 0.3],
                [0.6, 0.6, 0.7, 0.7],
                [0.1, 0.1, 0.3, 0.3],
                [0.6, 0.6, 0.7, 0.7],
            ],
            false,
        );
        assert!(o.complete(), "{o:?}");
        assert_eq!(
            found(&o.overlaps),
            vec![
                ((0, 1), 0.04),
                ((0, 3), 0.04),
                ((1, 3), 0.04),
                ((2, 4), 0.01)
            ],
            "{o:?}"
        );
        // Pairwise: three layers of 0.04 count three times, not once.
        assert!((o.pairwise_overlap_area - 0.13).abs() < 1e-7, "{o:?}");
    }

    #[test]
    fn folds_of_any_kind_are_self_overlaps() {
        // Mirrored halves folded exactly onto each other.
        let o = check(&[[0.1, 0.1, 0.3, 0.3], [0.3, 0.1, 0.1, 0.3]], true);
        assert!(o.complete() && o.overlaps.is_empty(), "{o:?}");
        assert_eq!(found(&o.self_overlaps), vec![((0, 0), 0.04)], "{o:?}");
        // Three exact layers (a zigzag): three pairs of layers.
        let o = check(
            &[
                [0.1, 0.1, 0.3, 0.3],
                [0.3, 0.1, 0.1, 0.3],
                [0.1, 0.1, 0.3, 0.3],
            ],
            true,
        );
        assert_eq!(found(&o.self_overlaps), vec![((0, 0), 0.12)], "{o:?}");
        // A partial fold, one short of the middle, and a sliver.
        for (squares, area) in [
            (
                vec![
                    [0.1, 0.1, 0.2, 0.2],
                    [0.2, 0.1, 0.3, 0.2],
                    [0.3, 0.1, 0.25, 0.2],
                ],
                0.005,
            ),
            (vec![[0.1, 0.1, 0.3, 0.3], [0.3, 0.1, 0.12, 0.3]], 0.036),
            (vec![[0.1, 0.1, 0.3, 0.3], [0.3, 0.1, 0.29996, 0.3]], 8e-6),
        ] {
            let o = check(&squares, true);
            assert_eq!(found(&o.self_overlaps), vec![((0, 0), area)], "{o:?}");
        }
    }

    #[test]
    fn folded_island_over_half_of_another_island() {
        // Island 0 folded twice over u 0-0.125; island 2 spans u 0-0.25.
        let o = mixed_check(
            &[
                [0.0, 0.0, 0.125, 0.5],
                [0.125, 0.0, 0.0, 0.5],
                [0.0, 0.0, 0.25, 0.5],
            ],
            &[1],
        );
        assert_eq!(found(&o.overlaps), vec![((0, 2), 0.125)], "{o:?}");
        assert_eq!(found(&o.self_overlaps), vec![((0, 0), 0.0625)], "{o:?}");
    }

    #[test]
    fn partial_triple_fold_and_pile_are_self_overlaps() {
        // u 0-0.125 three times, then 0-0.5 once: three pairs of 0.0625.
        let o = mixed_check(
            &[
                [0.0, 0.0, 0.125, 0.5],
                [0.125, 0.0, 0.0, 0.5],
                [0.0, 0.0, 0.5, 0.5],
            ],
            &[1, 2],
        );
        assert_eq!(found(&o.self_overlaps), vec![((0, 0), 0.1875)], "{o:?}");
        // Three quads flat, three piled on the third: four layers, six pairs.
        let o = mixed_check(
            &[
                [0.0, 0.0, 0.1, 0.1],
                [0.1, 0.0, 0.2, 0.1],
                [0.2, 0.0, 0.3, 0.1],
                [0.3, 0.0, 0.2, 0.1],
                [0.2, 0.0, 0.3, 0.1],
                [0.3, 0.0, 0.2, 0.1],
            ],
            &[1, 2, 3, 4, 5],
        );
        assert_eq!(found(&o.self_overlaps), vec![((0, 0), 0.06)], "{o:?}");
    }

    #[test]
    fn near_copies_are_every_pair() {
        let o = check(
            &[
                [0.1, 0.1, 0.6, 0.6],
                [0.1004, 0.1, 0.6004, 0.6],
                [0.1008, 0.1, 0.6008, 0.6],
            ],
            false,
        );
        let mut pairs: Vec<_> = o.overlaps.iter().map(|x| x.faces).collect();
        pairs.sort_unstable();
        assert_eq!(pairs, vec![(0, 1), (0, 2), (1, 2)], "{o:?}");
    }

    /// Two separate quads with the same concave UV outline (reflex at
    /// corner 2): the first split on 0-2 (valid), the second as `second`.
    fn concave_pair(second: [i32; 6]) -> (MeshData, Vec<i32>) {
        let mut m = MeshData {
            loop_start: vec![0, 4],
            loop_verts: (0..8).collect(),
            ..Default::default()
        };
        m.uv = Some([0.0, 0.0, 0.5, 0.0, 0.125, 0.125, 0.0, 0.5].repeat(2));
        let mut tris = vec![0, 1, 2, 0, 2, 3];
        tris.extend(second.map(|c| c + 4));
        (m, tris)
    }

    #[test]
    fn matched_concave_faces_overlap_and_a_bad_split_overlaps_itself() {
        // Same outline, both split validly: one overlap of the whole face.
        let (m, tris) = concave_pair([0, 1, 2, 0, 2, 3]);
        let o = uv_overlaps(&m, &tris).unwrap();
        assert_eq!(found(&o.overlaps), vec![((0, 1), 0.0625)], "{o:?}");
        assert!(o.self_overlaps.is_empty(), "{o:?}");
        // The second split on 1-3: its triangles fill the notch and double
        // part of the face. The notch only touches the first face.
        let (m, tris) = concave_pair([0, 1, 3, 1, 2, 3]);
        let o = uv_overlaps(&m, &tris).unwrap();
        assert_eq!(found(&o.overlaps), vec![((0, 1), 0.0625)], "{o:?}");
        assert_eq!(found(&o.self_overlaps), vec![((1, 1), 0.0625)], "{o:?}");
    }

    #[test]
    fn bow_tie_beside_a_copied_square_is_reported() {
        // Island 0: a 0.25 square and a bow-tie quad on its right edge.
        // Island 2: a copy of the square.
        let mut m = MeshData {
            loop_start: vec![0, 4, 8],
            loop_verts: vec![0, 1, 2, 3, 1, 4, 5, 2, 6, 7, 8, 9],
            ..Default::default()
        };
        m.uv = Some(vec![
            0.0, 0.0, 0.25, 0.0, 0.25, 0.25, 0.0, 0.25, //
            0.25, 0.0, 0.5, 0.25, 0.5, 0.0, 0.25, 0.25, //
            0.0, 0.0, 0.25, 0.0, 0.25, 0.25, 0.0, 0.25,
        ]);
        let tris = [0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7, 8, 9, 10, 8, 10, 11];
        let o = uv_overlaps(&m, &tris).unwrap();
        assert!(o.complete(), "{o:?}");
        assert_eq!(found(&o.overlaps), vec![((0, 2), 0.0625)], "{o:?}");
        assert_eq!(found(&o.self_overlaps), vec![((0, 0), 0.015625)], "{o:?}");
    }

    #[test]
    fn bow_tie_faces_overlap_themselves_even_with_zero_signed_area() {
        for (uv, area) in [
            // Symmetric: the face's signed area is 0.
            (vec![0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0], 0.25),
            // Lopsided: triangles share (0, 0), (1, 0), (1/3, 1/3).
            (vec![0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.5], 1.0 / 6.0),
        ] {
            let (mut m, tris) = quads(&[[0.0, 0.0, 1.0, 1.0]], false);
            m.uv = Some(uv);
            let o = uv_overlaps(&m, &tris).unwrap();
            assert_eq!(o.self_overlaps.len(), 1, "{o:?}");
            assert!(
                (o.self_overlaps[0].pairwise_area - area).abs() < 1e-7,
                "{o:?}"
            );
        }
    }

    #[test]
    fn non_finite_and_out_of_range_corners_are_counted_and_incomplete() {
        let (mut m, mut tris) = quads(&[[0.1, 0.1, 0.3, 0.3], [0.2, 0.1, 0.4, 0.3]], false);
        m.uv.as_mut().unwrap()[2] = f32::NAN; // corner 1: only in triangle 0
        tris.extend([0, 1, 99]);
        let o = uv_overlaps(&m, &tris).unwrap();
        assert_eq!((o.valid_triangles, o.unchecked_triangles), (3, 2), "{o:?}");
        assert_eq!(o.bad_corner_triangles, 1);
        assert_eq!(
            o.incomplete.as_deref(),
            Some(
                "1 triangle(s) with non-finite UVs and 1 triangle(s) with corners outside the mesh not checked"
            )
        );
        // The rest is still compared and reported, and every number is finite.
        assert_eq!(o.overlaps.len(), 1, "{o:?}");
        assert!(o.pairwise_overlap_area.is_finite() && o.pairwise_overlap_area > 0.0);
        let (mut m, tris) = quads(&[[0.1, 0.1, 0.3, 0.3]], false);
        m.uv.as_mut().unwrap()[0] = f32::INFINITY;
        let o = uv_overlaps(&m, &tris).unwrap();
        assert_eq!(o.unchecked_triangles, 2);
        assert_eq!(
            o.incomplete.as_deref(),
            Some("2 triangle(s) with non-finite UVs not checked")
        );
    }

    #[test]
    fn a_copy_of_an_island_with_unchecked_faces_is_still_reported() {
        let (mut m, tris) = mixed(
            &[
                [0.1, 0.1, 0.3, 0.3],
                [0.3, 0.1, 0.5, 0.3],
                [0.1, 0.1, 0.3, 0.3],
            ],
            &[1],
        );
        let uv = m.uv.as_mut().unwrap();
        for c in [5, 6] {
            uv[c * 2] = f32::NAN;
        }
        let o = uv_overlaps(&m, &tris).unwrap();
        assert!(!o.complete(), "{o:?}");
        assert_eq!(found(&o.overlaps), vec![((0, 2), 0.04)], "{o:?}");
    }

    #[test]
    fn trailing_triangle_indices_are_counted() {
        let (m, mut tris) = quads(&[[0.1, 0.1, 0.3, 0.3]], false);
        tris.push(0);
        let o = uv_overlaps(&m, &tris).unwrap();
        assert!(!o.complete(), "{o:?}");
        assert_eq!(o.unchecked_triangles, 1, "{o:?}");
    }

    fn budget(candidates: usize, clips: usize, pairs: usize) -> OverlapBudget {
        OverlapBudget {
            candidates,
            clips,
            pairs,
        }
    }

    #[test]
    fn coincident_heap_stops_at_each_budget_and_keeps_what_it_found() {
        let squares = vec![[0.1, 0.1, 0.3, 0.3]; 200];
        let (m, tris) = quads(&squares, false);
        let o = uv_overlaps_within(&m, &tris, budget(1_000_000, 500, 1_000_000)).unwrap();
        assert_eq!(
            o.incomplete.as_deref(),
            Some("stopped after testing 500 overlapping triangle pairs (limit 500)")
        );
        // What was found before the stop is reported.
        assert!(
            !o.overlaps.is_empty() && o.pairwise_overlap_area > 0.0,
            "{o:?}"
        );
        let o = uv_overlaps_within(&m, &tris, budget(1_000_000, 1_000_000, 50)).unwrap();
        assert_eq!(
            o.incomplete.as_deref(),
            Some("stopped at 50 overlapping island pairs (limit 50)")
        );
        assert_eq!(o.overlaps.len(), 50, "{o:?}");
        let o = uv_overlaps_within(&m, &tris, budget(1_000, 1_000_000, 1_000_000)).unwrap();
        assert_eq!(
            o.incomplete.as_deref(),
            Some("stopped after testing 1000 candidate triangle pairs (limit 1000)")
        );
        let o = uv_overlaps_within(&m, &tris, budget(300, 1_000_000, 1_000_000)).unwrap();
        assert_eq!(
            o.incomplete.as_deref(),
            Some("stopped after placing 300 triangle cells (limit 300)")
        );
        // A stop and left-out triangles are both reported.
        let (mut nan, tris) = quads(&squares, false);
        nan.uv.as_mut().unwrap()[2] = f32::NAN;
        let o = uv_overlaps_within(&nan, &tris, budget(1_000_000, 500, 1_000_000)).unwrap();
        assert_eq!(
            o.incomplete.as_deref(),
            Some(
                "stopped after testing 500 overlapping triangle pairs (limit 500); 1 triangle(s) with non-finite UVs not checked"
            )
        );
        // Within the default budget every one of the 19900 pairs is found.
        let o = uv_overlaps(&m, &tris).unwrap();
        assert!(o.complete(), "{o:?}");
        assert_eq!(o.overlaps.len(), 200 * 199 / 2);
    }

    #[test]
    fn default_budget_grows_with_the_mesh_within_bounds() {
        let small = OverlapBudget::scaled(10);
        assert_eq!(
            (small.candidates, small.clips, small.pairs),
            (20_000_000, 2_000_000, 200_000)
        );
        let mid = OverlapBudget::scaled(1_000_000);
        assert_eq!((mid.candidates, mid.clips), (40_000_000, 16_000_000));
        let huge = OverlapBudget::scaled(usize::MAX);
        assert_eq!((huge.candidates, huge.clips), (100_000_000, 40_000_000));
    }

    #[test]
    fn cancel_stops_the_comparison_and_says_so() {
        let squares = vec![[0.1, 0.1, 0.3, 0.3]; 300];
        let (m, tris) = quads(&squares, false);
        let mut asked = 0;
        let o = uv_overlaps_checked(&m, &tris, None, &mut || {
            asked += 1;
            true
        })
        .unwrap();
        assert_eq!(asked, 1);
        assert!(o.cancelled, "{o:?}");
        assert_eq!(
            o.incomplete.as_deref(),
            Some("cancelled after testing 65536 candidate triangle pairs")
        );
        let mut asked = 0;
        let o = uv_overlaps_checked(&m, &tris, None, &mut || {
            asked += 1;
            false
        })
        .unwrap();
        assert!(asked > 0 && o.complete() && !o.cancelled, "{asked}");
    }

    #[test]
    fn no_uv_layer_and_no_triangles() {
        let (mut m, tris) = quads(&[[0.1, 0.1, 0.3, 0.3]], false);
        let o = uv_overlaps(&m, &[]).unwrap();
        assert!(o.complete() && o.valid_triangles == 0 && o.overlaps.is_empty());
        let o = uv_overlaps(&m, &tris[..3]).unwrap();
        assert!(o.complete() && o.valid_triangles == 1);
        m.uv = None;
        assert!(uv_overlaps(&m, &tris).is_none());
    }

    #[test]
    fn rotated_and_far_layouts_keep_their_overlap() {
        // The partial-overlap pair turned 37 degrees and moved to tile 7.
        let (mut m, tris) = quads(&[[0.1, 0.1, 0.3, 0.3], [0.2, 0.1, 0.4, 0.3]], false);
        let (s, c) = 37f32.to_radians().sin_cos();
        for p in m.uv.as_mut().unwrap().chunks_mut(2) {
            let (u, v) = (p[0], p[1]);
            p[0] = u * c - v * s + 7.0;
            p[1] = u * s + v * c;
        }
        let o = uv_overlaps(&m, &tris).unwrap();
        assert_eq!(o.overlaps.len(), 1, "{o:?}");
        assert!((o.pairwise_overlap_area - 0.02).abs() < 1e-5, "{o:?}");
    }
}
