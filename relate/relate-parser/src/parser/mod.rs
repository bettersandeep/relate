use crate::ast::*;
use crate::error::{ParseError, ParseResult, SUPPORTED_CYPHER_VERSION};
use crate::lexer::tokenize_with_options;
use crate::token::{is_clause_boundary, is_contextual_clause_keyword, Token, TokenType};
use relate_model::{SourceSpan, Spanned};
use relate_names::SmallName;
mod comprehension_where;
mod hop_args;
mod side_effects;
mod speculation;

use comprehension_where::ActiveComprehensionWhere;
use hop_args::HopParamState;
pub use hop_args::{HopArg, HopArgs, ParsedStatement, ResolvedHopParam};
use side_effects::{LabelMixFlags, LabelMixTarget, LabelSpecFacts, PatternSideEffectFlags};
use speculation::{ProbeGate, Speculation};

// `pub(crate)` beyond the parser module for the statement normalizer
// (ADR-0503), which extracts the same values the parser would bind.
use interp::parse_interp_body;
use is_predicate::IsLabelPolicy;
pub(crate) use literals::parse_int_literal;
use literals::{IntLiteralError, IntLiteralSite};

/// `parse_constraint_for_target_ext`'s result: the `FOR <pattern>` target of
/// a `CREATE CONSTRAINT`.
struct ConstraintForTarget {
    entity_type: SchemaEntityType,
    /// The flat label/relationship-type list (empty for a label-less
    /// target).
    labels: Vec<SmallName>,
    /// The FOR pattern's own variable, `""` when it has none (the shape
    /// `CreateConstraintClause::variable` stores).
    variable: SmallName,
    /// A relationship pattern's source endpoint alias (CIP-177); `None`
    /// for a node target or an alias-less endpoint.
    source_alias: Option<SmallName>,
    /// A relationship pattern's target endpoint alias, like `source_alias`.
    target_alias: Option<SmallName>,
}

/// `parse_graph_type_constraint_verb`'s return shape: the constraint kind,
/// the parsed `<value type>` for a `PropertyType` kind, and the `OPTIONS`
/// tail.
struct GraphTypeConstraintVerbSpec {
    kind: GraphTypeConstraintVerb,
    /// The `<value type>` of a `PropertyType` kind, `None` otherwise.
    property_type: Option<TypeExpr>,
    options: OptionsForm,
}

/// ADR-0257: maximum size of a Cypher query text accepted by [`parse`], in
/// bytes (4 MiB). Enforced *before lexing* so that adversarial inputs cannot
/// amplify into unbounded token allocations (LABS-81: 8 MiB of commas used to
/// become >=520 MB of tokens). Every query path -- the Rust API, the C ABI,
/// the CLI, the TCK, and Bolt -- funnels through the parser's entry points,
/// each of which constructs through `Parser::new`, the one site the cap is
/// enforced, so this single check covers them all.
pub const MAX_QUERY_BYTES: usize = relate_model::limits::QUERY_TEXT_BYTES as usize;

/// ADR-0257: maximum nesting depth accepted while parsing. Enforced on
/// expression nesting (every nested expression -- parenthesized constructs,
/// list/map literals, function-call arguments, subqueries, ... -- descends
/// through [`Parser::parse_expression`]; `NOT` chains recurse through
/// [`Parser::parse_not`]) and on statement nesting (subquery bodies).
/// Recursive-descent parsing beyond this depth risks a stack-overflow abort,
/// which -- when the engine is embedded via the C ABI -- kills the host
/// process instead of surfacing a recoverable error (LABS-69). The front-end
/// lowering boundary enforces the same limit on its own walkers.
pub const MAX_NESTING_DEPTH: u32 = relate_model::limits::NESTING_DEPTH;

/// ADR-0116 §2: the [`ParseError::detail`] tag on a parse failure for a
/// recognized-but-unsupported database administration command (everything
/// outside CE's supported set on Relate's fixed namespaces). The
/// error's `message` carries the verbatim statement text (without a leading
/// `CYPHER n` preamble), so `relate-front` can raise CE's
/// `UnsupportedAdministrationCommand` (51N27) echoing it. The tag name
/// matches `ErrorKind::UnsupportedAdministrationCommand` in
/// `relate-error`, so even an unmapped parse error keeps the right TCK
/// kind/class.
pub const UNSUPPORTED_ADMINISTRATION_DETAIL: &str = "UnsupportedAdministrationCommand";

/// The [`ParseError::detail`] tag naming the undefined-variable condition
/// (Neo4j 42N62): every parser site that rejects an unbound name carries it,
/// so `EngineError::kind()` surfaces `UndefinedVariable` instead of the
/// generic `UnexpectedSyntax` fallback. The tag name matches
/// `ErrorKind::UndefinedVariable` in `relate-error`.
pub const UNDEFINED_VARIABLE_DETAIL: &str = "UndefinedVariable";

/// Parse a Cypher query string into a Statement AST.
pub fn parse(input: &str) -> ParseResult<Statement> {
    parse_with_options(input, crate::lexer::ParseOptions::default())
}

/// Parse a Cypher query string into a Statement AST under
/// parse-affecting preview opt-ins ([`crate::lexer::ParseOptions`]: the
/// ADR-0371 gate set the caller's store resolved from
/// `RELATE_PREVIEW`, threaded here by `relate-front`'s preview
/// admission). [`crate::lexer::ParseOptions::default`] is the dialect
/// floor: every option widens acceptance of a form the floor rejects,
/// never narrows it, so the ungated [`parse`] is exactly
/// `parse_with_options` with all options off. The ADR-0257 size cap rides
/// the constructor (`Parser::new`'s first statement), the parser's one
/// tokenizing site -- not this entry point.
pub fn parse_with_options(
    input: &str,
    options: crate::lexer::ParseOptions,
) -> ParseResult<Statement> {
    let mut parser = Parser::new(input, "query text", options)?;
    parser.parse()
}

