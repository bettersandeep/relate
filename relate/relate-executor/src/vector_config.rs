//! The stored vector-index option schema, one home: the key table, the
//! storable-metric narrowing, the dimension bound, the one parse, and
//! the DDL defaults. Split from the similarity kernels (stellar round 3,
//! std-6): the scoring concern lives in [`crate::vector_similarity`],
//! the config admission here. The two entry pipelines that navigate the
//! kind-neutral outer `OPTIONS` (`indexConfig`) live with their exec
//! consumers — the CREATE side in `exec::ddl_options`, the stored
//! read in `exec::vector` — so this root module never imports up into
//! `exec` (LABS-845); they call the one parse and the defaults here,
//! each folding errors onto its own contract.

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_ir::VectorMetric;

/// The storable metric — the two index-config metrics the vector
/// index's scan kernels implement, narrowed from the one metric-name
/// table [`VectorMetric`] owns (the vector *functions* vocabulary) by
/// the one [`TryFrom`] at the parse boundary. A new function variant
/// joins the vocabulary without becoming storable; widening the subset
/// is a compiler-guided edit (this enum, its narrowing, and the
/// exhaustive two-arm dispatch in [`crate::vector_similarity::similarity_values`]).
/// The canonical spelling for the DDL defaults comes back through the
/// total [`From`], so the vocabulary table stays the one authority on
/// names. [`StorableMetric::Cosine`] is the documented default (an
/// absent key — catalogs written before the DDL defaulted it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorableMetric {
    Cosine,
    Euclidean,
}

impl TryFrom<VectorMetric> for StorableMetric {
    type Error = Error;

    /// The one narrowing: an index-config metric, or the typed DDL
    /// rejection (a user-input failure, so Neo4j's `ArgumentError`
    /// class — ADR-0489). The four function-only variants are named,
    /// not catch-alled — a future variant fails to compile here until
    /// it is either admitted or listed as function-only.
    fn try_from(metric: VectorMetric) -> Result<Self> {
        match metric {
            VectorMetric::Cosine => Ok(Self::Cosine),
            VectorMetric::Euclidean => Ok(Self::Euclidean),
            VectorMetric::EuclideanSquared
            | VectorMetric::Manhattan
            | VectorMetric::Dot
            | VectorMetric::Hamming => Err(Error::argument_error("InvalidInputValue")),
        }
    }
}

impl From<StorableMetric> for VectorMetric {
    /// The total widening: every storable metric is a vocabulary metric.
    fn from(metric: StorableMetric) -> Self {
        match metric {
            StorableMetric::Cosine => Self::Cosine,
            StorableMetric::Euclidean => Self::Euclidean,
        }
    }
}

impl StorableMetric {
    /// The canonical stored spelling, from the one vocabulary table.
    fn name(self) -> &'static str {
        VectorMetric::from(self).name()
    }
}

const KEY_DIMENSIONS: &str = "vector.dimensions";
const KEY_SIMILARITY: &str = "vector.similarity_function";
const KEY_QUANTIZATION: &str = "vector.quantization.enabled";
const KEY_QUANTIZATION_TYPE: &str = "vector.quantization.type";
const KEY_HNSW_M: &str = "vector.hnsw.m";
const KEY_HNSW_EF: &str = "vector.hnsw.ef_construction";
const KEY_SEARCH_EXPANSION: &str = "vector.default_search_expansion_factor";

/// The smallest rerank-width multiplier the binary companion uses (ADR-0424,
/// ADR-0801): the stored Neo4j default of 3.0 is lifted to the smallest
/// window whose exact rerank clears the measured recall bar on real
/// embeddings. The 100,000-row table admits 16, but the 1,000,000-row
/// measurement misses the per-query minimum there and at 16, so the floor is
/// the smallest factor both sizes admit, 24. The width sets recall — the
/// default scan reranks the overfetch window and nothing after — so raising
/// `vector.default_search_expansion_factor` above this floor trades scan
/// work for recall.
pub(crate) const COMPANION_MIN_EXPANSION: f64 = 24.0;

/// The largest admitted `vector.default_search_expansion_factor` (ADR-0424).
/// The width is `expansion x limit`, so an unbounded factor turns every search
/// into a full exact rerank (the saturating `f64 as usize` cast reaches
/// `usize::MAX`); the factor is the recall/latency knob, not an exactness
/// switch. A larger value is rejected at the config boundary with the typed
/// DDL error, never silently clamped.
pub(crate) const COMPANION_MAX_EXPANSION: f64 = 1000.0;

/// The quantization type a vector index carries — the closed vocabulary
/// the one parse admits (Neo4j dev: `SCALAR`, `BINARY` and `NONE`,
/// case-insensitive; `INT8` and every other spelling is the typed
/// supported-values rejection, REL8-1062). The sibling of
/// [`StorableMetric`]: narrowed at the same parse boundary, carried typed,
/// so no consumer can hold a value the vocabulary does not contain, and
/// the canonical stored spelling comes back through [`Self::name`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuantizationType {
    Scalar,
    Binary,
    None,
}

