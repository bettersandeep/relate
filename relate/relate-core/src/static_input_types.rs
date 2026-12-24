//! The statically-known argument-kind vocabulary and the declared-return
//! table the reference engine's semantic analysis reads: the
//! [`StaticArgKind`] lattice (a list decorated with its uniform element
//! kind, the three entity kinds a pattern binds, the fixed call-declared
//! kinds, the caller-parameter shapes); the declared returns read it from
//! [`crate::declared_return`]. The
//! per-builtin argument signature table — the rows judging these kinds
//! — lives in the private sibling [`crate::static_input_table`], whose
//! public surface ([`static_input_signature`], [`static_input_rejection`])
//! re-exports through this module: one public path for the whole
//! statically-typed-input surface.
//!
//! The reference engine's contract, and the deliberate holes: a
//! statically-known argument of a refused kind is the compile-time
//! `SyntaxError` `Type mismatch: expected <Expected> but was <Actual>`
//! (22G03) whether or not a row ever reaches the call, while an argument
//! only a row decides (a property read) keeps the runtime type error.
//! Live Neo4j 2026.10.1 answers every row in these tables that way.
//! The argument-decided returns are typed: a list's element through
//! [`crate::declared_return`] (`head([1])` is `Integer`) and the `collect`
//! aggregate's decorated list through [`StaticArgKind::collect_of`].
//! What the reference engine types but these tables deliberately do not
//! (each an honest under-approximation, answered per row instead): the
//! other argument-shape-dependent returns (`elementId(n)`, `reverse(n)`)
//! and union-reducing expressions (`coalesce(1, 2)`, `CASE`); and a
//! quantifier or comprehension's bound element (`any(x IN [1] WHERE
//! toUpper(x))` is refused live during semantic analysis).

use crate::literal::LiteralValueKind;
use crate::temporal::TemporalKind;
use crate::Value;

/// The statically-known kind of a builtin call's argument — the vocabulary
/// the input table judges and the mismatch sentences render: the seven
/// literal kinds (a list carrying its uniform element kind when the
/// statement text decides it), the three entity kinds a pattern binds, the
/// fixed call-declared kinds (the temporal six, a point, a vector), and
/// the one caller-parameter shape the reference types as a union (a map
/// value: Bolt cannot distinguish it from a node or a relationship, so
/// live's sentence names the union).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum StaticArgKind {
    Null,
    Boolean,
    Integer,
    Float,
    String,
    /// A list; the payload is the uniform element kind when it is
    /// statically known — `None` for heterogeneous or unknown elements,
    /// and for every caller-parameter list (live renders those
    /// `List<T>`).
    List(Option<Box<StaticArgKind>>),
    Map,
    Node,
    Relationship,
    Path,
    Point,
    Vector,
    Uuid,
    Temporal(TemporalKind),
    /// A caller parameter's map value — the reference engine types it as
    /// the `MAP | NODE | RELATIONSHIP` union, admitting wherever any
    /// member admits (live: `labels($p)` with a map value answers at
    /// runtime) and naming the union when refusing (`toUpper($p)`).
    MapLikeParam,
}

