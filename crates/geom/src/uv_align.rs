//! UV islands measured against the surface they cover: texel density and
//! the direction a 3D vector takes in UV space, and the rotation that lines
//! it up with +U.

use super::{MeshData, V3, cross, dot, find, join_faces, len, sub};

/// Island number (0, 1, ...) of every face: faces joined through edges
/// whose UVs match on both sides. None without a UV layer.
pub fn uv_islands(m: &MeshData) -> Option<Vec<u32>> {
    let uvs = m.uv.as_ref()?;
    let nf = m.faces();
    let mut parent = join_faces(m, uvs);
    // Islands are numbered in the order their first face appears.
    let mut ids = vec![u32::MAX; nf];
    let mut count = 0u32;
    Some(
        (0..nf)
            .map(|f| {
                let root = find(&mut parent, f as u32) as usize;
                if ids[root] == u32::MAX {
                    ids[root] = count;
                    count += 1;
                }
                ids[root]
            })
            .collect(),
    )
}

/// Corner triangles of a face as a fan from its first corner.
fn fan(m: &MeshData, f: usize) -> impl Iterator<Item = (usize, usize, usize)> {
    let r = m.face(f);
    let first = r.start;
    (r.start + 1..r.end.saturating_sub(1)).map(move |c| (first, c, c + 1))
}

/// Metres covered by one UV unit on each face that has area both in 3D and
/// in UV space (sqrt of 3D area over UV area); `co` are world positions.
/// Faces without a measurable area are skipped.
///
/// `tris` holds the corners of the triangles Blender tessellates the faces
/// into, three per triangle (`loop_triangles.loops`). The 3D area of a face
/// is the area of its triangles: a fan from its first corner covers ground
/// outside a concave face, and may cut a warped quad along its other
/// diagonal.
pub fn texel_density(m: &MeshData, co: &[V3], tris: &[i32]) -> Vec<f64> {
    let Some(uvs) = m.uv.as_ref() else {
        return Vec::new();
    };
    let p = |i: usize| co[m.loop_verts[i] as usize];
    let mut areas = vec![0.0; m.faces()];
    for t in tris.as_chunks::<3>().0 {
        let [a, b, c] = t.map(|i| i as usize);
        // The face of a triangle is the one its corners belong to.
        let face = m.loop_start.partition_point(|s| *s as usize <= a);
        if let Some(area) = face.checked_sub(1).and_then(|f| areas.get_mut(f)) {
            *area += len(cross(sub(p(b), p(a)), sub(p(c), p(a)))) / 2.0;
        }
    }
    let mut out = Vec::new();
    for (f, area) in areas.into_iter().enumerate() {
        let mut uv_area = 0.0;
        for (a, b, c) in fan(m, f) {
            let q = |i: usize| (uvs[i * 2] as f64, uvs[i * 2 + 1] as f64);
            let (qa, qb, qc) = (q(a), q(b), q(c));
            uv_area += ((qb.0 - qa.0) * (qc.1 - qa.1) - (qc.0 - qa.0) * (qb.1 - qa.1)) / 2.0;
        }
        let uv_area = uv_area.abs();
        if area > 1e-12 && uv_area > 1e-12 {
            out.push((area / uv_area).sqrt());
        }
    }
    out
}

/// Smallest, median and largest of a list (None when empty).
pub fn spread(values: &[f64]) -> Option<(f64, f64, f64)> {
    if values.is_empty() {
        return None;
    }
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    let median = if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    };
    Some((v[0], median, v[n - 1]))
}

/// The direction (unit 2D vector) that `d` takes in UV space on one
/// triangle, and how much of the triangle's area sees it: zero when `d`
/// is perpendicular to the triangle or the triangle has no area.
fn mapped(p: [V3; 3], q: [[f64; 2]; 3], d: V3) -> Option<([f64; 2], f64)> {
    let (e1, e2) = (sub(p[1], p[0]), sub(p[2], p[0]));
    let (g11, g12, g22) = (dot(e1, e1), dot(e1, e2), dot(e2, e2));
    let det = g11 * g22 - g12 * g12;
    let area = len(cross(e1, e2)) / 2.0;
    if det <= 1e-24 || area <= 1e-12 {
        return None;
    }
    // d projected onto the triangle's plane, in the e1, e2 basis.
    let (r1, r2) = (dot(d, e1), dot(d, e2));
    let a = (r1 * g22 - r2 * g12) / det;
    let b = (r2 * g11 - r1 * g12) / det;
    let in_plane = len([
        a * e1[0] + b * e2[0],
        a * e1[1] + b * e2[1],
        a * e1[2] + b * e2[2],
    ]) / len(d).max(1e-300);
    // Mostly perpendicular: the face says nothing reliable about d.
    if in_plane < 0.2 {
        return None;
    }
    let f1 = [q[1][0] - q[0][0], q[1][1] - q[0][1]];
    let f2 = [q[2][0] - q[0][0], q[2][1] - q[0][1]];
    let w = [a * f1[0] + b * f2[0], a * f1[1] + b * f2[1]];
    let l = (w[0] * w[0] + w[1] * w[1]).sqrt();
    if l <= 1e-12 {
        return None;
    }
    Some(([w[0] / l, w[1] / l], area * in_plane))
}

