//! Source locations that survive parsing.
//!
//! The kernel IR carries no byte offsets, since a `Program` need not come from source. The
//! [`SourceMap`] remembers where each declaration and each top-level transformation statement
//! came from, so a [`ValidationError`] or [`Lint`] can be shown against the `.morph` text.
//!
//! A statement nested in a `for` gets the `for`'s span; there are no sub-expression spans.
//! Findings the map cannot place, such as a generated discipline invariant, resolve to `None`.

use std::collections::HashMap;

use morpholog_core::{Lint, ValidationContext, ValidationError, VocabularyKind};

use crate::diagnostics::Span;

/// The kind of top-level declaration a span belongs to. Names are unique per kind, not across
/// kinds: an invariant and a transformation can share a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeclKind {
    Predicate,
    Intent,
    Definition,
    Invariant,
    Transformation,
    DerivedClaim,
}

impl DeclKind {
    /// The kind's name in `check --json`.
    pub fn name(self) -> &'static str {
        match self {
            DeclKind::Predicate => "predicate",
            DeclKind::Intent => "intent",
            DeclKind::Definition => "definition",
            DeclKind::Invariant => "invariant",
            DeclKind::Transformation => "transformation",
            DeclKind::DerivedClaim => "derived",
        }
    }
}

/// Where a finding belongs: the declaration it concerns, and the span to show, which is the
/// declaration or a part of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub kind: DeclKind,
    pub name: String,
    pub span: Span,
}

/// Byte-offset spans for one parsed programme, keyed the way findings
/// refer back to source: by declaration kind and name, plus the
/// position of each top-level statement within a transformation body
/// and of each discipline clause on a predicate.
#[derive(Debug, Default)]
pub struct SourceMap {
    decls: HashMap<DeclKind, HashMap<String, Span>>,
    statements: HashMap<String, Vec<Span>>,
    clauses: HashMap<String, Vec<Span>>,
}

impl SourceMap {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn insert_decl(&mut self, kind: DeclKind, name: &str, span: Span) {
        self.decls
            .entry(kind)
            .or_default()
            .insert(name.to_string(), span);
    }

    pub(crate) fn insert_statements(&mut self, transformation: &str, spans: Vec<Span>) {
        self.statements.insert(transformation.to_string(), spans);
    }

    pub(crate) fn insert_clauses(&mut self, predicate: &str, spans: Vec<Span>) {
        self.clauses.insert(predicate.to_string(), spans);
    }

    /// The span of a declaration, if this programme declared it in
    /// source. Generated names (discipline invariants) are absent.
    pub fn decl_span(&self, kind: DeclKind, name: &str) -> Option<Span> {
        self.decls.get(&kind)?.get(name).cloned()
    }

    /// The span of the `index`-th (0-based) top-level statement in a
    /// transformation's body. A statement nested in a `for` is covered
    /// by the `for`'s own span.
    pub fn statement_span(&self, transformation: &str, index: usize) -> Option<Span> {
        self.statements.get(transformation)?.get(index).cloned()
    }

    /// The place of a whole declaration, if this programme declared it in source.
    pub fn place(&self, kind: DeclKind, name: &str) -> Option<Place> {
        Some(Place {
            kind,
            name: name.to_string(),
            span: self.decl_span(kind, name)?,
        })
    }

    /// A declaration's place, narrowed to the part of it at `span` when there is one.
    fn part(&self, kind: DeclKind, name: &str, span: Option<Span>) -> Option<Place> {
        let whole = self.place(kind, name)?;
        Some(Place {
            span: span.unwrap_or_else(|| whole.span.clone()),
            ..whole
        })
    }

