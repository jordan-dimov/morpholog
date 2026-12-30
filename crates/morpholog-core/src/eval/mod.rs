//! The in-memory evaluator.
//!
//! `find_matches` walks a [`Prop`] against a [`State`] and returns every
//! extended binding context that satisfies it. `eval_value` walks a
//! [`ValueExpr`] and returns the one value it computes. Both return a
//! kernel error instead when the expression cannot be evaluated. The IR
//! keeps values and propositions apart, so neither has a wrong-shape arm.
//!
//! `EvalError` means an expression is ill-formed (type mismatch, unbound
//! variable, wrong `ValueOf` cardinality). It is not a business
//! rejection; that is `Outcome::Rejected`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher};

use jiff::civil::Date;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::definitions::DefinitionTable;
use crate::ir::{
    ArithOp, Builtin, CompareOp, Definition, DefinitionName, OrderedDomain, PredicateName, Prop,
    Subject, Term, Value, ValueExpr, Var,
};
use crate::propose::{Compared, Transition};
use crate::state::{
    ArgHasher, Bindings, Bound, CandidateBucket, ClaimInstance, EvalValue, State, StateRef,
};

/// Errors raised by the evaluator and the transformation runner: an
/// expression or transformation was structurally ill-formed and cannot
/// be run. Distinct from lawful business rejection
/// ([`crate::Outcome::Rejected`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EvalError {
    /// A variable was referenced before being bound by a parameter,
    /// `let`, `for`, or `exists` binding.
    #[error("unbound variable: {0}")]
    UnboundVariable(String),
    /// An operand had the wrong kind (e.g. arithmetic on a subject,
    /// membership in a non-collection).
    #[error("type mismatch: {0}")]
    TypeMismatch(String),
    /// `ValueExpr::ValueOf(predicate, args)` matched zero claims and no
    /// `default` was supplied.
    #[error("value({0}, _): zero matches")]
    ValueOfZeroMatches(String),
    /// `ValueExpr::ValueOf(predicate, args)` matched more than one claim;
    /// the functional-lookup contract requires exactly one match.
    #[error("value({0}, _): multiple matches")]
    ValueOfMultipleMatches(String),
    /// `Term::Actor` was used with no transition in scope, as in an
    /// invariant or derived-claim body. Those judge admitted state, not
    /// a proposer, so authority checks belong in `require`.
    #[error(
        "Term::Actor referenced with no transition in scope (likely used outside a transformation body - e.g., inside an invariant or derived-claim body; authority checks belong in `require`)"
    )]
    UnboundActor,
    /// `Term::DecidedAt` was used with no decision time in scope: outside
    /// a transformation body, or in a body run by a tool that has no
    /// recorded instant to give it.
    #[error(
        "decided_at referenced with no decision time in scope (it is given by the runtime to a transformation body that is being decided, or replayed from its record)"
    )]
    UnboundDecisionTime,
    /// `Prop::Pre` was reached with no pre-state in scope: a derived-claim
    /// body, a transformation `require`, the inner of a nested `pre`, or
    /// an `EvalContext` built with `pre_state: None`.
    #[error(
        "Prop::Pre evaluated with no pre-state in scope (a derived-claim body, a transformation `require`, the inner of nested `pre`, or an EvalContext built with pre_state: None)"
    )]
    PreStateUnavailable,
    /// `new Subject()` asked the subject source for another subject and
    /// it had none: the caller supplied fewer than the transformation
    /// draws (a replayed transcript cut short, say).
    #[error("the subject source ran out: `new Subject()` needed another subject")]
    SubjectSourceExhausted,
    /// An `ArithOp::Div` or `ArithOp::Mod` with a zero divisor. The
    /// proposal fails (or the derived read errors). Gates avoid this by
    /// cross-multiplying with `Mul`.
    #[error("division by zero")]
    DivisionByZero,
    /// A `round(x, quantum)` with a zero or negative quantum. Neither has
    /// a meaning. `Program::validate` catches a literal quantum; this
    /// catches one that arrives through a variable.
    #[error("round quantum must be positive, got {0}")]
    RoundQuantumNotPositive(String),
    /// A period builtin (`period_index`, `period_start_of`) whose span is
    /// not positive; otherwise every date would sit in infinitely many
    /// periods. `Program::validate` catches a literal span; this catches
    /// one that arrives through a defined-call parameter.
    #[error("{builtin} needs a positive span; got {span}")]
    PeriodSpanNotPositive { builtin: &'static str, span: String },
    /// A `period_start_of(anchor, span, index)` whose index is not a
    /// whole number. There is no period between periods.
    /// `Program::validate` catches a literal fraction; this catches a
    /// computed one.
    #[error("period_start_of needs a whole-number index; got {0}")]
    PeriodIndexNotWhole(String),
    /// An arithmetic result outside the exact decimal (or time) range.
    /// Exact or refused, never approximated, never a panic.
    ///
    /// Like every `EvalError`, this is a kernel error (`PgError::Kernel`
    /// at the adapter, the error envelope at the CLI), not a business
    /// rejection: the rule cannot be evaluated over this state. A domain
    /// where extreme values are possible should guard them in its own
    /// rules.
    #[error("arithmetic out of range: {0}")]
    ArithOutOfRange(String),
    /// `max`/`min` over a body that matched nothing. An empty sum has a
    /// typed zero; an empty extremum has no answer, so it refuses rather
    /// than inventing one. Guard with a `require` when "none in force"
    /// should be a lawful rejection instead of an error.
    #[error(
        "{op} over `{body}` matched nothing; an empty {op} has no value (guard it with a require)"
    )]
    EmptyExtremum { op: &'static str, body: String },
    /// A `Prop::Defined` call named a definition the evaluation context
    /// does not carry, so there is no body to expand. `Program::validate`
    /// catches this; the runtime error covers unvalidated IR.
    #[error(
        "call to definition `{0}` but the evaluation context carries no such definition; validate the programme before proposing"
    )]
    UnknownDefinition(String),
    /// A value admitted into a claim field it does not fit: its kind is
    /// not the kind the predicate declares there.
    #[error(
        "`{predicate}` declares field `{field}` {declared}, but the value admitted there is {found}"
    )]
    ClaimKindMismatch {
        predicate: String,
        field: String,
        declared: crate::ir::PredicateArgKind,
        found: crate::ir::PredicateArgKind,
    },
    /// An argument of a kind its parameter does not declare: refused
    /// before the body runs, so nothing is staged.
    #[error(
        "transformation `{transformation}` declares parameter `{parameter}` {declared}, but the argument passed there is {found}"
    )]
    ArgumentKindMismatch {
        transformation: String,
        parameter: String,
        declared: crate::ir::PredicateArgKind,
        found: crate::ir::PredicateArgKind,
    },
    /// An item of an argument that is not a row of the fields its
    /// parameter declares, counted from 0.
    #[error("transformation `{transformation}`, parameter `{parameter}`, row {row}: {problem}")]
    ArgumentRowMismatch {
        transformation: String,
        parameter: String,
        row: usize,
        problem: String,
    },
    /// A value emitted into an intent field it does not fit.
    #[error(
        "intent `{intent}` declares field `{field}` {declared}, but the value emitted there is {found}"
    )]
    IntentKindMismatch {
        intent: String,
        field: String,
        declared: crate::ir::PredicateArgKind,
        found: crate::ir::PredicateArgKind,
    },
}

impl EvalError {
    /// Every name [`Self::kind`] can return, for a contract that lists
    /// them.
    pub const KINDS: &'static [&'static str] = &[
        "unbound_variable",
        "type_mismatch",
        "value_of_zero_matches",
        "value_of_multiple_matches",
        "unbound_actor",
        "unbound_decision_time",
        "pre_state_unavailable",
        "subject_source_exhausted",
        "division_by_zero",
        "round_quantum_not_positive",
        "period_span_not_positive",
        "period_index_not_whole",
        "arith_out_of_range",
        "empty_extremum",
        "unknown_definition",
        "claim_kind_mismatch",
        "argument_kind_mismatch",
        "argument_row_mismatch",
        "intent_kind_mismatch",
    ];

    /// The error's stable name, so a caller can tell one kernel error from
    /// another without reading the message.
    pub fn kind(&self) -> &'static str {
        match self {
            EvalError::UnboundVariable(_) => "unbound_variable",
            EvalError::TypeMismatch(_) => "type_mismatch",
            EvalError::ValueOfZeroMatches(_) => "value_of_zero_matches",
            EvalError::ValueOfMultipleMatches(_) => "value_of_multiple_matches",
            EvalError::UnboundActor => "unbound_actor",
            EvalError::UnboundDecisionTime => "unbound_decision_time",
            EvalError::PreStateUnavailable => "pre_state_unavailable",
            EvalError::SubjectSourceExhausted => "subject_source_exhausted",
            EvalError::DivisionByZero => "division_by_zero",
            EvalError::RoundQuantumNotPositive(_) => "round_quantum_not_positive",
            EvalError::PeriodSpanNotPositive { .. } => "period_span_not_positive",
            EvalError::PeriodIndexNotWhole(_) => "period_index_not_whole",
            EvalError::ArithOutOfRange(_) => "arith_out_of_range",
            EvalError::EmptyExtremum { .. } => "empty_extremum",
            EvalError::UnknownDefinition(_) => "unknown_definition",
            EvalError::ClaimKindMismatch { .. } => "claim_kind_mismatch",
            EvalError::ArgumentKindMismatch { .. } => "argument_kind_mismatch",
            EvalError::ArgumentRowMismatch { .. } => "argument_row_mismatch",
            EvalError::IntentKindMismatch { .. } => "intent_kind_mismatch",
        }
    }

    /// A sum met a value it cannot add: `first` when it was the sum's
    /// first value, so nothing had fixed the kind yet. Shared for the same
    /// reason.
    pub fn sum_cannot_take(first: bool, value: &EvalValue) -> Self {
        if first {
            EvalError::TypeMismatch(format!(
                "Sum expects decimal, duration, or quantity values, got {}",
                runtime_kind_label(value)
            ))
        } else {
            EvalError::TypeMismatch(format!(
                "Sum cannot mix value kinds (next value is {})",
                runtime_kind_label(value)
            ))
        }
    }
}

/// Evaluator context: state(s), bindings, optional actor. Threaded
/// through `find_matches`, `eval_value`, and the helpers that recurse
/// into expression bodies.
#[derive(Clone, Copy)]
pub(crate) struct EvalContext<'a> {
    /// The state lookups read: the candidate (post) state when checking a
    /// proposal's invariants, the pre-transition state inside `pre(...)`,
    /// otherwise the only state there is.
    pub(crate) state: StateRef<'a>,
    /// Pre-transition state when both states are in scope. Cleared inside
    /// a `Pre` subtree, so `pre(pre(...))` surfaces `PreStateUnavailable`.
    pub(crate) pre_state: Option<&'a State>,
    pub(crate) bindings: &'a Bindings,
    /// The proposing transition's actor; `None` in one-state contexts.
    /// `Term::Actor` reached with `actor: None` surfaces `UnboundActor`.
    pub(crate) transition: Option<&'a Transition>,
    /// The programme's definitions, for resolving `Prop::Defined` calls.
    pub(crate) definitions: DefinitionTable<'a>,
    /// Results computed elsewhere for particular `Sum` nodes, keyed by
    /// the node: a sum found here is not evaluated against the state.
    sums: Option<&'a SumResults<'a>>,
    /// The answer tables of the recursive condition whose body is being
    /// evaluated, if one is.
    tables: Option<&'a recursion::Tables>,
    /// This evaluation's computed aggregates, when it keeps them. Absent
    /// for the whole of a recursive condition's fixpoint, where a body's
    /// answer grows between rounds.
    memo: Option<&'a Memo<'a>>,
}

type SumResults<'a> = std::collections::HashMap<*const ValueExpr, &'a Result<EvalValue, EvalError>>;

impl<'a> EvalContext<'a> {
    pub(crate) fn new(
        state: &'a State,
        pre_state: Option<&'a State>,
        bindings: &'a Bindings,
        transition: Option<&'a Transition>,
        definitions: DefinitionTable<'a>,
    ) -> Self {
        Self::over(
            StateRef::Owned(state),
            pre_state,
            bindings,
            transition,
            definitions,
        )
    }