/// How `d` lies in the UV space of one island.
#[derive(Debug, Clone, PartialEq)]
pub struct IslandDirection {
    pub island: u32,
    /// Faces of the island.
    pub faces: usize,
    /// Faces that saw the direction (not perpendicular to it).
    pub measured_faces: usize,
    /// Angle from +U to where `d` points, counter-clockwise, in radians in
    /// (-pi, pi]: the area-weighted mean over the island.
    pub angle: f64,
    /// Area-weighted mean of |face angle - island angle| in radians: what a
    /// single rotation of the island cannot remove.
    pub spread: f64,
    /// Largest |face angle - island angle| in radians.
    pub max_spread: f64,
}

fn wrap(a: f64) -> f64 {
    let mut a = a % std::f64::consts::TAU;
    if a <= -std::f64::consts::PI {
        a += std::f64::consts::TAU;
    } else if a > std::f64::consts::PI {
        a -= std::f64::consts::TAU;
    }
    a
}

/// For every island, where the world direction `d` points in UV space.
/// `co` are world positions, `islands` the island of each face (see
/// [`uv_islands`]). Islands that `d` is perpendicular to are None.
pub fn island_directions(
    m: &MeshData,
    co: &[V3],
    islands: &[u32],
    d: V3,
) -> Vec<Option<IslandDirection>> {
    let n = islands.iter().max().map(|x| *x as usize + 1).unwrap_or(0);
    let Some(uvs) = m.uv.as_ref() else {
        return vec![None; n];
    };
    // Per face: weighted unit direction.
    let mut per_face: Vec<Option<([f64; 2], f64)>> = Vec::with_capacity(m.faces());
    for f in 0..m.faces() {
        let (mut sum, mut weight) = ([0.0, 0.0], 0.0);
        for (a, b, c) in fan(m, f) {
            let p = |i: usize| co[m.loop_verts[i] as usize];
            let q = |i: usize| [uvs[i * 2] as f64, uvs[i * 2 + 1] as f64];
            if let Some((dir, w)) = mapped([p(a), p(b), p(c)], [q(a), q(b), q(c)], d) {
                sum[0] += dir[0] * w;
                sum[1] += dir[1] * w;
                weight += w;
            }
        }
        let l = (sum[0] * sum[0] + sum[1] * sum[1]).sqrt();
        per_face.push((weight > 0.0 && l > 1e-12).then(|| ([sum[0] / l, sum[1] / l], weight)));
    }
    let mut sums = vec![([0.0f64, 0.0f64], 0.0f64, 0usize, 0usize); n];
    for (f, isl) in islands.iter().enumerate() {
        let s = &mut sums[*isl as usize];
        s.3 += 1;
        if let Some((dir, w)) = per_face[f] {
            s.0[0] += dir[0] * w;
            s.0[1] += dir[1] * w;
            s.1 += w;
            s.2 += 1;
        }
    }
    let angles: Vec<Option<f64>> = sums
        .iter()
        .map(|(v, w, _, _)| {
            (*w > 0.0 && (v[0] * v[0] + v[1] * v[1]) > 1e-24).then(|| v[1].atan2(v[0]))
        })
        .collect();
    let mut dev = vec![(0.0f64, 0.0f64); n];
    for (f, isl) in islands.iter().enumerate() {
        let i = *isl as usize;
        if let (Some(a), Some((dir, w))) = (angles[i], per_face[f]) {
            let e = wrap(dir[1].atan2(dir[0]) - a).abs();
            dev[i].0 += e * w;
            dev[i].1 = dev[i].1.max(e);
        }
    }
    (0..n)
        .map(|i| {
            angles[i].map(|angle| IslandDirection {
                island: i as u32,
                faces: sums[i].3,
                measured_faces: sums[i].2,
                angle,
                spread: dev[i].0 / sums[i].1,
                max_spread: dev[i].1,
            })
        })
        .collect()
}

