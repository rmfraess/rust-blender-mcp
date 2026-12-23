//! What a mesh encloses in world space, and whether an edit left its surface
//! as it was.

use crate::{FastMap, MeshData, V3, cross, dot, fast_map, find, len, sub};

/// Why a surface encloses no definite volume.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Gaps {
    /// Edges of one face only.
    pub open_edges: usize,
    /// Edges shared by three or more faces.
    pub crowded_edges: usize,
    /// Edges between faces that wind opposite ways.
    pub flipped_edges: usize,
    /// Closed bodies that face inward beside others that face outward.
    pub inward_pieces: usize,
}

/// What a closed surface encloses.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Solid {
    /// Negative when the normals point inward.
    pub volume: f64,
    /// Separate bodies: shells that are not cavities.
    pub pieces: usize,
    /// Shells that bound a void inside a body.
    pub cavities: usize,
    /// Through-holes (genus) of the bodies together.
    pub holes: usize,
}

/// The faces of a mesh in world space, up to the object's translation.
#[derive(Debug, Clone)]
pub struct Surface {
    pub area: f64,
    pub solid: Result<Solid, Gaps>,
    /// The volume that rounding the positions to 32 bits can add or take.
    pub volume_noise: f64,
    /// What the shells enclose, whichever way each of them faces.
    bulk: f64,
    /// The vertices that belong to a face.
    points: Vec<V3>,
    /// How far from its place each of them may be.
    slack: Vec<f64>,
    /// Corners of the triangles, in `points`.
    tris: Vec<[u32; 3]>,
}

/// Two areas that differ by less than this share of them are the same.
const SAME_AREA: f64 = 1e-6;