    /// A context over whatever the evaluation reads: an owned state or a
    /// candidate view.
    pub(crate) fn over(
        state: StateRef<'a>,
        pre_state: Option<&'a State>,
        bindings: &'a Bindings,
        transition: Option<&'a Transition>,
        definitions: DefinitionTable<'a>,
    ) -> Self {
        Self {
            state,
            pre_state,
            bindings,
            transition,
            definitions,
            sums: None,
            tables: None,
            memo: None,
        }
    }

    /// Keep this evaluation's aggregates in `memo`.
    pub(crate) fn with_memo(self, memo: &'a Memo<'a>) -> Self {
        Self {
            memo: memo::memo_on().then_some(memo),
            ..self
        }
    }

    /// Swap in extended bindings; used when descending into a
    /// conjunct, an `Implies` right side, or a quantifier body.
    pub(crate) fn with_bindings(&self, bindings: &'a Bindings) -> Self {
        Self { bindings, ..*self }
    }

    /// Enter a `Prop::Pre` subtree: state becomes the previous
    /// pre-state, pre-state is cleared. `None` if no pre-state was
    /// in scope; caller surfaces `PreStateUnavailable`.
    pub(crate) fn enter_pre(&self) -> Option<Self> {
        Some(Self {
            state: StateRef::Owned(self.pre_state?),
            pre_state: None,
            ..*self
        })
    }

    /// Enter a definition body: a fresh frame with only the call's
    /// parameter bindings, no pre-state and no actor. Bodies are
    /// context-free, so `pre(...)` or `actor` in unvalidated IR raise
    /// their usual context errors here.
    fn enter_definition(&self, frame: &'a Bindings) -> Self {
        Self {
            state: self.state,
            pre_state: None,
            bindings: frame,
            transition: None,
            definitions: self.definitions,
            sums: None,
            tables: None,
            memo: self.memo,
        }
    }
}

/// Evaluate a value expression over bindings alone: no state, no
/// definitions, no actor. Each `Sum` node evaluates to the result `sums`
/// gives it, sums counted in the order the kernel evaluates them (an
/// operator's left side before its right, a call's arguments in order),
/// so the kernel's own order decides which error wins. `None` when the
/// expression reads state some other way, or `sums` does not give one
/// result per sum.
pub fn eval_value_over(
    expr: &ValueExpr,
    bindings: &std::collections::HashMap<Var, EvalValue>,
    sums: &[Result<EvalValue, EvalError>],
) -> Option<Result<EvalValue, EvalError>> {
    fn sums_in_order(expr: &ValueExpr, out: &mut Vec<*const ValueExpr>) -> bool {
        match expr {
            ValueExpr::Sum { .. } => {
                out.push(std::ptr::from_ref(expr));
                true
            }
            ValueExpr::Arith { left, right, .. } => {
                sums_in_order(left, out) && sums_in_order(right, out)
            }
            ValueExpr::Call { args, .. } => args.iter().all(|a| sums_in_order(a, out)),
            ValueExpr::Term(_) => true,
            ValueExpr::ValueOf { .. }
            | ValueExpr::Cond { .. }
            | ValueExpr::Extremum { .. }
            | ValueExpr::Defined { .. } => false,
        }
    }
    let mut nodes: Vec<*const ValueExpr> = Vec::new();
    if !sums_in_order(expr, &mut nodes) || nodes.len() != sums.len() {
        return None;
    }
    let table: SumResults<'_> = nodes.into_iter().zip(sums).collect();
    let empty = State::default();
    let bindings: Bindings = bindings
        .iter()
        .map(|(var, value)| (var.clone(), Bound::from(value.clone())))
        .collect();
    let ctx = EvalContext {
        sums: Some(&table),
        ..EvalContext::new(&empty, None, &bindings, None, DefinitionTable::new(&[]))
    };
    Some(eval_value(expr, &ctx))
}

/// For two instants, dates or spans met by a decimal comparator, the
/// comparators that order them, as the static check suggests.
fn temporal_comparators(left: &EvalValue, right: &EvalValue) -> String {
    let (domain, kinds) = match (left, right) {
        (EvalValue::Timestamp(_), EvalValue::Timestamp(_)) => {
            (OrderedDomain::Timestamp, "timestamps")
        }
        (EvalValue::Date(_), EvalValue::Date(_)) => (OrderedDomain::Date, "dates"),
        (EvalValue::Duration(_), EvalValue::Duration(_)) => (OrderedDomain::Duration, "durations"),
        _ => return String::new(),
    };
    let token = |op| crate::format::compare_token(op, domain);
    format!(
        "; two {kinds} compare with `{}`, `{}`, `{}` or `{}`",
        token(CompareOp::Lt),
        token(CompareOp::Le),
        token(CompareOp::Gt),
        token(CompareOp::Ge)
    )
}

/// Why two runtime values cannot be ordered under `domain`, or `None`
/// when they can. One authority for the interpreter and the compiled
/// checks, so both report the same error for the same operands.
pub fn ordered_compare_error(
    domain: OrderedDomain,
    left: &EvalValue,
    right: &EvalValue,
) -> Option<EvalError> {
    match (domain, left, right) {
        (OrderedDomain::Decimal, EvalValue::Decimal(_), EvalValue::Decimal(_))
        | (OrderedDomain::Date, EvalValue::Date(_), EvalValue::Date(_))
        | (OrderedDomain::Timestamp, EvalValue::Timestamp(_), EvalValue::Timestamp(_))
        | (OrderedDomain::Duration, EvalValue::Duration(_), EvalValue::Duration(_)) => None,
        // A `Decimal[U]` is an exact decimal with a unit label; two
        // quantities compare only under the same unit.
        (
            OrderedDomain::Decimal,
            EvalValue::Quantity { unit: u, .. },
            EvalValue::Quantity { unit: v, .. },
        ) => (u != v).then(|| {
            EvalError::TypeMismatch(format!(
                "cannot compare Decimal[{u}] with Decimal[{v}]: \
                 comparison requires the same unit"
            ))
        }),
        (OrderedDomain::Decimal, l, r) => Some(EvalError::TypeMismatch(format!(
            "comparison expects two decimal-domain operands of one flavour \
             (bare decimals, or quantities of the same unit); got {} vs {}{}",
            runtime_kind_label(l),
            runtime_kind_label(r),
            temporal_comparators(l, r),
        ))),
        (OrderedDomain::Date, _, _) => Some(EvalError::TypeMismatch(
            "comparison expects civil-date operands".to_string(),
        )),
        (OrderedDomain::Timestamp, _, _) => Some(EvalError::TypeMismatch(
            "comparison expects timestamp operands".to_string(),
        )),
        (OrderedDomain::Duration, _, _) => Some(EvalError::TypeMismatch(
            "comparison expects duration operands".to_string(),
        )),
    }
}

/// Evaluate an ordered comparison. Both operands must resolve to the
/// `domain`'s runtime kind. Returns the unchanged bindings when it
/// holds, empty otherwise.
fn ordered_comparison(
    left: &ValueExpr,
    right: &ValueExpr,
    op: CompareOp,
    domain: OrderedDomain,
    ctx: &EvalContext<'_>,
) -> Result<Vec<Bindings>, EvalError> {
    let l = eval_value(left, ctx)?;
    let r = eval_value(right, ctx)?;
    if let Some(ordering) = exact_ordering(&l, &r) {
        return Ok(verdict(
            ctx.bindings,
            apply_cmp(op, ordering?, std::cmp::Ordering::Equal),
        ));
    }
    if let Some(e) = ordered_compare_error(domain, &l, &r) {
        return Err(e);
    }
    let holds = match (l, r) {
        (EvalValue::Decimal(a), EvalValue::Decimal(b)) => apply_cmp(op, a, b),
        (EvalValue::Quantity { amount: a, .. }, EvalValue::Quantity { amount: b, .. }) => {
            apply_cmp(op, a, b)
        }
        (EvalValue::Date(a), EvalValue::Date(b)) => apply_cmp(op, a, b),
        (EvalValue::Timestamp(a), EvalValue::Timestamp(b)) => apply_cmp(op, a, b),
        (EvalValue::Duration(a), EvalValue::Duration(b)) => apply_cmp(op, a, b),
        (l, r) => {
            return Err(EvalError::TypeMismatch(format!(
                "ordered_compare_error admitted {} vs {} under {domain:?}",
                runtime_kind_label(&l),
                runtime_kind_label(&r)
            )));
        }
    };
    Ok(verdict(ctx.bindings, holds))
}

/// Apply a [`CompareOp`] to two operands of an ordered domain.
fn apply_cmp<T: PartialOrd>(op: CompareOp, a: T, b: T) -> bool {
    match op {
        CompareOp::Le => a <= b,
        CompareOp::Lt => a < b,
        CompareOp::Ge => a >= b,
        CompareOp::Gt => a > b,
    }
}

/// `a xor b` means exactly one: `(a or b) and not (a and b)`, where
/// neither side binds a name for the other (`XorBindsName`). `find_matches` evaluates this
/// expansion, and the validator measures its depth, so a deep xor cannot
/// pass the depth guard and then overflow evaluation.
pub(crate) fn lower_xor(left: &Prop, right: &Prop) -> Prop {
    Prop::And(vec![
        Prop::Or(vec![left.clone(), right.clone()]),
        Prop::Not(Box::new(Prop::And(vec![left.clone(), right.clone()]))),
    ])
}

/// Build a definition call's frame: the bindings its body runs under.
/// A ground argument (a literal, `actor`, or a bound variable) pre-binds
/// its parameter; an unbound variable or wildcard leaves it free, so the
/// body generates values for it. Nothing else from the caller enters, so
/// a body cannot capture surrounding scope.
///
/// The evaluator, the failure walk and the missing-claims walk all build
/// their body context here.
pub(crate) fn definition_call_frame(
    def: &Definition,
    args: &[Term],
    ctx: &EvalContext<'_>,
) -> Result<Bindings, EvalError> {
    if args.len() != def.parameters.len() {
        return Err(EvalError::TypeMismatch(format!(
            "definition {} takes {} argument(s) but the call passes {}",
            def.name,
            def.parameters.len(),
            args.len()
        )));
    }
    let mut frame = Bindings::new();
    for (param, arg) in def.parameters.iter().zip(args) {
        match arg {
            Term::Wildcard => {}
            Term::Var(v) => {
                if let Some(value) = ctx.bindings.get(v) {
                    frame.insert(param.clone(), value.clone());
                }
            }
            // Literals and `actor` resolve at the call site; the body sees
            // the actor only as an ordinary subject value.
            other @ (Term::Literal(_) | Term::Actor | Term::DecidedAt) => {
                frame.insert(
                    param.clone(),
                    Bound::from(resolve_term(other, ctx.bindings, ctx.transition)?),
                );
            }
        }
    }
    Ok(frame)
}

/// Past this many distinct matches a defined call finds an equal one by
/// hash rather than by scanning.
const SCAN_UP_TO: usize = 8;

/// Evaluate a call to a named definition. The body runs under the call
/// frame (see [`definition_call_frame`]); each body match projects its
/// parameter values back onto the call's arguments, extending the
/// caller's bindings. Each distinct projection is yielded once, so two
/// internal witnesses for the same arguments cannot double-count in a
/// `Sum`.
fn find_defined_matches(
    name: &DefinitionName,
    args: &[Term],
    ctx: &EvalContext<'_>,
) -> Result<Vec<Bindings>, EvalError> {
    let def = ctx
        .definitions
        .get(name)
        .ok_or_else(|| EvalError::UnknownDefinition(name.to_string()))?;
    let Some(body) = def.body.as_prop() else {
        return Err(EvalError::TypeMismatch(format!(
            "definition {name} names a figure, not a condition; compare its value"
        )));
    };
    let frame = definition_call_frame(def, args, ctx)?;
    let inside = ctx.enter_definition(&frame);
    // Kept only for a call with a value left to find: any other has one
    // row at most. A condition that calls itself is solved without a memo,
    // so what is kept of it is its whole answer.
    let memo = ctx.memo.filter(|_| frame.len() < def.parameters.len());
    let mut kept = memo.and_then(|memo| memo.matches(def, &inside));
    let mut fresh = Vec::new();
    if kept.is_none() {
        fresh = match ctx.tables {
            Some(tables) if tables.answers(name) => tables.read(def, &frame),
            _ if crate::recursion::asks_itself(def) => recursion::solve(def, body, &frame, ctx)?,
            _ => find_matches(body, &inside)?,
        };
        if let Some(memo) = memo
            && fresh.len() > memo::KEEP_OVER
        {
            kept = Some(memo.keep_matches(def, &inside, std::mem::take(&mut fresh)));
        }
    }

    // Every match extends the same bindings with the arguments the call
    // left to find, so two matches are equal exactly when those hold equal
    // values.
    let mut distinct = Distinct::<ArgHasher>::over(args, ctx.bindings);
    let mut project = |m: &Bindings| -> Result<(), EvalError> {
        let mut extended = copy_bindings(ctx.bindings);
        let mut admit = true;
        for (param, arg) in def.parameters.iter().zip(args) {
            // Validation guarantees the body binds every parameter;
            // unvalidated IR gets the usual unbound-variable error.
            let Some(value) = m.get(param) else {
                return Err(EvalError::UnboundVariable(param.to_string()));
            };
            if let Term::Var(v) = arg {
                match extended.get(v) {
                    // A pre-bound variable already agrees. A repeated
                    // unbound one (`f(x, x)`) must project the same value
                    // everywhere, or the match is dropped.
                    Some(prev) if prev != value => {
                        admit = false;
                        break;
                    }
                    Some(_) => {}
                    None => {
                        extended.insert(v.clone(), value.clone());
                    }
                }
            }
        }
        if !admit {
            return Ok(());
        }
        distinct.add(extended);
        Ok(())
    };
    // Fresh matches are let go one by one, which keeps the memory warm.
    for m in fresh {
        project(&m)?;
    }
    for m in kept.iter().flat_map(|kept| kept.iter()) {
        project(m)?;
    }
    Ok(distinct.rows)
}

