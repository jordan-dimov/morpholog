//! Programme-level validation. Owns the [`ValidationError`] vocabulary
//! and merges several passes into one error list: a definition-cycle
//! check and a nesting-depth guard (both first, so later recursive walks
//! cannot loop or overflow), name-level declaration and discipline
//! checks, and the static-check traversal in [`crate::check`].
//!
//! Called via [`crate::Program::validate`]. Strict: undeclared
//! predicates and intents are errors. Every error is collected, so an
//! author fixing a programme sees the whole list at once.

use crate::analysis::ParamKind;
use crate::eval::EvalError;
use crate::ir::{
    Arity, DefinitionName, PredicateArgKind, Program, Prop, Stmt, SumSeed, Transformation,
    ValueExpr, Var,
};
use crate::propose::Transition;
use crate::state::{ClaimInstance, EvalValue, State};
use std::collections::{BTreeMap, HashMap};

/// The input contracts validation established: per transformation,
/// each parameter's [`ParamKind`] in declaration order.
pub(crate) type Contracts = BTreeMap<String, Vec<(Var, ParamKind)>>;

/// Proof-of-validity handle: a [`Program`] that passed
/// [`Program::validate`], with the facts validation established about
/// it. The only way to obtain one is [`Program::validated`], which fails
/// if validation reports errors.
///
/// The analysis accessors ([`crate::transformation_param_kinds`],
/// [`crate::transformation_arg_schema`]) read the transformations' input
/// contracts off it, so they neither re-validate nor walk the programme
/// again.
#[derive(Debug, Clone)]
pub struct ValidatedProgram<'a> {
    program: &'a Program,
    contracts: Contracts,
}

impl<'a> ValidatedProgram<'a> {
    /// Borrow the underlying programme.
    pub fn as_program(&self) -> &'a Program {
        self.program
    }

    /// Wraps a programme that has just passed validation, with the
    /// contracts that validation observed. Crate-private so
    /// [`Program::validated`] stays the only way in.
    pub(crate) fn from_validated(program: &'a Program, contracts: Contracts) -> Self {
        Self { program, contracts }
    }

    /// The named transformation's input contract, as validation
    /// observed it. `None` when no transformation has that name.
    pub(crate) fn contract(&self, name: &str) -> Option<&[(Var, ParamKind)]> {
        self.contracts.get(name).map(Vec::as_slice)
    }

    /// Whether the invariant named `name` holds in `state`. `pre_state`
    /// is the state before a transition, for invariants that use
    /// `pre(...)`. `Ok(None)` when no invariant has that name.
    pub fn eval_invariant(
        &self,
        name: &str,
        state: &State,
        pre_state: Option<&State>,
    ) -> Result<Option<bool>, EvalError> {
        let Some(inv) = self.program.invariant(name) else {
            return Ok(None);
        };
        crate::derive::eval_invariant(inv, state, pre_state, &self.program.definitions).map(Some)
    }

    /// The rows of the derived claim computing `predicate`, in a
    /// deterministic order. `Ok(None)` when nothing derives it.
    pub fn enumerate_derived(
        &self,
        predicate: &str,
        state: &State,
    ) -> Result<Option<Vec<ClaimInstance>>, EvalError> {
        self.enumerate_derived_where(predicate, state, &[])
    }

    /// The rows of [`ValidatedProgram::enumerate_derived`] whose argument
    /// at each position in `filters` equals the value beside it. A filter
    /// on a key computes that key's figures alone, so a figure that fails
    /// under another key is not met. Where
    /// [`ValidatedProgram::derived_read`] gives a read, the other keys are
    /// not matched either; where it gives none they are, and one that
    /// fails there fails the read.
    pub fn enumerate_derived_where(
        &self,
        predicate: &str,
        state: &State,
        filters: &[(usize, EvalValue)],
    ) -> Result<Option<Vec<ClaimInstance>>, EvalError> {
        let Some(derived) = self.program.derived_claim(predicate) else {
            return Ok(None);
        };
        crate::derive::enumerate_derived(derived, state, &self.program.definitions, filters)
            .map(Some)
    }

    /// For an adapter: an act whose body reads every claim that
    /// [`ValidatedProgram::enumerate_derived_where`] reads under the same
    /// `filters`, with the transition that proposes it, so a load keyed
    /// for the one serves the other. It is never proposed. `None` when the
    /// read is not keyed: no filter is on a key, or it cannot be shown
    /// that the other keys leave this one's rows alone.
    pub fn derived_read(
        &self,
        predicate: &str,
        filters: &[(usize, EvalValue)],
    ) -> Option<(Transformation, Transition)> {
        let derived = self.program.derived_claim(predicate)?;
        crate::derive::keyed_read(derived, &self.program.definitions, filters)
    }
}

/// Which declared vocabulary a validation error refers to. Several
/// errors (undeclared, arity, duplicate, arg kind) apply to more than
/// one vocabulary; their `vocabulary` field names which in the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VocabularyKind {
    Predicate,
    Intent,
    Definition,
    Derived,
}

impl std::fmt::Display for VocabularyKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VocabularyKind::Predicate => write!(f, "predicate"),
            VocabularyKind::Intent => write!(f, "intent"),
            VocabularyKind::Definition => write!(f, "definition"),
            VocabularyKind::Derived => write!(f, "derived claim"),
        }
    }
}

/// Where in a programme a validation error was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationContext {
    Invariant {
        name: String,
    },
    Transformation {
        name: String,
        /// 0-based index of the top-level body statement, when known;
        /// `None` for transformation-level findings. A finding inside a
        /// `for` carries the `for`'s own index. Surface tooling maps it
        /// to a source span.
        statement: Option<usize>,
    },
    DerivedClaim {
        predicate: String,
    },
    Definition {
        name: String,
    },
}

fn bound_in_some_branches_message(
    variable: &str,
    context: &ValidationContext,
    through: Option<&str>,
) -> String {
    match through {
        None => format!(
            "variable `{variable}` in {context} is bound in some branches of an earlier `or` \
             and not others, so whether this matches on it or binds it would depend on the \
             branch that matched; bind it in every branch, bind it before the `or`, or \
             rename it here"
        ),
        Some(definition) => format!(
            "`{variable}` in {context} reaches {definition} unbound, and there some branches \
             of an `or` bind it and a later match reads it, so whether that match filters on \
             it or binds it would depend on the branch that matched; bind it before the call"
        ),
    }
}

fn xor_binds_name_message(
    variable: &str,
    context: &ValidationContext,
    through: Option<&str>,
) -> String {
    match through {
        None => format!(
            "a side of a `xor` in {context} would give `{variable}` a value, and both sides are \
             then asked again about that one alone, so the `xor` would not mean exactly one; \
             bind `{variable}` before the `xor` to ask about each, or write `exists` in each \
             side to ask about any"
        ),
        Some(definition) => format!(
            "`{variable}` in {context} reaches {definition} unbound, and there a side of a `xor` \
             would give it a value, so the `xor` would not mean exactly one; pass a name bound \
             before the call"
        ),
    }
}

/// The unbound-variable remedy talks about `require`/`bind`/`let`, which
/// exist only in transformation bodies, so other contexts get no hint.
fn unbound_variable_hint(context: &ValidationContext) -> &'static str {
    match context {
        ValidationContext::Transformation { .. } => {
            "; a `require` match does not export its bindings to later statements - \
             `bind` looks up a claim and exports its fields, `let` binds a computed value"
        }
        ValidationContext::Invariant { .. }
        | ValidationContext::DerivedClaim { .. }
        | ValidationContext::Definition { .. } => "",
    }
}

/// The optional "; if these are Date operands, use `on_or_before`" tail
/// of a [`ValidationError::OperandKindMismatch`]. Worded as "if" because
/// the other operand may be wrong too.
fn suggestion_suffix(suggestion: &Option<&'static str>, actual: &PredicateArgKind) -> String {
    match suggestion {
        Some(token) => format!("; if these are {actual} operands, use `{token}`"),
        None => String::new(),
    }
}

