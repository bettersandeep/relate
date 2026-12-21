//! Seeded POINT generators for the nearest-strategy harness (REL8-3564).
//!
//! One deterministic stream per [`DatasetSpec`]: the same spec yields the
//! same points on every run and host, so strategy comparisons share data.
//! All four point SRIDs are carried; the first experiment slice only
//! switches on Cartesian 2D (7203) by default.

use relate_test_support::rng::Rng;

/// A point coordinate reference system the POINT index serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Srid {
    /// Cartesian 2D (SRID 7203).
    Cartesian2d,
    /// Cartesian 3D (SRID 9157).
    Cartesian3d,
    /// WGS-84 2D (SRID 4326).
    Wgs84,
    /// WGS-84 3D (SRID 4979).
    Wgs84Height,
}

impl Srid {
    pub const ALL: [Srid; 4] = [
        Srid::Cartesian2d,
        Srid::Cartesian3d,
        Srid::Wgs84,
        Srid::Wgs84Height,
    ];

    pub fn code(self) -> i32 {
        match self {
            Srid::Cartesian2d => 7203,
            Srid::Cartesian3d => 9157,
            Srid::Wgs84 => 4326,
            Srid::Wgs84Height => 4979,
        }
    }

    pub fn from_code(code: i32) -> Option<Srid> {
        Srid::ALL.into_iter().find(|s| s.code() == code)
    }

    pub fn is_geographic(self) -> bool {
        matches!(self, Srid::Wgs84 | Srid::Wgs84Height)
    }

    pub fn has_height(self) -> bool {
        matches!(self, Srid::Cartesian3d | Srid::Wgs84Height)
    }

    /// The box the data lives in: a 1000 km square for Cartesian, the
    /// ~4.3 deg x 2.5 deg regional box of `spatial_profile.rs` for WGS-84.
    pub fn domain(self) -> Region {
        let z = self.has_height().then_some((0.0, 1000.0));
        if self.is_geographic() {
            Region {
                x: (-2.5, 1.8),
                y: (50.5, 53.0),
                z,
            }
        } else {
            Region {
                x: (0.0, 1_000_000.0),
                y: (0.0, 1_000_000.0),
                z,
            }
        }
    }

    /// The dense metro box: central London for WGS-84 (the
    /// `spatial_profile.rs` model), the same relative box elsewhere.
    pub fn metro_box(self) -> Region {
        let z = self.has_height().then_some((0.0, 1000.0));
        if self.is_geographic() {
            Region {
                x: (-0.25, 0.05),
                y: (51.40, 51.65),
                z,
            }
        } else {
            Region {
                x: (400_000.0, 430_000.0),
                y: (400_000.0, 425_000.0),
                z,
            }
        }
    }
}

/// An axis-aligned box; `z` is present exactly for 3D SRIDs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Region {
    pub x: (f64, f64),
    pub y: (f64, f64),
    pub z: Option<(f64, f64)>,
}

impl Region {
    pub fn contains(&self, p: &GenPoint) -> bool {
        let within = |v: f64, (lo, hi): (f64, f64)| v >= lo && v <= hi;
        within(p.x, self.x)
            && within(p.y, self.y)
            && match (self.z, p.z) {
                (Some(range), Some(z)) => within(z, range),
                (None, None) => true,
                _ => false,
            }
    }
}

/// How points spread over the domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Distribution {
    /// Uniform over the domain.
    Uniform,
    /// 90% inside the small metro box, 10% uniform over the domain.
    Metro,
    /// Uniform positions snapped to a grid so most points share their
    /// coordinates with others (cutoff-tie stress).
    Ties,
}

impl Distribution {
    pub const ALL: [Distribution; 3] = [
        Distribution::Uniform,
        Distribution::Metro,
        Distribution::Ties,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Distribution::Uniform => "uniform",
            Distribution::Metro => "metro",
            Distribution::Ties => "ties",
        }
    }

    pub fn from_name(name: &str) -> Option<Distribution> {
        Distribution::ALL.into_iter().find(|d| d.name() == name)
    }
}

/// Average points per grid cell in the [`Distribution::Ties`] dataset.
pub const TIES_POINTS_PER_CELL: u64 = 8;

/// One generated point; `z` is `Some` exactly for 3D SRIDs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GenPoint {
    pub x: f64,
    pub y: f64,
    pub z: Option<f64>,
}

/// Everything that determines a dataset's points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DatasetSpec {
    pub srid: Srid,
    pub distribution: Distribution,
    pub size: u64,
    pub seed: u64,
}

impl DatasetSpec {
    pub fn name(&self) -> String {
        format!(
            "{}-{}-{}",
            self.srid.code(),
            self.distribution.name(),
            self.size
        )
    }