/// Matches kept once each, in the order they came. A few are compared one
/// by one. Past [`SCAN_UP_TO`] each is found by a hash of its values and
/// compared where it stands, so none is copied to be looked up.
struct Distinct<'a, S = ArgHasher> {
    args: &'a [Term],
    caller: &'a Bindings,
    /// The names the call left to find, gathered at the second match.
    names: Vec<&'a Var>,
    rows: Vec<Bindings>,
    /// The last row of each hash, once there are enough to look up.
    last: Option<HashMap<u64, usize, S>>,
    /// For each row in `last`, the one before it of the same hash.
    before: Vec<Option<usize>>,
}

impl<'a, S: BuildHasher + Clone + Default> Distinct<'a, S> {
    fn over(args: &'a [Term], caller: &'a Bindings) -> Self {
        Self {
            args,
            caller,
            names: Vec::new(),
            rows: Vec::new(),
            last: None,
            before: Vec::new(),
        }
    }

    fn add(&mut self, row: Bindings) {
        if self.rows.is_empty() {
            self.rows.push(row);
            return;
        }
        if self.rows.len() == 1 && self.names.is_empty() {
            let caller = self.caller;
            self.names = self
                .args
                .iter()
                .filter_map(|arg| match arg {
                    Term::Var(v) if !caller.contains_key(v) => Some(v),
                    Term::Var(_)
                    | Term::Wildcard
                    | Term::Literal(_)
                    | Term::Actor
                    | Term::DecidedAt => None,
                })
                .collect();
        }
        let names = &self.names;
        let same = |kept: &Bindings| names.iter().all(|name| kept.get(*name) == row.get(*name));
        if self.rows.len() <= SCAN_UP_TO {
            if !self.rows.iter().any(same) {
                self.rows.push(row);
            }
            return;
        }
        let last = self.last.get_or_insert_default();
        let hasher = last.hasher().clone();
        let hash = |row: &Bindings| {
            let mut state = hasher.build_hasher();
            for name in names {
                row.get(*name).hash(&mut state);
            }
            state.finish()
        };
        for (at, kept) in self.rows.iter().enumerate().skip(self.before.len()) {
            self.before.push(last.insert(hash(kept), at));
        }
        let hash = hash(&row);
        let mut at = last.get(&hash).copied();
        while let Some(kept) = at {
            if same(&self.rows[kept]) {
                return;
            }
            at = self.before[kept];
        }
        self.before.push(last.insert(hash, self.rows.len()));
        self.rows.push(row);
    }
}

/// A predicate-shaped truth: the unchanged binding set when `holds`,
/// no bindings otherwise.
fn verdict(base: &Bindings, holds: bool) -> Vec<Bindings> {
    if holds {
        vec![copy_bindings(base)]
    } else {
        vec![]
    }
}

/// A copy of `bindings` for a match to extend or keep: the matcher's one
/// copy, counted under the measurement feature.
fn copy_bindings(bindings: &Bindings) -> Bindings {
    crate::state::tally::binding_copy(bindings.len());
    bindings.clone()
}

pub(crate) fn find_matches(p: &Prop, ctx: &EvalContext<'_>) -> Result<Vec<Bindings>, EvalError> {
    match p {
        Prop::Claim { predicate, args } => find_claim_matches(predicate, args, ctx),
        Prop::Defined { name, args } => find_defined_matches(name, args, ctx),
        Prop::And(props) => find_conjunction(props, ctx),
        Prop::Or(props) => find_disjunction(props, ctx),
        Prop::Xor(left, right) => find_matches(&lower_xor(left, right), ctx),
        Prop::Not(inner) => {
            let m = find_matches(inner, ctx)?;
            Ok(verdict(ctx.bindings, m.is_empty()))
        }
        Prop::Pre(inner) => {
            let pre_ctx = ctx.enter_pre().ok_or(EvalError::PreStateUnavailable)?;
            find_matches(inner, &pre_ctx)
        }
        // Implication and forall evaluate every binding before answering
        // false, so an error at any binding wins over false whatever the
        // match order. Which of two errors wins is not decided here.
        Prop::Implies { left, right } => {
            let lm = find_matches(left, ctx)?;
            let mut holds = true;
            for m in lm {
                if find_matches(right, &ctx.with_bindings(&m))?.is_empty() {
                    holds = false;
                }
            }
            Ok(verdict(ctx.bindings, holds))
        }
        Prop::Exists { binding: _, body } => {
            if let Some(memo) = ctx.memo
                && let Some(holds) = memo.exists(p, ctx)
            {
                return Ok(verdict(ctx.bindings, holds));
            }
            let m = find_matches(body, ctx)?;
            Ok(verdict(ctx.bindings, !m.is_empty()))
        }
        Prop::Forall {
            binding: _,
            source,
            body,
        } => {
            let sm = find_matches(source, ctx)?;
            let mut holds = true;
            for m in sm {
                if find_matches(body, &ctx.with_bindings(&m))?.is_empty() {
                    holds = false;
                }
            }
            Ok(verdict(ctx.bindings, holds))
        }
        Prop::Eq(lhs, rhs) => {
            let l = eval_value(lhs, ctx)?;
            let r = eval_value(rhs, ctx)?;
            Ok(verdict(ctx.bindings, l == r))
        }
        Prop::Compare {
            op,
            domain,
            left,
            right,
        } => ordered_comparison(left, right, *op, *domain, ctx),
        Prop::Neq(lhs, rhs) => {
            let l = eval_value(lhs, ctx)?;
            let r = eval_value(rhs, ctx)?;
            Ok(verdict(ctx.bindings, l != r))
        }
        Prop::In(elem, coll) => find_in_matches(elem, coll, ctx),
    }
}

/// An exact span as a decimal count of nanoseconds, so two durations
/// divide exactly. Always fits: |i64 seconds| * 1e9 + nanos < 2^96.
fn duration_nanos_decimal(d: jiff::SignedDuration) -> Decimal {
    let nanos = i128::from(d.as_secs()) * 1_000_000_000 + i128::from(d.subsec_nanos());
    Decimal::try_from_i128_with_scale(nanos, 0)
        .unwrap_or_else(|_| unreachable!("duration nanoseconds always fit a Decimal"))
}

/// A runtime value's kind as authors write it, for error messages.
/// Quantities show their unit (`Decimal[USD]`).
fn runtime_kind_label(v: &EvalValue) -> String {
    match v {
        EvalValue::Decimal(_) => "decimal".to_string(),
        EvalValue::Subject(_) => "subject".to_string(),
        EvalValue::Bool(_) => "bool".to_string(),
        EvalValue::Date(_) => "date".to_string(),
        EvalValue::Timestamp(_) => "timestamp".to_string(),
        EvalValue::Duration(_) => "duration".to_string(),
        EvalValue::CalendarSpan(_) => "calendar span".to_string(),
        EvalValue::Quantity { unit, .. } => format!("Decimal[{unit}]"),
        EvalValue::Fraction(n) => n
            .unit()
            .map_or_else(|| "decimal".to_string(), |unit| format!("Decimal[{unit}]")),
        EvalValue::Collection(_) => "collection".to_string(),
    }
}

/// Shift a civil date by whole months, then whole days. Months move the
/// (year, month) and clamp the day to the destination month's length;
/// days then step one civil day at a time. `None` when the result leaves
/// the representable calendar.
fn shift_date(d: Date, months: i64, days: i64) -> Option<Date> {
    let total = i64::from(d.year()) * 12 + i64::from(d.month()) - 1 + months;
    let year = i16::try_from(total.div_euclid(12)).ok()?;
    #[expect(clippy::cast_possible_truncation, reason = "rem_euclid(12) is 0 to 11")]
    let month = (total.rem_euclid(12) + 1) as i8;
    let first = Date::new(year, month, 1).ok()?;
    let day = d.day().min(first.days_in_month());
    let landed = Date::new(year, month, day).ok()?;
    let day_span = jiff::Span::new().try_days(days).ok()?;
    landed.checked_add(day_span).ok()
}