/// A single failure surfaced by [`Program::validate`], which collects
/// every error rather than stopping at the first.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValidationError {
    /// A reference names something that is not declared. For the predicate
    /// a derived claim fills, `fields` are what to declare: its keys, then
    /// its values, unless two share a name. Empty for any other reference.
    #[error("undeclared {vocabulary} `{name}` referenced in {context}{}", to_declare(.fields))]
    Undeclared {
        vocabulary: VocabularyKind,
        name: String,
        context: ValidationContext,
        fields: Vec<String>,
    },
    /// A reference passes a different number of arguments than the
    /// declaration calls for.
    #[error(
        "{vocabulary} `{name}` declared with arity {expected} but referenced with {actual} args in {context}"
    )]
    ArityMismatch {
        vocabulary: VocabularyKind,
        name: String,
        expected: usize,
        actual: usize,
        context: ValidationContext,
    },
    /// Two declarations in the same vocabulary share a name. Even
    /// if both agree on arity, the duplicate is a modelling bug.
    #[error("duplicate {vocabulary} declaration for `{name}`")]
    DuplicateDecl {
        vocabulary: VocabularyKind,
        name: String,
    },
    /// An argument does not match the kind declared for its position,
    /// e.g. a date literal in a `Decimal` slot.
    #[error(
        "{vocabulary} `{name}` arg #{position} expects {expected} but received {actual} in {context}"
    )]
    ArgKindMismatch {
        vocabulary: VocabularyKind,
        name: String,
        position: usize,
        expected: PredicateArgKind,
        actual: PredicateArgKind,
        context: ValidationContext,
    },
    /// A predicate carries more than one `effective by` clause. There is
    /// one selector per predicate, so a second clause would be silently
    /// skipped. A predicate with two time axes needs to be split in two.
    #[error(
        "`{predicate}` carries more than one `effective by` clause: a predicate has \
         one in-force selector, so a second clause would be silently ignored"
    )]
    MultipleEffectiveClauses { predicate: String },

    /// `effective by (..) on (f)` named `f` as both a key and the date.
    /// Each version would then be its own group, so nothing could
    /// supersede anything.
    #[error(
        "`{predicate}` is effective-dated by `{field}`, which is also one of its \
         keys: a version cannot be grouped by the date that orders it"
    )]
    EffectiveDateIsAKey { predicate: String, field: String },

    /// `effective by (..) on (f)` where `f` is not a Date or Timestamp.
    #[error(
        "`{predicate}` is effective-dated by `{field}`, which is declared {actual}: \
         effective dating needs a Date or Timestamp field"
    )]
    EffectiveDateNotATime {
        predicate: String,
        field: String,
        actual: PredicateArgKind,
    },

    /// A predicate declaration carries a discipline and a `derived`
    /// declaration computes it.
    ///
    /// Disciplines are promises about governed state. A derived output is
    /// computed on demand and replaced wholesale on refresh, so it can keep
    /// none of them. Reported at the declaration, where the author wrote
    /// the clause, rather than at a generated rule nobody typed.
    #[error(
        "`{predicate}` is computed by a derived claim, so it cannot carry a \
         discipline: disciplines promise how governed state behaves, and a \
         derived claim is a read model replaced wholesale on refresh."
    )]
    DisciplineOnDerived { predicate: String },

    /// An invariant declared `total over P` for a `P` the programme does
    /// not declare.
    ///
    /// Refused rather than ignored: the declaration tells the vacuity lints
    /// this rule is the backstop for `P`, so a typo would silently withdraw
    /// the guarantee it appears to make.
    #[error(
        "invariant `{invariant}` declares `total over {predicate}`, but no \
         predicate `{predicate}` is declared. The totality declaration names \
         the predicate whose coverage this rule guarantees, so an unknown name \
         withdraws the guarantee silently."
    )]
    UnknownTotalityTarget {
        invariant: String,
        predicate: String,
    },

    /// Two refusing statements in one transformation answer to the same
    /// name.
    ///
    /// A rule name identifies which statement refused, so a duplicate makes
    /// the refusal ambiguous. Checked per transformation, not programme-wide:
    /// two transformations may carry the same gate verbatim.
    #[error(
        "{context} reuses the rule name `{name}`. A rule name identifies the statement \
         that refused, so a duplicate makes a refusal ambiguous - rename one, or leave \
         the less interesting one unnamed."
    )]
    DuplicateRuleName {
        context: ValidationContext,
        name: String,
    },

    /// A rule named a predicate that a `derived` declaration computes.
    ///
    /// Rules evaluate against admitted claims. A derived claim is a read
    /// model computed on demand, never admitted, so no rule can see it.
    ///
    /// Refused outright rather than treated as a rule that matches nothing:
    /// rows admitted under that name by an older version of the programme
    /// may still exist, and the name would then have two sources.
    #[error(
        "`{predicate}` is a derived claim and {context} names it: a derived \
         claim is computed from admitted claims and refreshed out of band, \
         so a rule can neither match one nor admit one. Name the claims it \
         is computed from, or make the figure a claim of its own."
    )]
    DerivedInRule {
        predicate: String,
        context: ValidationContext,
    },
    /// `max`/`min` ranged over a kind with no order, such as a subject or a
    /// collection. Refused rather than given an arbitrary order. The
    /// message lists the kinds that do order, because the check is an
    /// allow-list.
    #[error(
        "{op} needs an ordered kind but received {actual} in {context}; \
         only decimals, dates, timestamps, durations and quantities have an order"
    )]
    UnorderedExtremum {
        op: &'static str,
        actual: PredicateArgKind,
        context: ValidationContext,
    },
    /// A wildcard stood where a value must be produced, such as an
    /// arithmetic operand or a sum target. `_` never carries a value, so
    /// evaluation would raise `EvalError::TypeMismatch`.
    #[error(
        "`_` is not a value in {context}: a wildcard marks an unread claim-pattern \
         position; name the variable this expression reads"
    )]
    WildcardAsValue { context: ValidationContext },
    /// A `value` lookup's extraction index does not point at a wildcard
    /// in its own argument list. Only hand-built IR can reach this; the
    /// parser cannot produce it.
    #[error(
        "value lookup on `{predicate}` extracts position {extract}, which is not a \
         wildcard hole in its argument list, in {context}"
    )]
    InvalidValueExtraction {
        predicate: String,
        extract: usize,
        context: ValidationContext,
    },
    /// An operator (comparator, arithmetic, `sum`, `for`, `in`,
    /// `value default`) received an operand of the wrong kind, e.g.
    /// `Le(date, decimal)`. Caught here instead of as
    /// `EvalError::TypeMismatch` at runtime.
    #[error(
        "{operator} expects {expected} operand(s) but received {actual}{} in {context}",
        suggestion_suffix(suggestion, actual)
    )]
    OperandKindMismatch {
        operator: &'static str,
        expected: PredicateArgKind,
        actual: PredicateArgKind,
        /// The comparator that DOES order the received kind, when one
        /// exists - `on_or_before` for a Date operand under `<=`.
        suggestion: Option<&'static str>,
        context: ValidationContext,
    },
    /// An arithmetic operator was applied to a pair of kinds with no
    /// rule, e.g. adding two timestamps.
    #[error("no arithmetic rule for {left} {operator} {right} in {context}")]
    NoArithRule {
        operator: &'static str,
        left: PredicateArgKind,
        right: PredicateArgKind,
        context: ValidationContext,
    },
    /// `min`/`max` applied to a kind with no order, such as a subject or
    /// a calendar span.
    #[error(
        "{builtin} is defined on ordered values - decimals, quantities, durations, dates, \
         and timestamps - not {kind} in {context}"
    )]
    BuiltinKind {
        builtin: &'static str,
        kind: PredicateArgKind,
        context: ValidationContext,
    },
    /// `abs(...)` was applied to a value that has no magnitude. Defined
    /// on the signed numeric kinds - decimals, quantities, and durations.
    #[error("abs is defined on decimals, quantities, and durations, not {kind} in {context}")]
    AbsKind {
        kind: PredicateArgKind,
        context: ValidationContext,
    },
    /// A `round(...)` whose quantum is a literal zero or negative decimal.
    /// A non-positive quantum from a variable is caught at runtime by
    /// `EvalError::RoundQuantumNotPositive`.
    #[error("round quantum must be a positive decimal, got {quantum} in {context}")]
    RoundQuantumNotPositive {
        quantum: String,
        context: ValidationContext,
    },
    /// A predicate or intent declaration names `CalendarSpan` as an
    /// argument kind. A span only shifts dates inside arithmetic; it is
    /// never a stored value. The parser cannot declare one, so only
    /// hand-built IR reaches this.
    #[error(
        "argument `{argument}` of `{declaration}` declares CalendarSpan, an expression-only kind that no claim or intent can carry"
    )]
    CalendarSpanNotDeclarable {
        declaration: String,
        argument: String,
    },
    /// A calendar span reached a place only stored values may occupy: a
    /// claim or intent argument (even an `Any` one), a derived output
    /// value, or a transformation parameter. The runtime refuses these
    /// too; this catches them at `check` time.
    #[error(
        "a calendar span cannot leave expression position: {place} in {context}; a span shifts a date inside arithmetic and is never itself a governed value"
    )]
    CalendarSpanEscapesExpression {
        place: String,
        context: ValidationContext,
    },
    /// A builtin called with the wrong number of arguments. Only
    /// hand-built IR reaches this; the parser fixes the count.
    #[error("{builtin} takes {expected} argument(s), got {found} in {context}")]
    BuiltinArity {
        builtin: &'static str,
        expected: Arity,
        found: usize,
        context: ValidationContext,
    },
    /// A `digest` argument that is a calendar span, which nothing stores,
    /// so no commitment could be held to it.
    #[error(
        "digest takes no calendar span, which is never stored (argument {position}) in {context}"
    )]
    DigestArgumentKind {
        position: usize,
        context: ValidationContext,
    },
    /// A period builtin (`period_index`, `period_start_of`) was given a
    /// literal zero-length span, so there are no periods to index. A span
    /// from a variable is caught at evaluation instead.
    #[error("{builtin} needs a positive span; got {span} in {context}")]
    PeriodSpanNotPositive {
        builtin: &'static str,
        span: String,
        context: ValidationContext,
    },
    /// A `period_start_of` whose index is a literal fraction. Period
    /// indexes are whole numbers. A computed index is caught at
    /// evaluation instead.
    #[error("period_start_of needs a whole-number index; got {index} in {context}")]
    PeriodIndexNotWhole {
        index: String,
        context: ValidationContext,
    },
    /// A `periods` grid whose size the rule does not fix. The most periods
    /// a grid can hold is its window's bound over its step, so the step
    /// must be a literal duration and the window must be bounded before
    /// the grid: `require {until} - {from} no_longer_than duration(...)`
    /// with a literal bound in a body, or the same comparison as a
    /// conjunct before the grid in a rule. A bound in an implication's
    /// antecedent does not count, since a window beyond it would make the
    /// rule vacuous rather than broken.
    #[error(
        "periods needs a size the rule fixes: a literal step, and `{until} - {from} \
         no_longer_than duration(...)` with a literal bound, as a `require` earlier in \
         the same transformation or a conjunct before the grid on the same side of \
         `implies`, in {context}"
    )]
    PeriodsUnbounded {
        from: String,
        until: String,
        context: ValidationContext,
    },
    /// A conditional's two branches have incompatible kinds, e.g.
    /// `if(p, #meter, 100)`.
    #[error(
        "the branches of `if` must have the same kind; `then` is {then_kind}, `otherwise` is {otherwise_kind}, in {context}"
    )]
    CondBranchKindMismatch {
        then_kind: PredicateArgKind,
        otherwise_kind: PredicateArgKind,
        context: ValidationContext,
    },
    /// An equality (`==` or `!=`) had operands of incompatible kinds,
    /// e.g. `Subject == Decimal`. A kind error, not a silent false.
    /// Symmetric, so neither side is "expected".
    #[error("{operator} operands must have the same kind; got {left} vs {right} in {context}")]
    EqualityKindMismatch {
        operator: &'static str,
        left: PredicateArgKind,
        right: PredicateArgKind,
        context: ValidationContext,
    },
    /// A variable was bound at one kind and later used at an incompatible
    /// one, e.g. bound from a `Decimal` slot, then used in a `Subject` slot.
    #[error(
        "variable `{variable}` was first constrained to {previous} but later used as {new} in {context}"
    )]
    VariableKindConflict {
        variable: String,
        previous: PredicateArgKind,
        new: PredicateArgKind,
        context: ValidationContext,
    },
    /// `actor` was referenced outside a transformation body, where no
    /// proposer is in scope (evaluation would raise
    /// `EvalError::UnboundActor`). Authority checks belong in a `require`.
    #[error(
        "`actor` is not available in {context}; it resolves only inside transformation bodies, so authority checks belong in a `require`"
    )]
    ActorNotAvailable { context: ValidationContext },
    /// `decided_at` appears outside a transformation body. An invariant,
    /// a derived claim or a definition judges the state; one that read
    /// the clock would change its truth with no change of state. Admit
    /// the instant in a body, and read the claim.
    #[error(
        "`decided_at` is not available in {context}; it resolves only inside transformation bodies, so admit the instant there and read the claim"
    )]
    DecisionTimeNotAvailable { context: ValidationContext },
    /// A name the programme binds is `decided_at`: a parameter, a `let`,
    /// a `for` or a quantifier binder. Every use of the name means the
    /// decision time, so the binding could never be read.
    #[error(
        "`decided_at` cannot name {what} in {context}; it always denotes the decision time the runtime gives the transformation, so rename it"
    )]
    DecisionTimeAsName {
        context: ValidationContext,
        what: String,
    },
    /// `decided_at` in a pattern matched against stored claims. It would
    /// match only a claim recorded at exactly this instant, and a pattern
    /// variable of that name in an older programme would silently become
    /// that filter.
    #[error(
        "`decided_at` cannot be matched against stored `{predicate}` claims in {context}; bind the field to a name and compare it with `decided_at`"
    )]
    DecisionTimeMatched {
        context: ValidationContext,
        predicate: String,
    },
    /// A body nests deeper than the fixed maximum depth. Evaluation
    /// recurses once per level, so a very deep body would overflow the
    /// stack during `propose`. This is why untrusted IR must be validated
    /// before it is proposed.
    #[error("nesting in {context} exceeds the maximum depth of {}", MAX_EXPR_DEPTH)]
    NestingTooDeep { context: ValidationContext },
    /// A variable was used where a bound value is needed (an argument
    /// to `admit`/`retract`/`emit`, an operand, a lookup key, a `sum`
    /// target) before anything bound it. Names are bound by parameters,
    /// `bind`, `let`, `for`, and claim matches; `require` does not export
    /// its matches to later statements. Evaluation would raise
    /// `EvalError::UnboundVariable`.
    #[error(
        "variable `{variable}` is used in {context} but nothing binds it{}",
        unbound_variable_hint(context)
    )]
    UnboundVariable {
        variable: String,
        context: ValidationContext,
    },
    /// A match names a variable an earlier `or` binds in some branches and not others. Evaluation keeps the bindings of whichever
    /// branch matched, so the match would filter on the variable after
    /// one branch and bind it afresh after another.
    /// `through` names the definition when the variable reaches one
    /// unbound and the ambiguity is in its body.
    #[error("{}", bound_in_some_branches_message(variable, context, through.as_deref()))]
    BoundInSomeBranches {
        variable: String,
        context: ValidationContext,
        through: Option<String>,
    },
    /// A side of a `xor` binds a name for what surrounds it. Evaluation asks
    /// both sides again with that value, so the `xor` could hold with both
    /// sides, or fail with one. `through` as in `BoundInSomeBranches`.
    #[error("{}", xor_binds_name_message(variable, context, through.as_deref()))]
    XorBindsName {
        variable: String,
        context: ValidationContext,
        through: Option<String>,
    },
    /// A `forall` or `exists` takes a name that already has a value, so it
    /// would test that one value instead of going through the source.
    #[error(
        "`{quantifier} {variable}` in {context} takes a name that already has a value, so it \
         would look at that value alone; give the {quantifier} a name of its own"
    )]
    QuantifierNameInUse {
        quantifier: &'static str,
        variable: String,
        context: ValidationContext,
    },
    /// A derived claim's value expression names a variable its domain
    /// binds but its head does not carry. Values are computed once per
    /// distinct head key, so a non-key variable has no single value there
    /// (evaluation would raise `EvalError::UnboundVariable`).
    #[error(
        "variable `{variable}` is bound by the domain of {context} but is not a head \
         key, so it is not available while computing values; add `{variable}` to the \
         head if the value depends on it, or, if it only positions a lookup, drop it \
         and name the extracted field (`field: _`), eliding unused coordinates with `..`"
    )]
    DerivedValueNotAKey {
        variable: String,
        context: ValidationContext,
    },
    /// A derived claim's `value` clause names another column than the one
    /// its place fills. Values fill the columns in order, so the name
    /// would otherwise be a claim nothing checks, and the value would land
    /// in another column.
    #[error(
        "value `{value}` of {context} stands where `{predicate}` declares `{column}`: \
         values fill the columns in order, so write them in the order `{predicate}` \
         declares them"
    )]
    DerivedValueOutOfPlace {
        value: String,
        predicate: String,
        column: String,
        context: ValidationContext,
    },
    /// A definition shares a name with a predicate. In a rule body,
    /// `name(args)` must resolve to exactly one of them; otherwise adding
    /// a definition could silently change what existing text means.
    #[error(
        "definition `{name}` collides with predicate `{name}`; the two share the reference namespace in rule bodies, so a reference could mean either - rename one"
    )]
    DefinitionNameCollision { name: String },
    /// A definition named like a builtin that the surface spells as a
    /// bare word (`if`, `periods`...): in value position the builtin
    /// wins, so the definition could never be called there.
    #[error(
        "definition `{name}` is named like the builtin `{name}`; in a value `{name}(...)` is the builtin, so rename the definition"
    )]
    DefinitionNameIsBuiltin { name: String },
    /// Definitions reference each other in a cycle, so expanding them
    /// would never terminate. `names` holds one cycle's members, sorted.
    #[error(
        "definitions reference each other in a cycle ({}); a definition must expand to claims and conditions, never back to itself",
        .names.join(", ")
    )]
    DefinitionCycle { names: Vec<String> },
    /// A condition calls itself in a shape whose answers are not held to
    /// the values admitted claims carry.
    #[error("definition `{definition}` calls itself, and {refusal}")]
    RecursionNotBounded {
        definition: String,
        refusal: crate::recursion::RecursionRefusal,
    },
    /// A predicate declared `partial` that some invariant also declares
    /// `total over`.
    ///
    /// One says coverage gaps are intended, the other that there are none.
    /// Refused rather than resolved by precedence, since either choice
    /// would silently override something the author wrote.
    #[error(
        "`{predicate}` is declared `partial`, but invariant `{invariant}` declares \
         `total over {predicate}`. Those contradict: one says coverage gaps are \
         intended, the other that a rule guarantees none. Drop whichever is not true."
    )]
    PartialContradictsTotality {
        predicate: String,
        invariant: String,
    },

    /// A reference names a definition where a predicate is required: an
    /// `admit` / `retract` / `value` target, or a hand-built `Prop::Claim`
    /// that skipped resolution. A definition names a condition or a figure,
    /// never a claim shape. Hand-built IR builds calls with
    /// `ir_builder::defined` or runs [`crate::resolve_defined_calls`]
    /// before validating.
    #[error(
        "`{name}` names a definition where a predicate is required, in {context}; a definition names a condition or a figure - callable in rule bodies and values, never an `admit`/`retract`/`emit` target or a `value` lookup (hand-built body calls use `ir_builder::defined` or `resolve_defined_calls`)"
    )]
    UnresolvedDefinitionCall {
        name: String,
        context: ValidationContext,
    },
    /// A figure's body gives its kind to nothing the checker can read: a
    /// bare parameter, or an expression over parameters of unknown kind.
    /// Every call would then carry an unknown value, so the body is
    /// refused rather than inferred from its uses.
    #[error(
        "definition `{definition}` names a figure whose kind cannot be inferred from its body; compute it from a claim's field, a literal or a sum, or compare a parameter so its kind is known"
    )]
    DefinitionKindUnknown { definition: String },
    /// A definition that names a figure is called where a condition is
    /// required: a `require`, a `bind`, an `if` test, a rule's body.
    #[error(
        "`{name}` names a figure, not a condition, in {context}; compare its value (`{name}(...) <= limit`) or bind it with `let`"
    )]
    DefinitionYieldsValue {
        name: String,
        context: ValidationContext,
    },
    /// A definition that names a condition is called where a value is
    /// required: a `let`, a comparison operand, a sum target.
    #[error(
        "`{name}` names a condition, not a figure, in {context}; call it in a `require`, a `bind` or a rule, or define a figure with `define {name}(...) = (...)`"
    )]
    DefinitionYieldsNoValue {
        name: String,
        context: ValidationContext,
    },
    /// The right side of an `in` is neither a term nor a `periods(...)`
    /// grid: hand-built IR, since the parser produces nothing else, and
    /// no walker is proven over another shape.
    #[error(
        "the right side of `in` is a collection variable or a `periods(...)` grid, in {context}; nothing else ranges there"
    )]
    InSourceShape { context: ValidationContext },
    /// A transformation's declared kinds do not line up with its
    /// parameters, one entry per parameter: hand-built IR, since the
    /// parser and the builder write them together.
    #[error(
        "transformation `{transformation}` declares kinds for {declared} parameters but has {parameters}; one entry per parameter, `None` where the body infers it"
    )]
    DeclaredKindsMisaligned {
        transformation: String,
        parameters: usize,
        declared: usize,
    },
    /// A parameter's declared rows are not a row: no field, a field twice,
    /// or a field that is not one value of one kind.
    #[error("parameter `{parameter}` of transformation `{transformation}`: {problem}")]
    RowDeclaration {
        transformation: String,
        parameter: String,
        problem: String,
    },
    /// A loop takes its items apart otherwise than their declaration says,
    /// or declared rows are used other than by looping over them.
    #[error("{problem}, in {context}")]
    RowLoop {
        problem: String,
        context: ValidationContext,
    },
    /// A definition parameter is never referenced by the body. A call
    /// passing an unbound variable for it would always fail at runtime,
    /// since nothing could give it a value.
    #[error(
        "parameter `{parameter}` of definition `{definition}` is not referenced by the definition body; remove it or reference it in a condition"
    )]
    ParameterNotReferenced {
        definition: String,
        parameter: String,
    },
    /// A definition declares the same parameter name twice, so the later
    /// argument would silently overwrite the earlier one.
    #[error(
        "definition `{definition}` declares parameter `{parameter}` more than once; each parameter is one binding slot"
    )]
    DuplicateParameter {
        definition: String,
        parameter: String,
    },
    /// A predicate or intent declaration repeats an argument name. Named
    /// patterns, views, schemas and the named codec all address fields by
    /// name, so a repeat is ambiguous.
    #[error(
        "{vocabulary} `{name}` declares argument `{field}` more than once; \
         each field names one position"
    )]
    DuplicateArgName {
        vocabulary: VocabularyKind,
        name: String,
        field: String,
    },
    /// `pre(...)` was used inside a definition body. Definitions are
    /// context-free, so a call means the same everywhere. Wrap the *call*
    /// in `pre(...)` instead.
    #[error(
        "pre(...) is used in {context}, but definitions are context-free and carry no pre-state; wrap the call in pre(...) at the use site instead"
    )]
    PreNotAvailable { context: ValidationContext },
    /// A discipline clause names a field its predicate does not have.
    #[error(
        "a discipline on predicate `{predicate}` names field `{field}`, which the declaration does not have"
    )]
    DisciplineUnknownField { predicate: String, field: String },
    /// A `unique by` / `current pointer by` clause whose key set leaves
    /// nothing to determine: zero fields, or every field a key (claims
    /// are a set - two identical claims are already one claim).
    #[error(
        "a uniqueness discipline on `{predicate}` needs at least one key field and at least one field for the keys to determine; keying every field adds nothing, because claims are a set and two identical claims are already one claim, so duplicates cannot exist without it; to refuse an act that would admit a claim already held, gate the act with `require not {predicate}(...)`"
    )]
    DisciplineVacuousKeys { predicate: String },
    /// The same discipline clause declared twice on one predicate. `clause`
    /// is the repeat's position in the declaration's `disciplines`.
    #[error("predicate `{predicate}` declares the same discipline clause twice")]
    DisciplineDuplicateClause { predicate: String, clause: usize },
    /// `append only` and `current pointer by` on the same predicate: a
    /// current pointer must be retractable to move, which is the exact
    /// opposite commitment.
    #[error(
        "`{predicate}` is declared both `append only` and `current pointer`; a pointer must be retractable to move, which is the opposite commitment - drop one"
    )]
    DisciplinePointerCannotBeAppendOnly { predicate: String },
    /// A `superseded via` clause whose lineage predicate is undeclared,
    /// does not have exactly two arguments `(successor, prior)`, or is
    /// itself a current pointer.
    #[error(
        "`superseded via {lineage}` on `{pointer}`: {reason} (a lineage predicate has exactly two arguments, successor then prior, and is not itself a pointer)"
    )]
    DisciplineLineageUnfit {
        pointer: String,
        lineage: String,
        reason: String,
    },
    /// `superseded via` on a predicate that is not declared a current
    /// pointer. Supersession only has meaning for a pointer.
    #[error(
        "`superseded via` on `{predicate}`, which is not declared `current pointer by (...)`; supersession history is the pointer's history - declare the pointer, or drop the clause"
    )]
    DisciplineSupersededWithoutPointer { predicate: String },
    /// A transformation retracts an append-only predicate (declared so,
    /// or the lineage of a `superseded via`).
    #[error(
        "{context} retracts `{predicate}`, which is append only; corrections are admitted as supersessions or exception claims, never by retracting the record"
    )]
    RetractsAppendOnly {
        predicate: String,
        context: ValidationContext,
    },
    /// A discipline's generated invariant is missing: the IR was
    /// hand-built and `lower_disciplines` never ran (the parser runs it),
    /// so the discipline would go unenforced.
    #[error(
        "a discipline on `{predicate}` implies the generated invariant `{invariant}`, which this programme does not carry; run `lower_disciplines` before validating (the parser does this) so the declared commitment is actually enforced"
    )]
    DisciplineNotLowered {
        predicate: String,
        invariant: String,
    },
    /// A generated invariant or definition is not exactly what the
    /// declared disciplines lower to: altered, or implied by no
    /// declaration. Generated items stay out of the programme hash
    /// because reparsing regenerates them, so one that differs would
    /// change the rules a programme enforces without changing its hash.
    #[error(
        "the generated {kind} `{name}` is not what the declared disciplines lower to; change the declaration, not the generated {kind}, so the programme's hash names the rules it enforces"
    )]
    GeneratedNotFaithful { kind: String, name: String },
    /// A sum's empty-case seed is not the typed zero of its target's
    /// kind. Seeds stay out of the programme hash, so one set by hand
    /// would change what an empty sum returns without changing the hash;
    /// the checker derives the expected seed from the target alone.
    #[error(
        "a sum in {context} would return {found} when empty, but its target's kind gives {expected}; lower the programme with `lower_sum_seeds` instead of setting seeds by hand, so the programme's hash names what an empty sum returns"
    )]
    SumSeedNotFaithful {
        found: SumSeed,
        expected: SumSeed,
        context: ValidationContext,
    },
    /// An invariant carries a version other than 1, which no source can
    /// write. The programme hash carries no version, so another would
    /// share version 1's identity while rejections name it.
    #[error(
        "{context} has version {version}, but only version 1 can be written yet, and the programme's hash does not record a version"
    )]
    InvariantVersionNotOne {
        version: u32,
        context: ValidationContext,
    },
}

