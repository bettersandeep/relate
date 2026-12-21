//! Hilbert space-filling curve keys (REL8-3564 experiment T50).
//!
//! A `D`-dimensional grid of `2^bits` cells per axis is walked by one
//! curve; a cell's key is its position on that curve. The one property the
//! nearest walk leans on: every aligned cube of `2^level` cells per side is
//! a *contiguous* key interval, and its `2^D` children are the `2^D`
//! consecutive sub-intervals in curve order. So a cube is the pair
//! `(level, start key)` and its geometry is recovered by decoding `start`.
//!
//! The curve is Skilling's transpose algorithm (AIP Conf. Proc. 707, 2004),
//! generic over `D`; Neo4j's point index uses the same family at 30 bits per
//! axis in 2D and 20 in 3D (60-bit keys), the constants below.

/// Bits per axis of a 2D key (60-bit keys).
pub(crate) const BITS_2D: u32 = 30;
/// Bits per axis of a 3D key (60-bit keys).
#[cfg(test)]
pub(crate) const BITS_3D: u32 = 20;

/// One curve: `D` axes of `2^bits` cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Curve<const D: usize> {
    bits: u32,
}

impl<const D: usize> Curve<D> {
    pub(crate) const fn new(bits: u32) -> Self {
        assert!(bits >= 1 && bits <= 32 && bits as usize * D <= 63);
        Curve { bits }
    }

    /// Cells per axis.
    pub(crate) const fn side(self) -> u64 {
        1u64 << self.bits
    }

    /// The curve position of `cell` (each axis `< side`).
    pub(crate) fn encode(self, cell: [u32; D]) -> u64 {
        debug_assert!(cell.iter().all(|&c| u64::from(c) < self.side()));
        let mut x = cell;
        let top = 1u32 << (self.bits - 1);
        let mut q = top;
        while q > 1 {
            let p = q - 1;
            for i in 0..D {
                if x[i] & q != 0 {
                    x[0] ^= p;
                } else {
                    let t = (x[0] ^ x[i]) & p;
                    x[0] ^= t;
                    x[i] ^= t;
                }
            }
            q >>= 1;
        }
        for i in 1..D {
            x[i] ^= x[i - 1];
        }
        let mut t = 0u32;
        let mut q = top;
        while q > 1 {
            if x[D - 1] & q != 0 {
                t ^= q - 1;
            }
            q >>= 1;
        }
        for xi in &mut x {
            *xi ^= t;
        }
        let mut key = 0u64;
        for bit in (0..self.bits).rev() {
            for xi in &x {
                key = (key << 1) | u64::from((xi >> bit) & 1);
            }
        }
        key
    }

    /// The cell at curve position `key` (inverse of [`Self::encode`]).
    pub(crate) fn decode(self, key: u64) -> [u32; D] {
        let mut x = [0u32; D];
        let mut shift = (self.bits as usize * D) as u32;
        for bit in (0..self.bits).rev() {
            for xi in &mut x {
                shift -= 1;
                *xi |= (((key >> shift) & 1) as u32) << bit;
            }
        }
        let n = 2u64 << (self.bits - 1);
        let t = x[D - 1] >> 1;
        for i in (1..D).rev() {
            x[i] ^= x[i - 1];
        }
        x[0] ^= t;
        let mut q = 2u64;
        while q != n {
            let q32 = q as u32;
            let p = q32 - 1;
            for i in (0..D).rev() {
                if x[i] & q32 != 0 {
                    x[0] ^= p;
                } else {
                    let t = (x[0] ^ x[i]) & p;
                    x[0] ^= t;
                    x[i] ^= t;
                }
            }
            q <<= 1;
        }
        x
    }

    /// The whole grid as one cube.
    pub(crate) const fn root(self) -> Cube {
        Cube {
            level: self.bits,
            start: 0,
        }
    }