impl StaticArgKind {
    /// The kind of a value the statement text or a plan-cache placeholder
    /// spells: the literal kinds for the literals, the entity, temporal
    /// and point kinds a folded value carries, and a list decorated with
    /// its uniform element kind. `None` never arises — every `Value` maps.
    pub fn of_literal_value(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Boolean,
            Value::Int(_) => Self::Integer,
            Value::Float(_) => Self::Float,
            Value::String(_) => Self::String,
            Value::Map(_) => Self::Map,
            Value::Node(_) => Self::Node,
            Value::Relationship(_) => Self::Relationship,
            Value::Path(_) => Self::Path,
            Value::Point(_) => Self::Point,
            Value::Temporal(temporal) => Self::Temporal(temporal.kind()),
            Value::Uuid(_) => Self::Uuid,
            // A byte array is typed as a list of integers (ADR-0327); an
            // empty one is the empty list.
            Value::Bytes(bytes) if bytes.is_empty() => Self::List(None),
            Value::Bytes(_) => Self::List(Some(Box::new(Self::Integer))),
            Value::Vector { .. } => Self::Vector,
            Value::List(items) => Self::of_list_items(items),
        }
    }

    /// The kind a caller-supplied parameter value carries — the
    /// reference's parameter typing: the element kinds of a parameter
    /// list are not part of its static type (`List<T>`), a map value
    /// carries the [`Self::MapLikeParam`] union, and a byte array
    /// carries no static type at all — live 2026.10.1 answers
    /// `toUpper($p)` with a bytes parameter only at runtime (its message
    /// naming `ByteArray`), so `None` leaves the argument to the runtime.
    /// The parameter typing never carries element kinds; a byte array
    /// the *statement text* spells is the one place they appear (ADR-0327
    /// types it a list of integers — [`Self::of_literal_value`]).
    pub fn of_param_value(value: &Value) -> Option<Self> {
        match value {
            Value::List(_) => Some(Self::List(None)),
            Value::Map(_) => Some(Self::MapLikeParam),
            // Live answers a byte-array parameter per row (probe
            // 2026-12-04: `toUpper($p)` runtime 22N38 naming `ByteArray`,
            // `size($p)`/`head($p)` answering), so it pins no static kind.
            Value::Bytes(_) => None,
            other => Some(Self::of_literal_value(other)),
        }
    }

    /// A list's kind from its items: uniformly one kind (null included —
    /// `[null]` is a list of nulls) decorates the list; anything
    /// heterogeneous leaves the elements unknown. Public as the one
    /// items→kind derivation for consumers that already hold the
    /// resolved items — the planner's hit veto classifies an UNWIND
    /// source's elements from its resolved list.
    pub fn of_list_items(items: &[Value]) -> Self {
        Self::List(Self::uniform_element(
            items
                .iter()
                .map(|value| Some(Self::of_literal_value(value))),
        ))
    }

    /// The uniform-element fold — the one items→element-kind derivation,
    /// stated once over resolved kinds: a run whose items are all
    /// decided (`Some`) and all one kind decorates the list with that
    /// kind; an empty run, an undecided item, or a mixed run leaves the
    /// elements unknown (`None`). [`Self::of_list_items`] folds a
    /// resolved value slice through it; the front's list-literal
    /// resolution folds its per-item resolutions through the same one
    /// rule.
    pub fn uniform_element(mut kinds: impl Iterator<Item = Option<Self>>) -> Option<Box<Self>> {
        // An empty run, or a first item whose kind is undecided: the
        // elements stay unknown.
        let first = match kinds.next() {
            None | Some(None) => return None,
            Some(Some(kind)) => kind,
        };
        kinds
            .all(|kind| kind.is_some_and(|kind| kind == first))
            .then(|| Box::new(first))
    }

    /// The `collect` aggregate's return over its argument's decided kind:
    /// a list decorated with that kind, element-less for an undecided or
    /// null argument (the reference renders both `List<T>`).
    pub fn collect_of(element: Option<Self>) -> Self {
        Self::List(element.filter(|kind| *kind != Self::Null).map(Box::new))
    }

    /// A list kind's uniform element — `None` for every other kind and
    /// for an element-less list — the one element extractor the
    /// hit-veto folds' candidate reads spell, beside the one fold
    /// ([`Self::uniform_element`]) that builds the decoration.
    pub fn element(&self) -> Option<&Self> {
        match self {
            Self::List(Some(element)) => Some(element),
            _ => None,
        }
    }

    /// The element-decorated list this kind is — [`Self::element`]'s
    /// inverse, the one decoration the hit-veto folds spell.
    pub fn decorated(self) -> Self {
        Self::List(Some(Box::new(self)))
    }

    /// The literal-kind correspondence — the one statement of the
    /// six-way mapping both directions read: the literal kinds map
    /// exactly, a list maps as the plain kind (its elements are never the
    /// operator lattice's to decide), and every runtime-only kind — the
    /// entities, the temporals, the point, the vector, the UUID, the
    /// parameter-union shape — answers `None`. [`Self::camel_name`]'s
    /// literal half and the front's operator-lattice projection read this
    /// table; [`Self::from`] is its inverse.
    pub fn literal_kind(&self) -> Option<LiteralValueKind> {
        Some(match self {
            Self::Null => LiteralValueKind::Null,
            Self::Boolean => LiteralValueKind::Boolean,
            Self::Integer => LiteralValueKind::Integer,
            Self::Float => LiteralValueKind::Float,
            Self::String => LiteralValueKind::String,
            Self::List(_) => LiteralValueKind::List,
            Self::Map => LiteralValueKind::Map,
            Self::Node
            | Self::Relationship
            | Self::Path
            | Self::Point
            | Self::Vector
            | Self::Uuid
            | Self::Temporal(_)
            | Self::MapLikeParam => return None,
        })
    }

    /// The CamelCase sentence name live's `Type mismatch: … but was
    /// <Type>` sentences render for the kind — the literal kinds through
    /// the one correspondence ([`Self::literal_kind`]) and the
    /// literal-kind table it reads, the temporals through the kind's own
    /// table, and the element-decorated list and the parameter-union
    /// shapes stated once here.
    pub fn camel_name(&self) -> String {
        // A list renders its element decoration — the one literal kind
        // whose sentence name is not the plain literal name.
        if let Self::List(element) = self {
            return match element {
                // Live renders a statically-known element inside the
                // brackets (`List<Integer>`, `List<String>`, `List<Node>`)
                // and the unknown element as the type parameter
                // (`List<T>`).
                Some(element) => format!("List<{}>", element.camel_name()),
                None => "List<T>".into(),
            };
        }
        // Every other literal kind renders through the one correspondence.
        if let Some(literal) = self.literal_kind() {
            return literal.camel_name().into();
        }
        match self {
            Self::Node => crate::typename::NODE_CAMEL_NAME.into(),
            Self::Relationship => crate::typename::RELATIONSHIP_CAMEL_NAME.into(),
            Self::Path => crate::typename::PATH_CAMEL_NAME.into(),
            Self::Point => crate::typename::POINT_CAMEL_NAME.into(),
            Self::Vector => crate::typename::VECTOR_CAMEL_NAME.into(),
            Self::Uuid => crate::typename::UUID_CAMEL_NAME.into(),
            Self::Temporal(kind) => kind.camel_name().into(),
            Self::MapLikeParam => "Map, Node or Relationship".into(),
            // The literal kinds answered above — the list in the first
            // arm, the rest through the correspondence; this arm exists
            // only so a new kind variant fails this match at compile time
            // instead of silently missing a name. The invariant is those
            // returns, never this arm.
            Self::Null
            | Self::Boolean
            | Self::Integer
            | Self::Float
            | Self::String
            | Self::Map
            | Self::List(_) => unreachable!("the literal kinds answer through literal_kind"),
        }
    }

    /// The UPPER wire name of the kind — the casing the 22NB1
    /// parameter-rejection sentence renders the actual in
    /// (`… but was STRING`, the local-callable call-site check) and the
    /// same vocabulary [`crate::value_type_name`] renders a value in:
    /// the literal kinds through the one correspondence
    /// ([`Self::literal_kind`]) and its name table, the temporals
    /// through the kind's own wire table
    /// ([`crate::temporal::TemporalKind::wire_name`]), the
    /// element-decorated list, and the remaining kinds through the
    /// `*_WIRE_NAME` constants — the same one-home-per-name design as
    /// [`Self::camel_name`], so the two casings cannot diverge.
    pub fn wire_name(&self) -> String {
        // A list renders its element decoration; an element-less list
        // keeps the plain wire name (its elements are no static fact).
        if let Self::List(element) = self {
            return match element {
                Some(element) => format!("LIST<{}>", element.wire_name()),
                None => "LIST".into(),
            };
        }
        if let Some(literal) = self.literal_kind() {
            return literal.name().into();
        }
        match self {
            Self::Node => crate::typename::NODE_WIRE_NAME.into(),
            Self::Relationship => crate::typename::RELATIONSHIP_WIRE_NAME.into(),
            Self::Path => crate::typename::PATH_WIRE_NAME.into(),
            Self::Point => crate::typename::POINT_WIRE_NAME.into(),
            Self::Vector => crate::typename::VECTOR_WIRE_NAME.into(),
            Self::Uuid => crate::typename::UUID_WIRE_NAME.into(),
            Self::Temporal(kind) => kind.wire_name().into(),
            Self::MapLikeParam => "MAP | NODE | RELATIONSHIP".into(),
            // The literal kinds answered above — the list in the first
            // arm, the rest through the correspondence; this arm exists
            // only so a new kind variant fails this match at compile time
            // instead of silently missing a name.
            Self::Null
            | Self::Boolean
            | Self::Integer
            | Self::Float
            | Self::String
            | Self::Map
            | Self::List(_) => unreachable!("the literal kinds answer through literal_kind"),
        }
    }

    /// Whether this kind is one of the scalar kinds a storable property
    /// list's element can be — the element-kind membership's one home at
    /// the kind level, read by the storage walk's own classifier
    /// (value-level, where the point CRS and the homogeneity live) and by
    /// the declared-parameter admission's compile-time half alike: the
    /// numeric, boolean, string, UUID, temporal and point scalars (a
    /// vector, a nested list, a null, a map or an entity is never a
    /// storable element).
    pub fn is_storable_property_element(&self) -> bool {
        matches!(
            self,
            Self::Boolean
                | Self::Integer
                | Self::Float
                | Self::String
                | Self::Uuid
                | Self::Temporal(_)
                | Self::Point
        )
    }

    /// The property-domain candidates enumeration — the 25 list kinds a
    /// `collect()` over a property read could answer, in the reference's
    /// probed order and spelling (live 2026.10.2): every scalar value
    /// kind a property can hold as `List<…>` — `Number` the reference's
    /// own union name among them — then each kind but `Vector` nested
    /// one more level; the reference lists no `List<Map>` and no
    /// `List<List<Vector>>`. The one canonical spelling of the
    /// enumeration, rendered only through
    /// [`Self::property_domain_candidates`].
    const PROPERTY_DOMAIN_CANDIDATES: [&str; 25] = [
        "List<Boolean>",
        "List<Float>",
        "List<Integer>",
        "List<Number>",
        "List<Point>",
        "List<String>",
        "List<Duration>",
        "List<Date>",
        "List<Time>",
        "List<LocalTime>",
        "List<LocalDateTime>",
        "List<DateTime>",
        "List<Vector>",
        "List<List<Boolean>>",
        "List<List<Float>>",
        "List<List<Integer>>",
        "List<List<Number>>",
        "List<List<Point>>",
        "List<List<String>>",
        "List<List<Duration>>",
        "List<List<Date>>",
        "List<List<Time>>",
        "List<List<LocalTime>>",
        "List<List<LocalDateTime>>",
        "List<List<DateTime>>",
    ];

    /// The candidates enumeration as the reference's mismatch sentence
    /// renders it: entries joined `, `, the last by ` or ` — the
    /// rendering a `collect()` whose argument is a property read
    /// carries, where an unbounded argument (a parameter, null —
    /// [`Self::collect_of`]) renders the element-less `List<T>`
    /// (probed live 2026.10.2: `collect(n.x) * 2` answers with this
    /// listing, `collect($p)` with `List<T>`).
    ///
    /// Why the sentence lives here and not in the validation layer: the
    /// enumeration is spelled in `StaticArgKind` vocabulary (`List<…>`
    /// over the kind names), and relate-core is the one home of that
    /// spelling. The two consumers in `relate-front`
    /// (`validate/static_result.rs` and `validate/static_result/operand.rs`,
    /// each its `PropertyDomainCandidates` arm) call this instead of
    /// re-spelling the list; moving the text up would give the
    /// validation layer a second copy of the kind vocabulary. The text is
    /// pinned by `the_property_domain_candidates_render_the_probed_sentence`
    /// below. Decided (REL8-3691): it stays in core.
    pub fn property_domain_candidates() -> String {
        match Self::PROPERTY_DOMAIN_CANDIDATES.split_last() {
            Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
            None => unreachable!("the candidates enumeration is never empty"),
        }
    }

    /// Whether `accepts` admits this kind — the one membership rule every
    /// plain slot reads: a list matches an accepted `List` row by class
    /// (the element decoration never gates a plain membership), the
    /// parameter-map union admits wherever any of its members does, and
    /// every other kind compares exactly. `pub(in crate)` for the
    /// signature table's decision reader
    /// (`crate::static_input_table::static_input_rejection`), the one
    /// caller outside this module.
    pub(crate) fn admitted_by(&self, accepts: &[Self]) -> bool {
        match self {
            Self::List(_) => accepts.iter().any(|a| matches!(a, Self::List(_))),
            Self::MapLikeParam => accepts
                .iter()
                .any(|a| matches!(a, Self::Map | Self::Node | Self::Relationship)),
            other => accepts.contains(other),
        }
    }
}