/// The anniversary-anchored period index: the greatest integer n with
/// `period_boundary(n) <= at`. Periods are half-open, `[B(n), B(n+1))`,
/// so an exact anniversary starts the new period and dates before the
/// anchor get negative indexes. A boundary outside the calendar counts
/// as minus or plus infinity, so the outermost periods are clipped and
/// every representable (anchor, at) pair has an answer. Found by binary
/// search over the monotone boundaries.
fn period_index_of(
    anchor: Date,
    span: crate::calendar::CalendarSpan,
    at: Date,
) -> Result<i64, EvalError> {
    require_positive_span("period_index", span)?;
    let boundary = |n: i64| period_boundary(anchor, span, n);
    let at_or_before = |n: i64| -> bool {
        match boundary(n) {
            Some(b) => b <= at,
            // Off the calendar. A positive span can only leave upward for
            // n > 0 and downward for n < 0: below counts as minus
            // infinity (always at-or-before), above as plus infinity.
            None => n < 0,
        }
    };
    // Each positive span moves a boundary by at least one day, so no
    // index can exceed the calendar's day range, plus room for the
    // clipped outer periods.
    let cap: i64 = days_between(Date::MIN, Date::MAX) + 2;
    let (mut lo, mut hi) = (-cap, cap);
    // Cannot fire given the cap above. A release-build assert, because a
    // broken bracket would otherwise return a silently wrong index.
    assert!(
        at_or_before(lo) && !at_or_before(hi),
        "period_index bracket must hold by construction"
    );
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if at_or_before(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

/// Boundary n of an anniversary-anchored schedule: the anchor shifted
/// once by n times the span. Never n repeated hops, because month-end
/// clamping would make those drift. `None` when the boundary leaves the
/// calendar. Shared by `period_index` (which clips) and
/// `period_start_of` (which refuses).
fn period_boundary(anchor: Date, span: crate::calendar::CalendarSpan, n: i64) -> Option<Date> {
    shift_date(
        anchor,
        n.checked_mul(i64::from(span.months))?,
        n.checked_mul(i64::from(span.days))?,
    )
}

/// The period builtins need a positive span, or every date would sit in
/// infinitely many periods.
fn require_positive_span(
    builtin: &'static str,
    span: crate::calendar::CalendarSpan,
) -> Result<(), EvalError> {
    if span.months < 0 || span.days < 0 || (span.months == 0 && span.days == 0) {
        return Err(EvalError::PeriodSpanNotPositive {
            builtin,
            span: span.to_string(),
        });
    }
    Ok(())
}

/// The start of every `step`-wide period, anchored at the Unix epoch,
/// that meets `[from, until)`. Division is Euclidean, so a window before
/// 1970 aligns the same way as one after it. A start outside the
/// timeline is refused by name; the window gate validation demands
/// keeps the count the rule's own.
pub(crate) fn period_starts(
    from: jiff::Timestamp,
    until: jiff::Timestamp,
    step: jiff::SignedDuration,
) -> Result<Vec<EvalValue>, EvalError> {
    let step_ns = step.as_nanos();
    if step_ns <= 0 {
        return Err(EvalError::PeriodSpanNotPositive {
            builtin: "periods",
            span: step.to_string(),
        });
    }
    // An empty window meets nothing, whatever period `from` sits in.
    if until <= from {
        return Ok(Vec::new());
    }
    let until_ns = until.as_nanosecond();
    let mut start_ns = from.as_nanosecond().div_euclid(step_ns) * step_ns;
    // jiff's constructor asserts its range rather than reporting it.
    let timeline = jiff::Timestamp::MIN.as_nanosecond()..=jiff::Timestamp::MAX.as_nanosecond();
    let mut starts = Vec::new();
    while start_ns < until_ns {
        if !timeline.contains(&start_ns) {
            return Err(EvalError::ArithOutOfRange(format!(
                "periods: the period holding {from} starts before the timeline begins"
            )));
        }
        let start = jiff::Timestamp::from_nanosecond(start_ns).map_err(|e| {
            EvalError::ArithOutOfRange(format!("periods: a period start leaves the timeline: {e}"))
        })?;
        starts.push(EvalValue::Timestamp(start));
        start_ns += step_ns;
    }
    Ok(starts)
}

/// The first day of period `index`: the inverse of [`period_index_of`]
/// wherever the boundary is representable. `period_index` clips its
/// outer periods, but an index whose boundary leaves the calendar has no
/// date to return, so this refuses, as `date + span` does.
fn period_start_of_date(
    anchor: Date,
    span: crate::calendar::CalendarSpan,
    index: Decimal,
) -> Result<Date, EvalError> {
    require_positive_span("period_start_of", span)?;
    if !index.is_integer() {
        return Err(EvalError::PeriodIndexNotWhole(index.to_string()));
    }
    i64::try_from(index)
        .ok()
        .and_then(|n| period_boundary(anchor, span, n))
        .ok_or_else(|| {
            EvalError::ArithOutOfRange(format!(
                "period_start_of: period {index}'s boundary is outside the representable calendar"
            ))
        })
}

/// The signed count of civil days from `from` to `to` (positive when
/// `to` is later). Total for in-range dates: the difference of two
/// representable dates always fits the day unit.
fn days_between(from: Date, to: Date) -> i64 {
    from.until(to)
        .map(|span| i64::from(span.get_days()))
        .unwrap_or_else(|_| unreachable!("the gap between two civil dates always fits in days"))
}

/// The claims worth checking when matching `predicate(args)`, narrowed
/// by the most selective ground argument. Shared by
/// [`find_claim_matches`], [`matching_claims`] and the `ValueOf` lookup.
enum Candidates<'a> {
    /// A ground argument named a `(predicate, position, value)` bucket
    /// that does not exist, so no admitted claim can match.
    None,
    /// The narrowed bucket of claims to check.
    Indexed(CandidateBucket<'a>),
    /// No ground argument to narrow on; every claim of this predicate
    /// is a candidate.
    All,
}

/// Narrow `predicate(args)` to its candidate claims by the most
/// selective ground argument (a literal, a bound variable, or `actor`).
/// For `JournalLine(entry, _, d, _)` inside `forall entry: ...`, the
/// bound `entry` limits the scan to that entry's lines. A missing bucket
/// gives [`Candidates::None`]; no ground argument gives
/// [`Candidates::All`].
///
/// A term the transition gives (`actor`, `decided_at`) with no
/// transition to give it raises its error up front. Otherwise an earlier
/// empty bucket could return no matches before the loop reached it.
fn select_candidates<'a>(
    predicate: &PredicateName,
    args: &[Term],
    ctx: &EvalContext<'a>,
) -> Result<Candidates<'a>, EvalError> {
    let EvalContext {
        state,
        bindings: base,
        transition,
        ..
    } = *ctx;

    for term in args {
        if let Some(Err(e)) = given(term, transition) {
            return Err(e);
        }
    }

    let mut best: Option<CandidateBucket<'a>> = None;
    for (pos, term) in args.iter().enumerate() {
        // A bound value is only a lookup key here, so it is borrowed.
        let ground = match term {
            Term::Wildcard => None,
            Term::Var(name) => base.get(name).map(|v| Cow::Borrowed(&**v)),
            // No admitted claim can carry a calendar span, so as a
            // ground argument it matches nothing.
            Term::Literal(Value::CalendarSpan(_)) => None,
            Term::Literal(lit) => Some(Cow::Owned(EvalValue::from(lit))),
            Term::Actor | Term::DecidedAt => match given(term, transition) {
                Some(value) => Some(Cow::Owned(value?)),
                None => None,
            },
        };
        let Some(value) = ground else {
            continue;
        };
        match state.claim_candidates(predicate, pos, &value) {
            None => return Ok(Candidates::None),
            Some(bucket) => match &best {
                Some(prev) if prev.estimate_len() <= bucket.estimate_len() => {}
                _ => best = Some(bucket),
            },
        }
    }

    Ok(best.map_or(Candidates::All, Candidates::Indexed))
}

pub(crate) fn find_claim_matches(
    predicate: &PredicateName,
    args: &[Term],
    ctx: &EvalContext<'_>,
) -> Result<Vec<Bindings>, EvalError> {
    let EvalContext {
        state,
        bindings: base,
        transition,
        ..
    } = *ctx;
    let mut out = vec![];
    match select_candidates(predicate, args, ctx)? {
        Candidates::None => {}
        Candidates::Indexed(bucket) => {
            for claim in bucket.iter() {
                if claim.args.len() != args.len() {
                    continue;
                }
                if let Some(b) = unify_args(args, &claim.args, base, transition) {
                    out.push(b);
                }
            }
        }
        Candidates::All => {
            for claim in state.claims_for_name(predicate) {
                if claim.args.len() != args.len() {
                    continue;
                }
                if let Some(b) = unify_args(args, &claim.args, base, transition) {
                    out.push(b);
                }
            }
        }
    }
    Ok(out)
}

/// The admitted claims of `predicate` whose args unify with `args`
/// under `ctx`, cloned. Like [`find_claim_matches`] but returns the
/// claims rather than bindings, so retract can record what it removed.
pub(crate) fn matching_claims(
    predicate: &PredicateName,
    args: &[Term],
    ctx: &EvalContext<'_>,
) -> Result<Vec<ClaimInstance>, EvalError> {
    let EvalContext {
        state,
        bindings: base,
        transition,
        ..
    } = *ctx;
    let mut out = vec![];
    match select_candidates(predicate, args, ctx)? {
        Candidates::None => {}
        Candidates::Indexed(bucket) => {
            for claim in bucket.iter() {
                if claim.args.len() == args.len()
                    && claim_matches(args, &claim.args, base, transition)
                {
                    out.push(claim.clone());
                }
            }
        }
        Candidates::All => {
            for claim in state.claims_for_name(predicate) {
                if claim.args.len() == args.len()
                    && claim_matches(args, &claim.args, base, transition)
                {
                    out.push(claim.clone());
                }
            }
        }
    }
    Ok(out)
}

/// Match a claim pattern against values without cloning `base`. Returns
/// the new variable bindings as borrowed pairs, or `None` on a mismatch.
/// A variable repeated in one pattern must bind the same value each
/// time. Shared by [`unify_args`] and [`claim_matches`].
///
/// Lists of different lengths never match; checked here because the
/// `zip` below would otherwise match a prefix.
fn match_args<'a>(
    patterns: &'a [Term],
    values: &'a [EvalValue],
    base: &Bindings,
    transition: Option<&Transition>,
) -> Option<Vec<(&'a Var, &'a EvalValue)>> {
    if patterns.len() != values.len() {
        return None;
    }
    let mut new: Vec<(&Var, &EvalValue)> = Vec::new();
    for (p, v) in patterns.iter().zip(values.iter()) {
        match p {
            Term::Wildcard => {}
            Term::Var(name) => {
                if let Some(existing) = base.get(name) {
                    if **existing != *v {
                        return None;
                    }
                } else if let Some((_, existing)) = new.iter().find(|(k, _)| *k == name) {
                    if *existing != v {
                        return None;
                    }
                } else {
                    new.push((name, v));
                }
            }
            Term::Literal(Value::Subject(s)) => match v {
                EvalValue::Subject(id) if id == s => {}
                EvalValue::Fraction(_)
                | EvalValue::Decimal(_)
                | EvalValue::Subject(_)
                | EvalValue::Bool(_)
                | EvalValue::Collection(_)
                | EvalValue::Date(_)
                | EvalValue::Timestamp(_)
                | EvalValue::Duration(_)
                | EvalValue::CalendarSpan(_)
                | EvalValue::Quantity { .. } => return None,
            },
            // A stored value is never a calendar span, so the pattern
            // cannot match one.
            Term::Literal(Value::CalendarSpan(_)) => return None,
            Term::Literal(lit) => {
                if *v != EvalValue::from(lit) {
                    return None;
                }
            }
            Term::Actor | Term::DecidedAt => match given(p, transition) {
                Some(Ok(g)) if g == *v => {}
                _ => return None,
            },
        }
    }
    Some(new)
}

/// Unify `patterns` against `values`, extending `base` with the new
/// bindings. `base` is cloned only on a match.
pub(crate) fn unify_args(
    patterns: &[Term],
    values: &[EvalValue],
    base: &Bindings,
    transition: Option<&Transition>,
) -> Option<Bindings> {
    let new = match_args(patterns, values, base, transition)?;
    let mut b = copy_bindings(base);
    for (name, v) in new {
        b.insert(name.clone(), Bound::from(v.clone()));
    }
    Some(b)
}

/// Whether `patterns` unify against `values` under `base`, without
/// building bindings. For lookups that need only a yes or no
/// (`matching_claims`, `ValueOf`).
pub(crate) fn claim_matches(
    patterns: &[Term],
    values: &[EvalValue],
    base: &Bindings,
    transition: Option<&Transition>,
) -> bool {
    match_args(patterns, values, base, transition).is_some()
}

pub(crate) fn find_conjunction(
    props: &[Prop],
    ctx: &EvalContext<'_>,
) -> Result<Vec<Bindings>, EvalError> {
    let mut current = vec![copy_bindings(ctx.bindings)];
    for prop in props {
        let mut next = vec![];
        for b in &current {
            next.extend(find_matches(prop, &ctx.with_bindings(b))?);
        }
        if next.is_empty() {
            return Ok(vec![]);
        }
        current = next;
    }
    Ok(current)
}

/// Evaluate a disjunction: the binding sets of every branch, each run
/// against the same base context, concatenated. No deduplication, like
/// `find_conjunction`.
pub(crate) fn find_disjunction(
    props: &[Prop],
    ctx: &EvalContext<'_>,
) -> Result<Vec<Bindings>, EvalError> {
    let mut out = vec![];
    for prop in props {
        out.extend(find_matches(prop, ctx)?);
    }
    Ok(out)
}

pub(crate) fn find_in_matches(
    elem: &Term,
    coll: &ValueExpr,
    ctx: &EvalContext<'_>,
) -> Result<Vec<Bindings>, EvalError> {
    let base = ctx.bindings;
    let transition = ctx.transition;
    let coll_val = match coll {
        ValueExpr::Term(t) => resolve_term_shared(t, base, transition)?,
        grid @ (ValueExpr::Arith { .. }
        | ValueExpr::Sum { .. }
        | ValueExpr::Extremum { .. }
        | ValueExpr::ValueOf { .. }
        | ValueExpr::Cond { .. }
        | ValueExpr::Call { .. }
        | ValueExpr::Defined { .. }) => Bound::from(eval_value(grid, ctx)?),
    };
    let EvalValue::Collection(items) = &*coll_val else {
        return Err(EvalError::TypeMismatch("In expects a collection".into()));
    };
    match elem {
        Term::Wildcard => Err(EvalError::TypeMismatch("wildcard not valid in In".into())),
        Term::Literal(_) | Term::Actor | Term::DecidedAt => {
            let e = resolve_term(elem, base, transition)?;
            Ok(verdict(base, items.contains(&e)))
        }
        Term::Var(name) => {
            if let Some(existing) = base.get(name) {
                Ok(verdict(base, items.contains(existing)))
            } else {
                Ok(items
                    .iter()
                    .map(|v| {
                        let mut b = copy_bindings(base);
                        b.insert(name.clone(), Bound::from(v.clone()));
                        b
                    })
                    .collect())
            }
        }
    }
}

