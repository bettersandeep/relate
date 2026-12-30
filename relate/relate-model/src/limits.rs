//! The one table of implementation limits (ADR-0996).
//!
//! Every limit's number is written here and nowhere else: the crate that
//! enforces a limit reads its constant from this module, and the public
//! constants other crates already export are aliases of these. A row also
//! carries what the generated documents and the drift tests need: a stable
//! name, a class, the unit, the refusal it raises today, one sentence of
//! behaviour, and whether the limit is enforced (a fixed value) or planned.

/// What kind of limit a row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitClass {
    /// A limit a query author can reach, published in the documents.
    Language,
    /// A fixed engine constant bounding memory, input size or work,
    /// published beside the language limits.
    Resource,
    /// An engine-internal guard, listed for completeness, not published.
    Internal,
}

/// The unit a limit's value is counted in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Bytes of text.
    Bytes,
    /// Levels of nesting.
    Levels,
    /// Relationship hops.
    Hops,
    /// Decimal digits.
    Digits,
    /// Clauses in one query.
    Clauses,
    /// Elements of a container, or labels or properties of an element.
    Elements,
    /// Characters of a string.
    Characters,
    /// Evaluation passes in one statement.
    Passes,
}

/// A surface whose effective value of a limit differs from the row's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// The Python binding.
    Python,
    /// The Bolt server.
    Bolt,
}

/// The value of a limit; only a fixed value is enforced today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitValue {
    /// A fixed number, counted in the row's unit: enforced.
    Fixed(u64),
    /// Planned: bounded by the statement memory meter's byte cap
    /// (ADR-0969), not by a count of its own; no second counter exists.
    Meter,
    /// Planned: no bound exists yet.
    Unset,
}

/// Whether a refusal is raised while compiling or while running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalStage {
    /// Before any work: the statement is rejected.
    Compile,
    /// While the statement runs.
    Runtime,
}

/// The classification a limit's refusal carries today, recorded so a drift
/// test fails when the code and the table disagree. A later decision that
/// changes the wire changes this field with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal {
    /// The GQLSTATUS the refusal carries today.
    pub gql_status: &'static str,
    /// The stage the refusal is raised in today.
    pub stage: RefusalStage,
}

/// One row of the table.
#[derive(Debug, Clone, Copy)]
pub struct Limit {
    /// The row's identifier.
    pub id: LimitId,
    /// The stable kebab-case name, also the documentation anchor.
    pub name: &'static str,
    /// Language, resource or internal.
    pub class: LimitClass,
    /// The limit's value, in [`Limit::unit`].
    pub value: LimitValue,
    /// What `value` counts.
    pub unit: Unit,
    /// How a refusal is classified today; `None` where the limit is not a
    /// statement-level refusal (a configuration ceiling, a planned limit).
    pub refusal: Option<Refusal>,
    /// The flag or environment variable that changes the value, if any.
    pub knob: Option<&'static str>,
    /// Surfaces whose effective value differs: the row that states it.
    pub surface_values: &'static [(Surface, LimitId)],
    /// One sentence of behaviour, values excluded.
    pub doc: &'static str,
}

impl Limit {
    /// Whether the limit is enforced today: it carries a fixed value.
    pub const fn is_enforced(&self) -> bool {
        matches!(self.value, LimitValue::Fixed(_))
    }
}