fn to_declare(fields: &[String]) -> String {
    if fields.is_empty() {
        return String::new();
    }
    format!(
        "; a derived claim needs its predicate declared too, with these fields in this order: {}",
        fields.join(", ")
    )
}

impl std::fmt::Display for ValidationContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ValidationContext::Invariant { name } => write!(f, "invariant `{name}`"),
            ValidationContext::Transformation { name, statement } => {
                write!(f, "transformation `{name}`")?;
                if let Some(index) = statement {
                    write!(f, ", statement {}", index + 1)?;
                }
                Ok(())
            }
            ValidationContext::DerivedClaim { predicate } => {
                write!(f, "derived claim `{predicate}`")
            }
            ValidationContext::Definition { name } => write!(f, "definition `{name}`"),
        }
    }
}

/// Strict programme validation, called via [`Program::validate`].
/// Name-level checks (declarations, disciplines) live here because they
/// compare names rather than walk bodies; every body walk lives in
/// [`crate::check::check_program`]. `Ok` carries the input contracts
/// that walk observed, so a validated programme keeps them.
pub(crate) fn validate_program(p: &Program) -> Result<Contracts, Vec<ValidationError>> {
    structural_errors(p)?;
    let mut errors = collect_duplicate_decl_errors(p);
    errors.extend(collect_discipline_errors(p));
    errors.extend(collect_unhashed_errors(p));
    let checked = crate::check::check_program(p);
    errors.extend(checked.errors);
    if errors.is_empty() {
        Ok(checked.param_kinds)
    } else {
        Err(errors)
    }
}