/// Reads the faces of `m` under the linear part of its world matrix. `tris`
/// are the face corners of its triangles, as `loop_triangles.loops`. None
/// when a position is not finite or the matrix flattens the mesh.
pub fn surface(m: &MeshData, tris: &[i32], linear: [V3; 3]) -> Option<Surface> {
    let det = dot(linear[0], cross(linear[1], linear[2]));
    if !det.is_finite() || det == 0.0 {
        return None;
    }
    let mut place = vec![u32::MAX; m.verts()];
    let mut points: Vec<V3> = Vec::with_capacity(m.verts());
    // Half the step between 32-bit numbers at each local coordinate.
    let mut steps: Vec<V3> = Vec::with_capacity(m.verts());
    for v in &m.loop_verts {
        let v = *v as usize;
        if place[v] == u32::MAX {
            place[v] = points.len() as u32;
            points.push(linear.map(|row| dot(row, m.point(v))));
            let step: V3 = std::array::from_fn(|k| {
                let c = m.co[v * 3 + k].abs();
                (f64::from(c.next_up()) - f64::from(c)) / 2.0
            });
            steps.push(step);
        }
    }
    let corner = |c: usize| place[m.loop_verts[c] as usize];
    if !points.iter().flatten().all(|c| c.is_finite()) {
        return None;
    }
    let (mut lo, mut hi) = ([f64::MAX; 3], [f64::MIN; 3]);
    for p in &points {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    if points.is_empty() {
        (lo, hi) = ([0.0; 3], [0.0; 3]);
    }
    let least = len(sub(hi, lo)) * f64::from(f32::EPSILON);
    let moved = |step: &V3| len(linear.map(|row| dot(row.map(f64::abs), *step)));
    let slack = steps.iter().map(|s| (moved(s) * 4.0).max(least)).collect();
    let center: V3 = std::array::from_fn(|k| (lo[k] + hi[k]) / 2.0);

    let (nf, nl) = (m.faces(), m.corners());
    let next = |r: &std::ops::Range<usize>, c: usize| if c + 1 == r.end { r.start } else { c + 1 };
    let mut gaps = Gaps::default();
    // Faces joined through shared edges are one shell. Corners joined through
    // them are one vertex of that shell, even where shells touch in a point.
    let mut shell: Vec<u32> = (0..nf as u32).collect();
    let mut umbrella: Vec<u32> = (0..nl as u32).collect();
    let mut corner_face = vec![0u32; nl];
    // Per edge: how many faces use it, and the first one's corner, the corner
    // after it and whether it runs along the edge.
    let mut seen = vec![(0u32, 0u32, 0u32, false); m.edge_count()];
    for f in 0..nf {
        let r = m.face(f);
        if r.is_empty() {
            continue;
        }
        for c in r.clone() {
            let n = next(&r, c);
            corner_face[c] = f as u32;
            let e = m.loop_edges[c] as usize;
            let along = m.edges[e * 2] == m.loop_verts[c];
            let (count, c0, n0, along0) = seen[e];
            seen[e].0 += 1;
            match count {
                0 => seen[e] = (1, c as u32, n as u32, along),
                1 if along == along0 => gaps.flipped_edges += 1,
                1 => {
                    join(&mut shell, f as u32, corner_face[c0 as usize]);
                    join(&mut umbrella, c as u32, n0);
                    join(&mut umbrella, n as u32, c0);
                }
                _ => {}
            }
        }
    }
    // Signed volumes of the cones from the center down to each triangle.
    let (mut area, mut volume_noise) = (0.0, 0.0);
    let mut cones = vec![0.0; nf];
    let mut tri_face = Vec::with_capacity(tris.len() / 3);
    let tris: Vec<[u32; 3]> = tris
        .as_chunks::<3>()
        .0
        .iter()
        .map(|t| {
            let f = corner_face[t[0] as usize];
            let t = t.map(|c| corner(c as usize));
            let [a, b, c] = t.map(|i| sub(points[i as usize], center));
            let normal = cross(sub(b, a), sub(c, a)).map(|x| x / 2.0);
            area += len(normal);
            cones[f as usize] += dot(a, normal) / 3.0;
            // A local step moves the triangle along its normal by its share
            // in that direction, however the object is turned.
            for k in 0..3 {
                let step = t.iter().map(|i| steps[*i as usize][k]);
                let along = dot(normal, linear.map(|row| row[k]));
                volume_noise += along.abs() * step.fold(0.0, f64::max);
            }
            tri_face.push(f);
            t
        })
        .collect();
    for (count, ..) in &seen {
        gaps.open_edges += usize::from(*count == 1);
        gaps.crowded_edges += usize::from(*count > 2);
    }
    let mut bulk = cones.iter().sum::<f64>().abs();
    let solid = if gaps == Gaps::default() {
        let edges = seen.iter().filter(|e| e.0 > 0).map(|e| e.1);
        let shells = shells(&mut shell, &mut umbrella, &corner_face, edges, &cones);
        bulk = shells.iter().map(|s| s.volume.abs()).sum();
        classify(shells, &shell, &points, &tris, &tri_face, det)
    } else {
        Err(gaps)
    };
    Some(Surface {
        area,
        solid,
        volume_noise,
        bulk,
        points,
        slack,
        tris,
    })
}

fn join(parent: &mut [u32], a: u32, b: u32) {
    let (a, b) = (find(parent, a), find(parent, b));
    if a != b {
        parent[a as usize] = b;
    }
}

struct Shell {
    volume: f64,
    /// Vertices - edges + faces.
    euler: i64,
}

/// Adds up each shell. Leaves in `shell` the number of every face's shell.
fn shells(
    shell: &mut [u32],
    umbrella: &mut [u32],
    corner_face: &[u32],
    edges: impl Iterator<Item = u32>,
    cones: &[f64],
) -> Vec<Shell> {
    let mut out = Vec::new();
    let mut number = vec![0u32; shell.len()];
    for f in 0..shell.len() as u32 {
        if find(shell, f) == f {
            number[f as usize] = out.len() as u32;
            out.push(Shell {
                volume: 0.0,
                euler: 0,
            });
        }
    }
    let of: Vec<u32> = (0..shell.len() as u32)
        .map(|f| number[find(shell, f) as usize])
        .collect();
    shell.copy_from_slice(&of);
    for (f, cone) in cones.iter().enumerate() {
        out[of[f] as usize].volume += cone;
        out[of[f] as usize].euler += 1;
    }
    let owner = |corner: u32| of[corner_face[corner as usize] as usize] as usize;
    for corner in edges {
        out[owner(corner)].euler -= 1;
    }
    for corner in 0..umbrella.len() as u32 {
        if find(umbrella, corner) == corner {
            out[owner(corner)].euler += 1;
        }
    }
    out
}

/// Tells bodies from cavities: a cavity is a shell facing the other way that
/// lies inside a body. With one that lies outside every body there is no
/// telling what is solid.
fn classify(
    mut shells: Vec<Shell>,
    shell_of: &[u32],
    points: &[V3],
    tris: &[[u32; 3]],
    tri_face: &[u32],
    det: f64,
) -> Result<Solid, Gaps> {
    // A mirroring transform turns the shells over, not the normals.
    let total: f64 = shells.iter().map(|s| s.volume).sum::<f64>() * det.signum();
    let facing = if total < 0.0 { -1.0 } else { 1.0 } * det.signum();
    shells.iter_mut().for_each(|s| s.volume *= facing);
    // A corner of each shell that may be a cavity, seen along a slanted
    // direction so that no ray runs along the faces of a box.
    let slant = |p: V3| [p[0] + 0.327_651 * p[2], p[1] + 0.141_592 * p[2], p[2]];
    let mut asked: Vec<(V3, u32, i32)> = Vec::new();
    let mut first = vec![None; shells.len()];
    if shells.len() > 1 {
        for (t, f) in tris.iter().zip(tri_face) {
            first[shell_of[*f as usize] as usize].get_or_insert(points[t[0] as usize]);
        }
        for (i, s) in shells.iter().enumerate() {
            if let (true, Some(p)) = (s.volume < 0.0, first[i]) {
                asked.push((slant(p), i as u32, 0));
            }
        }
        asked.sort_by(|a, b| a.0[0].total_cmp(&b.0[0]));
    }
    // How many times the other shells wrap around each of them.
    for (t, f) in tris.iter().zip(tri_face) {
        if asked.is_empty() {
            break;
        }
        let [a, b, c] = t.map(|i| slant(points[i as usize]));
        let from = asked.partition_point(|q| q.0[0] < a[0].min(b[0]).min(c[0]));
        let right = a[0].max(b[0]).max(c[0]);
        for (p, own, wraps) in asked[from..].iter_mut().take_while(|q| q.0[0] <= right) {
            if shell_of[*f as usize] != *own {
                *wraps += above(*p, [a, b, c]) * facing as i32;
            }
        }
    }
    let mut out = Solid {
        volume: total,
        ..Default::default()
    };
    out.cavities = asked.iter().filter(|(.., wraps)| *wraps > 0).count();
    if out.cavities < asked.len() {
        return Err(Gaps {
            inward_pieces: asked.len() - out.cavities,
            ..Default::default()
        });
    }
    for s in shells.iter().filter(|s| s.volume >= 0.0) {
        out.pieces += 1;
        out.holes += ((2 - s.euler) / 2).max(0) as usize;
    }
    Ok(out)
}

/// 1 when a face looking up lies over p, -1 for one looking down, else 0.
/// Of the faces around an edge or a corner over p only one side counts.
fn above(p: V3, t: [V3; 3]) -> i32 {
    let turn = |o: V3, q: V3| (o[0] - p[0]) * (q[1] - p[1]) - (o[1] - p[1]) * (q[0] - p[0]);
    let (mut around, mut whole, mut height) = (0, 0.0, 0.0);
    for k in 0..3 {
        let (o, q) = (t[k], t[(k + 1) % 3]);
        let w = turn(o, q);
        whole += w;
        height += w * t[(k + 2) % 3][2];
        around += i32::from(o[1] <= p[1] && p[1] < q[1] && w > 0.0);
        around -= i32::from(q[1] <= p[1] && p[1] < o[1] && w < 0.0);
    }
    if height / whole > p[2] { around } else { 0 }
}

/// Points hashed into cells, to find one at (nearly) the same place.
struct Places<'a> {
    points: &'a [V3],
    cell: f64,
    head: FastMap<(i64, i64, i64), u32>,
    next: Vec<u32>,
}

