use super::*;

impl<'a> Parser<'a> {
    /// Reads a single identifier-like token (variable name, property
    /// name, ...) and returns its literal -- for contexts that need a bare
    /// name without going through the full pattern grammar (`USING`-hint
    /// targets, DDL property lists, the `ALTER CURRENT GRAPH TYPE` body).
    /// `what` names the expected name in the error (`expected <what>, got
    /// ...`). Label names read through `parse_label_name` instead
    /// (ADR-0169).
    ///
    /// Returns a [`SmallName`] built from the borrowed token text — the
    /// one classification point of the wired shape (ADR-0509 §1): the
    /// inline arm (the ~88 % of corpus names) needs no allocation.
    pub(super) fn parse_bare_name(&mut self, what: &str) -> ParseResult<SmallName> {
        self.read_name(what, TokenType::is_ident_like)
            .map(|(name, _)| name)
    }

    /// A comma-separated list of bare identifiers (`a, b, c`) — the shape
    /// the USING hint family reads twice (a JOIN's keys, an INDEX hint's
    /// property list) and other clause parsers read alike. One spelling
    /// of the loop beside its element reader.
    pub(super) fn parse_identifier_list(&mut self) -> ParseResult<Vec<SmallName>> {
        self.parse_name_list(Self::parse_bare_name, "identifier")
    }

    /// [`Parser::parse_identifier_list`] for a list of property keys (an
    /// index hint's property list): each name is also a valid token name.
    pub(super) fn parse_property_key_list(&mut self) -> ParseResult<Vec<SmallName>> {
        self.parse_name_list(Self::parse_property_key_name, "property name")
    }

    /// One `variable.property` term of an index's property list: the
    /// variable is skipped, the property read as a symbolic name.
    pub(super) fn parse_dotted_property_name(&mut self, what: &str) -> ParseResult<SmallName> {
        self.next_token(); // variable name (skip)
        self.expect(TokenType::Dot)?;
        self.parse_property_key_name(what)
    }

    /// [`Parser::parse_property_key_list`] over `variable.property` terms
    /// (`ON (n.a, n.b)`, `ON EACH [n.a, n.b]`).
    pub(super) fn parse_dotted_property_list(&mut self) -> ParseResult<Vec<SmallName>> {
        self.parse_name_list(Self::parse_dotted_property_name, "property name")
    }

    /// The one comma-separated name-list loop, over the element `read`er.
    fn parse_name_list(
        &mut self,
        read: fn(&mut Self, &str) -> ParseResult<SmallName>,
        what: &str,
    ) -> ParseResult<Vec<SmallName>> {
        let mut names = Vec::new();
        loop {
            names.push(read(self, what)?);
            if self.peek_type() == TokenType::Comma {
                self.next_token();
                continue;
            }
            break;
        }
        Ok(names)
    }

    /// Reads one symbolic-name token (`TokenType::is_schema_name()`: an
    /// `Identifier` or any keyword, ADR-0191) and returns its literal as
    /// written; anything else is `expected <what>, got ...`. The
    /// consume-or-error counterpart of `parse_bare_name` for the
    /// ADR-0191-widened slots: every symbolic-name reject read (SEARCH /
    /// SCORE AS / SET / REMOVE / FOREACH / CALL scope / REPORT STATUS AS /
    /// LET variables, map-projection items, reduce
    /// head variables, ...) routes through here so the check stays
    /// single-sourced. Like [`Parser::parse_bare_name`], the returned
    /// [`SmallName`] is classified once here, from the borrowed token
    /// text (ADR-0509 §1).
    pub(super) fn parse_schema_name(&mut self, what: &str) -> ParseResult<SmallName> {
        self.read_name(what, TokenType::is_schema_name)
            .map(|(name, _)| name)
    }

    /// The one consume-or-reject body of the name readers: consumes the next
    /// token, rejects one `spells_name` refuses with `expected <what>, got
    /// ...`, and returns the classified [`SmallName`] with the token it came
    /// from (for a caller that checks or positions on it).
    fn read_name(
        &mut self,
        what: &str,
        spells_name: fn(TokenType) -> bool,
    ) -> ParseResult<(SmallName, Token<'a>)> {
        let tok = self.next_token();
        if !spells_name(tok.ty) {
            return Err(
                self.error_at_token(&tok, format!("expected {what}, got {:?}", tok.literal))
            );
        }
        Ok((SmallName::from_name(&tok.literal), tok))
    }

    /// Reads the alias token after `AS` and returns its literal as
    /// written. ADR-0191: any keyword is a symbolic name after `AS` --
    /// nothing else has a meaning directly after it -- so every
    /// `AS <alias>` site (RETURN/WITH items, UNWIND, LOAD CSV, CALL/SHOW
    /// ... YIELD, REPORT STATUS AS) reads through the one symbolic-name
    /// read (`parse_schema_name`) and the check stays single-sourced.
    pub(super) fn parse_alias_after_as(&mut self) -> ParseResult<SmallName> {
        self.parse_schema_name("alias after AS")
    }

    /// Reads one label or relationship-type name token and returns its
    /// literal as written. ADR-0169: any keyword is accepted
    /// (`TokenType::is_schema_name`), so `:Order` and `` :`Order` `` name
    /// the same label. The label counterpart of `parse_bare_name`, which
    /// stays on `is_ident_like()` for variables and other names.
    pub(super) fn parse_label_name(&mut self) -> ParseResult<SmallName> {
        self.parse_token_name("a label name", TokenType::is_schema_name)
    }