/// The guards every recursive walk relies on, in the order they protect
/// each other: nesting within each body, no definition cycle, nesting
/// within each body once calls are expanded. `Err` carries the refusal;
/// the checker and the seed lowering walk a programme only after `Ok`.
pub(crate) fn structural_errors(p: &Program) -> Result<(), Vec<ValidationError>> {
    // Every body's own nesting is measured before anything walks it,
    // because the cycle search and the checks reported beside a cycle
    // walk bodies without a cap. A call counts at depth 1 here; its
    // callee is measured later, expanded.
    let unexpanded = HashMap::new();
    let mut local_depth_errors: Vec<ValidationError> = p
        .definitions
        .iter()
        .filter(|d| body_depth_capped(&d.body, MAX_EXPR_DEPTH, &unexpanded).is_none())
        .map(|d| ValidationError::NestingTooDeep {
            context: ValidationContext::Definition {
                name: d.name.to_string(),
            },
        })
        .collect();
    local_depth_errors.extend(collect_depth_errors(p, &unexpanded));
    if !local_depth_errors.is_empty() {
        return Err(local_depth_errors);
    }

    // A definition cycle is checked next: the depth guard and
    // evaluation both expand calls and would loop forever on one. A
    // cyclic programme gets only the cycle and name-level errors.
    let order = match crate::definitions::definition_topo_order(&p.definitions) {
        Ok(order) => order,
        Err(names) => {
            let mut errors = collect_duplicate_decl_errors(p);
            errors.extend(collect_discipline_errors(p));
            errors.push(ValidationError::DefinitionCycle { names });
            return Err(errors);
        }
    };

    // A condition that calls itself is judged before anything follows a
    // call into it.
    let unbounded: Vec<ValidationError> = p
        .definitions
        .iter()
        .filter(|d| crate::recursion::calls_itself(d))
        .filter_map(|d| {
            crate::recursion::refusal(d).map(|refusal| ValidationError::RecursionNotBounded {
                definition: d.name.to_string(),
                refusal,
            })
        })
        .collect();
    if !unbounded.is_empty() {
        return Err(unbounded);
    }

    // The depth guard runs next and short-circuits, because `check`
    // recurses over every body and a deep enough one would overflow it.
    // Definitions are measured callees first, at their expanded depth,
    // so a chain of shallow-looking definitions cannot hide deep nesting.
    let mut definition_depths: HashMap<DefinitionName, usize> = HashMap::new();
    let mut depth_errors = Vec::new();
    for i in order {
        let def = &p.definitions[i];
        match body_depth_capped(&def.body, MAX_EXPR_DEPTH, &definition_depths) {
            Some(d) => {
                definition_depths.insert(def.name.clone(), d);
            }
            None => depth_errors.push(ValidationError::NestingTooDeep {
                context: ValidationContext::Definition {
                    name: def.name.to_string(),
                },
            }),
        }
    }
    depth_errors.extend(collect_depth_errors(p, &definition_depths));
    if depth_errors.is_empty() {
        Ok(())
    } else {
        Err(depth_errors)
    }
}

