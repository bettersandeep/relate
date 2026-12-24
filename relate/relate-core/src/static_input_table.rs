//! The statically-typed argument signature table: the row model
//! (`StaticInputSignature`, `StaticInputSlot`, `ListAdmission`), the
//! slot constants and the rows themselves, beside its decision
//! readers — builtin-signature positions ([`static_input_rejection`]),
//! `PATH [ ... ]` element positions ([`static_path_element_rejection`],
//! ADR-0872) and the list-argument `coll.*` functions
//! ([`static_list_argument_rejection`], ADR-0881) — a private sibling of [`crate::static_input_types`] (the
//! kind vocabulary the rows judge), which re-exports this module's public
//! surface through its one public path. Every builtin row is live-verified
//! (Neo4j 2026.10.1): a row joins on probe evidence, never by derivation
//! from the catalogue's declared parameter types (`reverse`, declared
//! `STRING | LIST<ANY>`, answers only at runtime).

use super::static_input_types::StaticArgKind;
use crate::temporal::TemporalKind;

/// How a statically-known LIST argument is judged against a slot —
/// private beside the table that constructs it: the row type is the
/// table's own vocabulary, read only through [`slot_rejection`] by
/// [`static_input_rejection`] and [`static_path_element_rejection`], and
/// never parts the module's public surface (the one-public-path rule).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ListAdmission {
    /// By [`StaticArgKind::admitted_by`] membership alone — a `List` row
    /// in `accepts` admits every list, whatever its elements.
    Plain,
    /// A list admits only when its elements are uniformly `of` (live's
    /// `split()` delimiter: `STRING | LIST<STRING>`); a uniform other
    /// element kind is the compile-time rejection; unknown or
    /// heterogeneous elements defer to the runtime.
    ElementsOf(&'static StaticArgKind),
    /// A list argument always defers to the runtime — the reference
    /// engine's `toInteger()`/`toBoolean()` hole: a list literal answers
    /// only per row (live: `toInteger([1])` is the runtime `TypeError`)
    /// while every other refused kind rejects during semantic analysis.
    Defer,
}

/// One argument position's compile-time rule: the kinds a statically-known
/// argument may carry, live's expected-type phrase for the mismatch
/// sentence, and the list-argument policy — the table's own row type,
/// private beside it.
pub(crate) struct StaticInputSlot {
    accepts: &'static [StaticArgKind],
    pub(crate) expected: &'static str,
    lists: ListAdmission,
}

/// One builtin's statically-typed argument positions. The public facts
/// are the ones the executor registry's drift test reads: the name and
/// the judged-argument-count bounds. `min_args`/`max_args` are the
/// argument counts the reference engine type-checks — a count outside
/// the range is the arity rule's rejection, which live reports before
/// any argument type (`bTrim(1, 2, 3)` is "Too many parameters"), so
/// the table judges nothing there. `slots` is the module's own: the
/// positions' rules, read only by [`static_input_rejection`].
pub struct StaticInputSignature {
    /// The lookup key: the lower-case call name (the
    /// [`crate::builtin_returns_list`] convention).
    pub name: &'static str,
    pub min_args: usize,
    pub max_args: usize,
    slots: &'static [StaticInputSlot],
}

impl StaticInputSignature {
    /// Whether a call with `count` arguments is this table's to judge.
    pub fn judges_count(&self, count: usize) -> bool {
        (self.min_args..=self.max_args).contains(&count)
    }
}

pub(crate) const STRING_SLOT: StaticInputSlot = StaticInputSlot {
    accepts: &[StaticArgKind::String, StaticArgKind::Null],
    expected: "String",
    lists: ListAdmission::Plain,
};

pub(crate) const INTEGER_SLOT: StaticInputSlot = StaticInputSlot {
    accepts: &[StaticArgKind::Integer, StaticArgKind::Null],
    expected: "Integer",
    lists: ListAdmission::Plain,
};

