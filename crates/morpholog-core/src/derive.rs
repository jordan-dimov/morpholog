//! Invariant evaluation and derived-claim enumeration.
//!
//! `eval_invariant` checks an invariant against admitted state.
//! `enumerate_derived` computes a derived claim's rows, in a deterministic
//! order.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::definitions::DefinitionTable;

use crate::eval::{
    EvalContext, EvalError, Failure, Memo, Numbering, eval_value, find_failure, find_matches,
};
use crate::explain::{BrokenCase, BrokenCases};
use crate::impact::may_fix;
use crate::ir::{
    Definition, DerivedClaim, Invariant, Prop, Stmt, Subject, Transformation, TransformationName,
    Var,
};
use crate::propose::{Transition, WitnessBinding};
use crate::state::{Bindings, Bound, ClaimInstance, EvalValue, EvalValueOrd, State, StateRef};

/// Evaluate an invariant against a state. Returns true if the invariant
/// holds, false if it fails.
///
/// `pre_state` is the state before the transition, when the caller has one
/// (the proposal path). Pass `None` to check a single state. Only an
/// invariant using [`crate::Prop::Pre`] cares; with `None` it fails with
/// [`EvalError::PreStateUnavailable`].
///
/// `definitions` resolves `Prop::Defined` calls in the body; pass `&[]`
/// when the programme has none.
pub(crate) fn eval_invariant(
    inv: &Invariant,
    state: &State,
    pre_state: Option<&State>,
    definitions: &[Definition],
) -> Result<bool, EvalError> {
    eval_invariant_over(inv, state.into(), pre_state, definitions, None)
}

/// [`eval_invariant`] over whatever the evaluation reads, a candidate
/// view included.
pub(crate) fn eval_invariant_over(
    inv: &Invariant,
    state: StateRef<'_>,
    pre_state: Option<&State>,
    definitions: &[Definition],
    numbering: Option<&Numbering>,
) -> Result<bool, EvalError> {
    in_invariant_context(state, pre_state, definitions, numbering, |ctx| {
        let matches = find_matches(&inv.body, ctx)?;
        Ok(!matches.is_empty())
    })
}

