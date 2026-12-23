//! A repeatable workload for the mesh kernels: a large quad grid through the
//! analysis, the UV audit, the island finder and the PNG checksums.
//! Results go to stdout (they must not change); timings go to stderr.
//!
//!     cargo run --release -p bmcp-geom --example bench [grid side]

use bmcp_geom::{MeshData, analyze, pixels, uv_audit, uv_islands, uv_overlaps};
use std::time::Instant;

fn grid(n: usize) -> MeshData {
    let side = n + 1;
    let vid = |x: usize, y: usize| (y * side + x) as i32;
    let horizontal = n * side;
    let h = |x: usize, y: usize| (y * n + x) as i32;
    let v = |x: usize, y: usize| (horizontal + y * side + x) as i32;
    let mut m = MeshData::default();
    for y in 0..side {
        for x in 0..side {
            // A gentle wave keeps the faces from being coplanar.
            let z = ((x * 7 + y * 13) % 17) as f32 * 0.01;
            m.co.extend([x as f32, y as f32, z]);
        }
    }
    for y in 0..side {
        for x in 0..n {
            m.edges.extend([vid(x, y), vid(x + 1, y)]);
        }
    }
    for y in 0..n {
        for x in 0..side {
            m.edges.extend([vid(x, y), vid(x, y + 1)]);
        }
    }
    let mut uv = Vec::with_capacity(n * n * 8);
    for y in 0..n {
        for x in 0..n {
            m.loop_start.push(m.loop_verts.len() as i32);
            m.loop_verts
                .extend([vid(x, y), vid(x + 1, y), vid(x + 1, y + 1), vid(x, y + 1)]);
            m.loop_edges
                .extend([h(x, y), v(x + 1, y), h(x, y + 1), v(x, y)]);
            // Four UV islands: each quadrant of the grid sits apart.
            let (ou, ov) = ((x * 2 / n) as f32 * 0.05, (y * 2 / n) as f32 * 0.05);
            for (cx, cy) in [(x, y), (x + 1, y), (x + 1, y + 1), (x, y + 1)] {
                uv.extend([
                    cx as f32 / n as f32 * 0.9 + ou,
                    cy as f32 / n as f32 * 0.9 + ov,
                ]);
            }
        }
    }
    m.uv = Some(uv);
    m
}

fn timed<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let out = f();
    eprintln!("{name:>12} {:>8.1} ms", start.elapsed().as_secs_f64() * 1e3);
    out
}

fn main() {
    let n = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(700);
    let m = timed("grid", || grid(n));
    let a = timed("analyze", || analyze(&m));
    println!(
        "analyze: {} verts, {} faces, {} shells, {} boundary, {} duplicate, area {:.3}",
        a.verts, a.faces, a.shells, a.boundary_edges, a.duplicate_verts, a.area
    );
    let audit = timed("uv_audit", || uv_audit(&m)).unwrap();
    println!(
        "uv_audit: {} islands, {} outside, coverage {:.6}",
        audit.islands, audit.islands_outside, audit.coverage
    );
    let islands = timed("uv_islands", || uv_islands(&m)).unwrap();
    println!(
        "uv_islands: {} faces, last island {}",
        islands.len(),
        islands.iter().max().unwrap()
    );
    // Two triangles per quad, as Blender splits them.
    let tris: Vec<i32> = (0..(n * n) as i32)
        .flat_map(|f| [0, 1, 2, 0, 2, 3].map(|c| f * 4 + c))
        .collect();
    let laps = timed("uv_overlaps", || uv_overlaps(&m, &tris)).unwrap();
    println!(
        "uv_overlaps: {} triangles, {} pairs, {} self, area {:.9}, {:?}",
        laps.valid_triangles,
        laps.overlaps.len(),
        laps.self_overlaps.len(),
        laps.pairwise_overlap_area,
        laps.incomplete
    );
    let bytes: Vec<u8> =
        m.co.iter()
            .flat_map(|v| v.to_le_bytes())
            .cycle()
            .take(64 << 20)
            .collect();
    let crc = timed("crc32", || pixels::crc32(&bytes));
    let stored = timed("zlib_store", || pixels::zlib_store(&bytes));
    println!(
        "crc32 {crc:08x}, zlib_store {} bytes ending {:02x?}",
        stored.len(),
        &stored[stored.len() - 4..]
    );
}