/// The programme hash leaves out each sum's seed and each invariant's
/// version, so validation fixes them: a seed must be what lowering
/// derives, as generated invariants must be, and a version must be 1.
fn collect_unhashed_errors(p: &Program) -> Vec<ValidationError> {
    let errors: Vec<ValidationError> = p
        .invariants
        .iter()
        .filter(|inv| inv.version != 1)
        .map(|inv| ValidationError::InvariantVersionNotOne {
            version: inv.version,
            context: ValidationContext::Invariant {
                name: inv.name.to_string(),
            },
        })
        .collect();
    errors
}

/// Nesting depth of `prop` (at least 1), counting a definition call at
/// its callee's expanded depth, or `None` once it exceeds `budget`. Stops
/// as soon as the budget runs out, so its own recursion stays bounded.
/// [`prop_depth_capped`] or [`value_depth_capped`], whichever the body is.
fn body_depth_capped(
    body: &crate::ir::DefinitionBody,
    budget: usize,
    depths: &HashMap<DefinitionName, usize>,
) -> Option<usize> {
    match body {
        crate::ir::DefinitionBody::Prop(p) => prop_depth_capped(p, budget, depths),
        crate::ir::DefinitionBody::Value(v) => value_depth_capped(v, budget, depths),
    }
}

fn prop_depth_capped(
    prop: &Prop,
    budget: usize,
    depths: &HashMap<DefinitionName, usize>,
) -> Option<usize> {
    let inner = budget.checked_sub(1)?;
    let below = match prop {
        Prop::Claim { .. } | Prop::In(_, _) => 0,
        // An unknown name counts as zero; `check` reports it.
        Prop::Defined { name, .. } => depths.get(name).copied().unwrap_or(0),
        Prop::And(items) | Prop::Or(items) => items.iter().try_fold(0usize, |acc, p| {
            Some(acc.max(prop_depth_capped(p, inner, depths)?))
        })?,
        Prop::Not(p) | Prop::Pre(p) | Prop::Exists { body: p, .. } => {
            prop_depth_capped(p, inner, depths)?
        }
        Prop::Implies { left, right } => {
            prop_depth_capped(left, inner, depths)?.max(prop_depth_capped(right, inner, depths)?)
        }
        // The depth of `xor`'s lowering, `(a or b) and not (a and b)`,
        // without building it: copying a deep operand would itself recurse
        // past the budget. The deepest path reaches an operand three
        // levels down.
        Prop::Xor(left, right) => {
            let operands = inner.checked_sub(3)?;
            3 + prop_depth_capped(left, operands, depths)?
                .max(prop_depth_capped(right, operands, depths)?)
        }
        Prop::Eq(left, right) | Prop::Neq(left, right) | Prop::Compare { left, right, .. } => {
            value_depth_capped(left, inner, depths)?.max(value_depth_capped(right, inner, depths)?)
        }
        Prop::Forall { source, body, .. } => {
            prop_depth_capped(source, inner, depths)?.max(prop_depth_capped(body, inner, depths)?)
        }
    };
    let total = below + 1;
    (total <= budget).then_some(total)
}

