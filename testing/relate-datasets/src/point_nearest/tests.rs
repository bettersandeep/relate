use std::collections::HashSet;

use super::generate::*;
use super::parse_loads;
use super::queries::{matrix, Expect, DEFAULT_KS};

fn spec(srid: Srid, distribution: Distribution, size: u64) -> DatasetSpec {
    DatasetSpec {
        srid,
        distribution,
        size,
        seed: 7,
    }
}

fn bits(p: &GenPoint) -> (u64, u64, Option<u64>) {
    (p.x.to_bits(), p.y.to_bits(), p.z.map(f64::to_bits))
}

#[test]
fn a_spec_is_deterministic_and_the_seed_matters() {
    for srid in Srid::ALL {
        for dist in Distribution::ALL {
            let s = spec(srid, dist, 500);
            let a: Vec<_> = s.points().collect();
            assert_eq!(a, s.points().collect::<Vec<_>>());
            let other = DatasetSpec { seed: 8, ..s };
            assert_ne!(a, other.points().collect::<Vec<_>>());
        }
    }
}

#[test]
fn the_stream_has_exactly_size_points_inside_the_domain() {
    for srid in Srid::ALL {
        for dist in Distribution::ALL {
            let s = spec(srid, dist, 1234);
            let pts: Vec<_> = s.points().collect();
            assert_eq!(pts.len(), 1234);
            assert_eq!(s.points().size_hint(), (1234, Some(1234)));
            let d = srid.domain();
            assert!(pts.iter().all(|p| d.contains(p)), "{srid:?} {dist:?}");
            assert!(pts.iter().all(|p| p.z.is_some() == srid.has_height()));
        }
    }
}

#[test]
fn metro_puts_ninety_percent_in_the_box() {
    for srid in Srid::ALL {
        let s = spec(srid, Distribution::Metro, 10_000);
        let metro = srid.metro_box();
        let inside = s.points().filter(|p| metro.contains(p)).count();
        // 9000 by construction, plus the few uniform points that land inside.
        assert!((9000..9100).contains(&inside), "{srid:?}: {inside}");
    }
}

#[test]
fn ties_snap_to_a_grid_with_most_points_duplicated() {
    for srid in [Srid::Cartesian2d, Srid::Cartesian3d, Srid::Wgs84Height] {
        let s = spec(srid, Distribution::Ties, 10_000);
        let (side, levels) = s.ties_grid();
        let pts: Vec<_> = s.points().collect();
        let distinct: HashSet<_> = pts.iter().map(bits).collect();
        assert!(distinct.len() as u64 <= side * side * levels);
        let mut counts = std::collections::HashMap::new();
        for p in &pts {
            *counts.entry(bits(p)).or_insert(0u32) += 1;
        }
        let tied = pts.iter().filter(|p| counts[&bits(p)] > 1).count();
        assert!(tied as f64 / pts.len() as f64 > 0.99, "{srid:?}: {tied}");
    }
    let uniform = spec(Srid::Cartesian2d, Distribution::Uniform, 10_000);
    let distinct: HashSet<_> = uniform.points().map(|p| bits(&p)).collect();
    assert_eq!(distinct.len(), 10_000);
}

#[test]
fn origins_are_dense_sparse_and_outside() {
    for srid in Srid::ALL {
        for dist in Distribution::ALL {
            let s = spec(srid, dist, 10_000);
            let o = Origins::of(&s);
            let d = srid.domain();
            assert!(d.contains(&o.dense) && d.contains(&o.sparse));
            assert!(!d.contains(&o.outside));
            if dist == Distribution::Metro {
                assert!(srid.metro_box().contains(&o.dense));
                assert!(!srid.metro_box().contains(&o.sparse));
            }
        }
    }
    // The ties origin sits exactly on an occupied grid point.
    let s = spec(Srid::Cartesian2d, Distribution::Ties, 10_000);
    let o = Origins::of(&s);
    assert!(s.points().any(|p| bits(&p) == bits(&o.dense)));
}

#[test]
fn srid_codes_round_trip() {
    for srid in Srid::ALL {
        assert_eq!(Srid::from_code(srid.code()), Some(srid));
    }
    assert_eq!(Srid::from_code(1), None);
}

#[test]
fn the_matrix_covers_the_plan_and_every_shape_has_a_reference() {
    let s = spec(Srid::Cartesian2d, Distribution::Uniform, 1000);
    let m = matrix(&s, &DEFAULT_KS, None);
    let names: HashSet<_> = m.iter().map(|q| q.name.as_str()).collect();
    assert_eq!(names.len(), m.len(), "names are unique");
    // 3 k x 2 forms x 3 origins, plus the shape rows.
    assert_eq!(m.iter().filter(|q| q.group == "core").count(), 18);
    for needle in [
        "filter/selective/clause",
        "filter/selective/inline",
        "filter/unselective/clause",
        "filter/unselective/inline",
        "perturb/mirrored-args",
        "perturb/no-id-tiebreak",
        "perturb/skip-limit",
        "decline/order-desc",
        "decline/expression-key",
        "decline/one-hop",
    ] {
        assert!(names.contains(needle), "{needle}");
    }
    for q in &m {
        assert!(q.reference.contains("* 1.0"), "{}", q.name);
        assert!(!q.text.contains("* 1.0"), "{}", q.name);
        assert!(q.text.contains("LIMIT"));
        if q.name.contains("/param/") {
            assert!(q.text.contains("$o") && q.params.contains_key("o"));
        }
    }
    assert!(m
        .iter()
        .filter(|q| q.name.starts_with("decline/order") || q.name.ends_with("expression-key"))
        .all(|q| q.expect == Expect::Decline));
    assert_eq!(matrix(&s, &DEFAULT_KS, Some("core/k1/")).len(), 6);
}

#[test]
fn literals_spell_each_srid_family() {
    for (srid, needle) in [
        (Srid::Cartesian2d, "point({x: "),
        (Srid::Cartesian3d, ", z: "),
        (Srid::Wgs84, "latitude: "),
        (Srid::Wgs84Height, "height: "),
    ] {
        let s = spec(srid, Distribution::Uniform, 100);
        let m = matrix(&s, &[1], Some("core/k1/literal/dense"));
        assert!(m[0].text.contains(needle), "{srid:?}: {}", m[0].text);
    }
}

#[test]
fn uptime_load_averages_parse_in_both_spellings() {
    let mac = "11:01  up 14 days, 17:36, 35 users, load averages: 5.98 6.17 6.76";
    let linux = "11:01:02 up 3 days, 2 users,  load average: 0.52, 0.58, 0.59";
    assert_eq!(parse_loads(mac), [Some(5.98), Some(6.17), Some(6.76)]);
    assert_eq!(parse_loads(linux), [Some(0.52), Some(0.58), Some(0.59)]);
    assert_eq!(parse_loads("no stamp"), [None; 3]);
}