/// [`parse_with_options`] with the statement's bound parameters, so a
/// variable-length hop bound written as a parameter (`*1..$n`, gated by
/// `varlen-param-bounds`, ADR-0869) resolves to its integer while the AST is
/// built: everything downstream sees the literal spelling's tree. The result
/// also says whether any bound came from a parameter ([`ParsedStatement`]).
pub fn parse_with_hop_args<'a>(
    input: &'a str,
    options: crate::lexer::ParseOptions,
    hop_args: HopArgs<'a>,
) -> ParseResult<ParsedStatement> {
    let mut parser = Parser::new(input, "query text", options)?;
    parser.hop_params = HopParamState::bound(hop_args);
    let statement = parser.parse()?;
    let hop_param_bounds = parser.hop_params.into_canonical_bounds();
    Ok(ParsedStatement {
        statement,
        hop_param_bounds,
    })
}

/// Parse a bare value expression under explicit parse-affecting preview
/// opt-ins ([`crate::lexer::ParseOptions`]). Used for CIP-261 interpolation
/// embeds: the `{...}` body of an interpolated string literal is a full
/// expression, sub-parsed by [`parse_interp_body`] with the options of the
/// parse that lexed the enclosing statement, so an embed observes the
/// caller's dialect gates instead of silently re-parsing under the floor.
/// `pub(crate)`: its only callers are in this crate (the public floor
/// wrapper [`parse_expression_str`] and the embed sub-parse); it is
/// promoted to `pub` -- with a root re-export beside
/// [`parse`]/[`parse_with_options`] -- when a second crate needs gated
/// expression parsing. The ADR-0257 size cap rides the constructor
/// (`Parser::new`'s first statement), the parser's one tokenizing site --
/// not this entry point.
pub(crate) fn parse_expression_str_with_options(
    input: &str,
    options: crate::lexer::ParseOptions,
) -> ParseResult<Expr> {
    parse_expression_text(input, options, true)
}

/// The interpolation-embed sub-parse: [`parse_expression_str_with_options`]
/// with every node left unspanned, since the fragment's offsets are not
/// positions in the statement (ADR-0800).
pub(crate) fn parse_embedded_expression_str(
    input: &str,
    options: crate::lexer::ParseOptions,
) -> ParseResult<Expr> {
    parse_expression_text(input, options, false)
}

fn parse_expression_text(
    input: &str,
    options: crate::lexer::ParseOptions,
    spans: bool,
) -> ParseResult<Expr> {
    let mut parser = Parser::new(input, "expression text", options)?;
    parser.spans = spans;
    let expr = parser.parse_expression()?;
    if parser.peek().ty != TokenType::EOF {
        return Err(parser
            .error_at_token(parser.peek(), "unexpected trailing input in expression")
            .with_detail("UnexpectedSyntax"));
    }
    Ok(expr)
}

/// Parse a bare value expression on the dialect floor
/// ([`crate::lexer::ParseOptions::default`]) -- the public wrapper for
/// callers with no preview gates to thread; gated callers (and the
/// interpolation-embed sub-parse) use `parse_expression_str_with_options`.
pub fn parse_expression_str(input: &str) -> ParseResult<Expr> {
    parse_expression_str_with_options(input, crate::lexer::ParseOptions::default())
}

/// Parse a bare `<graph type specification body>` -- the `{ ... }` grammar
/// shared by `CREATE GRAPH TYPE`/`ALTER CURRENT GRAPH TYPE`, without the
/// surrounding statement (`canonical` is wrapped in braces here, so callers
/// pass the CIP-180 canonical form's comma-joined contents, no braces of
/// their own). Used by `relate-executor`'s `Graph` to reconstruct a
/// persisted `current_graph_type` model from the snapshot manifest on load
/// -- see `Graph::restore_graph_type_spec`. The ADR-0257 size cap rides the
/// constructor (`Parser::new`'s first statement) and checks the wrapped
/// string -- the exact text this entry point lexes.
pub fn parse_graph_type_body(canonical: &str) -> ParseResult<GraphTypeBody> {
    let wrapped = format!("{{{canonical}}}");
    let mut parser = Parser::new(
        &wrapped,
        "graph type body",
        crate::lexer::ParseOptions::default(),
    )?;
    let (open, body) = parser.parse_graph_type_spec_body()?;
    parser.reject_bare_constraint_drops(&open, &body)?;
    Ok(body)
}

/// CIP-150: the pre-parser option keys Relate recognizes after a
/// `CYPHER [<version>]` clause (besides the version itself). These mirror
/// Neo4j's own pre-parser option vocabulary; Relate validates that a
/// key is recognized and internally consistent but -- since it implements
/// only one query-execution engine/runtime -- doesn't act on any of their
/// values.
const CYPHER_OPTION_KEYS: &[&str] = &[
    "planner",
    "runtime",
    "updatestrategy",
    "expressionengine",
    "replan",
    "connectcomponentsplanner",
    "debug",
    "operatorengine",
];