/// The statically-typed argument signatures, keyed by canonical lower-case
/// name. Every row is live-verified (Neo4j 2026.10.1, probes pinned in the
/// front-end tests): the `expected` phrases are live's own spellings.
/// Alias spellings in `relate-front`'s `FUNCTION_ALIASES` (`stdev_samp`,
/// `stddev_samp`, `stdev_pop`, `stddev_pop`, `percentile_cont`,
/// `percentile_disc`, …) canonicalize before lookup in the front end and
/// lower to their canonical display names before reaching the planner, so
/// they never duplicate rows here.
/// Private beside its two named readers ([`static_input_signature`],
/// [`static_input_signatures`]) — the table has one public path.
const STATIC_INPUT_SIGNATURES: &[StaticInputSignature] = &[
    unary("char_length", &[STRING_SLOT]),
    unary("character_length", &[STRING_SLOT]),
    unary("lower", &[STRING_SLOT]),
    unary("tolower", &[STRING_SLOT]),
    unary("toupper", &[STRING_SLOT]),
    unary("upper", &[STRING_SLOT]),
    // `trim([[LEADING | TRAILING | BOTH] [trimCharacter] FROM] input)` in
    // every positional spelling: live type-checks each present position as
    // STRING (`trim(1, 'x', 'y')`, `trim('both', 1, 'y')`,
    // `trim('both', 'x', 1)`, `trim(1, 2)`).
    StaticInputSignature {
        name: "trim",
        min_args: 1,
        max_args: 3,
        slots: &[STRING_SLOT, STRING_SLOT, STRING_SLOT],
    },
    StaticInputSignature {
        name: "ltrim",
        min_args: 1,
        max_args: 2,
        slots: &[STRING_SLOT, STRING_SLOT],
    },
    StaticInputSignature {
        name: "rtrim",
        min_args: 1,
        max_args: 2,
        slots: &[STRING_SLOT, STRING_SLOT],
    },
    StaticInputSignature {
        name: "btrim",
        min_args: 1,
        max_args: 2,
        slots: &[STRING_SLOT, STRING_SLOT],
    },
    // The normal-form keyword argument is a value-domain rule live answers
    // with its own sentence (`Invalid normal form, expected NFC, NFD,
    // NFKC, NFKD`), never a type mismatch — only the input position is
    // this table's.
    StaticInputSignature {
        name: "normalize",
        min_args: 1,
        max_args: 2,
        slots: &[STRING_SLOT],
    },
    StaticInputSignature {
        name: "split",
        min_args: 2,
        max_args: 2,
        slots: &[
            STRING_SLOT,
            StaticInputSlot {
                accepts: &[StaticArgKind::String, StaticArgKind::Null],
                expected: "String or List<String>",
                lists: ListAdmission::ElementsOf(&StaticArgKind::String),
            },
        ],
    },
    StaticInputSignature {
        name: "left",
        min_args: 2,
        max_args: 2,
        slots: &[STRING_SLOT, INTEGER_SLOT],
    },
    StaticInputSignature {
        name: "right",
        min_args: 2,
        max_args: 2,
        slots: &[STRING_SLOT, INTEGER_SLOT],
    },
    StaticInputSignature {
        name: "substring",
        min_args: 2,
        max_args: 3,
        slots: &[STRING_SLOT, INTEGER_SLOT, INTEGER_SLOT],
    },
    // The limit position is deliberately absent: the corpus pins the
    // runtime `TypeError` for a wrong-typed limit (`replace(…, '3')`),
    // a recorded deviation from live's compile-time answer.
    StaticInputSignature {
        name: "replace",
        min_args: 3,
        max_args: 4,
        slots: &[STRING_SLOT, STRING_SLOT, STRING_SLOT],
    },
    StaticInputSignature {
        name: "size",
        min_args: 1,
        max_args: 1,
        slots: &[StaticInputSlot {
            accepts: &[
                StaticArgKind::String,
                StaticArgKind::List(None),
                StaticArgKind::Vector,
                StaticArgKind::Null,
            ],
            expected: "String, Vector or List<T>",
            lists: ListAdmission::Plain,
        }],
    },
    unary("abs", &[NUMBER_SLOT]),
    unary("sign", &[NUMBER_SLOT]),
    // An INTEGER admits (subsumption: live answers `sqrt(4)` = 2.0), but
    // the sentence names the declared parameter (`expected Float`).
    unary("sqrt", &[FLOAT_SLOT]),
    unary("ceil", &[FLOAT_SLOT]),
    unary("floor", &[FLOAT_SLOT]),
    // Live types all three positions: the precision as a number (a FLOAT
    // admits — `round(1.5, 1.5)` answers), the mode as a STRING; the
    // precision's range and the mode's spelling stay value-domain rules
    // answered at runtime.
    StaticInputSignature {
        name: "round",
        min_args: 1,
        max_args: 3,
        slots: &[
            FLOAT_SLOT,
            numeric_slot("Float, Integer or Number"),
            STRING_SLOT,
        ],
    },
    unary("ceiling", &[FLOAT_SLOT]),
    unary("exp", &[FLOAT_SLOT]),
    unary("log", &[FLOAT_SLOT]),
    unary("log10", &[FLOAT_SLOT]),
    unary("ln", &[FLOAT_SLOT]),
    unary("sin", &[FLOAT_SLOT]),
    unary("cos", &[FLOAT_SLOT]),
    unary("tan", &[FLOAT_SLOT]),
    unary("cot", &[FLOAT_SLOT]),
    unary("asin", &[FLOAT_SLOT]),
    unary("acos", &[FLOAT_SLOT]),
    unary("atan", &[FLOAT_SLOT]),
    unary("sinh", &[FLOAT_SLOT]),
    unary("cosh", &[FLOAT_SLOT]),
    unary("tanh", &[FLOAT_SLOT]),
    unary("coth", &[FLOAT_SLOT]),
    unary("haversin", &[FLOAT_SLOT]),
    unary("degrees", &[FLOAT_SLOT]),
    unary("radians", &[FLOAT_SLOT]),
    StaticInputSignature {
        name: "atan2",
        min_args: 2,
        max_args: 2,
        slots: &[FLOAT_SLOT, FLOAT_SLOT],
    },
    unary("isnan", &[NUMBER_SLOT]),
    // The aggregates type their input like any call, whatever the row
    // count (live: `UNWIND [] AS u RETURN sum('a')` is refused).
    unary("sum", &[NUMBER_OR_DURATION_SLOT]),
    unary("avg", &[NUMBER_OR_DURATION_SLOT]),
    unary("stdev", &[FLOAT_SLOT]),
    unary("stdevp", &[FLOAT_SLOT]),
    // Only the input position: the percentile position keeps the
    // planner's own plan-time check and sentence.
    StaticInputSignature {
        name: "percentilecont",
        min_args: 2,
        max_args: 2,
        slots: &[FLOAT_SLOT],
    },
    StaticInputSignature {
        name: "percentiledisc",
        min_args: 2,
        max_args: 2,
        slots: &[NUMBER_SLOT],
    },
    unary("head", &[LIST_SLOT]),
    unary("tail", &[LIST_SLOT]),
    unary("last", &[LIST_SLOT]),
    // A node is the scope pass's own sentence (`type() can only be
    // applied to relationships, not nodes`), which runs first; every
    // other statically-known non-relationship kind is this row's.
    unary("type", &[RELATIONSHIP_SLOT]),
    unary("labels", &[NODE_SLOT]),
    unary("startnode", &[RELATIONSHIP_SLOT]),
    unary("endnode", &[RELATIONSHIP_SLOT]),
    unary("nodes", &[PATH_SLOT]),
    unary("relationships", &[PATH_SLOT]),
    // The entity-typed inputs (live 2026.11.0: `id(1)`, `elementId(1)`,
    // `keys(1)` are the compile-time mismatch whatever the row count, an
    // empty `UNWIND` and an untaken `CASE` branch included). A map-valued
    // caller parameter admits through its union kind; a property read stays
    // the runtime's.
    unary("id", &[ENTITY_SLOT]),
    unary("elementid", &[ENTITY_SLOT]),
    unary("keys", &[MAP_ENTITY_SLOT]),
    // `toFloat` refuses a list too (live: `toFloat([1])`), unlike
    // `toInteger`/`toBoolean`'s deferred list: the corpus pins no runtime
    // answer for it.
    unary(
        "tofloat",
        &[StaticInputSlot {
            accepts: &[
                StaticArgKind::String,
                StaticArgKind::Integer,
                StaticArgKind::Float,
                StaticArgKind::Null,
            ],
            expected: "Float, Integer or String",
            lists: ListAdmission::Plain,
        }],
    ),
    StaticInputSignature {
        name: "tointeger",
        min_args: 1,
        max_args: 1,
        slots: &[StaticInputSlot {
            accepts: &[
                StaticArgKind::String,
                StaticArgKind::Integer,
                StaticArgKind::Float,
                StaticArgKind::Boolean,
                StaticArgKind::Null,
            ],
            expected: "Boolean, Float, Integer or String",
            lists: ListAdmission::Defer,
        }],
    },
    StaticInputSignature {
        name: "toboolean",
        min_args: 1,
        max_args: 1,
        slots: &[StaticInputSlot {
            accepts: &[
                StaticArgKind::String,
                StaticArgKind::Integer,
                StaticArgKind::Boolean,
                StaticArgKind::Null,
            ],
            expected: "Boolean, Integer or String",
            lists: ListAdmission::Defer,
        }],
    },
    // Entities admit statically (live's `isEmpty(node)` answers at
    // runtime, its signature accepting the map-like family) while the
    // fixed call-declared kinds refuse.
    StaticInputSignature {
        name: "isempty",
        min_args: 1,
        max_args: 1,
        slots: &[StaticInputSlot {
            accepts: &[
                StaticArgKind::String,
                StaticArgKind::List(None),
                StaticArgKind::Map,
                StaticArgKind::Node,
                StaticArgKind::Relationship,
                StaticArgKind::Null,
            ],
            expected: "Map, Node, Relationship, String or List<T>",
            lists: ListAdmission::Plain,
        }],
    },
];