/// Value-sort companion to [`prop_depth_capped`].
fn value_depth_capped(
    expr: &ValueExpr,
    budget: usize,
    depths: &HashMap<DefinitionName, usize>,
) -> Option<usize> {
    let inner = budget.checked_sub(1)?;
    let below =
        match expr {
            ValueExpr::Term(_) => 0,
            ValueExpr::Arith { left, right, .. } => value_depth_capped(left, inner, depths)?
                .max(value_depth_capped(right, inner, depths)?),
            ValueExpr::Sum { value, body, .. } => value_depth_capped(value, inner, depths)?
                .max(prop_depth_capped(body, inner, depths)?),
            ValueExpr::Extremum { body, .. } => prop_depth_capped(body, inner, depths)?,
            ValueExpr::ValueOf { default, .. } => match default.as_deref() {
                Some(d) => value_depth_capped(d, inner, depths)?,
                None => 0,
            },
            ValueExpr::Call { args, .. } => {
                let mut deepest = 0;
                for a in args {
                    deepest = deepest.max(value_depth_capped(a, inner, depths)?);
                }
                deepest
            }
            // The callee at its expanded depth, under the deepest argument.
            ValueExpr::Defined { name, args } => {
                let mut deepest = depths.get(name).copied().unwrap_or(0);
                for a in args {
                    deepest = deepest.max(value_depth_capped(a, inner, depths)?);
                }
                deepest
            }
            ValueExpr::Cond {
                when,
                then,
                otherwise,
            } => prop_depth_capped(when, inner, depths)?
                .max(value_depth_capped(then, inner, depths)?)
                .max(value_depth_capped(otherwise, inner, depths)?),
        };
    let total = below + 1;
    (total <= budget).then_some(total)
}

/// Maximum expression / nested-statement depth accepted by
/// [`Program::validate`]. The evaluator and the check walk recurse once
/// per level, so this keeps `propose` from overflowing the stack on
/// untrusted IR. Generous for hand-written programmes, well within a
/// default stack.
pub(crate) const MAX_EXPR_DEPTH: usize = 256;

/// Collect a [`ValidationError::NestingTooDeep`] for every body that
/// nests past [`MAX_EXPR_DEPTH`]: invariant bodies, transformation
/// statement bodies (expressions and nested `for`s), and derived-claim
/// domains and value expressions.
fn collect_depth_errors(
    p: &Program,
    depths: &HashMap<DefinitionName, usize>,
) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    for inv in &p.invariants {
        if prop_depth_capped(&inv.body, MAX_EXPR_DEPTH, depths).is_none() {
            errors.push(ValidationError::NestingTooDeep {
                context: ValidationContext::Invariant {
                    name: inv.name.to_string(),
                },
            });
        }
    }
    for t in &p.transformations {
        if t.declared_kinds.len() != t.parameters.len() {
            errors.push(ValidationError::DeclaredKindsMisaligned {
                transformation: t.name.to_string(),
                parameters: t.parameters.len(),
                declared: t.declared_kinds.len(),
            });
        }
        if let Some(index) = t
            .body
            .iter()
            .position(|s| stmt_exceeds_depth(s, MAX_EXPR_DEPTH, depths))
        {
            errors.push(ValidationError::NestingTooDeep {
                context: ValidationContext::Transformation {
                    name: t.name.to_string(),
                    statement: Some(index),
                },
            });
        }
    }
    for d in &p.derived_claims {
        let too_deep = prop_depth_capped(&d.domain, MAX_EXPR_DEPTH, depths).is_none()
            || d.values
                .iter()
                .any(|v| value_depth_capped(&v.expr, MAX_EXPR_DEPTH, depths).is_none());
        if too_deep {
            errors.push(ValidationError::NestingTooDeep {
                context: ValidationContext::DerivedClaim {
                    predicate: d.predicate.to_string(),
                },
            });
        }
    }
    errors
}

/// True if `stmt` nests deeper than `budget` levels, counting both its
/// expressions and nested `for` and `if` statements.
fn stmt_exceeds_depth(stmt: &Stmt, budget: usize, depths: &HashMap<DefinitionName, usize>) -> bool {
    let Some(budget) = budget.checked_sub(1) else {
        return true;
    };
    match stmt {
        Stmt::Require { prop: p, .. } | Stmt::BindOne { prop: p, .. } => {
            prop_depth_capped(p, budget, depths).is_none()
        }
        Stmt::Let { value, .. } => value_depth_capped(value, budget, depths).is_none(),
        Stmt::Assert(_) | Stmt::Retract { .. } | Stmt::Emit(_) | Stmt::LetNewSubject { .. } => {
            false
        }
        Stmt::For {
            collection, body, ..
        } => {
            value_depth_capped(collection, budget, depths).is_none()
                || body.iter().any(|s| stmt_exceeds_depth(s, budget, depths))
        }
        Stmt::ForEach { body, .. } => body.iter().any(|s| stmt_exceeds_depth(s, budget, depths)),
        Stmt::If {
            when,
            then,
            otherwise,
        } => {
            prop_depth_capped(when, budget, depths).is_none()
                || then
                    .iter()
                    .chain(otherwise)
                    .any(|s| stmt_exceeds_depth(s, budget, depths))
        }
    }
}