pub(crate) fn eval_value(e: &ValueExpr, ctx: &EvalContext<'_>) -> Result<EvalValue, EvalError> {
    match (e, ctx.memo) {
        (ValueExpr::Sum { .. } | ValueExpr::Extremum { .. }, Some(memo))
            if ctx
                .sums
                .is_none_or(|sums| !sums.contains_key(&std::ptr::from_ref(e))) =>
        {
            memo.get_or_compute(e, ctx, || eval_value_computed(e, ctx))
        }
        _ => eval_value_computed(e, ctx),
    }
}

fn eval_value_computed(e: &ValueExpr, ctx: &EvalContext<'_>) -> Result<EvalValue, EvalError> {
    match e {
        ValueExpr::Term(t) => resolve_term(t, ctx.bindings, ctx.transition),
        // Every builtin is strict: arguments evaluate left to right,
        // once each, and the first failure is the error reported.
        // `eval_builtin` sees finished values only, never state,
        // bindings, or the actor.
        ValueExpr::Call { builtin, args } => {
            // Arity before any argument, so a misshapen call reports
            // "abs takes 1 argument", not "y is unbound". Only hand-built
            // IR gets here; validation refuses it earlier.
            check_builtin_arity(*builtin, args.len())?;
            let mut values = Vec::with_capacity(args.len());
            for a in args {
                values.push(eval_value(a, ctx)?);
            }
            eval_builtin(*builtin, &values)
        }
        // The arguments evaluate where the call stands, left to right;
        // the body evaluates under them alone, with no pre-state and no
        // actor, so the call means one thing wherever it is evaluated.
        ValueExpr::Defined { name, args } => {
            let def = ctx
                .definitions
                .get(name)
                .ok_or_else(|| EvalError::UnknownDefinition(name.to_string()))?;
            let Some(body) = def.body.as_value() else {
                return Err(EvalError::TypeMismatch(format!(
                    "definition {name} names a condition, not a figure; call it as one"
                )));
            };
            if args.len() != def.parameters.len() {
                return Err(EvalError::TypeMismatch(format!(
                    "definition {name} takes {} argument(s) but the call passes {}",
                    def.parameters.len(),
                    args.len()
                )));
            }
            let mut frame = Bindings::new();
            for (param, arg) in def.parameters.iter().zip(args) {
                frame.insert(param.clone(), Bound::from(eval_value(arg, ctx)?));
            }
            eval_value(body, &ctx.enter_definition(&frame))
        }
        ValueExpr::Cond {
            when,
            then,
            otherwise,
        } => {
            // An exists-style test: any witness selects `then`, none
            // selects `otherwise`, and the witnesses' bindings are
            // discarded, as with `require`. Only the selected branch
            // evaluates. An error in the condition propagates rather
            // than silently picking a branch.
            let matches = find_matches(when, ctx)?;
            if matches.is_empty() {
                eval_value(otherwise, ctx)
            } else {
                eval_value(then, ctx)
            }
        }
        ValueExpr::Arith { op, left, right } => {
            let l = eval_value(left, ctx)?;
            let r = eval_value(right, ctx)?;
            if is_number(&l) && is_number(&r) {
                return numeric_arith(*op, &l, &r);
            }
            match (l, r) {
                // Time arithmetic: an instant plus or minus a span is an
                // instant; two instants subtract to a span; spans add,
                // subtract, and divide. Everything else is a type error.
                (EvalValue::Timestamp(t), EvalValue::Duration(d)) => {
                    let shifted = match op {
                        ArithOp::Add => t.checked_add(d),
                        ArithOp::Sub => t.checked_sub(d),
                        ArithOp::Mul | ArithOp::Div | ArithOp::Mod => {
                            return Err(EvalError::TypeMismatch(format!(
                                "{op} is not defined for timestamp and duration"
                            )));
                        }
                    };
                    shifted.map(EvalValue::Timestamp).map_err(|e| {
                        EvalError::ArithOutOfRange(format!("timestamp {op} duration: {e}"))
                    })
                }
                (EvalValue::Timestamp(a), EvalValue::Timestamp(b)) => match op {
                    ArithOp::Sub => Ok(EvalValue::Duration(a.duration_since(b))),
                    ArithOp::Add | ArithOp::Mul | ArithOp::Div | ArithOp::Mod => {
                        Err(EvalError::TypeMismatch(format!(
                            "{op} is not defined for two timestamps (only `-`: the gap between them)"
                        )))
                    }
                },
                // A calendar span shifts a date: months first, clamping
                // the day (Jan 31 + P1M is Feb 28 or 29), then days.
                // Subtraction negates both parts. Clamping makes the
                // shift neither reversible nor associative at month ends;
                // that is how the calendar behaves.
                (EvalValue::Date(d), EvalValue::CalendarSpan(s)) => {
                    let (months, days) = (i64::from(s.months), i64::from(s.days));
                    let shifted = match op {
                        ArithOp::Add => shift_date(d, months, days),
                        ArithOp::Sub => shift_date(d, -months, -days),
                        ArithOp::Mul | ArithOp::Div | ArithOp::Mod => {
                            return Err(EvalError::TypeMismatch(format!(
                                "{op} is not defined for date and calendar span"
                            )));
                        }
                    };
                    shifted.map(EvalValue::Date).ok_or_else(|| {
                        EvalError::ArithOutOfRange(format!("date {op} {s} leaves the calendar"))
                    })
                }
                // Two dates subtract to the signed count of actual days,
                // as a decimal.
                (EvalValue::Date(a), EvalValue::Date(b)) => match op {
                    ArithOp::Sub => Ok(EvalValue::Decimal(Decimal::from(days_between(b, a)))),
                    ArithOp::Add | ArithOp::Mul | ArithOp::Div | ArithOp::Mod => {
                        Err(EvalError::TypeMismatch(format!(
                            "{op} is not defined for two dates (only `-`: the days between them)"
                        )))
                    }
                },
                (EvalValue::Duration(a), EvalValue::Duration(b)) => match op {
                    ArithOp::Add | ArithOp::Sub => {
                        let result = match op {
                            ArithOp::Add => a.checked_add(b),
                            ArithOp::Sub => a.checked_sub(b),
                            ArithOp::Mul | ArithOp::Div | ArithOp::Mod => {
                                unreachable!("outer match restricts the op")
                            }
                        };
                        result.map(EvalValue::Duration).ok_or_else(|| {
                            EvalError::ArithOutOfRange(format!("duration {op} duration"))
                        })
                    }
                    // The ratio of two spans is a plain number (132h/24h
                    // = 5.5), exact: a repeating one must be rounded to
                    // be kept.
                    ArithOp::Div => {
                        let divisor = duration_nanos_decimal(b);
                        if divisor == Decimal::ZERO {
                            return Err(EvalError::DivisionByZero);
                        }
                        numeric_arith(
                            ArithOp::Div,
                            &EvalValue::Decimal(duration_nanos_decimal(a)),
                            &EvalValue::Decimal(divisor),
                        )
                    }
                    ArithOp::Mul | ArithOp::Mod => Err(EvalError::TypeMismatch(format!(
                        "{op} is not defined for durations"
                    ))),
                },
                (l, r) => Err(EvalError::TypeMismatch(format!(
                    "no arithmetic rule for {} {op} {}",
                    runtime_kind_label(&l),
                    runtime_kind_label(&r),
                ))),
            }
        }
        ValueExpr::Extremum { op, value, body } => {
            // Every candidate is compared against the running best, and
            // mixing kinds is an error, so match order cannot pick the
            // value. Between equal figures of different scales it picks
            // the spelling: the first one matched is kept.
            let matches = find_matches(body, ctx)?;
            let mut best: Option<EvalValue> = None;
            for m in matches {
                let next = eval_value(value, &ctx.with_bindings(&m))?;
                best = Some(match best {
                    None => {
                        // Check the first one too, or a single unordered
                        // match would succeed where two would fail.
                        ensure_ordered(&next, *op)?;
                        next
                    }
                    Some(current) => {
                        let ordering = compare_ordered(&current, &next, *op)?;
                        if ordering { next } else { current }
                    }
                });
            }
            // Unlike a sum, an empty extremum has no value to return.
            best.ok_or_else(|| EvalError::EmptyExtremum {
                op: op.as_str(),
                body: crate::format::format_prop_inline(body),
            })
        }
        ValueExpr::Sum { value, body, seed } => {
            if let Some(result) = ctx.sums.and_then(|sums| sums.get(&std::ptr::from_ref(e))) {
                return (*result).clone();
            }
            // A sum keeps the kind of what it sums: decimals, durations,
            // or quantities of one unit. Mixing kinds or units is an
            // error. An empty sum is `seed`, the typed zero of the
            // declared kind (`0 t`, `PT0S`).
            //
            // Numbers add exactly, over the common denominator of their
            // terms (`ExactSum`), so the total and whether it is past the
            // budget depend on the set of matches, not their order.
            enum SumTotal {
                Empty,
                Duration(i128),
                Number(crate::numeric::ExactSum, Option<crate::ir::Unit>),
            }
            let matches = find_matches(body, ctx)?;
            let mut total = SumTotal::Empty;
            for m in matches {
                let next = eval_value(value, &ctx.with_bindings(&m))?;
                match (&mut total, &next) {
                    (SumTotal::Empty, EvalValue::Duration(d)) => {
                        total = SumTotal::Duration(d.as_nanos());
                    }
                    (SumTotal::Duration(t), EvalValue::Duration(d)) => {
                        // Cannot overflow: each value is within
                        // +-9.3e27ns, so passing i128 needs more claims
                        // than memory can hold.
                        *t += d.as_nanos();
                    }
                    (SumTotal::Empty, _) => {
                        let mut acc = crate::numeric::ExactSum::default();
                        let unit = match &next {
                            EvalValue::Decimal(d) => {
                                acc.add_decimal(*d);
                                None
                            }
                            EvalValue::Quantity { amount, unit } => {
                                acc.add_decimal(*amount);
                                Some(unit.clone())
                            }
                            EvalValue::Fraction(n) => {
                                acc.add(n.value());
                                n.unit().cloned()
                            }
                            other @ (EvalValue::Subject(_)
                            | EvalValue::Bool(_)
                            | EvalValue::Collection(_)
                            | EvalValue::Date(_)
                            | EvalValue::Timestamp(_)
                            | EvalValue::Duration(_)
                            | EvalValue::CalendarSpan(_)) => {
                                return Err(EvalError::sum_cannot_take(true, other));
                            }
                        };
                        total = SumTotal::Number(acc, unit);
                    }
                    (SumTotal::Number(acc, None), EvalValue::Decimal(d)) => acc.add_decimal(*d),
                    (SumTotal::Number(acc, Some(u)), EvalValue::Quantity { amount, unit }) => {
                        if u != unit {
                            return Err(EvalError::TypeMismatch(format!(
                                "Sum cannot mix Decimal[{u}] and Decimal[{unit}] values"
                            )));
                        }
                        acc.add_decimal(*amount);
                    }
                    (SumTotal::Number(acc, u), EvalValue::Fraction(n)) => {
                        if u.as_ref() != n.unit() {
                            return Err(EvalError::TypeMismatch(
                                "Sum cannot mix values of different units".to_string(),
                            ));
                        }
                        acc.add(n.value());
                    }
                    (_, other) => return Err(EvalError::sum_cannot_take(false, other)),
                }
            }
            Ok(match total {
                SumTotal::Empty => match seed {
                    crate::ir::SumSeed::Decimal => EvalValue::Decimal(Decimal::ZERO),
                    crate::ir::SumSeed::Duration => EvalValue::Duration(jiff::SignedDuration::ZERO),
                    crate::ir::SumSeed::Quantity(unit) => EvalValue::Quantity {
                        amount: Decimal::ZERO,
                        unit: unit.clone(),
                    },
                },
                SumTotal::Number(acc, unit) => match (acc.into_decimal(), unit) {
                    (Ok(d), None) => EvalValue::Decimal(d),
                    (Ok(amount), Some(unit)) => EvalValue::Quantity { amount, unit },
                    (Err(acc), unit) => EvalValue::exact(acc.finish().map_err(exact_error)?, unit),
                },
                SumTotal::Duration(t) => {
                    EvalValue::Duration(nanos_to_duration(t).ok_or_else(|| {
                        EvalError::ArithOutOfRange("sum of durations out of range".to_string())
                    })?)
                }
            })
        }
        ValueExpr::ValueOf {
            predicate,
            args,
            extract,
            default,
        } => {
            // `extract` must index a wildcard. Validation ensures it;
            // unvalidated IR is refused here rather than misread. One
            // pass over the narrowed candidates finds the claim and
            // reads that position.
            let pos = *extract;
            if !matches!(args.get(pos), Some(Term::Wildcard)) {
                return Err(EvalError::TypeMismatch(
                    "ValueOf extraction position must be a wildcard arg".into(),
                ));
            }

            let mut matched: Option<&EvalValue> = None;
            let mut multiple = false;
            match select_candidates(predicate, args, ctx)? {
                Candidates::None => {}
                Candidates::Indexed(bucket) => {
                    for claim in bucket.iter() {
                        if claim.args.len() == args.len()
                            && claim_matches(args, &claim.args, ctx.bindings, ctx.transition)
                        {
                            multiple |= matched.is_some();
                            matched = Some(&claim.args[pos]);
                        }
                    }
                }
                Candidates::All => {
                    for claim in ctx.state.claims_for_name(predicate) {
                        if claim.args.len() == args.len()
                            && claim_matches(args, &claim.args, ctx.bindings, ctx.transition)
                        {
                            multiple |= matched.is_some();
                            matched = Some(&claim.args[pos]);
                        }
                    }
                }
            }

            if multiple {
                return Err(EvalError::ValueOfMultipleMatches(predicate.to_string()));
            }
            match matched {
                Some(value) => Ok(value.clone()),
                None => match default {
                    Some(d) => eval_value(d, ctx),
                    None => Err(EvalError::ValueOfZeroMatches(predicate.to_string())),
                },
            }
        }
    }
}

