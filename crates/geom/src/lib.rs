//! Pure-Rust geometry analysis on raw mesh buffers. No Blender, no Python:
//! everything here is plain arrays in, numbers out, and unit-tested.

pub mod pixels;

use std::collections::HashMap;

mod closest;
mod shading;
mod solid;
mod uv_align;
mod uv_overlap;
pub use closest::closest_segments;
pub use shading::{
    Feed, Fix, ImageUse, KELVIN_RANGE, MapRole, NameRole, ambiguity, blackbody, image_role,
    name_role, repair_plan, resolve_role, udim_tile_path,
};
pub use solid::{Gaps, Solid, Surface, surface};
pub use uv_align::{
    IslandDirection, island_directions, rotate_islands, spread, texel_density, uv_islands,
};
pub use uv_overlap::{
    IslandOverlap, OverlapBudget, UvOverlap, uv_overlaps, uv_overlaps_checked, uv_overlaps_within,
};
pub mod camera;
pub mod inventory;
pub use inventory::*;

/// Raw arrays of one mesh in Blender's layout.
#[derive(Default, Clone)]
pub struct MeshData {
    /// Vertex positions, xyz per vertex.
    pub co: Vec<f32>,
    /// Two vertex indices per edge.
    pub edges: Vec<i32>,
    /// Vertex index per face corner.
    pub loop_verts: Vec<i32>,
    /// Edge index per face corner (the edge leaving that corner).
    pub loop_edges: Vec<i32>,
    /// First corner of each face.
    pub loop_start: Vec<i32>,
    /// uv per face corner, if the mesh has a UV layer.
    pub uv: Option<Vec<f32>>,
}

type V3 = [f64; 3];

fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn len(a: V3) -> f64 {
    dot(a, a).sqrt()
}