    /// The lowest cell of `cube` on every axis.
    pub(crate) fn origin(self, cube: Cube) -> [u32; D] {
        let mask = !(((1u64 << cube.level) - 1) as u32);
        let mut cell = self.decode(cube.start);
        for c in &mut cell {
            *c &= mask;
        }
        cell
    }

    /// The `2^D` children of `cube`, in curve order. Level 0 has none.
    pub(crate) fn children(self, cube: Cube) -> impl Iterator<Item = Cube> {
        let level = cube.level.wrapping_sub(1);
        let step = if cube.level == 0 {
            0
        } else {
            1u64 << (D as u32 * level)
        };
        let count = if cube.level == 0 { 0 } else { 1u64 << D };
        (0..count).map(move |c| Cube {
            level,
            start: cube.start + c * step,
        })
    }
}

/// An aligned cube of `2^level` cells per side: the key interval
/// `[start, start + 2^(D*level))`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cube {
    pub(crate) level: u32,
    pub(crate) start: u64,
}

impl Cube {
    /// The inclusive last key of the cube (`D` axes).
    pub(crate) fn end<const D: usize>(self) -> u64 {
        self.start + ((1u64 << (D as u32 * self.level)) - 1)
    }
}

/// The real-space frame of a 2D curve: the extent the grid spans. A
/// coordinate outside it clamps to the edge cell, so the edge cells'
/// *real* span is open on the clamped side ([`Self::span`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Extent2 {
    pub(crate) lo: [f64; 2],
    pub(crate) width: [f64; 2],
}

/// The 2D curve every Cartesian key rides.
pub(crate) const CURVE_2D: Curve<2> = Curve::new(BITS_2D);

impl Extent2 {
    /// The extent of `points` grown by a quarter of its width on every side,
    /// so edits near the data keep landing inside. `None` for no points, or
    /// when the span is not representable (a non-finite width).
    pub(crate) fn around(points: impl Iterator<Item = [f64; 2]>) -> Option<Extent2> {
        let mut lo = [f64::INFINITY; 2];
        let mut hi = [f64::NEG_INFINITY; 2];
        for p in points {
            for a in 0..2 {
                lo[a] = lo[a].min(p[a]);
                hi[a] = hi[a].max(p[a]);
            }
        }
        let mut out = Extent2 {
            lo,
            width: [0.0; 2],
        };
        for a in 0..2 {
            if !(lo[a].is_finite() && hi[a].is_finite()) {
                return None;
            }
            let span = hi[a] - lo[a];
            // A zero-width axis still needs a positive cell size.
            let span = if span > 0.0 {
                span
            } else {
                lo[a].abs().max(1.0) * 1e-9
            };
            let margin = span * 0.25;
            out.lo[a] = lo[a] - margin;
            out.width[a] = span + 2.0 * margin;
            if !(out.lo[a].is_finite() && out.width[a].is_finite()) || out.width[a] <= 0.0 {
                return None;
            }
        }
        Some(out)
    }

    /// The cell of `p` and whether it lay outside the extent (clamped).
    pub(crate) fn cell_of(&self, p: [f64; 2]) -> ([u32; 2], bool) {
        let side = CURVE_2D.side() as f64;
        let mut cell = [0u32; 2];
        let mut clamped = false;
        for a in 0..2 {
            let f = (p[a] - self.lo[a]) / self.width[a] * side;
            if f < 0.0 || f.is_nan() {
                clamped |= f < 0.0;
            } else if f >= side {
                clamped = true;
            }
            // `as` saturates: NaN -> 0, negatives -> 0, big -> u32::MAX.
            cell[a] = (f as u64).min(CURVE_2D.side() - 1) as u32;
        }
        (cell, clamped)
    }

    pub(crate) fn key_of(&self, p: [f64; 2]) -> (u64, bool) {
        let (cell, clamped) = self.cell_of(p);
        (CURVE_2D.encode(cell), clamped)
    }