    /// Place a validation error, through its context or the
    /// declaration it names. `None` when it has no place in the source, such as a generated
    /// invariant or a name this programme never declared.
    pub fn place_error(&self, error: &ValidationError) -> Option<Place> {
        match error {
            ValidationError::Undeclared { context, .. }
            | ValidationError::ArityMismatch { context, .. }
            | ValidationError::ArgKindMismatch { context, .. }
            | ValidationError::OperandKindMismatch { context, .. }
            | ValidationError::UnorderedExtremum { context, .. }
            | ValidationError::WildcardAsValue { context }
            | ValidationError::InvalidValueExtraction { context, .. }
            | ValidationError::DerivedValueNotAKey { context, .. }
            | ValidationError::DerivedValueOutOfPlace { context, .. }
            | ValidationError::SumSeedNotFaithful { context, .. }
            | ValidationError::InvariantVersionNotOne { context, .. }
            | ValidationError::DerivedInRule { context, .. }
            | ValidationError::NoArithRule { context, .. }
            | ValidationError::CondBranchKindMismatch { context, .. }
            | ValidationError::PeriodSpanNotPositive { context, .. }
            | ValidationError::PeriodIndexNotWhole { context, .. }
            | ValidationError::PeriodsUnbounded { context, .. }
            | ValidationError::BuiltinArity { context, .. }
            | ValidationError::DigestArgumentKind { context, .. }
            | ValidationError::BuiltinKind { context, .. }
            | ValidationError::AbsKind { context, .. }
            | ValidationError::RoundQuantumNotPositive { context, .. }
            | ValidationError::EqualityKindMismatch { context, .. }
            | ValidationError::VariableKindConflict { context, .. }
            | ValidationError::ActorNotAvailable { context }
            | ValidationError::DecisionTimeNotAvailable { context }
            | ValidationError::DecisionTimeAsName { context, .. }
            | ValidationError::DecisionTimeMatched { context, .. }
            | ValidationError::NestingTooDeep { context }
            | ValidationError::UnboundVariable { context, .. }
            | ValidationError::BoundInSomeBranches { context, .. }
            | ValidationError::XorBindsName { context, .. }
            | ValidationError::QuantifierNameInUse { context, .. }
            | ValidationError::UnresolvedDefinitionCall { context, .. }
            | ValidationError::DefinitionYieldsValue { context, .. }
            | ValidationError::DefinitionYieldsNoValue { context, .. }
            | ValidationError::InSourceShape { context }
            | ValidationError::RowLoop { context, .. }
            | ValidationError::PreNotAvailable { context }
            | ValidationError::CalendarSpanEscapesExpression { context, .. }
            | ValidationError::RetractsAppendOnly { context, .. }
            // Points at the top-level statement holding the duplicate; inside a `for`, the `for`.
            | ValidationError::DuplicateRuleName { context, .. } => self.context_place(context),
            ValidationError::DuplicateDecl { vocabulary, name } => {
                let kind = match vocabulary {
                    VocabularyKind::Predicate => DeclKind::Predicate,
                    VocabularyKind::Intent => DeclKind::Intent,
                    VocabularyKind::Definition => DeclKind::Definition,
                    VocabularyKind::Derived => DeclKind::DerivedClaim,
                };
                self.place(kind, name)
            }
            // On the predicate, which is where `partial` is written.
            ValidationError::PartialContradictsTotality { predicate, .. } => {
                self.place(DeclKind::Predicate, predicate)
            }
            // On the invariant: the unknown predicate has no declaration to point at.
            ValidationError::UnknownTotalityTarget { invariant, .. } => {
                self.place(DeclKind::Invariant, invariant)
            }
            ValidationError::DefinitionNameCollision { name }
            | ValidationError::DefinitionNameIsBuiltin { name }
            | ValidationError::DefinitionKindUnknown { definition: name } => {
                self.place(DeclKind::Definition, name)
            }
            ValidationError::DeclaredKindsMisaligned {
                transformation: name,
                ..
            }
            | ValidationError::RowDeclaration {
                transformation: name,
                ..
            } => self.place(DeclKind::Transformation, name),
            ValidationError::DefinitionCycle { names } => names
                .iter()
                .find_map(|n| self.place(DeclKind::Definition, n)),
            ValidationError::ParameterNotReferenced { definition, .. }
            | ValidationError::RecursionNotBounded { definition, .. }
            | ValidationError::DuplicateParameter { definition, .. } => {
                self.place(DeclKind::Definition, definition)
            }
            ValidationError::DuplicateArgName {
                vocabulary, name, ..
            } => {
                let kind = match vocabulary {
                    VocabularyKind::Intent => DeclKind::Intent,
                    _ => DeclKind::Predicate,
                };
                self.place(kind, name)
            }
            // On the predicate, where the author wrote the clause, not the generated invariant.
            ValidationError::MultipleEffectiveClauses { predicate }
            | ValidationError::EffectiveDateIsAKey { predicate, .. }
            | ValidationError::EffectiveDateNotATime { predicate, .. }
            | ValidationError::DisciplineOnDerived { predicate }
            | ValidationError::DisciplineUnknownField { predicate, .. }
            | ValidationError::DisciplineVacuousKeys { predicate }
            | ValidationError::DisciplinePointerCannotBeAppendOnly { predicate }
            | ValidationError::DisciplineSupersededWithoutPointer { predicate }
            | ValidationError::DisciplineNotLowered { predicate, .. } => {
                self.place(DeclKind::Predicate, predicate)
            }
            ValidationError::DisciplineDuplicateClause { predicate, clause } => {
                let clause = self.clauses.get(predicate).and_then(|s| s.get(*clause));
                self.part(DeclKind::Predicate, predicate, clause.cloned())
            }
            ValidationError::DisciplineLineageUnfit { pointer, .. } => {
                self.place(DeclKind::Predicate, pointer)
            }
            // Generated items have no source; only hand-built IR alters one.
            ValidationError::GeneratedNotFaithful { .. } => None,
            // Only hand-built IR can declare a CalendarSpan argument; point at the declaration.
            ValidationError::CalendarSpanNotDeclarable { declaration, .. } => self
                .place(DeclKind::Predicate, declaration)
                .or_else(|| self.place(DeclKind::Intent, declaration)),
        }
    }