impl MeshData {
    pub fn verts(&self) -> usize {
        self.co.len() / 3
    }
    pub fn edge_count(&self) -> usize {
        self.edges.len() / 2
    }
    pub fn faces(&self) -> usize {
        self.loop_start.len()
    }
    pub fn corners(&self) -> usize {
        self.loop_verts.len()
    }
    /// Corner range of a face.
    pub fn face(&self, i: usize) -> std::ops::Range<usize> {
        let start = self.loop_start[i] as usize;
        let end = self
            .loop_start
            .get(i + 1)
            .map(|s| *s as usize)
            .unwrap_or(self.corners());
        start..end.max(start)
    }
    pub fn point(&self, i: usize) -> V3 {
        [
            self.co[i * 3] as f64,
            self.co[i * 3 + 1] as f64,
            self.co[i * 3 + 2] as f64,
        ]
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct UvStats {
    /// Face corners whose uv lies outside the 0-1 square.
    pub outside: usize,
    /// Faces with real area in 3D but none in UV space.
    pub collapsed_faces: usize,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Analysis {
    pub verts: usize,
    pub edges: usize,
    pub faces: usize,
    pub tris: usize,
    pub quads: usize,
    pub ngons: usize,
    /// Edges used by exactly one face: the mesh is open there.
    pub boundary_edges: usize,
    /// Edges shared by three or more faces.
    pub nonmanifold_edges: usize,
    /// Edges used by no face.
    pub wire_edges: usize,
    /// Vertices used by no edge.
    pub loose_verts: usize,
    /// Two-face edges whose faces wind the same way: one of them is flipped.
    pub flipped_edges: usize,
    pub degenerate_faces: usize,
    pub zero_length_edges: usize,
    /// Vertices sharing a position with another vertex.
    pub duplicate_verts: usize,
    /// Connected pieces (loose vertices not counted).
    pub shells: usize,
    /// No boundary, non-manifold or wire edges and at least one face.
    pub closed: bool,
    /// Signed volume; meaningful when closed. Negative means inside-out.
    pub volume: f64,
    pub area: f64,
    pub size: [f64; 3],
    pub uv: Option<UvStats>,
}

impl Analysis {
    pub fn watertight(&self) -> bool {
        self.closed && self.flipped_edges == 0
    }
}

/// A multiply-and-rotate hasher for the integer keys of the mesh tables.
/// The default SipHash dominates on meshes with millions of corners; these
/// tables are only looked up, never iterated in an order that shows.
#[derive(Default, Clone, Copy)]
pub(crate) struct FastHasher(u64);

impl FastHasher {
    #[inline]
    fn add(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

impl std::hash::Hasher for FastHasher {
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.add(u64::from_le_bytes(word));
        }
    }
    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.add(v as u64);
    }
    #[inline]
    fn write_i32(&mut self, v: i32) {
        self.add(v as u32 as u64);
    }
    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.add(v);
    }
    #[inline]
    fn write_i64(&mut self, v: i64) {
        self.add(v as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        // The table reads both the low and the high bits: fold them together.
        let h = self.0;
        (h ^ (h >> 32))
            .wrapping_mul(0xd6e8_feb8_6659_fd93)
            .rotate_left(29)
    }
}

pub(crate) type FastMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<FastHasher>>;

pub(crate) fn fast_map<K, V>(capacity: usize) -> FastMap<K, V> {
    HashMap::with_capacity_and_hasher(capacity, Default::default())
}

fn find(parent: &mut [u32], mut x: u32) -> u32 {
    while parent[x as usize] != x {
        parent[x as usize] = parent[parent[x as usize] as usize];
        x = parent[x as usize];
    }
    x
}

pub fn analyze(m: &MeshData) -> Analysis {
    analyze_split(m, PARALLEL_VERTS)
}

/// Meshes with at least this many vertices are worth a second thread.
const PARALLEL_VERTS: usize = 50_000;

/// Vertices sharing a position: snaps them to a fine grid and counts the
/// shared cells.
fn duplicate_verts(m: &MeshData, diag: f64) -> usize {
    let cell = diag * 1e-6;
    let mut cells: FastMap<(i64, i64, i64), u32> = fast_map(m.verts());
    for i in 0..m.verts() {
        let p = m.point(i);
        *cells
            .entry((
                (p[0] / cell).round() as i64,
                (p[1] / cell).round() as i64,
                (p[2] / cell).round() as i64,
            ))
            .or_insert(0) += 1;
    }
    cells
        .values()
        .filter(|c| **c > 1)
        .map(|c| *c as usize)
        .sum()
}

fn analyze_split(m: &MeshData, parallel_from: usize) -> Analysis {
    let (nv, ne, nf) = (m.verts(), m.edge_count(), m.faces());
    let mut a = Analysis {
        verts: nv,
        edges: ne,
        faces: nf,
        ..Default::default()
    };
    if nv == 0 {
        return a;
    }
    let mut min = [f64::MAX; 3];
    let mut max = [f64::MIN; 3];
    for i in 0..nv {
        let p = m.point(i);
        for k in 0..3 {
            min[k] = min[k].min(p[k]);
            max[k] = max[k].max(p[k]);
        }
    }
    a.size = sub(max, min);
    let diag = len(a.size).max(1e-12);
    if nv < parallel_from {
        topology(m, diag, &mut a);
        a.duplicate_verts = duplicate_verts(m, diag);
    } else {
        // Neither part reads what the other writes.
        a.duplicate_verts = std::thread::scope(|s| {
            let duplicates = s.spawn(|| duplicate_verts(m, diag));
            topology(m, diag, &mut a);
            duplicates
                .join()
                .unwrap_or_else(|p| std::panic::resume_unwind(p))
        });
    }
    a
}

/// Everything about faces, edges and shells.
fn topology(m: &MeshData, diag: f64, a: &mut Analysis) {
    let (nv, ne, nf) = (m.verts(), m.edge_count(), m.faces());

    // Per edge: how many faces use it, and the direction the first one took.
    let mut edge_faces = vec![0u32; ne];
    let mut edge_dir = vec![0i8; ne];
    let mut area_eps_hits = 0usize;
    let area_eps = diag * diag * 1e-12;
    let mut uv = m.uv.as_ref().map(|_| UvStats::default());
    for f in 0..nf {
        let r = m.face(f);
        let n = r.len();
        match n {
            0..=2 => {
                a.degenerate_faces += 1;
                continue;
            }
            3 => a.tris += 1,
            4 => {
                a.quads += 1;
                a.tris += 2;
            }
            _ => {
                a.ngons += 1;
                a.tris += n - 2;
            }
        }
        // Newell's method: area vector of a planar or near-planar polygon.
        let mut normal = [0.0; 3];
        let origin = m.point(m.loop_verts[r.start] as usize);
        for c in r.clone() {
            let next = if c + 1 == r.end { r.start } else { c + 1 };
            let (v0, v1) = (m.loop_verts[c] as usize, m.loop_verts[next] as usize);
            let (p0, p1) = (m.point(v0), m.point(v1));
            let x = cross(p0, p1);
            for k in 0..3 {
                normal[k] += x[k];
            }
            // Signed volume of the tetrahedron (origin of space, p0, p1) fan.
            if c != r.start && next != r.start {
                a.volume += dot(origin, cross(p0, p1)) / 6.0;
            }
            let e = m.loop_edges[c] as usize;
            if e < ne {
                let dir: i8 = if m.edges[e * 2] as usize == v0 { 1 } else { -1 };
                edge_faces[e] += 1;
                if edge_faces[e] == 1 {
                    edge_dir[e] = dir;
                } else if edge_faces[e] == 2 && edge_dir[e] == dir {
                    a.flipped_edges += 1;
                }
            }
        }
        let face_area = len(normal) / 2.0;
        a.area += face_area;
        if face_area < area_eps {
            area_eps_hits += 1;
        } else if let (Some(stats), Some(uvs)) = (uv.as_mut(), m.uv.as_ref()) {
            let mut uv_area = 0.0f64;
            for c in r.clone() {
                let next = if c + 1 == r.end { r.start } else { c + 1 };
                let (u0, v0) = (uvs[c * 2] as f64, uvs[c * 2 + 1] as f64);
                let (u1, v1) = (uvs[next * 2] as f64, uvs[next * 2 + 1] as f64);
                uv_area += u0 * v1 - u1 * v0;
            }
            if uv_area.abs() < 1e-12 {
                stats.collapsed_faces += 1;
            }
        }
    }
    a.degenerate_faces += area_eps_hits;
    if let (Some(stats), Some(uvs)) = (uv.as_mut(), m.uv.as_ref()) {
        stats.outside = uvs
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|c| c[0] < -1e-4 || c[0] > 1.0001 || c[1] < -1e-4 || c[1] > 1.0001)
            .count();
    }
    a.uv = uv;

    // Edges: boundary, non-manifold, wire, zero length. Shells via union-find.
    let mut parent: Vec<u32> = (0..nv as u32).collect();
    let mut used = vec![false; nv];
    for (e, &faces) in edge_faces.iter().enumerate() {
        let (v0, v1) = (m.edges[e * 2] as usize, m.edges[e * 2 + 1] as usize);
        if v0 >= nv || v1 >= nv {
            continue;
        }
        used[v0] = true;
        used[v1] = true;
        match faces {
            0 => a.wire_edges += 1,
            1 => a.boundary_edges += 1,
            2 => {}
            _ => a.nonmanifold_edges += 1,
        }
        if len(sub(m.point(v0), m.point(v1))) < diag * 1e-9 {
            a.zero_length_edges += 1;
        }
        let (r0, r1) = (find(&mut parent, v0 as u32), find(&mut parent, v1 as u32));
        if r0 != r1 {
            parent[r0 as usize] = r1;
        }
    }
    a.loose_verts = used.iter().filter(|u| !**u).count();
    a.shells = (0..nv)
        .filter(|v| used[*v] && find(&mut parent, *v as u32) == *v as u32)
        .count();

    a.closed = nf > 0 && a.boundary_edges == 0 && a.nonmanifold_edges == 0 && a.wire_edges == 0;
}

/// UV health of one layer, as reported by the uv audit.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct UvAudit {
    /// Summed UV area of all faces as a fraction of the 0-1 square. Above 1
    /// means tiling or overlaps.
    pub coverage: f64,
    /// Faces with no area in UV space.
    pub zero_area_faces: usize,
    /// Faces wound the other way in UV space (mirrored islands).
    pub flipped_faces: usize,
    /// Face corners outside the 0-1 square.
    pub outside_corners: usize,
    /// Groups of faces connected through edges with matching UVs.
    pub islands: usize,
    /// Islands that reach outside the 0-1 square.
    pub islands_outside: usize,
}