/// CIP-150 / Neo4j 2026.10: the pre-parser option keys whose *values*
/// carry a constrained vocabulary, with each key's valid values -- the
/// value-side twin of [`CYPHER_OPTION_KEYS`]' 22N07 key check. The one
/// key with a vocabulary today is `runtime`, mirroring the three runtimes
/// of Neo4j's current line (slotted, pipelined, parallel; the CIP-150
/// corpus's accepted `runtime=slotted` examples pin the Cypher-5 side of
/// that set). Relate implements a single engine, so every listed
/// value is accepted-and-ignored; any other value fails with an authored
/// 22N10 error naming the valid set.
const CYPHER_OPTION_VALUES: &[(&str, &[&str])] =
    &[("runtime", &["slotted", "pipelined", "parallel"])];

/// The recursive-descent parser over a borrowed token stream. `'a` is the
/// input query text's lifetime: the [`Token`] literals and [`Self::source`]
/// borrow it (ADR-0505), and the parser — built and dropped inside the
/// parse entry points — never outlives it. The AST it produces stays
/// `'static` (owned strings).
struct Parser<'a> {
    source: &'a str,
    tokens: Vec<Token<'a>>,
    pos: usize,
    /// The clause-level pattern side-effect flags (label/quantifier mixing
    /// state); see [`PatternSideEffectFlags`]. One field so a speculative
    /// parse can snapshot/restore it by plain assignment.
    side_effects: PatternSideEffectFlags,
    /// Nesting depth of `parse_when_query` branch/ELSE bodies currently
    /// being parsed -- 0 outside any such body. While positive, a bare
    /// (non-brace) body's own clause loop (`parse_statement`) must stop at
    /// a following `WHEN` too, not just `ELSE`/EOF/etc, so control returns
    /// to `parse_when_query`'s own loop to see the next branch (CIP-213
    /// `next_conditional_interactions.feature`: `WHEN a THEN RETURN
    /// x WHEN b THEN RETURN y ELSE RETURN z`, no braces anywhere). Scoped
    /// to *this* mechanism only -- a bare `WHEN` appearing after an
    /// ordinary clause outside any WHEN-body context (e.g. `MATCH (n)
    /// WHEN ...`) must remain a hard parse error (CIP-135
    /// syntax_placement.feature [8]/[9]), so this must stay zero there.
    in_when_branch_body: u32,
    /// Nesting depth of `parse_statement` calls -- 0 outside any statement,
    /// 1 while parsing the outermost statement, 2+ while parsing a nested
    /// `EXISTS {}`/`COUNT {}`/`CALL {}` subquery's own statement body. Used
    /// to scope the label-expression mixing flags to one top-level
    /// statement; see `parse_statement`'s doc comment. Also capped at
    /// [`MAX_NESTING_DEPTH`] (ADR-0257) so deeply nested subquery bodies
    /// cannot overflow the stack via pure statement recursion.
    statement_depth: u32,
    /// Current statement-block nesting depth (ADR-0257): incremented on
    /// entering `parse_statement_block`, decremented on exit. Every
    /// statement-nesting cycle funnels through `parse_statement_block` --
    /// CALL/EXISTS/COUNT/COLLECT subquery bodies, brace-enclosed nested
    /// procedure specifications (`{ { ... } }`), and WHEN/ELSE bodies
    /// (`WHEN ... THEN { WHEN ... }`) -- including the cycles that bypass
    /// `parse_statement`, `parse_clause`, and `parse_expression` and so
    /// never engage any other counter (LABS-69: ~3000 nested braces used
    /// to SIGABRT on an 8 MiB release stack). Unlike `statement_depth`,
    /// this counter is *not* consulted for label-mixing scoping, so a
    /// top-level `{ ... }` body incrementing it cannot flip
    /// `is_outer_clause`. Capped at [`MAX_NESTING_DEPTH`].
    block_depth: u32,
    /// Current expression nesting depth (ADR-0257): incremented on entering
    /// `parse_expression` and on each recursive `parse_not` step, decremented
    /// on exit. Every nested expression -- parenthesized constructs, list
    /// literals, map literals, function-call arguments, CASE operands,
    /// comprehension bodies, subquery WHERE/RETURN expressions -- descends
    /// through `parse_expression`, so this one counter bounds all expression
    /// recursion. Also counts recursion cycles that bypass
    /// `parse_expression` but are expression-shaped: unary `-`/`!` chains,
    /// nested label/subpath parens, and nested `LIST<...>`/`ANY<...>`
    /// value-type brackets (see `parse_value_type`). Capped at
    /// [`MAX_NESTING_DEPTH`] (LABS-69).
    expr_depth: u32,
    /// Current clause nesting depth (ADR-0257): incremented on entering
    /// `parse_clause`, decremented on exit. Both callers of `parse_clause`
    /// (`parse_statement`'s body loop and `parse_foreach`'s body loop) are
    /// loops, so the counter returns to baseline after every clause and
    /// only grows with *true* clause nesting. That nesting exists: nested
    /// FOREACH bodies recurse `parse_clause` -> `parse_clause_inner` ->
    /// `parse_foreach` -> `parse_clause`, bypassing `parse_statement`, so
    /// the `statement_depth` cap never engages on that cycle (LABS-69).
    /// Capped at [`MAX_NESTING_DEPTH`].
    clause_depth: u32,
    /// The running total of the nesting counters' weights, in
    /// [`crate::stack_budget`] units (ADR-0982): charged on every counter
    /// enter and released on its exit, refused past `options.stack_budget`.
    stack_cost: u32,
    /// The active comprehension-WHERE context and its one-pass pipe scan,
    /// owned as one unit by [`Parser::with_comprehension_where`].
    comprehension_where: Option<ActiveComprehensionWhere>,
    /// Depth of `EXISTS { … }` bodies currently being parsed. An unbounded
    /// quantified path pattern under REPEATABLE ELEMENTS is safe inside an
    /// existence probe (the probe stops at the first row) and is accepted
    /// there, while a top-level match still rejects it (42N53).
    exists_subquery_depth: u32,
    /// The speculative-probe state — probe depth, the per-(position,
    /// gate) verdict memo, and the node-pattern tree cache — one owner
    /// with the policies documented on it (`parser/speculation.rs`).
    speculation: Speculation,
    /// Nesting depth of pattern-element label/type chain parses (a node
    /// pattern's labels, a relationship pattern's types), guarded by the
    /// `depth_guard_family!` registration below. Inside an element's own
    /// chain a `{` is the element's inline property map, not a map
    /// projection, so the comprehension pipe-ambiguity rule's `{` dead
    /// end must not fire there — `chain_tail_ends_where` gates its
    /// `{` and `]` arms through this; the element parsers scope their
    /// `parse_label_spec` calls
    /// through [`Parser::with_pattern_element_depth`].
    pattern_element_depth: u32,
    /// The parse-affecting preview opt-ins for this parse (see
    /// [`crate::lexer::ParseOptions`]). Set once by `Parser::new` from the
    /// entry point's options; never mutated mid-parse, so nested and
    /// speculative parses all observe one dialect.
    options: crate::lexer::ParseOptions,
    /// Parameterized hop-bound state (ADR-0869, REL8-3435): `Unbound`
    /// outside [`parse_with_hop_args`].
    hop_params: HopParamState<'a>,
    /// Whether token offsets are statement positions, so expression nodes
    /// carry spans (ADR-0800). `false` only for an interpolation embed's
    /// fragment, lexed apart from the statement with its escapes resolved:
    /// its offsets would point into the wrong text, so its nodes stay
    /// unspanned.
    spans: bool,
    /// Which label-mixing accumulator the clause being parsed feeds (see
    /// [`LabelMixTarget`]). Saved and restored around each clause so a
    /// nested subquery body's clauses choose their own side.
    label_mix_target: LabelMixTarget,
}