/// Query text accepted by the parser (ADR-0257), in bytes: 4 MiB.
pub const QUERY_TEXT_BYTES: u64 = 4 * 1024 * 1024;
/// Static nesting depth the parser and the front accept (ADR-0257).
pub const NESTING_DEPTH: u32 = 500;
/// Value container nesting depth (ADR-0462).
pub const VALUE_DEPTH: u32 = 500;
/// Hops an explicit traversal bound may ask for by default (ADR-0466).
pub const TRAVERSAL_DEPTH: u32 = 500;
/// The largest traversal depth an open accepts (ADR-0843).
pub const TRAVERSAL_DEPTH_CEILING: u32 = 10_000;
/// Decimal digits of a seconds fraction: the nanosecond resolution.
pub const FRACTIONAL_SECONDS_DIGITS: u32 = 9;
/// Nesting of a temporal format pattern's optional sections.
pub const TEMPORAL_PATTERN_NESTING: u32 = 500;
/// Depth of a graph type's inheritance chain.
pub const INHERITANCE_DEPTH: u32 = 500;
/// Parenthesis nesting of a fulltext query (ADR-0927).
pub const FULLTEXT_GROUP_DEPTH: u32 = 64;
/// Clauses in one fulltext query (ADR-0578, ADR-0805).
pub const FULLTEXT_QUERY_CLAUSES: u32 = 1024;
/// Bytes the Bolt server reads and discards from a client after refusing an
/// oversize message, before it closes (ADR-1039): twice the 16 MiB wire cap.
pub const BOLT_OVERSIZE_DRAIN_BYTES: u64 = 32 * 1024 * 1024;
/// Versions the Bolt manifest handshake may offer (ADR-1018): the count
/// VarInt's cap, which bounds the pre-auth reply before any allocation.
pub const BOLT_MANIFEST_ENTRIES: u64 = 16;
/// Bytes of the longest Bolt manifest VarInt (ADR-1018): a u64 needs ten
/// seven-bit groups, so an eleventh byte fails the handshake.
pub const BOLT_MANIFEST_VARINT_BYTES: u64 = 10;
/// Bytes of the whole pre-auth Bolt manifest exchange (ADR-1018): the marker
/// echo, the count, four bytes per offered version, the capability mask,
/// and the client's four-byte choice and capability mask.
pub const BOLT_MANIFEST_BYTES: u64 = 4
    + BOLT_MANIFEST_VARINT_BYTES
    + BOLT_MANIFEST_ENTRIES * 4
    + BOLT_MANIFEST_VARINT_BYTES
    + 4
    + BOLT_MANIFEST_VARINT_BYTES;
/// Bytes the Bolt WebSocket server reads and discards after refusing an
/// over-cap upgrade request, before it closes (ADR-1018): one mebibyte.
pub const BOLT_UPGRADE_REJECT_DRAIN_BYTES: u64 = 1_048_576;
/// Nesting of a property value the storage codec reads and writes.
pub const STORAGE_VALUE_DEPTH: u32 = 256;
/// Depth of a plan wire document the converter walks.
pub const PLAN_WIRE_DEPTH: u32 = 1_000;
/// Nested-evaluation passes one statement may spend (ADR-0395, ADR-0670).
pub const NESTED_EVALUATION_PASSES: u64 = 1_000_000;
/// The default per-allocation expression cap, in bytes (ADR-0463).
pub const EXPRESSION_BUDGET_BYTES: u64 = 256 << 20;
/// The default per-file `LOAD CSV` byte limit (ADR-0081): 8 MiB.
pub const LOAD_CSV_MAX_BYTES: u64 = 8_388_608;
/// The largest range-index key an index page stores, in bytes.
pub const INDEX_KEY_BYTES: u64 = 8175;
/// The widest `bar()` result, in characters.
pub const BAR_WIDTH: u64 = 1024;
/// Largest ontology tool search query accepted by MCP and CLI, in bytes.
pub const TOOL_SEARCH_QUERY_BYTES: usize = 4096;
/// Largest `--args -` JSON object read from stdin by `relate tool run`, in bytes: 16 MiB.
pub const TOOL_STDIN_ARGS_BYTES: u64 = 16 * 1024 * 1024;

const COMPILE_42N06: Option<Refusal> = Some(Refusal {
    gql_status: "42N06",
    stage: RefusalStage::Compile,
});
const RUNTIME_42000: Option<Refusal> = Some(Refusal {
    gql_status: "42000",
    stage: RefusalStage::Runtime,
});
const RUNTIME_22G03: Option<Refusal> = Some(Refusal {
    gql_status: "22G03",
    stage: RefusalStage::Runtime,
});