/// An edge by its two vertices and the (quantised) UVs at each end.
type UvEdge = (i32, i32, (i64, i64), (i64, i64));

fn uv_key(u: f32, v: f32) -> (i64, i64) {
    (round_i64(u as f64 * 1e5), round_i64(v as f64 * 1e5))
}

/// `x.round() as i64` without the library call `round` is on x86-64: the
/// largest number below 0.5, added away from zero, then truncated.
fn round_i64(x: f64) -> i64 {
    (x + 0.499_999_999_999_999_94_f64.copysign(x)) as i64
}

/// Union-find parents of the faces, joined through edges whose UVs match on
/// both sides. The edges seen so far hang in lists from their lower vertex:
/// a vertex has few edges and neighbouring faces touch neighbouring
/// vertices, so this stays in cache where a hash map would not. Past
/// `CROWD` edges on one vertex (the hub of a fan) a hash map takes over.
pub(crate) fn join_faces(m: &MeshData, uvs: &[f32]) -> Vec<u32> {
    const NONE: u32 = u32::MAX;
    const CROWD: usize = 32;
    let mut crowded: FastMap<UvEdge, u32> = fast_map(0);
    let nf = m.faces();
    let mut parent: Vec<u32> = (0..nf as u32).collect();
    let mut head = vec![NONE; m.verts().max(1)];
    let mut seen: Vec<(UvEdge, u32, u32)> = Vec::with_capacity(m.corners() / 2 + 16);
    for f in 0..nf {
        let r = m.face(f);
        if r.is_empty() {
            continue;
        }
        let corner = |c: usize| (m.loop_verts[c], uv_key(uvs[c * 2], uvs[c * 2 + 1]));
        let first = corner(r.start);
        let mut here = first;
        for c in r.clone() {
            let next = if c + 1 == r.end { first } else { corner(c + 1) };
            let ((a0, k0), (a1, k1)) = (here, next);
            here = next;
            let key = if a0 <= a1 {
                (a0, a1, k0, k1)
            } else {
                (a1, a0, k1, k0)
            };
            // The whole key is compared, so a stray index only shares a list.
            let slot = usize::try_from(key.0)
                .ok()
                .filter(|v| *v < head.len())
                .unwrap_or(0);
            let (mut at, mut steps) = (head[slot], 0);
            while at != NONE && seen[at as usize].0 != key {
                at = seen[at as usize].2;
                steps += 1;
            }
            let other = if at != NONE {
                Some(seen[at as usize].1)
            } else if steps < CROWD {
                seen.push((key, f as u32, head[slot]));
                head[slot] = seen.len() as u32 - 1;
                None
            } else {
                let known = crowded.get(&key).copied();
                if known.is_none() {
                    crowded.insert(key, f as u32);
                }
                known
            };
            if let Some(other) = other {
                let (x, y) = (find(&mut parent, f as u32), find(&mut parent, other));
                if x != y {
                    parent[x as usize] = y;
                }
            }
        }
    }
    parent
}