/// A single postfix accessor (`.prop` or CIP-131's `[<expr>]`) parsed after
/// a SET/REMOVE target's base expression by `Parser::parse_property_target_accessors`.
enum PropertyTargetAccessor {
    Static(SmallName),
    Dynamic(Expr),
}

/// Generates the `enter_*_depth` / `exit_*_depth` / `with_*_depth` triple
/// for one depth-guard counter field (ADR-0257, LABS-69). The four
/// families (`expr_depth`, `clause_depth`, `statement_depth`,
/// `block_depth`) share one mechanically identical shape; generating them
/// from a single definition keeps the balanced-enter/exit property true by
/// construction: `enter` leaves the counter unchanged on error, `exit` is
/// a saturating decrement, and `with` captures `f`'s result (including
/// error propagation), decrements, and only then returns, so no `?` can
/// ever sit between enter and exit. The limit check and error message are
/// byte-identical across families.
macro_rules! depth_guard_family {
    (
        field = $field:ident,
        enter = $enter:ident,
        exit = $exit:ident,
        with = $with:ident,
        weight = $weight:expr,
        enter_doc = $enter_doc:expr,
        exit_doc = $exit_doc:expr,
        with_doc = $with_doc:expr $(,)?
    ) => {
        #[doc = $enter_doc]
        fn $enter(&mut self) -> ParseResult<()> {
            if self.$field >= MAX_NESTING_DEPTH {
                return Err(self.error(format!(
                    "maximum nesting depth of {MAX_NESTING_DEPTH} exceeded"
                )));
            }
            self.charge_stack($weight)?;
            self.$field += 1;
            Ok(())
        }

        #[doc = $exit_doc]
        fn $exit(&mut self) {
            self.$field = self.$field.saturating_sub(1);
            self.stack_cost = self.stack_cost.saturating_sub($weight);
        }

        #[doc = $with_doc]
        fn $with<T>(&mut self, f: impl FnOnce(&mut Self) -> ParseResult<T>) -> ParseResult<T> {
            self.$enter()?;
            let result = f(self);
            self.$exit();
            result
        }
    };
}

/// The running base of [`Parser::parse_postfix`]'s postfix chain, making
/// the namespace-call accumulation invariant structural instead of
/// comment-held.
///
/// While a dot-chain the memoized `scan_dot_chain_for_call` classified as
/// ending in `(` is being accumulated, the base is [`PostfixBase::NsPath`]
/// — a bare namespace-path string with *no* `Expr` — so no postfix arm can
/// observe or rebuild a stale intermediate expression (materializing one
/// per segment cost Θ(n²) in string clones, a parse-time DoS on maximal
/// inputs). Everywhere else the base is [`PostfixBase::Built`].
enum PostfixBase {
    /// A materialized expression, plus its namespace path while it is a
    /// plain dotted path (a `Variable`, or a property chain over one) —
    /// maintained incrementally so a long `a.b.c...` chain costs amortized
    /// O(1) per segment instead of re-walking and re-`format!`ing the
    /// whole chain per dot. `None` once any non-path postfix form
    /// (subscript, map projection, function call) has been applied.
    Built(Expr, Option<String>),
    /// A call-bound dot-chain accumulated as a bare path string. Entered
    /// only under the scan's ends-in-`(` verdict, so mid-chain the token
    /// after each `.ident` is always `.` or `(`, and the chain's
    /// terminating `(` arm — which builds the `FunctionCall` name from
    /// this path — is the only way out.
    NsPath(String),
}

