//! Compile fragment invariants into SQL violation queries.
//!
//! Each invariant compiles to one query that returns a witnessing row when
//! the invariant FAILS and no rows when it holds. It reproduces the kernel:
//! an invariant holds iff its body yields at least one binding;
//! `Implies`/`Forall`/`Exists`/`Not` export no bindings; `And` threads
//! bindings left to right; decimals compare scale-insensitively
//! (`::numeric`, never JSON text).
//!
//! An invariant the compiler cannot express is a [`CompileRefusal`], and
//! all of them are collected. Input is a [`ValidatedProgram`], so a refusal
//! always means a valid invariant outside the fragment, never a validation
//! error.
//!
//! Equality is one function, `morpholog.value_key_v1`: a key that is
//! equal exactly when the kernel says two stored values are equal, for
//! every value the codec writes, whatever kind the programme now declares
//! for the position. Every join, literal filter and case filter compares
//! keys: a pattern join or filter by the digest of the key, which the
//! index holds, so an entry stays bounded whatever the value holds and a
//! join's inner side comes back from the index untouched (digest equality
//! is the claims table's own identity); an equality in value position by
//! the key itself, exact, since no index is involved. The function is
//! versioned in its name because the index expression carries it: a key
//! with other semantics is a new function, a new expression and a
//! rebuilt index.
//!
//! Ordered comparisons run over numbers: a decimal or a quantity's amount
//! as `numeric`, a timestamp as `morpholog.timestamp_nanos` (nanoseconds
//! since the epoch, the kernel's own precision), a date as
//! `morpholog.date_ordinal` (year, month and day as one integer). Where the kernel can
//! raise while comparing - two quantities of different units, a stored
//! value of another kind than the comparison expects, which history
//! admitted under an older declaration can hold, or a value a sum cannot
//! take - the SQL carries that as data, the way a sum's range test does:
//! the violation query returns such a row, and a second query then names
//! the first erroring binding in the kernel's own order (state as loaded,
//! the transition's admissions at the tail) with its operands, so the
//! runner reports the kernel's exact error.
//!
//! The ways a body can raise form an error plan beside the truth query:
//! one probe scope per stage of a conjunction, and one scope of the
//! enclosing row for whatever the kernel evaluates whole per row (an
//! implication's consequent, a `forall` body, `exists`, `not`, a nested
//! implication), asked in the kernel's order, first hit wins.
//!
//! A defined call joins its body into the caller's chain under the call's
//! frame: a parameter bound to a caller column becomes a correlated
//! equality, one bound to a literal a filter, a free one binds from the
//! body, and only parameters come back to the caller. The error plan
//! renders the body a second time and asks it whole per caller row, as
//! the kernel does. Under a sum, a call must count each distinct projection
//! once; joining all its internal witnesses would count too many.
//!
//! Witness contract: rule name, version and witness match the kernel's,
//! values included. Once a rejection is established, the diagnosis
//! follows the kernel's first failing path, in its order, into the call
//! that killed the chain, whose frame replaces the caller's variables:
//! which row fails, and where, decides which variables the witness
//! carries, not only their values. The full check answers for the whole
//! state, so on dirty history it can name another case, with the same
//! variables.

// A new value kind or construct must be decided here, not defaulted.
#![warn(clippy::wildcard_enum_match_arm)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use morpholog_core::{Admission, BrokenCases, EffectiveDelta, State, execution};
use morpholog_core::{
    Bounding, ClaimInstance, CompareOp, Compared, Definition, DefinitionName, EvalError, EvalValue,
    Impact, ImpactPlan, Invariant, InvariantName, Key, MAX_ELEMENT_KEYS, OrderedDomain,
    PredicateArgKind, PredicateDecl, PredicateName, Prop, RejectionReason, SumSeed, Term, Unit,
    ValidatedProgram, Value, ValueExpr, Var, Widening, WitnessBinding, ordered_compare_error,
};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use crate::audit::{Operation, OperationKind};
use crate::error::{PgError, classify};
use crate::propose::{LoadFilter, LoadScope};
use crate::sql_quote::{quote_ident, quote_literal};

use extremes::Extremes;
use keys::{Held, KeyedRows, UniqueKeys, joint_expression};

/// Why one invariant is outside the compiled fragment. Typed so tests and
/// callers dispatch on the variant, never on message text.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CompileReason {
    /// A construct the fragment has no rendering for (`or`, `pre`,
    /// arithmetic, ...).
    Construct { construct: &'static str },
    /// An ordered comparison in a non-decimal domain.
    ComparisonDomain { domain: OrderedDomain },
    /// An ordered comparison over a position whose declared kind the SQL
    /// cannot order by at compile time (`Any`, a collection).
    ArgumentKind { kind: PredicateArgKind },
    /// A live view's value computed in a kind the renderer does no
    /// arithmetic in.
    ValueKind { kind: PredicateArgKind },
    /// A literal kind the fragment cannot render as a SQL constant.
    Literal { kind: &'static str },
    /// A `sum` outside the compiled shape (target must be a bound decimal
    /// variable or a decimal literal, body must bind claims, seed decimal).
    SumShape { detail: &'static str },
    /// A quantity or timestamp ordering outside the compiled shape: it can
    /// raise, so it must close its scope, like a sum comparison.
    ComparisonShape { detail: &'static str },
    /// An `or` outside the compiled shape: it compiles only as the last
    /// conjunct of a consequent, exporting no binding, so a conjunct
    /// after it or a call that would bind a parameter through it is
    /// refused.
    DisjunctionShape { detail: &'static str },
    /// A shape a validated programme cannot exhibit (defensive: reachable
    /// only through IR that skipped `Program::validated`).
    UnvalidatedShape { detail: String },
}

impl std::fmt::Display for CompileReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompileReason::Construct { construct } => {
                write!(f, "`{construct}` is outside the compiled fragment")
            }
            CompileReason::ComparisonDomain { domain } => {
                write!(
                    f,
                    "comparison domain {domain:?} is outside the compiled fragment"
                )
            }
            CompileReason::ArgumentKind { kind } => write!(
                f,
                "ordering over kind {kind} is outside the compiled fragment"
            ),
            CompileReason::ValueKind { kind } => {
                write!(
                    f,
                    "a live view cannot compute a value of kind {kind}, only show one a claim holds"
                )
            }
            CompileReason::Literal { kind } => {
                write!(f, "{kind} literals are outside the compiled fragment")
            }
            CompileReason::DisjunctionShape { detail } => {
                write!(f, "`or` outside the compiled shape: {detail}")
            }
            CompileReason::SumShape { detail } => {
                write!(f, "sum outside the compiled fragment: {detail}")
            }
            CompileReason::ComparisonShape { detail } => {
                write!(f, "comparison outside the compiled fragment: {detail}")
            }
            CompileReason::UnvalidatedShape { detail } => {
                write!(f, "shape a validated programme cannot exhibit: {detail}")
            }
        }
    }
}

/// One invariant the compiler could not express in the fragment.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CompileRefusal {
    pub invariant: InvariantName,
    pub reason: CompileReason,
}

/// Every invariant of a programme, compiled, in programme order: the
/// runner refuses on the first violation, as the kernel does.
#[derive(Debug)]
pub(crate) struct CompiledInvariantSet {
    pub(crate) invariants: Vec<CompiledInvariant>,
}

impl CompiledInvariantSet {
    /// Every index the set's SQL can seek on, with the invariant whose
    /// SQL seeks on it, once per pair.
    pub(crate) fn index_needs(&self) -> impl Iterator<Item = (&IndexSpec, &InvariantName)> {
        self.invariants.iter().flat_map(|inv| {
            inv.required_indexes
                .iter()
                .chain(&inv.case_indexes)
                .map(move |spec| (spec, &inv.name))
        })
    }

    /// Every index the set's SQL can seek on, once each, in
    /// specification order.
    #[cfg(test)]
    pub(crate) fn required_indexes(&self) -> Vec<IndexSpec> {
        let specs: std::collections::BTreeSet<IndexSpec> =
            self.index_needs().map(|(spec, _)| spec.clone()).collect();
        specs.into_iter().collect()
    }
}

/// Which check runs: the whole-state check, or the check bounded to the
/// cases the effective delta could have changed, which production runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Used by the differential: on governed history it must agree with
    /// `CaseBound`; on dirty history it is the whole-state question
    /// `evaluate` asks.
    #[cfg_attr(not(test), expect(dead_code, reason = "only the differentials use it"))]
    Full,
    CaseBound,
}

/// A violation the runner found: the rule, its version, its witness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SqlViolation {
    pub(crate) name: InvariantName,
    pub(crate) version: u32,
    pub(crate) witness: Vec<WitnessBinding>,
    /// The comparison the diagnosis blamed, with its operands off the
    /// chosen row, as the kernel's walk would report it.
    pub(crate) compared: Option<Compared>,
    pub(crate) compared_branches: Vec<Compared>,
}

impl From<SqlViolation> for RejectionReason {
    fn from(v: SqlViolation) -> Self {
        RejectionReason::Invariant {
            name: v.name,
            version: v.version,
            witness: v.witness,
            compared: v.compared,
            compared_branches: v.compared_branches,
        }
    }
}

/// What the kernel needs to decide one invariant itself, where a compiled
/// sum meets a value other than the decimals it adds, as history written
/// under an older programme can hold, or where the error queries cannot say
/// which error it meets first: the programme's admission, the change as the
/// act made it, and the delta the claims table reported for it. The two
/// differ: a claim taken away and admitted again is no effect, and still
/// moves after the others.
pub(crate) struct KernelFallback<'a> {
    pub(crate) admission: &'a Admission<'a>,
    pub(crate) asserted: &'a [ClaimInstance],
    pub(crate) retracted: &'a [ClaimInstance],
    pub(crate) effective: &'a EffectiveDelta,
    pub(crate) keys: &'a UniqueKeys,
}

impl KernelFallback<'_> {
    /// The kernel's verdict on one invariant, case-local over this act's
    /// effective delta, from what its touched cases read of the state
    /// before it.
    async fn verdict(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        inv: &CompiledInvariant,
        steps: &[DeltaStep],
    ) -> Result<Option<SqlViolation>, PgError> {
        let invariants = self.admission.invariants();
        let index = invariants
            .iter()
            .position(|i| i.name == inv.name)
            .ok_or_else(|| PgError::InvalidState(format!("no invariant {} to decide", inv.name)))?;
        let scope = self.reads(&inv.name, &inv.plan);
        let pre = self.pre_state(tx, &scope, steps).await?;
        let refusal = execution::refusal_under_effective_delta(
            self.asserted,
            self.retracted,
            &pre,
            &execution::admission_range(self.admission, index..index + 1),
            self.effective,
        )
        .map_err(PgError::Kernel)?;
        match refusal {
            None => Ok(None),
            Some(RejectionReason::Invariant {
                name,
                version,
                witness,
                compared,
                compared_branches,
            }) => Ok(Some(SqlViolation {
                name,
                version,
                witness,
                compared,
                compared_branches,
            })),
            Some(reason) => Err(PgError::InvalidState(format!(
                "an invariant check refused by another rule: {reason}"
            ))),
        }
    }

    /// Every failing case of the invariant that refused this act, as the
    /// kernel lists them from what [`Self::verdict`] would read.
    pub(crate) async fn broken_cases(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        name: &InvariantName,
        plan: &ImpactPlan,
        steps: &[DeltaStep],
    ) -> Result<Option<BrokenCases>, PgError> {
        let pre = self.pre_state(tx, &self.reads(name, plan), steps).await?;
        execution::broken_cases_under_effective_delta(
            name,
            self.asserted,
            self.retracted,
            &pre,
            self.admission,
            self.effective,
        )
        .map_err(PgError::Kernel)
    }

    /// What the kernel reads to decide the invariant for this act: the rows its
    /// touched cases can match, or its predicates whole where every case is
    /// checked.
    pub(crate) fn reads(&self, name: &InvariantName, plan: &ImpactPlan) -> LoadScope {
        let mut scope = LoadScope {
            keys: self.keys.clone(),
            ..LoadScope::default()
        };
        let impact = plan.classify(&self.effective.asserted, &self.effective.retracted);
        if let Impact::Bounded(cases) = &impact {
            for (predicate, held) in plan.reads_of(cases) {
                let narrow = held
                    .iter()
                    .all(|(_, values)| values.len() <= MAX_ELEMENT_KEYS);
                let filter = if narrow && !held.is_empty() {
                    let held = held
                        .into_iter()
                        .map(|(at, values)| (at, Key::OneOf(values)));
                    LoadFilter::Keyed(vec![held.collect()])
                } else {
                    LoadFilter::Whole
                };
                scope.add(predicate.clone(), filter);
            }
        } else {
            let mut predicates = BTreeSet::new();
            for rule in self.admission.invariants() {
                if rule.name == *name {
                    morpholog_core::predicates_referenced_by_prop(
                        &rule.body,
                        self.admission.definitions(),
                        &mut predicates,
                    );
                }
            }
            for predicate in predicates {
                scope.add(predicate, LoadFilter::Whole);
            }
        }
        scope.within_parameter_budget();
        scope
    }

    /// The claims of `scope` as the kernel held them before this act:
    /// the table, which already holds the act's delta, with the act's
    /// admissions taken out and its retractions put back. In the kernel's
    /// order: what this transaction's acts did not write, by key, then what
    /// each earlier act put in, as it did. A claim is where the last act to
    /// put it in left it.
    async fn pre_state(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        scope: &LoadScope,
        steps: &[DeltaStep],
    ) -> Result<State, PgError> {
        let rows = crate::propose::ordered_rows(tx, scope, "").await?;
        let earlier = steps.split_last().map_or(&[][..], |(_, earlier)| earlier);
        let put_in = earlier.iter().flat_map(|step| &step.inserted);
        let places: HashMap<&ClaimInstance, usize> = put_in
            .enumerate()
            .map(|(place, claim)| (claim, place))
            .collect();
        let mut base: Vec<(String, Vec<u8>, ClaimInstance)> = Vec::new();
        let mut overlay: Vec<(usize, ClaimInstance)> = Vec::new();
        for row in rows {
            let hash = row.hash.clone();
            let claim = row.claim()?;
            if self.effective.asserted.contains(&claim) {
                continue;
            }
            match places.get(&claim) {
                Some(&place) => overlay.push((place, claim)),
                None => base.push((claim.predicate.to_string(), hash, claim)),
            }
        }
        for claim in &self.effective.retracted {
            if !scope.filters.contains_key(&claim.predicate) {
                continue;
            }
            match places.get(claim) {
                Some(&place) => overlay.push((place, claim.clone())),
                None => {
                    let hash = crate::claim_key::claim_key_v1(&claim.args)
                        .map_err(PgError::InvalidState)?;
                    base.push((claim.predicate.to_string(), hash.to_vec(), claim.clone()));
                }
            }
        }
        base.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        overlay.sort_by_key(|(place, _)| *place);
        let mut state = State::from_claims(base.into_iter().map(|(_, _, c)| c).collect());
        let admitted: Vec<ClaimInstance> = overlay.into_iter().map(|(_, c)| c).collect();
        state.apply(&admitted, &[]);
        Ok(state)
    }
}

impl CompiledInvariantSet {
    /// The same checks with no extremes to narrow them, and how many had
    /// any: what the differential holds the narrowed ones to.
    #[cfg(test)]
    pub(crate) fn without_extremes(mut self) -> (Self, usize) {
        let narrowed = self
            .invariants
            .iter_mut()
            .filter_map(|i| i.extremes.take())
            .count();
        (self, narrowed)
    }

    /// The first violating invariant in programme order with its witness,
    /// or `None` when every check holds. Runs inside the caller's
    /// transaction, over the claims table after the delta was written. The
    /// commit path and the differential both use it, so the differential
    /// tests the code that admits transitions.
    ///
    /// Where the kernel could raise instead of deciding (a sum past the
    /// decimal range, quantities of two units), the violation query returns
    /// the row and a second query names the first erroring binding in the
    /// kernel's order: state as loaded, then each transition's admissions
    /// in statement order, which `steps` supplies. That error wins over any
    /// violation, as it does in the kernel. With no error, the diagnostic
    /// query finds the witness in the same order. Where the first erroring
    /// binding is a sum meeting a value other than a decimal, the kernel
    /// decides that invariant instead (`fallback`).
    /// Production walks runs; the differentials check a set whole.
    #[cfg_attr(not(test), expect(dead_code, reason = "only the differentials use it"))]
    pub(crate) async fn first_violation(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        stage: Stage,
        asserted: &[ClaimInstance],
        retracted: &[ClaimInstance],
        steps: &[DeltaStep],
        fallback: &KernelFallback<'_>,
    ) -> Result<Option<SqlViolation>, PgError> {
        self.first_violation_in(
            0..self.invariants.len(),
            tx,
            stage,
            asserted,
            retracted,
            steps,
            fallback,
        )
        .await
    }

    /// [`Self::first_violation`] over one run of the set's invariants, so
    /// an execution that interleaves this evaluator with the kernel keeps
    /// the programme's order.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct input the caller already holds"
    )]
    pub(crate) async fn first_violation_in(
        &self,
        run: std::ops::Range<usize>,
        tx: &mut Transaction<'_, Postgres>,
        stage: Stage,
        asserted: &[ClaimInstance],
        retracted: &[ClaimInstance],
        steps: &[DeltaStep],
        fallback: &KernelFallback<'_>,
    ) -> Result<Option<SqlViolation>, PgError> {
        'invariants: for inv in &self.invariants[run] {
            if !inv.other_arms.is_empty() {
                // Which arm's match comes first, and whether another raises,
                // is the rule's to say, not one arm's: the kernel says it.
                if let Some(sql) = inv.check_sql(stage, asserted, retracted)
                    && sqlx::query(sqlx::AssertSqlSafe(sql))
                        .fetch_optional(&mut **tx)
                        .await
                        .map_err(classify)?
                        .is_some()
                    && let Some(violation) = fallback.verdict(tx, inv, steps).await?
                {
                    return Ok(Some(violation));
                }
                continue;
            }
            let cases = match stage {
                Stage::Full => None,
                Stage::CaseBound => match inv.case_filter(asserted, retracted) {
                    CaseFilter::Untouched => continue,
                    CaseFilter::Bounded(cases) => Some(cases),
                    CaseFilter::Unbounded => None,
                },
            };
            let bound = inv.bound(cases.as_ref());
            let sql = inv.violation_sql(bound.as_deref(), cases.as_ref());
            // Safe: this module renders the SQL from a validated programme,
            // with identifiers quoted, literals escaped and the name comment
            // neutralised.
            let row = sqlx::query(sqlx::AssertSqlSafe(sql))
                .fetch_optional(&mut **tx)
                .await
                .map_err(classify)?;
            if row.is_none() {
                continue;
            }
            // The kernel finishes one case before the next, so a later
            // scope's error wins where it lies in an earlier case.
            let mut erroring: Option<(i32, sqlx::postgres::PgRow)> = None;
            for error_sql in inv.error_sqls(bound.as_deref(), cases.as_ref(), steps)? {
                let found = sqlx::query(sqlx::AssertSqlSafe(error_sql))
                    .fetch_optional(&mut **tx)
                    .await
                    .map_err(classify)?;
                if let Some(found) = found {
                    let case = match &cases {
                        Some(_) => read_case(&found)?,
                        None => 0,
                    };
                    if erroring.as_ref().is_none_or(|(first, _)| case < *first) {
                        erroring = Some((case, found));
                    }
                    if case == 0 {
                        break;
                    }
                }
            }
            if let Some((_, erroring)) = erroring {
                let error = if inv.kernel_names_errors {
                    None
                } else {
                    decode_error(&erroring, &inv.values)?
                };
                match error {
                    Some(error) => return Err(PgError::Kernel(error)),
                    None => match fallback.verdict(tx, inv, steps).await? {
                        Some(violation) => return Ok(Some(violation)),
                        None => continue 'invariants,
                    },
                }
            }
            let d = inv.diagnose(tx, cases.as_ref(), bound, steps).await?;
            return Ok(Some(SqlViolation {
                name: inv.name.clone(),
                version: inv.version,
                witness: d.witness,
                compared: d.compared,
                compared_branches: d.compared_branches,
            }));
        }
        Ok(None)
    }
}

/// The claims one transition put in the table, in statement order, without
/// those it admitted and the table already held. The error query
/// orders a transition's rows by it, after every row loaded before the
/// transition, as the kernel's candidate state does.
#[derive(Debug, Clone)]
pub(crate) struct DeltaStep {
    pub(crate) transition_id: Uuid,
    pub(crate) inserted: Vec<ClaimInstance>,
}

impl DeltaStep {
    pub(crate) fn of(transition_id: Uuid, operations: &[Operation]) -> Self {
        let inserted = operations
            .iter()
            .filter(|operation| operation.op == OperationKind::Ins)
            .map(Operation::claim)
            .collect();
        DeltaStep {
            transition_id,
            inserted,
        }
    }
}

/// The ordering keys for one claim alias: which step admitted the row
/// (loaded rows first), its place among that step's admissions of the
/// alias's predicate, then the loaded order. The place is looked up by
/// arguments alone, so only the same predicate's admissions are listed:
/// another predicate can admit the same arguments in the same step.
fn order_keys(
    alias: &str,
    predicate: &PredicateName,
    steps: &[DeltaStep],
) -> Result<String, PgError> {
    if steps.is_empty() {
        return Ok(format!("{alias}.arguments_hash"));
    }
    let mut step_arms = String::new();
    let mut place_arms = String::new();
    for (i, step) in steps.iter().enumerate() {
        let id = quote_literal(&step.transition_id.to_string());
        let _ = write!(step_arms, " WHEN {id} THEN {}", i + 1);
        let admitted = step
            .inserted
            .iter()
            .filter(|c| c.predicate == *predicate)
            .map(|c| {
                Ok(format!(
                    "{}::jsonb",
                    quote_literal(&serde_json::to_string(&c.args)?)
                ))
            })
            .collect::<Result<Vec<_>, PgError>>()?;
        if admitted.is_empty() {
            continue;
        }
        let _ = write!(
            place_arms,
            " WHEN {id} THEN COALESCE(array_position(ARRAY[{}], {alias}.arguments), 0)",
            admitted.join(", ")
        );
    }
    let mut keys = vec![format!("CASE {alias}.asserted_in{step_arms} ELSE 0 END")];
    if !place_arms.is_empty() {
        keys.push(format!("CASE {alias}.asserted_in{place_arms} ELSE 0 END"));
    }
    keys.push(format!("{alias}.arguments_hash"));
    Ok(keys.join(", "))
}