/// Visit the antecedent's matches in the touched cases, and only those.
/// Each case's bindings are in the context before the antecedent is
/// matched, so the matcher seeks through the state's index and never
/// meets a claim outside the case: the work follows the cases, not the
/// state, and a case the transition did not reach can raise no error.
/// Cases are visited in the plan's order and matches in state order
/// within a case; a match in several overlapping cases is visited under
/// the earliest. `visit` returns whether to go on.
fn for_each_case_match(
    antecedent: &Prop,
    ctx: &EvalContext<'_>,
    cases: &[BTreeMap<Var, EvalValue>],
    mut visit: impl FnMut(&Bindings) -> Result<bool, EvalError>,
) -> Result<(), EvalError> {
    let mut visited: HashSet<Vec<(Var, Bound)>> = HashSet::new();
    for case in cases {
        let seed: Bindings = case
            .iter()
            .map(|(v, ev)| (v.clone(), Bound::from(ev.clone())))
            .collect();
        let seeded = ctx.with_bindings(&seed);
        for m in find_matches(antecedent, &seeded)? {
            if cases.len() > 1 && !visited.insert(named_values(&m)) {
                continue;
            }
            if !visit(&m)? {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// [`eval_invariant`] over the touched cases only: the antecedent's
/// bindings restricted to `cases`. Every case is evaluated, so an error in
/// any of them wins over `false`. This is what admission checks, not the
/// invariant's whole-state meaning. Shapes the impact plan never bounds
/// evaluate whole.
pub(crate) fn eval_invariant_cases(
    inv: &Invariant,
    state: &State,
    pre_state: Option<&State>,
    definitions: &[Definition],
    cases: &[BTreeMap<Var, EvalValue>],
) -> Result<bool, EvalError> {
    eval_invariant_cases_over(inv, state.into(), pre_state, definitions, None, cases)
}

pub(crate) fn eval_invariant_cases_over(
    inv: &Invariant,
    state: StateRef<'_>,
    pre_state: Option<&State>,
    definitions: &[Definition],
    numbering: Option<&Numbering>,
    cases: &[BTreeMap<Var, EvalValue>],
) -> Result<bool, EvalError> {
    in_invariant_context(state, pre_state, definitions, numbering, |ctx| {
        match &inv.body {
            Prop::Implies { left, right }
            | Prop::Forall {
                source: left,
                body: right,
                ..
            } => {
                let mut holds = true;
                for_each_case_match(left, ctx, cases, |m| {
                    if find_matches(right, &ctx.with_bindings(m))?.is_empty() {
                        holds = false;
                    }
                    Ok(true)
                })?;
                Ok(holds)
            }
            // Every case is evaluated before the answer, so an error in a
            // later case wins over a match in an earlier one.
            Prop::Not(inner) => {
                let mut matched = false;
                for_each_case_match(inner, ctx, cases, |_| {
                    matched = true;
                    Ok(true)
                })?;
                Ok(!matched)
            }
            Prop::Claim { .. }
            | Prop::Defined { .. }
            | Prop::Exists { .. }
            | Prop::And(_)
            | Prop::Or(_)
            | Prop::Pre(_)
            | Prop::Xor(..)
            | Prop::Eq(..)
            | Prop::Neq(..)
            | Prop::Compare { .. }
            | Prop::In(..) => Ok(!find_matches(&inv.body, ctx)?.is_empty()),
        }
    })
}

/// [`invariant_witness`] drawn from the touched cases only, so a
/// bounded refusal never blames a case the transition did not reach.
/// The witness is the first failing match of the earliest touched case,
/// in state order within it. A negated top-level body witnesses
/// nothing, as it does whole.
#[cfg(test)]
pub(crate) fn invariant_witness_cases(
    inv: &Invariant,
    state: &State,
    pre_state: Option<&State>,
    definitions: &[Definition],
    cases: &[BTreeMap<Var, EvalValue>],
) -> Result<Diagnosis, EvalError> {
    invariant_witness_cases_over(inv, state.into(), pre_state, definitions, None, cases)
}

pub(crate) fn invariant_witness_cases_over(
    inv: &Invariant,
    state: StateRef<'_>,
    pre_state: Option<&State>,
    definitions: &[Definition],
    numbering: Option<&Numbering>,
    cases: &[BTreeMap<Var, EvalValue>],
) -> Result<Diagnosis, EvalError> {
    in_invariant_context(state, pre_state, definitions, numbering, |ctx| {
        let (left, right) = match &inv.body {
            Prop::Implies { left, right } => (left, right),
            Prop::Forall { source, body, .. } => (source, body),
            Prop::Not(_) => return Ok(Diagnosis::default()),
            // A body with nothing to descend into, a comparison for one,
            // is its own leaf: no bindings, and its operands if it is one.
            Prop::Claim { .. }
            | Prop::Defined { .. }
            | Prop::Exists { .. }
            | Prop::And(_)
            | Prop::Or(_)
            | Prop::Pre(_)
            | Prop::Xor(..)
            | Prop::Eq(..)
            | Prop::Neq(..)
            | Prop::Compare { .. }
            | Prop::In(..) => {
                return Ok(Diagnosis::of(find_failure(&inv.body, ctx, false)));
            }
        };
        let mut diagnosis = Diagnosis::default();
        for_each_case_match(left, ctx, cases, |m| {
            let ext = ctx.with_bindings(m);
            if find_matches(right, &ext)?.is_empty() {
                diagnosis = Diagnosis::of(find_failure(right, &ext, false));
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(diagnosis)
    })
}

/// The cases of a refused rule that fail, of those its check looked at:
/// `cases`, or every one where it was checked whole. In the order the check
/// meets them, so the first is the case the refusal names, and each once: a
/// case may match twice, through an `or` or a `_`. None for a rule that has
/// no cases to tell apart.
pub(crate) fn broken_cases_over(
    inv: &Invariant,
    state: StateRef<'_>,
    pre_state: Option<&State>,
    definitions: &[Definition],
    numbering: Option<&Numbering>,
    cases: Option<&[BTreeMap<Var, EvalValue>]>,
) -> Result<Option<BrokenCases>, EvalError> {
    let (Prop::Implies { left, right }
    | Prop::Forall {
        source: left,
        body: right,
        ..
    }) = &inv.body
    else {
        return Ok(None);
    };
    in_invariant_context(state, pre_state, definitions, numbering, |ctx| {
        let mut found = BrokenCases::default();
        let mut seen: HashSet<Vec<(Var, Bound)>> = HashSet::new();
        let whole = [BTreeMap::new()];
        for_each_case_match(left, ctx, cases.unwrap_or(&whole), |m| {
            let ext = ctx.with_bindings(m);
            if !find_matches(right, &ext)?.is_empty() || !seen.insert(named_values(m)) {
                return Ok(true);
            }
            found.in_all += 1;
            if found.listed.len() < BrokenCases::AT_MOST {
                let Diagnosis {
                    witness,
                    compared,
                    compared_branches,
                } = Diagnosis::of(find_failure(right, &ext, false));
                found.listed.push(BrokenCase {
                    case: sorted_witness(m.clone()),
                    witness,
                    compared,
                    compared_branches,
                });
            }
            Ok(true)
        })?;
        Ok(Some(found))
    })
}

/// A match as its names and values, in one order, to tell it from another.
fn named_values(m: &Bindings) -> Vec<(Var, Bound)> {
    let mut values: Vec<(Var, Bound)> = m.iter().map(|(v, ev)| (v.clone(), ev.clone())).collect();
    values.sort_by(|a, b| a.0.cmp(&b.0));
    values
}

/// What a refusal says beyond the rule: the bindings where it failed and
/// the comparison it blames, from one descent, so they describe one
/// failing case.
#[derive(Debug, Default)]
pub(crate) struct Diagnosis {
    pub(crate) witness: Vec<WitnessBinding>,
    pub(crate) compared: Option<crate::propose::Compared>,
    pub(crate) compared_branches: Vec<crate::propose::Compared>,
}

impl Diagnosis {
    fn of(failure: Failure) -> Self {
        Self {
            witness: sorted_witness(failure.bindings),
            compared: failure.compared,
            compared_branches: failure.compared_branches,
        }
    }
}

pub(crate) fn sorted_witness(bindings: Bindings) -> Vec<WitnessBinding> {
    let mut witness: Vec<WitnessBinding> = bindings
        .into_iter()
        .map(|(var, value)| WitnessBinding::new(var, value.into_value()))
        .collect();
    witness.sort_by(|a, b| a.var.cmp(&b.var));
    witness
}

/// The variable bindings that show why an invariant failed, sorted by
/// variable so the output is stable.
///
/// When several subjects break the same rule, the witness is the first
/// violation in state order, so the same claims in another order can name
/// a different subject. The PostgreSQL path loads claims in primary-key
/// order so the same database explains a refusal the same way twice.
///
/// Empty when nothing was bound where the failure was found. A comparison
/// under a quantifier or implication reports what its antecedent bound;
/// the same comparison as the whole invariant body reports nothing.
///
/// Call this only after [`eval_invariant`] returned `false`. It explains a
/// rejection; it never decides one.
#[cfg(test)]
pub(crate) fn invariant_witness(
    inv: &Invariant,
    state: &State,
    pre_state: Option<&State>,
    definitions: &[Definition],
) -> Result<Diagnosis, EvalError> {
    invariant_witness_over(inv, state.into(), pre_state, definitions, None)
}

pub(crate) fn invariant_witness_over(
    inv: &Invariant,
    state: StateRef<'_>,
    pre_state: Option<&State>,
    definitions: &[Definition],
    numbering: Option<&Numbering>,
) -> Result<Diagnosis, EvalError> {
    in_invariant_context(state, pre_state, definitions, numbering, |ctx| {
        // A negated body witnesses nothing, as the case-bound path says;
        // any other body with nothing to descend into is its own leaf.
        if matches!(inv.body, Prop::Not(_)) {
            return Ok(Diagnosis::default());
        }
        Ok(Diagnosis::of(find_failure(&inv.body, ctx, false)))
    })
}

/// Invariants evaluate with no actor in scope, so `Term::Actor` in a body
/// is `EvalError::UnboundActor`. Authority checks belong in `require`.
fn in_invariant_context<T>(
    state: StateRef<'_>,
    pre_state: Option<&State>,
    definitions: &[Definition],
    numbering: Option<&Numbering>,
    body: impl FnOnce(&EvalContext<'_>) -> Result<T, EvalError>,
) -> Result<T, EvalError> {
    let bindings = Bindings::new();
    let memo = Memo::numbered(numbering);
    let ctx = EvalContext::over(
        state,
        pre_state,
        &bindings,
        None,
        DefinitionTable::new(definitions),
    )
    .with_memo(&memo);
    body(&ctx)
}

/// The keys `filters` fixes before the domain is matched, each with its
/// value: none unless [`may_fix`] shows that matching with them gives the
/// rows matching without them would keep. A row shows a fixed key as the
/// filter spells it, so only a kind with one spelling for a value is
/// fixed; another is compared after the match.
fn fixed_keys(
    derived: &DerivedClaim,
    definitions: &[Definition],
    filters: &[(usize, EvalValue)],
) -> BTreeMap<Var, EvalValue> {
    let mut fixed = BTreeMap::new();
    for (position, value) in filters {
        let one_spelling = match value {
            EvalValue::Subject(_)
            | EvalValue::Bool(_)
            | EvalValue::Date(_)
            | EvalValue::Timestamp(_)
            | EvalValue::Duration(_) => true,
            EvalValue::Decimal(_)
            | EvalValue::Fraction(_)
            | EvalValue::Quantity { .. }
            | EvalValue::CalendarSpan(_)
            | EvalValue::Collection(_) => false,
        };
        if let Some(key) = derived.keys.get(*position)
            && one_spelling
        {
            fixed.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    let names: Vec<&Var> = fixed.keys().collect();
    if may_fix(&derived.domain, &names, definitions) {
        fixed
    } else {
        BTreeMap::new()
    }
}

/// The body of an act that reads what [`enumerate_derived`] reads under
/// `filters`, with the fixed keys as its parameters: what an adapter loads
/// for the one it loads for the other. `None` when no key is fixed, so the
/// read is of everything.
pub(crate) fn keyed_read(
    derived: &DerivedClaim,
    definitions: &[Definition],
    filters: &[(usize, EvalValue)],
) -> Option<(Transformation, Transition)> {
    let fixed = fixed_keys(derived, definitions, filters);
    if fixed.is_empty() {
        return None;
    }
    let (parameters, args): (Vec<Var>, Vec<EvalValue>) = fixed.into_iter().unzip();
    let name = TransformationName::from(derived.predicate.to_string());
    let mut body = vec![Stmt::Require {
        prop: derived.domain.clone(),
        name: None,
    }];
    // Under a name no source can spell, so it hides no parameter.
    body.extend(derived.values.iter().map(|value| Stmt::Let {
        name: Var::from("=".to_string()),
        value: value.expr.clone(),
    }));
    Some((
        Transformation {
            name: name.clone(),
            declared_kinds: vec![None; parameters.len()],
            parameters,
            body,
        },
        Transition {
            transformation_name: name,
            args,
            actor: Subject::from(String::new()),
            decided_at: None,
        },
    ))
}

/// Enumerate a derived claim against current admitted state. Returns
/// one [`ClaimInstance`] per distinct key tuple, in deterministic key
/// order.
///
/// Each row is a distinct key tuple from the domain's matches, followed by
/// each [`crate::DerivedValue::expr`] evaluated under that key.
///
/// Evaluation errors propagate, as does a key the domain leaves unbound.
/// The rows are *not* added to `state.claims`. `filters` keeps the rows
/// whose argument at each position equals the value beside it, and a key
/// it drops has no value evaluated.
pub(crate) fn enumerate_derived(
    derived: &DerivedClaim,
    state: &State,
    definitions: &[Definition],
    filters: &[(usize, EvalValue)],
) -> Result<Vec<ClaimInstance>, EvalError> {
    // A derived claim reads one state with no transition in scope, so
    // `actor` is `UnboundActor` and `pre(...)` is `PreStateUnavailable`.
    let fixed: Bindings = fixed_keys(derived, definitions, filters)
        .into_iter()
        .map(|(key, value)| (key, Bound::from(value)))
        .collect();
    let index = DefinitionTable::new(definitions);
    // One memo for the domain and every row: a figure that does not
    // depend on the key is computed once.
    let memo = Memo::default();
    let domain_ctx = EvalContext::new(state, None, &fixed, None, index).with_memo(&memo);
    let raw_bindings = find_matches(&derived.domain, &domain_ctx)?;

    let mut key_tuples: BTreeSet<Vec<EvalValueOrd>> = BTreeSet::new();
    for b in &raw_bindings {
        let mut tuple = Vec::with_capacity(derived.keys.len());
        for key in &derived.keys {
            let v = b.get(key).ok_or_else(|| {
                EvalError::UnboundVariable(format!(
                    "derived claim `{}`: key `{}` not bound by domain expression",
                    derived.predicate, key
                ))
            })?;
            tuple.push(EvalValueOrd((**v).clone()));
        }
        let asked = filters
            .iter()
            .all(|(i, wanted)| tuple.get(*i).is_none_or(|key| key.0 == *wanted));
        if asked {
            key_tuples.insert(tuple);
        }
    }

    let mut out: Vec<ClaimInstance> = Vec::with_capacity(key_tuples.len());
    for tuple in key_tuples {
        let mut per_key = Bindings::new();
        for (key, v) in derived.keys.iter().zip(tuple.iter()) {
            per_key.insert(key.clone(), Bound::from(v.0.clone()));
        }
        let mut args: Vec<EvalValue> = tuple.iter().map(|w| w.0.clone()).collect();
        let value_ctx = EvalContext::new(state, None, &per_key, None, index).with_memo(&memo);
        for value_def in &derived.values {
            let v = eval_value(&value_def.expr, &value_ctx)?;
            if let Some(exact) = v.unmaterialised() {
                return Err(EvalError::ArithOutOfRange(format!(
                    "{exact} is not a decimal, so it cannot be a derived value of `{}`: round it",
                    derived.predicate
                )));
            }
            if v.contains_calendar_span() {
                return Err(EvalError::TypeMismatch(format!(
                    "a calendar span cannot be a derived value of `{}`: it shifts \
                     a date inside an expression and is never itself a governed value",
                    derived.predicate
                )));
            }
            args.push(v);
        }
        if filters
            .iter()
            .all(|(i, wanted)| args.get(*i) == Some(wanted))
        {
            out.push(ClaimInstance {
                predicate: derived.predicate.clone(),
                args,
            });
        }
    }
    Ok(out)
}