impl<'a> Parser<'a> {
    /// Builds a parser over `source` under one explicit dialect: the
    /// constructor tokenizes the source itself via
    /// [`tokenize_with_options`], so the token stream and the
    /// [`crate::lexer::ParseOptions`] that lexed it are one fact, never two
    /// independently supplied arguments that could disagree. Every entry
    /// point (`parse_with_options`, `parse_expression_str_with_options`,
    /// `parse_graph_type_body`) passes its options here -- the ungated floor
    /// entry points pass [`crate::lexer::ParseOptions::default`] explicitly,
    /// and `parse_with_options` forwards the caller's preview gates -- so a
    /// `Parser` can never exist half-configured.
    ///
    /// The constructor is the parser's only tokenizing site, so the
    /// ADR-0257 admission cap ([`MAX_QUERY_BYTES`]) is structural here, not
    /// a convention each entry point must remember to enforce: the first
    /// statement checks `source.len()` *before* lexing, so adversarial
    /// input cannot amplify into unbounded token allocations (LABS-81: 8
    /// MiB of commas used to become over 520 MB of tokens). `subject` only
    /// labels the input kind in the over-cap error message.
    fn new(
        source: &'a str,
        subject: &str,
        options: crate::lexer::ParseOptions,
    ) -> Result<Self, ParseError> {
        if source.len() > MAX_QUERY_BYTES {
            return Err(ParseError::new(
                format!(
                    "{subject} of {} bytes exceeds the maximum query size of {MAX_QUERY_BYTES} bytes",
                    source.len()
                ),
                1,
                1,
            ));
        }
        let tokens = tokenize_with_options(source, options);
        Ok(Parser {
            source,
            tokens,
            pos: 0,
            side_effects: PatternSideEffectFlags::default(),
            label_mix_target: LabelMixTarget::None,
            in_when_branch_body: 0,
            statement_depth: 0,
            block_depth: 0,
            expr_depth: 0,
            clause_depth: 0,
            stack_cost: 0,
            comprehension_where: None,
            exists_subquery_depth: 0,
            speculation: Speculation::default(),
            pattern_element_depth: 0,
            options,
            hop_params: HopParamState::Unbound,
            spans: true,
        })
    }

    // ---- Token access ----

    /// The synthetic past-the-end EOF sentinel — the one spelling of the
    /// token every out-of-range probe returns. `Token<'static>` covariantly
    /// subtypes to any `Token<'a>`, so one shared empty-literal instance
    /// serves every parse.
    fn eof_token() -> &'static Token<'static> {
        static EOF: std::sync::OnceLock<Token<'static>> = std::sync::OnceLock::new();
        EOF.get_or_init(|| Token::new(TokenType::EOF, "", 0, 0))
    }