/// The blamed comparison's two values. A column reads off its chosen
/// row and a literal is itself; a sum is computed once more, under the
/// chosen rows and the prefix that still matched, the comparison kept
/// out of the selection so the row is there to read. Nothing is reported
/// when a side cannot be read, or when the values do not fail the
/// comparison: a diagnosis that disagrees with the decision says nothing
/// rather than something wrong.
async fn compared_off(
    tx: &mut Transaction<'_, Postgres>,
    label: &str,
    chosen: &Chosen,
    prefix: &str,
    leaf: &LeafCompare,
) -> Result<Option<Compared>, PgError> {
    let mut values = Vec::with_capacity(2);
    for side in [&leaf.left, &leaf.right] {
        let value = match side {
            Side::Bound(bound) => chosen.value(bound).ok(),
            Side::Sum { lateral, total } => {
                let sql = format!(
                    "{label}\nSELECT ({total})::text AS \"t\"{}\nWHERE {}\nLIMIT 1",
                    chosen.sources_clause(lateral),
                    chosen.pins(prefix)
                );
                match fetch_diagnostic(tx, sql).await? {
                    Some(row) => row
                        .try_get::<String, _>("t")
                        .ok()
                        .and_then(|t| t.parse::<rust_decimal::Decimal>().ok())
                        .map(EvalValue::Decimal),
                    None => None,
                }
            }
            Side::Computed { expr, cols, sums } => {
                computed_off(tx, label, chosen, prefix, expr, cols, sums).await?
            }
        };
        let Some(value) = value else {
            return Ok(None);
        };
        values.push(value);
    }
    let mut values = values.into_iter();
    let (Some(left), Some(right)) = (values.next(), values.next()) else {
        return Ok(None);
    };
    let compared = Compared {
        op: leaf.op.to_string(),
        left,
        right,
    };
    Ok((compared.holds() == Some(false)).then_some(compared))
}

/// A computed operand's value under the chosen rows, as the kernel
/// evaluates it; `None` when any part of it errs there.
async fn computed_off(
    tx: &mut Transaction<'_, Postgres>,
    label: &str,
    chosen: &Chosen,
    prefix: &str,
    expr: &ValueExpr,
    cols: &[ColRef],
    sums: &[SumPart],
) -> Result<Option<EvalValue>, PgError> {
    let mut bindings = std::collections::HashMap::new();
    for (place, col) in cols.iter().enumerate() {
        let Ok(value) = chosen.value(&Bound::Col(col.clone())) else {
            return Ok(None);
        };
        bindings.insert(arith::column_var(place), value);
    }
    let mut results = Vec::with_capacity(sums.len());
    for sum in sums {
        let sql = format!(
            "{label}\nSELECT trim_scale({})::text AS \"t\", (({}) OR ({})) AS \"e\"{}\nWHERE {}\nLIMIT 1",
            sum.total,
            sum.kind,
            sum.range,
            chosen.sources_clause(&sum.lateral),
            chosen.pins(prefix)
        );
        let Some(row) = fetch_diagnostic(tx, sql).await? else {
            return Ok(None);
        };
        if row.try_get::<bool, _>("e").unwrap_or(true) {
            return Ok(None);
        }
        let Some(total) = row
            .try_get::<String, _>("t")
            .ok()
            .and_then(|t| t.parse::<rust_decimal::Decimal>().ok())
        else {
            return Ok(None);
        };
        results.push(Ok(EvalValue::Decimal(total)));
    }
    Ok(morpholog_core::eval_value_over(expr, &bindings, &results).and_then(Result::ok))
}

/// A query run only to explain a refusal already decided. A statement
/// error in it must not replace the refusal, and would leave the
/// transaction aborted, so it runs under a savepoint: on an error the
/// savepoint is rolled back and the answer is simply none. An error on
/// the savepoint itself is the connection's, and operational.
pub async fn fetch_diagnostic(
    tx: &mut Transaction<'_, Postgres>,
    sql: String,
) -> Result<Option<sqlx::postgres::PgRow>, PgError> {
    sqlx::raw_sql("SAVEPOINT morpholog_diagnosis")
        .execute(&mut **tx)
        .await
        .map_err(classify)?;
    let fetched = sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_optional(&mut **tx)
        .await;
    match fetched {
        Ok(row) => {
            sqlx::raw_sql("RELEASE SAVEPOINT morpholog_diagnosis")
                .execute(&mut **tx)
                .await
                .map_err(classify)?;
            Ok(row)
        }
        Err(_) => {
            sqlx::raw_sql("ROLLBACK TO SAVEPOINT morpholog_diagnosis")
                .execute(&mut **tx)
                .await
                .map_err(classify)?;
            Ok(None)
        }
    }
}

async fn fetch(
    tx: &mut Transaction<'_, Postgres>,
    sql: String,
) -> Result<Option<sqlx::postgres::PgRow>, PgError> {
    // Safe: this module renders the SQL from a validated programme, with
    // identifiers quoted, literals escaped and the name comment
    // neutralised.
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_optional(&mut **tx)
        .await
        .map_err(classify)
}

/// The kernel's error for the first erroring binding: a sum's range, or
/// the kernel's own verdict on the two operands it could not order. None
/// when a sum met a value other than a decimal: the kernel may add it,
/// refuse to, or add it and fail later, so the kernel decides.
fn decode_error(
    row: &sqlx::postgres::PgRow,
    values: &[ValueExpr],
) -> Result<Option<EvalError>, PgError> {
    let column = |name: &str| -> Result<String, PgError> {
        row.try_get::<Option<String>, _>(name)
            .map_err(|e| PgError::InvalidState(format!("error column {name} missing: {e}")))?
            .ok_or_else(|| PgError::InvalidState(format!("error column {name} is null")))
    };
    match column("kind")?.as_str() {
        // A total past the decimal range is exact in the kernel, which
        // decides.
        "range" => Ok(None),
        "sum_kind" => Ok(None),
        "compare" => {
            let domain = match column("domain")?.as_str() {
                "decimal" => OrderedDomain::Decimal,
                "timestamp" => OrderedDomain::Timestamp,
                "date" => OrderedDomain::Date,
                other => {
                    return Err(PgError::InvalidState(format!(
                        "error domain {other} is not one the compiler renders"
                    )));
                }
            };
            let operand = |name: &str| -> Result<EvalValue, PgError> {
                serde_json::from_str(&column(name)?).map_err(|e| {
                    PgError::InvalidState(format!("error operand {name} undecodable: {e}"))
                })
            };
            let (left, right) = (operand("left")?, operand("right")?);
            ordered_compare_error(domain, &left, &right)
                .map(Some)
                .ok_or_else(|| {
                    PgError::InvalidState(format!(
                        "the compiled check reported an error the kernel does not raise for {left:?} vs {right:?}"
                    ))
                })
        }
        "value" => {
            let index: usize = column("domain")?.parse().map_err(|e| {
                PgError::InvalidState(format!("error value index undecodable: {e}"))
            })?;
            let expr = values.get(index).ok_or_else(|| {
                PgError::InvalidState(format!("error value index {index} names no computed value"))
            })?;
            let payload: serde_json::Value =
                serde_json::from_str(&column("left")?).map_err(|e| {
                    PgError::InvalidState(format!("error value payload undecodable: {e}"))
                })?;
            let decoded = arith::decode(&payload).ok_or_else(|| {
                PgError::InvalidState(format!("error value payload malformed: {payload}"))
            })?;
            let arith::Decoded::Values(bindings, sums) = decoded else {
                return Ok(None);
            };
            match morpholog_core::eval_value_over(expr, &bindings, &sums) {
                Some(Err(e)) => Ok(Some(e)),
                // SQL stops where a decimal cannot hold the value; the
                // kernel's exact value decides the rule.
                Some(Ok(_)) => Ok(None),
                other => Err(PgError::InvalidState(format!(
                    "the compiled check reported an error the kernel does not raise for {payload}: {other:?}"
                ))),
            }
        }
        other => Err(PgError::InvalidState(format!(
            "error kind {other} is not one the compiler renders"
        ))),
    }
}

/// One index the compiled SQL can seek on: a partial index over one
/// expression, the digest of one argument position's equality key or the
/// joint value of several positions' (see [`keys`]). The digest keeps each
/// entry bounded (a key holds the value whole, and a subject or a
/// collection can exceed a btree entry). Correctness never depends on the
/// index.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct IndexSpec {
    pub(crate) predicate: PredicateName,
    /// Never empty, no position twice.
    pub(crate) positions: Vec<usize>,
}

/// What the registry records the seek expression as. Named for the key
/// function, so a key with other semantics is a new label, a new digest
/// and a new index.
pub(crate) const SEEK_REPRESENTATION: &str = "value_key_v1_digest";

impl IndexSpec {
    pub(crate) fn new(predicate: PredicateName, position: usize) -> Self {
        Self::over(predicate, vec![position])
    }

    /// An index over `positions`, in that order.
    pub(crate) fn over(predicate: PredicateName, positions: Vec<usize>) -> Self {
        debug_assert!(!positions.is_empty(), "an index over no position");
        Self {
            predicate,
            positions,
        }
    }

    /// The indexed expression, unqualified, as it appears inside the
    /// parentheses of `CREATE INDEX`.
    pub(crate) fn expression_sql(&self) -> String {
        self.seek_expression("")
    }

    /// The partial-index predicate.
    pub(crate) fn partial_predicate_sql(&self) -> String {
        format!(
            "predicate_name = {}",
            quote_literal(self.predicate.as_str())
        )
    }

    /// The positions joined by `sep`: one position is written as it was
    /// before an index could have several, so its digest and name hold.
    pub(crate) fn positions_joined(&self, sep: &str) -> String {
        self.positions
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(sep)
    }

    /// The seek expression over a query alias (`qualifier` is the alias
    /// followed by a dot), spelled as the compiled SQL spells it.
    pub(crate) fn seek_expression(&self, qualifier: &str) -> String {
        joint_expression(qualifier, &self.positions)
    }

    /// The digest of the whole canonical specification: same digest,
    /// same physical requirement.
    pub(crate) fn digest(&self) -> String {
        use sha2::{Digest as _, Sha256};
        let canonical = format!(
            "morpholog.claims\nbtree\n{}\n{}\n{}\n{}\n{}\n",
            self.predicate,
            self.positions_joined(","),
            SEEK_REPRESENTATION,
            self.expression_sql(),
            self.partial_predicate_sql()
        );
        hex::encode(Sha256::digest(canonical.as_bytes()))
    }

    /// The deterministic name: a readable reserved prefix plus the digest,
    /// within PostgreSQL's 63-byte identifier limit, which would otherwise
    /// cut the digest off. The readable parts give way, never the digest:
    /// past eight positions they are written as a count.
    pub(crate) fn index_name(&self) -> String {
        let joined = self.positions_joined("_");
        let positions = if joined.len() <= 16 {
            joined
        } else {
            format!("k{}", self.positions.len())
        };
        let readable: String = self
            .predicate
            .as_str()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .take(24.min(32 - positions.len()))
            .collect();
        format!(
            "morpholog_ci_{readable}_{positions}_vk1_{}",
            &self.digest()[..12]
        )
    }

    /// What the index on each part of a split predicate is named for.
    pub(crate) fn part_prefix(&self) -> String {
        Self::part_prefix_of(&self.digest())
    }

    pub(crate) fn part_prefix_of(digest: &str) -> String {
        format!("morpholog_ci_part_{}", &digest[..12])
    }

    /// The index over a split `table`, with nothing of its parts in it yet.
    pub(crate) fn create_over_parts_sql(&self, table: &str) -> String {
        format!(
            "CREATE INDEX IF NOT EXISTS {} ON ONLY morpholog.{} USING btree (({}))",
            quote_ident(&self.index_name()),
            quote_ident(table),
            self.expression_sql()
        )
    }

    /// The same on one of its parts, as [`Self::create_sql`] builds.
    pub(crate) fn create_on_part_sql(&self, name: &str, part: &str) -> String {
        format!(
            "CREATE INDEX CONCURRENTLY {} ON morpholog.{} USING btree (({}))",
            quote_ident(name),
            quote_ident(part),
            self.expression_sql()
        )
    }

    /// The build statement, concurrent so the table stays writable; it
    /// cannot run inside a transaction. `part` holds the predicate.
    pub(crate) fn create_sql(&self, part: &str) -> String {
        format!(
            "CREATE INDEX CONCURRENTLY {} ON morpholog.{} USING btree (({})) WHERE {}",
            quote_ident(&self.index_name()),
            quote_ident(part),
            self.expression_sql(),
            self.partial_predicate_sql()
        )
    }
}

/// Statistics on one seek expression, across one part of the claims table.
/// The indexes are partial, and the planner does not estimate a filter from
/// a partial index's statistics: without these it guesses, and a selective
/// seek looks like a walk of the predicate. One object serves every index
/// over the same positions in the part.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct StatisticsSpec {
    /// Ascending and never empty.
    pub(crate) positions: Vec<usize>,
    /// The part's table, by its name.
    pub(crate) part: String,
}

const STATISTICS_PREFIX: &str = "morpholog_cs_vk1_";

/// The part of the claims table that holds every predicate not stored
/// apart.
pub(crate) const SHARED_PART: &str = "claims_shared";

/// Enough of a digest to tell names apart.
pub(crate) fn short_digest(text: &str) -> String {
    use sha2::{Digest as _, Sha256};
    hex::encode(Sha256::digest(text.as_bytes()))[..12].to_string()
}

impl StatisticsSpec {
    /// Named for the seek representation and the positions, so statistics
    /// on another expression are another object, and for the part unless it
    /// is the shared one. Positions too many to spell within PostgreSQL's 63
    /// bytes are a count and a digest.
    pub(crate) fn name(&self) -> String {
        let joined = self
            .positions
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join("_");
        let at = if self.part == SHARED_PART {
            String::new()
        } else {
            format!("_at_{}", short_digest(&self.part))
        };
        let spelled = format!("{STATISTICS_PREFIX}p{joined}{at}");
        if spelled.len() <= 63 {
            return spelled;
        }
        format!(
            "{STATISTICS_PREFIX}k{}_{}{at}",
            self.positions.len(),
            short_digest(&joined)
        )
    }

    /// The specification an object under this name on `part` is expected to
    /// be, or none where the name is not one this build gives: another
    /// representation, a position spelled otherwise, or a stray suffix is
    /// not this build's object to reconcile. A name too long to spell its
    /// positions is read from what the object covers.
    pub(crate) fn of_object(name: &str, part: &str, covers: &[String]) -> Option<Self> {
        let rest = name.strip_prefix(STATISTICS_PREFIX)?;
        // A name for the shared part is its own, wherever the object is.
        let (rest, part) = rest
            .split_once("_at_")
            .map_or((rest, SHARED_PART), |(rest, _)| (rest, part));
        let positions: Option<Vec<usize>> = match rest.strip_prefix('p') {
            Some(spelled) => spelled.split('_').map(|p| p.parse().ok()).collect(),
            None => covers
                .iter()
                .flat_map(|sql| sql.split("arguments -> ").skip(1))
                .map(|at| at.split(|c: char| !c.is_ascii_digit()).next())
                .map(|digits| digits?.parse().ok())
                .collect(),
        };
        let spec = Self {
            positions: positions?,
            part: part.to_string(),
        };
        (spec.positions.is_sorted_by(|a, b| a < b) && spec.name() == name).then_some(spec)
    }

    pub(crate) fn expression_sql(&self) -> String {
        joint_expression("", &self.positions)
    }

    pub(crate) fn create_sql(&self) -> String {
        format!(
            "CREATE STATISTICS morpholog.{} ON ({}) FROM morpholog.{}",
            quote_ident(&self.name()),
            self.expression_sql(),
            quote_ident(&self.part)
        )
    }
}

/// The equality key of a position: the one equality the checks compare
/// stored values by. The module doc gives what it keys.
fn key_expression(qualifier: &str, position: usize) -> String {
    format!("morpholog.value_key_v1({qualifier}arguments -> {position})")
}

/// The digest of a position's key: what an index is built over and a
/// seek compares. The loader seeks by it too.
pub(crate) fn seek_expression(qualifier: &str, position: usize) -> String {
    format!(
        "morpholog.claim_digest({})",
        key_expression(qualifier, position)
    )
}

/// How much of a compiled invariant a transition's delta touches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CaseFilter {
    /// Delta disjoint from the invariant's occurrences: skip it entirely.
    Untouched,
    /// The touched cases, each a SQL conjunction over the antecedent's
    /// columns, in the plan's order.
    Bounded(BoundedCases),
    /// Touched, but not boundable to antecedent columns: run the full check.
    Unbounded,
}

/// The touched cases rendered onto the antecedent's columns, in the
/// order the impact plan lists them: the filter admits a row of any of
/// them, and the rank says which case a row belongs to first, so the
/// diagnosis picks the earliest case's first failing row, as the kernel
/// does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundedCases {
    cases: Vec<Case>,
}

/// One case: how its columns are held, the value each must hold, and each
/// column with what the act brought for it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Case {
    held: Vec<Held>,
    keys: Vec<String>,
    brought: Vec<Brought>,
}

/// A value the act brought for a column: as stored, and as its key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Brought {
    col: ColRef,
    value: serde_json::Value,
    key: String,
}

/// The case a row was found in: [`BoundedCases::rank`], selected as
/// `"case"`.
fn read_case(row: &sqlx::postgres::PgRow) -> Result<i32, PgError> {
    row.try_get("case")
        .map_err(|e| PgError::InvalidState(format!("the case of a failing row: {e}")))
}

impl Case {
    /// The key the act brought for `col`, if the case fixes it.
    fn key(&self, col: &ColRef) -> Option<&str> {
        let brought = self.brought.iter().find(|b| b.col == *col);
        brought.map(|b| b.key.as_str())
    }

    fn conjunction(&self) -> String {
        self.held
            .iter()
            .zip(&self.keys)
            .map(|(held, key)| format!("({}) = {key}", held.sql()))
            .collect::<Vec<_>>()
            .join(" AND ")
    }
}

impl BoundedCases {
    /// The filter, parenthesised; `(false)` for no case at all.
    ///
    /// Cases binding the same columns are one group, held as arrays: an
    /// `OR` of one arm per case made the planner's memory grow with the
    /// square of the cases, gigabytes for an act touching a few hundred
    /// claims. Each column's condition is one its index can serve; where
    /// several columns vary, the row's tuple must also be one of the
    /// group's, so the filter admits exactly the touched cases. There are
    /// as many groups as shapes of case, a handful, so finding a case's
    /// group is no search over the cases.
    pub(crate) fn filter(&self) -> String {
        let groups = self.groups();
        if groups.is_empty() {
            return "(false)".to_string();
        }
        let arms: Vec<String> = groups
            .iter()
            .map(|(held, members)| group_filter(held, members))
            .collect();
        format!("({})", arms.join(") OR ("))
    }

    /// The case, where the act touched only one.
    fn only(&self) -> Option<&Case> {
        match self.cases.as_slice() {
            [one] => Some(one),
            _ => None,
        }
    }

    fn groups(&self) -> Vec<(&[Held], Vec<&Case>)> {
        let mut groups: Vec<(&[Held], Vec<&Case>)> = Vec::new();
        for case in &self.cases {
            match groups
                .iter_mut()
                .find(|(held, _)| *held == case.held.as_slice())
            {
                Some((_, members)) => members.push(case),
                None => groups.push((&case.held, vec![case])),
            }
        }
        groups
    }

    /// The index of the first case a row matches, for an `ORDER BY`.
    fn rank(&self) -> String {
        let mut sql = String::from("CASE");
        for (i, case) in self.cases.iter().enumerate() {
            let _ = write!(sql, " WHEN ({}) THEN {i}", case.conjunction());
        }
        sql.push_str(" END");
        sql
    }
}