/// Refuse a builtin call with the wrong number of arguments. Checked
/// before the arguments are evaluated, and again in [`eval_builtin`].
fn check_builtin_arity(builtin: Builtin, found: usize) -> Result<(), EvalError> {
    if builtin.arity().accepts(found) {
        return Ok(());
    }
    Err(EvalError::TypeMismatch(format!(
        "{} takes {} argument(s), got {}",
        builtin.name(),
        builtin.arity(),
        found
    )))
}

/// Apply a builtin to its evaluated arguments.
///
/// No wildcard arm, so a new builtin must decide what it computes. The
/// arity check guards hand-built IR that skipped validation.
pub(crate) fn eval_builtin(builtin: Builtin, args: &[EvalValue]) -> Result<EvalValue, EvalError> {
    check_builtin_arity(builtin, args.len())?;
    match builtin {
        Builtin::Abs => match &args[0] {
            EvalValue::Decimal(d) => Ok(EvalValue::Decimal(d.abs())),
            EvalValue::Quantity { amount, unit } => Ok(EvalValue::Quantity {
                amount: amount.abs(),
                unit: unit.clone(),
            }),
            EvalValue::Duration(d) => Ok(EvalValue::Duration(d.abs())),
            EvalValue::Fraction(n) => {
                let (value, unit) = (n.value(), n.unit());
                let zero = crate::numeric::Fraction::from_decimal(Decimal::ZERO);
                let magnitude = if value.cmp_exact(&zero).is_lt() {
                    zero.sub(value).map_err(exact_error)?
                } else {
                    value.clone()
                };
                Ok(EvalValue::exact(magnitude, unit.cloned()))
            }
            other @ (EvalValue::Subject(_)
            | EvalValue::Bool(_)
            | EvalValue::Collection(_)
            | EvalValue::Date(_)
            | EvalValue::Timestamp(_)
            | EvalValue::CalendarSpan(_)) => Err(EvalError::TypeMismatch(format!(
                "abs is defined on decimals, quantities, and durations, not {}",
                runtime_kind_label(other)
            ))),
        },
        Builtin::Round => match (&args[0], &args[1]) {
            (EvalValue::Decimal(v), EvalValue::Decimal(q))
                if *q > Decimal::ZERO
                    && let Some(fast) = round_fast(*v, *q, v.scale().max(q.scale())) =>
            {
                Ok(EvalValue::Decimal(fast))
            }
            (EvalValue::Decimal(_), EvalValue::Decimal(q)) if *q <= Decimal::ZERO => {
                Err(EvalError::RoundQuantumNotPositive(q.to_string()))
            }
            // The nearest multiple of the quantum, exactly: a decimal or
            // not, as any other result. A quantity rounds by a quantum of
            // its own unit.
            (v, q) => match (v.as_exact(), q.as_exact()) {
                (Some((value, unit)), Some((quantum, quantum_unit))) if unit == quantum_unit => {
                    let zero = crate::numeric::Fraction::from_decimal(Decimal::ZERO);
                    if quantum.cmp_exact(&zero).is_le() {
                        return Err(EvalError::RoundQuantumNotPositive(render_eval_value(q)));
                    }
                    let rounded = value.round_to(&quantum).map_err(exact_error)?;
                    Ok(EvalValue::exact(rounded, unit.cloned()))
                }
                _ => Err(EvalError::TypeMismatch(format!(
                    "round is defined on a decimal or a quantity, with a quantum of the \
                     same kind and unit, not {} and {}",
                    runtime_kind_label(v),
                    runtime_kind_label(q)
                ))),
            },
        },
        Builtin::PeriodIndex => {
            let EvalValue::Date(anchor) = &args[0] else {
                return Err(EvalError::TypeMismatch(format!(
                    "period_index anchor must be a date, got {}",
                    runtime_kind_label(&args[0])
                )));
            };
            let EvalValue::CalendarSpan(span) = &args[1] else {
                return Err(EvalError::TypeMismatch(format!(
                    "period_index span must be a calendar span, got {}",
                    runtime_kind_label(&args[1])
                )));
            };
            let EvalValue::Date(at) = &args[2] else {
                return Err(EvalError::TypeMismatch(format!(
                    "period_index position must be a date, got {}",
                    runtime_kind_label(&args[2])
                )));
            };
            Ok(EvalValue::Decimal(Decimal::from(period_index_of(
                *anchor, *span, *at,
            )?)))
        }
        Builtin::PeriodStartOf => {
            let EvalValue::Date(anchor) = &args[0] else {
                return Err(EvalError::TypeMismatch(format!(
                    "period_start_of anchor must be a date, got {}",
                    runtime_kind_label(&args[0])
                )));
            };
            let EvalValue::CalendarSpan(span) = &args[1] else {
                return Err(EvalError::TypeMismatch(format!(
                    "period_start_of span must be a calendar span, got {}",
                    runtime_kind_label(&args[1])
                )));
            };
            let EvalValue::Decimal(index) = &args[2] else {
                return Err(EvalError::TypeMismatch(format!(
                    "period_start_of index must be a decimal, got {}",
                    runtime_kind_label(&args[2])
                )));
            };
            period_start_of_date(*anchor, *span, *index).map(EvalValue::Date)
        }
        Builtin::Periods => {
            let (
                EvalValue::Timestamp(from),
                EvalValue::Timestamp(until),
                EvalValue::Duration(step),
            ) = (&args[0], &args[1], &args[2])
            else {
                return Err(EvalError::TypeMismatch(format!(
                    "periods takes two timestamps and a duration, got {}, {} and {}",
                    runtime_kind_label(&args[0]),
                    runtime_kind_label(&args[1]),
                    runtime_kind_label(&args[2])
                )));
            };
            period_starts(*from, *until, *step).map(EvalValue::Collection)
        }
        Builtin::Min | Builtin::Max => extremum_of(builtin, &args[0], &args[1]),
        Builtin::Digest => {
            no_calendar_span("digest", args)?;
            let digest = crate::digest::digest(args).map_err(EvalError::TypeMismatch)?;
            Ok(EvalValue::Subject(Subject::from(digest.as_str())))
        }
        Builtin::DigestSet => {
            let EvalValue::Collection(members) = &args[0] else {
                return Err(EvalError::TypeMismatch(format!(
                    "digest_set takes a list, got {}",
                    runtime_kind_label(&args[0])
                )));
            };
            no_calendar_span("digest_set", members)?;
            let digest = crate::digest::digest_set(members).map_err(EvalError::TypeMismatch)?;
            Ok(EvalValue::Subject(Subject::from(digest.as_str())))
        }
    }
}

/// A calendar span has no stored form a commitment could be held to,
/// at any depth of a list.
fn no_calendar_span(builtin: &str, values: &[EvalValue]) -> Result<(), EvalError> {
    if values.iter().any(crate::digest::has_calendar_span) {
        return Err(EvalError::TypeMismatch(format!(
            "{builtin} takes no calendar span, which has no stored form"
        )));
    }
    Ok(())
}

/// An exact i128 nanosecond total back to a span; `None` when it does
/// not fit a signed duration. Floor division can put a total at the
/// negative extreme one second below `i64::MIN`; carrying the remainder
/// back keeps that boundary representable.
fn nanos_to_duration(total: i128) -> Option<jiff::SignedDuration> {
    const NANOS: i128 = 1_000_000_000;
    let secs = total.div_euclid(NANOS);
    let nanos = total.rem_euclid(NANOS);
    if let Ok(s) = i64::try_from(secs) {
        return Some(jiff::SignedDuration::new(s, nanos as i32));
    }
    let s = i64::try_from(secs + 1).ok()?;
    Some(jiff::SignedDuration::new(s, (nanos - NANOS) as i32))
}

/// `min(a, b)` / `max(a, b)` over two finished values.
///
/// Defined on ordered kinds, same kind only, and quantities only under
/// the same unit. The aggregate forms over a proposition are
/// [`ValueExpr::Extremum`].
fn extremum_of(builtin: Builtin, a: &EvalValue, b: &EvalValue) -> Result<EvalValue, EvalError> {
    let take_min = builtin == Builtin::Min;
    // A fraction against a number of the same unit: the exact order picks.
    if let Some(ordering) = exact_ordering(a, b) {
        let a_first = match ordering? {
            std::cmp::Ordering::Greater => !take_min,
            std::cmp::Ordering::Less | std::cmp::Ordering::Equal => take_min,
        };
        return Ok(if a_first { a.clone() } else { b.clone() });
    }
    match (a, b) {
        (EvalValue::Decimal(x), EvalValue::Decimal(y)) => Ok(EvalValue::Decimal(if take_min {
            *x.min(y)
        } else {
            *x.max(y)
        })),
        (EvalValue::Duration(x), EvalValue::Duration(y)) => Ok(EvalValue::Duration(if take_min {
            *x.min(y)
        } else {
            *x.max(y)
        })),
        (EvalValue::Date(x), EvalValue::Date(y)) => Ok(EvalValue::Date(if take_min {
            *x.min(y)
        } else {
            *x.max(y)
        })),
        (EvalValue::Timestamp(x), EvalValue::Timestamp(y)) => {
            Ok(EvalValue::Timestamp(if take_min {
                *x.min(y)
            } else {
                *x.max(y)
            }))
        }
        (
            EvalValue::Quantity {
                amount: x,
                unit: ux,
            },
            EvalValue::Quantity {
                amount: y,
                unit: uy,
            },
        ) if ux == uy => Ok(EvalValue::Quantity {
            amount: if take_min { *x.min(y) } else { *x.max(y) },
            unit: ux.clone(),
        }),
        (x, y) => Err(EvalError::TypeMismatch(format!(
            "{} is defined on two ordered values of the same kind, not {} and {}",
            builtin.name(),
            runtime_kind_label(x),
            runtime_kind_label(y)
        ))),
    }
}

/// An exact path's refusal, as the kernel reports it.
fn exact_error(e: crate::numeric::ExactError) -> EvalError {
    match e {
        crate::numeric::ExactError::DivisionByZero => EvalError::DivisionByZero,
        crate::numeric::ExactError::OverBudget => EvalError::ArithOutOfRange(format!(
            "an exact value past {} bits",
            crate::numeric::BUDGET_BITS
        )),
        crate::numeric::ExactError::SumOverBudget => EvalError::ArithOutOfRange(format!(
            "a sum whose terms' common denominator passes {} bits",
            crate::numeric::BUDGET_BITS
        )),
    }
}

fn is_number(v: &EvalValue) -> bool {
    matches!(
        v,
        EvalValue::Decimal(_) | EvalValue::Quantity { .. } | EvalValue::Fraction(_)
    )
}

/// The order of two numbers where either is a fraction, under one unit.
/// `None` where neither is: the decimal comparisons decide those.
fn exact_ordering(a: &EvalValue, b: &EvalValue) -> Option<Result<std::cmp::Ordering, EvalError>> {
    if !matches!(a, EvalValue::Fraction(_)) && !matches!(b, EvalValue::Fraction(_)) {
        return None;
    }
    let ((x, u), (y, v)) = (a.as_exact()?, b.as_exact()?);
    Some(if u == v {
        Ok(x.cmp_exact(&y))
    } else {
        Err(EvalError::TypeMismatch(format!(
            "cannot compare {} with {}: comparison requires the same unit",
            runtime_kind_label(a),
            runtime_kind_label(b)
        )))
    })
}