    /// Reads one property-key name after a `.`: a symbolic name that is
    /// also a valid token name. The property-key counterpart of
    /// [`Parser::parse_label_name`]; variables and aliases read through
    /// `parse_schema_name` instead and may be empty.
    pub(super) fn parse_property_key_name(&mut self, what: &str) -> ParseResult<SmallName> {
        self.parse_token_name(what, TokenType::is_schema_name)
    }

    /// [`Parser::parse_property_key_name`] restricted to an identifier-like
    /// name ([`Parser::parse_bare_name`]): only `property_exists`'s bare
    /// second argument reads this; DDL property lists take any keyword.
    pub(super) fn parse_bare_property_key_name(&mut self, what: &str) -> ParseResult<SmallName> {
        self.parse_token_name(what, TokenType::is_ident_like)
    }

    /// The one validating read of a label, relationship-type or property-key
    /// name: [`Parser::read_name`] followed by [`Parser::check_token_name`],
    /// so no name read can skip the token-name rule (ADR-1027).
    fn parse_token_name(
        &mut self,
        what: &str,
        spells_name: fn(TokenType) -> bool,
    ) -> ParseResult<SmallName> {
        let (name, tok) = self.read_name(what, spells_name)?;
        self.check_token_name(&tok)?;
        Ok(name)
    }

    /// Fails at `tok` with the token-name refusal (the predicate and the
    /// message, status included, are `relate_core`'s) when its literal is
    /// not a valid token name.
    pub(super) fn check_token_name(&self, tok: &Token) -> ParseResult<()> {
        if relate_core::is_valid_token_name(&tok.literal) {
            return Ok(());
        }
        Err(self.error_at_token(tok, relate_core::invalid_token_name_message(&tok.literal)))
    }

    /// Parses one label/type atom: a label name (a keyword included,
    /// ADR-0169), or a `$(<expr>)`/`$all(<expr>)`/`$any(<expr>)` dynamic
    /// label/type name, optionally quantified (CIP-249/156/221 in label
    /// expressions and colon chains, CIP-162 in SET/REMOVE label items). A
    /// dynamic atom is not one of CIP-14's legacy-vs-GQL "mixing" operator
    /// symbols (`&`, `|`, `!`, `%`) -- it combines freely with a legacy
    /// colon-conjunction elsewhere in the same clause (CIP-156
    /// `09-general-examples.feature` scenarios 5/6) -- so this records no
    /// label-mixing state.
    pub(super) fn parse_label_atom(&mut self) -> ParseResult<LabelExpr> {
        let Some(quantifier) = self.dynamic_label_quantifier() else {
            return Ok(LabelExpr::Label(self.parse_label_name()?));
        };
        self.next_token(); // consume the '$' parameter token (empty/"all"/"any")
        self.next_token(); // consume (
                           // The atom's inner expression is a full expression context, not
                           // part of the element's own label/type chain: a comprehension
                           // nested here resolves its `|` ambiguity as an expression would,
                           // so the element-chain scope (pattern_element_depth, which
                           // suppresses the `{` dead-end for the chain's own inline
                           // property map) must not leak into it.
        let element_depth = self.pattern_element_depth;
        self.pattern_element_depth = 0;
        let expr = self.parse_expression();
        self.pattern_element_depth = element_depth;
        let expr = expr?;
        self.expect(TokenType::RightParen)?;
        Ok(LabelExpr::Dynamic(DynamicLabelExpr {
            expr: Box::new(expr),
            quantifier,
        }))
    }

    /// First-token check of `parse_label_atom`: true if the current token
    /// starts a label atom -- a label name or a `$(`/`$all(`/`$any(`
    /// dynamic opener.
    pub(super) fn peek_starts_label_atom(&self) -> bool {
        self.peek_type().is_schema_name() || self.dynamic_label_quantifier().is_some()
    }

    /// If the current token is a `$(`/`$all(`/`$any(` dynamic label
    /// expression opener, returns its quantifier. `$all`/`$any` are matched
    /// case-insensitively per CIP-221's `<dynamic label expression
    /// quantifier> ::= ALL | ANY`.
    pub(super) fn dynamic_label_quantifier(&self) -> Option<DynamicLabelQuantifier> {
        self.dynamic_label_quantifier_at(0)
    }

    /// [`Parser::dynamic_label_quantifier`] for the token `offset` ahead:
    /// the dynamic label/type atom opener (`$(`/`$all(`/`$any(`) and the
    /// quantifier it spells, if any. One check shared by the atom reader
    /// (`parse_label_atom`), the label-starter lookahead
    /// (`peek_can_start_label_expr_at`) and the colon-chain detection
    /// (`parse_label_expr_body`).
    pub(super) fn dynamic_label_quantifier_at(
        &self,
        offset: usize,
    ) -> Option<DynamicLabelQuantifier> {
        if self.peek_at(offset).ty != TokenType::Parameter
            || self.peek_at(offset + 1).ty != TokenType::LeftParen
        {
            return None;
        }
        // The opener token is bound once — the sentinel check and the
        // spelling arms read the same token, not two peeks.
        let opener = self.peek_at(offset);
        let literal = &opener.literal;
        if opener.is_dynamic_opener_sentinel() {
            Some(DynamicLabelQuantifier::Default)
        } else if literal.eq_ignore_ascii_case("all") {
            Some(DynamicLabelQuantifier::All)
        } else if literal.eq_ignore_ascii_case("any") {
            Some(DynamicLabelQuantifier::Any)
        } else {
            None
        }
    }
}
