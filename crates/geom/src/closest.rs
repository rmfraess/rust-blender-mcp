//! Closest approach between two sets of line segments.

use crate::{V3, dot, len, sub};

type Segment = [V3; 2];
/// Distance, the point on the first segment, the point on the second.
type Closest = (f64, V3, V3);

struct Node {
    lo: V3,
    hi: V3,
    kind: Kind,
}

enum Kind {
    Leaf(Vec<Segment>),
    Split(Box<[Node; 2]>),
}

fn bounds(s: &Segment) -> (V3, V3) {
    (
        std::array::from_fn(|i| s[0][i].min(s[1][i])),
        std::array::from_fn(|i| s[0][i].max(s[1][i])),
    )
}

impl Node {
    fn build(mut segments: Vec<Segment>) -> Self {
        let (mut lo, mut hi) = ([f64::MAX; 3], [f64::MIN; 3]);
        for (l, h) in segments.iter().map(bounds) {
            lo = std::array::from_fn(|i| lo[i].min(l[i]));
            hi = std::array::from_fn(|i| hi[i].max(h[i]));
        }
        if segments.len() <= 4 {
            let kind = Kind::Leaf(segments);
            return Self { lo, hi, kind };
        }
        let axis = (0..3)
            .max_by(|&i, &j| (hi[i] - lo[i]).total_cmp(&(hi[j] - lo[j])))
            .unwrap_or(0);
        let mid = segments.len() / 2;
        segments.select_nth_unstable_by(mid, |p, q| {
            (p[0][axis] + p[1][axis]).total_cmp(&(q[0][axis] + q[1][axis]))
        });
        let right = segments.split_off(mid);
        let kind = Kind::Split(Box::new([Self::build(segments), Self::build(right)]));
        Self { lo, hi, kind }
    }

    fn visit(&self, s: &Segment, (lo, hi): (V3, V3), best: &mut f64, found: &mut Option<Closest>) {
        let gap: f64 = (0..3)
            .map(|i| {
                (self.lo[i] - hi[i])
                    .max(lo[i] - self.hi[i])
                    .max(0.0)
                    .powi(2)
            })
            .sum();
        if gap >= *best * *best {
            return;
        }
        match &self.kind {
            Kind::Leaf(segments) => {
                for other in segments {
                    let (p, q) = between(s, other);
                    let d = len(sub(p, q));
                    if d < *best {
                        *best = d;
                        *found = Some((d, p, q));
                    }
                }
            }
            Kind::Split(children) => {
                for child in children.iter() {
                    child.visit(s, (lo, hi), best, found);
                }
            }
        }
    }
}

/// The closest points of two segments.
fn between(p: &Segment, q: &Segment) -> (V3, V3) {
    const POINT: f64 = 1e-18;
    let (d1, d2, r) = (sub(p[1], p[0]), sub(q[1], q[0]), sub(p[0], q[0]));
    let (a, e, f) = (dot(d1, d1), dot(d2, d2), dot(d2, r));
    let unit = |v: f64| v.clamp(0.0, 1.0);
    let (s, t) = if a <= POINT && e <= POINT {
        (0.0, 0.0)
    } else if a <= POINT {
        (0.0, unit(f / e))
    } else if e <= POINT {
        (unit(-dot(d1, r) / a), 0.0)
    } else {
        let (b, c) = (dot(d1, d2), dot(d1, r));
        let denom = a * e - b * b;
        // Parallel segments: any point of the first one will do to start.
        let s = if denom > 1e-12 * a * e {
            unit((b * f - c * e) / denom)
        } else {
            0.0
        };
        let t = (b * s + f) / e;
        if t < 0.0 {
            (unit(-c / a), 0.0)
        } else if t > 1.0 {
            (unit((b - c) / a), 1.0)
        } else {
            (s, t)
        }
    };
    (
        std::array::from_fn(|i| p[0][i] + d1[i] * s),
        std::array::from_fn(|i| q[0][i] + d2[i] * t),
    )
}

/// The closest pair between the segments of `a` and those of `b` that is
/// nearer than `within`.
pub fn closest_segments(a: &[[V3; 2]], b: &[[V3; 2]], within: f64) -> Option<(f64, V3, V3)> {
    if b.is_empty() {
        return None;
    }
    let tree = Node::build(b.to_vec());
    let mut best = within;
    let mut found = None;
    for s in a {
        tree.visit(s, bounds(s), &mut best, &mut found);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crossing_segments_are_as_far_apart_as_their_gap() {
        let a = [[[-1.0, 0.0, 0.0], [1.0, 0.0, 0.0]]];
        let b = [[[0.0, -1.0, 0.2], [0.0, 1.0, 0.2]]];
        let (d, p, q) = closest_segments(&a, &b, f64::MAX).unwrap();
        assert!((d - 0.2).abs() < 1e-12);
        assert_eq!((p, q), ([0.0, 0.0, 0.0], [0.0, 0.0, 0.2]));
        assert_eq!(closest_segments(&a, &b, 0.1), None);
    }

    #[test]
    fn the_tree_agrees_with_checking_every_pair() {
        let mut seed = 1u64;
        let mut next = move || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 40) as f64 / f64::from(1 << 24) * 10.0
        };
        let mut segments = |shift: f64| -> Vec<Segment> {
            (0..200)
                .map(|_| {
                    let p = [next() + shift, next(), next()];
                    [p, [p[0] + next() / 20.0, p[1] + next() / 20.0, p[2]]]
                })
                .collect()
        };
        let (a, b) = (segments(0.0), segments(3.0));
        let every = a
            .iter()
            .flat_map(|p| b.iter().map(move |q| between(p, q)))
            .map(|(p, q)| len(sub(p, q)))
            .fold(f64::MAX, f64::min);
        let (d, ..) = closest_segments(&a, &b, f64::MAX).unwrap();
        assert!((d - every).abs() < 1e-12, "{d} {every}");
    }
}