/// The names appearing more than once, sorted so errors come out in a
/// stable order.
fn duplicated<'a>(names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = HashMap::<&str, usize>::new();
    for name in names {
        *seen.entry(name).or_insert(0) += 1;
    }
    let mut duplicates: Vec<&str> = seen
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|(name, _)| name)
        .collect();
    duplicates.sort_unstable();
    duplicates
}

/// Name-level declaration checks: duplicate names in each vocabulary,
/// repeated parameter and argument names, `CalendarSpan` arguments, and
/// definition-predicate name collisions.
/// The builtins the surface spells as a bare word rather than a keyword,
/// so a definition so named would be shadowed in value position. `avg` and
/// `count` are only spellings, and shadow it all the same.
const BARE_WORD_BUILTINS: [&str; 8] = [
    "avg",
    "count",
    "if",
    "period_index",
    "period_start_of",
    "periods",
    "digest",
    "digest_set",
];

fn collect_duplicate_decl_errors(p: &Program) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    fn duplicate_decls(
        errors: &mut Vec<ValidationError>,
        vocabulary: VocabularyKind,
        names: Vec<&str>,
    ) {
        for name in names {
            errors.push(ValidationError::DuplicateDecl {
                vocabulary,
                name: name.to_string(),
            });
        }
    }
    duplicate_decls(
        &mut errors,
        VocabularyKind::Predicate,
        duplicated(p.predicates.iter().map(|d| d.name.as_str())),
    );

    // A kind that is not declarable (a calendar span, expression-only)
    // cannot be declared from the surface, and hand-built IR is held to
    // the same rule.
    let declared_args = || {
        p.predicates
            .iter()
            .map(|d| (VocabularyKind::Predicate, d.name.to_string(), &d.args))
            .chain(
                p.intents
                    .iter()
                    .map(|d| (VocabularyKind::Intent, d.name.to_string(), &d.args)),
            )
    };
    for (_, name, args) in declared_args() {
        for arg in args {
            if !arg.kind.is_declarable() {
                errors.push(ValidationError::CalendarSpanNotDeclarable {
                    declaration: name.clone(),
                    argument: arg.name.clone(),
                });
            }
        }
    }

    // Intents, definitions, and derived heads are separate namespaces.
    duplicate_decls(
        &mut errors,
        VocabularyKind::Intent,
        duplicated(p.intents.iter().map(|d| d.name.as_str())),
    );
    duplicate_decls(
        &mut errors,
        VocabularyKind::Definition,
        duplicated(p.definitions.iter().map(|d| d.name.as_str())),
    );
    duplicate_decls(
        &mut errors,
        VocabularyKind::Derived,
        duplicated(p.derived_claims.iter().map(|d| d.predicate.as_str())),
    );

    for def in &p.definitions {
        for parameter in duplicated(def.parameters.iter().map(crate::ir::Var::as_str)) {
            errors.push(ValidationError::DuplicateParameter {
                definition: def.name.to_string(),
                parameter: parameter.to_string(),
            });
        }
    }

    for (vocabulary, name, args) in declared_args() {
        for field in duplicated(args.iter().map(|a| a.name.as_str())) {
            errors.push(ValidationError::DuplicateArgName {
                vocabulary,
                name: name.clone(),
                field: field.to_string(),
            });
        }
    }

    // Definitions and predicates share one namespace in rule bodies.
    let mut collisions: Vec<&str> = p
        .definitions
        .iter()
        .filter(|d| p.predicates.iter().any(|pr| pr.name.as_str() == d.name))
        .map(|d| d.name.as_str())
        .collect();
    collisions.sort_unstable();
    collisions.dedup();
    for def in &p.definitions {
        if BARE_WORD_BUILTINS.contains(&def.name.as_str()) {
            errors.push(ValidationError::DefinitionNameIsBuiltin {
                name: def.name.to_string(),
            });
        }
    }
    for name in collisions {
        errors.push(ValidationError::DefinitionNameCollision {
            name: name.to_string(),
        });
    }

    errors
}

/// Name-level checks for declared disciplines, plus the static ban on
/// retracting append-only predicates. `lower_disciplines` skips any
/// clause flagged here; the diagnostics live in this pass.
fn collect_discipline_errors(p: &Program) -> Vec<ValidationError> {
    use crate::ir::Discipline;

    let mut errors = Vec::new();
    for decl in &p.predicates {
        // Key fields are a set: `unique by (a, b)` and `unique by (b, a)`
        // are the same clause, so compare them with fields sorted.
        let canonical = |d: &Discipline| match d {
            Discipline::UniqueBy { fields } => {
                let mut fields = fields.clone();
                fields.sort_unstable();
                Discipline::UniqueBy { fields }
            }
            Discipline::CurrentPointerBy { fields } => {
                let mut fields = fields.clone();
                fields.sort_unstable();
                Discipline::CurrentPointerBy { fields }
            }
            other @ (Discipline::EffectiveBy { .. }
            | Discipline::AppendOnly
            | Discipline::SupersededVia { .. }) => other.clone(),
        };
        let canonical_clauses: Vec<Discipline> = decl.disciplines.iter().map(canonical).collect();
        for (i, d) in canonical_clauses.iter().enumerate() {
            if canonical_clauses[..i].contains(d) {
                errors.push(ValidationError::DisciplineDuplicateClause {
                    predicate: decl.name.to_string(),
                    clause: i,
                });
            }
        }
        let is_pointer = decl
            .disciplines
            .iter()
            .any(|d| matches!(d, Discipline::CurrentPointerBy { .. }));
        let is_append_only = decl
            .disciplines
            .iter()
            .any(|d| matches!(d, Discipline::AppendOnly));
        let has_superseded = decl
            .disciplines
            .iter()
            .any(|d| matches!(d, Discipline::SupersededVia { .. }));
        if is_pointer && is_append_only {
            errors.push(ValidationError::DisciplinePointerCannotBeAppendOnly {
                predicate: decl.name.to_string(),
            });
        }
        if has_superseded && !is_pointer {
            errors.push(ValidationError::DisciplineSupersededWithoutPointer {
                predicate: decl.name.to_string(),
            });
        }
        if decl
            .disciplines
            .iter()
            .filter(|d| matches!(d, Discipline::EffectiveBy { .. }))
            .count()
            > 1
        {
            errors.push(ValidationError::MultipleEffectiveClauses {
                predicate: decl.name.to_string(),
            });
        }
        for d in &decl.disciplines {
            match d {
                Discipline::UniqueBy { fields } | Discipline::CurrentPointerBy { fields } => {
                    let mut all_known = true;
                    for field in fields {
                        if !decl.args.iter().any(|a| a.name == *field) {
                            all_known = false;
                            errors.push(ValidationError::DisciplineUnknownField {
                                predicate: decl.name.to_string(),
                                field: field.clone(),
                            });
                        }
                    }
                    let keys_everything =
                        all_known && decl.args.iter().all(|a| fields.contains(&a.name));
                    if fields.is_empty() || keys_everything {
                        errors.push(ValidationError::DisciplineVacuousKeys {
                            predicate: decl.name.to_string(),
                        });
                    }
                }
                Discipline::EffectiveBy { keys, on, .. } => {
                    for field in keys.iter().chain(std::iter::once(on)) {
                        if !decl.args.iter().any(|a| a.name == *field) {
                            errors.push(ValidationError::DisciplineUnknownField {
                                predicate: decl.name.to_string(),
                                field: field.clone(),
                            });
                        }
                    }
                    if keys.contains(on) {
                        errors.push(ValidationError::EffectiveDateIsAKey {
                            predicate: decl.name.to_string(),
                            field: on.clone(),
                        });
                    }
                    if let Some(arg) = decl.args.iter().find(|a| a.name == *on)
                        && !matches!(
                            arg.kind,
                            PredicateArgKind::Date | PredicateArgKind::Timestamp
                        )
                    {
                        errors.push(ValidationError::EffectiveDateNotATime {
                            predicate: decl.name.to_string(),
                            field: on.clone(),
                            actual: arg.kind.clone(),
                        });
                    }
                }
                Discipline::AppendOnly => {}
                Discipline::SupersededVia { lineage } => {
                    let reason = match p.predicates.iter().find(|l| l.name == *lineage) {
                        None => Some("it is not a declared predicate".to_string()),
                        Some(l) if l.args.len() != 2 => {
                            Some(format!("it has {} argument(s)", l.args.len()))
                        }
                        Some(l)
                            if l.disciplines
                                .iter()
                                .any(|d| matches!(d, Discipline::CurrentPointerBy { .. })) =>
                        {
                            Some("it is itself a current pointer".to_string())
                        }
                        Some(_) => None,
                    };
                    if let Some(reason) = reason {
                        errors.push(ValidationError::DisciplineLineageUnfit {
                            pointer: decl.name.to_string(),
                            lineage: lineage.to_string(),
                            reason,
                        });
                    }
                }
            }
        }
    }

    for (predicate, invariant) in crate::disciplines::expected_generated_invariants(p) {
        let lowered = p.invariants.iter().any(|inv| {
            inv.name.as_str() == invariant && inv.origin == crate::ir::InvariantOrigin::Discipline
        });
        if !lowered {
            errors.push(ValidationError::DisciplineNotLowered {
                predicate: predicate.to_string(),
                invariant,
            });
        }
    }

    // Generated items stay out of the canonical hash, so they must be
    // exactly the lowering of what the hash covers: the same items, and
    // the invariants first in lowering order, since order decides which
    // rule a refusal names.
    let (lowered_invariants, lowered_definitions) = crate::disciplines::exact_lowering(p);
    let unfaithful =
        |kind: &str, name: &dyn std::fmt::Display| ValidationError::GeneratedNotFaithful {
            kind: kind.to_string(),
            name: name.to_string(),
        };
    let generated: Vec<&crate::ir::Invariant> = p
        .invariants
        .iter()
        .filter(|inv| inv.origin == crate::ir::InvariantOrigin::Discipline)
        .collect();
    let mut faithful = true;
    for inv in &generated {
        if !lowered_invariants.iter().any(|exact| exact == *inv) {
            errors.push(unfaithful("invariant", &inv.name));
            faithful = false;
        }
    }
    if faithful && generated.len() == lowered_invariants.len() {
        let leading = p.invariants.iter().take(lowered_invariants.len());
        if let Some((actual, _)) = leading
            .zip(&lowered_invariants)
            .find(|(actual, exact)| actual != exact)
        {
            errors.push(unfaithful("invariant", &actual.name));
        }
    }
    for def in p
        .definitions
        .iter()
        .filter(|def| def.origin == crate::ir::DefinitionOrigin::Discipline)
    {
        if !lowered_definitions.iter().any(|exact| exact == def) {
            errors.push(unfaithful("definition", &def.name));
        }
    }
    for exact in &lowered_definitions {
        if !p.definitions.iter().any(|def| def.name == exact.name) {
            errors.push(unfaithful("definition", &exact.name));
        }
    }

    let append_only = crate::disciplines::append_only_predicates(p);
    if !append_only.is_empty() {
        for t in &p.transformations {
            for (index, stmt) in t.body.iter().enumerate() {
                let context = ValidationContext::Transformation {
                    name: t.name.to_string(),
                    statement: Some(index),
                };
                collect_retract_bans(stmt, &append_only, &context, &mut errors);
            }
        }
    }
    errors
}