fn outside(u: f32, v: f32) -> bool {
    !(-1e-4..=1.0001).contains(&u) || !(-1e-4..=1.0001).contains(&v)
}

/// Audits the UVs of `m` (None when it has no UV layer).
pub fn uv_audit(m: &MeshData) -> Option<UvAudit> {
    let uvs = m.uv.as_ref()?;
    let nf = m.faces();
    let mut a = UvAudit::default();
    let mut parent = join_faces(m, uvs);
    for f in 0..nf {
        let r = m.face(f);
        let mut area = 0.0f64;
        for c in r.clone() {
            let next = if c + 1 == r.end { r.start } else { c + 1 };
            let (u0, v0) = (uvs[c * 2], uvs[c * 2 + 1]);
            let (u1, v1) = (uvs[next * 2], uvs[next * 2 + 1]);
            area += u0 as f64 * v1 as f64 - u1 as f64 * v0 as f64;
        }
        area /= 2.0;
        if area.abs() < 1e-12 {
            a.zero_area_faces += 1;
        } else if area < 0.0 {
            a.flipped_faces += 1;
        }
        a.coverage += area.abs();
    }
    a.outside_corners = uvs
        .as_chunks::<2>()
        .0
        .iter()
        .filter(|c| outside(c[0], c[1]))
        .count();
    // Per root face: 0 not an island, 1 an island, 2 an island reaching outside.
    let mut roots = vec![0u8; nf];
    for f in 0..nf {
        let root = find(&mut parent, f as u32) as usize;
        let out = m.face(f).any(|c| outside(uvs[c * 2], uvs[c * 2 + 1]));
        roots[root] = roots[root].max(1 + u8::from(out));
    }
    a.islands = roots.iter().filter(|r| **r > 0).count();
    a.islands_outside = roots.iter().filter(|r| **r == 2).count();
    Some(a)
}

/// Area-weighted face normals of a mesh whose positions are `co`: their
/// sum and the sum of their absolute values.
pub fn normal_sums(m: &MeshData, co: &[V3]) -> (V3, V3) {
    let (mut sum, mut abs) = ([0.0; 3], [0.0; 3]);
    for f in 0..m.faces() {
        let r = m.face(f);
        let mut n = [0.0; 3];
        for c in r.clone() {
            let next = if c + 1 == r.end { r.start } else { c + 1 };
            let p = co[m.loop_verts[c] as usize];
            let q = co[m.loop_verts[next] as usize];
            n[0] += (p[1] - q[1]) * (p[2] + q[2]);
            n[1] += (p[2] - q[2]) * (p[0] + q[0]);
            n[2] += (p[0] - q[0]) * (p[1] + q[1]);
        }
        for i in 0..3 {
            sum[i] += n[i] / 2.0;
            abs[i] += n[i].abs() / 2.0;
        }
    }
    (sum, abs)
}

/// The u and v directions of a planar projection seen along `normal`:
/// u points right and v up, with Z as up unless looking straight along it.
pub fn planar_basis(normal: V3) -> (V3, V3) {
    let n = normalize(normal);
    let up = if n[2].abs() > 0.999 {
        [0.0, if n[2] > 0.0 { 1.0 } else { -1.0 }, 0.0]
    } else {
        [0.0, 0.0, 1.0]
    };
    let u = normalize(cross(up, n));
    (u, cross(n, u))
}

fn normalize(v: V3) -> V3 {
    let l = len(v);
    if l == 0.0 {
        v
    } else {
        [v[0] / l, v[1] / l, v[2] / l]
    }
}