/// Arithmetic on numbers: decimals, quantities and fractions, by one rule.
/// Units combine as before; the value is exact, a decimal wherever one
/// holds it, and refused only past the exact budget.
fn numeric_arith(op: ArithOp, l: &EvalValue, r: &EvalValue) -> Result<EvalValue, EvalError> {
    let unit_of = |v: &EvalValue| match v {
        EvalValue::Quantity { unit, .. } => Some(unit.clone()),
        EvalValue::Fraction(n) => n.unit().cloned(),
        EvalValue::Decimal(_)
        | EvalValue::Subject(_)
        | EvalValue::Bool(_)
        | EvalValue::Collection(_)
        | EvalValue::Date(_)
        | EvalValue::Timestamp(_)
        | EvalValue::Duration(_)
        | EvalValue::CalendarSpan(_) => None,
    };
    let (ul, ur) = (unit_of(l), unit_of(r));
    let unit = match (&ul, &ur, op) {
        (None, None, _) => None,
        (Some(u), Some(v), _) if u != v => {
            return Err(EvalError::TypeMismatch(format!(
                "no arithmetic rule for Decimal[{u}] {op} Decimal[{v}]: \
                 quantity arithmetic requires the same unit"
            )));
        }
        (Some(u), Some(_), ArithOp::Add | ArithOp::Sub) => Some(u.clone()),
        (Some(_), Some(_), ArithOp::Div) => None,
        (Some(u), None, ArithOp::Mul | ArithOp::Div) | (None, Some(u), ArithOp::Mul) => {
            Some(u.clone())
        }
        _ => {
            return Err(EvalError::TypeMismatch(format!(
                "no arithmetic rule for {} {op} {}",
                runtime_kind_label(l),
                runtime_kind_label(r)
            )));
        }
    };
    // The decimal fast path: today's digits wherever the exact result is
    // a decimal as it stands.
    let amount = |v: &EvalValue| match v {
        EvalValue::Decimal(d) | EvalValue::Quantity { amount: d, .. } => Some(*d),
        EvalValue::Subject(_)
        | EvalValue::Bool(_)
        | EvalValue::Collection(_)
        | EvalValue::Date(_)
        | EvalValue::Timestamp(_)
        | EvalValue::Duration(_)
        | EvalValue::CalendarSpan(_)
        | EvalValue::Fraction(_) => None,
    };
    if let (Some(a), Some(b)) = (amount(l), amount(r)) {
        let fast = match op {
            ArithOp::Div => {
                if b == Decimal::ZERO {
                    return Err(EvalError::DivisionByZero);
                }
                a.checked_div(b).filter(|q| {
                    crate::numeric::Fraction::from_decimal(*q)
                        .mul(&crate::numeric::Fraction::from_decimal(b))
                        .is_ok_and(|p| p == crate::numeric::Fraction::from_decimal(a))
                })
            }
            ArithOp::Add | ArithOp::Sub | ArithOp::Mul | ArithOp::Mod => decimal_fast(op, a, b),
        };
        if let Some(d) = fast {
            return Ok(match unit {
                Some(unit) => EvalValue::Quantity { amount: d, unit },
                None => EvalValue::Decimal(d),
            });
        }
    }
    let (Some((x, _)), Some((y, _))) = (l.as_exact(), r.as_exact()) else {
        return Err(EvalError::TypeMismatch(format!(
            "no arithmetic rule for {} {op} {}",
            runtime_kind_label(l),
            runtime_kind_label(r)
        )));
    };
    let exact = match op {
        ArithOp::Add => x.add(&y),
        ArithOp::Sub => x.sub(&y),
        ArithOp::Mul => x.mul(&y),
        ArithOp::Div => x.div(&y),
        ArithOp::Mod => x.rem(&y),
    }
    .map_err(exact_error)?;
    Ok(EvalValue::exact(exact, unit))
}

const MANTISSA_LIMIT: i128 = 1 << 96;

/// Whether a decimal mantissa holds `m`. The most negative i128 has no
/// magnitude of its own and never fits.
fn fits_mantissa(m: i128) -> bool {
    m.checked_abs().is_some_and(|m| m < MANTISSA_LIMIT)
}

/// `d`'s count of units at `scale`, where an i128 holds it.
fn units_at(d: Decimal, scale: u32) -> Option<i128> {
    d.mantissa()
        .checked_mul(10i128.checked_pow(scale - d.scale())?)
}

/// `a op b` for `+`, `-`, `*` and `%` where a decimal holds the exact
/// result as it stands, with the digits ordinary decimal arithmetic gives:
/// rust_decimal's own result wherever it is the exact value (its
/// remainders are sometimes wrong, and past 28 places it rounds, so it is
/// checked). `None` leaves it to the exact path, which also names a zero
/// divisor.
fn decimal_fast(op: ArithOp, a: Decimal, b: Decimal) -> Option<Decimal> {
    let ordinary = match op {
        ArithOp::Add => a.checked_add(b),
        ArithOp::Sub => a.checked_sub(b),
        ArithOp::Mul => a.checked_mul(b),
        ArithOp::Mod => a.checked_rem(b),
        ArithOp::Div => return None,
    };
    if let Some(exact) = exact_in_i128(op, a, b) {
        return Some(ordinary.filter(|r| *r == exact).unwrap_or(exact));
    }
    // Past an i128 at the operands' scale, rust_decimal may still hold
    // the exact value at a smaller one.
    let r = ordinary?;
    let (x, y) = (
        crate::numeric::Fraction::from_decimal(a),
        crate::numeric::Fraction::from_decimal(b),
    );
    let want = match op {
        ArithOp::Add => x.add(&y),
        ArithOp::Sub => x.sub(&y),
        ArithOp::Mul => x.mul(&y),
        ArithOp::Mod | ArithOp::Div => x.rem(&y),
    }
    .ok()?;
    (crate::numeric::Fraction::from_decimal(r) == want).then_some(r)
}

/// The exact result at the operands' scale, where an i128 holds every
/// step and a decimal holds the result.
fn exact_in_i128(op: ArithOp, a: Decimal, b: Decimal) -> Option<Decimal> {
    let (m, scale) = match op {
        ArithOp::Add | ArithOp::Sub | ArithOp::Mod => {
            let scale = a.scale().max(b.scale());
            let (x, y) = (units_at(a, scale)?, units_at(b, scale)?);
            let m = match op {
                ArithOp::Add => x.checked_add(y)?,
                ArithOp::Sub => x.checked_sub(y)?,
                ArithOp::Mod | ArithOp::Mul | ArithOp::Div => x.checked_rem(y)?,
            };
            (m, scale)
        }
        ArithOp::Mul => (
            a.mantissa().checked_mul(b.mantissa())?,
            a.scale() + b.scale(),
        ),
        ArithOp::Div => return None,
    };
    if scale > 28 || !fits_mantissa(m) {
        return None;
    }
    Decimal::try_from_i128_with_scale(m, scale).ok()
}

/// `round` in an i128, for the common case: `Some` only where every step
/// fits and the selected multiple is a decimal as it stands. Anything
/// else is left to the exact path.
fn round_fast(v: Decimal, q: Decimal, scale: u32) -> Option<Decimal> {
    let (units_v, units_q) = (units_at(v, scale)?, units_at(q, scale)?);
    let rem = units_v % units_q;
    if rem == 0 {
        return Some(v.normalize());
    }
    let toward_zero = units_v - rem;
    let away = if v.is_sign_negative() {
        toward_zero.checked_sub(units_q)?
    } else {
        toward_zero.checked_add(units_q)?
    };
    let doubled = rem.abs().checked_mul(2)?;
    let chosen = if doubled >= units_q {
        away
    } else {
        toward_zero
    };
    if scale <= 28 && fits_mantissa(chosen) {
        Decimal::try_from_i128_with_scale(chosen, scale)
            .ok()
            .map(|d| d.normalize())
    } else {
        None
    }
}

pub(crate) fn resolve_term(
    t: &Term,
    bindings: &Bindings,
    transition: Option<&Transition>,
) -> Result<EvalValue, EvalError> {
    match t {
        Term::Var(name) => bindings
            .get(name)
            .map(|v| EvalValue::clone(v))
            .ok_or_else(|| EvalError::UnboundVariable(name.to_string())),
        Term::Wildcard => Err(EvalError::TypeMismatch(
            "wildcard cannot be resolved as a value".into(),
        )),
        Term::Literal(lit) => Ok(EvalValue::from(lit)),
        Term::Actor | Term::DecidedAt => given(t, transition)
            .unwrap_or_else(|| unreachable!("given resolves every term the transition gives")),
    }
}

/// The value the proposing transition gives `t`: its actor for `actor`,
/// its decision time for `decided_at`, or the error for a context with
/// neither. `None` for any other term.
pub(crate) fn given(
    t: &Term,
    transition: Option<&Transition>,
) -> Option<Result<EvalValue, EvalError>> {
    Some(match t {
        Term::Actor => transition
            .map(|t| EvalValue::Subject(t.actor.clone()))
            .ok_or(EvalError::UnboundActor),
        Term::DecidedAt => transition
            .and_then(|t| t.decided_at)
            .map(EvalValue::Timestamp)
            .ok_or(EvalError::UnboundDecisionTime),
        Term::Var(_) | Term::Wildcard | Term::Literal(_) => return None,
    })
}

/// [`resolve_term`] without copying a bound value, for a reader that
/// only looks into it, as a membership test does into its collection.
pub(crate) fn resolve_term_shared(
    t: &Term,
    bindings: &Bindings,
    transition: Option<&Transition>,
) -> Result<Bound, EvalError> {
    match t {
        Term::Var(name) => bindings
            .get(name)
            .cloned()
            .ok_or_else(|| EvalError::UnboundVariable(name.to_string())),
        other @ (Term::Wildcard | Term::Literal(_) | Term::Actor | Term::DecidedAt) => {
            resolve_term(other, bindings, transition).map(Bound::from)
        }
    }
}

/// The failing sub-expression with the bindings live where it failed.
/// Found in one descent, so the rendering and the values always blame
/// the same iteration.
pub(crate) struct Failure {
    pub(crate) rendered: Option<String>,
    /// Bindings in scope at the failure. Inside a definition body these
    /// are its parameters, matching the names in the rendering.
    pub(crate) bindings: Bindings,
    /// The comparison blamed, with its operands under those bindings.
    pub(crate) compared: Option<Compared>,
    /// For a failed `or` whose branches are each a comparison: every
    /// branch's figures, in branch order. No single branch is to blame,
    /// so `compared` is then absent.
    pub(crate) compared_branches: Vec<Compared>,
    /// The claim whose absence is the whole reason: the failing part is a
    /// claim, reached through `and` and named conditions only.
    pub(crate) missing: Option<RenderedClaim>,
}

/// Only a traced gate needs text. Under an implication or a quantifier
/// it still names the failing part, but no one claim is directly missing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Detail {
    Witness,
    Part,
    Direct,
}

impl Detail {
    fn indirect(self) -> Self {
        match self {
            Self::Witness => Self::Witness,
            Self::Part | Self::Direct => Self::Part,
        }
    }
}

impl Failure {
    fn here(prop: &Prop, ctx: &EvalContext<'_>, detail: Detail) -> Self {
        Self {
            rendered: None,
            bindings: ctx.bindings.clone(),
            compared: compared_at(prop, ctx),
            compared_branches: compared_branches_at(prop, ctx),
            missing: if detail == Detail::Direct {
                render_claim(prop, ctx)
            } else {
                None
            },
        }
    }
}