    fn peek(&self) -> &Token<'a> {
        self.peek_at(0)
    }

    fn peek_type(&self) -> TokenType {
        self.peek().ty
    }

    /// The one consuming read of the comparison table
    /// ([`TokenType::comparison_spelling`], set and spelling together in
    /// the token layer): the spelling of a comparison operator at the
    /// cursor, consuming its token, or `None` leaving the cursor alone —
    /// every comparison build site with an operator token at the cursor
    /// reads the table through this, never a hand-rolled
    /// peek-then-consume pair. (The one site without a token to read —
    /// simple-CASE's plain-value default, `parse_when_operand_element` —
    /// builds from the table's own [`TokenType::EQUALS`] constant.)
    fn take_comparison_spelling(&mut self) -> Option<(&'static str, u32)> {
        let spelling = self.peek_type().comparison_spelling()?;
        let at = self.start_offset();
        self.next_token();
        Some((spelling, at))
    }

    /// Looks ahead `offset` tokens past the current position (0 == `peek`)
    /// without consuming anything.
    fn peek_at(&self, offset: usize) -> &Token<'a> {
        let idx = self.pos + offset;
        if idx >= self.tokens.len() {
            Self::eof_token()
        } else {
            &self.tokens[idx]
        }
    }

    /// True if the current token is an unescaped case-insensitive identifier
    /// matching `word` (per [`Token::is_bare_ident`]) — the generic probe for
    /// the many contextual keywords that are not reserved words in the lexer:
    /// type grammar words (`VALUE`, `PROPERTY`, `MAP`) and schema/administration
    /// words (`DEFAULT`, `KEY`, ...).
    pub(super) fn peek_is_ident(&self, word: &str) -> bool {
        self.peek_at_is_ident(0, word)
    }

    /// Like [`Self::peek_is_ident`], but `offset` tokens ahead (0 == `peek_is_ident`).
    pub(super) fn peek_at_is_ident(&self, offset: usize, word: &str) -> bool {
        self.peek_at(offset).is_bare_ident(word)
    }

    /// `<keyword> <non-reserved word>` lookahead: `lead` is the keyword
    /// token (`AS`, `WITH`), the second token an unescaped non-reserved
    /// word spelled `word` (`ANALYZER`, `CONSTANT`, `CONSOLIDATED` -- the
    /// set grows with the grammar, so the shape lives once).
    pub(super) fn peek_keyword_word(&self, lead: TokenType, word: &str) -> bool {
        self.peek_type() == lead && self.peek_at(1).is_bare_ident(word)
    }

    /// True if `tok` is an unescaped case-insensitive identifier matching
    /// `word` — delegates to [`Token::is_bare_ident`] for call sites that
    /// already hold the token.
    pub(super) fn token_is_ident(tok: &Token, word: &str) -> bool {
        tok.is_bare_ident(word)
    }

    /// True when the cursor is on the `ALL` set-quantifier spelling
    /// (`count(ALL x)`, `collect(ALL x)`, `RETURN ALL`, `GROUP BY ALL`),
    /// false for the `all(x IN list WHERE predicate)` list-predicate
    /// function: `ALL` immediately followed by `(` is always the function,
    /// the same priority the RETURN/WITH/GROUP-BY modifier readers apply.
    /// The one spelling of that rule, shared by every set-quantifier site so
    /// a nested `all(...)` inside an argument list cannot be swallowed as
    /// the aggregate's quantifier.
    pub(super) fn all_is_set_quantifier(&self) -> bool {
        if self.peek_type() != TokenType::ALL {
            return false;
        }
        // Only `all(<ident> IN ...)` is the list-predicate quantifier;
        // `ALL(1)` / `ALL(n)` is the `ALL` set quantifier followed by a
        // parenthesized expression (matching Neo4j 2026.11, REL8-4053).
        let is_list_quantifier = self.peek_at(1).ty == TokenType::LeftParen
            && self.peek_at(2).ty.is_schema_name()
            && self.peek_at(3).ty == TokenType::IN;
        !is_list_quantifier
    }

    /// Consume and return the current token. The value is cloned out of the
    /// stream because `backup`/`restore_pos` re-read tokens from
    /// `self.tokens` after they have been consumed; with ADR-0505's borrowed
    /// literals that clone is a pointer copy, not a heap allocation (only
    /// the rare owned literal — an escaped string, a formatted error — pays
    /// a String clone here).
    fn next_token(&mut self) -> Token<'a> {
        if self.pos >= self.tokens.len() {
            Self::eof_token().clone()
        } else {
            let tok = self.tokens[self.pos].clone();
            self.pos += 1;
            tok
        }
    }

    fn backup(&mut self) {
        if self.pos > 0 {
            self.pos -= 1;
        }
    }

    fn save_pos(&self) -> usize {
        self.pos
    }

    fn restore_pos(&mut self, pos: usize) {
        self.pos = pos;
    }

    /// Extract a namespace string from an expression.
    /// Returns Some("name") for Variable("name"), or Some("a.b") for nested property accesses
    /// on variables that look like namespace paths.
    fn extract_namespace(expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Variable(name) => Some(name.with_str(str::to_owned)),
            ExprKind::Property(prop) => {
                let name = prop.static_property()?;
                Self::extract_namespace(&prop.expr).map(|mut ns| {
                    expressions::postfix::append_ns_segment(&mut ns, name);
                    ns
                })
            }
            _ => None,
        }
    }

    /// Charge `weight` units of host stack against the budget, or refuse
    /// with the typed nesting error (ADR-0982). With no budget set (every
    /// target but wasm) this is a no-op and ADR-0257's level cap alone
    /// applies. On refusal the running total is unchanged, so a speculative
    /// re-parse at a shallower position is not poisoned.
    fn charge_stack(&mut self, weight: u32) -> ParseResult<()> {
        if let Some(budget) = self.options.stack_budget {
            if self.stack_cost.saturating_add(weight) > budget {
                // No figures: inside an interpolation embed `budget` is the
                // remainder the enclosing parse left, not the build's budget.
                return Err(self.stack_budget_error());
            }
            self.stack_cost += weight;
        }
        Ok(())
    }

    /// The one spelling of the host-stack budget refusal (ADR-0982), tagged
    /// so a probe recognises it (`Verdict::of`).
    fn stack_budget_error(&self) -> ParseError {
        // No figures: inside an interpolation embed the budget is the
        // remainder the enclosing parse left, not the build's budget.
        self.error(
            "maximum nesting depth exceeded: this statement's nesting spends the host \
             stack budget of this build",
        )
        .with_limit(crate::error::ParseLimit::StackBudget)
    }

    /// The options an interpolation-embed sub-parse runs under: the same
    /// gates, with the host-stack budget reduced by what this parser has
    /// already spent (ADR-0982), because the sub-parser's own counters start
    /// at zero while its frames sit on top of this parser's.
    fn embed_options(&self) -> crate::lexer::ParseOptions {
        crate::lexer::ParseOptions {
            stack_budget: self
                .options
                .stack_budget
                .map(|budget| budget.saturating_sub(self.stack_cost)),
            ..self.options
        }
    }

    /// Runs `f` with `weight` units of host stack charged for its duration
    /// (ADR-0982): the construct-level form of the counters' own charge, for
    /// a nesting site whose cost the generic counters do not carry. Released
    /// on every exit path.
    fn with_stack_charge<T>(
        &mut self,
        weight: u32,
        f: impl FnOnce(&mut Self) -> ParseResult<T>,
    ) -> ParseResult<T> {
        self.charge_stack(weight)?;
        let result = f(self);
        self.stack_cost = self.stack_cost.saturating_sub(weight);
        result
    }

    // ---- Top level ----

    depth_guard_family! {
        field = expr_depth,
        enter = enter_expr_depth,
        exit = exit_expr_depth,
        with = with_expr_depth,
        weight = crate::stack_budget::EXPR_WEIGHT,
        enter_doc = "ADR-0257: enter one level of expression nesting. \
            Returns a typed error naming the limit once [`MAX_NESTING_DEPTH`] \
            levels are already active, instead of recursing until the process \
            aborts (LABS-69). On error the counter is left unchanged, so a \
            speculative re-parse at a shallower position is not poisoned.",
        exit_doc = "Pairs with [`Parser::enter_expr_depth`]; must run on \
            every exit path (including error propagation) so \
            backtracking/speculative parses keep the counter balanced.",
        with_doc = "Runs `f` one expression-nesting level deep: the only \
            sanctioned way to guard a recursive expression-shaped parse with \
            `expr_depth`. The enter/exit pair is balanced by construction -- \
            `f`'s result (including error propagation) is captured, the \
            counter is decremented, and only then is the result returned, so \
            no `?` can ever sit between enter and exit.",
    }

    depth_guard_family! {
        field = clause_depth,
        enter = enter_clause_depth,
        exit = exit_clause_depth,
        with = with_clause_depth,
        weight = crate::stack_budget::CLAUSE_WEIGHT,
        enter_doc = "ADR-0257: enter one level of clause nesting. Returns a \
            typed error naming the limit once [`MAX_NESTING_DEPTH`] levels \
            are already active, instead of recursing until the process aborts \
            (LABS-69: nested FOREACH bodies recurse through `parse_clause` \
            without passing through `parse_statement`). On error the counter \
            is left unchanged, so a speculative re-parse at a shallower \
            position is not poisoned.",
        exit_doc = "Pairs with [`Parser::enter_clause_depth`]; must run on \
            every exit path (including error propagation) so sequential \
            clauses in one statement/FOREACH body do not accumulate.",
        with_doc = "[`Parser::with_expr_depth`] for `clause_depth`.",
    }

    depth_guard_family! {
        field = statement_depth,
        enter = enter_statement_depth,
        exit = exit_statement_depth,
        with = with_statement_depth,
        weight = crate::stack_budget::STATEMENT_WEIGHT,
        enter_doc = "ADR-0257: enter one level of statement nesting. Returns \
            a typed error naming the limit once [`MAX_NESTING_DEPTH`] levels \
            are already active, instead of recursing until the process aborts \
            (LABS-69). On error the counter is left unchanged, so a \
            speculative re-parse at a shallower position is not poisoned.",
        exit_doc = "Pairs with [`Parser::enter_statement_depth`]; must run on \
            every exit path (including error propagation) so \
            backtracking/speculative parses keep the counter balanced.",
        with_doc = "[`Parser::with_expr_depth`] for `statement_depth`.",
    }

    depth_guard_family! {
        field = block_depth,
        enter = enter_block_depth,
        exit = exit_block_depth,
        with = with_block_depth,
        weight = crate::stack_budget::BODY_WEIGHT,
        enter_doc = "ADR-0257: enter one level of statement-block nesting. \
            Returns a typed error naming the limit once \
            [`MAX_NESTING_DEPTH`] levels are already active, instead of \
            recursing until the process aborts (LABS-69: braced single \
            queries and WHEN/ELSE bodies recurse through \
            `parse_statement_block` without passing through \
            `parse_statement`, `parse_clause`, or `parse_expression`). On \
            error the counter is left unchanged, so a speculative re-parse \
            at a shallower position is not poisoned.",
        exit_doc = "Pairs with [`Parser::enter_block_depth`]; must run on \
            every exit path (including error propagation) so sequential NEXT \
            stages in one block and backtracking/speculative parses keep the \
            counter balanced.",
        with_doc = "[`Parser::with_expr_depth`] for `block_depth`.",
    }

    depth_guard_family! {
        field = pattern_element_depth,
        enter = enter_pattern_element_depth,
        exit = exit_pattern_element_depth,
        with = with_pattern_element_depth,
        weight = crate::stack_budget::PATTERN_ELEMENT_WEIGHT,
        enter_doc = "Enter one level of pattern-element label/type chain \
            nesting (a node pattern's labels, a relationship pattern's \
            types). Scoped by the element parsers around their \
            `parse_label_spec` calls so the comprehension pipe-ambiguity \
            rule's `{` dead end stays suppressed for exactly that chain \
            (see `chain_tail_ends_where`).",
        exit_doc = "Pairs with [`Parser::enter_pattern_element_depth`]; \
            balanced by construction through \
            [`Parser::with_pattern_element_depth`].",
        with_doc = "Runs `f` one pattern-element chain level deep: the \
            element parsers' one way to scope a `parse_label_spec` call, \
            so the depth is balanced by construction and no `?` can sit \
            between enter and exit.",
    }

    /// Parses an `Integer` token as a `u32` bound (relationship hop count,
    /// path quantifier bound, number of paths/groups) via the checked
    /// [`parse_int_literal`] path. Literals that don't fit are a typed parse
    /// error naming the bound -- never a silent clamp (LABS-81:
    /// `[*99999999999..2]` used to parse as `min_hops = 1`).
    fn parse_u32_bound(&self, tok: &Token, what: &str) -> ParseResult<u32> {
        // Both failures render through the one integer-literal error path,
        // naming the bound.
        let site = IntLiteralSite::Bounded {
            what,
            max: u64::from(u32::MAX),
        };
        let value = parse_int_literal(&tok.literal)
            .map_err(|error| self.int_literal_error(tok, error, site))?;
        u32::try_from(value)
            .map_err(|_| self.int_literal_error(tok, IntLiteralError::Overflow, site))
    }
    /// Type of the token at absolute index `pos` (`EOF` past the end) --
    /// the absolute-index counterpart of [`Self::peek_at`] for
    /// token-level scans, in the idiom of `scan_dot_chain_for_call`.
    fn token_type_at(&self, pos: usize) -> TokenType {
        match self.tokens.get(pos) {
            Some(t) => t.ty,
            None => TokenType::EOF,
        }
    }

    /// Lookahead from `self.pos` without consuming tokens: true when
    /// `target` appears at depth 0 before the closer that ends the
    /// construct opened just before `self.pos` (the caller has already
    /// consumed the opener). Only the bracket kinds in [`BracketSet`]
    /// count toward the depth, so a paren-only scan (inside a call's
    /// argument list) and an all-bracket scan (inside a comprehension
    /// brace, whose source expression can nest brackets and parens) are
    /// explicit per-site choices. The one scan behind
    /// [`Parser::trim_args_have_top_level_from`],
    /// [`Parser::pipe_before_closing_paren`], and
    /// [`Parser::has_pipe_before_matching_brace`].
    fn top_level_token_before_matching_close(
        &self,
        target: TokenType,
        brackets: BracketSet,
    ) -> bool {
        let mut depth = 0usize;
        let mut pos = self.pos;
        loop {
            match self.token_type_at(pos) {
                TokenType::EOF => return false,
                ty if brackets.opens(ty) => depth += 1,
                ty if brackets.closes(ty) => {
                    if depth == 0 {
                        return false; // the construct's own closer
                    }
                    depth -= 1;
                }
                ty if ty == target && depth == 0 => return true,
                _ => {}
            }
            pos += 1;
        }
    }
}