/// The inverse of [`StaticArgKind::literal_kind`] — the kind a
/// literal-kind answer carries; a list answer never knows its elements.
impl From<LiteralValueKind> for StaticArgKind {
    fn from(kind: LiteralValueKind) -> Self {
        match kind {
            LiteralValueKind::Null => Self::Null,
            LiteralValueKind::Boolean => Self::Boolean,
            LiteralValueKind::Integer => Self::Integer,
            LiteralValueKind::Float => Self::Float,
            LiteralValueKind::String => Self::String,
            LiteralValueKind::List => Self::List(None),
            LiteralValueKind::Map => Self::Map,
        }
    }
}

// The signature table (row model, slot constants, rows and the one
// decision reader) lives in the private sibling `static_input_table`;
// its public surface re-exports through this module — the table's one
// public path.
pub use crate::static_input_table::{
    is_list_argument_function, static_input_rejection, static_input_signature,
    static_input_signatures, static_list_argument_rejection, static_path_element_rejection,
    StaticInputSignature,
};
// The operator-operand judgments (the `IN` list slot, the `=~` string slot,
// the subscript matrix) live in the private sibling `static_operand_table`,
// which shares the slot model; they re-export here beside the call table.
pub use crate::static_operand_table::{
    static_in_list_rejection, static_regex_operand_rejection, static_subscript_fault,
    SubscriptExpectation, SubscriptFault, SubscriptIndex, SubscriptPosition,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn kind_of(value: &Value) -> StaticArgKind {
        StaticArgKind::of_literal_value(value)
    }

    fn list(values: Vec<Value>) -> Value {
        Value::List(values.into())
    }

    /// Every family the live probes verified resolves, with its arity
    /// bounds and one pinned expected phrase per family shape.
    #[test]
    fn the_live_verified_families_carry_their_signatures() {
        for (name, min, max) in [
            ("toupper", 1, 1),
            ("lower", 1, 1),
            ("char_length", 1, 1),
            ("trim", 1, 3),
            ("ltrim", 1, 2),
            ("btrim", 1, 2),
            ("normalize", 1, 2),
            ("split", 2, 2),
            ("left", 2, 2),
            ("right", 2, 2),
            ("substring", 2, 3),
            ("replace", 3, 4),
            ("size", 1, 1),
            ("abs", 1, 1),
            ("sign", 1, 1),
            ("sqrt", 1, 1),
            ("ceil", 1, 1),
            ("floor", 1, 1),
            ("round", 1, 3),
            ("ceiling", 1, 1),
            ("log", 1, 1),
            ("sinh", 1, 1),
            ("atan2", 2, 2),
            ("isnan", 1, 1),
            ("sum", 1, 1),
            ("avg", 1, 1),
            ("stdev", 1, 1),
            ("percentilecont", 2, 2),
            ("percentiledisc", 2, 2),
            ("head", 1, 1),
            ("tail", 1, 1),
            ("last", 1, 1),
            ("labels", 1, 1),
            ("startnode", 1, 1),
            ("endnode", 1, 1),
            ("type", 1, 1),
            ("nodes", 1, 1),
            ("relationships", 1, 1),
            ("tointeger", 1, 1),
            ("toboolean", 1, 1),
            ("isempty", 1, 1),
        ] {
            let signature = static_input_signature(name)
                .unwrap_or_else(|| panic!("{name} has no signature row"));
            assert_eq!(
                (signature.min_args, signature.max_args),
                (min, max),
                "{name}"
            );
            assert!(*name == name.to_ascii_lowercase(), "{name}");
        }
        // The lookup is exact over lower-case names.
        assert!(static_input_signature("toUpper").is_none());
        assert!(static_input_signature("reverse").is_none());
        assert!(static_input_signature("timestamp").is_none());
        // A count outside the bounds is the arity rule's, never the
        // table's (live: `bTrim(1, 2, 3)` is "Too many parameters").
        let btrim = static_input_signature("btrim").expect("btrim");
        assert!(!btrim.judges_count(3));
        assert!(btrim.judges_count(2));
    }

    fn reject(name: &str, position: usize, kind: &StaticArgKind) -> Option<&'static str> {
        let signature = static_input_signature(name).unwrap_or_else(|| panic!("{name} has no row"));
        static_input_rejection(signature, position, kind)
    }

    /// The numeric and math families: an INTEGER widens into every Float
    /// slot while the sentence still names `Float`, `abs`/`isNaN` name
    /// `Float or Integer`, NULL admits everywhere, and `round`'s precision
    /// and mode positions carry their own phrases.
    #[test]
    fn numeric_and_math_rejections_match_the_live_answers() {
        let string = StaticArgKind::String;
        let duration = StaticArgKind::Temporal(TemporalKind::Duration);
        // An integer admits (live: `sqrt(4)` = 2.0); the sentence still
        // names Float.
        assert_eq!(reject("sqrt", 0, &kind_of(&Value::Int(4))), None);
        assert_eq!(
            reject("sqrt", 0, &kind_of(&Value::String("a".into()))),
            Some("Float")
        );
        assert_eq!(
            reject("abs", 0, &kind_of(&Value::String("a".into()))),
            Some("Float or Integer")
        );
        for name in ["log", "ln", "exp", "sin", "cosh", "ceiling", "degrees"] {
            assert_eq!(reject(name, 0, &StaticArgKind::Integer), None, "{name}");
            assert_eq!(reject(name, 0, &StaticArgKind::Float), None, "{name}");
            assert_eq!(reject(name, 0, &StaticArgKind::Null), None, "{name}");
            assert_eq!(reject(name, 0, &string), Some("Float"), "{name}");
            assert_eq!(reject(name, 0, &duration), Some("Float"), "{name}");
            assert_eq!(
                reject(name, 0, &StaticArgKind::List(None)),
                Some("Float"),
                "{name}"
            );
        }
        assert_eq!(reject("atan2", 1, &string), Some("Float"));
        assert_eq!(reject("isnan", 0, &string), Some("Float or Integer"));
        assert_eq!(reject("round", 1, &StaticArgKind::Float), None);
        assert_eq!(
            reject("round", 1, &string),
            Some("Float, Integer or Number")
        );
        assert_eq!(reject("round", 2, &StaticArgKind::Integer), Some("String"));
        assert_eq!(reject("round", 2, &string), None);
    }

    /// The aggregate family: `sum`/`avg` admit a DURATION that the Float
    /// aggregates (`stdev`/`stdevp`) refuse, `percentiledisc` names
    /// `Float or Integer`, and the percentile position stays the planner's.
    #[test]
    fn aggregate_rejections_match_the_live_answers() {
        let string = StaticArgKind::String;
        let duration = StaticArgKind::Temporal(TemporalKind::Duration);
        for name in ["sum", "avg"] {
            assert_eq!(reject(name, 0, &duration), None, "{name}");
            assert_eq!(reject(name, 0, &StaticArgKind::Integer), None, "{name}");
            assert_eq!(reject(name, 0, &StaticArgKind::Float), None, "{name}");
            assert_eq!(reject(name, 0, &StaticArgKind::Null), None, "{name}");
            assert_eq!(
                reject(name, 0, &string),
                Some("Float, Integer or Duration"),
                "{name}"
            );
            assert_eq!(
                reject(name, 0, &StaticArgKind::List(None)),
                Some("Float, Integer or Duration"),
                "{name}"
            );
        }
        assert_eq!(reject("stdev", 0, &duration), Some("Float"));
        assert_eq!(reject("stdevp", 0, &duration), Some("Float"));
        assert_eq!(
            reject("percentiledisc", 0, &string),
            Some("Float or Integer")
        );
        // The percentile position is the planner's, never this table's.
        assert_eq!(reject("percentilecont", 1, &string), None);
    }

    /// The string and conversion families: `split`'s element-decorated
    /// delimiter rule (a uniform Null deferring — live: `split('a', [null])`
    /// is null), `toUpper`'s map-param union refusal, and `toInteger`/
    /// `toBoolean`'s list-deferral hole.
    #[test]
    fn string_and_conversion_rejections_match_the_live_answers() {
        let strings = kind_of(&list(vec![Value::String("a".into())]));
        let integers = kind_of(&list(vec![Value::Int(1)]));
        let mixed = kind_of(&list(vec![Value::Int(1), Value::String("a".into())]));
        let nulls = kind_of(&list(vec![Value::Null, Value::Null]));
        assert_eq!(reject("split", 1, &strings), None);
        assert_eq!(
            reject("split", 1, &integers),
            Some("String or List<String>")
        );
        assert_eq!(reject("split", 1, &mixed), None);
        assert_eq!(reject("split", 1, &nulls), None);
        assert_eq!(
            reject("toupper", 0, &StaticArgKind::MapLikeParam),
            Some("String")
        );
        // toInteger/toBoolean: the list hole defers, every other refused
        // kind rejects.
        assert_eq!(reject("tointeger", 0, &integers), None);
        assert_eq!(
            reject("tointeger", 0, &kind_of(&Value::Map(Default::default()))),
            Some("Boolean, Float, Integer or String")
        );
        assert_eq!(reject("toboolean", 0, &kind_of(&Value::Bool(true))), None);
    }

    /// The list and entity families: `labels`/`type` admit the parameter
    /// map-like union, `type` refuses every statically-known non-relationship
    /// kind, `last` refuses non-lists (including Vector), and `isEmpty`
    /// admits entities statically while refusing temporals.
    #[test]
    fn list_and_entity_rejections_match_the_live_answers() {
        assert_eq!(reject("labels", 0, &StaticArgKind::MapLikeParam), None);
        assert_eq!(reject("type", 0, &StaticArgKind::Relationship), None);
        assert_eq!(reject("type", 0, &StaticArgKind::MapLikeParam), None);
        assert_eq!(
            reject("type", 0, &StaticArgKind::Integer),
            Some("Relationship")
        );
        assert_eq!(
            reject("type", 0, &StaticArgKind::Path),
            Some("Relationship")
        );
        assert_eq!(reject("last", 0, &StaticArgKind::List(None)), None);
        assert_eq!(reject("last", 0, &StaticArgKind::Vector), Some("List<T>"));
        assert_eq!(reject("isempty", 0, &StaticArgKind::Node), None);
        assert_eq!(
            reject("isempty", 0, &StaticArgKind::Temporal(TemporalKind::Date)),
            Some("Map, Node, Relationship, String or List<T>")
        );
    }

    /// The sentence renderings the live probes pin: the element-decorated
    /// lists, the unknown-element list, the parameter union, and the
    /// agreement with [`crate::camel_value_name`] on every shared kind.
    #[test]
    fn sentence_names_render_lives_spellings() {
        assert_eq!(
            kind_of(&list(vec![Value::Int(1)])).camel_name(),
            "List<Integer>"
        );
        assert_eq!(
            kind_of(&list(vec![Value::String("a".into())])).camel_name(),
            "List<String>"
        );
        assert_eq!(StaticArgKind::List(None).camel_name(), "List<T>");
        assert_eq!(
            StaticArgKind::MapLikeParam.camel_name(),
            "Map, Node or Relationship"
        );
        assert_eq!(
            StaticArgKind::Temporal(TemporalKind::LocalDateTime).camel_name(),
            "LocalDateTime"
        );
        // The shared kinds render exactly what the value-level sentence
        // table renders, so the two layers cannot drift apart.
        for value in [
            Value::Null,
            Value::Bool(true),
            Value::Int(1),
            Value::Float(1.5),
            Value::String("s".into()),
            Value::Map(Default::default()),
        ] {
            assert_eq!(
                kind_of(&value).camel_name(),
                crate::camel_value_name(&value),
                "{value:?}"
            );
        }
        assert_eq!(
            StaticArgKind::Node.camel_name(),
            crate::camel_value_name(&Value::from_node(crate::Node::new(
                -1,
                std::sync::Arc::new(vec![]),
                crate::PropertyMap::share(std::collections::BTreeMap::new()),
            )))
        );
        // Pin the rendered spellings for the runtime-only kinds and path
        // slots; agreement with `camel_value_name` is structural via the
        // shared constants in `typename`.
        for (kind, expected) in [
            (StaticArgKind::Node, "Node"),
            (StaticArgKind::Relationship, "Relationship"),
            (StaticArgKind::Path, "Path"),
            (StaticArgKind::Point, "Point"),
            (StaticArgKind::Vector, "Vector"),
            (StaticArgKind::Uuid, "UUID"),
        ] {
            assert_eq!(kind.camel_name(), expected, "{kind:?}");
        }
        assert_eq!(crate::path_element_expected_name(0), "Node");
        assert_eq!(crate::path_element_expected_name(1), "Relationship");
    }

    /// The 25-entry property-domain candidates enumeration renders the
    /// probed sentence verbatim (live 2026.10.2: `collect(n.x) * 2`):
    /// every entry in the probed order, joined `, ` with the final
    /// ` or ` — no `List<Map>`, no `List<List<Vector>>`.
    #[test]
    fn the_property_domain_candidates_render_the_probed_sentence() {
        assert_eq!(
            StaticArgKind::property_domain_candidates(),
            "List<Boolean>, List<Float>, List<Integer>, List<Number>, \
             List<Point>, List<String>, List<Duration>, List<Date>, \
             List<Time>, List<LocalTime>, List<LocalDateTime>, \
             List<DateTime>, List<Vector>, List<List<Boolean>>, \
             List<List<Float>>, List<List<Integer>>, List<List<Number>>, \
             List<List<Point>>, List<List<String>>, List<List<Duration>>, \
             List<List<Date>>, List<List<Time>>, List<List<LocalTime>>, \
             List<List<LocalDateTime>> or List<List<DateTime>>"
        );
    }

    /// A parameter value's kind: the element decoration is dropped (live
    /// renders `List<T>`), a map carries the union, and a byte array
    /// carries no static kind at all (live answers it per row).
    #[test]
    fn param_values_carry_the_parameter_typing() {
        assert_eq!(
            StaticArgKind::of_param_value(&list(vec![Value::Int(1)])),
            Some(StaticArgKind::List(None))
        );
        assert_eq!(
            StaticArgKind::of_param_value(&Value::Map(Default::default())),
            Some(StaticArgKind::MapLikeParam)
        );
        assert_eq!(
            StaticArgKind::of_param_value(&Value::Int(1)),
            Some(StaticArgKind::Integer)
        );
        // A byte-array parameter pins no static kind: live answers
        // `toUpper($p)` with a bytes value only at runtime (probe
        // 2026-12-04, its message naming `ByteArray`), while `size($p)`
        // and `head($p)` answer — so the runtime owns it.
        assert_eq!(
            StaticArgKind::of_param_value(&Value::Bytes(vec![1u8].into())),
            None
        );
    }

    /// The literal-kind correspondence is one table both directions read:
    /// the six literal kinds map exactly, a list maps as the plain kind
    /// (the decoration never survives the round trip — a list answer
    /// never knows its elements), and every runtime-only kind answers
    /// `None`; `From` is its inverse.
    #[test]
    fn the_literal_kind_correspondence_is_one_table() {
        for (kind, plain) in [
            (StaticArgKind::Null, StaticArgKind::Null),
            (StaticArgKind::Boolean, StaticArgKind::Boolean),
            (StaticArgKind::Integer, StaticArgKind::Integer),
            (StaticArgKind::Float, StaticArgKind::Float),
            (StaticArgKind::String, StaticArgKind::String),
            (
                StaticArgKind::List(Some(Box::new(StaticArgKind::Integer))),
                StaticArgKind::List(None),
            ),
            (StaticArgKind::Map, StaticArgKind::Map),
        ] {
            assert_eq!(
                kind.literal_kind().map(StaticArgKind::from),
                Some(plain),
                "{kind:?}"
            );
        }
        for kind in [
            StaticArgKind::Node,
            StaticArgKind::Relationship,
            StaticArgKind::Path,
            StaticArgKind::Point,
            StaticArgKind::Vector,
            StaticArgKind::Uuid,
            StaticArgKind::Temporal(TemporalKind::Date),
            StaticArgKind::MapLikeParam,
        ] {
            assert_eq!(kind.literal_kind(), None, "{kind:?}");
        }
    }

    /// The operator-operand judgments, per the reference's probed matrix
    /// (live 2026.11.0): the `IN` list slot, the `=~` string slot and the
    /// subscript's per-base index rules.
    #[test]
    fn operator_operand_judgments_follow_the_probed_matrix() {
        use StaticArgKind as K;
        assert_eq!(static_in_list_rejection(&K::Boolean), Some("List<T>"));
        assert_eq!(static_in_list_rejection(&K::MapLikeParam), Some("List<T>"));
        assert_eq!(static_in_list_rejection(&K::List(None)), None);
        assert_eq!(static_in_list_rejection(&K::Null), None);
        assert_eq!(static_regex_operand_rejection(&K::Integer), Some("String"));
        assert_eq!(static_regex_operand_rejection(&K::String), None);

        let kind = |base: &K, index: Option<&K>| {
            static_subscript_fault(base, SubscriptIndex::Single(index))
        };
        // A scalar base: `expected List<T>` for an integer index, the
        // entity union for a string key, undecided for anything else.
        assert_eq!(
            kind(&K::Integer, Some(&K::Integer)),
            Some((
                SubscriptPosition::Base,
                SubscriptExpectation::Kind("List<T>")
            ))
        );
        assert_eq!(
            kind(&K::String, Some(&K::String)),
            Some((
                SubscriptPosition::Base,
                SubscriptExpectation::Kind("Map, Node or Relationship")
            ))
        );
        assert_eq!(kind(&K::Integer, None), None);
        // Each container's own index rule.
        assert_eq!(kind(&K::List(None), Some(&K::Integer)), None);
        assert_eq!(kind(&K::List(None), Some(&K::Null)), None);
        assert!(kind(&K::List(None), Some(&K::String)).is_some());
        assert_eq!(kind(&K::Map, Some(&K::String)), None);
        assert!(kind(&K::Map, Some(&K::Integer)).is_some());
        assert_eq!(kind(&K::Node, Some(&K::String)), None);
        assert!(kind(&K::Relationship, Some(&K::Integer)).is_some());
        // A null base, and the parameter union, answer per row.
        assert_eq!(kind(&K::Null, Some(&K::Integer)), None);
        assert_eq!(kind(&K::MapLikeParam, Some(&K::Integer)), None);
        // Only a list slices; its bounds are integers.
        let slice = |base: &K, from: Option<&K>| {
            static_subscript_fault(base, SubscriptIndex::Slice { from, to: None })
        };
        assert_eq!(slice(&K::List(None), Some(&K::Integer)), None);
        assert_eq!(
            slice(&K::List(None), Some(&K::String)),
            Some((
                SubscriptPosition::SliceFrom,
                SubscriptExpectation::Kind("Integer")
            ))
        );
        assert_eq!(
            slice(&K::Map, None),
            Some((
                SubscriptPosition::Base,
                SubscriptExpectation::Kind("List<T>")
            ))
        );
        assert_eq!(
            SubscriptExpectation::Key {
                what: "list index",
                must: "Integer"
            }
            .detail("String"),
            "list index must be given as Integer, but was String"
        );
    }
}