    /// The real interval axis `a` of `cube` can hold, padded for the
    /// rounding of [`Self::cell_of`]; open (infinite) where the cube
    /// touches the extent's edge, since clamped points live there.
    pub(crate) fn span(&self, cube: Cube, origin: [u32; 2], a: usize) -> (f64, f64) {
        let side = CURVE_2D.side();
        let cell_w = self.width[a] / side as f64;
        let c0 = u64::from(origin[a]);
        let c1 = c0 + (1u64 << cube.level);
        let pad = cell_w * 1e-3 + (self.lo[a].abs() + self.width[a]) * 4e-16;
        let lo = if c0 == 0 {
            f64::NEG_INFINITY
        } else {
            self.lo[a] + c0 as f64 * cell_w - pad
        };
        let hi = if c1 >= side {
            f64::INFINITY
        } else {
            self.lo[a] + c1 as f64 * cell_w + pad
        };
        (lo, hi)
    }

    /// A lower bound on the distance from `origin` to any point whose key
    /// lies in `cube`: the scaled norm of the per-axis gaps, shrunk a hair
    /// so the engine's own scaled norm of the true offsets can never fall
    /// below it.
    pub(crate) fn lower_bound(&self, cube: Cube, origin: [f64; 2]) -> f64 {
        let cell = CURVE_2D.origin(cube);
        let mut gap = [0.0f64; 2];
        for a in 0..2 {
            let (lo, hi) = self.span(cube, cell, a);
            gap[a] = (lo - origin[a]).max(origin[a] - hi).max(0.0);
        }
        norm(gap) * (1.0 - 1e-12)
    }
}