impl<'a> Places<'a> {
    fn new(points: &'a [V3], widest: f64) -> Self {
        let mut out = Self {
            points,
            cell: (widest * 8.0).max(f64::MIN_POSITIVE),
            head: fast_map(points.len()),
            next: vec![u32::MAX; points.len()],
        };
        for (i, p) in points.iter().enumerate() {
            let key = out.key(*p);
            if let Some(old) = out.head.insert(key, i as u32) {
                out.next[i] = old;
            }
        }
        out
    }

    fn key(&self, p: V3) -> (i64, i64, i64) {
        let [x, y, z] = p.map(|c| (c / self.cell).floor() as i64);
        (x, y, z)
    }

    fn has(&self, p: V3, tolerance: f64) -> bool {
        let (lo, hi) = (
            self.key(p.map(|c| c - tolerance)),
            self.key(p.map(|c| c + tolerance)),
        );
        (lo.0..=hi.0).any(|x| {
            (lo.1..=hi.1).any(|y| {
                (lo.2..=hi.2).any(|z| {
                    let mut at = self.head.get(&(x, y, z)).copied().unwrap_or(u32::MAX);
                    while at != u32::MAX {
                        if len(sub(self.points[at as usize], p)) <= tolerance {
                            return true;
                        }
                        at = self.next[at as usize];
                    }
                    false
                })
            })
        })
    }
}