    /// Place a lint.
    pub fn place_lint(&self, lint: &Lint) -> Option<Place> {
        match lint {
            Lint::GateVsInvariant { invariant, .. }
            | Lint::ChangeRechecksHistory { invariant, .. }
            | Lint::UnsuppliedAntecedent { invariant, .. }
            | Lint::GoverningSelectionWithoutTotality { invariant, .. }
            | Lint::CaseWiderThanClaim { invariant, .. } => {
                self.place(DeclKind::Invariant, invariant)
            }
            // On the declaration whose name the client would refuse.
            Lint::ClientName { owner, .. } => {
                let (kind, name) = owner.rsplit_once('`')?.0.rsplit_once('`')?;
                let kind = if kind.contains("predicate") {
                    DeclKind::Predicate
                } else if kind.contains("intent") {
                    DeclKind::Intent
                } else {
                    DeclKind::Transformation
                };
                self.place(kind, name)
            }
            // On the predicate: its effective-dating clause is the line the author can act on.
            Lint::EffectiveWithoutDeclaredTotality { predicate } => {
                self.place(DeclKind::Predicate, predicate)
            }
            // On this programme's transformation; the message names the other programme.
            Lint::SharedWriter { transformation, .. } => {
                self.place(DeclKind::Transformation, transformation)
            }
            // On the rule that holds the sum, the grid or the name.
            Lint::WildcardedCallUnderSum { owner, .. }
            | Lint::HiddenNameUnderSum { owner, .. }
            | Lint::OverlappingOrUnderSum { owner, .. }
            | Lint::NameNotShared { owner, .. }
            | Lint::LargeGrid { owner, .. } => {
                let (kind, name) = owner.rsplit_once('`')?.0.rsplit_once('`')?;
                let kind = if kind.contains("transformation") {
                    DeclKind::Transformation
                } else if kind.contains("invariant") {
                    DeclKind::Invariant
                } else if kind.contains("derived") {
                    DeclKind::DerivedClaim
                } else {
                    DeclKind::Definition
                };
                self.place(kind, name)
            }
            // On the bind, which the pattern retract makes unnecessary.
            Lint::BindOnlyToRetract {
                transformation,
                bind,
                ..
            } => self.part(
                DeclKind::Transformation,
                transformation,
                self.statement_span(transformation, *bind),
            ),
            Lint::NameUsedOnce {
                transformation,
                statement,
                ..
            }
            | Lint::RowsChangeOneFigure {
                transformation,
                statement,
                ..
            } => self.part(
                DeclKind::Transformation,
                transformation,
                self.statement_span(transformation, *statement),
            ),
            // On the statement that matches afresh, where the fix (or the rename) goes.
            Lint::RequireRematch {
                transformation,
                again,
                ..
            } => self.part(
                DeclKind::Transformation,
                transformation,
                self.statement_span(transformation, *again),
            ),
        }
    }

    fn context_place(&self, context: &ValidationContext) -> Option<Place> {
        match context {
            ValidationContext::Invariant { name } => self.place(DeclKind::Invariant, name),
            ValidationContext::Transformation { name, statement } => self.part(
                DeclKind::Transformation,
                name,
                statement.and_then(|index| self.statement_span(name, index)),
            ),
            ValidationContext::DerivedClaim { predicate } => {
                self.place(DeclKind::DerivedClaim, predicate)
            }
            ValidationContext::Definition { name } => self.place(DeclKind::Definition, name),
        }
    }
}