/// The numeric slot: INTEGER and FLOAT both admit, `expected` is the
/// caller's phrase (live: `abs('a')` says "Float or Integer", `sqrt('a')`
/// says "Float").
const fn numeric_slot(expected: &'static str) -> StaticInputSlot {
    StaticInputSlot {
        accepts: &[
            StaticArgKind::Integer,
            StaticArgKind::Float,
            StaticArgKind::Null,
        ],
        expected,
        lists: ListAdmission::Plain,
    }
}

/// A one-argument row: the common shape of the string, numeric,
/// aggregate, list and entity families.
const fn unary(name: &'static str, slot: &'static [StaticInputSlot; 1]) -> StaticInputSignature {
    StaticInputSignature {
        name,
        min_args: 1,
        max_args: 1,
        slots: slot,
    }
}

const FLOAT_SLOT: StaticInputSlot = numeric_slot("Float");
const NUMBER_SLOT: StaticInputSlot = numeric_slot("Float or Integer");

/// `sum`/`avg`'s input: a number or a DURATION.
const NUMBER_OR_DURATION_SLOT: StaticInputSlot = StaticInputSlot {
    accepts: &[
        StaticArgKind::Integer,
        StaticArgKind::Float,
        StaticArgKind::Temporal(TemporalKind::Duration),
        StaticArgKind::Null,
    ],
    expected: "Float, Integer or Duration",
    lists: ListAdmission::Plain,
};