impl Surface {
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Whether `after` is the same surface: it encloses the same and has the
    /// same vertices and area. New vertices that only divide its flat faces
    /// do not change it.
    pub fn same_as(&self, after: &Surface) -> bool {
        if (self.area - after.area).abs() > SAME_AREA * self.area.max(after.area)
            || !self.encloses_the_same(after)
        {
            return false;
        }
        if self.points == after.points {
            return true;
        }
        let widest = |s: &Surface| s.slack.iter().copied().fold(0.0, f64::max);
        let now = Places::new(&after.points, widest(self));
        let kept = |(p, slack): (&V3, &f64)| now.has(*p, *slack);
        if !self.points.iter().zip(&self.slack).all(kept) {
            return false;
        }
        let old = Places::new(&self.points, widest(after));
        let added = after
            .points
            .iter()
            .copied()
            .zip(after.slack.iter().copied());
        self.carries(added.filter(|(p, slack)| !old.has(*p, *slack)).collect())
    }

    fn encloses_the_same(&self, after: &Surface) -> bool {
        let open = |s: &Surface| s.solid.is_err_and(|g| g.open_edges > 0);
        (self.bulk - after.bulk).abs() <= after.volume_noise
            && match (&self.solid, &after.solid) {
                (Ok(b), Ok(a)) => {
                    (b.pieces, b.cavities, b.holes) == (a.pieces, a.cavities, a.holes)
                }
                _ => open(self) == open(after),
            }
    }