/// Declares the closed [`LimitId`] enumeration, its `ALL` list and the
/// [`LIMITS`] rows from one list, so a limit cannot exist without its row
/// and the two cannot fall out of step: the discriminant is the row index.
macro_rules! limits {
    ($($variant:ident {
        name: $name:literal,
        class: $class:ident,
        value: $value:expr,
        unit: $unit:ident,
        refusal: $refusal:expr,
        knob: $knob:expr,
        surfaces: $surfaces:expr,
        doc: $doc:literal,
    }),* $(,)?) => {
        /// One variant per implementation limit.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum LimitId {
            $($variant,)*
        }

        impl LimitId {
            /// Every limit, declaration order.
            pub const ALL: &'static [LimitId] = &[$(LimitId::$variant),*];
        }

        /// Every limit, in [`LimitId::ALL`] order.
        pub static LIMITS: &[Limit] = &[$(Limit {
            id: LimitId::$variant,
            name: $name,
            class: LimitClass::$class,
            value: $value,
            unit: Unit::$unit,
            refusal: $refusal,
            knob: $knob,
            surface_values: $surfaces,
            doc: $doc,
        }),*];
    };
}

limits! {
    QueryTextBytes {
        name: "query-text-bytes",
        class: Language,
        value: LimitValue::Fixed(QUERY_TEXT_BYTES),
        unit: Bytes,
        refusal: COMPILE_42N06,
        knob: None,
        surfaces: &[],
        doc: "Largest query text the parser reads, checked before lexing.",
    },
    NestingDepth {
        name: "nesting-depth",
        class: Language,
        value: LimitValue::Fixed(NESTING_DEPTH as u64),
        unit: Levels,
        refusal: COMPILE_42N06,
        knob: None,
        surfaces: &[],
        doc: "Deepest expression or statement nesting the parser and the front accept.",
    },
    ValueDepth {
        name: "value-depth",
        class: Language,
        value: LimitValue::Fixed(VALUE_DEPTH as u64),
        unit: Levels,
        refusal: RUNTIME_42000,
        knob: None,
        surfaces: &[],
        doc: "Deepest list or map nesting a value may reach, on every surface: the Rust API, Bolt and Python read this one row.",
    },
    TraversalDepth {
        name: "traversal-depth",
        class: Language,
        value: LimitValue::Fixed(TRAVERSAL_DEPTH as u64),
        unit: Hops,
        refusal: COMPILE_42N06,
        knob: Some("--max-traversal-depth / RELATE_MAX_TRAVERSAL_DEPTH"),
        surfaces: &[],
        doc: "Largest explicit path-quantifier upper bound accepted by default.",
    },
    TraversalDepthCeiling {
        name: "traversal-depth-ceiling",
        class: Language,
        value: LimitValue::Fixed(TRAVERSAL_DEPTH_CEILING as u64),
        unit: Hops,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Largest path-quantifier upper bound an open may be configured to accept.",
    },
    FractionalSecondsDigits {
        name: "fractional-seconds-digits",
        class: Language,
        value: LimitValue::Fixed(FRACTIONAL_SECONDS_DIGITS as u64),
        unit: Digits,
        refusal: RUNTIME_22G03,
        knob: None,
        surfaces: &[],
        doc: "Most digits a temporal seconds fraction may carry.",
    },
    TemporalPatternNesting {
        name: "temporal-pattern-nesting",
        class: Internal,
        value: LimitValue::Fixed(TEMPORAL_PATTERN_NESTING as u64),
        unit: Levels,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Deepest nesting of optional sections in a temporal format pattern.",
    },
    InheritanceDepth {
        name: "graph-type-inheritance-depth",
        class: Internal,
        value: LimitValue::Fixed(INHERITANCE_DEPTH as u64),
        unit: Levels,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Longest inheritance chain a graph type may declare.",
    },
    FulltextGroupDepth {
        name: "fulltext-group-depth",
        class: Language,
        value: LimitValue::Fixed(FULLTEXT_GROUP_DEPTH as u64),
        unit: Levels,
        refusal: COMPILE_42N06,
        knob: None,
        surfaces: &[],
        doc: "Deepest parenthesis nesting in a fulltext query.",
    },
    FulltextQueryClauses {
        name: "fulltext-query-clauses",
        class: Language,
        value: LimitValue::Fixed(FULLTEXT_QUERY_CLAUSES as u64),
        unit: Clauses,
        refusal: COMPILE_42N06,
        knob: None,
        surfaces: &[],
        doc: "Most clauses one fulltext query may carry.",
    },
    BoltOversizeDrainBytes {
        name: "bolt-oversize-drain-bytes",
        class: Resource,
        value: LimitValue::Fixed(BOLT_OVERSIZE_DRAIN_BYTES),
        unit: Bytes,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Most client bytes the Bolt server discards after refusing an oversize message, before it closes the connection.",
    },
    BoltManifestEntries {
        name: "bolt-manifest-entries",
        class: Resource,
        value: LimitValue::Fixed(BOLT_MANIFEST_ENTRIES),
        unit: Elements,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Most versions the Bolt manifest handshake offers, before the connection is authenticated.",
    },
    BoltManifestVarintBytes {
        name: "bolt-manifest-varint-bytes",
        class: Internal,
        value: LimitValue::Fixed(BOLT_MANIFEST_VARINT_BYTES),
        unit: Bytes,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Longest VarInt the Bolt manifest handshake accepts.",
    },
    BoltManifestBytes {
        name: "bolt-manifest-bytes",
        class: Resource,
        value: LimitValue::Fixed(BOLT_MANIFEST_BYTES),
        unit: Bytes,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Most bytes the pre-auth Bolt manifest exchange reads or writes before the connection closes.",
    },
    BoltUpgradeRejectDrainBytes {
        name: "bolt-upgrade-reject-drain-bytes",
        class: Resource,
        value: LimitValue::Fixed(BOLT_UPGRADE_REJECT_DRAIN_BYTES),
        unit: Bytes,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Most client bytes the Bolt WebSocket server discards after refusing an over-cap upgrade request, before it closes the connection.",
    },
    StorageValueDepth {
        name: "storage-value-depth",
        class: Internal,
        value: LimitValue::Fixed(STORAGE_VALUE_DEPTH as u64),
        unit: Levels,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Deepest property nesting the storage codec reads and writes.",
    },
    PlanWireDepth {
        name: "plan-wire-depth",
        class: Internal,
        value: LimitValue::Fixed(PLAN_WIRE_DEPTH as u64),
        unit: Levels,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Deepest plan wire document the converter walks.",
    },
    NestedEvaluationPasses {
        name: "nested-evaluation-passes",
        class: Resource,
        value: LimitValue::Fixed(NESTED_EVALUATION_PASSES),
        unit: Passes,
        refusal: RUNTIME_42000,
        knob: None,
        surfaces: &[],
        doc: "Nested-evaluation passes one statement may spend.",
    },
    ExpressionBudgetBytes {
        name: "expression-budget-bytes",
        class: Resource,
        value: LimitValue::Fixed(EXPRESSION_BUDGET_BYTES),
        unit: Bytes,
        refusal: None,
        knob: Some("RELATE_EXPRESSION_MEMORY_LIMIT"),
        surfaces: &[],
        doc: "Default cap on one expression allocation; a configured value replaces it.",
    },
    LoadCsvMaxBytes {
        name: "load-csv-max-bytes",
        class: Resource,
        value: LimitValue::Fixed(LOAD_CSV_MAX_BYTES),
        unit: Bytes,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Default per-file byte limit of LOAD CSV.",
    },
    IndexKeyBytes {
        name: "index-key-bytes",
        class: Internal,
        value: LimitValue::Fixed(INDEX_KEY_BYTES),
        unit: Bytes,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Largest range-index key an index page stores.",
    },
    BarWidth {
        name: "bar-width",
        class: Internal,
        value: LimitValue::Fixed(BAR_WIDTH),
        unit: Characters,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Widest result the bar() function builds.",
    },
    LabelsPerNode {
        name: "labels-per-node",
        class: Language,
        value: LimitValue::Unset,
        unit: Elements,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Labels one node may carry; not enforced.",
    },
    PropertiesPerElement {
        name: "properties-per-element",
        class: Language,
        value: LimitValue::Unset,
        unit: Elements,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Properties one node or relationship may carry; not enforced.",
    },
    StringLength {
        name: "string-length",
        class: Language,
        value: LimitValue::Unset,
        unit: Characters,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Characters one string may hold; bounded only by the expression allocation cap.",
    },
    ListSize {
        name: "list-size",
        class: Language,
        value: LimitValue::Meter,
        unit: Elements,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Elements one list may hold; bounded by the statement memory meter once it lands.",
    },
    RecordSize {
        name: "record-size",
        class: Language,
        value: LimitValue::Meter,
        unit: Elements,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Fields one record or map may hold; bounded by the statement memory meter once it lands.",
    },
    PathSize {
        name: "path-size",
        class: Language,
        value: LimitValue::Meter,
        unit: Elements,
        refusal: None,
        knob: None,
        surfaces: &[],
        doc: "Elements one path may hold; bounded by the statement memory meter once it lands.",
    },
}