pub(crate) const LIST_SLOT: StaticInputSlot = StaticInputSlot {
    accepts: &[StaticArgKind::List(None), StaticArgKind::Null],
    expected: "List<T>",
    lists: ListAdmission::Plain,
};

const NODE_SLOT: StaticInputSlot = StaticInputSlot {
    accepts: &[StaticArgKind::Node, StaticArgKind::Null],
    expected: crate::path_construct::path_element_expected_name(0),
    lists: ListAdmission::Plain,
};

const RELATIONSHIP_SLOT: StaticInputSlot = StaticInputSlot {
    accepts: &[StaticArgKind::Relationship, StaticArgKind::Null],
    expected: crate::path_construct::path_element_expected_name(1),
    lists: ListAdmission::Plain,
};

/// `id`/`elementId`'s input: a node or a relationship.
const ENTITY_SLOT: StaticInputSlot = StaticInputSlot {
    accepts: &[
        StaticArgKind::Node,
        StaticArgKind::Relationship,
        StaticArgKind::Null,
    ],
    expected: "Node or Relationship",
    lists: ListAdmission::Plain,
};

/// `keys`'s input: a map, a node or a relationship.
const MAP_ENTITY_SLOT: StaticInputSlot = StaticInputSlot {
    accepts: &[
        StaticArgKind::Map,
        StaticArgKind::Node,
        StaticArgKind::Relationship,
        StaticArgKind::Null,
    ],
    expected: "Map, Node or Relationship",
    lists: ListAdmission::Plain,
};

const PATH_SLOT: StaticInputSlot = StaticInputSlot {
    accepts: &[StaticArgKind::Path, StaticArgKind::Null],
    expected: "Path",
    lists: ListAdmission::Plain,
};

/// One `coll.*` function whose every argument is a list (ADR-0881): its
/// lower-case call name, its display spelling in the rejection sentence,
/// and the argument counts the reference engine type-checks (a count
/// outside the range is the arity rule's, reported first).
struct ListArgumentFunction {
    name: &'static str,
    display: &'static str,
    min_args: usize,
    /// `None` is no upper bound (the variadic `coll.zip`).
    max_args: Option<usize>,
}

