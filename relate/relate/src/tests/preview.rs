//! The preview-feature gate fixture (ADR-0371): the store-level set that
//! `RELATE_PREVIEW` resolves at open, wired through the same
//! fail-closed gate the registry pins in `relate-core`. The first
//! gated feature is the `db.ontology.*` procedure family (ADR-0378,
//! `RELATE_PREVIEW=ontology`); the fixture calls the resolved set
//! directly so every registry row stays pinned.

use relate_core::{GateOwner, GateSite, PreviewFeature, PreviewFeatures, PREVIEW_FEATURES};
use relate_executor::{
    procedure_preview_feature, BUILTIN_PROCEDURE_SIGNATURES, GATED_CAPABILITIES,
};
use relate_front::validate::{function_passes_name_gate, gated_function_names};

use crate::Database;

/// An open store with no `RELATE_PREVIEW` opt-in gates every preview
/// feature closed — a listed row with the authored disabled-feature
/// error that teaches its opt-in, a hidden row with the row's own
/// sentence, which teaches nothing (ADR-0756).
#[test]
fn gate_fails_closed_without_the_opt_in() {
    // The precondition the whole fixture rests on: a dev shell exporting
    // RELATE_PREVIEW changes what `Database::open` resolves — fail loudly
    // instead through the one shared predicate this fixture and the
    // `ontology_preview_gate` integration crate both call.
    crate::test_opts::assert_preview_unset();
    let db = Database::open(":memory:").unwrap();
    // ADR-0378: the resolved set is stored once, on the graph's
    // `StoreServices` bundle that the `SHOW PROCEDURES` catalog and the
    // `CALL` gate read; open installs it before the bundle is shared, so
    // there is no second copy to compare against.
    let read = db.inner.read_guard().unwrap();
    let preview = db.inner.graph.get(&read).preview();
    drop(read);
    assert_eq!(preview, PreviewFeatures::none());
    for feature in PREVIEW_FEATURES {
        // The one text source: the expected message derives from the
        // engine's single spelling, never re-spelled here.
        let error = preview.require(*feature).unwrap_err();
        let display = error.to_string();
        let expected = relate_core::preview_feature_disabled_text(*feature);
        assert!(
            display.contains(&expected),
            "{}: {display}",
            feature.kebab_name()
        );
        if feature.is_hidden() {
            // ADR-0756: the closed form names the construct, never the
            // scope or the opt-in spelling.
            assert!(
                !display.contains("RELATE_PREVIEW"),
                "{}: {display}",
                feature.kebab_name()
            );
            assert!(
                !display.contains(feature.kebab_name()),
                "{}: {display}",
                feature.kebab_name()
            );
        }
    }
}

/// The features whose gate a site's consumer actually reads, taken from the
/// consumer's own table or mapping. The `ParseOption`, `AstDetector` and `GraphTypeMembership` consumers
/// live in `relate-front`: its total matches pin them at compile time and its
/// `declared_gate_sites_behave_as_named` test checks their behavior.
fn consumer_features(site: GateSite) -> Option<Vec<PreviewFeature>> {
    fn features_where(reads: impl Fn(PreviewFeature) -> bool) -> Vec<PreviewFeature> {
        PREVIEW_FEATURES
            .iter()
            .copied()
            .filter(|feature| reads(*feature))
            .collect()
    }
    // The one "features changed by the opt-in" predicate: `reads` answers
    // with the feature's opt-in and not without it.
    fn changed_by_opt_in(feature: PreviewFeature, reads: impl Fn(PreviewFeatures) -> bool) -> bool {
        reads(PreviewFeatures::none().with_feature(feature)) && !reads(PreviewFeatures::none())
    }
    match site {
        GateSite::ParseOption(_)
        | GateSite::AstDetector(_)
        | GateSite::GraphTypeMembership
        | GateSite::GatedElsewhere => None,
        GateSite::NameAdmission => Some(features_where(|feature| {
            gated_function_names().any(|function| {
                changed_by_opt_in(feature, |set| function_passes_name_gate(function, set))
            })
        })),
        GateSite::ProcedureDispatch => Some(features_where(|feature| {
            BUILTIN_PROCEDURE_SIGNATURES
                .iter()
                .any(|signature| procedure_preview_feature(signature.name) == Some(feature))
        })),
        GateSite::CapabilityListing => Some(features_where(|feature| {
            GATED_CAPABILITIES
                .iter()
                .any(|capability| capability.feature == feature)
        })),
    }
}

/// For every site with a consumer outside the front, the features its
/// consumer reads equal the features whose rows declare it: a row naming a
/// site its consumer ignores, a consumer reading a feature whose row omits the
/// site, or a row dropping the last declaration of a site, fails here. The
/// loop is driven by `GateSite::ALL` — the vocabulary's own enumeration, not
/// a hand-maintained subset — so a site that gains a facade consumer is
/// checked the moment it exists; `consumer_features` matches the site
/// vocabulary exhaustively, so a new site kind is a compile error there.
#[test]
fn every_gate_site_matches_its_consumer() {
    for site in GateSite::ALL {
        let Some(consumer) = consumer_features(*site) else {
            // Only front-owned sites and `GatedElsewhere` may lack a
            // facade consumer: any other site silently skipped here
            // would escape the audit entirely.
            assert!(
                matches!(
                    site.owner(),
                    GateOwner::Parse(_) | GateOwner::Detect(_) | GateOwner::GraphTypeWalk
                ) || *site == GateSite::GatedElsewhere,
                "{site:?} has no facade consumer; give it one in consumer_features \
                 or classify why it may skip"
            );
            continue;
        };
        let declared: Vec<PreviewFeature> = PREVIEW_FEATURES
            .iter()
            .copied()
            .filter(|feature| feature.gate_sites().contains(site))
            .collect();
        assert_eq!(declared, consumer, "{site:?}");
    }
}