/// The bracket kinds a
/// [`Parser::top_level_token_before_matching_close`] scan counts toward
/// its depth — the per-site choice of which groups are transparent,
/// declared beside the scan it parameterizes.
#[derive(Clone, Copy)]
enum BracketSet {
    /// Only `(` / `)` nest: the scan runs inside a call's argument list.
    Parens,
    /// `{`, `[`, and `(` all nest: the scan runs inside a comprehension
    /// brace, whose source expression can contain brackets and parens.
    AllBrackets,
}

impl BracketSet {
    /// True when `ty` is an opening bracket of one of this set's kinds.
    fn opens(self, ty: TokenType) -> bool {
        match self {
            BracketSet::Parens => ty == TokenType::LeftParen,
            BracketSet::AllBrackets => matches!(
                ty,
                TokenType::LeftBrace | TokenType::LeftBracket | TokenType::LeftParen
            ),
        }
    }

    /// True when `ty` is a closing bracket of one of this set's kinds.
    fn closes(self, ty: TokenType) -> bool {
        match self {
            BracketSet::Parens => ty == TokenType::RightParen,
            BracketSet::AllBrackets => matches!(
                ty,
                TokenType::RightBrace | TokenType::RightBracket | TokenType::RightParen
            ),
        }
    }
}

mod annotations;
mod case;
mod clauses;
mod definitions;
// The error-construction family (`expect`/`expect_detail`, the error
// constructors) — one child-module impl block so the hub stays under
// the 1k-line gate (LABS-311).
mod errors;
mod expressions;
mod interp;
mod is_predicate;
mod labels;
mod literals;
mod map_key;
mod names;
// The operator spellings (ADR-0505 §2) — imported explicitly by the
// submodules that use them (`case`, `expressions`, `is_predicate`,
// `annotations`).
mod operators;
mod patterns;