const _: () = assert!(TRAVERSAL_DEPTH <= TRAVERSAL_DEPTH_CEILING);

impl LimitId {
    /// The row for this limit.
    pub const fn row(self) -> &'static Limit {
        &LIMITS[self as usize]
    }

    /// The stable kebab-case name, also the documentation anchor.
    pub const fn name(self) -> &'static str {
        self.row().name
    }

    /// The limit with this stable name, if any.
    pub fn from_name(name: &str) -> Option<LimitId> {
        LIMITS.iter().find(|row| row.name == name).map(|row| row.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rows_follow_the_identifier_order() {
        assert_eq!(LIMITS.len(), LimitId::ALL.len());
        for (row, id) in LIMITS.iter().zip(LimitId::ALL) {
            assert_eq!(row.id, *id);
            assert_eq!(
                id.row().id,
                *id,
                "the row of {} is not at its index",
                row.name
            );
        }
    }

    #[test]
    fn names_are_unique_kebab_case_and_round_trip() {
        let mut seen = std::collections::HashSet::new();
        for id in LimitId::ALL {
            let name = id.name();
            assert!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "{name} is not kebab-case"
            );
            assert!(seen.insert(name), "{name} is declared twice");
            assert_eq!(LimitId::from_name(name), Some(*id));
        }
        assert_eq!(LimitId::from_name("no-such-limit"), None);
    }

    #[test]
    fn every_row_is_consistent_and_states_one_sentence_of_behaviour() {
        for row in LIMITS {
            assert!(row.doc.ends_with('.'), "{}", row.name);
            if let LimitValue::Fixed(n) = row.value {
                assert!(n > 0, "{}", row.name);
            } else {
                assert!(row.refusal.is_none() && !row.is_enforced(), "{}", row.name);
            }
        }
    }

    #[test]
    fn a_surface_override_names_a_fixed_row_below_the_limit() {
        for row in LIMITS {
            let LimitValue::Fixed(base) = row.value else {
                continue;
            };
            for (_, over) in row.surface_values {
                let LimitValue::Fixed(n) = over.row().value else {
                    panic!("{} names a row with no fixed value", row.name)
                };
                assert!(n < base, "{}: the override must be tighter", row.name);
            }
        }
    }
}