/// The list-argument functions. A statically known non-list argument is
/// refused whatever its siblings are — live 2026.11.0 raises 22N27 for
/// `coll.hasAnyOf(null, 1)` — while an argument only a row decides keeps
/// the runtime order (any null argument answers null before a sibling's
/// type is judged).
const LIST_ARGUMENT_FUNCTIONS: &[ListArgumentFunction] = &[
    ListArgumentFunction {
        name: "coll.zip",
        display: "coll.zip()",
        min_args: 2,
        max_args: None,
    },
    ListArgumentFunction {
        name: "coll.hasanyof",
        display: "coll.hasAnyOf()",
        min_args: 2,
        max_args: Some(2),
    },
    ListArgumentFunction {
        name: "coll.hasallof",
        display: "coll.hasAllOf()",
        min_args: 2,
        max_args: Some(2),
    },
    ListArgumentFunction {
        name: "coll.hasnoneof",
        display: "coll.hasNoneOf()",
        min_args: 2,
        max_args: Some(2),
    },
];

/// Whether `name` (lower-case) is a list-argument `coll.*` function — the
/// cheap gate before any argument is resolved.
pub fn is_list_argument_function(name: &str) -> bool {
    LIST_ARGUMENT_FUNCTIONS.iter().any(|f| f.name == name)
}

/// The compile-time rejection for one argument of a list-argument `coll.*`
/// call: `Some(display name)` when `name` (lower-case) is such a function
/// called with `arg_count` arguments and a statically-known `kind` is
/// neither a list nor null — the sentence names the function, so the
/// caller renders `Invalid input '<KIND>' for argument at index <i> of
/// function <display>. Expected to be LIST.`
pub fn static_list_argument_rejection(
    name: &str,
    arg_count: usize,
    kind: &StaticArgKind,
) -> Option<&'static str> {
    let function = LIST_ARGUMENT_FUNCTIONS.iter().find(|f| f.name == name)?;
    let judged =
        arg_count >= function.min_args && function.max_args.is_none_or(|max| arg_count <= max);
    (judged && slot_rejection(&LIST_SLOT, kind).is_some()).then_some(function.display)
}

/// The statically-typed argument signature a call name carries, or `None`.
/// Names arrive lower-cased (the [`crate::builtin_returns_list`]
/// convention).
pub fn static_input_signature(name: &str) -> Option<&'static StaticInputSignature> {
    STATIC_INPUT_SIGNATURES.iter().find(|sig| sig.name == name)
}

/// Every signature row, for the executor registry's drift test — the one
/// reader that pins every row to a catalogued function whose argument
/// counts the table's bounds cover.
pub fn static_input_signatures() -> &'static [StaticInputSignature] {
    STATIC_INPUT_SIGNATURES
}

/// The compile-time rejection decision for one judged argument position:
/// `Some(expected)` when a statically-known `kind` is refused — the
/// expected-type phrase the mismatch sentence renders — and `None` when
/// the position admits the kind or defers it to the runtime.
pub fn static_input_rejection(
    signature: &StaticInputSignature,
    position: usize,
    kind: &StaticArgKind,
) -> Option<&'static str> {
    let slot = signature.slots.get(position)?;
    slot_rejection(slot, kind)
}

/// The compile-time rejection decision for one element position of
/// `PATH [n1, r1, n2, ...]` (ADR-0872): even positions use [`NODE_SLOT`],
/// odd positions use [`RELATIONSHIP_SLOT`], sharing [`slot_rejection`] with
/// builtin signatures so `Null` and `MapLikeParam` admission live in one
/// place.
pub fn static_path_element_rejection(
    position: usize,
    kind: &StaticArgKind,
) -> Option<&'static str> {
    let slot = if crate::path_construct::path_element_is_node(position) {
        &NODE_SLOT
    } else {
        &RELATIONSHIP_SLOT
    };
    slot_rejection(slot, kind)
}

pub(crate) fn slot_rejection(slot: &StaticInputSlot, kind: &StaticArgKind) -> Option<&'static str> {
    let rejected = match kind {
        StaticArgKind::List(elements) => match slot.lists {
            ListAdmission::Plain => !kind.admitted_by(slot.accepts),
            // The deliberate hole: a list answers only per row.
            ListAdmission::Defer => false,
            // The element rule: uniformly the admitted element kind or NULL
            // passes/defers (live 2026.10.1: `split('a', [null])` is null);
            // unknown/heterogeneous elements (`None`) defer; any other uniform
            // element kind refuses (`split('a', [1])` is `List<Integer>`).
            ListAdmission::ElementsOf(of) => elements
                .as_deref()
                .is_some_and(|el| el != of && !matches!(el, StaticArgKind::Null)),
        },
        other => !other.admitted_by(slot.accepts),
    };
    rejected.then_some(slot.expected)
}