pub use definitions::literal_argument_mismatch;
pub use patterns::selector_is_selective;
pub use statement::composite_union_arm_inner;
mod schema;
mod search;
mod show;
mod spans;
mod statement;
mod types;
mod value_defs;

// The map-literal key grammar lives in its own leaf; imported here so
// the subtree's `use super::*` glob imports see it unchanged.
use map_key::MapKeyGrammar;

#[cfg(test)]
mod tests;

fn any_quantified_or_rel(elements: &[PatternElement], rel_pred: fn(&RelPattern) -> bool) -> bool {
    elements.iter().any(|e| match e {
        PatternElement::Quantified(_) => true,
        PatternElement::Relationship(rp) => rel_pred(rp),
        PatternElement::Node(_) => false,
    })
}

/// True if any element of a quantified path pattern's operand is itself
/// quantified -- directly (`PatternElement::Quantified`) or via a
/// variable-length/quantified relationship (`RelPattern` with hop bounds,
/// whether legacy `*min..max` or the CIP-28 postfix form) -- which CIP-28
/// forbids (no nested quantification).
fn contains_quantification(elements: &[PatternElement]) -> bool {
    any_quantified_or_rel(elements, RelPattern::is_variable_length)
}

/// True if `elements` contains a *GPM-syntax* quantification -- a
/// quantified path pattern (`((...))+`) or a CIP-28 Form-5 postfix-quantified
/// relationship (`-->+`, `-[]->{1,5}`) -- but *not* the legacy bracket
/// variable-length form (`-[*1..5]->`), which remains legal inside
/// `shortestPath(...)`/`allShortestPaths(...)` (CIP-40 path-selector-mixing
/// scenario 7). Used to reject `QuantifiedPathPatternInShortestPath`
/// (scenario 6).
fn contains_gpm_quantification(elements: &[PatternElement]) -> bool {
    any_quantified_or_rel(elements, RelPattern::is_quantified)
}

// Test-only probe for the CIP-272 map-comprehension lookahead: counts the
// speculative full parses entered for a `{` in expression position. A brace
// with no top-level `|` must never reach that parse (the exponential
// parse-time regression), so the regression test asserts on this count rather
// than on wall-clock time. Thread-local: the test harness runs every test on
// its own thread.
#[cfg(test)]
std::thread_local! {
    static SPECULATIVE_COMPREHENSION_PARSES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}