/// Projects every face corner onto the (u, v) plane. With `tile` one UV
/// unit covers that many metres; otherwise the result is fitted into 0-1
/// keeping proportions. None when the projection has no extent.
pub fn planar_uvs(
    co: &[V3],
    loop_verts: &[i32],
    u: V3,
    v: V3,
    tile: Option<[f64; 2]>,
) -> Option<Vec<f32>> {
    let st: Vec<(f64, f64)> = loop_verts
        .iter()
        .map(|i| {
            let p = co[*i as usize];
            (dot(p, u), dot(p, v))
        })
        .collect();
    let out = match tile {
        Some([tu, tv]) => st
            .iter()
            .flat_map(|(s, t)| [(s / tu) as f32, (t / tv) as f32])
            .collect(),
        None => {
            let (mut lo, mut hi) = ([f64::MAX; 2], [f64::MIN; 2]);
            for (s, t) in &st {
                lo = [lo[0].min(*s), lo[1].min(*t)];
                hi = [hi[0].max(*s), hi[1].max(*t)];
            }
            let extent = (hi[0] - lo[0]).max(hi[1] - lo[1]);
            if extent.is_nan() || extent <= 1e-12 {
                return None;
            }
            st.iter()
                .flat_map(|(s, t)| [((s - lo[0]) / extent) as f32, ((t - lo[1]) / extent) as f32])
                .collect()
        }
    };
    Some(out)
}

/// Scales by `scale` and rotates by `rotation` radians (counter-clockwise)
/// about `pivot`, then adds `offset`, in place on [u, v, u, v, ...].
pub fn transform_uvs(
    uv: &mut [f32],
    scale: [f64; 2],
    rotation: f64,
    offset: [f64; 2],
    pivot: [f64; 2],
) {
    let (sin, cos) = rotation.sin_cos();
    for c in uv.as_chunks_mut::<2>().0 {
        let x = (c[0] as f64 - pivot[0]) * scale[0];
        let y = (c[1] as f64 - pivot[1]) * scale[1];
        c[0] = (x * cos - y * sin + pivot[0] + offset[0]) as f32;
        c[1] = (x * sin + y * cos + pivot[1] + offset[1]) as f32;
    }
}