/// The cases over one set of columns. A column whose cases share one key
/// is held equal to it: PostgreSQL carries an equality across a join, and
/// so knows a common key from a rare one when it picks an index; it does
/// not carry an array. A column that varies is one of its keys, and where
/// several vary, their tuple is one of the cases'.
fn group_filter(held: &[Held], members: &[&Case]) -> String {
    let seeks: Vec<String> = held.iter().map(Held::sql).collect();
    let mut parts: Vec<String> = Vec::new();
    let mut varying: Vec<usize> = Vec::new();
    for (i, seek) in seeks.iter().enumerate() {
        let mut seen: HashSet<&str> = HashSet::new();
        let keys: Vec<&str> = members
            .iter()
            .map(|case| case.keys[i].as_str())
            .filter(|key| seen.insert(key))
            .collect();
        if let [shared] = keys.as_slice() {
            parts.push(format!("({seek}) = {shared}"));
        } else {
            parts.push(format!("({seek}) = ANY (ARRAY[{}])", keys.join(", ")));
            varying.push(i);
        }
    }
    if varying.len() > 1 {
        let row = |cells: &[String]| {
            let cells: Vec<String> = varying.iter().map(|&i| format!("({})", cells[i])).collect();
            format!("ROW({})", cells.join(", "))
        };
        let tuples: Vec<String> = members.iter().map(|case| row(&case.keys)).collect();
        parts.push(format!(
            "{} = ANY (ARRAY[{}])",
            row(&seeks),
            tuples.join(", ")
        ));
    }
    parts.join(" AND ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ColRef {
    alias: String,
    predicate: PredicateName,
    position: usize,
    kind: PredicateArgKind,
}

/// A condition of a sum's body that finds its rows by a column of the row
/// the sum is worked out for.
struct Tie {
    /// The condition, as written into the query.
    sql: String,
    outer: ColRef,
    inner: ColRef,
}

/// The text of a query, cut after each [`Tie`]. Where the outer column's
/// value is known it is asked for there too: PostgreSQL then weighs the
/// sum's indexes by that value, and not by what a join might bring. The
/// tie stays, so a sum is still worked out only for a row that asks.
///
/// Cut when the rule is compiled: an act's values are only ever put in, and
/// never searched.
#[derive(Debug)]
struct Query {
    /// Text, and the tie it ends with.
    tied: Vec<(String, ColRef, ColRef)>,
    rest: String,
}

impl Query {
    fn cut(text: &str, ties: &[Tie]) -> Self {
        let mut ends: Vec<(usize, &Tie)> = Vec::new();
        let mut at = 0;
        for (i, piece) in text.split('\'').enumerate() {
            // Every second piece is the text of a literal, which may say
            // anything.
            if i % 2 == 0 {
                for tie in ties {
                    let found = piece.match_indices(&tie.sql);
                    ends.extend(found.map(|(from, _)| (at + from + tie.sql.len(), tie)));
                }
            }
            at += piece.len() + 1;
        }
        ends.sort_by_key(|(end, _)| *end);
        let mut tied = Vec::with_capacity(ends.len());
        let mut done = 0;
        for (end, tie) in ends {
            tied.push((
                text[done..end].to_string(),
                tie.outer.clone(),
                tie.inner.clone(),
            ));
            done = end;
        }
        Self {
            tied,
            rest: text[done..].to_string(),
        }
    }

    fn write(&self, sql: &mut String, known: Option<&Case>) {
        for (text, outer, inner) in &self.tied {
            sql.push_str(text);
            if let Some(key) = known.and_then(|case| case.key(outer)) {
                let _ = write!(
                    sql,
                    " AND ({}) = (morpholog.claim_digest({key}))",
                    seek_sql(inner)
                );
            }
        }
        sql.push_str(&self.rest);
    }
}

#[derive(Debug)]
pub(crate) struct CompiledInvariant {
    pub(crate) name: InvariantName,
    pub(crate) version: u32,
    /// Which cases a delta touches, decided by core; `case_cols` renders
    /// its bindings onto the antecedent's columns.
    pub(crate) plan: ImpactPlan,
    case_cols: BTreeMap<Var, ColRef>,
    /// How each shape of case is held, by the variables it binds.
    case_holds: BTreeMap<BTreeSet<Var>, Vec<Held>>,
    sql_select_from_where: Query,
    sql_order_limit: Query,
    /// The keys the rule can fail for, where two patterns' extremes tell.
    extremes: Option<Extremes>,
    /// The scopes the kernel could raise in, in its evaluation order,
    /// asked one at a time only after a violation row was found: the
    /// violation query stops at its first row, and an error must win over
    /// a violation that sorts earlier. The first scope that names a row
    /// wins. Empty when nothing in the body can raise.
    probe_scopes: Vec<ProbeScope>,
    /// Where the witness comes from; `None` when the kernel reports none.
    diagnosis: Option<Level>,
    /// The computed values a `value` error report names by index.
    values: Vec<ValueExpr>,
    /// The error queries say that a case can raise and not which error the
    /// kernel meets first, or, rarely, one it does not meet: the kernel is
    /// asked.
    kernel_names_errors: bool,
    /// The rule again for each later arm of the `or` it takes its cases
    /// through (see [`ImpactPlan::arms`]); this is its first. All are
    /// checked over the same cases, and none names a violation.
    other_arms: Vec<CompiledInvariant>,
    /// The indexes this invariant's SQL seeks on at a join or a literal,
    /// in specification order. The plan must reach each through its
    /// index.
    pub(crate) required_indexes: Vec<IndexSpec>,
    /// The columns a case can be keyed by. The case-bound filter
    /// constrains every one, so the planner may reach a predicate through
    /// whichever it judges most selective.
    pub(crate) case_indexes: Vec<IndexSpec>,
}

/// The error query before its runtime parts: the report of the first
/// erroring binding names values in the kernel's order, which depends on
/// the transitions in flight, so the runner renders it.
/// One scope the kernel evaluates binding by binding and could raise
/// in: the prefix that reaches the raising expressions, and those
/// expressions' probes in the kernel's order.
#[derive(Debug)]
struct ProbeScope {
    from: String,
    where_: String,
    probes: Vec<Probe>,
    /// The claim aliases of the scope with their predicates, in the
    /// kernel's nesting order.
    aliases: Vec<(String, PredicateName)>,
}

/// How the kernel explains a rejection, before its runtime parts. It runs
/// only once a rejection is established. The kernel takes the first
/// violating antecedent match in its order, then diagnoses the consequent
/// conjunct by conjunct: under the first row of the longest prefix that
/// still matched, it blames the conjunct that killed the chain, and
/// descends into it when that is a defined call (whose frame replaces the
/// caller's variables), a nested conjunction, or a nested implication
/// (whose first failing antecedent match it takes next). The violation
/// query cannot stand in for it: another violating row can fail at
/// another depth, or inside another call, and so carry other variables.
#[derive(Debug)]
struct Level {
    /// The rows this level starts from: the first match, in the kernel's
    /// order, of an antecedent whose consequent fails.
    choice: Option<Choice>,
    /// The variables in scope on entry.
    entry: Vec<(Var, Bound)>,
    /// Each conjunct's cumulative prefix, in order.
    prefixes: Vec<Prefix>,
    /// Where the kernel goes when the chain dies at a conjunct.
    descents: BTreeMap<usize, Level>,
    /// The conjuncts that are a comparison or an equality, with their
    /// operands as the kernel would read them under the bindings at that
    /// point: the two values a refusal reports when the chain dies there.
    leaves: BTreeMap<usize, Leaf>,
}

/// What the SQL diagnosis reports beside the rule, as the kernel's walk
/// would.
#[derive(Debug, Default)]
struct Diagnosed {
    witness: Vec<WitnessBinding>,
    compared: Option<Compared>,
    compared_branches: Vec<Compared>,
}

/// A conjunct whose figures a refusal reports when the chain dies there.
#[derive(Debug)]
enum Leaf {
    Compare(Box<LeafCompare>),
    /// An `or` whose branches are each a comparison: every branch's two
    /// values, in branch order.
    Branches(Vec<LeafCompare>),
}

/// A comparison the diagnosis can blame, with its operands.
#[derive(Debug)]
struct LeafCompare {
    op: &'static str,
    left: Side,
    right: Side,
}

/// One operand of a blamed comparison: a column of a chosen row, a
/// literal, or a sum computed once more under the chosen rows.
#[derive(Debug)]
enum Side {
    Bound(Bound),
    Sum {
        lateral: String,
        total: String,
    },
    /// Arithmetic or a builtin over bindings and sums: the kernel
    /// evaluates it over the chosen rows' values.
    Computed {
        expr: ValueExpr,
        cols: Vec<ColRef>,
        sums: Vec<SumPart>,
    },
}

/// The operand of a comparison the diagnosis may blame, or `None` for a
/// form the compiler does not render, which the comparison itself would
/// have refused.
fn leaf_side(expr: &ValueExpr, env: &Env, ctx: &mut Ctx<'_>) -> Option<Side> {
    match expr {
        ValueExpr::Term(Term::Var(v)) => env.get(v).cloned().map(Side::Bound),
        ValueExpr::Term(Term::Literal(value)) => Some(Side::Bound(Bound::Lit(value.clone()))),
        ValueExpr::Sum { .. } => {
            let operand = value_sql(expr, env, ctx).ok()?;
            let Some(Pending::Sum(rendered)) = ctx.pending.pop() else {
                return None;
            };
            if operand.exact {
                return None;
            }
            let Ordered::Numeric { sql, .. } = operand.ordered else {
                return None;
            };
            Some(Side::Sum {
                lateral: rendered.lateral,
                total: sql,
            })
        }
        ValueExpr::Arith { .. } | ValueExpr::Call { .. } => {
            let start = ctx.pending.len();
            let computed = value_sql(expr, env, ctx);
            let rendered: Vec<Pending> = ctx.pending.drain(start..).collect();
            computed.ok()?;
            rendered.into_iter().find_map(|p| match p {
                Pending::Value(Probe {
                    report: ErrorReport::Value { index, cols, sums },
                    ..
                }) => Some(Side::Computed {
                    expr: ctx.values[index].clone(),
                    cols,
                    sums,
                }),
                Pending::Sum(_) | Pending::Covered(_) | Pending::Value(_) => None,
            })
        }
        ValueExpr::Defined { name, args } => {
            let call = value_call_frame(name, args, env, ctx).ok()?;
            leaf_side(call.body, &call.frame, ctx)
        }
        ValueExpr::Term(_)
        | ValueExpr::Extremum { .. }
        | ValueExpr::ValueOf { .. }
        | ValueExpr::Cond { .. } => None,
    }
}

/// The comparison a conjunct is, if it is one, with its operands under
/// `env`.
fn leaf(conjunct: &Prop, env: &Env, ctx: &mut Ctx<'_>) -> Option<Leaf> {
    if let Prop::Or(branches) = conjunct {
        return branches
            .iter()
            .map(|branch| leaf_compare(branch, env, ctx))
            .collect::<Option<Vec<_>>>()
            .map(Leaf::Branches);
    }
    leaf_compare(conjunct, env, ctx).map(|leaf| Leaf::Compare(Box::new(leaf)))
}

fn leaf_compare(conjunct: &Prop, env: &Env, ctx: &mut Ctx<'_>) -> Option<LeafCompare> {
    let (op, left, right) = match conjunct {
        Prop::Compare {
            op,
            domain,
            left,
            right,
        } => (
            morpholog_core::format::compare_token(*op, *domain),
            left,
            right,
        ),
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
    Some(LeafCompare {
        op,
        left: leaf_side(left, env, ctx)?,
        right: leaf_side(right, env, ctx)?,
    })
}

#[derive(Debug)]
struct Choice {
    from: String,
    where_: String,
    aliases: Vec<(String, PredicateName)>,
}

#[derive(Debug)]
struct Prefix {
    from: String,
    where_: String,
    aliases: Vec<(String, PredicateName)>,
    /// The variables bound by the end of this conjunct beyond the entry.
    bound: Vec<(Var, ColRef)>,
}

fn conjuncts_of(prop: &Prop) -> Vec<&Prop> {
    match prop {
        Prop::And(ps) => ps.iter().collect(),
        other @ (Prop::Claim { .. }
        | Prop::Defined { .. }
        | Prop::Implies { .. }
        | Prop::Exists { .. }
        | Prop::Or(_)
        | Prop::Pre(_)
        | Prop::Not(_)
        | Prop::Xor(..)
        | Prop::Eq(..)
        | Prop::Neq(..)
        | Prop::Compare { .. }
        | Prop::Forall { .. }
        | Prop::In(..)) => vec![other],
    }
}

fn diagnostic_level(
    conjuncts: &[&Prop],
    env: Env,
    entry: Vec<(Var, Bound)>,
    choice: Option<Choice>,
    ctx: &mut Ctx<'_>,
) -> Result<Level, CompileReason> {
    let mut acc = Rendered {
        env,
        ..Rendered::default()
    };
    let mut prefixes = Vec::new();
    let mut descents = BTreeMap::new();
    let mut leaves = BTreeMap::new();
    for (k, conjunct) in conjuncts.iter().enumerate() {
        if let Some(leaf) = leaf(conjunct, &acc.env, ctx) {
            leaves.insert(k, leaf);
        }
        match conjunct {
            Prop::Defined { name, args } => {
                let (def, frame) = call_frame(name, args, &acc.env, ctx)?;
                let body = condition_body(def)?;
                let entry = frame.iter().map(|(p, b)| (p.clone(), b.clone())).collect();
                descents.insert(
                    k,
                    diagnostic_level(&conjuncts_of(body), frame, entry, None, ctx)?,
                );
            }
            Prop::And(ps) => {
                let entry = acc
                    .env
                    .iter()
                    .map(|(v, b)| (v.clone(), b.clone()))
                    .collect();
                let inner: Vec<&Prop> = ps.iter().collect();
                descents.insert(
                    k,
                    diagnostic_level(&inner, acc.env.clone(), entry, None, ctx)?,
                );
            }
            Prop::Implies { left, right }
            | Prop::Forall {
                source: left,
                body: right,
                ..
            } => {
                let l = render_prop(left, acc.env.clone(), ctx)?;
                let r = render_prop(right, l.env.clone(), ctx)?;
                let mut where_ = l.where_.clone();
                where_.push(if r.from.is_empty() {
                    format!("NOT ({})", r.conjunction())
                } else {
                    format!("NOT {}", r.exists_sql())
                });
                let choice = Choice {
                    from: from_list(&l),
                    where_: joined(&where_),
                    aliases: l.aliases(),
                };
                let entry = l.env.iter().map(|(v, b)| (v.clone(), b.clone())).collect();
                descents.insert(
                    k,
                    diagnostic_level(&conjuncts_of(right), l.env, entry, Some(choice), ctx)?,
                );
            }
            Prop::Claim { .. }
            | Prop::Exists { .. }
            | Prop::Or(_)
            | Prop::Pre(_)
            | Prop::Not(_)
            | Prop::Xor(..)
            | Prop::Eq(..)
            | Prop::Neq(..)
            | Prop::Compare { .. }
            | Prop::In(..) => {}
        }
        let r = render_prop(conjunct, acc.env.clone(), ctx)?;
        acc.from.extend(r.from);
        acc.laterals.extend(r.laterals);
        acc.where_.extend(r.where_);
        acc.env = r.env;
        prefixes.push(Prefix {
            from: from_list(&acc),
            where_: acc.conjunction(),
            aliases: acc.aliases(),
            bound: columns(&acc.env)
                .into_iter()
                .filter(|(v, _)| !entry.iter().any(|(e, _)| e == v))
                .collect(),
        });
    }
    Ok(Level {
        choice,
        entry,
        prefixes,
        descents,
        leaves,
    })
}

/// The rows the diagnosis has chosen so far, by alias.
#[derive(Default)]
struct Chosen {
    rows: BTreeMap<String, (PredicateName, String, serde_json::Value)>,
}

impl Chosen {
    /// Each alias's primary key and arguments, to pin and read the row.
    fn select(aliases: &[(String, PredicateName)]) -> String {
        if aliases.is_empty() {
            return "1 AS \"w\"".to_string();
        }
        aliases
            .iter()
            .map(|(alias, _)| {
                format!(
                    "encode({alias}.arguments_hash, 'hex') AS {}, {alias}.arguments::text AS {}",
                    quote_ident(&format!("h_{alias}")),
                    quote_ident(&format!("a_{alias}"))
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn read(
        &mut self,
        aliases: &[(String, PredicateName)],
        row: &sqlx::postgres::PgRow,
    ) -> Result<(), PgError> {
        for (alias, predicate) in aliases {
            let hash: String = row
                .try_get(format!("h_{alias}").as_str())
                .map_err(|e| PgError::InvalidState(format!("diagnosis row: {e}")))?;
            let text: String = row
                .try_get(format!("a_{alias}").as_str())
                .map_err(|e| PgError::InvalidState(format!("diagnosis row: {e}")))?;
            let args = serde_json::from_str(&text)?;
            self.rows
                .insert(alias.clone(), (predicate.clone(), hash, args));
        }
        Ok(())
    }

    /// Read the case's columns as the act wrote them. A stored row of the
    /// case can spell an equal value another way, `2.0` for `2`, and the
    /// kernel, which fixes the case before it matches, reports the act's.
    fn keep_brought(&mut self, cases: &BoundedCases, case: i32) -> Result<(), PgError> {
        let brought = usize::try_from(case)
            .ok()
            .and_then(|case| cases.cases.get(case))
            .ok_or_else(|| PgError::InvalidState(format!("no case {case} to diagnose")))?;
        for Brought { col, value, .. } in &brought.brought {
            if let Some(cell) = self
                .rows
                .get_mut(&col.alias)
                .and_then(|(_, _, args)| args.get_mut(col.position))
            {
                cell.clone_from(value);
            }
        }
        Ok(())
    }

    /// The chosen rows, pinned by primary key, ahead of `from`; no clause
    /// at all when there is nothing to read from.
    fn sources_clause(&self, from: &str) -> String {
        let sources: Vec<String> = self
            .rows
            .keys()
            .map(|alias| format!("morpholog.claims {alias}"))
            .chain((!from.is_empty()).then(|| from.to_string()))
            .collect();
        if sources.is_empty() {
            String::new()
        } else {
            format!("\nFROM {}", sources.join(", "))
        }
    }

    fn pins(&self, where_: &str) -> String {
        self.rows
            .iter()
            .map(|(alias, (predicate, hash, _))| {
                format!(
                    "{alias}.predicate_name = {} AND {alias}.arguments_hash = decode({}, 'hex')",
                    quote_literal(predicate.as_str()),
                    quote_literal(hash)
                )
            })
            .chain(std::iter::once(where_.to_string()))
            .collect::<Vec<_>>()
            .join("\n  AND ")
    }

    fn value(&self, bound: &Bound) -> Result<EvalValue, PgError> {
        match bound {
            Bound::Lit(value) => Ok(EvalValue::from(value)),
            Bound::Col(col) => {
                let (_, _, args) = self.rows.get(&col.alias).ok_or_else(|| {
                    PgError::InvalidState(format!("diagnosis read unchosen alias {}", col.alias))
                })?;
                Ok(serde_json::from_value(args[col.position].clone())?)
            }
            Bound::Computed(_) => Err(PgError::InvalidState(
                "a check bound a computed argument".to_string(),
            )),
        }
    }
}

impl CompiledInvariant {
    /// What every query of this check is narrowed to: the touched cases,
    /// and the keys whose extremes say the rule can fail there.
    pub(crate) fn bound(&self, cases: Option<&BoundedCases>) -> Option<String> {
        let extremes = self.extremes.as_ref().and_then(|e| e.condition(cases));
        match (cases.map(BoundedCases::filter), extremes) {
            (Some(filter), Some(extremes)) => Some(format!("({filter})\n  AND {extremes}")),
            (filter, extremes) => filter.or(extremes),
        }
    }

    /// The violation query. `case_filter` is a bound from
    /// [`Self::bound`] over `cases`; `None` is the full check, its rows
    /// unnarrowed. Every row the filter admits is of a touched case, so
    /// where there is one case its sums are given its values too.
    pub(crate) fn violation_sql(
        &self,
        case_filter: Option<&str>,
        cases: Option<&BoundedCases>,
    ) -> String {
        let known = case_filter.and(cases).and_then(BoundedCases::only);
        let stage = if case_filter.is_some() { 2 } else { 1 };
        let mut sql = format!(
            "/* morpholog compiled invariant {} v{} stage{} */\n",
            comment_safe(self.name.as_str()),
            self.version,
            stage,
        );
        self.sql_select_from_where.write(&mut sql, known);
        if let Some(filter) = case_filter {
            let _ = write!(sql, "\n  AND ({filter})");
        }
        self.sql_order_limit.write(&mut sql, known);
        sql
    }

    /// The check of one act as one query over every arm: a row where any
    /// finds a violation or could raise. `None` where nothing it reads
    /// changed.
    pub(crate) fn check_sql(
        &self,
        stage: Stage,
        asserted: &[ClaimInstance],
        retracted: &[ClaimInstance],
    ) -> Option<String> {
        let mut arms = Vec::with_capacity(1 + self.other_arms.len());
        for arm in std::iter::once(self).chain(&self.other_arms) {
            let cases = match stage {
                Stage::Full => None,
                Stage::CaseBound => match arm.case_filter(asserted, retracted) {
                    CaseFilter::Untouched => return None,
                    CaseFilter::Bounded(cases) => Some(cases),
                    CaseFilter::Unbounded => None,
                },
            };
            let bound = arm.bound(cases.as_ref());
            arms.push(arm.violation_sql(bound.as_deref(), cases.as_ref()));
        }
        if arms.len() == 1 {
            return arms.pop();
        }
        Some(format!("({})\nLIMIT 1", arms.join(")\nUNION ALL\n(")))
    }

    /// The error queries over the same obligation as the violation query,
    /// one per scope in the kernel's evaluation order, each ordered as the
    /// kernel evaluates: case by case, and within one the rows loaded
    /// before the transitions, then each step's admissions in statement order, alias by alias in the
    /// scope's nesting order.
    pub(crate) fn error_sqls(
        &self,
        case_filter: Option<&str>,
        cases: Option<&BoundedCases>,
        steps: &[DeltaStep],
    ) -> Result<Vec<String>, PgError> {
        let order = |aliases: &[(String, PredicateName)]| -> Result<String, PgError> {
            Ok(aliases
                .iter()
                .map(|(alias, predicate)| order_keys(alias, predicate, steps))
                .collect::<Result<Vec<_>, _>>()?
                .join(", "))
        };
        self.probe_scopes
            .iter()
            .map(|scope| {
                let report = error_report(&scope.probes, &order)?;
                let mut sql = format!("SELECT {report}");
                if let Some(cases) = cases {
                    let _ = write!(sql, ",\n       {} AS \"case\"", cases.rank());
                }
                // A scope with no sources of its own reads its probes on
                // the one empty binding: nothing to join, nothing to order.
                if !scope.from.is_empty() {
                    let _ = write!(sql, "\nFROM {}", scope.from);
                }
                let _ = write!(sql, "\nWHERE {}", scope.where_);
                if let Some(filter) = case_filter {
                    let _ = write!(sql, "\n  AND ({filter})");
                }
                let mut order_by = Vec::new();
                if cases.is_some() {
                    order_by.push("\"case\"".to_string());
                }
                if !scope.aliases.is_empty() {
                    order_by.push(order(&scope.aliases)?);
                }
                if !order_by.is_empty() {
                    let _ = write!(sql, "\nORDER BY {}", order_by.join(", "));
                }
                sql.push_str("\nLIMIT 1");
                Ok(sql)
            })
            .collect()
    }

    /// The witness, found as the kernel finds it (see [`Level`]), and
    /// the comparison blamed where the chain died at one, its operands
    /// read off the chosen rows, a sum computed once more under them.
    async fn diagnose(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        cases: Option<&BoundedCases>,
        mut bound: Option<String>,
        steps: &[DeltaStep],
    ) -> Result<Diagnosed, PgError> {
        let Some(d) = &self.diagnosis else {
            return Ok(Diagnosed::default());
        };
        let order = |aliases: &[(String, PredicateName)]| -> Result<String, PgError> {
            Ok(aliases
                .iter()
                .map(|(alias, predicate)| order_keys(alias, predicate, steps))
                .collect::<Result<Vec<_>, _>>()?
                .join(", "))
        };
        let label = format!(
            "/* morpholog diagnosis {} v{} */",
            comment_safe(self.name.as_str()),
            self.version
        );
        let mut chosen = Chosen::default();
        let mut level = d;
        // The cases bound the invariant's own antecedent: the first level,
        // where the earliest case's rows come first.
        let mut bounded = cases;
        let mut witness = BTreeMap::new();
        loop {
            let (level_cases, level_bound) = (bounded.take(), bound.take());
            if let Some(choice) = &level.choice {
                let case = level_cases.map_or(String::new(), |cases| {
                    format!(", {} AS \"case\"", cases.rank())
                });
                let mut sql = format!(
                    "{label}\nSELECT {}{case}{}\nWHERE {}",
                    Chosen::select(&choice.aliases),
                    chosen.sources_clause(&choice.from),
                    chosen.pins(&choice.where_)
                );
                if let Some(bound) = level_bound {
                    let _ = write!(sql, "\n  AND ({bound})");
                }
                let mut order_by = Vec::new();
                if level_cases.is_some() {
                    order_by.push("\"case\"".to_string());
                }
                if !choice.aliases.is_empty() {
                    order_by.push(order(&choice.aliases)?);
                }
                if !order_by.is_empty() {
                    let _ = write!(sql, "\nORDER BY {}", order_by.join(", "));
                }
                sql.push_str("\nLIMIT 1");
                match fetch(tx, sql).await? {
                    Some(row) => {
                        chosen.read(&choice.aliases, &row)?;
                        if let Some(cases) = level_cases {
                            chosen.keep_brought(cases, read_case(&row)?)?;
                        }
                    }
                    // The kernel found nothing to descend into and blames
                    // the conjunct as a unit.
                    None if chosen.rows.is_empty() => {
                        return Err(PgError::InvalidState(format!(
                            "{} is violated but its diagnosis found no violation",
                            self.name
                        )));
                    }
                    None => break,
                }
            }
            witness = BTreeMap::new();
            for (var, bound) in &level.entry {
                witness.insert(var.clone(), chosen.value(bound)?);
            }
            let mut longest = None;
            for (s, prefix) in level.prefixes.iter().enumerate().rev() {
                let sql = format!(
                    "{label}\nSELECT {}{}\nWHERE {}\nORDER BY {}\nLIMIT 1",
                    Chosen::select(&prefix.aliases),
                    chosen.sources_clause(&prefix.from),
                    chosen.pins(&prefix.where_),
                    if prefix.aliases.is_empty() {
                        "1".to_string()
                    } else {
                        order(&prefix.aliases)?
                    }
                );
                if let Some(row) = fetch(tx, sql).await? {
                    chosen.read(&prefix.aliases, &row)?;
                    longest = Some(s);
                    break;
                }
            }
            // A conjunction that matched whole is blamed as a unit: the
            // kernel reports what was bound on entry.
            if let Some(s) = longest.filter(|s| s + 1 < level.prefixes.len()) {
                for (var, col) in &level.prefixes[s].bound {
                    witness.insert(var.clone(), chosen.value(&Bound::Col(col.clone()))?);
                }
            }
            let killed = longest.map_or(0, |s| s + 1);
            match level.descents.get(&killed) {
                Some(next) => level = next,
                None => {
                    // The chain died at a leaf. When it is a comparison,
                    // its operands are read under the successful prefix
                    // and the pinned rows, the comparison itself kept
                    // out of the selection, as the kernel's leaf reads
                    // them under the bindings it reached.
                    let prefix = longest
                        .map(|s| level.prefixes[s].where_.as_str())
                        .unwrap_or("true");
                    let (compared, branches) = match level.leaves.get(&killed) {
                        Some(Leaf::Compare(leaf)) => (
                            compared_off(tx, &label, &chosen, prefix, leaf).await?,
                            Vec::new(),
                        ),
                        // As the kernel's walk: every branch's figures, or
                        // none, never some.
                        Some(Leaf::Branches(leaves)) => {
                            let mut branches = Vec::with_capacity(leaves.len());
                            for leaf in leaves {
                                match compared_off(tx, &label, &chosen, prefix, leaf).await? {
                                    Some(compared) => branches.push(compared),
                                    None => {
                                        branches.clear();
                                        break;
                                    }
                                }
                            }
                            (None, branches)
                        }
                        None => (None, Vec::new()),
                    };
                    return Ok(Diagnosed {
                        witness: witness
                            .into_iter()
                            .map(|(var, value)| WitnessBinding::new(var, value))
                            .collect(),
                        compared,
                        compared_branches: branches,
                    });
                }
            }
        }
        Ok(Diagnosed {
            witness: witness
                .into_iter()
                .map(|(var, value)| WitnessBinding::new(var, value))
                .collect(),
            ..Diagnosed::default()
        })
    }

    /// Bound the check to the cases a delta could have changed: core
    /// decides the cases, this renders them. A value the SQL cannot
    /// compare widens to the whole invariant, never narrows.
    pub(crate) fn case_filter(
        &self,
        asserted: &[ClaimInstance],
        retracted: &[ClaimInstance],
    ) -> CaseFilter {
        let cases = match self.plan.classify(asserted, retracted) {
            Impact::Untouched => return CaseFilter::Untouched,
            Impact::Unbounded => return CaseFilter::Unbounded,
            Impact::Bounded(cases) => cases,
        };
        let mut rendered: Vec<Case> = Vec::new();
        for case in &cases {
            let shape: BTreeSet<Var> = case.keys().cloned().collect();
            let Some(held) = self.case_holds.get(&shape) else {
                return CaseFilter::Unbounded;
            };
            let mut one = Case {
                held: held.clone(),
                keys: Vec::new(),
                brought: Vec::new(),
            };
            for (var, ev) in case {
                let Some(col) = self.case_cols.get(var) else {
                    return CaseFilter::Unbounded;
                };
                let Some(key) = case_key(ev) else {
                    return CaseFilter::Unbounded;
                };
                let Ok(value) = serde_json::to_value(ev) else {
                    return CaseFilter::Unbounded;
                };
                one.brought.push(Brought {
                    col: col.clone(),
                    value,
                    key,
                });
            }
            one.keys = one
                .held
                .iter()
                .map(|held| held.value(|col| one.key(col).unwrap_or("NULL").to_string()))
                .collect();
            // Core lists each case once. A repeat would only lengthen the
            // SQL: an array entry or a rank arm twice changes no answer.
            rendered.push(one);
        }
        CaseFilter::Bounded(BoundedCases { cases: rendered })
    }
}

/// Renders the kernel's order over a scope's aliases, given the
/// transitions in flight.
type OrderRenderer<'a> = dyn Fn(&[(String, PredicateName)]) -> Result<String, PgError> + 'a;

/// The error query's report columns: which way the first erroring row
/// raised, and what the kernel needs to word it. A sum's report looks
/// inside the sum for the first value it could not take, in the kernel's
/// order, which `order` renders; a lifted probe's report looks inside
/// its scope the same way.
fn error_report(probes: &[Probe], order: &OrderRenderer<'_>) -> Result<String, PgError> {
    let kind = case_over(probes, Column::Kind, order)?;
    let domain = case_over(probes, Column::Domain, order)?;
    let left = case_over(probes, Column::Left, order)?;
    let right = case_over(probes, Column::Right, order)?;
    Ok(format!(
        "{kind} AS \"kind\",\n       {domain} AS \"domain\",\n       {left} AS \"left\",\n       {right} AS \"right\""
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Column {
    Kind,
    Domain,
    Left,
    Right,
}

/// One report column across a scope's probes: the first probe that
/// fires on the row names it, as the kernel meets them.
fn case_over(
    probes: &[Probe],
    column: Column,
    order: &OrderRenderer<'_>,
) -> Result<String, PgError> {
    let mut arms = String::new();
    for e in probes {
        if let Some(v) = report_column(&e.report, column, order)? {
            let _ = write!(arms, " WHEN {} THEN {v}", e.condition);
        }
    }
    Ok(if arms.is_empty() {
        "NULL::text".to_string()
    } else {
        format!("CASE{arms} END")
    })
}

/// One report column for one way of raising, or none when that way has
/// nothing to say in it.
fn report_column(
    report: &ErrorReport,
    column: Column,
    order: &OrderRenderer<'_>,
) -> Result<Option<String>, PgError> {
    Ok(match (report, column) {
        (ErrorReport::SumRange, Column::Kind) => Some("'range'".to_string()),
        (ErrorReport::SumKind, Column::Kind) => Some("'sum_kind'".to_string()),
        (ErrorReport::SumTarget, Column::Kind) => Some("'sum_target'".to_string()),
        (ErrorReport::Compare { .. }, Column::Kind) => Some("'compare'".to_string()),
        (ErrorReport::Value { .. }, Column::Kind) => Some("'value'".to_string()),
        (ErrorReport::Value { index, .. }, Column::Domain) => Some(format!("'{index}'")),
        (ErrorReport::Value { cols, sums, .. }, Column::Left) => {
            let vars: Vec<String> = cols
                .iter()
                .enumerate()
                .map(|(place, col)| {
                    let name = quote_literal(arith::column_var(place).as_str());
                    format!("{name}, {}", tagged_sql(col))
                })
                .collect();
            let sums: Vec<String> = sums
                .iter()
                .map(|sum| {
                    format!(
                        "jsonb_build_object('total', trim_scale({})::text, 'kind', ({}), 'range', ({}))",
                        sum.total, sum.kind, sum.range
                    )
                })
                .collect();
            // PostgreSQL takes at most 100 arguments in a call.
            let gathered = |parts: &[String], build: &str| -> String {
                parts
                    .chunks(50)
                    .map(|part| format!(" || {build}({})", part.join(", ")))
                    .collect()
            };
            Some(format!(
                "(jsonb_build_object('vars', '{{}}'::jsonb{}, 'sums', '[]'::jsonb{}))::text",
                gathered(&vars, "jsonb_build_object"),
                gathered(&sums, "jsonb_build_array")
            ))
        }
        (ErrorReport::Compare { domain, .. }, Column::Domain) => Some(match domain {
            OrderedDomain::Decimal => "'decimal'".to_string(),
            OrderedDomain::Timestamp => "'timestamp'".to_string(),
            OrderedDomain::Date => "'date'".to_string(),
            OrderedDomain::Duration => unreachable!("never rendered"),
        }),
        (ErrorReport::Compare { left, .. }, Column::Left) => Some(format!("({left})::text")),
        (ErrorReport::Compare { right, .. }, Column::Right) => Some(format!("({right})::text")),
        // A lifted scope's column is read on the first inner row where
        // any of its probes fires, from the first that does there.
        (
            ErrorReport::Lifted {
                from,
                where_,
                aliases,
                probes,
            },
            column,
        ) => {
            let inner = case_over(probes, column, order)?;
            if inner == "NULL::text" {
                None
            } else {
                let any = or_all(
                    &probes
                        .iter()
                        .map(|p| p.condition.clone())
                        .collect::<Vec<_>>(),
                );
                Some(format!(
                    "(SELECT {inner} FROM {from} WHERE {} ORDER BY {} LIMIT 1)",
                    and_all(&[where_.clone(), any]),
                    order(aliases)?
                ))
            }
        }
        (ErrorReport::SumRange, Column::Domain | Column::Left | Column::Right)
        | (
            ErrorReport::SumKind | ErrorReport::SumTarget,
            Column::Domain | Column::Left | Column::Right,
        )
        | (ErrorReport::Value { .. }, Column::Right) => None,
    })
}

/// An invariant name can be any string in hand-built IR, so neutralise
/// anything that could break the block comment it sits in. PostgreSQL
/// block comments NEST, so `/*` is as dangerous as `*/`: it would leave
/// the comment open over the rest of the statement.
fn comment_safe(name: &str) -> String {
    name.replace(['\r', '\n'], " ")
        .replace("*/", "* /")
        .replace("/*", "/ *")
}

/// One contiguous run of a programme's invariants, in programme order,
/// checked by one evaluator: a run of compiled invariants is a range
/// into the compiled set, a run of interpreted ones a range into the
/// programme's invariants. The runs cover the programme in order, so an
/// execution that walks them names the first violation the kernel would.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Run {
    Compiled(std::ops::Range<usize>),
    Interpreted(std::ops::Range<usize>),
}

/// What compiling a programme's invariants one by one yields: the ones
/// that compile, in programme order, the refusals for the rest, and the
/// runs that say which evaluator checks which, in order.
#[derive(Debug)]
pub(crate) struct Compilation {
    pub(crate) compiled: CompiledInvariantSet,
    pub(crate) refusals: Vec<CompileRefusal>,
    pub(crate) runs: Vec<Run>,
}

/// Compile each invariant of a validated programme that the fragment
/// holds, and say which evaluator checks each, in programme order.
pub(crate) fn compile_each(
    program: &ValidatedProgram<'_>,
    unique_keys: &UniqueKeys,
) -> Compilation {
    let program = program.as_program();
    let decls: BTreeMap<&str, &PredicateDecl> = program
        .predicates
        .iter()
        .map(|p| (p.name.as_str(), p))
        .collect();
    let defs: BTreeMap<&str, &Definition> = program
        .definitions
        .iter()
        .map(|d| (d.name.as_str(), d))
        .collect();
    let mut compiled = Vec::new();
    let mut refusals = Vec::new();
    let mut runs: Vec<Run> = Vec::new();
    for (index, inv) in program.invariants.iter().enumerate() {
        match compile_invariant(inv, &decls, &defs, unique_keys, &program.definitions) {
            Ok(c) => {
                let at = compiled.len();
                compiled.push(c);
                match runs.last_mut() {
                    Some(Run::Compiled(range)) => range.end = at + 1,
                    _ => runs.push(Run::Compiled(at..at + 1)),
                }
            }
            Err(reason) => {
                refusals.push(CompileRefusal {
                    invariant: inv.name.clone(),
                    reason,
                });
                match runs.last_mut() {
                    Some(Run::Interpreted(range)) => range.end = index + 1,
                    _ => runs.push(Run::Interpreted(index..index + 1)),
                }
            }
        }
    }
    Compilation {
        compiled: CompiledInvariantSet {
            invariants: compiled,
        },
        refusals,
        runs,
    }
}

/// Compile every invariant of a validated programme, or report every
/// refusal: nothing compiles unless everything does. What the
/// differentials ask of a whole-in-fragment programme.
#[cfg_attr(not(test), expect(dead_code, reason = "only the differentials use it"))]
pub(crate) fn compile_invariants(
    program: &ValidatedProgram<'_>,
) -> Result<CompiledInvariantSet, Vec<CompileRefusal>> {
    let compilation = compile_each(program, &UniqueKeys::of(program.as_program()));
    if compilation.refusals.is_empty() {
        Ok(compilation.compiled)
    } else {
        Err(compilation.refusals)
    }
}

/// What a variable stands for while a scope renders: a column of a
/// joined claim, or, inside a definition body, the literal or the computed
/// value a call bound its parameter to.
#[derive(Debug, Clone)]
enum Bound {
    Col(ColRef),
    Lit(Value),
    /// Only in a live view: a compiled check reports a figure's inputs to
    /// the kernel as stored values.
    Computed(arith::Computed),
}

fn matched_on_a_computed_argument() -> CompileReason {
    CompileReason::Construct {
        construct: "a claim matched on a figure's computed argument",
    }
}

impl Bound {
    fn column(&self) -> Option<&ColRef> {
        match self {
            Bound::Lit(_) | Bound::Computed(_) => None,
            Bound::Col(col) => Some(col),
        }
    }

    fn digest(&self) -> Result<String, CompileReason> {
        Ok(match self {
            Bound::Lit(v) => format!("morpholog.claim_digest({})", literal_key(v)?),
            Bound::Col(col) => seek_sql(col),
            Bound::Computed(_) => return Err(matched_on_a_computed_argument()),
        })
    }
}

type Env = BTreeMap<Var, Bound>;

/// The columns an environment binds: a caller's environment holds
/// nothing else, since a call exports only the columns its body bound.
fn columns(env: &Env) -> BTreeMap<Var, ColRef> {
    env.iter()
        .filter_map(|(v, b)| match b {
            Bound::Col(col) => Some((v.clone(), col.clone())),
            Bound::Lit(_) | Bound::Computed(_) => None,
        })
        .collect()
}

impl<'a> Ctx<'a> {
    /// A rendering context at the top of a body: outside any sum or
    /// consequent, nothing pending.
    fn fresh(
        decls: &'a BTreeMap<&'a str, &'a PredicateDecl>,
        defs: &'a BTreeMap<&'a str, &'a Definition>,
        unique_keys: &'a UniqueKeys,
    ) -> Self {
        Ctx {
            decls,
            defs,
            unique_keys,
            in_sum: false,
            in_consequent: None,
            in_domain: false,
            live: false,
            materialise: false,
            in_truth_test: false,
            counter: 0,
            required: BTreeSet::new(),
            keyed: KeyedRows::new(),
            ties: Vec::new(),
            pending: Vec::new(),
            numbers: Vec::new(),
            read_where: None,
            values: Vec::new(),
            kernel_names_errors: false,
        }
    }

    /// Render under a branch read only where `read` holds.
    fn read_only_where<T>(&mut self, read: String, render: impl FnOnce(&mut Self) -> T) -> T {
        let within = self.read_where.take();
        self.read_where = Some(match &within {
            Some(outer) => format!("{outer} AND {read}"),
            None => read,
        });
        let rendered = render(self);
        self.read_where = within;
        rendered
    }

    /// `rows`, a conjunction, and that the branch it is in is read.
    fn where_read(&self, rows: String) -> String {
        match &self.read_where {
            Some(read) => format!("{rows} AND {read}"),
            None => rows,
        }
    }

    /// Whether this renders in a consequent and the column is of a row its
    /// antecedent matched.
    fn antecedent_matched(&self, col: &ColRef) -> bool {
        self.in_consequent
            .as_ref()
            .is_some_and(|aliases| aliases.contains(&col.alias))
    }
}

/// The prefix of the pseudo-predicate a synthetic table stands under: a
/// name no declaration can carry, so its columns register no index need.
pub(super) const CALL_TABLE_PREFIX: &str = "_call:";

struct Ctx<'a> {
    decls: &'a BTreeMap<&'a str, &'a PredicateDecl>,
    defs: &'a BTreeMap<&'a str, &'a Definition>,
    /// The keys a claim may be sought by whole. A live view has none.
    unique_keys: &'a UniqueKeys,
    /// Rendering a sum's body, where a call's internal multiplicity
    /// would count.
    in_sum: bool,
    /// Rendering the rule's own consequent, the one place an `or`
    /// compiles: a disjunction there is a truth test over bindings
    /// already made. Holds the aliases of the rows the antecedent matched.
    /// Cleared under `not`, `exists`, a sum and a nested implication.
    in_consequent: Option<BTreeSet<String>>,
    /// Rendering a live derived view's domain, whose matches the view
    /// keeps once per distinct key: a call there that binds, with an
    /// `or` body, renders as the distinct projection of its branches, as
    /// under a sum.
    in_domain: bool,
    /// Rendering a live derived view, not an invariant's check. A sum's
    /// target may then be arithmetic over its body's bound decimals,
    /// computed per row: the checks decide admission, and keep refusing
    /// it. A stored number is read as [`number_sql`] says. A defined call
    /// that binds under a sum may render as the distinct projection of its
    /// body's branches, since a view reports no witness; an invariant's
    /// diagnosis reads claim aliases, so there it stays refused.
    live: bool,
    /// Rendering a live view's value as a whole, where an exact value is
    /// kept as the decimal that holds it, or the row names its failure.
    /// Cleared inside a comparison and for a sum inside arithmetic.
    materialise: bool,
    /// Rendering where only whether the body holds is read, never how many
    /// ways: a fully bound call under a sum, the test of an `if`, and in a
    /// live view its domain, whose keys are each kept once, and whatever
    /// sits under `not`, `exists` or `implies`. An `or` there is a truth
    /// test too, and a sum may close a scope inside it, since its probes
    /// lift into a correlated scope of their own. Cleared again inside a
    /// sum's body, where multiplicity counts: a raw `or` there would count
    /// a witness once per holding branch, which a truth test does not
    /// reproduce.
    in_truth_test: bool,
    counter: usize,
    /// Every (predicate, positions) the SQL seeks on, collected where the
    /// seek is emitted: the index specification.
    required: BTreeSet<(PredicateName, Vec<usize>)>,
    keyed: KeyedRows,
    /// Where a sum's rows are found by a row outside it, as written.
    ties: Vec<Tie>,
    /// What a comparison's operands rendered, in the kernel's order of
    /// evaluation: the comparison collects it into its own rendering.
    pending: Vec<Pending>,
    /// The tests of the stored numbers a live view's arithmetic has read
    /// and not yet been held to.
    numbers: Vec<String>,
    /// In a live view, under a branch of an `if` or a lookup's default:
    /// when that branch is the one read. A `CASE` does not hold back the
    /// aggregates its branches read, so each ranges over no rows where its
    /// branch is not read.
    read_where: Option<String>,
    /// The computed values whose errors a `value` report names, by index.
    values: Vec<ValueExpr>,
    /// See [`CompiledInvariant::kernel_names_errors`].
    kernel_names_errors: bool,
}

/// A part of a comparison's operands its rendering must carry: a sum with
/// its own probes, a sum reported through the value it sits in, which
/// keeps only its lateral, or a computed value's probe.
enum Pending {
    Sum(RenderedSum),
    Covered(String),
    Value(Probe),
}

/// A sum inside a computed value: where its total, its range test and its
/// kind test are read, for the kernel to evaluate the value over.
#[derive(Debug, Clone)]
struct SumPart {
    lateral: String,
    total: String,
    kind: String,
    range: String,
}

/// One sum, computed once per row of the scope it sits in as a LATERAL
/// item, with the representability test of its total and the test for a
/// value it could not take.
struct RenderedSum {
    lateral: String,
    /// The ways the body can raise, lifted into one scope of the
    /// enclosing row. The kernel evaluates the whole body before it sums,
    /// so these come before the target's kind and the total's range.
    body: Vec<Probe>,
    range_error: String,
    kind_error: String,
    /// What `kind_error` reports: a target of another kind, or a row
    /// whose computed target the kernel cannot evaluate.
    kind_report: ErrorReport,
    /// Whether the sum can meet a value other than a decimal: a literal
    /// target cannot.
    can_meet_foreign: bool,
}

/// One way a scope can raise: the condition that holds on the row the
/// kernel would raise on, and what to report when it is the first such
/// row.
#[derive(Debug, Clone)]
struct Probe {
    condition: String,
    report: ErrorReport,
}

#[derive(Debug, Clone)]
enum ErrorReport {
    /// A sum's total no decimal can hold.
    SumRange,
    /// A sum met a value other than a decimal, which the kernel decides.
    SumKind,
    /// A row of a sum whose computed target the kernel cannot evaluate:
    /// a zero divisor, a figure no decimal holds, an operand of another
    /// kind. Only a live view renders such a target.
    SumTarget,
    /// Two operands the kernel cannot order: the tagged values, as jsonb
    /// expressions, for the kernel to judge.
    Compare {
        domain: OrderedDomain,
        left: String,
        right: String,
    },
    /// A computed value the kernel cannot evaluate on the row: the
    /// expression by index, and the bindings and sum results it reads,
    /// for the kernel to evaluate and name the error.
    Value {
        index: usize,
        cols: Vec<ColRef>,
        sums: Vec<SumPart>,
    },
    /// A scope the kernel evaluates whole for each row of the enclosing
    /// one, with its probes in the kernel's order. The report is read from
    /// the first inner row, in the kernel's order, where any of them
    /// raises, and names the first that does there.
    Lifted {
        from: String,
        where_: String,
        aliases: Vec<(String, PredicateName)>,
        probes: Vec<Probe>,
    },
}

/// A scope's rendering: its joins, the LATERAL items its sums are
/// computed in, every conjunct, the scopes in it the kernel could raise
/// in, and its bindings.
#[derive(Default)]
struct Rendered {
    from: Vec<(String, PredicateName, String)>, // (alias, predicate, from item)
    laterals: Vec<String>,
    where_: Vec<String>,
    /// The scopes the kernel could raise in, in its evaluation order,
    /// each relative to this rendering: a prefix names only what this
    /// rendering joined and filtered before the raising expression.
    probes: Vec<ScopeDraft>,
    env: Env,
    /// A comparison consumed a sum. Nothing may follow it in its scope
    /// and it cannot sit under a nested scope: the sum fragment's
    /// boundary, until a forcing example moves it.
    closes_scope: bool,
    /// An `or` ended this scope: it exported no binding. In a rule's check
    /// nothing may follow it in the scope and a call through it may bind
    /// no parameter; in a live view only a name in `hidden` stops either.
    disjoins: bool,
    /// The names that `or` binds in every branch. The kernel goes on with
    /// each branch's value; the SQL test keeps them inside, so nothing
    /// that follows may read one. A name only some branches bind the
    /// checker lets nobody read.
    hidden: BTreeSet<Var>,
    /// How many `from` items and conjuncts each conjunct of a
    /// conjunction had contributed by its end, so a later reader can
    /// take the prefix through the conjunct that bound a variable.
    stages: Vec<(usize, usize)>,
}

impl Rendered {
    fn has_errors(&self) -> bool {
        !self.probes.is_empty()
    }

    fn conjunction(&self) -> String {
        joined(&self.where_)
    }

    /// `EXISTS`-shaped rendering of this match, usable inside a WHERE:
    /// one `EXISTS` for each group of claims that no condition connects.
    /// In one `EXISTS` PostgreSQL may pair every row of one group with
    /// every row of another before it finds a match. A condition on no
    /// claim here stands beside them, and null is no match there either.
    fn exists_sql(&self) -> String {
        if self.from.is_empty() && self.laterals.is_empty() {
            return format!("({})", self.conjunction());
        }
        let groups = self.unconnected_groups();
        if groups.len() < 2 {
            return format!(
                "EXISTS (SELECT 1 FROM {} WHERE {})",
                from_list(self),
                self.conjunction()
            );
        }
        let mut parts: Vec<String> = self
            .where_
            .iter()
            .filter(|w| self.first_alias_in(w).is_none())
            .map(|w| format!("({w}) IS TRUE"))
            .collect();
        for group in groups {
            let part = Rendered {
                from: group.iter().map(|&i| self.from[i].clone()).collect(),
                where_: self
                    .where_
                    .iter()
                    .filter(|w| self.first_alias_in(w).is_some_and(|i| group.contains(&i)))
                    .cloned()
                    .collect(),
                ..Rendered::default()
            };
            parts.push(format!(
                "EXISTS (SELECT 1 FROM {} WHERE {})",
                from_list(&part),
                part.conjunction()
            ));
        }
        format!("({})", parts.join(" AND "))
    }

    /// The claims of `from` in groups no condition or lateral item
    /// connects, each in its `from` order. Empty with a sum, whose lateral
    /// reads the whole scope. A mention is found in the text, so a
    /// literal that looks like an alias can only join two groups.
    fn unconnected_groups(&self) -> Vec<Vec<usize>> {
        if !self.laterals.is_empty() {
            return Vec::new();
        }
        let mut group: Vec<usize> = (0..self.from.len()).collect();
        let mut join = |named: Vec<usize>| {
            if let Some((&first, rest)) = named.split_first() {
                for &other in rest {
                    let (keep, gone) = (group[first], group[other]);
                    for g in &mut group {
                        if *g == gone {
                            *g = keep;
                        }
                    }
                }
            }
        };
        for (i, (_, _, item)) in self.from.iter().enumerate() {
            join(std::iter::once(i).chain(self.aliases_in(item)).collect());
        }
        for w in &self.where_ {
            join(self.aliases_in(w));
        }
        let mut ids = group.clone();
        ids.sort_unstable();
        ids.dedup();
        ids.into_iter()
            .map(|id| (0..self.from.len()).filter(|&i| group[i] == id).collect())
            .collect()
    }

    /// The `from` positions whose alias `text` names.
    fn aliases_in(&self, text: &str) -> Vec<usize> {
        let names = |alias: &str| {
            let qualified = format!("{alias}.");
            text.match_indices(&qualified).any(|(at, _)| {
                !text[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            })
        };
        (0..self.from.len())
            .filter(|&i| names(&self.from[i].0))
            .collect()
    }

    fn first_alias_in(&self, text: &str) -> Option<usize> {
        self.aliases_in(text).first().copied()
    }

    fn aliases(&self) -> Vec<(String, PredicateName)> {
        self.from
            .iter()
            .map(|(alias, predicate, _)| (alias.clone(), predicate.clone()))
            .collect()
    }
}

/// Conjuncts joined as a prefix, or `true` when there are none.
fn joined(parts: &[String]) -> String {
    if parts.is_empty() {
        "true".to_string()
    } else {
        parts.join(" AND ")
    }
}

/// A scope the kernel could raise in, relative to the rendering that
/// holds it: the prefix that reaches the raising expressions, and their
/// probes in the kernel's order.
#[derive(Debug, Clone, Default)]
struct ScopeDraft {
    from: Vec<(String, PredicateName, String)>,
    laterals: Vec<String>,
    where_: Vec<String>,
    probes: Vec<Probe>,
}

impl ScopeDraft {
    /// The enclosing rendering's prefix comes before this scope's own.
    fn prepend(&mut self, prefix: &Rendered) {
        let mut from = prefix.from.clone();
        from.append(&mut self.from);
        self.from = from;
        let mut laterals = prefix.laterals.clone();
        laterals.append(&mut self.laterals);
        self.laterals = laterals;
        let mut where_ = prefix.where_.clone();
        where_.append(&mut self.where_);
        self.where_ = where_;
    }

    fn sources(&self) -> String {
        self.from
            .iter()
            .map(|(_, _, f)| f.as_str())
            .chain(self.laterals.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn aliases(&self) -> Vec<(String, PredicateName)> {
        self.from
            .iter()
            .map(|(alias, predicate, _)| (alias.clone(), predicate.clone()))
            .collect()
    }

    /// Any of this scope's ways of raising.
    fn any(&self) -> String {
        or_all(
            &self
                .probes
                .iter()
                .map(|p| p.condition.clone())
                .collect::<Vec<_>>(),
        )
    }

    /// The scope as the error query asks it, once its prefix is whole.
    fn anchored(&self) -> ProbeScope {
        ProbeScope {
            from: self.sources(),
            where_: and_all(&[joined(&self.where_), self.any()]),
            probes: self.probes.clone(),
            aliases: self.aliases(),
        }
    }
}

/// The scopes of a proposition the kernel evaluates whole for each row
/// of the enclosing scope, collapsed into one scope of the enclosing
/// row. A filter-only inner scope is read on the row itself; one with
/// joins is asked as a correlated `EXISTS`, and its report from the
/// first inner row that raises, in the kernel's order. The result has no
/// prefix of its own: the enclosing rendering supplies it.
fn lift(drafts: &[ScopeDraft]) -> ScopeDraft {
    let mut lifted = ScopeDraft::default();
    for d in drafts {
        if d.from.is_empty() {
            lifted.laterals.extend(d.laterals.iter().cloned());
            for p in &d.probes {
                lifted.probes.push(Probe {
                    condition: and_all(&[joined(&d.where_), p.condition.clone()]),
                    report: p.report.clone(),
                });
            }
        } else {
            // One probe for the whole inner scope: the kernel meets its
            // rows in order and every way of raising on each, so the
            // first row where any raises names the first that does.
            let from = d.sources();
            let where_ = joined(&d.where_);
            lifted.probes.push(Probe {
                condition: format!(
                    "EXISTS (SELECT 1 FROM {from} WHERE {})",
                    and_all(&[where_.clone(), d.any()])
                ),
                report: ErrorReport::Lifted {
                    from,
                    where_,
                    aliases: d.aliases(),
                    probes: d.probes.clone(),
                },
            });
        }
    }
    lifted
}

/// The scopes of a nested proposition, lifted into one scope of the
/// enclosing row; none when nothing inside can raise.
fn lifted_scopes(drafts: &[ScopeDraft]) -> Vec<ScopeDraft> {
    if drafts.is_empty() {
        Vec::new()
    } else {
        vec![lift(drafts)]
    }
}

/// A scope's conjuncts with the ways of raising folded in at the stage
/// each arises, ending in `final_`: the WHERE items of a violation
/// query. Past the prefix a scope shares with the conjunction, a row
/// violates where that scope raises, or where the next conjunct holds
/// and the rest violates. The conjuncts before the first raising stage
/// stay separate items.
fn violated(r: &Rendered, final_: String) -> Vec<String> {
    let n = r.where_.len();
    let stage = |k: usize| -> Vec<String> {
        r.probes
            .iter()
            .filter(|d| d.where_.len() == k)
            .flat_map(|d| d.probes.iter().map(|p| p.condition.clone()))
            .collect()
    };
    let first = r.probes.iter().map(|d| d.where_.len()).min().unwrap_or(n);
    let mut rest = final_;
    for k in (first..=n).rev() {
        let conds = stage(k);
        if !conds.is_empty() {
            rest = or_all(&[or_all(&conds), rest]);
        }
        if k > first {
            rest = and_all(&[r.where_[k - 1].clone(), rest]);
        }
    }
    let mut items: Vec<String> = r.where_[..first].to_vec();
    if rest != "true" {
        items.push(rest);
    }
    items
}

/// The typed refusal for a raising scope where the fragment has no place
/// for one: a sum's, unless a comparison itself can raise.
fn shape_refusal(r: &Rendered, sum: &'static str, comparison: &'static str) -> CompileReason {
    fn compares(p: &Probe) -> bool {
        match &p.report {
            ErrorReport::Compare { .. } | ErrorReport::Value { .. } => true,
            ErrorReport::Lifted { probes, .. } => probes.iter().any(compares),
            ErrorReport::SumRange | ErrorReport::SumKind | ErrorReport::SumTarget => false,
        }
    }
    if r.probes.iter().flat_map(|d| d.probes.iter()).any(compares) {
        CompileReason::ComparisonShape { detail: comparison }
    } else {
        CompileReason::SumShape { detail: sum }
    }
}

/// Conjunction without the `true` an absent part contributes; `false`
/// outright when any part is.
fn and_all(parts: &[String]) -> String {
    if parts.iter().any(|p| p == "false") {
        return "false".to_string();
    }
    let live: Vec<&str> = parts
        .iter()
        .map(String::as_str)
        .filter(|p| *p != "true")
        .collect();
    match live.len() {
        0 => "true".to_string(),
        1 => live[0].to_string(),
        _ => format!("({})", live.join(" AND ")),
    }
}

/// Disjunction without the `false` an absent part contributes; `true`
/// outright when any part is.
fn or_all(parts: &[String]) -> String {
    if parts.iter().any(|p| p == "true") {
        return "true".to_string();
    }
    let live: Vec<&str> = parts
        .iter()
        .map(String::as_str)
        .filter(|p| *p != "false")
        .collect();
    match live.len() {
        0 => "false".to_string(),
        1 => live[0].to_string(),
        _ => format!("({})", live.join(" OR ")),
    }
}

/// True when the total is NOT a representable decimal. It is representable
/// iff, normalised, its scale is at most 28 and its coefficient fits 96
/// bits, the kernel's own test. Data, never a thrown error, so the
/// planner's evaluation order cannot change what the query reports.
fn range_error_sql(total: &str) -> String {
    format!(
        "NOT (min_scale({total}) <= 28 AND abs({total}) * power(10::numeric, min_scale({total})) < 79228162514264337593543950336::numeric)"
    )
}

fn compile_invariant(
    inv: &Invariant,
    decls: &BTreeMap<&str, &PredicateDecl>,
    defs: &BTreeMap<&str, &Definition>,
    unique_keys: &UniqueKeys,
    definitions: &[Definition],
) -> Result<CompiledInvariant, CompileReason> {
    // The SQL is of the form the plan's cases are of, so each has a column.
    let plan = ImpactPlan::with_definitions(inv, definitions);
    // A rule whose every change is checked whole gains nothing from a query
    // for each arm, so its `or` is refused as it is written.
    let bodies = match plan.bounding() {
        Bounding::Bound | Bounding::Whole(Widening::NoCaseVariable(_)) => {
            plan.arms(inv, definitions)
        }
        Bounding::Whole(_) => vec![plan.body(inv).clone()],
    };
    let mut arms = Vec::with_capacity(bodies.len());
    for body in &bodies {
        arms.push(compile_body(inv, body, &plan, decls, defs, unique_keys)?);
    }
    let mut first = arms.remove(0);
    for arm in &arms {
        for (all, more) in [
            (&mut first.required_indexes, &arm.required_indexes),
            (&mut first.case_indexes, &arm.case_indexes),
        ] {
            all.extend(more.iter().cloned());
            all.sort();
            all.dedup();
        }
    }
    first.other_arms = arms;
    Ok(first)
}

/// One form of an invariant's body, checked over the cases of `plan`.
fn compile_body(
    inv: &Invariant,
    body: &Prop,
    plan: &ImpactPlan,
    decls: &BTreeMap<&str, &PredicateDecl>,
    defs: &BTreeMap<&str, &Definition>,
    unique_keys: &UniqueKeys,
) -> Result<CompiledInvariant, CompileReason> {
    let mut ctx = Ctx::fresh(decls, defs, unique_keys);

    let (select_from_where, order_limit, error, case_cols, diagnosis) = match body {
        Prop::Implies { left, right } => compile_denial(left, right, &mut ctx)?,
        Prop::Forall {
            binding: _,
            source,
            body,
        } => compile_denial(source, body, &mut ctx)?,
        // Top-level Not: violated iff the inner matches. The inner's
        // bindings bound the cases, but the kernel reports no witness here,
        // so neither does the check.
        Prop::Not(inner) => {
            let r = render_prop(inner.inside_exists(), Env::new(), &mut ctx)?;
            if r.from.is_empty() {
                generic_denial(body, &mut ctx)?
            } else {
                (
                    format!(
                        "SELECT 1 AS \"w\"\nFROM {}\nWHERE {}",
                        from_list(&r),
                        violated(&r, "true".to_string()).join("\n  AND ")
                    ),
                    format!("\nORDER BY {}\nLIMIT 1", violation_order(&r)),
                    r.probes.iter().map(ScopeDraft::anchored).collect(),
                    columns(&r.env),
                    None,
                )
            }
        }
        other @ (Prop::Claim { .. }
        | Prop::Defined { .. }
        | Prop::Exists { .. }
        | Prop::And(_)
        | Prop::Or(_)
        | Prop::Pre(_)
        | Prop::Xor(..)
        | Prop::Eq(..)
        | Prop::Neq(..)
        | Prop::Compare { .. }
        | Prop::In(..)) => generic_denial(other, &mut ctx)?,
    };

    let extremes = if let Prop::Implies { left, right }
    | Prop::Forall {
        source: left,
        body: right,
        ..
    } = body
    {
        Extremes::of(left, right, &case_cols, &mut ctx)?
    } else {
        None
    };
    // The kernel finishes a nested rule for one match of the outer left side
    // before the next. Written out, each scope is asked over all of them.
    let nested_scopes = *body != inv.body && error.len() > 1;
    // The case-bound check seeks on the case's columns. Without their
    // indexes it walks the predicate and takes the very lock the bound
    // exists to avoid.
    let case_holds: BTreeMap<BTreeSet<Var>, Vec<Held>> = plan
        .case_shapes()
        .into_iter()
        .map(|vars| {
            let cols: Vec<&ColRef> = vars.iter().filter_map(|v| case_cols.get(v)).collect();
            let held = keys::hold(&cols, &ctx.keyed, unique_keys);
            (vars, held)
        })
        .collect();
    let case_indexes: BTreeSet<IndexSpec> = case_holds
        .values()
        .flatten()
        .filter_map(|held| match held {
            Held::Sought(cols) => Some(IndexSpec::over(
                cols.first()?.predicate.clone(),
                cols.iter().map(|col| col.position).collect(),
            )),
            Held::Compared(_) => None,
        })
        .collect();
    let required_indexes = ctx
        .required
        .iter()
        .map(|(predicate, positions)| IndexSpec::over(predicate.clone(), positions.clone()))
        .collect();
    Ok(CompiledInvariant {
        name: inv.name.clone(),
        version: inv.version,
        plan: plan.clone(),
        case_cols,
        case_holds,
        sql_select_from_where: Query::cut(&select_from_where, &ctx.ties),
        sql_order_limit: Query::cut(&order_limit, &ctx.ties),
        extremes,
        probe_scopes: error,
        diagnosis,
        values: ctx.values,
        kernel_names_errors: ctx.kernel_names_errors || nested_scopes,
        other_arms: Vec::new(),
        required_indexes,
        case_indexes: case_indexes.into_iter().collect(),
    })
}

/// The dominant shape: `antecedent implies consequent`. Violation = an
/// antecedent match with no consequent match.
type Denial = (
    String,
    String,
    Vec<ProbeScope>,
    BTreeMap<Var, ColRef>,
    Option<Level>,
);

fn compile_denial(left: &Prop, right: &Prop, ctx: &mut Ctx<'_>) -> Result<Denial, CompileReason> {
    let ant = render_prop(left, Env::new(), ctx)?;
    if ant.from.is_empty() {
        // Filter-only antecedent: nothing to witness, so use the generic
        // denial.
        return generic_denial_implies(left, right, ctx);
    }
    let cons = in_consequent(ctx, &ant.env, |ctx| {
        render_prop(right, ant.env.clone(), ctx)
    })?;
    if cons.closes_scope && !cons.from.is_empty() {
        return Err(CompileReason::SumShape {
            detail: "sum beside claim patterns in a consequent",
        });
    }
    // The kernel evaluates the whole consequent for each antecedent
    // match, so its scopes collapse into one scope of the antecedent
    // row, after the antecedent's own.
    let mut lifted = lift(&cons.probes);
    // The truth query already lists the antecedent's LATERAL items; the
    // consequent's own join it once more.
    let consequent_laterals = lifted.laterals.clone();
    lifted.prepend(&ant);
    let not_cons = if !cons.from.is_empty() {
        format!("NOT {}", cons.exists_sql())
    } else if cons.has_errors() {
        format!("NOT {}", and_all(&cons.where_))
    } else {
        format!("NOT ({})", cons.conjunction())
    };
    let mut scope = Rendered {
        from: ant.from.clone(),
        laterals: ant.laterals.clone(),
        where_: ant.where_.clone(),
        probes: ant.probes.clone(),
        ..Rendered::default()
    };
    scope.laterals.extend(consequent_laterals);
    if !lifted.probes.is_empty() {
        scope.probes.push(lifted);
    }
    let entry = columns(&ant.env)
        .into_iter()
        .map(|(v, c)| (v, Bound::Col(c)))
        .collect();
    let from = from_list(&scope);
    let tests = violated(&scope, not_cons);
    let where_ = tests.join("\n  AND ");
    let by_group = once_a_group(&ant, &scope, &tests, ctx);
    let error = scope.probes.iter().map(ScopeDraft::anchored).collect();
    let choice = Choice {
        from: from.clone(),
        where_: where_.clone(),
        aliases: ant.aliases(),
    };
    let diagnosis = in_consequent(ctx, &ant.env, |ctx| {
        diagnostic_level(
            &conjuncts_of(right),
            ant.env.clone(),
            entry,
            Some(choice),
            ctx,
        )
    })?;
    let (select_from_where, order_limit) = by_group.unwrap_or_else(|| {
        (
            format!("SELECT 1 AS \"w\"\nFROM {from}\nWHERE {where_}"),
            format!("\nORDER BY {}\nLIMIT 1", violation_order(&ant)),
        )
    });
    Ok((
        select_from_where,
        order_limit,
        error,
        columns(&ant.env),
        Some(diagnosis),
    ))
}

/// The violation query of a rule that sums for every claim of a group,
/// such as `Line(g, _, _) implies sum(q | Line(g, _, q)) <= 100`, with the
/// sum worked out once a group and not once a claim. The case filter goes
/// between the two halves, on the claims themselves.
///
/// One claim can stand for its group only where the rest of the query
/// reads nothing of it but the group's columns, so that is read off the
/// query. A figure is no such column: `7` and `7.0` are one key.
fn once_a_group(
    ant: &Rendered,
    scope: &Rendered,
    tests: &[String],
    ctx: &Ctx<'_>,
) -> Option<(String, String)> {
    let [(alias, predicate, from)] = ant.from.as_slice() else {
        return None;
    };
    let (matched, rest) = tests.split_at_checked(ant.where_.len())?;
    if !ant.laterals.is_empty()
        || scope.laterals.is_empty()
        || matched != ant.where_
        || rest.is_empty()
    {
        return None;
    }
    let rest = format!(
        ") {alias}, {}\nWHERE {}",
        scope.laterals.join(", "),
        rest.join("\n  AND ")
    );
    let decl = ctx.decls.get(predicate.as_str())?;
    let mut positions = BTreeSet::new();
    for read in rest.split(&format!("{alias}.")).skip(1) {
        let digits = read.strip_prefix("arguments -> ")?;
        let end = digits.find(|c: char| !c.is_ascii_digit())?;
        positions.insert(digits[..end].parse::<usize>().ok()?);
    }
    let groups = positions.iter().all(|position| {
        decl.args.get(*position).is_some_and(|arg| {
            matches!(
                arg.kind,
                PredicateArgKind::Subject | PredicateArgKind::Date | PredicateArgKind::Bool
            )
        })
    });
    let given = |position| positions.contains(&position).then_some(());
    let one_claim = ctx.unique_keys.given(predicate, given).next().is_some();
    if positions.is_empty() || !groups || one_claim {
        return None;
    }
    let keys: Vec<String> = positions
        .iter()
        .map(|position| seek_expression(&format!("{alias}."), *position))
        .collect();
    Some((
        format!(
            "SELECT 1 AS \"w\"\nFROM (SELECT DISTINCT ON ({}) {alias}.arguments\nFROM {from}\nWHERE {}",
            keys.join(", "),
            ant.where_.join("\n  AND ")
        ),
        format!("{rest}\nLIMIT 1"),
    ))
}

/// Any other top-level shape: the invariant holds iff the body matches at
/// all, so violation is bare non-existence. The kernel still diagnoses the
/// body, from no binding at all.
fn generic_denial(body: &Prop, ctx: &mut Ctx<'_>) -> Result<Denial, CompileReason> {
    let r = render_prop(body, Env::new(), ctx)?;
    let diagnosis = diagnostic_level(&conjuncts_of(body), Env::new(), Vec::new(), None, ctx)?;
    if !r.has_errors() {
        return Ok((
            format!("SELECT 1 AS \"w\"\nWHERE NOT {}", r.exists_sql()),
            String::new(),
            Vec::new(),
            BTreeMap::new(),
            Some(diagnosis),
        ));
    }
    // The kernel evaluates every binding of every scope, so an error
    // anywhere dominates; otherwise the body must match somewhere.
    let raises = or_all(
        &r.probes
            .iter()
            .map(|d| {
                let condition = and_all(&[joined(&d.where_), d.any()]);
                if d.from.is_empty() && d.laterals.is_empty() {
                    format!("({condition})")
                } else {
                    format!("EXISTS (SELECT 1 FROM {} WHERE {condition})", d.sources())
                }
            })
            .collect::<Vec<_>>(),
    );
    let holds = if r.from.is_empty() && r.laterals.is_empty() {
        format!("({})", and_all(&r.where_))
    } else {
        format!(
            "EXISTS (SELECT 1 FROM {} WHERE {})",
            from_list(&r),
            and_all(&r.where_)
        )
    };
    Ok((
        format!("SELECT 1 AS \"w\"\nWHERE {raises} OR NOT {holds}"),
        String::new(),
        r.probes.iter().map(ScopeDraft::anchored).collect(),
        BTreeMap::new(),
        Some(diagnosis),
    ))
}

fn generic_denial_implies(
    left: &Prop,
    right: &Prop,
    ctx: &mut Ctx<'_>,
) -> Result<Denial, CompileReason> {
    let l = render_prop(left, Env::new(), ctx)?;
    let r = in_consequent(ctx, &l.env, |ctx| render_prop(right, l.env.clone(), ctx))?;
    if l.closes_scope || r.closes_scope {
        return Err(CompileReason::SumShape {
            detail: "sum in a filter-only implication",
        });
    }
    let not_r = if r.from.is_empty() {
        format!("NOT ({})", r.conjunction())
    } else {
        format!("NOT {}", r.exists_sql())
    };
    let mut lifted = lift(&r.probes);
    let consequent_laterals = lifted.laterals.clone();
    lifted.prepend(&l);
    let mut scope = Rendered {
        laterals: l.laterals.clone(),
        where_: l.where_.clone(),
        probes: l.probes.clone(),
        ..Rendered::default()
    };
    scope.laterals.extend(consequent_laterals);
    if !lifted.probes.is_empty() {
        scope.probes.push(lifted);
    }
    let error = scope.probes.iter().map(ScopeDraft::anchored).collect();
    let items = violated(&scope, not_r.clone());
    let mut chosen_where = l.where_.clone();
    chosen_where.push(not_r);
    let choice = Choice {
        from: from_list(&l),
        where_: joined(&chosen_where),
        aliases: Vec::new(),
    };
    let entry = l.env.iter().map(|(v, b)| (v.clone(), b.clone())).collect();
    let diagnosis = in_consequent(ctx, &l.env, |ctx| {
        diagnostic_level(
            &conjuncts_of(right),
            l.env.clone(),
            entry,
            Some(choice),
            ctx,
        )
    })?;
    let where_ = if scope.laterals.is_empty() {
        format!("({})", items.join(" AND "))
    } else {
        format!(
            "EXISTS (SELECT 1 FROM {} WHERE {})",
            from_list(&scope),
            items.join(" AND ")
        )
    };
    Ok((
        format!("SELECT 1 AS \"w\"\nWHERE {where_}"),
        String::new(),
        error,
        BTreeMap::new(),
        Some(diagnosis),
    ))
}

fn from_list(r: &Rendered) -> String {
    r.from
        .iter()
        .map(|(_, _, f)| f.as_str())
        .chain(r.laterals.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The violation query's order. It reports nothing, so any order would
/// do; this one is kept off the primary key, whose raw order tempts the
/// planner into an early-stop scan of the whole predicate (seen at 100k
/// rows).
fn violation_order(r: &Rendered) -> String {
    let env = columns(&r.env);
    if env.is_empty() {
        r.from
            .iter()
            .map(|(alias, _, _)| format!("{alias}.arguments"))
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        env.values()
            .map(|col| format!("({})::text", key_sql(col)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// A position's equality key in a query.
fn key_sql(col: &ColRef) -> String {
    key_expression(&format!("{}.", col.alias), col.position)
}

/// A position's seek: the digest of its key, what the index holds.
fn seek_sql(col: &ColRef) -> String {
    seek_expression(&format!("{}.", col.alias), col.position)
}

/// The key of a runtime value, as a constant the planner folds: the
/// value's own serialisation through the same function the rows go
/// through, so there is one keying and no second implementation.
fn key_lit(ev: &EvalValue) -> Result<String, CompileReason> {
    Ok(format!(
        "morpholog.value_key_v1({}::jsonb)",
        quote_literal(&tagged_json(ev)?)
    ))
}

/// Two positions hold kernel-equal values, by the digests of their keys:
/// what the index holds, so the inner side of a join comes back from the
/// index without recomputing anything. Digest equality is the claims
/// table's own identity (its primary key is the digest of the arguments),
/// so no weaker an assumption is made here than there. An exact key
/// beside the digest was measured: on a rule that sums a group for every
/// row of the group, recomputing two keys per inner row cost five times
/// the check.
fn col_eq(a: &ColRef, b: &ColRef) -> String {
    format!("({}) = ({})", seek_sql(a), seek_sql(b))
}

/// [`col_eq`] for a join either row may be found by.
fn matched(earlier: &ColRef, col: &ColRef, ctx: &mut Ctx<'_>) -> String {
    for side in [earlier, col] {
        ctx.required
            .insert((side.predicate.clone(), vec![side.position]));
    }
    col_eq(earlier, col)
}

/// The whole tagged value at a position, jsonb.
fn tagged_sql(col: &ColRef) -> String {
    format!("{}.arguments -> {}", col.alias, col.position)
}

/// Whether the stored value at a position carries `tag`, never NULL.
fn tagged_as_sql(col: &ColRef, tag: &str) -> String {
    format!(
        "COALESCE(({}.arguments -> {} ->> 'type') = {}, false)",
        col.alias,
        col.position,
        quote_literal(tag)
    )
}

/// A decimal position's amount as numeric, NULL for a value of another
/// kind: a guarded read, since the planner may evaluate it on any row.
fn decimal_sql(col: &ColRef, ctx: &Ctx<'_>) -> String {
    let at = tagged_sql(col);
    format!(
        "(CASE WHEN ({at} ->> 'type') = 'decimal' THEN {} END)",
        number_sql(&at, "value", ctx.live)
    )
}

/// The number in the string at `field` of the stored value `at`. Read
/// strictly, as a live view reads it, a string the kernel reads no decimal
/// in is NULL, and the row names the failure. No act can store one, so an
/// invariant's check leaves it to `audit verify`.
fn number_sql(at: &str, field: &str, strict: bool) -> String {
    let number = format!("({at} ->> '{field}')::numeric");
    if strict {
        format!("CASE WHEN {} THEN {number} END", number_test(at, field))
    } else {
        number
    }
}

fn number_test(at: &str, field: &str) -> String {
    crate::sql_views::decimal_test(
        &format!("{at} -> '{field}'"),
        &format!("{at} ->> '{field}'"),
    )
}

/// A literal in a claim pattern: the position must hold exactly it. Where
/// the claim's key finds it, the literal is compared and no index is asked
/// for.
fn literal_filter(
    col: &ColRef,
    value: &Value,
    found_by_key: bool,
    ctx: &mut Ctx<'_>,
) -> Result<String, CompileReason> {
    let key = literal_key(value)?;
    if found_by_key {
        return Ok(format!("({}) = {key}", key_sql(col)));
    }
    ctx.required
        .insert((col.predicate.clone(), vec![col.position]));
    Ok(format!(
        "({}) = morpholog.claim_digest({key})",
        seek_sql(col)
    ))
}

/// The key of a literal in a claim pattern.
fn literal_key(value: &Value) -> Result<String, CompileReason> {
    if matches!(value, Value::CalendarSpan(_)) {
        return Err(CompileReason::Literal {
            kind: "calendar span",
        });
    }
    key_lit(&EvalValue::from(value))
}

/// A literal's runtime value, as the evaluator would parse it. A literal
/// a validated programme carries always parses.
/// The canonical tagged JSON of a runtime value: the same serde every
/// stored claim passed through.
fn tagged_json(ev: &EvalValue) -> Result<String, CompileReason> {
    serde_json::to_string(ev).map_err(|e| CompileReason::UnvalidatedShape {
        detail: format!("value does not serialise: {e}"),
    })
}

/// The key a case-bound column must hold, or None when the value cannot be
/// stored at all (widens to Unbounded).
fn case_key(ev: &EvalValue) -> Option<String> {
    fn storable(ev: &EvalValue) -> bool {
        match ev {
            EvalValue::CalendarSpan(_) | EvalValue::Fraction(_) => false,
            EvalValue::Collection(items) => items.iter().all(storable),
            EvalValue::Decimal(_)
            | EvalValue::Subject(_)
            | EvalValue::Bool(_)
            | EvalValue::Date(_)
            | EvalValue::Timestamp(_)
            | EvalValue::Duration(_)
            | EvalValue::Quantity { .. } => true,
        }
    }
    if !storable(ev) {
        return None;
    }
    key_lit(ev).ok()
}

fn render_prop(prop: &Prop, env: Env, ctx: &mut Ctx<'_>) -> Result<Rendered, CompileReason> {
    match prop {
        Prop::Claim { predicate, args } => render_claim(predicate, args, env, ctx),
        Prop::And(ps) => {
            let mut acc = Rendered {
                env,
                ..Rendered::default()
            };
            for p in ps {
                if acc.closes_scope {
                    return Err(CompileReason::SumShape {
                        detail: "a sum comparison must be the last conjunct of its scope",
                    });
                }
                if acc.disjoins && (!ctx.live || !acc.hidden.is_empty()) {
                    return Err(CompileReason::DisjunctionShape {
                        detail: if ctx.live {
                            "a condition after an `or` that binds a name"
                        } else {
                            "a conjunct after an `or` in its scope"
                        },
                    });
                }
                let mut r = render_prop(p, acc.env.clone(), ctx)?;
                // A violation query returns a row of the whole
                // conjunction, so a binding that raises before a join and
                // has no row past it would go unreported.
                if acc.has_errors() && !r.from.is_empty() {
                    return Err(shape_refusal(
                        &acc,
                        "a claim pattern after a sum comparison in its scope",
                        "a claim pattern after an ordering in its scope",
                    ));
                }
                for d in &mut r.probes {
                    d.prepend(&acc);
                }
                acc.from.extend(r.from);
                acc.laterals.extend(r.laterals);
                acc.where_.extend(r.where_);
                acc.probes.extend(r.probes);
                acc.env = r.env;
                acc.closes_scope = r.closes_scope;
                acc.disjoins = r.disjoins;
                acc.hidden = r.hidden;
                acc.stages.push((acc.from.len(), acc.where_.len()));
            }
            Ok(acc)
        }
        Prop::Not(inner) => {
            let r = nested_scope(nested_test(ctx, |ctx| {
                render_prop(inner, env.clone(), ctx)
            })?)?;
            let clause = if r.from.is_empty() {
                format!("NOT ({})", r.conjunction())
            } else {
                format!("NOT {}", r.exists_sql())
            };
            Ok(Rendered {
                where_: vec![clause],
                probes: lifted_scopes(&r.probes),
                env,
                ..Rendered::default()
            })
        }
        Prop::Exists { binding: _, body } => {
            let r = nested_scope(nested_test(ctx, |ctx| render_prop(body, env.clone(), ctx))?)?;
            Ok(Rendered {
                where_: vec![r.exists_sql()],
                probes: lifted_scopes(&r.probes),
                env,
                ..Rendered::default()
            })
        }
        Prop::Implies { left, right } => {
            let l = nested_scope(nested_test(ctx, |ctx| render_prop(left, env.clone(), ctx))?)?;
            if !l.hidden.is_empty() {
                return Err(CompileReason::DisjunctionShape {
                    detail: "an `or` before `implies` that binds a name",
                });
            }
            let r = nested_scope(nested_test(ctx, |ctx| {
                render_prop(right, l.env.clone(), ctx)
            })?)?;
            let not_r = if r.from.is_empty() {
                format!("NOT ({})", r.conjunction())
            } else {
                format!("NOT {}", r.exists_sql())
            };
            let mut where_ = l.where_.clone();
            where_.push(not_r);
            let violated = Rendered {
                from: l.from.clone(),
                where_,
                ..Rendered::default()
            };
            // The kernel evaluates the whole antecedent, then the whole
            // consequent for each of its matches, all for each enclosing
            // row: the consequent's plan collapses per antecedent row
            // before the antecedent's rows are joined in.
            let mut drafts = l.probes.clone();
            let mut consequent = lift(&r.probes);
            if !consequent.probes.is_empty() {
                consequent.prepend(&l);
                drafts.push(consequent);
            }
            Ok(Rendered {
                where_: vec![format!("NOT {}", violated.exists_sql())],
                probes: lifted_scopes(&drafts),
                env,
                ..Rendered::default()
            })
        }
        Prop::Forall {
            binding: _,
            source,
            body,
        } => render_prop(
            &Prop::Implies {
                left: source.clone(),
                right: body.clone(),
            },
            env,
            ctx,
        ),
        Prop::Eq(a, b) => equality_sql(a, b, false, &env, ctx),
        Prop::Neq(a, b) => equality_sql(a, b, true, &env, ctx),
        Prop::Compare {
            op,
            domain,
            left,
            right,
        } => match domain {
            OrderedDomain::Decimal | OrderedDomain::Timestamp | OrderedDomain::Date => {
                ordered_sql(*op, *domain, left, right, &env, ctx)
            }
            OrderedDomain::Duration => Err(CompileReason::ComparisonDomain { domain: *domain }),
        },
        Prop::Or(branches) => {
            if ctx.in_consequent.is_none() && !ctx.in_truth_test {
                if let Some(test) = exclusive_literal_test(branches, &env, ctx)? {
                    return Ok(Rendered {
                        where_: vec![test],
                        env,
                        ..Rendered::default()
                    });
                }
                return Err(CompileReason::Construct { construct: "or" });
            }
            // Each branch is its own scope under the bindings on entry;
            // the disjunction is their truth joined, exporting nothing.
            // The kernel evaluates every branch, so every branch's
            // raising scopes lift, in branch order.
            let mut tests = Vec::new();
            let mut drafts = Vec::new();
            let mut hidden: Option<BTreeSet<Var>> = None;
            for branch in branches {
                let r = render_prop(branch, env.clone(), ctx)?;
                let bound = r.env.keys().filter(|v| !env.contains_key(*v));
                let bound: BTreeSet<Var> = bound.chain(&r.hidden).cloned().collect();
                hidden = Some(match hidden {
                    Some(earlier) => &earlier & &bound,
                    None => bound,
                });
                // In a truth test a branch may compare a sum, whose
                // lateral its own test must carry.
                let r = if ctx.in_truth_test {
                    r
                } else {
                    nested_scope(r)?
                };
                tests.push(if !r.from.is_empty() || !r.laterals.is_empty() {
                    r.exists_sql()
                } else if r.has_errors() {
                    format!("({})", and_all(&r.where_))
                } else {
                    format!("({})", r.conjunction())
                });
                drafts.extend(r.probes);
            }
            Ok(Rendered {
                where_: vec![format!("({})", tests.join(" OR "))],
                probes: lifted_scopes(&drafts),
                env,
                disjoins: true,
                hidden: hidden.unwrap_or_default(),
                ..Rendered::default()
            })
        }
        Prop::Xor(_, _) => Err(CompileReason::Construct { construct: "xor" }),
        Prop::Pre(_) => Err(CompileReason::Construct { construct: "pre" }),
        Prop::Defined { name, args } => render_defined(name, args, env, ctx),
        Prop::In(_, _) => Err(CompileReason::Construct { construct: "in" }),
    }
}

/// The condition a called definition names; a figure here is unvalidated
/// IR, since the checker refuses a figure called as a condition.
fn condition_body(def: &Definition) -> Result<&Prop, CompileReason> {
    def.body
        .as_prop()
        .ok_or_else(|| CompileReason::UnvalidatedShape {
            detail: format!("{} names a figure, not a condition", def.name),
        })
}

/// A call to a figure: its body, the frame its arguments give, and the
/// tests that an argument could not be computed, in the order the kernel
/// computes them.
struct ValueCall<'a> {
    body: &'a ValueExpr,
    frame: Env,
    failed: Vec<String>,
}

fn all_terms(args: &[ValueExpr]) -> bool {
    args.iter().all(|a| matches!(a, ValueExpr::Term(_)))
}

/// The figure a called definition names, rendered under the frame its
/// arguments give. A computed argument is computed where the call stands,
/// once, whether or not the body reads it; the items that do are queued.
/// A compiled check refuses one: it has no stored value to report.
fn value_call_frame<'a>(
    name: &DefinitionName,
    args: &[ValueExpr],
    env: &Env,
    ctx: &mut Ctx<'a>,
) -> Result<ValueCall<'a>, CompileReason> {
    if !ctx.live && !all_terms(args) {
        return Err(CompileReason::Construct {
            construct: "a figure called with an expression argument",
        });
    }
    let terms: Vec<Term> = args
        .iter()
        .map(|a| match a {
            ValueExpr::Term(t) => t.clone(),
            ValueExpr::Arith { .. }
            | ValueExpr::Sum { .. }
            | ValueExpr::Extremum { .. }
            | ValueExpr::ValueOf { .. }
            | ValueExpr::Cond { .. }
            | ValueExpr::Call { .. }
            | ValueExpr::Defined { .. } => Term::Wildcard,
        })
        .collect();
    let (def, mut frame) = call_frame(name, &terms, env, ctx)?;
    let mut failed = Vec::new();
    for (param, arg) in def.parameters.iter().zip(args) {
        if !matches!(arg, ValueExpr::Term(_)) {
            let computed = arith::argument(arg, env, ctx)?;
            failed.push(computed.failed());
            frame.insert(param.clone(), Bound::Computed(computed));
        }
    }
    let body = def
        .body
        .as_value()
        .ok_or_else(|| CompileReason::UnvalidatedShape {
            detail: format!("{} names a condition, not a figure", def.name),
        })?;
    Ok(ValueCall {
        body,
        frame,
        failed,
    })
}

/// A call's definition and the frame its body renders under: each
/// parameter bound to what its argument is bound to, a wildcard or a
/// variable not yet bound leaving it free.
fn call_frame<'a>(
    name: &DefinitionName,
    args: &[Term],
    env: &Env,
    ctx: &Ctx<'a>,
) -> Result<(&'a Definition, Env), CompileReason> {
    let def = *ctx
        .defs
        .get(name.as_str())
        .ok_or_else(|| CompileReason::UnvalidatedShape {
            detail: format!("undeclared definition {name}"),
        })?;
    if def.parameters.len() != args.len() {
        return Err(CompileReason::UnvalidatedShape {
            detail: format!("arity mismatch on {name}"),
        });
    }
    // Every call is rendered by inlining its body, which a body that
    // calls itself has no end to.
    if def.calls_itself() {
        return Err(CompileReason::Construct {
            construct: "a definition that calls itself",
        });
    }
    let mut frame = Env::new();
    for (param, arg) in def.parameters.iter().zip(args) {
        match arg {
            Term::Wildcard => {}
            Term::Actor => return Err(CompileReason::Construct { construct: "actor" }),
            Term::DecidedAt => {
                return Err(CompileReason::Construct {
                    construct: "decided_at",
                });
            }
            Term::Literal(value) => {
                frame.insert(param.clone(), Bound::Lit(value.clone()));
            }
            Term::Var(x) => {
                if let Some(bound) = env.get(x) {
                    frame.insert(param.clone(), bound.clone());
                }
            }
        }
    }
    Ok((def, frame))
}

fn render_defined(
    name: &DefinitionName,
    args: &[Term],
    env: Env,
    ctx: &mut Ctx<'_>,
) -> Result<Rendered, CompileReason> {
    if ctx.in_sum {
        // A sum observes how many witnesses a call has, and the kernel
        // yields each distinct projection once. With every argument
        // bound there is one projection, so the call is a truth test and
        // counts each outer witness once, as the kernel does. A call that
        // binds has as many projections as distinct bindings, which a
        // join does not reproduce.
        if args
            .iter()
            .any(|arg| matches!(arg, Term::Var(x) if !env.contains_key(x)))
        {
            if !ctx.live {
                return Err(CompileReason::SumShape {
                    detail: "a defined call under a sum that binds a parameter",
                });
            }
            let (def, _) = call_frame(name, args, &env, ctx)?;
            if !matches_are_distinct(def, args)? {
                return render_binding_call(name, args, env, ctx);
            }
            return render_inlined(name, args, env, ctx);
        }
        let (def, frame) = call_frame(name, args, &env, ctx)?;
        let body = condition_body(def)?;
        // The body's probes lift into the correlated scope below, and the
        // truth test carries the body's laterals, so a sum may close a
        // scope in it.
        let truth_call = std::mem::replace(&mut ctx.in_truth_test, true);
        let r = outside_consequent(ctx, |ctx| render_prop(body, frame, ctx));
        ctx.in_truth_test = truth_call;
        let r = r?;
        return Ok(Rendered {
            where_: vec![r.exists_sql()],
            probes: lifted_scopes(&r.probes),
            env,
            ..Rendered::default()
        });
    }
    let (def, _) = call_frame(name, args, &env, ctx)?;
    if ctx.in_domain
        && matches!(condition_body(def)?, Prop::Or(_))
        && args
            .iter()
            .any(|arg| matches!(arg, Term::Var(x) if !env.contains_key(x)))
    {
        return render_binding_call(name, args, env, ctx);
    }
    render_inlined(name, args, env, ctx)
}

/// Whether a call's named arguments tell its body's matches apart, so no
/// two matches are one projection: the body is claims, calls and tests
/// joined, and each claim's and call's every position is a literal or a
/// parameter the call does not hide. The record is a set, so a claim whose
/// every position is fixed is one match. A declared `unique by` is not
/// asked: an inherited record may not keep it.
fn matches_are_distinct(def: &Definition, args: &[Term]) -> Result<bool, CompileReason> {
    fn distinct(prop: &Prop, named: &BTreeSet<&Var>) -> bool {
        match prop {
            Prop::And(ps) => ps.iter().all(|p| distinct(p, named)),
            Prop::Claim { args, .. } | Prop::Defined { args, .. } => {
                args.iter().all(|arg| match arg {
                    Term::Literal(_) => true,
                    Term::Var(v) => named.contains(v),
                    Term::Wildcard | Term::Actor | Term::DecidedAt => false,
                })
            }
            // Tests of one match: each holds or does not.
            Prop::Not(_)
            | Prop::Exists { .. }
            | Prop::Implies { .. }
            | Prop::Forall { .. }
            | Prop::Eq(..)
            | Prop::Neq(..)
            | Prop::Compare { .. } => true,
            Prop::Or(_) | Prop::Xor(..) | Prop::Pre(_) | Prop::In(..) => false,
        }
    }
    let named = def
        .parameters
        .iter()
        .zip(args)
        .filter(|(_, arg)| !matches!(arg, Term::Wildcard))
        .map(|(param, _)| param)
        .collect();
    Ok(distinct(condition_body(def)?, &named))
}

/// A call as its body written in its place. The body renders under the
/// call's frame alone: a parameter bound to a caller column or a literal,
/// an unbound one free for the body to bind. Its joins and conjuncts join
/// the caller's chain for truth and bindings; only the parameters project
/// back to the caller (a bound one already agreed, an unbound one binds
/// its argument, a repeated argument must agree, a wildcard receives
/// nothing), so the body's own variables never escape. In a rule, each row
/// of the body's joins says itself whether it raises, so a check bounded
/// to a case meets no other case's error. A live view's row is a key the
/// kernel evaluates the body whole for, so past the domain's start its
/// error plan is a second rendering under fresh aliases, lifted per
/// caller row.
fn render_inlined(
    name: &DefinitionName,
    args: &[Term],
    env: Env,
    ctx: &mut Ctx<'_>,
) -> Result<Rendered, CompileReason> {
    let (def, frame) = call_frame(name, args, &env, ctx)?;
    let body = condition_body(def)?;
    // Where nothing in a domain is bound yet, at its start or past
    // conditions that bind nothing, its rows are the domain's too. Asked of
    // the body whole, one bad value would mark every key (#1013).
    let own_rows = !ctx.in_domain || env.is_empty();
    let per_caller_row = !env.is_empty();
    let truth = render_prop(body, frame.clone(), ctx)?;
    let mut env = env;
    let mut where_ = truth.where_.clone();
    for (param, arg) in def.parameters.iter().zip(args) {
        let Term::Var(x) = arg else {
            continue;
        };
        if frame.contains_key(param) {
            continue;
        }
        if truth.disjoins && (!ctx.live || truth.hidden.contains(param)) {
            // The kernel would bind the parameter from whichever branch
            // matched; the SQL test keeps the branches' bindings inside.
            return Err(CompileReason::DisjunctionShape { detail: OR_BINDS });
        }
        let Some(Bound::Col(generated)) = truth.env.get(param) else {
            return Err(CompileReason::UnvalidatedShape {
                detail: format!("{name} never binds its parameter {param}"),
            });
        };
        match env.get(x) {
            Some(Bound::Col(earlier)) => {
                // A seeded case fixes both parameters before the body runs,
                // and the one column a case is filtered by does not.
                ctx.kernel_names_errors |= truth.has_errors();
                where_.push(matched(earlier, generated, ctx));
            }
            Some(Bound::Computed(_)) => return Err(matched_on_a_computed_argument()),
            Some(Bound::Lit(_)) => {
                return Err(CompileReason::UnvalidatedShape {
                    detail: format!("{x} is bound to a literal outside a call"),
                });
            }
            None => {
                env.insert(x.clone(), Bound::Col(generated.clone()));
            }
        }
    }
    if truth.closes_scope {
        return Err(CompileReason::SumShape {
            detail: if ctx.in_sum {
                SUM_IN_A_BINDING_CALL
            } else {
                "a sum inside a defined call"
            },
        });
    }
    // The kernel finishes the body for one caller row before the next,
    // where two scopes are asked one after the other over all of them.
    ctx.kernel_names_errors |= per_caller_row && truth.probes.len() > 1;
    let probes = if own_rows {
        truth.probes.clone()
    } else if truth.has_errors() {
        let again = render_prop(body, frame, ctx)?;
        let mut scope = lift(&again.probes);
        // The kernel reaches a body's raising expression only through the
        // body's joins before it, so the lifted scope sits past those in
        // the caller's chain: a probe branch over the caller row alone
        // would leave the inlined joins unconstrained.
        let earliest = &truth.probes[0];
        scope.from = earliest.from.clone();
        let own = std::mem::take(&mut scope.laterals);
        scope.laterals = earliest.laterals.clone();
        scope.laterals.extend(own);
        scope.where_ = earliest.where_.clone();
        vec![scope]
    } else {
        Vec::new()
    };
    Ok(Rendered {
        from: truth.from,
        laterals: truth.laterals,
        where_,
        probes,
        env,
        closes_scope: truth.closes_scope,
        disjoins: truth.disjoins,
        // The body's own names end with it, and one that is a parameter
        // still to be bound was refused above.
        hidden: BTreeSet::new(),
        stages: Vec::new(),
    })
}

/// An `or` of equalities of one bound variable against distinct literals,
/// the shape `x in (a, b)` desugars to, as one SQL test. The kernel keeps
/// every branch's matches, so an `or` whose branches can hold together
/// counts a witness once per holding branch, where a SQL `OR` counts it
/// once; equalities of one variable against distinct literals hold one
/// at a time, so the two agree. Anything else is not this shape.
fn exclusive_literal_test(
    branches: &[Prop],
    env: &Env,
    ctx: &mut Ctx<'_>,
) -> Result<Option<String>, CompileReason> {
    let mut variable: Option<&Var> = None;
    let mut literals: Vec<EvalValue> = Vec::new();
    let mut tests = Vec::new();
    for branch in branches {
        let Prop::Eq(a, b) = branch else {
            return Ok(None);
        };
        let ((ValueExpr::Term(Term::Var(x)), ValueExpr::Term(Term::Literal(value)))
        | (ValueExpr::Term(Term::Literal(value)), ValueExpr::Term(Term::Var(x)))) =
            (a.as_ref(), b.as_ref())
        else {
            return Ok(None);
        };
        if variable.is_some_and(|seen| seen != x) || !env.contains_key(x) {
            return Ok(None);
        }
        variable = Some(x);
        let value = EvalValue::from(value);
        if literals.contains(&value) {
            return Err(CompileReason::DisjunctionShape {
                detail: "a literal repeated in an `or` of equalities, which the kernel counts twice",
            });
        }
        literals.push(value);
        let rendered = equality_sql(a, b, false, env, ctx)?;
        tests.push(rendered.conjunction());
    }
    Ok(Some(format!("({})", tests.join(" OR "))))
}

const OR_BINDS: &str = "a call whose `or` would bind a parameter";

const SUM_IN_A_BINDING_CALL: &str = "a called condition that works out a sum may only test names \
     already found, so write the claim that supplies them first \
     and the call after it";

/// A defined call under a sum that binds a parameter, as the kernel
/// counts it: each distinct projection of the arguments the call names
/// once. A hidden one tells no two apart, and one already bound is the
/// same in every match, so neither is a key. The body's branches (the
/// disjuncts of an `or`, or the body itself) each render under the call
/// frame and project the parameters as one tagged array; their `UNION ALL`
/// is the kernel's concatenation of matches, and `DISTINCT ON` the
/// projection's keys is its deduplication, by the kernel's equality. The
/// unbound arguments then read the synthetic
/// table's columns as a claim's. The kernel evaluates every branch whole
/// for each caller row before it projects, so the ways a branch can raise
/// are scopes of the caller's row, in branch order.
fn render_binding_call(
    name: &DefinitionName,
    args: &[Term],
    env: Env,
    ctx: &mut Ctx<'_>,
) -> Result<Rendered, CompileReason> {
    let (def, frame) = call_frame(name, args, &env, ctx)?;
    let branches: Vec<&Prop> = match condition_body(def)? {
        Prop::Or(branches) => branches.iter().collect(),
        body @ (Prop::Claim { .. }
        | Prop::Defined { .. }
        | Prop::Implies { .. }
        | Prop::Exists { .. }
        | Prop::And(_)
        | Prop::Pre(_)
        | Prop::Not(_)
        | Prop::Xor(..)
        | Prop::Eq(..)
        | Prop::Neq(..)
        | Prop::Compare { .. }
        | Prop::Forall { .. }
        | Prop::In(..)) => vec![body],
    };
    let mut selects = Vec::with_capacity(branches.len());
    let mut raising = Vec::new();
    let mut kinds: Vec<Option<PredicateArgKind>> = vec![None; def.parameters.len()];
    for branch in branches {
        let r = outside_consequent(ctx, |ctx| render_prop(branch, frame.clone(), ctx))?;
        if r.closes_scope {
            return Err(CompileReason::SumShape {
                detail: SUM_IN_A_BINDING_CALL,
            });
        }
        raising.extend(r.probes.iter().cloned());
        if r.from.is_empty() {
            return Err(CompileReason::SumShape {
                detail: "a defined call under a sum binding from no claim",
            });
        }
        let mut parts = Vec::with_capacity(def.parameters.len());
        for (i, param) in def.parameters.iter().enumerate() {
            match r.env.get(param) {
                Some(Bound::Col(col)) => {
                    kinds[i].get_or_insert_with(|| col.kind.clone());
                    parts.push(tagged_sql(col));
                }
                Some(Bound::Computed(_)) => return Err(matched_on_a_computed_argument()),
                Some(Bound::Lit(value)) => {
                    let ev = EvalValue::from(value);
                    kinds[i].get_or_insert_with(|| ev.kind());
                    parts.push(format!("{}::jsonb", quote_literal(&tagged_json(&ev)?)));
                }
                None if r.hidden.contains(param) => {
                    return Err(CompileReason::DisjunctionShape { detail: OR_BINDS });
                }
                None => {
                    return Err(CompileReason::UnvalidatedShape {
                        detail: format!("{name} binds no parameter {param} in a branch"),
                    });
                }
            }
        }
        selects.push(format!(
            "SELECT jsonb_build_array({}) AS arguments FROM {} WHERE {}",
            parts.join(", "),
            from_list(&r),
            r.conjunction()
        ));
    }
    let alias = format!("c{}", ctx.counter);
    ctx.counter += 1;
    let pseudo = PredicateName::from(format!("{CALL_TABLE_PREFIX}{name}"));
    let seeks: Vec<String> = args
        .iter()
        .enumerate()
        .filter(|(_, arg)| matches!(arg, Term::Var(x) if !env.contains_key(x)))
        .map(|(i, _)| seek_expression("u.", i))
        .collect();
    let item = format!(
        "LATERAL (SELECT DISTINCT ON ({seeks}) u.arguments FROM ({union}) u ORDER BY {seeks}) {alias}",
        seeks = seeks.join(", "),
        union = selects.join(" UNION ALL ")
    );
    let mut bound = env.clone();
    let mut where_ = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        let Term::Var(x) = arg else {
            continue;
        };
        // The branches already agree with what the caller bound.
        if env.contains_key(x) {
            continue;
        }
        let kind = kinds[i]
            .clone()
            .ok_or_else(|| CompileReason::UnvalidatedShape {
                detail: format!("{name} binds {x} to no known kind"),
            })?;
        let col = ColRef {
            alias: alias.clone(),
            predicate: pseudo.clone(),
            position: i,
            kind,
        };
        // A name given twice is one value.
        if let Some(Bound::Col(earlier)) = bound.get(x) {
            where_.push(matched(earlier, &col, ctx));
        } else {
            bound.insert(x.clone(), Bound::Col(col));
        }
    }
    Ok(Rendered {
        from: vec![(alias, pseudo, item)],
        where_,
        probes: lifted_scopes(&raising),
        env: bound,
        ..Rendered::default()
    })
}

/// Render under the consequent position, where an `or` compiles, over
/// what the antecedent bound.
fn in_consequent<T>(ctx: &mut Ctx<'_>, bound: &Env, f: impl FnOnce(&mut Ctx<'_>) -> T) -> T {
    let aliases = columns(bound).into_values().map(|col| col.alias).collect();
    let outside = ctx.in_consequent.replace(aliases);
    let out = f(ctx);
    ctx.in_consequent = outside;
    out
}

/// Render a nested scope that is not a consequent: an `or` there stays
/// outside the fragment.
fn outside_consequent<T>(ctx: &mut Ctx<'_>, f: impl FnOnce(&mut Ctx<'_>) -> T) -> T {
    let outside = ctx.in_consequent.take();
    let out = f(ctx);
    ctx.in_consequent = outside;
    out
}

/// Render a scope nested under `not`, `exists` or `implies`, which reads
/// only whether it holds. A live view's `or` compiles there; a rule's
/// waits until a workload asks for it.
fn nested_test<T>(ctx: &mut Ctx<'_>, f: impl FnOnce(&mut Ctx<'_>) -> T) -> T {
    let outside = ctx.in_truth_test;
    ctx.in_truth_test |= ctx.live;
    let out = outside_consequent(ctx, f);
    ctx.in_truth_test = outside;
    out
}

/// The unique key a claim is found by, where the rule gives the whole of
/// it: its positions and the digest each must hold.
///
/// In the consequent it is given in literals and what the antecedent
/// matched. A value an earlier claim of the consequent binds does not
/// count: the planner may do better to read this claim first. Elsewhere
/// either claim of a join may be the one a case names, so the key counts
/// only where it is matched to the whole key of one other claim.
fn found_by_key<'a>(
    decl: &PredicateDecl,
    args: &[Term],
    env: &Env,
    ctx: &Ctx<'a>,
) -> Option<(&'a [usize], Vec<Bound>)> {
    let given = |position: usize| match args.get(position)? {
        Term::Literal(v) => Some(Bound::Lit(v.clone())),
        Term::Var(v) => env.get(v).cloned(),
        Term::Wildcard | Term::Actor | Term::DecidedAt => None,
    };
    ctx.unique_keys.given(&decl.name, given).find(|(_, given)| {
        if ctx.in_consequent.is_some() {
            given
                .iter()
                .filter_map(Bound::column)
                .all(|col| ctx.antecedent_matched(col))
        } else {
            is_a_whole_key(given, ctx)
        }
    })
}

/// Whether these are the whole key of one row, in its own order.
fn is_a_whole_key(given: &[Bound], ctx: &Ctx<'_>) -> bool {
    let cols: Vec<&ColRef> = given.iter().filter_map(Bound::column).collect();
    let positions: Vec<usize> = cols.iter().map(|c| c.position).collect();
    cols.len() == given.len()
        && cols.first().is_some_and(|first| {
            cols.iter().all(|c| c.alias == first.alias)
                && ctx.unique_keys.holds(&first.predicate, &positions)
        })
}

fn render_claim(
    predicate: &PredicateName,
    args: &[Term],
    mut env: Env,
    ctx: &mut Ctx<'_>,
) -> Result<Rendered, CompileReason> {
    let decl =
        ctx.decls
            .get(predicate.as_str())
            .ok_or_else(|| CompileReason::UnvalidatedShape {
                detail: format!("undeclared predicate {predicate}"),
            })?;
    let alias = format!("t{}", ctx.counter);
    ctx.counter += 1;

    let mut where_ = vec![format!(
        "{alias}.predicate_name = {}",
        quote_literal(predicate.as_str())
    )];
    let key = found_by_key(decl, args, &env, ctx);
    if let Some((positions, given)) = &key {
        let digests: Vec<String> = given.iter().map(Bound::digest).collect::<Result<_, _>>()?;
        where_.push(format!(
            "({}) = ({})",
            keys::joint(digests),
            joint_expression(&format!("{alias}."), positions)
        ));
        ctx.required.insert((predicate.clone(), positions.to_vec()));
        if ctx.in_consequent.is_none() {
            // Either row finds the other, each by its own key.
            let by: Vec<ColRef> = given.iter().filter_map(Bound::column).cloned().collect();
            if let Some(other) = by.first() {
                ctx.required.insert((
                    other.predicate.clone(),
                    by.iter().map(|c| c.position).collect(),
                ));
            }
            ctx.keyed.insert(alias.clone(), by);
        }
    }
    // The key finds the claim. With an index matching each other field too,
    // the planner can read by one every claim shares.
    let beside_key = |i: usize| key.as_ref().is_some_and(|(key, _)| !key.contains(&i));
    // Whether the row that gives the key is this column's.
    let given_by = |col: &ColRef| {
        key.as_ref().is_some_and(|(_, given)| {
            let mut columns = given.iter().filter_map(Bound::column);
            columns.all(|c| c.alias == col.alias)
        })
    };
    for (i, term) in args.iter().enumerate() {
        let kind = decl.args.get(i).map(|a| a.kind.clone()).ok_or_else(|| {
            CompileReason::UnvalidatedShape {
                detail: format!("arity mismatch on {predicate}"),
            }
        })?;
        let col = ColRef {
            alias: alias.clone(),
            predicate: predicate.clone(),
            position: i,
            kind,
        };
        match term {
            Term::Wildcard => {}
            Term::Actor => {
                return Err(CompileReason::Construct { construct: "actor" });
            }
            Term::DecidedAt => {
                return Err(CompileReason::Construct {
                    construct: "decided_at",
                });
            }
            Term::Literal(_) | Term::Var(_) if key.is_some() && !beside_key(i) => {}
            Term::Literal(v) => {
                where_.push(literal_filter(&col, v, beside_key(i), ctx)?);
            }
            Term::Var(v) => match env.get(v) {
                Some(Bound::Col(bound))
                    if beside_key(i) && (ctx.antecedent_matched(bound) || given_by(bound)) =>
                {
                    where_.push(format!("({}) = ({})", key_sql(bound), key_sql(&col)));
                }
                Some(Bound::Col(bound)) => {
                    let sql = matched(bound, &col, ctx);
                    if ctx.in_sum && bound.alias != alias {
                        ctx.ties.push(Tie {
                            sql: sql.clone(),
                            outer: bound.clone(),
                            inner: col.clone(),
                        });
                    }
                    where_.push(sql);
                }
                Some(Bound::Lit(value)) => {
                    where_.push(literal_filter(&col, value, beside_key(i), ctx)?);
                }
                Some(Bound::Computed(_)) => return Err(matched_on_a_computed_argument()),
                None => {
                    env.insert(v.clone(), Bound::Col(col));
                }
            },
        }
    }
    Ok(Rendered {
        from: vec![(
            alias.clone(),
            predicate.clone(),
            format!("morpholog.claims {alias}"),
        )],
        where_,
        env,
        ..Rendered::default()
    })
}

/// A scope checked by existence may stop at its first match, while a sum
/// is computed for every binding of the scope it closes, so no
/// sum-closing rendering compiles under one.
fn nested_scope(r: Rendered) -> Result<Rendered, CompileReason> {
    if r.closes_scope {
        return Err(CompileReason::SumShape {
            detail: "sum under a nested scope",
        });
    }
    Ok(r)
}

/// A value in comparison position: its key when it has one (a stored
/// value or a literal; a sum's total has none), and how it orders.
struct Operand {
    key: Option<String>,
    ordered: Ordered,
    /// For a decimal or a quantity: its amount and the unit its value
    /// carries (NULL for a bare decimal), read from the value itself.
    dd: Option<(String, String)>,
    /// The amount is an exact fraction (`numeric[]`), not a decimal: a
    /// live view's quotient. Compared and ordered with `rat_cmp_v1`.
    exact: bool,
    /// The unit, when it is known before any value is read: `Some(None)`
    /// for a bare decimal literal or a sum, `Some(Some(unit))` for a
    /// quantity literal, `None` for a value read at run time.
    static_unit: Option<Option<String>>,
}

/// How a value takes part in an ordered comparison, with the test that
/// it is of the kind the comparison expects and its tagged form for the
/// kernel to word an error with. `well_typed` is `true` for a literal or
/// a total. A decimal or a quantity is ordered by the amount and unit its
/// value carries (`Operand::dd`), so these two keep only what equality
/// and the error report read.
enum Ordered {
    Numeric {
        sql: String,
        tagged: String,
    },
    Quantity {
        tagged: String,
    },
    Timestamp {
        nanos: String,
        well_typed: String,
        tagged: String,
    },
    Date {
        ordinal: String,
        well_typed: String,
        tagged: String,
    },
    /// A kind nothing orders here, or one the compiler cannot tell at
    /// compile time: the declared kind, for a column.
    None(Option<PredicateArgKind>),
}

impl Ordered {
    /// The value's tagged form, for the kernel to word an error with.
    fn tagged(&self) -> Option<&str> {
        match self {
            Ordered::Numeric { tagged, .. }
            | Ordered::Quantity { tagged, .. }
            | Ordered::Timestamp { tagged, .. }
            | Ordered::Date { tagged, .. } => Some(tagged),
            Ordered::None(_) => None,
        }
    }
}

/// `a = b`, or its negation: structural equality, which never raises. A
/// pending sum still makes it the scope's tail.
fn equality_sql(
    a: &ValueExpr,
    b: &ValueExpr,
    negated: bool,
    env: &Env,
    ctx: &mut Ctx<'_>,
) -> Result<Rendered, CompileReason> {
    let start = ctx.pending.len();
    let outside = std::mem::replace(&mut ctx.materialise, false);
    let rendered = value_sql(a, env, ctx).and_then(|l| Ok((l, value_sql(b, env, ctx)?)));
    ctx.materialise = outside;
    let (l, r) = rendered?;
    let clause = if l.exact || r.exact {
        // Equal only to a number of the same value and unit; a value of
        // another kind reads as null here, and is unequal.
        let (Some(x), Some(y), Some((_, xu)), Some((_, yu))) = (
            exact_amount(&l),
            exact_amount(&r),
            l.dd.as_ref(),
            r.dd.as_ref(),
        ) else {
            return Err(CompileReason::UnvalidatedShape {
                detail: "an exact value equated across value flavours".to_string(),
            });
        };
        format!(
            "COALESCE(({xu}) IS NOT DISTINCT FROM ({yu}) AND morpholog.rat_cmp_v1({x}, {y}) = 0, false)"
        )
    } else {
        match (&l.key, &r.key, &l.ordered, &r.ordered) {
            (Some(x), Some(y), _, _) => format!("({x}) = ({y})"),
            // Two totals: decimals, never null.
            (None, None, Ordered::Numeric { sql: x, .. }, Ordered::Numeric { sql: y, .. }) => {
                format!("({x}) = ({y})")
            }
            // A total against a stored value: equal only to a decimal of the
            // same amount, and a value of another kind reads as null here.
            (None, _, Ordered::Numeric { sql: x, .. }, Ordered::Numeric { sql: y, .. })
            | (_, None, Ordered::Numeric { sql: x, .. }, Ordered::Numeric { sql: y, .. }) => {
                format!("({x}) IS NOT DISTINCT FROM ({y})")
            }
            _ => {
                return Err(CompileReason::UnvalidatedShape {
                    detail: "equality across value flavours".to_string(),
                });
            }
        }
    };
    let clause = if negated {
        format!("NOT ({clause})")
    } else {
        clause
    };
    Ok(close_comparison(clause, None, start, env, ctx))
}

/// An operand's amount as an exact fraction (`numeric[]`).
fn exact_amount(operand: &Operand) -> Option<String> {
    let (amount, _) = operand.dd.as_ref()?;
    Some(if operand.exact {
        amount.clone()
    } else {
        format!("morpholog.rat_v1({amount})")
    })
}

/// The SQL operator of an ordering.
fn in_order(op: CompareOp) -> &'static str {
    match op {
        CompareOp::Le => "<=",
        CompareOp::Lt => "<",
        CompareOp::Ge => ">=",
        CompareOp::Gt => ">",
    }
}

/// An ordered comparison. Where the kernel raises (an operand of another
/// kind, two quantities of two units), the SQL carries it as data.
fn ordered_sql(
    op: CompareOp,
    domain: OrderedDomain,
    a: &ValueExpr,
    b: &ValueExpr,
    env: &Env,
    ctx: &mut Ctx<'_>,
) -> Result<Rendered, CompileReason> {
    let start = ctx.pending.len();
    let outside = std::mem::replace(&mut ctx.materialise, false);
    let rendered = value_sql(a, env, ctx).and_then(|l| Ok((l, value_sql(b, env, ctx)?)));
    ctx.materialise = outside;
    let (l, r) = rendered?;
    let exact = l.exact || r.exact;
    let op = in_order(op);
    // Decimals and quantities compare by their values' flavour, not the
    // declaration's: an amount and the unit each value carries, ordered
    // only where the kernel would order them. What a literal or a sum
    // fixes before any value is read needs no test.
    if domain == OrderedDomain::Decimal
        && let (Some((xa, xu)), Some((ya, yu)), Some(lt), Some(rt)) =
            (&l.dd, &r.dd, l.ordered.tagged(), r.ordered.tagged())
    {
        let mut tests = Vec::new();
        if l.static_unit.is_none() {
            tests.push(format!("({xa}) IS NOT NULL"));
        }
        if r.static_unit.is_none() {
            tests.push(format!("({ya}) IS NOT NULL"));
        }
        match (&l.static_unit, &r.static_unit) {
            (Some(a), Some(b)) => {
                if a != b {
                    tests.push("false".to_string());
                }
            }
            _ => tests.push(format!("({xu}) IS NOT DISTINCT FROM ({yu})")),
        }
        let clause = match (exact_amount(&l), exact_amount(&r)) {
            (Some(x), Some(y)) if exact => format!("morpholog.rat_cmp_v1({x}, {y}) {op} 0"),
            _ => format!("({xa}) {op} ({ya})"),
        };
        let raises = raising(and_all(&tests), domain, lt, rt);
        return Ok(close_comparison(clause, raises, start, env, ctx));
    }
    if exact {
        return Err(CompileReason::UnvalidatedShape {
            detail: "an exact value ordered across value flavours".to_string(),
        });
    }
    let (clause, raises) = match (domain, &l.ordered, &r.ordered) {
        (
            OrderedDomain::Timestamp,
            Ordered::Timestamp {
                nanos: xn,
                well_typed: xw,
                tagged: xt,
            },
            Ordered::Timestamp {
                nanos: yn,
                well_typed: yw,
                tagged: yt,
            },
        ) => (
            format!("({xn}) {op} ({yn})"),
            raising(and_all(&[xw.clone(), yw.clone()]), domain, xt, yt),
        ),
        (
            OrderedDomain::Date,
            Ordered::Date {
                ordinal: xo,
                well_typed: xw,
                tagged: xt,
            },
            Ordered::Date {
                ordinal: yo,
                well_typed: yw,
                tagged: yt,
            },
        ) => (
            format!("({xo}) {op} ({yo})"),
            raising(and_all(&[xw.clone(), yw.clone()]), domain, xt, yt),
        ),
        (_, Ordered::None(Some(kind)), _) | (_, _, Ordered::None(Some(kind))) => {
            // A position of a kind the SQL cannot order by at compile
            // time (`Any`, a collection), which the checker admits.
            return Err(CompileReason::ArgumentKind { kind: kind.clone() });
        }
        _ => {
            return Err(CompileReason::UnvalidatedShape {
                detail: format!("ordered comparison across value flavours under {domain:?}"),
            });
        }
    };
    Ok(close_comparison(clause, raises, start, env, ctx))
}

/// The comparison's own way of raising: its operands are not what the
/// kernel can order, unless `well_typed` proves they are.
fn raising(well_typed: String, domain: OrderedDomain, left: &str, right: &str) -> Option<Probe> {
    if well_typed == "true" {
        return None;
    }
    Some(Probe {
        condition: format!("NOT {well_typed}"),
        report: ErrorReport::Compare {
            domain,
            left: left.to_string(),
            right: right.to_string(),
        },
    })
}

/// A comparison's rendering: its clause as a conjunct, and, where
/// anything can raise, one scope holding its sums' probes ahead of its
/// own, as the kernel meets them. A comparison over a sum closes its
/// scope. It closes only what its own operands queued, from `start`:
/// a comparison inside a sum's body must leave a sum the enclosing
/// operand queued earlier for the comparison that encloses both.
fn close_comparison(
    clause: String,
    raises: Option<Probe>,
    start: usize,
    env: &Env,
    ctx: &mut Ctx<'_>,
) -> Rendered {
    let pending: Vec<Pending> = ctx.pending.drain(start..).collect();
    let mut probes: Vec<Probe> = Vec::new();
    let mut laterals: Vec<String> = Vec::new();
    for p in pending {
        match p {
            Pending::Sum(s) => {
                probes.extend(s.body);
                if s.can_meet_foreign {
                    probes.push(Probe {
                        condition: s.kind_error.clone(),
                        report: s.kind_report.clone(),
                    });
                }
                probes.push(Probe {
                    condition: s.range_error.clone(),
                    report: ErrorReport::SumRange,
                });
                laterals.push(s.lateral);
            }
            Pending::Covered(lateral) => laterals.push(lateral),
            Pending::Value(probe) => probes.push(probe),
        }
    }
    probes.extend(raises);
    if probes.is_empty() {
        return Rendered {
            where_: vec![clause],
            env: env.clone(),
            ..Rendered::default()
        };
    }
    Rendered {
        laterals: laterals.clone(),
        where_: vec![clause],
        closes_scope: !laterals.is_empty(),
        probes: vec![ScopeDraft {
            laterals,
            probes,
            ..ScopeDraft::default()
        }],
        env: env.clone(),
        ..Rendered::default()
    }
}

fn value_sql(expr: &ValueExpr, env: &Env, ctx: &mut Ctx<'_>) -> Result<Operand, CompileReason> {
    match expr {
        ValueExpr::Term(Term::Var(v)) => {
            let col = match env.get(v) {
                Some(Bound::Col(col)) => col,
                Some(Bound::Lit(value)) => return literal_operand(value),
                Some(Bound::Computed(_)) => return arith::computed_operand(expr, env, ctx),
                None => {
                    return Err(CompileReason::UnvalidatedShape {
                        detail: format!("unbound variable in value position: {v}"),
                    });
                }
            };
            let ordered = match &col.kind {
                PredicateArgKind::Decimal => Ordered::Numeric {
                    sql: decimal_sql(col, ctx),
                    tagged: tagged_sql(col),
                },
                PredicateArgKind::Quantity(_) => Ordered::Quantity {
                    tagged: tagged_sql(col),
                },
                PredicateArgKind::Timestamp => Ordered::Timestamp {
                    nanos: format!("morpholog.timestamp_nanos({})", tagged_sql(col)),
                    well_typed: tagged_as_sql(col, "timestamp"),
                    tagged: tagged_sql(col),
                },
                PredicateArgKind::Date => Ordered::Date {
                    ordinal: format!("morpholog.date_ordinal({})", tagged_sql(col)),
                    well_typed: tagged_as_sql(col, "date"),
                    tagged: tagged_sql(col),
                },
                other @ (PredicateArgKind::Subject
                | PredicateArgKind::Duration
                | PredicateArgKind::Bool
                | PredicateArgKind::Collection
                | PredicateArgKind::CalendarSpan
                | PredicateArgKind::Any) => Ordered::None(Some(other.clone())),
            };
            Ok(Operand {
                key: Some(key_sql(col)),
                ordered,
                dd: arith::column_dd(col, ctx),
                static_unit: None,
                exact: false,
            })
        }
        ValueExpr::Term(Term::Literal(v)) => literal_operand(v),
        ValueExpr::Term(Term::Wildcard) => Err(CompileReason::Construct {
            construct: "wildcard value",
        }),
        ValueExpr::Term(Term::Actor) => Err(CompileReason::Construct { construct: "actor" }),
        ValueExpr::Term(Term::DecidedAt) => Err(CompileReason::Construct {
            construct: "decided_at",
        }),
        ValueExpr::Sum { value, body, seed } => {
            // What the kernel types the total as: a live view also sums
            // amounts of the one unit the target declares.
            let unit = match seed {
                SumSeed::Decimal => None,
                SumSeed::Quantity(unit) if ctx.live => Some(unit),
                SumSeed::Quantity(_) | SumSeed::Duration => {
                    return Err(CompileReason::SumShape {
                        detail: "non-decimal seed",
                    });
                }
            };
            let outside = std::mem::replace(&mut ctx.in_sum, true);
            let truth_call = std::mem::replace(&mut ctx.in_truth_test, false);
            let r = outside_consequent(ctx, |ctx| render_prop(body, env.clone(), ctx));
            ctx.in_sum = outside;
            ctx.in_truth_test = truth_call;
            let r = r?;
            if r.from.is_empty() {
                return Err(CompileReason::SumShape {
                    detail: if ctx.live {
                        "its condition only tests names already found, so there is \
                         nothing to add up: write `if(<condition>, <value>, 0)`"
                    } else {
                        "body binds no claims"
                    },
                });
            }
            // A raising row fails its own condition, so it drops out of
            // the aggregate; the total is then wrong but never read, since
            // the body's error is reported first.
            let lifted = lift(&r.probes);
            if !lifted.laterals.is_empty() {
                return Err(CompileReason::UnvalidatedShape {
                    detail: "a sum body raising before it binds a claim".to_string(),
                });
            }
            let body = lifted.probes;
            // The sum target must be a bound decimal variable or a decimal
            // literal, or, in a live view, arithmetic over them or a value
            // definition's call, computed per row; any other computed
            // target refuses.
            let mut kind_report = ErrorReport::SumKind;
            let mut rat = false;
            let mut computed = false;
            let (val, kind_test, can_meet_foreign): (String, String, bool) = match value.as_ref() {
                ValueExpr::Term(Term::Var(v))
                    if !matches!(r.env.get(v), Some(Bound::Computed(_))) =>
                {
                    let Some(Bound::Col(col)) = r.env.get(v) else {
                        return Err(CompileReason::UnvalidatedShape {
                            detail: format!("sum target unbound: {v}"),
                        });
                    };
                    match (&col.kind, unit) {
                        (PredicateArgKind::Decimal, None) => (
                            decimal_sql(col, ctx),
                            format!(
                                "bool_or(({}.arguments -> {} ->> 'type') IS DISTINCT FROM 'decimal')",
                                col.alias, col.position
                            ),
                            true,
                        ),
                        (PredicateArgKind::Quantity(declared), Some(unit)) if declared == unit => {
                            let (amount, foreign) = arith::amount_in(col, unit, ctx);
                            (amount, format!("bool_or({foreign})"), true)
                        }
                        _ => {
                            return Err(CompileReason::SumShape {
                                detail: "target is not a decimal position",
                            });
                        }
                    }
                }
                ValueExpr::Term(Term::Literal(Value::Decimal(d))) if unit.is_none() => (
                    format!("{}::numeric", quote_literal(&d.to_string())),
                    "false".to_string(),
                    false,
                ),
                // NULL exactly on a row the kernel cannot compute, so the
                // row drops out of the total and its flag reports it.
                ValueExpr::Term(Term::Var(_))
                | ValueExpr::Arith { .. }
                | ValueExpr::Call { .. }
                | ValueExpr::Defined { .. }
                    if ctx.live =>
                {
                    let (amount, exact) = arith::row_target(value, unit, &r.env, ctx)?;
                    rat = exact;
                    computed = true;
                    kind_report = ErrorReport::SumTarget;
                    (amount.clone(), format!("bool_or(({amount}) IS NULL)"), true)
                }
                ValueExpr::Term(_)
                | ValueExpr::Arith { .. }
                | ValueExpr::Sum { .. }
                | ValueExpr::Extremum { .. }
                | ValueExpr::ValueOf { .. }
                | ValueExpr::Cond { .. }
                | ValueExpr::Call { .. }
                | ValueExpr::Defined { .. } => {
                    return Err(CompileReason::SumShape {
                        detail: "computed target",
                    });
                }
            };
            // A live view reads a stored number once a row: `OFFSET 0`
            // keeps the planner from copying it into both the total and
            // the flag. PostgreSQL gives an aggregate over outer columns
            // alone to the outer query, so a name from outside the body
            // is read into a column of the rows it is added up over.
            let from_outside =
                matches!(value.as_ref(), ValueExpr::Term(Term::Var(v)) if env.contains_key(v));
            let rows = format!(
                "{} WHERE {}",
                from_list(&r),
                ctx.where_read(r.conjunction())
            );
            let (val, kind_test, rows) = if can_meet_foreign && (ctx.live || from_outside) {
                (
                    "v".to_string(),
                    "bool_or(v IS NULL)".to_string(),
                    format!("(SELECT {val} AS v FROM {rows} OFFSET 0) v"),
                )
            } else {
                (val, kind_test, rows)
            };
            // Computed once per row of the enclosing scope, so the
            // comparison, the representability test and the kind test
            // read one pass.
            let alias = format!("l{}", ctx.counter);
            ctx.counter += 1;
            let total = format!("{alias}.s");
            // An exact total is NULL only past the budget; kept as a
            // value, it must also be a decimal.
            let (aggregate, range_error, kept) = if !rat {
                // A live view's total inside arithmetic is exact and
                // need not be a decimal. Kept, or compared in a check, it
                // must be.
                let range_error = if ctx.live && !ctx.materialise {
                    "false".to_string()
                } else {
                    range_error_sql(&total)
                };
                // Stored decimals have at most 28 places, so their common
                // denominator is within the budget. Computed ones may not
                // be: terms of at most 600 places share a denominator
                // dividing 10^600, within it; past that the budget is the
                // kernel's, the reduced denominators' least common
                // multiple, and the total is NULL past it. The total
                // itself is held to the budget as any value is, so terms
                // each within it cannot sum past it and cancel later.
                let aggregate = if computed {
                    format!(
                        "morpholog.dec_budget_v1(CASE WHEN COALESCE(max(scale({val})), 0) <= 600 OR (SELECT morpholog.rat_sum_v1(morpholog.rat_v1({val})) FROM {rows} WHERE {val} IS NOT NULL) IS NOT NULL THEN COALESCE(sum({val}), 0::numeric) END)"
                    )
                } else {
                    format!("COALESCE(sum({val}), 0::numeric)")
                };
                let range_error = if computed {
                    format!("(({total}) IS NULL OR {range_error})")
                } else {
                    range_error
                };
                (aggregate, range_error, total.clone())
            } else if ctx.materialise {
                let kept = format!("morpholog.rat_decimal_v1({total})");
                (
                    format!("morpholog.rat_sum_v1({val})"),
                    format!("({kept}) IS NULL"),
                    kept,
                )
            } else {
                (
                    format!("morpholog.rat_sum_v1({val})"),
                    format!("({total}) IS NULL"),
                    total.clone(),
                )
            };
            let exact = rat && !ctx.materialise;
            let lateral = format!(
                "LATERAL (SELECT {aggregate} AS s, COALESCE({kind_test}, false) AS f FROM {rows}) {alias}"
            );
            ctx.pending.push(Pending::Sum(RenderedSum {
                lateral,
                body,
                range_error,
                kind_error: format!("{alias}.f"),
                kind_report,
                can_meet_foreign,
            }));
            let carried = arith::unit_sql(unit.map(Unit::as_str));
            let tagged = match unit {
                _ if exact => format!("morpholog.rat_tagged_v1({kept}, {carried})"),
                None => format!("jsonb_build_object('type', 'decimal', 'value', ({kept})::text)"),
                Some(_) => format!(
                    "jsonb_build_object('type', 'quantity', 'value', jsonb_build_object('amount', ({kept})::text, 'unit', {carried}))"
                ),
            };
            Ok(Operand {
                key: None,
                ordered: match unit {
                    None => Ordered::Numeric {
                        sql: kept.clone(),
                        tagged,
                    },
                    Some(_) => Ordered::Quantity { tagged },
                },
                dd: Some((kept, carried)),
                static_unit: Some(unit.map(|u| u.as_str().to_string())),
                exact,
            })
        }
        ValueExpr::Arith { .. } | ValueExpr::Call { .. } => arith::computed_operand(expr, env, ctx),
        // An argument that fails fails the call, whatever the body reads.
        ValueExpr::Defined { args, .. } if ctx.live && !all_terms(args) => {
            arith::computed_operand(expr, env, ctx)
        }
        ValueExpr::Defined { name, args } => {
            let call = value_call_frame(name, args, env, ctx)?;
            value_sql(call.body, &call.frame, ctx)
        }
        ValueExpr::Extremum { .. } => Err(CompileReason::Construct {
            construct: "extremum",
        }),
        ValueExpr::ValueOf { .. } => Err(CompileReason::Construct {
            construct: "value lookup",
        }),
        ValueExpr::Cond { .. } if ctx.live => arith::computed_operand(expr, env, ctx),
        ValueExpr::Cond { .. } => Err(CompileReason::Construct {
            construct: "conditional value",
        }),
    }
}

/// The coordinate `morpholog.date_ordinal` gives a stored date, for a
/// literal: monotone in the civil fields, true to negative years.
fn date_ordinal(d: jiff::civil::Date) -> i64 {
    i64::from(d.year()) * 10000 + i64::from(d.month()) * 100 + i64::from(d.day())
}

/// A literal in value position: its key, and a SQL constant of the
/// kernel's value for ordering. A timestamp's or a date's coordinate is
/// computed here, not by the database.
fn literal_operand(value: &Value) -> Result<Operand, CompileReason> {
    if matches!(value, Value::CalendarSpan(_)) {
        return Err(CompileReason::Literal {
            kind: "calendar span",
        });
    }
    let ev = EvalValue::from(value);
    let tagged = format!("{}::jsonb", quote_literal(&tagged_json(&ev)?));
    let ordered = match &ev {
        EvalValue::Decimal(d) => Ordered::Numeric {
            sql: format!("{}::numeric", quote_literal(&d.to_string())),
            tagged,
        },
        EvalValue::Quantity { .. } => Ordered::Quantity { tagged },
        EvalValue::Timestamp(t) => Ordered::Timestamp {
            nanos: format!("{}::numeric", t.as_nanosecond()),
            well_typed: "true".to_string(),
            tagged,
        },
        EvalValue::Date(d) => Ordered::Date {
            ordinal: format!("{}::integer", date_ordinal(*d)),
            well_typed: "true".to_string(),
            tagged,
        },
        EvalValue::Subject(_)
        | EvalValue::Bool(_)
        | EvalValue::Collection(_)
        | EvalValue::Duration(_)
        | EvalValue::CalendarSpan(_)
        | EvalValue::Fraction(_) => Ordered::None(None),
    };
    Ok(Operand {
        key: Some(key_lit(&ev)?),
        exact: false,
        ordered,
        dd: arith::literal_dd(value),
        static_unit: match value {
            Value::Decimal(_) => Some(None),
            Value::Quantity { unit, .. } => Some(Some(unit.as_str().to_string())),
            Value::Subject(_)
            | Value::Bool(_)
            | Value::Date(_)
            | Value::Timestamp(_)
            | Value::Duration(_)
            | Value::CalendarSpan(_) => None,
        },
    })
}

mod arith;
mod extremes;
pub(crate) mod keys;
mod live;
pub(crate) use live::{LIVE_METADATA, compile_derived};

#[cfg(test)]
mod tests;