/// The append-only retract ban: a `retract` of a protected predicate
/// anywhere in a body, under a `for` or an `if` too.
fn collect_retract_bans(
    stmt: &Stmt,
    append_only: &std::collections::BTreeSet<crate::ir::PredicateName>,
    context: &ValidationContext,
    errors: &mut Vec<ValidationError>,
) {
    crate::fold::walk_stmt(stmt, &mut |node| {
        if let crate::fold::Node::Stmt(Stmt::Retract { predicate, .. }) = node
            && append_only.contains(predicate)
        {
            errors.push(ValidationError::RetractsAppendOnly {
                predicate: predicate.to_string(),
                context: context.clone(),
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir_builder::*;

    fn empty_program() -> Program {
        program("t").build()
    }

    /// `xor` is measured as the lowering it evaluates through, without
    /// building that lowering, at every budget and on either side.
    #[test]
    fn xor_depth_is_its_lowerings_without_building_it() {
        let leaf = || Prop::Claim {
            predicate: "A".into(),
            args: vec![],
        };
        let none = HashMap::new();
        for depth in 0..6 {
            let mut deep = leaf();
            for _ in 0..depth {
                deep = Prop::Not(Box::new(deep));
            }
            for (left, right) in [(deep.clone(), leaf()), (leaf(), deep)] {
                let lowered = crate::eval::lower_xor(&left, &right);
                let xor = Prop::Xor(Box::new(left), Box::new(right));
                for budget in 0usize..16 {
                    let through_lowering = budget.checked_sub(1).and_then(|inner| {
                        prop_depth_capped(&lowered, inner, &none)
                            .map(|below| below + 1)
                            .filter(|total| *total <= budget)
                    });
                    assert_eq!(
                        prop_depth_capped(&xor, budget, &none),
                        through_lowering,
                        "operand depth {depth}, budget {budget}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_declaration_repeating_an_argument_name_is_refused() {
        // A field names one position; named claim patterns (and every
        // other field-name consumer) are undefined over a repeat.
        let p = program("dup")
            .predicates(vec![predicate("P").decimal("x").decimal("x").build()])
            .build();
        let errs = p.validate().expect_err("duplicate field names refuse");
        assert!(
            errs.iter().any(|e| matches!(
                e,
                ValidationError::DuplicateArgName {
                    vocabulary: VocabularyKind::Predicate,
                    ..
                }
            )),
            "expected DuplicateArgName, got {errs:?}"
        );
    }

    #[test]
    fn expression_nested_past_the_limit_is_rejected() {
        // A `not not not ... A()` chain deeper than the limit. Only the
        // bounded depth check walks it, so the test cannot overflow.
        let mut body = claim("A", vec![]);
        for _ in 0..(MAX_EXPR_DEPTH + 50) {
            body = not(body);
        }
        let mut p = empty_program();
        p.invariants = vec![invariant("deep", body)];
        let errs = p
            .validate()
            .expect_err("over-deep invariant must be rejected");
        assert!(
            errs.iter().any(|e| matches!(
                e,
                ValidationError::NestingTooDeep {
                    context: ValidationContext::Invariant { name }
                } if name == "deep"
            )),
            "expected NestingTooDeep for the invariant; got {errs:?}"
        );
    }

    #[test]
    fn nested_for_statements_past_the_limit_are_rejected() {
        // `for z in c: for z in c: ...` - statement nesting is the
        // other recursion dimension the guard covers.
        let mut inner = vec![assert_("A", vec![var("z")])];
        for _ in 0..(MAX_EXPR_DEPTH + 50) {
            inner = vec![for_("z", term(var("c")), inner)];
        }
        let mut p = empty_program();
        p.transformations = vec![transformation("deep", params(&["c"]), inner)];
        let errs = p
            .validate()
            .expect_err("over-deep for-nesting must be rejected");
        assert!(
            errs.iter().any(|e| matches!(
                e,
                ValidationError::NestingTooDeep {
                    context: ValidationContext::Transformation { name, .. }
                } if name == "deep"
            )),
            "expected NestingTooDeep for the transformation; got {errs:?}"
        );
    }

    #[test]
    fn shallow_nesting_passes_the_depth_guard() {
        // A few levels: the guard must add no error to a clean programme.
        let mut p = empty_program();
        p.predicates = vec![predicate("A").build()];
        p.invariants = vec![invariant("shallow", not(not(not(claim("A", vec![])))))];
        assert!(
            p.validate().is_ok(),
            "shallow nesting must validate cleanly"
        );
    }
}