/// Columns for a node graph: sinks at depth 0, their inputs further left.
/// links are (from, to) indices. Returns one depth per node; cycles are cut.
pub fn layer_depths(nodes: usize, links: &[(usize, usize)]) -> Vec<usize> {
    let mut depth = vec![0usize; nodes];
    // Longest path to a sink by relaxation; nodes bounds the iterations.
    for _ in 0..nodes {
        let mut changed = false;
        for (from, to) in links {
            if *from < nodes
                && *to < nodes
                && from != to
                && depth[*from] < depth[*to] + 1
                && depth[*to] + 1 < nodes
            {
                depth[*from] = depth[*to] + 1;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    depth
}

/// Two unit vectors spanning the plane perpendicular to n (n need not be
/// unit length). The first is horizontal whenever n is not vertical.
pub fn plane_basis(n: [f64; 3]) -> ([f64; 3], [f64; 3]) {
    let l = len(n).max(1e-300);
    let n = [n[0] / l, n[1] / l, n[2] / l];
    let helper = if n[2].abs() < 0.9 {
        [0.0, 0.0, 1.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let mut u = cross(helper, n);
    if n[2].abs() >= 0.9 {
        // Keep u along +X and v along +Y for horizontal planes.
        u = cross(n, cross(helper, n));
    }
    let lu = len(u);
    let u = [u[0] / lu, u[1] / lu, u[2] / lu];
    let v = cross(n, u);
    (u, v)
}

/// Line segments where a plane cuts polygons. co holds xyz per vertex,
/// faces lists vertex indices per polygon. A vertex lying on the plane counts
/// as being on its positive side, so faces lying in the plane give nothing.
pub fn plane_section(
    co: &[f64],
    faces: &[Vec<usize>],
    origin: [f64; 3],
    normal: [f64; 3],
) -> Vec<([f64; 3], [f64; 3])> {
    let p = |i: usize| [co[i * 3], co[i * 3 + 1], co[i * 3 + 2]];
    let side: Vec<f64> = (0..co.len() / 3)
        .map(|i| dot(sub(p(i), origin), normal))
        .collect();
    let mut out = Vec::new();
    let mut hits: Vec<[f64; 3]> = Vec::new();
    for f in faces {
        hits.clear();
        for k in 0..f.len() {
            let (a, b) = (f[k], f[(k + 1) % f.len()]);
            let (sa, sb) = (side[a], side[b]);
            if (sa >= 0.0) == (sb >= 0.0) {
                continue;
            }
            let t = sa / (sa - sb);
            let (pa, pb) = (p(a), p(b));
            hits.push([
                pa[0] + (pb[0] - pa[0]) * t,
                pa[1] + (pb[1] - pa[1]) * t,
                pa[2] + (pb[2] - pa[2]) * t,
            ]);
        }
        // A concave face can cross the plane more than twice. Its pieces
        // pair up in order along the cut line, not in order around the face.
        if hits.len() > 2 {
            let o = hits[0];
            let along = hits
                .iter()
                .map(|h| sub(*h, o))
                .max_by(|a, b| dot(*a, *a).total_cmp(&dot(*b, *b)))
                .unwrap_or_default();
            hits.sort_by(|a, b| dot(sub(*a, o), along).total_cmp(&dot(sub(*b, o), along)));
        }
        for [a, b] in hits.as_chunks::<2>().0 {
            out.push((*a, *b));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unit cube with outward-facing quads, built the way Blender stores it.
    fn cube() -> MeshData {
        let co = vec![
            0., 0., 0., 1., 0., 0., 1., 1., 0., 0., 1., 0., 0., 0., 1., 1., 0., 1., 1., 1., 1., 0.,
            1., 1.,
        ];
        let faces: Vec<[i32; 4]> = vec![
            [0, 3, 2, 1],
            [4, 5, 6, 7],
            [0, 1, 5, 4],
            [1, 2, 6, 5],
            [2, 3, 7, 6],
            [3, 0, 4, 7],
        ];
        build(co, &faces.iter().map(|f| f.to_vec()).collect::<Vec<_>>())
    }

    pub(crate) fn build(co: Vec<f32>, faces: &[Vec<i32>]) -> MeshData {
        let mut edges: Vec<i32> = Vec::new();
        let mut index: HashMap<(i32, i32), i32> = HashMap::new();
        let (mut loop_verts, mut loop_edges, mut loop_start) = (Vec::new(), Vec::new(), Vec::new());
        for f in faces {
            loop_start.push(loop_verts.len() as i32);
            for (i, v) in f.iter().enumerate() {
                let w = f[(i + 1) % f.len()];
                let key = (*v.min(&w), *v.max(&w));
                let e = *index.entry(key).or_insert_with(|| {
                    edges.extend([key.0, key.1]);
                    (edges.len() / 2 - 1) as i32
                });
                loop_verts.push(*v);
                loop_edges.push(e);
            }
        }
        MeshData {
            co,
            edges,
            loop_verts,
            loop_edges,
            loop_start,
            uv: None,
        }
    }

    #[test]
    fn a_fan_around_one_vertex_is_one_island_and_stays_fast() {
        // 200,000 triangles share vertex 0: a plain list of its edges would
        // take billions of steps.
        let n = 200_000;
        let mut m = MeshData {
            co: vec![0.0; (n + 1) * 3],
            ..Default::default()
        };
        let mut uv = Vec::new();
        for i in 0..n {
            m.loop_start.push(i as i32 * 3);
            let (a, b) = (i + 1, (i + 1) % n + 1);
            m.loop_verts.extend([0, a as i32, b as i32]);
            for v in [0, a, b] {
                uv.extend([v as f32 / n as f32, (v % 7) as f32 * 0.1]);
            }
        }
        m.uv = Some(uv);
        assert_eq!(uv_audit(&m).unwrap().islands, 1);
        assert!(uv_islands(&m).unwrap().iter().all(|i| *i == 0));
    }

    #[test]
    fn closed_cube() {
        let a = analyze(&cube());
        assert_eq!(
            (a.verts, a.edges, a.faces, a.tris, a.quads),
            (8, 12, 6, 12, 6)
        );
        assert!(a.watertight());
        assert_eq!(
            (
                a.boundary_edges,
                a.nonmanifold_edges,
                a.flipped_edges,
                a.shells
            ),
            (0, 0, 0, 1)
        );
        assert!((a.volume - 1.0).abs() < 1e-9, "volume {}", a.volume);
        assert!((a.area - 6.0).abs() < 1e-9);
    }

    #[test]
    fn open_cube_has_boundary() {
        let mut m = cube();
        // Drop the last face.
        let start = m.loop_start.pop().unwrap() as usize;
        m.loop_verts.truncate(start);
        m.loop_edges.truncate(start);
        let a = analyze(&m);
        assert_eq!(a.boundary_edges, 4);
        assert!(!a.closed);
    }

    #[test]
    fn flipped_face_is_detected() {
        let co = cube().co;
        let mut faces: Vec<Vec<i32>> = vec![
            vec![0, 3, 2, 1],
            vec![4, 5, 6, 7],
            vec![0, 1, 5, 4],
            vec![1, 2, 6, 5],
            vec![2, 3, 7, 6],
            vec![3, 0, 4, 7],
        ];
        faces[1].reverse();
        let a = analyze(&build(co, &faces));
        assert_eq!(a.flipped_edges, 4);
        assert!(a.closed && !a.watertight());
    }

    #[test]
    fn inside_out_cube_has_negative_volume() {
        let co = cube().co;
        let faces: Vec<Vec<i32>> = vec![
            vec![0, 3, 2, 1],
            vec![4, 5, 6, 7],
            vec![0, 1, 5, 4],
            vec![1, 2, 6, 5],
            vec![2, 3, 7, 6],
            vec![3, 0, 4, 7],
        ]
        .into_iter()
        .map(|mut f: Vec<i32>| {
            f.reverse();
            f
        })
        .collect();
        let a = analyze(&build(co, &faces));
        assert!(a.watertight());
        assert!((a.volume + 1.0).abs() < 1e-9);
    }

    #[test]
    fn nonmanifold_duplicates_and_loose() {
        // Three triangles sharing one edge, plus a duplicate and a loose vertex.
        let co = vec![
            0., 0., 0., 1., 0., 0., 0., 1., 0., 0., -1., 0., 0., 0., 1., 0., 0., 1., 5., 5., 5.,
        ];
        let m = build(co, &[vec![0, 1, 2], vec![1, 0, 3], vec![0, 1, 4]]);
        let a = analyze(&m);
        assert_eq!(a.nonmanifold_edges, 1);
        assert_eq!(a.duplicate_verts, 2);
        assert_eq!(a.loose_verts, 2);
        assert_eq!(a.shells, 1);
    }

    #[test]
    fn two_shells_and_degenerate() {
        let co = vec![
            0., 0., 0., 1., 0., 0., 0., 1., 0., 5., 0., 0., 6., 0., 0., 7., 0., 0.,
        ];
        let a = analyze(&build(co, &[vec![0, 1, 2], vec![3, 4, 5]]));
        assert_eq!(a.shells, 2);
        assert_eq!(a.degenerate_faces, 1);
    }

    #[test]
    fn uv_stats() {
        let mut m = build(vec![0., 0., 0., 1., 0., 0., 0., 1., 0.], &[vec![0, 1, 2]]);
        m.uv = Some(vec![0., 0., 1.5, 0., 0., 1.]);
        assert_eq!(
            analyze(&m).uv,
            Some(UvStats {
                outside: 1,
                collapsed_faces: 0
            })
        );
        m.uv = Some(vec![0.2, 0.2, 0.2, 0.2, 0.2, 0.2]);
        assert_eq!(
            analyze(&m).uv,
            Some(UvStats {
                outside: 0,
                collapsed_faces: 1
            })
        );
    }

    #[test]
    fn uv_audit_counts_islands_and_problems() {
        // Two quads sharing edge 1-2; second quad split off in UV space.
        let co = vec![
            0., 0., 0., 1., 0., 0., 1., 1., 0., 0., 1., 0., 2., 0., 0., 2., 1., 0.,
        ];
        let mut m = build(co, &[vec![0, 1, 2, 3], vec![1, 4, 5, 2]]);
        assert_eq!(uv_audit(&m), None);
        m.uv = Some(vec![
            0., 0., 0.5, 0., 0.5, 0.5, 0., 0.5, // face 0
            0.5, 0., 1., 0., 1., 0.5, 0.5, 0.5, // face 1 joined to face 0
        ]);
        let a = uv_audit(&m).unwrap();
        assert_eq!((a.islands, a.islands_outside, a.outside_corners), (1, 0, 0));
        assert!((a.coverage - 0.5).abs() < 1e-6);
        // Move face 1 away and outside 0-1: two islands, one outside.
        m.uv = Some(vec![
            0., 0., 0.5, 0., 0.5, 0.5, 0., 0.5, //
            1.5, 0., 2., 0., 2., 0.5, 1.5, 0.5,
        ]);
        let a = uv_audit(&m).unwrap();
        assert_eq!((a.islands, a.islands_outside, a.outside_corners), (2, 1, 4));
        // Collapse face 1 and mirror face 0.
        m.uv = Some(vec![
            0., 0., 0., 0.5, 0.5, 0.5, 0.5, 0., //
            0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2,
        ]);
        let a = uv_audit(&m).unwrap();
        assert_eq!((a.zero_area_faces, a.flipped_faces), (1, 1));
    }

    #[test]
    fn planar_projection_and_transform() {
        let co = [[0., 0., 0.], [2., 0., 0.], [2., 0., 1.], [0., 0., 1.]];
        let m = build(
            co.iter().flatten().copied().map(|v| v as f32).collect(),
            &[vec![0, 1, 2, 3]],
        );
        let (sum, abs) = normal_sums(&m, &co);
        assert!((sum[1] + 2.0).abs() < 1e-9 && (abs[1] - 2.0).abs() < 1e-9);
        let (u, v) = planar_basis(sum);
        assert!((u[0] - 1.0).abs() < 1e-9 && (v[2] - 1.0).abs() < 1e-9);
        let fit = planar_uvs(&co, &m.loop_verts, u, v, None).unwrap();
        assert_eq!(fit, vec![0., 0., 1., 0., 1., 0.5, 0., 0.5]);
        let metric = planar_uvs(&co, &m.loop_verts, u, v, Some([0.5, 0.5])).unwrap();
        assert_eq!(metric[2..4], [4., 0.]);
        assert_eq!(
            planar_uvs(&co, &m.loop_verts, [0., 1., 0.], [0., 1., 0.], None),
            None
        );
        let mut uv = vec![1.0f32, 0.5];
        transform_uvs(
            &mut uv,
            [2.0, 2.0],
            std::f64::consts::FRAC_PI_2,
            [0.0, 0.0],
            [0.5, 0.5],
        );
        assert!((uv[0] - 0.5).abs() < 1e-6 && (uv[1] - 1.5).abs() < 1e-6);
    }

    #[test]
    fn layers() {
        // 0 -> 1 -> 3, 2 -> 3
        assert_eq!(layer_depths(4, &[(0, 1), (1, 3), (2, 3)]), vec![2, 1, 1, 0]);
        // A cycle must not loop forever.
        assert!(layer_depths(2, &[(0, 1), (1, 0)]).iter().all(|d| *d < 2));
    }

    #[test]
    fn section_of_a_cube_is_a_square() {
        let m = cube();
        let co: Vec<f64> = m.co.iter().map(|c| *c as f64).collect();
        let faces: Vec<Vec<usize>> = (0..m.faces())
            .map(|f| m.face(f).map(|c| m.loop_verts[c] as usize).collect())
            .collect();
        let segs = plane_section(&co, &faces, [0.0, 0.0, 0.25], [0.0, 0.0, 1.0]);
        assert_eq!(segs.len(), 4);
        let perimeter: f64 = segs.iter().map(|(a, b)| len(sub(*b, *a))).sum();
        assert!((perimeter - 4.0).abs() < 1e-9);
        assert!(segs.iter().all(|(a, b)| a[2] == 0.25 && b[2] == 0.25));
        // A plane that misses the cube cuts nothing; a diagonal one cuts six faces.
        assert!(plane_section(&co, &faces, [0.0, 0.0, 2.0], [0.0, 0.0, 1.0]).is_empty());
        let diag = plane_section(&co, &faces, [0.5, 0.5, 0.5], [1.0, 1.0, 1.0]);
        assert_eq!(diag.len(), 6);
    }

    #[test]
    fn section_of_a_concave_face_stays_inside_it() {
        // An arch: two legs joined on top, one concave 8-gon. The plane y = 1
        // cuts both legs and crosses the face four times.
        let co: Vec<f64> = [
            (0., 0.),
            (1., 0.),
            (1., 2.),
            (2., 2.),
            (2., 0.),
            (3., 0.),
            (3., 3.),
            (0., 3.),
        ]
        .iter()
        .flat_map(|(x, y)| [*x, *y, 0.0])
        .collect();
        let face: Vec<usize> = (0..8).collect();
        for f in [face.clone(), face.into_iter().rev().collect()] {
            let mut segs: Vec<[f64; 2]> =
                plane_section(&co, &[f], [0.0, 1.0, 0.0], [0.0, 1.0, 0.0])
                    .iter()
                    .map(|(a, b)| [a[0].min(b[0]), a[0].max(b[0])])
                    .collect();
            segs.sort_by(|a, b| a[0].total_cmp(&b[0]));
            assert_eq!(segs, vec![[0.0, 1.0], [2.0, 3.0]]);
        }
    }

    #[test]
    fn plane_basis_is_orthonormal() {
        for n in [
            [0.0, 0.0, 1.0],
            [0.0, 0.0, -2.0],
            [1.0, 0.0, 0.0],
            [1.0, 2.0, 3.0],
        ] {
            let (u, v) = plane_basis(n);
            assert!((len(u) - 1.0).abs() < 1e-9 && (len(v) - 1.0).abs() < 1e-9);
            assert!(dot(u, v).abs() < 1e-9 && dot(u, n).abs() < 1e-9 && dot(v, n).abs() < 1e-9);
        }
        let (u, v) = plane_basis([0.0, 0.0, 1.0]);
        assert!((u[0] - 1.0).abs() < 1e-9 && (v[1] - 1.0).abs() < 1e-9);
    }
}

#[cfg(test)]
mod split_tests {
    use super::*;

    /// The two-thread path reports exactly what the one-thread path does.
    #[test]
    fn analysis_is_the_same_on_one_thread_and_two() {
        let mut m = MeshData::default();
        for i in 0..3000u32 {
            // Every third vertex repeats a position.
            m.co.extend([(i / 3) as f32, (i % 7) as f32, 0.0]);
        }
        for f in 0..999i32 {
            m.loop_start.push(f * 3);
            m.loop_verts.extend([f * 3, f * 3 + 1, f * 3 + 2]);
            m.loop_edges.extend([f * 3, f * 3 + 1, f * 3 + 2]);
            for (a, b) in [(0, 1), (1, 2), (2, 0)] {
                m.edges.extend([f * 3 + a, f * 3 + b]);
            }
        }
        assert_eq!(analyze_split(&m, usize::MAX), analyze_split(&m, 0));
    }
}