    /// Whether every point, with its slack, lies on one of the triangles.
    fn carries(&self, mut points: Vec<(V3, f64)>) -> bool {
        points.sort_by(|a, b| a.0[0].total_cmp(&b.0[0]));
        let widest = points.iter().map(|p| p.1).fold(0.0, f64::max);
        let mut found = vec![false; points.len()];
        for t in &self.tris {
            let t = t.map(|i| self.points[i as usize]);
            let lo: V3 = std::array::from_fn(|k| t[0][k].min(t[1][k]).min(t[2][k]) - widest);
            let hi: V3 = std::array::from_fn(|k| t[0][k].max(t[1][k]).max(t[2][k]) + widest);
            let normal = cross(sub(t[1], t[0]), sub(t[2], t[0]));
            let size = len(normal);
            if size == 0.0 {
                continue;
            }
            let from = points.partition_point(|(p, _)| p[0] < lo[0]);
            for ((p, slack), found) in points[from..].iter().zip(&mut found[from..]) {
                if p[0] > hi[0] {
                    break;
                }
                let boxed = (1..3).all(|k| lo[k] <= p[k] && p[k] <= hi[k]);
                *found = *found
                    || boxed
                        && dot(sub(*p, t[0]), normal).abs() <= slack * size
                        && (0..3).all(|k| {
                            let side = sub(t[(k + 1) % 3], t[k]);
                            dot(cross(side, sub(*p, t[k])), normal) >= -slack * len(side) * size
                        });
            }
        }
        found.into_iter().all(|f| f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::build;

    /// With every face divided as a fan from its first corner.
    fn surface(m: &MeshData, linear: [V3; 3]) -> Option<Surface> {
        let fan = |r: std::ops::Range<usize>| {
            (r.start + 1..r.end.max(1) - 1).flat_map(move |c| [r.start, c, c + 1])
        };
        let tris: Vec<i32> = (0..m.faces())
            .flat_map(|f| fan(m.face(f)))
            .map(|c| c as i32)
            .collect();
        super::surface(m, &tris, linear)
    }

    const UNIT: [V3; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

    /// A box as eight points and six outward quads, `flip` turns it over.
    fn add(co: &mut Vec<f32>, faces: &mut Vec<Vec<i32>>, lo: [f32; 3], hi: [f32; 3], flip: bool) {
        let base = (co.len() / 3) as i32;
        for z in [lo[2], hi[2]] {
            for (x, y) in [
                (lo[0], lo[1]),
                (hi[0], lo[1]),
                (hi[0], hi[1]),
                (lo[0], hi[1]),
            ] {
                co.extend([x, y, z]);
            }
        }
        for f in [
            [0, 3, 2, 1],
            [4, 5, 6, 7],
            [0, 1, 5, 4],
            [1, 2, 6, 5],
            [2, 3, 7, 6],
            [3, 0, 4, 7],
        ] {
            let mut f: Vec<i32> = f.iter().map(|v| v + base).collect();
            if flip {
                f.reverse();
            }
            faces.push(f);
        }
    }

    type Block = ([f32; 3], [f32; 3], bool);

    fn boxes(list: &[Block]) -> MeshData {
        let (mut co, mut faces) = (Vec::new(), Vec::new());
        for (lo, hi, flip) in list {
            add(&mut co, &mut faces, *lo, *hi, *flip);
        }
        build(co, &faces)
    }

    fn facts(m: &MeshData, linear: [V3; 3]) -> (f64, usize, usize, usize) {
        let s = surface(m, linear).unwrap().solid.unwrap();
        (
            (s.volume * 1e6).round() / 1e6,
            s.pieces,
            s.cavities,
            s.holes,
        )
    }

    const BIG: Block = ([0.0; 3], [4.0; 3], false);

    #[test]
    fn scale_and_mirror_give_world_volume() {
        let m = boxes(&[BIG]);
        assert_eq!(facts(&m, UNIT), (64.0, 1, 0, 0));
        for x in [2.0, -2.0] {
            let scaled = [[x, 0.0, 0.0], [0.0, 0.5, 0.0], [0.0, 0.0, 3.0]];
            assert_eq!(facts(&m, scaled), (192.0, 1, 0, 0), "{x}");
            assert_eq!(
                surface(&m, scaled).unwrap().area,
                2.0 * (16.0 + 96.0 + 24.0)
            );
        }
        let flat = [[0.0; 3], UNIT[1], UNIT[2]];
        assert!(surface(&m, flat).is_none());
    }

    #[test]
    fn a_void_is_a_cavity_and_a_core_in_it_a_piece() {
        let void = ([1.0; 3], [3.0; 3], true);
        assert_eq!(facts(&boxes(&[BIG, void]), UNIT), (56.0, 1, 1, 0));
        let core = ([1.5; 3], [2.5; 3], false);
        assert_eq!(facts(&boxes(&[core, void, BIG]), UNIT), (57.0, 2, 1, 0));
        // The same under a mirror, and with every normal turned over.
        let mirror = [[-1.0, 0.0, 0.0], UNIT[1], UNIT[2]];
        assert_eq!(facts(&boxes(&[BIG, void]), mirror), (56.0, 1, 1, 0));
        let turned = [BIG, void].map(|(lo, hi, flip)| (lo, hi, !flip));
        assert_eq!(facts(&boxes(&turned), UNIT), (-56.0, 1, 1, 0));
        // An inside-out box beside the other one is no cavity, whichever of
        // the two is the larger.
        let beside = ([5.0; 3], [6.0; 3], true);
        let larger = ([5.0; 3], [15.0; 3], true);
        for other in [beside, larger] {
            let mixed = surface(&boxes(&[BIG, other]), UNIT).unwrap();
            assert_eq!(mixed.solid.unwrap_err().inward_pieces, 1);
        }
    }

    /// A square frame: a box with a square hole along z.
    fn frame() -> (Vec<f32>, Vec<Vec<i32>>) {
        let (mut co, mut faces) = (Vec::new(), Vec::new());
        for z in [0.0, 1.0] {
            for (lo, hi) in [(0.0, 3.0), (1.0, 2.0)] {
                for (x, y) in [(lo, lo), (hi, lo), (hi, hi), (lo, hi)] {
                    co.extend([x, y, z]);
                }
            }
        }
        for i in 0..4 {
            let j = (i + 1) % 4;
            faces.push(vec![i, j, j + 8, i + 8]);
            faces.push(vec![j + 4, i + 4, i + 12, j + 12]);
            faces.push(vec![i + 8, j + 8, j + 12, i + 12]);
            faces.push(vec![j, i, i + 4, j + 4]);
        }
        (co, faces)
    }

    #[test]
    fn a_frame_has_one_hole() {
        let (co, faces) = frame();
        assert_eq!(facts(&build(co, &faces), UNIT), (8.0, 1, 0, 1));
    }

    #[test]
    fn bodies_that_share_one_vertex_are_two() {
        let mut m = boxes(&[BIG, ([4.0; 3], [5.0; 3], false)]);
        // Corner 6 of the first is where corner 0 of the second lies.
        for v in m.loop_verts.iter_mut().chain(&mut m.edges) {
            if *v == 8 {
                *v = 6;
            }
        }
        assert_eq!(facts(&m, UNIT), (65.0, 2, 0, 0));
    }

    #[test]
    fn open_crowded_and_flipped_surfaces_are_named() {
        let (mut co, mut faces) = (Vec::new(), Vec::new());
        add(&mut co, &mut faces, [0.0; 3], [1.0; 3], false);
        let gaps = |faces: &[Vec<i32>]| {
            surface(&build(co.clone(), faces), UNIT)
                .unwrap()
                .solid
                .unwrap_err()
        };
        assert_eq!(gaps(&faces[1..]).open_edges, 4);
        let mut turned = faces.clone();
        turned[0].reverse();
        assert_eq!(gaps(&turned).flipped_edges, 4);
        faces.push(vec![0, 1, 6]);
        assert_eq!(gaps(&faces).crowded_edges, 1);
    }

    #[test]
    fn sameness_is_about_the_surface_not_the_counts() {
        let read = |m: &MeshData| surface(m, UNIT).unwrap();
        let whole = read(&boxes(&[BIG]));
        let half = read(&boxes(&[([0.0; 3], [2.0, 4.0, 4.0], false)]));
        assert!(whole.same_as(&whole.clone()));
        assert!(!whole.same_as(&half));
        // Rounding does not count, a new void does.
        let near = read(&boxes(&[([0.0; 3], [4.0, 4.0, 4.000_000_5], false)]));
        assert!(whole.same_as(&near));
        let void = ([1.0; 3], [1.01; 3], true);
        assert!(!whole.same_as(&read(&boxes(&[BIG, void]))));
        // A face divided in its plane is the same surface; with the new
        // vertex pushed in by a thousandth it is not.
        let (mut co, mut faces) = (Vec::new(), Vec::new());
        add(&mut co, &mut faces, BIG.0, BIG.1, false);
        let top = faces.remove(1);
        for i in 0..4 {
            faces.push(vec![top[i], top[(i + 1) % 4], 8]);
        }
        for (z, same) in [(4.0, true), (3.999, false)] {
            let mut co = co.clone();
            co.extend([1.0, 2.0, z]);
            assert_eq!(whole.same_as(&read(&build(co, &faces))), same, "{z}");
        }
    }

    #[test]
    fn a_hole_that_keeps_the_area_is_a_change() {
        // A 1 x 1 hole through a plate half as thick as it is wide adds as
        // much wall as it takes from the faces, and every new vertex lies on
        // the old surface.
        let (mut co, faces) = frame();
        co.as_chunks_mut::<3>()
            .0
            .iter_mut()
            .for_each(|p| p[2] /= 2.0);
        let holed = surface(&build(co, &faces), UNIT).unwrap();
        let plate = surface(&boxes(&[([0.0; 3], [3.0, 3.0, 0.5], false)]), UNIT).unwrap();
        assert!((holed.area - plate.area).abs() < 1e-12);
        assert!(!plate.same_as(&holed));
    }

    #[test]
    fn an_empty_mesh_encloses_nothing() {
        let s = surface(&MeshData::default(), UNIT).unwrap();
        assert!(s.is_empty());
        assert_eq!(s.solid, Ok(Solid::default()));
    }
}