    /// The deterministic point stream, `size` long; element `i` is the
    /// point of node `i`.
    pub fn points(&self) -> PointStream {
        PointStream {
            spec: *self,
            // xorshift64* is stuck at zero; keep the seed live.
            rng: Rng(self.seed | 1),
            next: 0,
            grid: TiesGrid::of(self),
        }
    }

    /// Grid cells per axis (and height levels) of the ties dataset.
    pub fn ties_grid(&self) -> (u64, u64) {
        let g = TiesGrid::of(self);
        (g.side, g.levels)
    }
}

#[derive(Debug, Clone, Copy)]
struct TiesGrid {
    side: u64,
    levels: u64,
}

impl TiesGrid {
    fn of(spec: &DatasetSpec) -> TiesGrid {
        let levels = if spec.srid.has_height() { 2 } else { 1 };
        let cells = (spec.size / TIES_POINTS_PER_CELL / levels).max(1);
        TiesGrid {
            side: ((cells as f64).sqrt().round() as u64).max(1),
            levels,
        }
    }
}

/// The iterator behind [`DatasetSpec::points`].
pub struct PointStream {
    spec: DatasetSpec,
    rng: Rng,
    next: u64,
    grid: TiesGrid,
}

fn lerp((lo, hi): (f64, f64), t: f64) -> f64 {
    lo + (hi - lo) * t
}

impl PointStream {
    fn in_region(&mut self, r: Region) -> GenPoint {
        let x = lerp(r.x, self.rng.unit());
        let y = lerp(r.y, self.rng.unit());
        let z = r.z.map(|range| lerp(range, self.rng.unit()));
        GenPoint { x, y, z }
    }

    fn snapped(&mut self) -> GenPoint {
        let d = self.spec.srid.domain();
        let side = self.grid.side;
        let cell = |rng: &mut Rng, range: (f64, f64)| {
            lerp(range, (rng.below(side) as f64 + 0.5) / side as f64)
        };
        let x = cell(&mut self.rng, d.x);
        let y = cell(&mut self.rng, d.y);
        let levels = self.grid.levels;
        let z =
            d.z.map(|range| lerp(range, (self.rng.below(levels) as f64 + 0.5) / levels as f64));
        GenPoint { x, y, z }
    }
}

impl Iterator for PointStream {
    type Item = GenPoint;

    fn next(&mut self) -> Option<GenPoint> {
        if self.next >= self.spec.size {
            return None;
        }
        let i = self.next;
        self.next += 1;
        let domain = self.spec.srid.domain();
        Some(match self.spec.distribution {
            Distribution::Uniform => self.in_region(domain),
            Distribution::Metro if i % 10 < 9 => self.in_region(self.spec.srid.metro_box()),
            Distribution::Metro => self.in_region(domain),
            Distribution::Ties => self.snapped(),
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = (self.spec.size - self.next) as usize;
        (left, Some(left))
    }
}

/// The three query-origin positions the matrix probes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Origins {
    pub dense: GenPoint,
    pub sparse: GenPoint,
    pub outside: GenPoint,
}

impl Origins {
    /// Dense: inside the heavy cluster (the domain centre for uniform, an
    /// exact grid-cell centre for ties). Sparse: in the domain, away from
    /// the cluster. Outside: beyond the data extent.
    pub fn of(spec: &DatasetSpec) -> Origins {
        let d = spec.srid.domain();
        let at = |fx: f64, fy: f64| GenPoint {
            x: lerp(d.x, fx),
            y: lerp(d.y, fy),
            z: d.z.map(|range| lerp(range, 0.5)),
        };
        let dense = match spec.distribution {
            Distribution::Uniform => at(0.5, 0.5),
            Distribution::Metro => {
                let m = spec.srid.metro_box();
                GenPoint {
                    x: lerp(m.x, 0.5),
                    y: lerp(m.y, 0.5),
                    z: m.z.map(|range| lerp(range, 0.5)),
                }
            }
            Distribution::Ties => {
                let g = TiesGrid::of(spec);
                let centre =
                    |range: (f64, f64)| lerp(range, ((g.side / 2) as f64 + 0.5) / g.side as f64);
                let levels = g.levels;
                GenPoint {
                    x: centre(d.x),
                    y: centre(d.y),
                    z: d.z.map(|range| lerp(range, 0.5 / levels as f64)),
                }
            }
        };
        let sparse = match spec.distribution {
            Distribution::Metro => at(0.9, 0.9),
            _ => at(0.1, 0.9),
        };
        Origins {
            dense,
            sparse,
            outside: at(1.5, 1.5),
        }
    }
}