impl QuantizationType {
    /// Every member with its spelling — the one vocabulary table
    /// [`from_spelling`](Self::from_spelling) parses, [`name`](Self::name)
    /// renders and [`supported_values`](Self::supported_values) lists, so
    /// a new variant cannot parse without also rendering and advertising
    /// (the [`VectorMetric::ALL`] precedent).
    const ALL: [(&'static str, Self); 3] = [
        ("SCALAR", Self::Scalar),
        ("BINARY", Self::Binary),
        ("NONE", Self::None),
    ];

    /// The canonical (uppercase) stored spelling, from the table's own
    /// row.
    fn name(self) -> &'static str {
        Self::ALL
            .into_iter()
            .find(|(_, member)| *member == self)
            .map(|(spelling, _)| spelling)
            .expect("every QuantizationType is listed in ALL")
    }

    /// The parse of one `vector.quantization.type` value: the
    /// case-insensitive spelling of a member, or `None` for every other
    /// string (INT8 included — the older scalar-quantization name, which
    /// Relate once normalized instead of rejecting).
    fn from_spelling(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|(spelling, _)| spelling.eq_ignore_ascii_case(name))
            .map(|(_, member)| member)
    }

    /// The supported-values list the out-of-vocabulary rejection renders,
    /// derived from [`Self::ALL`] — the vocabulary's one spelling.
    fn supported_values() -> String {
        Self::ALL
            .iter()
            .map(|(spelling, _)| format!("'{spelling}'"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// What one row of [`CONFIG_KEYS`] owns: a value-carrying key's domain
/// parse — the dimension range ([`KeyRule::Dimension`]), the metric name
/// set ([`KeyRule::Metric`]), the quantization vocabulary
/// ([`KeyRule::Quantization`]) or the legacy quantization Bool
/// ([`KeyRule::LegacyQuantization`]) — or an admission-only key's integer
/// leaf ([`KeyRule::Int`], the two HNSW tuning keys, mirroring the ontology
/// validator's `opt_int`). Every other value-carrying key's domain is
/// beyond a shape, so its row carries its own parse. The legacy
/// `vector.quantization.enabled` Bool is not an admission row: its value is
/// kept, not merely admitted, so it carries its own
/// [`KeyRule::LegacyQuantization`] identity.
#[derive(Clone, Copy)]
enum KeyRule {
    Dimension,
    Metric,
    Quantization,
    /// The legacy `vector.quantization.enabled` spelling: a Bool admitted
    /// under its own identity — not a shape-sniffed Bool row — because its
    /// value is kept, to map onto the type when the `.type` row is absent
    /// (true → SCALAR, false → NONE, REL8-1062).
    LegacyQuantization,
    /// `vector.default_search_expansion_factor`: an `INTEGER` or `FLOAT` in
    /// the documented range, kept as the rerank-width multiplier of the
    /// binary companion (ADR-0424).
    Expansion,
    /// An admission-only `INTEGER` (`vector.hnsw.m`,
    /// `vector.hnsw.ef_construction`): a present null or wrong-kind value is
    /// rejected, per the ontology validator's `read_scalar`.
    Int,
}

/// The seven-key allowlist of a stored vector index's `indexConfig`, one
/// table — each row owns its whole policy: the four value-carrying keys'
/// domain parses and the three admission-only keys' leaf shapes. The
/// admission-only rows' stored values have no behavioural effect (the
/// scan ignores them — LABS-708 is admission only), and an absent key
/// stays absent (the pre-LABS-708 stored shape, so defaulting is
/// unchanged). The unknown-key scan and the parse pass in
/// [`parse_config`] both consult this one table; the row order is the
/// check order.
const CONFIG_KEYS: [(&str, KeyRule); 7] = [
    (KEY_DIMENSIONS, KeyRule::Dimension),
    (KEY_SIMILARITY, KeyRule::Metric),
    (KEY_QUANTIZATION, KeyRule::LegacyQuantization),
    (KEY_QUANTIZATION_TYPE, KeyRule::Quantization),
    (KEY_HNSW_M, KeyRule::Int),
    (KEY_HNSW_EF, KeyRule::Int),
    (KEY_SEARCH_EXPANSION, KeyRule::Expansion),
];

/// The DDL bound on `vector.dimensions` and a `vector()` call's dimension,
/// the `usize` image of the one shared [`relate_model::VECTOR_DIMENSION_RANGE`]
/// the parser and the front end consult.
pub(crate) const VECTOR_DIMENSIONS_MIN: usize =
    *relate_model::VECTOR_DIMENSION_RANGE.start() as usize;
pub(crate) const VECTOR_DIMENSIONS_MAX: usize =
    *relate_model::VECTOR_DIMENSION_RANGE.end() as usize;

/// The dimension a `vector.dimensions` leaf or a `vector()` call's
/// dimension argument may carry: within the bound, as a `usize` — the
/// bound and the type travel together, so no caller casts a
/// separately-checked `i64` (stellar round 3, std-5). `None` outside the
/// bound.
pub(crate) fn vector_dimension(value: i64) -> Option<usize> {
    let dimension = usize::try_from(value).ok()?;
    (VECTOR_DIMENSIONS_MIN..=VECTOR_DIMENSIONS_MAX)
        .contains(&dimension)
        .then_some(dimension)
}

/// The parse of a stored vector index's `indexConfig` — the key table
/// stated once, each present key admitted by its own row. The
/// CREATE-side entry (`exec::ddl_options::create_config`) calls this
/// directly (its typed errors are the DDL's user-facing codes, all in
/// Neo4j's `ArgumentError` class — ADR-0489); the stored read
/// (`exec::vector::stored_config`) maps any error onto the drift
/// contract.
pub(crate) fn parse_config(config: &BTreeMap<String, Value>) -> Result<StoredVectorConfig> {
    // The allowlist is the one table: every present key must be one of
    // them — an unknown key wins over any bad value.
    if !config
        .keys()
        .all(|key| CONFIG_KEYS.iter().any(|(name, _)| *name == key.as_str()))
    {
        return Err(Error::argument_error("InvalidInputValue"));
    }
    // One pass over the table, in row order (the check order): the
    // value-carrying rows parse their domains (every user-input failure
    // a typed DDL `ArgumentError`, ADR-0489), the shape rows admit.
    // Absent rows stay absent — the dimension defaults to none, the
    // metric to Cosine.
    let mut dimension = None;
    let mut metric = StorableMetric::Cosine;
    let mut quantization: Option<QuantizationType> = None;
    // The legacy `vector.quantization.enabled` spelling's parsed value —
    // the newer `.type` spelling wins when both are present (the
    // admission of both keys together is unchanged).
    let mut legacy: Option<QuantizationType> = None;
    let mut expansion: Option<f64> = None;
    for (name, rule) in CONFIG_KEYS {
        let Some(value) = config.get(name) else {
            continue;
        };
        match rule {
            KeyRule::Dimension => match value {
                Value::Int(value) => {
                    dimension = Some(
                        vector_dimension(*value)
                            .ok_or_else(|| Error::argument_error("NumberOutOfRange"))?,
                    );
                }
                _ => return Err(Error::argument_error("InvalidInputValue")),
            },
            KeyRule::Metric => match value {
                Value::String(metric_name) => {
                    metric = StorableMetric::try_from(
                        VectorMetric::from_name(metric_name)
                            .ok_or_else(|| Error::argument_error("InvalidInputValue"))?,
                    )?;
                }
                _ => return Err(Error::argument_error("InvalidInputValue")),
            },
            // A wrong-shaped value is rejected here, so no later stage ever
            // fabricates a default over a malformed key; the vocabulary is
            // the closed SCALAR/BINARY/NONE set, case-insensitively
            // (REL8-1062) — INT8 and every other spelling is the typed
            // rejection in the config families' message shape.
            KeyRule::Quantization => match value {
                Value::String(name) => {
                    quantization =
                        Some(QuantizationType::from_spelling(name).ok_or_else(|| {
                            Error::argument_error(format!(
                                "Invalid input for '{KEY_QUANTIZATION_TYPE}': '{name}'. \
                                 Expected one of {}.",
                                QuantizationType::supported_values()
                            ))
                        })?);
                }
                _ => return Err(Error::argument_error("InvalidInputValue")),
            },
            // The legacy Bool is kept, already mapped onto the type it
            // stands for (true → SCALAR, false → NONE) — the vocabulary
            // is never re-encoded as a Bool.
            KeyRule::LegacyQuantization => match value {
                Value::Bool(enabled) => {
                    legacy = Some(if *enabled {
                        QuantizationType::Scalar
                    } else {
                        QuantizationType::None
                    })
                }
                _ => return Err(Error::argument_error("InvalidInputValue")),
            },
            KeyRule::Int => {
                if !matches!(value, Value::Int(_)) {
                    return Err(Error::argument_error("InvalidInputValue"));
                }
            }
            // The factor is a finite positive number within the documented
            // ceiling (the DDL spells it as a float, the ontology validator
            // accepts an integer too): one fallible match rejects a wrong
            // shape, the domain guard rejects a non-finite, non-positive or
            // outsized value with the typed `NumberOutOfRange` error — never
            // a silent clamp or a saturating width (ADR-0424).
            KeyRule::Expansion => {
                let factor = match value {
                    Value::Int(n) => *n as f64,
                    Value::Float(x) => *x,
                    _ => return Err(Error::argument_error("InvalidInputValue")),
                };
                if !factor.is_finite() || factor <= 0.0 || factor > COMPANION_MAX_EXPANSION {
                    return Err(Error::argument_error("NumberOutOfRange"));
                }
                expansion = Some(factor);
            }
        }
    }
    // The type resolves from the `.type` row, else from the legacy
    // `enabled` spelling, else the DDL default (BINARY) — the precedence
    // is explicit and independent of the table's row order.
    let quantization = quantization.or(legacy).unwrap_or(QuantizationType::Binary);
    Ok(StoredVectorConfig {
        dimension,
        metric,
        quantization,
        expansion,
    })
}

/// The stored vector index's parsed options.
#[derive(Debug)]
pub(crate) struct StoredVectorConfig {
    pub dimension: Option<usize>,
    /// The stored metric — the parse's [`TryFrom`] narrowing is the
    /// type, so no consumer can hold a metric the scan kernels would
    /// reject.
    pub metric: StorableMetric,
    /// The quantization type, one of the closed SCALAR/BINARY/NONE
    /// vocabulary the parse admits (an absent key and the legacy
    /// `enabled` spelling resolve into the same vocabulary, REL8-1062) —
    /// carried typed, the [`StorableMetric`] sibling, so no consumer can
    /// hold a value the vocabulary does not contain.
    pub quantization: QuantizationType,
    /// The stored `vector.default_search_expansion_factor`, when present: the
    /// rerank-width multiplier of the binary companion (ADR-0424).
    pub expansion: Option<f64>,
}

/// The stored read's parse — the one vocabulary parse
/// ([`parse_config`]), preceded by the one legacy fold: a build before
/// the closed vocabulary accepted and uppercased any spelling, so a
/// stored `INT8` (the older scalar-quantization name) is already on
/// disk. The CREATE side rejects that spelling; the stored read maps it
/// onto `SCALAR`, its successor, so an index an older build created
/// stays queryable (the rust-review back-compat remedy, REL8-1062).
/// Every other out-of-vocabulary stored value stays the drift the read's
/// contract describes.
pub(crate) fn parse_stored_config(config: &BTreeMap<String, Value>) -> Result<StoredVectorConfig> {
    if matches!(
        config.get(KEY_QUANTIZATION_TYPE),
        Some(Value::String(stored)) if stored.eq_ignore_ascii_case("INT8")
    ) {
        let mut folded = config.clone();
        folded.insert(
            KEY_QUANTIZATION_TYPE.into(),
            Value::String(QuantizationType::Scalar.name().into()),
        );
        return parse_config(&folded);
    }
    parse_config(config)
}

/// The DDL defaults — live Neo4j dev's own (`SHOW INDEXES` on a freshly
/// created vector index, REL8-1062): the HNSW tuning pair, the search
/// expansion factor, the parsed quantization type, and the parsed
/// metric's canonical spelling. The parse established the shapes, so
/// this only inserts; a user-supplied value wins.
/// `vector.quantization.enabled` is still admitted (the older spelling)
/// but is no longer defaulted — the parse maps it onto the type
/// (true → SCALAR, false → NONE) when the `.type` spelling is absent,
/// and Neo4j reports `vector.quantization.type` instead. The parse's
/// result is taken whole, so a future defaulted field is a
/// compiler-guided edit inside this module, not a new positional
/// parameter threaded by each caller.
pub(crate) fn apply_defaults(config: &mut BTreeMap<String, Value>, parsed: &StoredVectorConfig) {
    config.entry(KEY_HNSW_M.into()).or_insert(Value::Int(16));
    config.entry(KEY_HNSW_EF.into()).or_insert(Value::Int(100));
    // The stored spelling is canonical (uppercase) — Neo4j reports `NONE`
    // even when the statement wrote `'none'`.
    config.insert(
        KEY_QUANTIZATION_TYPE.into(),
        Value::String(parsed.quantization.name().into()),
    );
    // The expansion factor's default follows the quantization type: a
    // non-quantized index defaults to 1.0, a scalar-quantized one to
    // 1.5, a binary-quantized one to 3.0 (live Neo4j dev, REL8-1062;
    // 2026.09 reported 2.0 for BINARY — dev's 3.0 is retained as the
    // newer observation). The match is exhaustive over the typed
    // vocabulary — a member added to the enum is a compiler-guided edit
    // here, never a silent default.
    let expansion_default = match parsed.quantization {
        QuantizationType::None => 1.0,
        QuantizationType::Scalar => 1.5,
        QuantizationType::Binary => 3.0,
    };
    config
        .entry(KEY_SEARCH_EXPANSION.into())
        .or_insert(Value::Float(expansion_default));
    // Canonical spelling, present or defaulted: the parse established
    // the String-ness, so the uppercase normalization folds here.
    config.insert(
        KEY_SIMILARITY.into(),
        Value::String(parsed.metric.name().into()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::map;

    /// The option allowlist admits both `vector.quantization` keys — the
    /// SEARCH acceptance suites' Background sets `type: 'none'`
    /// (LABS-708) — together and separately, validates `type` as a
    /// string, and still rejects everything outside the table. The
    /// `.type` vocabulary is closed (SCALAR/BINARY/NONE
    /// case-insensitively, REL8-1062): INT8 and every other spelling is
    /// the typed supported-values rejection.
    #[test]
    fn config_admits_both_quantization_keys() {
        for admitted in [
            map(&[
                (KEY_QUANTIZATION, Value::Bool(false)),
                (KEY_QUANTIZATION_TYPE, Value::String("none".into())),
            ]),
            map(&[(KEY_QUANTIZATION, Value::Bool(true))]),
            map(&[(KEY_QUANTIZATION_TYPE, Value::String("scalar".into()))]),
        ] {
            let parsed = parse_config(&admitted).expect("quantization keys are admitted");
            assert!(matches!(parsed.metric, StorableMetric::Cosine));
        }

        // The vocabulary is closed and case-insensitive: every member of
        // the one table parses from its own spelling and its lowercase
        // form, and INT8 — the old scalar-quantization name Relate once
        // normalized — is rejected with the supported-values list,
        // exactly like any other out-of-vocabulary spelling. Iterating
        // the table (the `VectorMetric::ALL` round-trip precedent) keeps
        // a member added to the enum covered by construction, and the
        // uniqueness check keeps the spellings a bijection.
        let mut spellings: Vec<&str> = QuantizationType::ALL.iter().map(|(s, _)| *s).collect();
        spellings.sort_unstable();
        spellings.dedup();
        assert_eq!(
            spellings.len(),
            QuantizationType::ALL.len(),
            "spellings are unique"
        );
        for (spelling, member) in QuantizationType::ALL {
            for form in [spelling, spelling.to_ascii_lowercase().as_str()] {
                let parsed =
                    parse_config(&map(&[(KEY_QUANTIZATION_TYPE, Value::String(form.into()))]))
                        .expect("an in-vocabulary spelling parses");
                assert_eq!(parsed.quantization, member, "{form:?}");
            }
        }
        for rejected in ["int8", "INT8", "Bogus", ""] {
            let error = parse_config(&map(&[(
                KEY_QUANTIZATION_TYPE,
                Value::String(rejected.into()),
            )]))
            .expect_err("an out-of-vocabulary spelling is rejected");
            assert!(
                format!("{error}").contains(&QuantizationType::supported_values()),
                "{rejected:?} rejection lists the supported values: {error}"
            );
        }

        // Every value-carrying key rejects a wrong-shaped value, not just
        // `type`: `enabled` is a Bool, the two `hnsw` tuning keys are Ints,
        // `type` is a String (the ontology validator's per-key shapes).
        for (key, rejected) in [
            (KEY_QUANTIZATION, Value::String("yes".into())),
            (KEY_HNSW_M, Value::String("16".into())),
            (KEY_HNSW_EF, Value::Float(16.0)),
            (KEY_QUANTIZATION_TYPE, Value::Bool(false)),
            (KEY_QUANTIZATION_TYPE, Value::Int(0)),
            (KEY_QUANTIZATION_TYPE, Value::Null),
        ] {
            let rejected_config = map(&[(key, rejected.clone())]);
            assert!(
                parse_config(&rejected_config).is_err(),
                "{key} rejects {rejected:?}"
            );
        }

        // The table stays closed.
        let unknown = map(&[("vector.unknown", Value::Int(1))]);
        assert!(parse_config(&unknown).is_err(), "unknown key is rejected");
    }

    /// The storable subset is exactly what the one narrowing admits,
    /// asserted over the one `VectorMetric` vocabulary table itself:
    /// every keyword in the table parses exactly when its metric
    /// narrows, and the oracle consults the same `TryFrom` (stellar
    /// round 3, std-2 — no second hardcoded variant list), so a variant
    /// that joins the table is covered by construction and a widened
    /// narrowing propagates without a lockstep edit. The absent key
    /// defaults to Cosine.
    #[test]
    fn the_storable_subset_is_exactly_the_two_index_metrics() {
        for (keyword, metric) in VectorMetric::ALL {
            let config = map(&[(KEY_SIMILARITY, Value::String(keyword.into()))]);
            let parsed = parse_config(&config);
            let storable = StorableMetric::try_from(metric).is_ok();
            assert_eq!(
                parsed.is_ok(),
                storable,
                "{keyword} parses exactly when the narrowing admits it"
            );
            if storable {
                assert_eq!(
                    VectorMetric::from(parsed.expect("is_ok was asserted above").metric),
                    metric,
                    "{keyword} round-trips as its own variant"
                );
            }
        }
        let absent = map(&[(KEY_DIMENSIONS, Value::Int(4))]);
        assert_eq!(
            parse_config(&absent)
                .expect("an absent key defaults")
                .metric,
            StorableMetric::Cosine
        );
    }
}

#[cfg(test)]
mod default_tests {
    use super::*;
    use crate::test_support::map;

    /// The stored read's legacy fold: a stored `INT8` (a spelling an
    /// older build accepted and uppercased) maps onto SCALAR, so an
    /// index an older build created stays queryable, while the CREATE
    /// side's rejection of the same spelling is unchanged (REL8-1062).
    #[test]
    fn stored_int8_folds_onto_scalar() {
        for stored in ["INT8", "int8"] {
            let parsed = parse_stored_config(&map(&[(
                KEY_QUANTIZATION_TYPE,
                Value::String(stored.into()),
            )]))
            .expect("the stored legacy spelling folds onto SCALAR");
            assert_eq!(parsed.quantization, QuantizationType::Scalar);
        }
        // Every other out-of-vocabulary stored spelling stays the drift
        // the read's contract describes.
        assert!(parse_stored_config(&map(&[(
            KEY_QUANTIZATION_TYPE,
            Value::String("Bogus".into()),
        )]))
        .is_err());
    }

    /// Neo4j dev's DDL defaults: the HNSW pair, a 3.0 expansion factor and
    /// the BINARY quantization type; NONE moves the expansion factor to
    /// 1.0, SCALAR to 1.5 (REL8-1062), and the stored spelling is
    /// canonical (uppercase). The legacy `enabled` spelling maps onto the
    /// type when `.type` is absent, and both keys present keep today's
    /// precedence: the `.type` spelling wins.
    #[test]
    fn defaults_match_live_neo4j_and_follow_the_quantization_type() {
        let mut config = map(&[]);
        let parsed = parse_config(&config).expect("an empty config parses");
        assert_eq!(parsed.quantization, QuantizationType::Binary);
        apply_defaults(&mut config, &parsed);
        assert_eq!(config.get(KEY_SEARCH_EXPANSION), Some(&Value::Float(3.0)));
        assert_eq!(
            config.get(KEY_QUANTIZATION_TYPE),
            Some(&Value::String(QuantizationType::Binary.name().into()))
        );
        assert_eq!(config.get(KEY_HNSW_M), Some(&Value::Int(16)));
        assert_eq!(config.get(KEY_HNSW_EF), Some(&Value::Int(100)));

        // The parse canonicalizes the spelling, and the defaults branch on
        // that typed value — never on the raw string a statement wrote.
        let mut none = map(&[(KEY_QUANTIZATION_TYPE, Value::String("none".into()))]);
        let parsed = parse_config(&none).expect("a string quantization type parses");
        assert_eq!(parsed.quantization, QuantizationType::None);
        apply_defaults(&mut none, &parsed);
        assert_eq!(
            none.get(KEY_QUANTIZATION_TYPE),
            Some(&Value::String(QuantizationType::None.name().into()))
        );
        assert_eq!(none.get(KEY_SEARCH_EXPANSION), Some(&Value::Float(1.0)));

        // A scalar-quantized index defaults to the 1.5 expansion factor.
        let mut scalar = map(&[(KEY_QUANTIZATION_TYPE, Value::String("Scalar".into()))]);
        let parsed = parse_config(&scalar).expect("an in-vocabulary type parses");
        assert_eq!(parsed.quantization, QuantizationType::Scalar);
        apply_defaults(&mut scalar, &parsed);
        assert_eq!(scalar.get(KEY_SEARCH_EXPANSION), Some(&Value::Float(1.5)));

        // The legacy `enabled` spelling maps onto the type when `.type` is
        // absent: true → SCALAR, false → NONE (REL8-1062).
        for (enabled, canonical, expansion) in [
            (true, QuantizationType::Scalar, 1.5),
            (false, QuantizationType::None, 1.0),
        ] {
            let mut legacy = map(&[(KEY_QUANTIZATION, Value::Bool(enabled))]);
            let parsed = parse_config(&legacy).expect("the legacy spelling is admitted");
            assert_eq!(parsed.quantization, canonical);
            apply_defaults(&mut legacy, &parsed);
            assert_eq!(
                legacy.get(KEY_QUANTIZATION_TYPE),
                Some(&Value::String(canonical.name().into()))
            );
            assert_eq!(
                legacy.get(KEY_SEARCH_EXPANSION),
                Some(&Value::Float(expansion))
            );
        }

        // Both keys present: the `.type` spelling wins, unchanged.
        let both = map(&[
            (KEY_QUANTIZATION, Value::Bool(false)),
            (KEY_QUANTIZATION_TYPE, Value::String("binary".into())),
        ]);
        let parsed = parse_config(&both).expect("both keys are admitted together");
        assert_eq!(parsed.quantization, QuantizationType::Binary);
    }

    /// The expansion factor is a finite positive number within the documented
    /// ceiling: a zero, negative, non-finite or outsized value is the typed
    /// `NumberOutOfRange` rejection at the parse boundary, never a silent
    /// clamp or a saturating rerank width (ADR-0424).
    #[test]
    fn an_out_of_range_expansion_factor_is_rejected() {
        for bad in [
            Value::Float(0.0),
            Value::Float(-1.0),
            Value::Float(f64::NAN),
            Value::Float(f64::INFINITY),
            Value::Float(COMPANION_MAX_EXPANSION + 1.0),
            Value::Float(1e308),
            Value::Int(i64::MAX),
        ] {
            let error = parse_config(&map(&[(KEY_SEARCH_EXPANSION, bad.clone())]))
                .expect_err("an out-of-domain expansion factor is rejected");
            assert!(
                format!("{error}").contains("NumberOutOfRange"),
                "{bad:?} rejection is typed: {error}"
            );
        }
        for (ok, expected) in [
            (Value::Float(0.5), 0.5),
            (
                Value::Float(COMPANION_MIN_EXPANSION),
                COMPANION_MIN_EXPANSION,
            ),
            (
                Value::Float(COMPANION_MAX_EXPANSION),
                COMPANION_MAX_EXPANSION,
            ),
            (Value::Int(6), 6.0),
        ] {
            let parsed = parse_config(&map(&[(KEY_SEARCH_EXPANSION, ok.clone())]))
                .expect("an in-domain expansion factor is admitted");
            assert_eq!(parsed.expansion, Some(expected), "{ok:?}");
        }
    }

    /// The companion's switch (ADR-0424): on by default, and only an explicit
    /// off spelling turns it off. Unset, empty and unrecognized values keep
    /// the default — the escape hatch is a denial, never an opt-in.
    #[test]
    fn the_companion_is_on_by_default_and_only_an_off_spelling_disables_it() {
        for value in [None, Some(""), Some("on"), Some("1"), Some("true")] {
            assert!(companion_default(value), "{value:?} keeps the default on");
        }
        for value in ["off", "OFF", "0", "false", "False", "no", "no\n"] {
            assert!(
                !companion_default(Some(value)),
                "{value:?} is an off spelling"
            );
        }
        // An unrecognized spelling is not a silent opt-out: the default is on.
        assert!(companion_default(Some("maybe")));
    }

    /// The filter-first switch mirrors the companion's: on by default, and
    /// only an explicit off spelling turns it off (the shared
    /// [`off_spelling`] vocabulary).
    #[test]
    fn filter_first_is_on_by_default_and_only_an_off_spelling_disables_it() {
        for value in [None, Some(""), Some("on"), Some("1"), Some("true")] {
            assert_eq!(
                filter_first_mode(value),
                FilterFirstMode::On,
                "{value:?} keeps the default on"
            );
        }
        for value in ["off", "OFF", "0", "false", "False", "no", "no\n"] {
            assert_eq!(
                filter_first_mode(Some(value)),
                FilterFirstMode::Off,
                "{value:?} is an off spelling"
            );
        }
        assert_eq!(filter_first_mode(Some("maybe")), FilterFirstMode::On);
    }
}

/// The production switch: whether the binary companion (ADR-0424) may serve
/// vector SEARCH. The companion is **on by default** for a BINARY-quantized
/// index (the Neo4j-compatible DDL default): the scan is approximate in
/// recall but every returned score is exact, and the rerank width is floored
/// at the measured recall bar. The diagnostic engine switch
/// `RELATE_VECTOR_COMPANION` is the escape hatch: `off`, `0`, `false` or `no`
/// (case-insensitive) sends every index back to the exact paths; unset, empty
/// and every other value keep the default. Never Cypher syntax; read per
/// search (a cheap environment read). [`companion_eligible`] is the
/// caller-facing form that folds in the `test-hooks` label allow-list.
pub(crate) fn companion_enabled() -> bool {
    companion_default(std::env::var("RELATE_VECTOR_COMPANION").ok().as_deref())
}

/// Whether the companion may serve an index on `labels`: the production
/// switch, with the `test-hooks` label allow-list overriding it — a listed
/// label is served, every other label is pinned to the exact paths, and an
/// empty list restores the switch. Production builds compile the one-argument
/// form to a call to [`companion_enabled`]; no production signature carries
/// the test seam.
#[cfg(feature = "test-hooks")]
pub(crate) fn companion_eligible(labels: &[String]) -> bool {
    let allowed = COMPANION_TEST_LABELS
        .lock()
        .expect("companion test labels poisoned");
    if allowed.is_empty() {
        return companion_enabled();
    }
    labels.iter().any(|l| allowed.contains(l))
}

/// Production: the label allow-list does not exist, so the switch decides.
#[cfg(not(feature = "test-hooks"))]
pub(crate) fn companion_eligible(_labels: &[String]) -> bool {
    companion_enabled()
}

/// The switch's decision for one `RELATE_VECTOR_COMPANION` value: an off
/// spelling disables the companion; an absent, empty or unrecognized value
/// keeps it on (the default). One helper so the vocabulary is testable
/// without touching the process environment.
fn companion_default(value: Option<&str>) -> bool {
    !off_spelling(value)
}

/// The one off-spelling vocabulary every on-by-default engine
/// switch (`RELATE_VECTOR_COMPANION`, `RELATE_VECTOR_FILTER_FIRST`,
/// `RELATE_INDEX_DISTINCT_COUNT`) reads: `off`, `0`, `false` or `no`,
/// case-insensitive, whitespace tolerated. An absent, empty or unrecognized
/// value is not a denial — the escape hatches are denials, never opt-ins.
pub(crate) fn off_spelling(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no"
        )
    })
}

/// The filter-first switch's modes: on (the default) or off. The parse is
/// deliberately a typed mode, not a bool, so a later memory-for-speed
/// value (one that also builds postings for the index's `WITH`
/// properties) adds a variant here instead of a second variable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FilterFirstMode {
    On,
    Off,
}

/// The production switch: whether the filter-first exact vector scan (the
/// search-filter pre-filter fused into the exact pool pass) may engage.
/// **On by default**: the path is result-identical to score-first and the
/// engagement rule is internal. The diagnostic engine switch
/// `RELATE_VECTOR_FILTER_FIRST` is the escape hatch: `off`, `0`, `false`
/// or `no` (case-insensitive) sends every filtered search back to
/// score-first; unset, empty and every other value keep the default (the
/// [`companion_enabled`] policy, one shared off-spelling vocabulary).
/// Never Cypher syntax; read per search (a cheap environment read).
/// [`filter_first_eligible`] is the caller-facing form that folds in the
/// `test-hooks` label deny-list behind its own signature.
pub(crate) fn filter_first_enabled() -> bool {
    filter_first_mode(std::env::var("RELATE_VECTOR_FILTER_FIRST").ok().as_deref())
        == FilterFirstMode::On
}

/// The switch's decision for one `RELATE_VECTOR_FILTER_FIRST` value: an
/// off spelling disables filter-first; an absent, empty or unrecognized
/// value keeps it on (the default). One helper so the vocabulary is
/// testable without touching the process environment.
fn filter_first_mode(value: Option<&str>) -> FilterFirstMode {
    if off_spelling(value) {
        FilterFirstMode::Off
    } else {
        FilterFirstMode::On
    }
}

/// Whether filter-first may engage for an index on `labels`: the
/// production switch, with the `test-hooks` label deny-list overriding it
/// — a listed label is pinned to the score-first arm (the differential
/// suites' in-process oracle), every other label follows the switch, and
/// an empty list is the switch alone. Production builds compile the
/// one-argument form to a call to [`filter_first_enabled`]; no production
/// signature carries the test seam.
#[cfg(feature = "test-hooks")]
pub(crate) fn filter_first_eligible(labels: &[String]) -> bool {
    let denied = FILTER_FIRST_DENIED_LABELS
        .lock()
        .expect("filter-first test labels poisoned");
    filter_first_enabled() && !labels.iter().any(|l| denied.contains(l))
}

/// Production: the deny-list does not exist, so the switch decides.
#[cfg(not(feature = "test-hooks"))]
pub(crate) fn filter_first_eligible(_labels: &[String]) -> bool {
    filter_first_enabled()
}

#[cfg(feature = "test-hooks")]
static FILTER_FIRST_DENIED_LABELS: std::sync::Mutex<Vec<String>> =
    std::sync::Mutex::new(Vec::new());

/// Deny filter-first engagement for the vector indexes on `labels`,
/// forcing their score-first arm (an empty list restores the default):
/// a test seam behind the off-by-default `test-hooks` feature, the
/// in-process score-first oracle the differential suites read. The facade
/// answers queries on a spawned worker thread, so the list is
/// process-wide; label-keyed, so concurrently running tests over other
/// labels are unaffected.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_vector_filter_first_denied_labels_for_tests(labels: &[&str]) {
    *FILTER_FIRST_DENIED_LABELS
        .lock()
        .expect("filter-first test labels poisoned") =
        labels.iter().map(|l| (*l).to_string()).collect();
}

#[cfg(feature = "test-hooks")]
static COMPANION_TEST_LABELS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Enable the companion for the vector indexes on `labels` only, replacing
/// the environment switch (an empty list restores it): a test seam behind the
/// off-by-default `test-hooks` feature. The facade answers queries on a
/// spawned worker thread, so the list is process-wide.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_vector_companion_labels_for_tests(labels: &[&str]) {
    *COMPANION_TEST_LABELS
        .lock()
        .expect("companion test labels poisoned") =
        labels.iter().map(|l| (*l).to_string()).collect();
}