/// The scaled Euclidean norm (the engine's `pythagoras` of an offset).
fn norm(v: [f64; 2]) -> f64 {
    let max = v[0].abs().max(v[1].abs());
    if max == 0.0 || !max.is_finite() {
        return max;
    }
    max * ((v[0] / max).powi(2) + (v[1] / max).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn two_d_order_two_matches_the_textbook_curve() {
        // The order-2 curve on a 4x4 grid starts (0,0),(1,0),(1,1),(0,1)
        // in some orientation: consecutive keys are unit-adjacent cells.
        let c = Curve::<2>::new(2);
        let cells: Vec<[u32; 2]> = (0..16).map(|k| c.decode(k)).collect();
        for w in cells.windows(2) {
            let d = w[0][0].abs_diff(w[1][0]) + w[0][1].abs_diff(w[1][1]);
            assert_eq!(d, 1, "{w:?}");
        }
        let mut seen = cells.clone();
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 16);
    }

    #[test]
    fn three_d_curve_is_continuous_and_bijective() {
        let c = Curve::<3>::new(3);
        let cells: Vec<[u32; 3]> = (0..512).map(|k| c.decode(k)).collect();
        for w in cells.windows(2) {
            let d: u32 = (0..3).map(|i| w[0][i].abs_diff(w[1][i])).sum();
            assert_eq!(d, 1, "{w:?}");
        }
        let mut seen = cells;
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 512);
    }

    #[test]
    fn a_cube_is_a_contiguous_interval_of_its_cells() {
        let c = Curve::<2>::new(4);
        let mut stack = vec![c.root()];
        while let Some(cube) = stack.pop() {
            let origin = c.origin(cube);
            let side = 1u32 << cube.level;
            for key in cube.start..=cube.end::<2>() {
                let cell = c.decode(key);
                for a in 0..2 {
                    assert!(cell[a] >= origin[a] && cell[a] < origin[a] + side);
                }
            }
            stack.extend(c.children(cube));
        }
    }

    proptest! {
        #[test]
        fn round_trip_2d_full_width(x in 0u32..(1 << BITS_2D), y in 0u32..(1 << BITS_2D)) {
            prop_assert_eq!(CURVE_2D.decode(CURVE_2D.encode([x, y])), [x, y]);
        }

        #[test]
        fn round_trip_3d_full_width(
            x in 0u32..(1 << BITS_3D), y in 0u32..(1 << BITS_3D), z in 0u32..(1 << BITS_3D),
        ) {
            let c = Curve::<3>::new(BITS_3D);
            prop_assert_eq!(c.decode(c.encode([x, y, z])), [x, y, z]);
        }

        #[test]
        fn decode_then_encode_is_identity(key in 0u64..(1u64 << 60)) {
            prop_assert_eq!(CURVE_2D.encode(CURVE_2D.decode(key)), key);
        }

        #[test]
        fn adjacent_keys_are_adjacent_cells(key in 0u64..((1u64 << 60) - 1)) {
            let (a, b) = (CURVE_2D.decode(key), CURVE_2D.decode(key + 1));
            prop_assert_eq!(a[0].abs_diff(b[0]) + a[1].abs_diff(b[1]), 1);
        }

        /// Refining the root cube against a cell box yields key intervals
        /// that are exactly the box's cells (no budget), and a superset
        /// when the refinement stops early.
        #[test]
        fn box_decomposition_matches_brute_force(
            x0 in 0u32..32, y0 in 0u32..32, w in 0u32..20, h in 0u32..20, budget in 1usize..40,
        ) {
            let c = Curve::<2>::new(5);
            let (lo, hi) = ([x0, y0], [(x0 + w).min(31), (y0 + h).min(31)]);
            let brute: std::collections::BTreeSet<u64> = (lo[0]..=hi[0])
                .flat_map(|x| (lo[1]..=hi[1]).map(move |y| (x, y)))
                .map(|(x, y)| c.encode([x, y]))
                .collect();
            let exact = decompose(c, lo, hi, usize::MAX);
            let covered: std::collections::BTreeSet<u64> =
                exact.iter().flat_map(|&(a, b)| a..=b).collect();
            prop_assert_eq!(&covered, &brute);
            let loose = decompose(c, lo, hi, budget);
            let superset: std::collections::BTreeSet<u64> =
                loose.iter().flat_map(|&(a, b)| a..=b).collect();
            prop_assert!(brute.is_subset(&superset));
        }

        /// The lower bound never exceeds the true distance of a point whose
        /// key lies in the cube, in range, clamped, and at extreme scales.
        #[test]
        fn lower_bound_is_sound(
            scale_exp in -150i32..150,
            pts in proptest::collection::vec((-1.0f64..1.0, -1.0f64..1.0), 2..40),
            ox in -2.0f64..2.0, oy in -2.0f64..2.0,
            level in 0u32..30,
        ) {
            let s = 10f64.powi(scale_exp);
            let scaled: Vec<[f64; 2]> = pts.iter().map(|&(x, y)| [x * s, y * s]).collect();
            // Extent from the first half; the second half may fall outside.
            let half = scaled.len() / 2;
            let ext = Extent2::around(scaled[..half].iter().copied()).unwrap();
            let origin = [ox * s, oy * s];
            for p in &scaled {
                let (key, _) = ext.key_of(*p);
                let cube = Cube { level, start: key & !((1u64 << (2 * level)) - 1) };
                let lb = ext.lower_bound(cube, origin);
                let d = norm([p[0] - origin[0], p[1] - origin[1]]);
                prop_assert!(lb <= d, "lb {lb} > d {d}");
            }
        }
    }

    /// Refine `root` against the cell box; stop splitting a partly
    /// overlapping cube after `budget` visits and keep it whole (superset).
    fn decompose(c: Curve<2>, lo: [u32; 2], hi: [u32; 2], budget: usize) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        let mut visits = 0usize;
        let mut stack = vec![c.root()];
        while let Some(cube) = stack.pop() {
            visits += 1;
            let origin = c.origin(cube);
            let side = (1u32 << cube.level) - 1;
            let disjoint = (0..2).any(|a| origin[a] + side < lo[a] || origin[a] > hi[a]);
            if disjoint {
                continue;
            }
            let inside = (0..2).all(|a| origin[a] >= lo[a] && origin[a] + side <= hi[a]);
            if inside || cube.level == 0 || visits > budget {
                out.push((cube.start, cube.end::<2>()));
            } else {
                stack.extend(c.children(cube));
            }
        }
        out.sort();
        out
    }
}