/// Rotates the UVs of each island by `rotations[island]` radians
/// (counter-clockwise) about the centre of its UV bounds; None leaves the
/// island as it is.
pub fn rotate_islands(m: &MeshData, uv: &mut [f32], islands: &[u32], rotations: &[Option<f64>]) {
    let n = rotations.len();
    let mut lo = vec![[f64::MAX; 2]; n];
    let mut hi = vec![[f64::MIN; 2]; n];
    for (f, isl) in islands.iter().enumerate() {
        let i = *isl as usize;
        if rotations.get(i).copied().flatten().is_none() {
            continue;
        }
        for c in m.face(f) {
            for k in 0..2 {
                let x = uv[c * 2 + k] as f64;
                lo[i][k] = lo[i][k].min(x);
                hi[i][k] = hi[i][k].max(x);
            }
        }
    }
    for (f, isl) in islands.iter().enumerate() {
        let i = *isl as usize;
        let Some(r) = rotations.get(i).copied().flatten() else {
            continue;
        };
        let (s, co) = r.sin_cos();
        let piv = [(lo[i][0] + hi[i][0]) / 2.0, (lo[i][1] + hi[i][1]) / 2.0];
        for c in m.face(f) {
            let x = uv[c * 2] as f64 - piv[0];
            let y = uv[c * 2 + 1] as f64 - piv[1];
            uv[c * 2] = (x * co - y * s + piv[0]) as f32;
            uv[c * 2 + 1] = (x * s + y * co + piv[1]) as f32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unit square in the XY plane with the given UVs per corner.
    fn quad(uv: [[f32; 2]; 4]) -> MeshData {
        MeshData {
            co: vec![0., 0., 0., 1., 0., 0., 1., 1., 0., 0., 1., 0.],
            edges: vec![0, 1, 1, 2, 2, 3, 3, 0],
            loop_verts: vec![0, 1, 2, 3],
            loop_edges: vec![0, 1, 2, 3],
            loop_start: vec![0],
            uv: Some(uv.iter().flatten().copied().collect()),
        }
    }

    fn world(m: &MeshData, scale: f64) -> Vec<V3> {
        (0..m.verts())
            .map(|i| m.point(i).map(|c| c * scale))
            .collect()
    }

    #[test]
    fn texel_density_on_a_unit_quad() {
        let tris = [0, 1, 2, 0, 2, 3];
        let m = quad([[0., 0.], [1., 0.], [1., 1.], [0., 1.]]);
        assert_eq!(texel_density(&m, &world(&m, 1.0), &tris), vec![1.0]);
        // A 2 m quad on the same UVs: 2 m per UV unit.
        let d = texel_density(&m, &world(&m, 2.0), &tris);
        assert!((d[0] - 2.0).abs() < 1e-9, "{d:?}");
        // The same quad on a quarter of the UV square: 2 m per UV unit.
        let half = quad([[0., 0.], [0.5, 0.], [0.5, 0.5], [0., 0.5]]);
        let d = texel_density(&half, &world(&half, 1.0), &tris);
        assert!((d[0] - 2.0).abs() < 1e-6, "{d:?}");
        assert_eq!(spread(&[3.0, 1.0, 2.0, 10.0]), Some((1.0, 2.5, 10.0)));
        assert_eq!(spread(&[]), None);
    }

    #[test]
    fn texel_density_of_a_concave_face() {
        // An L-shaped floor of 3 m2, its UVs a plain top-down projection at
        // 1 m per UV unit. Starting at a corner the face is not star-shaped
        // from, part of a fan lies outside the face; its triangles do not.
        let l = [[0., 0.], [2., 0.], [2., 1.], [1., 1.], [1., 2.], [0., 2.]];
        // The triangles by corner of `l`: two per unit square of the L.
        let cut = [[0, 1, 3], [1, 2, 3], [0, 3, 5], [3, 4, 5]];
        let n = l.len();
        for first in 0..n {
            let ring: Vec<[f32; 2]> = (0..n).map(|i| l[(first + i) % n]).collect();
            let tris: Vec<i32> = cut
                .iter()
                .flatten()
                .map(|c| ((c + n - first) % n) as i32)
                .collect();
            let m = MeshData {
                co: ring.iter().flat_map(|p| [p[0], p[1], 0.]).collect(),
                loop_verts: (0..n as i32).collect(),
                loop_start: vec![0],
                uv: Some(ring.iter().flatten().copied().collect()),
                ..Default::default()
            };
            let d = texel_density(&m, &world(&m, 1.0), &tris);
            assert!((d[0] - 1.0).abs() < 1e-9, "from corner {first}: {d:?}");
        }
    }

    #[test]
    fn texel_density_of_a_warped_quad() {
        // Blender 5.3.1 cuts this quad along its second diagonal, into two
        // triangles of sqrt(11) / 2 each. A fan from the first corner cuts
        // it along the other one, where the triangles face apart.
        let mut m = quad([[0., 0.], [1., 0.], [1., 1.], [0., 1.]]);
        m.co = vec![0., 0., 0., 1., 0., 3., 1., 1., 0., 0., 1., 1.];
        let d = texel_density(&m, &world(&m, 1.0), &[0, 1, 3, 1, 2, 3]);
        assert!((d[0] * d[0] - 11f64.sqrt()).abs() < 1e-9, "{d:?}");
        // Each face gets the triangles of its own corners.
        m.loop_verts.extend([0, 1, 2, 3]);
        m.loop_start.push(4);
        let uv = m.uv.as_mut().unwrap();
        uv.extend_from_within(..);
        let tris = [4, 5, 7, 0, 1, 3, 5, 6, 7, 1, 2, 3];
        let d = texel_density(&m, &world(&m, 1.0), &tris);
        assert_eq!(d.len(), 2);
        assert!((d[0] - d[1]).abs() < 1e-12, "{d:?}");
        assert!((d[0] * d[0] - 11f64.sqrt()).abs() < 1e-9, "{d:?}");
    }

    #[test]
    fn align_rotates_the_direction_onto_plus_u() {
        // UVs rotated 30 degrees: world +X shows up at 30 degrees in UV.
        let r = 30f64.to_radians();
        let rot = |x: f64, y: f64| -> [f32; 2] {
            [
                (x * r.cos() - y * r.sin()) as f32,
                (x * r.sin() + y * r.cos()) as f32,
            ]
        };
        let mut m = quad([rot(0., 0.), rot(1., 0.), rot(1., 1.), rot(0., 1.)]);
        let co = world(&m, 1.0);
        let islands = uv_islands(&m).unwrap();
        assert_eq!(islands, vec![0]);
        let dirs = island_directions(&m, &co, &islands, [1.0, 0.0, 0.0]);
        let d = dirs[0].clone().unwrap();
        assert!((d.angle - r).abs() < 1e-6, "{d:?}");
        assert!(d.spread < 1e-6 && d.max_spread < 1e-6);
        let mut uv = m.uv.clone().unwrap();
        rotate_islands(&m, &mut uv, &islands, &[Some(-d.angle)]);
        m.uv = Some(uv);
        let after = island_directions(&m, &co, &islands, [1.0, 0.0, 0.0]);
        assert!(after[0].as_ref().unwrap().angle.abs() < 1e-6);
        // +Y now maps to +V.
        let y = island_directions(&m, &co, &islands, [0.0, 1.0, 0.0]);
        let a = y[0].as_ref().unwrap().angle;
        assert!((a - std::f64::consts::FRAC_PI_2).abs() < 1e-5, "{a}");
        // A direction perpendicular to the face says nothing.
        assert!(island_directions(&m, &co, &islands, [0.0, 0.0, 1.0])[0].is_none());
    }

    #[test]
    fn islands_split_where_uvs_do_not_match() {
        // Two quads sharing an edge (vertices 1 and 2), UVs apart.
        let m = MeshData {
            co: vec![
                0., 0., 0., 1., 0., 0., 1., 1., 0., 0., 1., 0., 2., 0., 0., 2., 1., 0.,
            ],
            edges: vec![],
            loop_verts: vec![0, 1, 2, 3, 1, 4, 5, 2],
            loop_edges: vec![],
            loop_start: vec![0, 4],
            uv: Some(vec![
                0., 0., 1., 0., 1., 1., 0., 1., 1., 0., 2., 0., 2., 1., 1., 1.,
            ]),
        };
        assert_eq!(uv_islands(&m).unwrap(), vec![0, 0]);
        let mut apart = m.clone();
        apart.uv.as_mut().unwrap()[8] = 5.0;
        apart.uv.as_mut().unwrap()[14] = 5.0;
        assert_eq!(uv_islands(&apart).unwrap(), vec![0, 1]);
    }

    #[test]
    fn rotate_islands_ignores_islands_past_rotations_slice() {
        let m = MeshData {
            co: vec![
                0., 0., 0., 1., 0., 0., 1., 1., 0., 0., 1., 0., 2., 0., 0., 2., 1., 0.,
            ],
            edges: vec![],
            loop_verts: vec![0, 1, 2, 3, 1, 4, 5, 2],
            loop_edges: vec![],
            loop_start: vec![0, 4],
            uv: Some(vec![
                0., 0., 1., 0., 1., 1., 0., 1., 5., 0., 6., 0., 6., 1., 5., 1.,
            ]),
        };
        let islands = uv_islands(&m).unwrap();
        assert_eq!(islands, vec![0, 1]);
        let mut uv = m.uv.clone().unwrap();
        rotate_islands(&m, &mut uv, &islands, &[Some(std::f64::consts::FRAC_PI_2)]);
        assert_eq!(&uv[8..], &[5., 0., 6., 0., 6., 1., 5., 1.]);
    }
}