/// The figures of each branch of a failed `or`, when every branch is a
/// comparison that failed under `ctx`; empty otherwise. A branch that is
/// no comparison, or whose operands cannot be evaluated, leaves the
/// whole list empty: a partial list would blame some branches and not
/// others.
pub(crate) fn compared_branches_at(prop: &Prop, ctx: &EvalContext<'_>) -> Vec<Compared> {
    let Prop::Or(branches) = prop else {
        return Vec::new();
    };
    branches
        .iter()
        .map(|branch| compared_at(branch, ctx))
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// The two values `prop` compares under `ctx`, when it is a comparison
/// or an equality and the comparison is false there. The operands are
/// evaluated again, under the bindings the decision used; an operand
/// that errors, or a comparison that holds, yields nothing, so a refusal
/// never carries a comparison that did not fail. Any other proposition
/// yields nothing.
pub(crate) fn compared_at(prop: &Prop, ctx: &EvalContext<'_>) -> Option<Compared> {
    let (op, left, right) = match prop {
        Prop::Compare {
            op,
            domain,
            left,
            right,
        } => (crate::format::compare_token(*op, *domain), left, right),
        Prop::Eq(left, right) => ("=", left, right),
        Prop::Neq(left, right) => ("!=", left, right),
        Prop::Claim { .. }
        | Prop::Defined { .. }
        | Prop::Implies { .. }
        | Prop::Exists { .. }
        | Prop::And(_)
        | Prop::Or(_)
        | Prop::Pre(_)
        | Prop::Not(_)
        | Prop::Xor(..)
        | Prop::Forall { .. }
        | Prop::In(..) => return None,
    };
    let left = eval_value(left, ctx).ok()?;
    let right = eval_value(right, ctx).ok()?;
    let holds = !find_matches(prop, ctx).ok()?.is_empty();
    (!holds).then(|| Compared {
        op: op.to_string(),
        left,
        right,
    })
}

/// A refusal always needs the witness and comparisons. Only a trace
/// needs the failing part and any directly missing claim.
pub(crate) fn find_failure(prop: &Prop, ctx: &EvalContext<'_>, trace: bool) -> Failure {
    let detail = if trace {
        Detail::Direct
    } else {
        Detail::Witness
    };
    descend(prop, ctx, detail).unwrap_or_else(|| Failure::here(prop, ctx, detail))
}

/// Blame this part itself when there is no finer diagnosis.
fn blame(prop: &Prop, ctx: &EvalContext<'_>, detail: Detail) -> Failure {
    descend(prop, ctx, detail).unwrap_or_else(|| Failure {
        rendered: (detail != Detail::Witness).then(|| crate::format::format_prop_inline(prop)),
        ..Failure::here(prop, ctx, detail)
    })
}

/// Descend to the most specific failing sub-expression, carrying the
/// binding context; `None` when no drill-down applies.
///
/// Called only on a refusal, a gate's or an invariant's, so the success
/// path pays nothing.
///
/// Drill-down rules:
///
/// - `And(conjuncts)`: recurse into the first conjunct that kills the
///   chain; render it as-is if nothing more specific is found.
/// - `Implies { left, right }`: if `left` held, recurse into `right`;
///   if not, the implication holds - `None`.
/// - `Forall { binding, source, body }`: recurse into `body` under the
///   first source match where it fails. Binding values are not
///   substituted into the rendering.
/// - `Defined`: recurse into the body under the call's frame, rendered
///   as `inside <call>: <body part>`. `None` when the body held and the
///   call's own arguments are what no match fitted.
/// - `Not`, `Exists`, `Or`, `Xor`, `Pre`: `None`. No single part is to
///   blame.
/// - Leaf expressions: `None`; already as specific as possible.
///
/// A failure reached through an implication or a `forall` carries no
/// missing claim: another case, or a false condition, would do as well.
fn descend(prop: &Prop, ctx: &EvalContext<'_>, detail: Detail) -> Option<Failure> {
    match prop {
        Prop::And(conjuncts) => {
            // Thread bindings as `find_conjunction` does. Checking each
            // conjunct against the original bindings would miss
            // `And(A(x), B(x))` failing when `A(a1)` and `B(b2)` each hold
            // but no `x` satisfies both.
            let mut current: Vec<Bindings> = vec![ctx.bindings.clone()];
            for c in conjuncts {
                let mut next: Vec<Bindings> = Vec::new();
                for b in &current {
                    next.extend(find_matches(c, &ctx.with_bindings(b)).ok()?);
                }
                if next.is_empty() {
                    // This conjunct kills the chain. Diagnose under the
                    // first surviving binding context.
                    let failing_bindings = current.first().unwrap_or(ctx.bindings);
                    let failing_ctx = ctx.with_bindings(failing_bindings);
                    return Some(blame(c, &failing_ctx, detail));
                }
                current = next;
            }
            None
        }
        Prop::Implies { left, right } => {
            let left_matches = find_matches(left, ctx).ok()?;
            if left_matches.is_empty() {
                // Vacuously true when left fails.
                return None;
            }
            // Recurse into right under the first left match where it
            // fails.
            for ext in &left_matches {
                let ext_ctx = ctx.with_bindings(ext);
                let right_matches = find_matches(right, &ext_ctx).ok()?;
                if right_matches.is_empty() {
                    return Some(blame(right, &ext_ctx, detail.indirect()));
                }
            }
            None
        }
        Prop::Forall {
            binding: _,
            source,
            body,
        } => {
            // Iterate exactly as `find_matches` does, so the blamed
            // iteration is one the evaluator actually tried.
            let source_matches = find_matches(source, ctx).ok()?;
            for ext in &source_matches {
                let ext_ctx = ctx.with_bindings(ext);
                let body_matches = find_matches(body, &ext_ctx).ok()?;
                if body_matches.is_empty() {
                    return Some(blame(body, &ext_ctx, detail.indirect()));
                }
            }
            None
        }
        // Drill into the body under the call's frame. The rendering
        // keeps both levels: the named condition, then the failing body
        // part, with parameter names rather than values.
        Prop::Defined { name, args } => {
            let def = ctx.definitions.get(name)?;
            // A condition that calls itself is named, not drilled into.
            if crate::recursion::asks_itself(def) {
                return None;
            }
            let body = def.body.as_prop()?;
            let frame = definition_call_frame(def, args, ctx).ok()?;
            let body_ctx = ctx.enter_definition(&frame);
            // Only a repeated unbound variable can discard a body match
            // on projection, as in `linked(x, x)` over `Link(ann, bob)`. In
            // every other case we already know the body failed.
            let repeated = args.iter().enumerate().any(|(i, arg)| {
                let Term::Var(v) = arg else { return false };
                !ctx.bindings.contains_key(v) && args[..i].contains(arg)
            });
            if repeated && !find_matches(body, &body_ctx).ok()?.is_empty() {
                return None;
            }
            let mut inner = blame(body, &body_ctx, detail);
            if let Some(part) = &mut inner.rendered {
                let call = crate::format::format_prop_inline(prop);
                *part = format!("inside {call}: {part}");
            }
            Some(inner)
        }
        // No useful drill-down for these:
        Prop::Not(_)
        | Prop::Or(_)
        | Prop::Xor(..)
        | Prop::Pre(_)
        | Prop::Exists { .. }
        | Prop::Claim { .. }
        | Prop::Compare { .. }
        | Prop::Eq(..)
        | Prop::Neq(..)
        | Prop::In(..) => None,
    }
}

/// A claim-shaped gate conjunct that did not match, rendered with its
/// arguments resolved under the bindings live at the rejection.
///
/// Carried on the rejection trace (see [`crate::RequireOutcome`]) so the
/// explanation engine can find suppliers by `predicate` name, never by
/// parsing `rendered`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedClaim {
    pub predicate: String,
    pub rendered: String,
}

/// Render a `Prop::Claim` with its arguments resolved under `ctx`:
/// `MayApprove(alice, contract)`, not `MayApprove(actor, doc_type)`. An
/// unresolvable term keeps its symbolic form. `None` for anything else.
fn render_claim(prop: &Prop, ctx: &EvalContext<'_>) -> Option<RenderedClaim> {
    let Prop::Claim { predicate, args } = prop else {
        return None;
    };
    let rendered_args: Vec<String> = args.iter().map(|t| render_term(t, ctx)).collect();
    Some(RenderedClaim {
        predicate: predicate.to_string(),
        rendered: format!("{}({})", predicate, rendered_args.join(", ")),
    })
}

/// Resolve a term to its value under `ctx` and render it; fall back to
/// the term's symbolic form when it cannot be resolved.
fn render_term(t: &Term, ctx: &EvalContext<'_>) -> String {
    match resolve_term(t, ctx.bindings, ctx.transition) {
        Ok(v) => render_eval_value(&v),
        Err(_) => match t {
            Term::Var(name) => name.to_string(),
            Term::Wildcard => "_".to_string(),
            Term::Actor => "actor".to_string(),
            Term::DecidedAt => "decided_at".to_string(),
            // A malformed literal fails to parse; render it rather than
            // panic.
            Term::Literal(_) => "?".to_string(),
        },
    }
}

/// Render a runtime value to a short human string for explanations and
/// trace prose. Subjects and decimals render as their bare text; dates
/// as ISO-8601; collections bracketed.
pub(crate) fn render_eval_value(v: &EvalValue) -> String {
    match v {
        EvalValue::Subject(s) => s.to_string(),
        EvalValue::Decimal(d) => d.to_string(),
        EvalValue::Bool(b) => b.to_string(),
        EvalValue::Date(d) => d.to_string(),
        EvalValue::Timestamp(t) => t.to_string(),
        EvalValue::Duration(d) => d.to_string(),
        EvalValue::CalendarSpan(s) => s.to_string(),
        EvalValue::Quantity { amount, unit } => format!("{amount} {unit}"),
        EvalValue::Fraction(n) => match n.unit() {
            None => n.value().to_string(),
            Some(unit) => format!("{} {unit}", n.value()),
        },
        EvalValue::Collection(items) => {
            let inner: Vec<String> = items.iter().map(render_eval_value).collect();
            format!("[{}]", inner.join(", "))
        }
    }
}

/// Does this value belong to a kind with an order at all? Subjects and
/// booleans do not.
///
/// The static checker refuses unordered kinds; this covers hand-built IR
/// and fields the checker could not narrow.
fn ensure_ordered(value: &EvalValue, op: crate::ir::ExtremumOp) -> Result<(), EvalError> {
    match value {
        EvalValue::Decimal(_)
        | EvalValue::Date(_)
        | EvalValue::Timestamp(_)
        | EvalValue::Duration(_)
        | EvalValue::Quantity { .. }
        | EvalValue::Fraction(_) => Ok(()),
        other @ (EvalValue::Subject(_)
        | EvalValue::Bool(_)
        | EvalValue::Collection(_)
        | EvalValue::CalendarSpan(_)) => Err(EvalError::TypeMismatch(format!(
            "{} needs an ordered kind, got {other:?}",
            op.as_str()
        ))),
    }
}

/// Should an extremum keep `candidate` over `current`? Ordered kinds
/// only; quantities compare only within one unit.
fn compare_ordered(
    current: &EvalValue,
    candidate: &EvalValue,
    op: crate::ir::ExtremumOp,
) -> Result<bool, EvalError> {
    use std::cmp::Ordering;
    if let Some(ordering) = exact_ordering(current, candidate) {
        let ordering = ordering?;
        return Ok(match op {
            crate::ir::ExtremumOp::Max => ordering == Ordering::Less,
            crate::ir::ExtremumOp::Min => ordering == Ordering::Greater,
        });
    }
    let ordering = match (current, candidate) {
        (EvalValue::Decimal(a), EvalValue::Decimal(b)) => a.cmp(b),
        (EvalValue::Date(a), EvalValue::Date(b)) => a.cmp(b),
        (EvalValue::Timestamp(a), EvalValue::Timestamp(b)) => a.cmp(b),
        (EvalValue::Duration(a), EvalValue::Duration(b)) => a.cmp(b),
        (
            EvalValue::Quantity {
                amount: a,
                unit: ua,
            },
            EvalValue::Quantity {
                amount: b,
                unit: ub,
            },
        ) => {
            if ua != ub {
                return Err(EvalError::TypeMismatch(format!(
                    "{} cannot compare {ua} with {ub}: quantities order only within one unit",
                    op.as_str()
                )));
            }
            a.cmp(b)
        }
        (a, b) => {
            return Err(EvalError::TypeMismatch(format!(
                "{} needs an ordered kind, got {a:?} and {b:?}",
                op.as_str()
            )));
        }
    };
    Ok(match op {
        crate::ir::ExtremumOp::Max => ordering == Ordering::Less,
        crate::ir::ExtremumOp::Min => ordering == Ordering::Greater,
    })
}

mod memo;
mod prefix;
pub use prefix::ordered_sums;
mod recursion;

pub(crate) use memo::{Memo, Numbering};
#[cfg(feature = "memo-differential")]
pub use memo::{set_memo, set_numbering};
#[cfg(test)]
mod tests;
