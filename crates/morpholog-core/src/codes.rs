//! The public code of every finding `check` can report.
//!
//! A code is a promise to whoever matches on it: never renamed, and never given another
//! meaning. So each is written out here, and renaming a variant leaves its code alone.

use crate::{Lint, ValidationError};

macro_rules! codes {
    ($finding:ident { $($variant:ident => $code:literal,)+ }) => {
        impl $finding {
            /// Every code a finding of this kind can have.
            pub const CODES: &'static [&'static str] = &[$($code),+];

            /// The finding's public code.
            pub fn code(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => $code,)+
                }
            }
        }
    };
}

codes!(ValidationError {
    Undeclared => "undeclared",
    ArityMismatch => "arity_mismatch",
    DuplicateDecl => "duplicate_declaration",
    ArgKindMismatch => "argument_kind_mismatch",
    MultipleEffectiveClauses => "multiple_effective_clauses",
    EffectiveDateIsAKey => "effective_date_is_a_key",
    EffectiveDateNotATime => "effective_date_not_a_time",
    DisciplineOnDerived => "discipline_on_derived",
    UnknownTotalityTarget => "unknown_totality_target",
    DuplicateRuleName => "duplicate_rule_name",
    DerivedInRule => "derived_in_rule",
    UnorderedExtremum => "unordered_extremum",
    WildcardAsValue => "wildcard_as_value",
    InvalidValueExtraction => "invalid_value_extraction",
    OperandKindMismatch => "operand_kind_mismatch",
    NoArithRule => "arithmetic_undefined",
    BuiltinKind => "builtin_argument_kind",
    AbsKind => "abs_argument_kind",
    RoundQuantumNotPositive => "round_quantum_not_positive",
    CalendarSpanNotDeclarable => "calendar_span_not_declarable",
    CalendarSpanEscapesExpression => "calendar_span_escapes_expression",
    BuiltinArity => "builtin_arity",
    DigestArgumentKind => "digest_argument_kind",
    PeriodSpanNotPositive => "period_span_not_positive",
    PeriodIndexNotWhole => "period_index_not_whole",
    PeriodsUnbounded => "periods_unbounded",
    CondBranchKindMismatch => "if_branch_kind_mismatch",
    EqualityKindMismatch => "equality_kind_mismatch",
    VariableKindConflict => "variable_kind_conflict",
    ActorNotAvailable => "actor_not_available",
    DecisionTimeNotAvailable => "decision_time_not_available",
    DecisionTimeAsName => "decision_time_as_name",
    DecisionTimeMatched => "decision_time_matched",
    NestingTooDeep => "nesting_too_deep",
    UnboundVariable => "unbound_variable",
    BoundInSomeBranches => "bound_in_some_branches",
    XorBindsName => "xor_binds_name",
    QuantifierNameInUse => "quantifier_name_in_use",
    DerivedValueNotAKey => "derived_value_not_a_key",
    DerivedValueOutOfPlace => "derived_value_out_of_place",
    DefinitionNameCollision => "definition_name_collision",
    DefinitionNameIsBuiltin => "definition_name_is_builtin",
    DefinitionCycle => "definition_cycle",
    RecursionNotBounded => "recursion_not_bounded",
    PartialContradictsTotality => "partial_contradicts_totality",
    UnresolvedDefinitionCall => "definition_where_predicate_required",
    DefinitionKindUnknown => "definition_kind_unknown",
    DefinitionYieldsValue => "definition_yields_value",
    DefinitionYieldsNoValue => "definition_yields_no_value",
    InSourceShape => "in_source_not_a_collection",
    DeclaredKindsMisaligned => "declared_kinds_misaligned",
    RowDeclaration => "row_declaration",
    RowLoop => "row_loop",
    ParameterNotReferenced => "parameter_not_referenced",
    DuplicateParameter => "duplicate_parameter",
    DuplicateArgName => "duplicate_field",
    PreNotAvailable => "pre_not_available",
    DisciplineUnknownField => "discipline_unknown_field",
    DisciplineVacuousKeys => "discipline_vacuous_keys",
    DisciplineDuplicateClause => "discipline_duplicate_clause",
    DisciplinePointerCannotBeAppendOnly => "pointer_cannot_be_append_only",
    DisciplineLineageUnfit => "lineage_unfit",
    DisciplineSupersededWithoutPointer => "superseded_without_pointer",
    RetractsAppendOnly => "retracts_append_only",
    DisciplineNotLowered => "discipline_not_lowered",
    GeneratedNotFaithful => "generated_not_faithful",
    SumSeedNotFaithful => "sum_seed_not_faithful",
    InvariantVersionNotOne => "invariant_version_not_one",
});

codes!(Lint {
    WildcardedCallUnderSum => "wildcarded_call_under_sum",
    HiddenNameUnderSum => "hidden_name_under_sum",
    OverlappingOrUnderSum => "overlapping_or_under_sum",
    NameNotShared => "name_not_shared",
    GateVsInvariant => "gate_vs_invariant",
    UnsuppliedAntecedent => "unsupplied_antecedent",
    GoverningSelectionWithoutTotality => "governing_selection_without_totality",
    EffectiveWithoutDeclaredTotality => "effective_without_declared_totality",
    CaseWiderThanClaim => "case_wider_than_claim",
    SharedWriter => "shared_writer",
    ChangeRechecksHistory => "change_rechecks_history",
    ClientName => "name_refused_by_client",
    RequireRematch => "require_rematch",
    NameUsedOnce => "name_used_once",
    RowsChangeOneFigure => "rows_change_one_figure",
    LargeGrid => "large_grid",
    BindOnlyToRetract => "bind_only_to_retract",
});
