//! Proves the compiled SQL checks agree with the kernel. Both judge the
//! exact same staged delta inside one SERIALIZABLE transaction.
//! `DATABASE_URL`-gated.
//!
//! The body is staged ONCE and the kernel judges that same `StagedDelta`,
//! so a body minting `new Subject()` cannot give the two sides different
//! candidates. Every probe rolls back (no audit, outbox or commit), so a
//! state is built once and probed many times.
//!
//! Two contracts:
//!
//! - **Governed history** (states reached only through accepted
//!   proposals): the kernel, the full SQL check and the case-bound SQL
//!   check agree on the verdict. On rejection, the first failing rule's
//!   name and version must match, the case-bound check's witness must be
//!   the kernel's, values included, and the full check's must carry the
//!   same variables.
//! - **Dirty history** (rows the kernel never admitted, of the declared
//!   kinds or of another kind altogether): the kernel and the case-bound
//!   check still agree. Equality is one key for every stored value, and
//!   an ordering or a sum over a value of another kind reproduces the
//!   kernel's error. The full check asks the whole-state question, as
//!   `evaluate` does, and may refuse where they admit.
//!
//! A kernel error while checking invariants (a sum too large for any
//! decimal) must come back from both compiled checks as the same typed
//! error, and the hostile sweep must reach one. Only a body error is
//! skipped: no compiled check runs for a body that could not stage.

use std::fmt::Write as _;

use morpholog_core::{
    EvalError, EvalValue, Outcome, PreparedProgram, Program, Prop, RejectionReason, StagedDelta,
    Subject, Transition, WitnessBinding, finish_staged_delta_with,
};
use uuid::Uuid;

use crate::attestation::Proposal;
use crate::compiled::{CompiledInvariantSet, DeltaStep, SqlViolation, Stage, compile_invariants};
use crate::error::{PgError, classify};
use crate::program::PgProgram;
use crate::propose::{Reads, compute_load_scope, load_state, write_claim_delta};
use crate::txn::begin_authorised_proposal_tx;
use crate::{PgPool, PgProposalOutcome, propose_against_pg};

use morpholog_test_support::differential::{boundary_argument_cases, is_permitted_range_error};
use morpholog_test_support::{date, dec, qty, subj, test_actor};

/// One accepted step from empty, then every transformation again: deep
/// enough that invariants first get evaluated. Rollback-only probes keep
/// this cheap enough to run in full everywhere.
const REACHABILITY_DEPTH: usize = 2;

pub(crate) async fn test_pool() -> PgPool {
    let url = std::env::var("DATABASE_URL")
        .expect("DATABASE_URL must be set for this test (e.g. postgres:///morpholog_dev)");
    let url = crate::with_connection_defaults(&url);
    PgPool::connect(&url)
        .await
        .expect("failed to connect to PostgreSQL test database")
}

async fn reset_db(pool: &PgPool) {
    crate::testing::reset_database(pool)
        .await
        .expect("failed to truncate test DB");
}

/// What the three evaluators said about one staged candidate. `kernel` is
/// `None` when the body itself rejected: only the kernel runs the body.
struct ProbeObservation {
    kernel: Option<Outcome>,
    stage1: Option<SqlViolation>,
    stage2: Option<SqlViolation>,
}

enum Probe {
    BodyRejected,
    Observed(Box<ProbeObservation>),
    /// The kernel's invariant check errored and both stages reported
    /// the same typed error.
    KernelErrorAgreed,
}

/// What a check of one staged candidate answered.
pub(crate) type Answer = Result<Option<SqlViolation>, PgError>;

/// One staged candidate, as the kernel judged it and as each set's full
/// and case-bound checks did.
pub(crate) struct Judged {
    pub(crate) kernel: Result<Outcome, EvalError>,
    pub(crate) sets: Vec<(Answer, Answer)>,
}

/// Stage once, let the kernel and every set judge, roll back. `None` when
/// the body itself rejected.
pub(crate) async fn judge(
    pool: &PgPool,
    prepared: &PreparedProgram,
    sql_sets: &[&CompiledInvariantSet],
    transformation_name: &str,
    args: Vec<EvalValue>,
) -> Result<Option<Judged>, ProbeFailure> {
    let mut transition = Transition {
        transformation_name: transformation_name.into(),
        args,
        actor: Subject::from("differential"),
        decided_at: None,
    };
    let (transformation, _, _) = crate::propose::resolve(prepared, &transition.transformation_name)
        .map_err(ProbeFailure::Pg)?;

    crate::testing::accept_seeded_claims(pool)
        .await
        .map_err(ProbeFailure::Pg)?;
    let (mut tx, _login_role, decided_at) =
        begin_authorised_proposal_tx(pool, prepared, &transition.actor)
            .await
            .map_err(ProbeFailure::Pg)?;
    transition.decided_at = Some(decided_at);
    // The kernel judges this probe too, so its invariants' reads load.
    let scope = compute_load_scope(
        prepared.program(),
        transformation,
        &transition,
        Reads::BodyAndInvariants,
    );
    let state = load_state(&mut tx, &scope)
        .await
        .map_err(ProbeFailure::Pg)?;

    let staged = prepared
        .stage_delta(&transition, &state, &mut crate::propose::runtime_subjects())
        .map_err(ProbeFailure::Kernel)?
        .expect("the probe's transformation is declared");
    let StagedDelta::Staged {
        asserted,
        retracted,
        ..
    } = &staged
    else {
        tx.rollback()
            .await
            .map_err(|e| ProbeFailure::Pg(classify(e)))?;
        return Ok(None);
    };
    let asserted = asserted.clone();
    let retracted = retracted.clone();

    // The kernel's verdict, from the SAME staged delta the claims
    // table is about to receive. An error while the kernel checks the
    // invariants (a sum past the decimal range) is a verdict the
    // compiled checks must reproduce as the same typed error.
    let kernel = finish_staged_delta_with(staged, &state, &prepared.admission());

    let transition_id = Uuid::now_v7();
    let (effective, operations) = write_claim_delta(&mut tx, transition_id, &asserted, &retracted)
        .await
        .map_err(ProbeFailure::Pg)?;

    // As a proposal's transaction has it.
    sqlx::raw_sql("SET LOCAL jit = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let steps = [DeltaStep::of(transition_id, &operations)];
    let admission = prepared.admission();
    let keys = crate::compiled::keys::UniqueKeys::of(prepared.program());
    let fallback = crate::compiled::KernelFallback {
        admission: &admission,
        asserted: &asserted,
        retracted: &retracted,
        effective: &effective,
        keys: &keys,
    };
    let mut sets = Vec::new();
    for sql_set in sql_sets {
        let full = sql_set
            .first_violation(
                &mut tx,
                Stage::Full,
                &asserted,
                &retracted,
                &steps,
                &fallback,
            )
            .await;
        let case_bound = sql_set
            .first_violation(
                &mut tx,
                Stage::CaseBound,
                &effective.asserted,
                &effective.retracted,
                &steps,
                &fallback,
            )
            .await;
        sets.push((full, case_bound));
    }

    // Observationally inert: every probe rolls back, whatever it saw.
    tx.rollback()
        .await
        .map_err(|e| ProbeFailure::Pg(classify(e)))?;
    Ok(Some(Judged { kernel, sets }))
}

/// [`judge`] over one set. The caller applies the contract.
async fn probe_raw(
    pool: &PgPool,
    prepared: &PreparedProgram,
    sql_set: &CompiledInvariantSet,
    transformation_name: &str,
    args: Vec<EvalValue>,
) -> Result<Probe, ProbeFailure> {
    let Some(Judged { kernel, sets }) =
        judge(pool, prepared, &[sql_set], transformation_name, args).await?
    else {
        return Ok(Probe::BodyRejected);
    };
    let [(stage1, stage2)] = <[_; 1]>::try_from(sets)
        .unwrap_or_else(|_| unreachable!("one set gives one pair of answers"));
    let kernel = match kernel {
        Ok(outcome) => outcome,
        Err(expected) => {
            for (label, stage) in [("full", stage1), ("case-bound", stage2)] {
                match stage {
                    Err(PgError::Kernel(got)) if got == expected => {}
                    other => {
                        return Err(ProbeFailure::Disagreement(disagreement(
                            &format!("{label} kernel error"),
                            &format!("{expected:?}"),
                            &format!("{other:?}"),
                        )));
                    }
                }
            }
            return Ok(Probe::KernelErrorAgreed);
        }
    };
    let stage1 = stage1.map_err(ProbeFailure::Pg)?;
    let stage2 = stage2.map_err(ProbeFailure::Pg)?;

    Ok(Probe::Observed(Box::new(ProbeObservation {
        kernel: Some(kernel),
        stage1,
        stage2,
    })))
}

#[derive(Debug)]
pub(crate) enum ProbeFailure {
    Pg(PgError),
    /// The body itself could not be evaluated; no compiled check runs.
    Kernel(EvalError),
    Disagreement(String),
}

fn disagreement(what: &str, spec: &str, compiled: &str) -> String {
    format!(
        "DIFFERENTIAL DISAGREEMENT on {what}: kernel-as-spec said [{spec}], \
         compiled said [{compiled}]"
    )
}

/// The governed-history contract over one observation. `Ok(true)` when
/// the probe's baseline acceptance may extend the frontier.
fn governed_contract(obs: &ProbeObservation) -> Result<bool, String> {
    let kernel = obs
        .kernel
        .as_ref()
        .expect("observed probes carry a verdict");
    match (kernel, &obs.stage1, &obs.stage2) {
        (Outcome::Accepted { .. }, None, None) => Ok(true),
        (Outcome::Rejected { reason }, Some(s1), Some(s2)) => {
            let RejectionReason::Invariant {
                name,
                version,
                witness,
                compared,
                compared_branches,
            } = reason
            else {
                // finish_staged_delta_with over a staged (not rejected)
                // delta only ever rejects on an invariant; anything
                // else is a comparator bug worth failing loudly.
                return Err(disagreement(
                    "rejection shape",
                    &reason.to_string(),
                    "an invariant violation",
                ));
            };
            for (label, s) in [("full", s1), ("case-bound", s2)] {
                if &s.name != name || s.version != *version {
                    return Err(disagreement(
                        &format!("{label} rule identity"),
                        &format!("{name} v{version}"),
                        &format!("{} v{}", s.name, s.version),
                    ));
                }
                // The case-bound check admits, so it reports the kernel's
                // own path, values and all. The full check answers for the
                // whole state, which on dirty history can name another
                // case: its variables must agree, its values may differ.
                let (k, got) = if label == "case-bound" {
                    (format!("{witness:?}"), format!("{:?}", s.witness))
                } else {
                    let vars =
                        |w: &[WitnessBinding]| w.iter().map(|b| b.var.clone()).collect::<Vec<_>>();
                    (
                        format!("{:?}", vars(witness)),
                        format!("{:?}", vars(&s.witness)),
                    )
                };
                if k != got {
                    return Err(disagreement(&format!("{label} witness"), &k, &got));
                }
                // The comparison blamed, values and all, on the path
                // admission reports.
                if label == "case-bound"
                    && (s.compared != *compared || s.compared_branches != *compared_branches)
                {
                    return Err(disagreement(
                        "case-bound compared",
                        &format!("{compared:?} {compared_branches:?}"),
                        &format!("{:?} {:?}", s.compared, s.compared_branches),
                    ));
                }
            }
            Ok(false)
        }
        (kernel, s1, s2) => {
            let mut got = String::new();
            let _ = write!(
                got,
                "full {:?}, case-bound {:?}",
                summarise(s1),
                summarise(s2)
            );
            Err(disagreement(
                "verdict",
                if matches!(kernel, Outcome::Accepted { .. }) {
                    "accepted"
                } else {
                    "rejected"
                },
                &got,
            ))
        }
    }
}

fn summarise(v: &Option<SqlViolation>) -> Option<String> {
    v.as_ref().map(|s| format!("{} v{}", s.name, s.version))
}

/// Sweep one fully compilable programme: build each baseline chain through
/// the real propose path, then probe every transformation's boundary
/// arguments against that state, rolling back each probe. Returns how many
/// probes hit a kernel error that both compiled checks reproduced.
async fn sweep(program: Program) -> usize {
    let validated = program.validated().expect("gallery programme validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment programme");
    let boundary_cases: Vec<(
        String,
        Vec<morpholog_test_support::differential::ArgumentCase>,
    )> = program
        .transformations
        .iter()
        .map(|t| {
            (
                t.name.to_string(),
                boundary_argument_cases(&validated, &t.name),
            )
        })
        .collect();
    let prepared = PreparedProgram::new(program).expect("gallery programme is valid");
    let pool = test_pool().await;

    let mut probes = 0usize;
    let mut agreed_errors = 0usize;
    let mut chains: Vec<Vec<(String, Vec<EvalValue>)>> = vec![vec![]];
    for _depth in 0..REACHABILITY_DEPTH {
        let mut next_chains = Vec::new();
        for chain in &chains {
            reset_db(&pool).await;
            for (name, args) in chain {
                let transition = Transition {
                    transformation_name: name.as_str().into(),
                    args: args.clone(),
                    actor: test_actor(),
                    decided_at: None,
                };
                let outcome = propose_against_pg(
                    &pool,
                    &PgProgram::new(PreparedProgram::new(prepared.program().clone()).unwrap()),
                    &Proposal::gateway(&transition),
                )
                .await
                .expect("replaying an accepted chain step");
                assert!(
                    matches!(outcome, PgProposalOutcome::Committed { .. }),
                    "a previously accepted chain step must replay accepted"
                );
            }
            for (name, cases) in &boundary_cases {
                for (v, case) in cases.iter().enumerate() {
                    probes += 1;
                    match probe_raw(&pool, &prepared, &sql_set, name, case.args.clone()).await {
                        Ok(Probe::BodyRejected) => {}
                        Ok(Probe::Observed(obs)) => {
                            let baseline_accepted = governed_contract(&obs).unwrap_or_else(|msg| {
                                panic!(
                                    "{}::{name} with {:?}: {msg}",
                                    prepared.program().name,
                                    case.args
                                )
                            });
                            if baseline_accepted && v == 0 {
                                let mut extended = chain.clone();
                                extended.push((name.clone(), case.args.clone()));
                                next_chains.push(extended);
                            }
                        }
                        Ok(Probe::KernelErrorAgreed) => agreed_errors += 1,
                        Err(ProbeFailure::Kernel(e))
                            if case.permits_range_refusal && is_permitted_range_error(&e) =>
                        {
                            // A range error in the body itself, on
                            // range-extreme arguments: no compiled
                            // check runs, so nothing to compare.
                        }
                        Err(ProbeFailure::Disagreement(d)) => panic!(
                            "{}::{name} with {:?}: {d}",
                            prepared.program().name,
                            case.args
                        ),
                        Err(ProbeFailure::Kernel(e)) => panic!(
                            "{}::{name} with {:?} raised a kernel error: {e:?}",
                            prepared.program().name,
                            case.args
                        ),
                        Err(ProbeFailure::Pg(e)) => panic!(
                            "{}::{name} with {:?} failed operationally: {e:?}",
                            prepared.program().name,
                            case.args
                        ),
                    }
                }
            }
        }
        chains = next_chains;
    }
    assert!(
        probes > 0,
        "anti-vacuity: the sweep must have probed something"
    );
    agreed_errors
}

/// Hostile fragments for what the gallery misses: no gallery programme
/// has an ordered comparison in a compilable invariant, so flipping `<=`
/// to `<` would pass the gallery sweep. Each operator gets its own
/// predicate and invariant, bound at ZERO, where every operator pair meets
/// its equality case, and no other invariant can mask its failure. The sum
/// comparison reaches its exact boundary over a two-step chain. Every kind
/// with a jsonb equality representation (Bool, Date, Timestamp, Duration)
/// has its own join fragment, probed on matching and mismatching sides.
/// Quantities join and order (each operator at its unit's zero, and two
/// positions against each other), and timestamps order by every operator
/// at equality, where the boundary arguments supply nanosecond
/// neighbours and the calendar's ends. Probe count is not coverage: every
/// `Equality` arm, every operand flavour and every operator needs a
/// fragment here that would catch it.
const HOSTILE: &[&str] = &[
    // Two lines of one figure under a cap and over a floor: on the
    // range-extreme argument the exact total leaves the decimal range,
    // and the kernel's error must be the compiled checks' error too.
    // Under the floor the oversized total compares as holding, so only
    // the range test itself can report it.
    "program two_lines
predicate Cap(b: Subject, cap: Decimal)
predicate Floor(b: Subject, floor: Decimal)
predicate Line(b: Subject, side: Subject, v: Decimal)
invariant capped:
    Cap(b, cap) implies sum(v | Line(b, _, v)) <= cap
invariant floored:
    Floor(b, floor) implies sum(v | Line(b, _, v)) >= floor
transformation set_cap(b, cap):
    admit Cap(b, cap)
transformation set_floor(b, floor):
    admit Floor(b, floor)
transformation add_two(b, v):
    admit Line(b, #left, v)
    admit Line(b, #right, v)
",
    // Arithmetic and the builtins over every boundary argument: the
    // extremes overflow, a zero divides, a tiny value rounds away.
    "program arith_edges
predicate Amount(x: Subject, n: Decimal)
predicate Ratio(x: Subject, a: Decimal, b: Decimal)
invariant fitted:
    Amount(x, n) implies round(n * 3 / 7, 0.01) - min(n, 100) <= abs(n) + 1
invariant ratio_is_bounded:
    Ratio(x, a, b) implies max(a / b, a % b) <= a * b + 1
transformation set(x, n):
    admit Amount(x, n)
transformation ratio(x, a, b):
    admit Ratio(x, a, b)
",
    // A bare top-level negation, violated by admitting the second
    // conjunct: the kernel reports no witness for a failure with
    // nothing bound above it, and the compiled check must say the same.
    "program bare_negation
predicate Marked(x: Subject)
predicate Sealed(x: Subject)
invariant never_both:
    not (Marked(x) and Sealed(x))
transformation mark(x):
    admit Marked(x)
transformation seal(x):
    admit Sealed(x)
",
    "program comparison_edges
predicate LeBand(x: Subject, level: Decimal)
predicate LtBand(x: Subject, level: Decimal)
predicate GeBand(x: Subject, level: Decimal)
predicate GtBand(x: Subject, level: Decimal)
invariant le_holds_at_zero:
    LeBand(x, level) implies 0 <= level
invariant lt_excludes_zero:
    LtBand(x, level) implies 0 < level
invariant ge_holds_at_zero:
    GeBand(x, level) implies level >= 0
invariant gt_excludes_zero:
    GtBand(x, level) implies level > 0
transformation hold_le(x, level):
    admit LeBand(x, level)
transformation hold_lt(x, level):
    admit LtBand(x, level)
transformation hold_ge(x, level):
    admit GeBand(x, level)
transformation hold_gt(x, level):
    admit GtBand(x, level)
",
    "program summed_cap
predicate PotCap(cap: Decimal)
predicate Pot(p: Subject, amount: Decimal)
invariant pots_within_cap:
    PotCap(cap) implies sum(a | Pot(_, a)) <= cap
transformation set_cap(cap):
    require not PotCap(_)
    admit PotCap(cap)
transformation add_pot(p, amount):
    admit Pot(p, amount)
",
    "program tagged_date_join
predicate Opened(x: Subject, on: Date)
predicate Closed(x: Subject, on: Date)
invariant closed_on_the_open_date:
    Closed(x, d) implies Opened(x, d)
transformation open(x, on):
    admit Opened(x, on)
transformation close(x, on):
    admit Closed(x, on)
",
    "program tagged_bool_join
predicate LeftFlag(x: Subject, v: Bool)
predicate RightFlag(x: Subject, v: Bool)
invariant flags_agree:
    LeftFlag(x, v) implies RightFlag(x, v)
transformation set_right_flag(x, v):
    admit RightFlag(x, v)
transformation set_left_flag(x, v):
    admit LeftFlag(x, v)
",
    // A Bool literal in a pattern and in a comparison: the compiled
    // filter must match only its own value.
    "program bool_literals
predicate Flag(x: Subject, v: Bool)
predicate Done(x: Subject)
invariant done_needs_a_true_flag:
    Done(x) implies Flag(x, true)
invariant a_false_flag_is_done:
    Flag(x, v) and v = false implies Done(x)
transformation set_flag(x, v):
    admit Flag(x, v)
transformation finish(x):
    admit Done(x)
",
    // Two orderings in one consequent, and an ordering after a join in
    // a consequent: orderings anywhere in a scope, in the shapes the
    // gallery's insurance and laytime rules have.
    "program consequent_orderings
predicate Band(x: Subject, lo: Decimal, hi: Decimal)
predicate Started(u: Subject, at: Timestamp)
predicate Seen(m: Subject, u: Subject, at: Timestamp)
invariant band_is_a_band:
    Band(x, lo, hi) implies (0 <= lo and lo <= hi)
invariant seen_after_start:
    Seen(m, u, at) implies (Started(u, started) and started at_or_before at)
transformation set_band(x, lo, hi):
    admit Band(x, lo, hi)
transformation start(u, at):
    admit Started(u, at)
transformation see(m, u, at):
    admit Seen(m, u, at)
",
    // A consequent that joins, then filters on what it bound: the
    // kernel's witness names the joined row's variable only when a row
    // joined, and the compiled witness must follow.
    "program consequent_binds
predicate Holder(x: Subject)
predicate Held(x: Subject, y: Subject)
predicate Valid(y: Subject)
invariant held_is_valid:
    Holder(x) implies (Held(x, y) and Valid(y))
transformation hold(x, y):
    admit Holder(x)
    admit Held(x, y)
transformation validate(y):
    admit Valid(y)
",
    // A consequent naming two claims that share only the antecedent's row,
    // and a test of that row alone: each claim is checked apart, and the
    // test must still be asked.
    "program consequent_apart
predicate Item(item: Subject, box: Subject, weight: Decimal)
predicate Box(box: Subject)
predicate Entered(item: Subject)
invariant boxed_entered_and_weighed:
    Item(i, b, w) implies (Box(b) and Entered(i) and 0 <= w)
transformation make_box(box):
    admit Box(box)
transformation enter(item):
    admit Entered(item)
transformation put(item, box, weight):
    admit Item(item, box, weight)
transformation put_whole(item, box, weight):
    admit Box(box)
    admit Entered(item)
    admit Item(item, box, weight)
",
    // A date ordering: the civil-date coordinate agrees with the
    // kernel's order, and its errors with the kernel's.
    "program date_order
predicate Period(x: Subject, opened: Date, closed: Date)
invariant period_is_ordered:
    Period(x, opened, closed) implies opened on_or_before closed
transformation open(x, opened, closed):
    admit Period(x, opened, closed)
",
    // Defined calls: a call binding what the consequent orders, a call
    // in a consequent, a negated call, a repeated argument beside a
    // literal and an internal variable, a wildcard argument, a
    // definition calling a definition, and two internal witnesses that
    // project to one caller binding.
    "program defined_calls
predicate Holder(x: Subject, n: Decimal)
predicate Route(x: Subject, via: Subject)
predicate Cell(a: Subject, internal: Subject, b: Subject, c: Subject)
predicate Ok(x: Subject)
define has_route(x):
    Route(x, via)
define positive(x, n):
    Holder(x, n) and n > 0
define cell(a, b, c):
    Cell(a, internal, b, c)
define routed_and_positive(x, n):
    has_route(x) and positive(x, n)
invariant positive_holders_are_ok:
    positive(x, n) implies Ok(x)
invariant routed_holders_are_positive:
    Holder(x, n) and has_route(x) implies positive(x, n)
invariant unrouted_holders_are_ok:
    Holder(x, _) and not has_route(x) implies Ok(x)
invariant diagonal_cells_are_ok:
    cell(x, x, #fixed) implies Ok(x)
invariant any_cell_is_ok:
    cell(x, _, _) implies Ok(x)
invariant routed_positive_holders_are_ok:
    routed_and_positive(x, n) implies Ok(x)
invariant positive_holdings_are_bounded:
    positive(x, n) implies n <= 100
transformation hold(x, n):
    admit Holder(x, n)
transformation route(x, via):
    admit Route(x, via)
transformation fill(a, internal, b, c):
    admit Cell(a, internal, b, c)
transformation approve(x):
    admit Ok(x)
",
    "program tagged_timestamp_join
predicate LeftAt(x: Subject, v: Timestamp)
predicate RightAt(x: Subject, v: Timestamp)
invariant instants_agree:
    LeftAt(x, v) implies RightAt(x, v)
transformation set_right_at(x, v):
    admit RightAt(x, v)
transformation set_left_at(x, v):
    admit LeftAt(x, v)
",
    "program tagged_duration_join
predicate LeftSpan(x: Subject, v: Duration)
predicate RightSpan(x: Subject, v: Duration)
invariant spans_agree:
    LeftSpan(x, v) implies RightSpan(x, v)
transformation set_right_span(x, v):
    admit RightSpan(x, v)
transformation set_left_span(x, v):
    admit LeftSpan(x, v)
",
    // A count under a cap: the target is a literal, so the sum cannot
    // meet a value it refuses, and its error query must still render.
    "program counted
predicate Cap(b: Subject, n: Decimal)
predicate Item(b: Subject, i: Subject)
invariant count_within_cap:
    Cap(b, n) implies sum(1 | Item(b, _)) <= n
transformation set_cap(b, n):
    admit Cap(b, n)
transformation add_item(b, i):
    admit Item(b, i)
",
    "program quantity_join
predicate Held(x: Subject, q: Decimal[MW])
predicate Booked(x: Subject, q: Decimal[MW])
predicate Standard(x: Subject)
invariant booked_as_held:
    Booked(x, q) implies Held(x, q)
invariant standard_holds_five:
    Standard(x) implies Held(x, 5 MW)
transformation hold(x, q):
    admit Held(x, q)
transformation book(x, q):
    admit Booked(x, q)
transformation standardise(x):
    admit Standard(x)
",
    "program quantity_edges
predicate LeQ(x: Subject, q: Decimal[MW])
predicate LtQ(x: Subject, q: Decimal[MW])
predicate GeQ(x: Subject, q: Decimal[MW])
predicate GtQ(x: Subject, q: Decimal[MW])
predicate Band(x: Subject, lo: Decimal[MW], hi: Decimal[MW])
invariant le_holds_at_zero:
    LeQ(x, q) implies 0 MW <= q
invariant lt_excludes_zero:
    LtQ(x, q) implies 0 MW < q
invariant ge_holds_at_zero:
    GeQ(x, q) implies q >= 0 MW
invariant gt_excludes_zero:
    GtQ(x, q) implies q > 0 MW
invariant band_is_ordered:
    Band(x, lo, hi) implies lo <= hi
transformation hold_le(x, q):
    admit LeQ(x, q)
transformation hold_lt(x, q):
    admit LtQ(x, q)
transformation hold_ge(x, q):
    admit GeQ(x, q)
transformation hold_gt(x, q):
    admit GtQ(x, q)
transformation band(x, lo, hi):
    admit Band(x, lo, hi)
",
    "program timestamp_edges
predicate AtOrBefore(x: Subject, s: Timestamp, e: Timestamp)
predicate StrictlyBefore(x: Subject, s: Timestamp, e: Timestamp)
predicate AtOrAfter(x: Subject, s: Timestamp, e: Timestamp)
predicate StrictlyAfter(x: Subject, s: Timestamp, e: Timestamp)
predicate Deadline(x: Subject, t: Timestamp)
invariant at_or_before_holds_at_equality:
    AtOrBefore(x, s, e) implies s at_or_before e
invariant strictly_before_excludes_equality:
    StrictlyBefore(x, s, e) implies s strictly_before e
invariant at_or_after_holds_at_equality:
    AtOrAfter(x, s, e) implies s at_or_after e
invariant strictly_after_excludes_equality:
    StrictlyAfter(x, s, e) implies s strictly_after e
invariant deadline_is_after_noon:
    Deadline(x, t) implies t strictly_after @2026-07-01T12:00:00Z
transformation hold_at_or_before(x, s, e):
    admit AtOrBefore(x, s, e)
transformation hold_strictly_before(x, s, e):
    admit StrictlyBefore(x, s, e)
transformation hold_at_or_after(x, s, e):
    admit AtOrAfter(x, s, e)
transformation hold_strictly_after(x, s, e):
    admit StrictlyAfter(x, s, e)
transformation set_deadline(x, t):
    admit Deadline(x, t)
",
    // The compiled `or`: the last conjunct of a consequent, each branch
    // a claim, an equality on a bound variable, or a conjunction with a
    // comparison; direct and through a definition whose parameter the
    // call binds. The kernel evaluates every branch, so the sweep holds
    // the truth, the witness and the errors to it.
    "program consequent_or
predicate A(x: Subject, k: Subject)
predicate B(x: Subject)
predicate C(x: Subject)
predicate Lim(x: Subject, q: Decimal)
define allowed(k):
    k = #a or k = #b
invariant either_record:
    A(x, _) implies (B(x) or C(x))
invariant vocabulary:
    A(x, k) implies allowed(k)
invariant vocabulary_inline:
    A(x, k) implies (k = #a or k = #b)
invariant under_limit_or_marked:
    A(x, _) implies ((Lim(x, q) and q <= 10) or C(x))
invariant after_a_claim:
    A(x, _) and Lim(x, q) implies (q <= 5 or C(x))
invariant either_evidence:
    A(x, _) implies (Lim(x, q) and (q <= 5 or C(x)))
transformation note(x, k):
    admit A(x, k)
transformation mark_b(x):
    admit B(x)
transformation mark_c(x):
    admit C(x)
transformation limit(x, q):
    admit Lim(x, q)
",
    // Under a sum: an `or` of equalities of one variable against distinct
    // literals, and a defined call with every argument bound. The kernel
    // counts a witness once per holding branch and once per distinct
    // projection of a call, so both shapes must count as the SQL does,
    // one per outer witness, over generated and governed states alike.
    "program sum_tests
predicate Cap(b: Subject, cap: Decimal)
predicate Line(b: Subject, status: Subject, v: Decimal)
predicate Open(b: Subject)
define live(b):
    Open(b) and not Line(b, #void, _)
invariant open_lines_capped:
    Cap(b, cap) implies sum(v | Line(b, s, v) and (s = #open or s = #held)) <= cap
invariant live_lines_capped:
    Cap(b, cap) implies sum(v | Line(b, _, v) and live(b)) <= cap
transformation set_cap(b, cap):
    admit Cap(b, cap)
transformation open(b):
    admit Open(b)
transformation line(b, status, v):
    admit Line(b, status, v)
",
    // An implication whose antecedent binds no row. Once a flag stands,
    // the consequent is checked, and a zero rate admitted before the flag
    // makes its division raise as the kernel's does.
    "program filter_only_implication
predicate Flag(x: Subject)
predicate Rate(m: Subject, d: Decimal)
predicate Note(x: Subject)
invariant flags_need_a_rate:
    (exists x: Flag(x)) implies (exists m: Rate(m, d) and 10 / d >= 0)
transformation note(x):
    admit Note(x)
transformation flag(x):
    admit Flag(x)
transformation rate(m, d):
    admit Rate(m, d)
transformation zero_rate(m):
    admit Rate(m, 0)
",
    // The same antecedent over a consequent that cannot raise: with
    // nothing flagged it holds whatever else is missing.
    "program filter_only_vacuous
predicate Flag(x: Subject)
predicate Marked(x: Subject)
predicate Note(x: Subject)
invariant flags_need_a_mark:
    (exists x: Flag(x)) implies Marked(_)
transformation note(x):
    admit Note(x)
transformation flag(x):
    admit Flag(x)
transformation mark(x):
    admit Marked(x)
",
];

#[tokio::test]
async fn every_hostile_fragment_agrees_with_the_kernel() {
    let mut agreed_errors = 0usize;
    for source in HOSTILE {
        let program = morpholog_surface::parse_program(source).expect("hostile fragment parses");
        agreed_errors += sweep(program).await;
    }
    // The range parity is only proven if some probe reached a kernel
    // range error and both stages reproduced it; `two_lines` puts one
    // at depth one on the range-extreme argument.
    assert!(
        agreed_errors > 0,
        "no probe reached a kernel range error; the sum-range parity went unexercised"
    );
}

/// Gallery programmes that must stay fully compilable, so the sweep never
/// silently goes empty. Others join automatically via
/// `every_whole_in_fragment_programme_is_swept`.
const MINIMUM_CORPUS: &[&str] = &[
    "settlement_netting",
    "verified_revenue",
    "double_entry_ledger",
    "approval_controls",
    "carbon_credit_provenance",
    "release_governance",
    "clinical_trial_enrolment",
    "biometric_identification_oversight",
];

pub(crate) fn whole_in_fragment() -> Vec<Program> {
    morpholog_examples::all_programs()
        .into_iter()
        .filter(|p| p.validated().is_ok_and(|v| compile_invariants(&v).is_ok()))
        .collect()
}

#[tokio::test]
async fn the_minimum_corpus_is_still_whole_in_fragment() {
    let qualifying: Vec<String> = whole_in_fragment().iter().map(|p| p.name.clone()).collect();
    for name in MINIMUM_CORPUS {
        assert!(
            qualifying.iter().any(|q| q == name),
            "`{name}` fell out of the compiled fragment; the differential floor eroded \
             (qualifying: {qualifying:?})"
        );
    }
}

#[tokio::test]
async fn every_whole_in_fragment_programme_agrees_with_the_kernel() {
    for program in whole_in_fragment() {
        let _ = sweep(program).await;
    }
}

// ============================================================
// Dirty history: the one-directional contract
// ============================================================

/// A total past the decimal range: under a floor of zero, two lines of
/// the largest decimal total exactly, and `>= 0` holds of that total.
/// The compiled check cannot hold the total, so it hands the binding to
/// the kernel, and both stages admit.
#[tokio::test]
async fn a_total_past_the_decimal_range_is_decided_alike_on_both_stages() {
    let program = morpholog_surface::parse_program(HOSTILE[0]).expect("two_lines parses");
    assert_eq!(program.name, "two_lines");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("two_lines is whole-in-fragment");
    let prepared = PreparedProgram::new(program.clone()).expect("valid");
    let pool = test_pool().await;
    reset_db(&pool).await;
    let floor = Transition {
        transformation_name: "set_floor".into(),
        args: vec![subj("x"), dec(0)],
        actor: test_actor(),
        decided_at: None,
    };
    let outcome = propose_against_pg(
        &pool,
        &PgProgram::new(PreparedProgram::new(program).expect("valid")),
        &Proposal::gateway(&floor),
    )
    .await
    .expect("sets the floor");
    assert!(matches!(outcome, PgProposalOutcome::Committed { .. }));
    let largest = morpholog_test_support::dec_str("79228162514264337593543950335");
    let probe = probe_raw(
        &pool,
        &prepared,
        &sql_set,
        "add_two",
        vec![subj("x"), largest],
    )
    .await;
    match probe {
        Ok(Probe::Observed(obs)) => assert!(
            matches!(obs.kernel, Some(Outcome::Accepted { .. })),
            "the exact total holds: {:?}",
            obs.kernel
        ),
        Ok(Probe::KernelErrorAgreed) => panic!("an exact total is no error"),
        Ok(Probe::BodyRejected) => panic!("the body admits"),
        Err(ProbeFailure::Disagreement(d)) => panic!("{d}"),
        Err(ProbeFailure::Kernel(e)) => panic!("body error {e:?}"),
        Err(ProbeFailure::Pg(e)) => panic!("pg error {e:?}"),
    }
}

/// Two units the declaration never named, from an older declaration, and
/// a row of the declared unit arriving in the delta. The wildcard
/// antecedent makes every admission check the whole rule, so the kernel
/// meets every row and raises on the first foreign one in its order. The
/// compiled check must name the same pair, which only its ordering keys
/// can guarantee. A foreign unit cannot arrive in the delta: admission
/// refuses it before any rule runs.
#[tokio::test]
async fn a_foreign_unit_is_the_kernels_error_naming_the_kernels_first_pair() {
    let program = morpholog_surface::parse_program(
        "program foreign_units
predicate Enabled(flag: Subject)
predicate Terms(x: Subject, q: Decimal[MW])
invariant quantity_is_positive:
    Enabled(_) and Terms(_, q) implies q > 0 MW
transformation enable_and_hold(flag, x, q):
    admit Enabled(flag)
    admit Terms(x, q)
",
    )
    .expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    reset_db(&pool).await;
    for (x, unit) in [("a", "EUR"), ("b", "GBP")] {
        sqlx::query(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in) VALUES ('Terms', $1, $2)",
        )
        .bind(serde_json::json!([
            {"type":"subject","value":x},
            {"type":"quantity","value":{"amount":"5","unit":unit}}
        ]))
        .bind(Uuid::nil())
        .execute(&pool)
        .await
        .expect("foreign-unit fixture insert");
    }
    let probe = probe_raw(
        &pool,
        &prepared,
        &sql_set,
        "enable_and_hold",
        vec![subj("f"), subj("c"), morpholog_test_support::qty("9", "MW")],
    )
    .await;
    match probe {
        Ok(Probe::KernelErrorAgreed) => {}
        Ok(Probe::BodyRejected) => panic!("the body admits"),
        Ok(Probe::Observed(obs)) => panic!("the kernel must error, got {:?}", obs.kernel),
        Err(ProbeFailure::Disagreement(d)) => panic!("{d}"),
        Err(ProbeFailure::Kernel(e)) => panic!("body error {e:?}"),
        Err(ProbeFailure::Pg(e)) => panic!("pg error {e:?}"),
    }
}

/// One act admits another predicate's row with the same arguments as
/// its own last admission. The error query places a row among its own
/// predicate's admissions, so the first of the two roundings that err (a
/// quantum that is not positive, its own per row), in statement order, is
/// the one it names.
#[tokio::test]
async fn error_order_does_not_confuse_equal_arguments_from_different_predicates() {
    let program = morpholog_surface::parse_program(
        "program predicate_collision
predicate Enabled(flag: Subject)
predicate Noise(x: Subject, q: Decimal[MW])
predicate Terms(x: Subject, q: Decimal[MW])
invariant scaled_quantity_is_positive:
    Enabled(_) and Terms(_, q) implies round(q / 1 MW, q / 1 MW - 79228162514264337593543950335 - 1) > 0
transformation enable_and_hold(flag, x1, q1, x2, q2):
    admit Enabled(flag)
    admit Noise(x2, q2)
    admit Terms(x1, q1)
    admit Terms(x2, q2)
",
    )
    .expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    reset_db(&pool).await;
    let probe = probe_raw(
        &pool,
        &prepared,
        &sql_set,
        "enable_and_hold",
        vec![
            subj("f"),
            subj("b"),
            morpholog_test_support::qty("79228162514264337593543950335", "MW"),
            subj("a"),
            morpholog_test_support::qty("79228162514264337593543950334", "MW"),
        ],
    )
    .await;
    match probe {
        Ok(Probe::KernelErrorAgreed) => {}
        Ok(Probe::BodyRejected) => panic!("the body admits"),
        Ok(Probe::Observed(obs)) => panic!("the kernel must error, got {:?}", obs.kernel),
        Err(ProbeFailure::Disagreement(d)) => panic!("{d}"),
        Err(ProbeFailure::Kernel(e)) => panic!("body error {e:?}"),
        Err(ProbeFailure::Pg(e)) => panic!("pg error {e:?}"),
    }
}

/// A value admitted under an older shape, at a position now declared
/// another kind, held on both sides of a join. The kernel binds and
/// compares the value it finds, so the mirrored row satisfies the rule;
/// the compiled join compares keys, which are the kernel's equality
/// whatever the declaration, so both stages admit too. Attacker
/// capability modelled: none; both rows are history, since admission
/// refuses such a value today.
#[tokio::test]
async fn a_join_over_an_old_shape_value_is_kernel_equality() {
    for (declared, stored) in [
        (
            "Decimal[MW]",
            serde_json::json!({"type":"subject","value":"legacy"}),
        ),
        (
            "Decimal",
            serde_json::json!({"type":"subject","value":"legacy"}),
        ),
        (
            "Subject",
            serde_json::json!({"type":"decimal","value":"1.0"}),
        ),
        ("Date", serde_json::json!({"type":"decimal","value":"1.0"})),
        (
            "Subject",
            serde_json::json!({"type":"collection","value":[{"type":"decimal","value":"1.0"}]}),
        ),
    ] {
        let program = morpholog_surface::parse_program(&format!(
            "program old_shape
predicate Old(x: Subject, q: {declared})
predicate Mirror(x: Subject, q: {declared})
predicate Checked(x: Subject)
invariant mirrored:
    Checked(x) and Old(x, q) implies Mirror(x, q)
transformation check(x):
    admit Checked(x)
"
        ))
        .expect("parses");
        let validated = program.validated().expect("validates");
        let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
        let prepared = PreparedProgram::new(program).expect("valid");
        let pool = test_pool().await;
        reset_db(&pool).await;
        for predicate in ["Old", "Mirror"] {
            insert_rows(
                &pool,
                predicate,
                &[serde_json::json!([{"type":"subject","value":"a"}, stored])],
            )
            .await;
        }
        match probe_raw(&pool, &prepared, &sql_set, "check", vec![subj("a")]).await {
            Ok(Probe::Observed(obs)) => {
                assert!(
                    matches!(obs.kernel, Some(Outcome::Accepted { .. })),
                    "{declared}: the kernel admits the mirror, got {:?}",
                    obs.kernel
                );
                assert_eq!(
                    summarise(&obs.stage1),
                    None,
                    "{declared}: whole-state check"
                );
                assert_eq!(summarise(&obs.stage2), None, "{declared}: case-bound check");
            }
            other => panic!("{declared}: all three admit, got {}", describe(other)),
        }
    }
}

/// Two spellings of one value in history, at a position of another kind
/// than the values: the kernel joins them as equal, and so must the key.
#[tokio::test]
async fn a_join_over_old_shape_values_of_two_scales_is_kernel_equality() {
    let program = morpholog_surface::parse_program(
        "program old_scales
predicate Old(x: Subject, q: Subject)
predicate Mirror(x: Subject, q: Subject)
predicate Checked(x: Subject)
invariant mirrored:
    Checked(x) and Old(x, q) implies Mirror(x, q)
transformation check(x):
    admit Checked(x)
",
    )
    .expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    reset_db(&pool).await;
    for (predicate, amount) in [("Old", "1.0"), ("Mirror", "1.00")] {
        sqlx::query(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in) VALUES ($1, $2, $3)",
        )
        .bind(predicate)
        .bind(serde_json::json!([{"type":"subject","value":"a"}, {"type":"decimal","value":amount}]))
        .bind(Uuid::nil())
        .execute(&pool)
        .await
        .expect("fixture insert");
    }
    match probe_raw(&pool, &prepared, &sql_set, "check", vec![subj("a")]).await {
        Ok(Probe::Observed(obs)) => {
            assert!(
                matches!(obs.kernel, Some(Outcome::Accepted { .. })),
                "{:?}",
                obs.kernel
            );
            assert_eq!(summarise(&obs.stage1), None, "whole-state check");
            assert_eq!(summarise(&obs.stage2), None, "case-bound check");
        }
        other => panic!("all three admit, got {}", describe(other)),
    }
}

/// A subject whose text would parse as a timestamp, at a timestamp
/// position, held in history. The kernel refuses to order it, and both
/// compiled checks report the kernel's own error.
#[tokio::test]
async fn a_subject_that_reads_as_a_timestamp_is_the_kernels_kind_error() {
    let program = morpholog_surface::parse_program(
        "program window
predicate Window(x: Subject, s: Timestamp, e: Timestamp)
predicate Checked(x: Subject)
invariant window_is_ordered:
    Checked(x) and Window(x, s, e) implies s strictly_before e
transformation check(x):
    admit Checked(x)
",
    )
    .expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    reset_db(&pool).await;
    insert_rows(
        &pool,
        "Window",
        &[serde_json::json!([
            {"type":"subject","value":"w"},
            {"type":"subject","value":"2026-01-01T00:00:00Z"},
            {"type":"timestamp","value":"2026-01-02T00:00:00Z"}
        ])],
    )
    .await;
    let probe = probe_raw(&pool, &prepared, &sql_set, "check", vec![subj("w")]).await;
    match probe {
        Ok(Probe::KernelErrorAgreed) => {}
        other => panic!(
            "the kernel errors and both stages agree, got {}",
            describe(other)
        ),
    }
}

/// A subject at a decimal position in history, ordered against a
/// literal: the kernel's error, on both stages.
#[tokio::test]
async fn a_subject_at_a_decimal_position_is_the_kernels_kind_error_when_ordered() {
    let program = morpholog_surface::parse_program(
        "program floor
predicate Level(x: Subject, n: Decimal)
predicate Checked(x: Subject)
invariant level_is_positive:
    Checked(x) and Level(x, n) implies n > 0
transformation check(x):
    admit Checked(x)
",
    )
    .expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    reset_db(&pool).await;
    insert_rows(
        &pool,
        "Level",
        &[serde_json::json!([{"type":"subject","value":"a"}, {"type":"subject","value":"5"}])],
    )
    .await;
    let probe = probe_raw(&pool, &prepared, &sql_set, "check", vec![subj("a")]).await;
    match probe {
        Ok(Probe::KernelErrorAgreed) => {}
        other => panic!(
            "the kernel errors and both stages agree, got {}",
            describe(other)
        ),
    }
}

/// A sum meeting a value it cannot take: the kernel's wording depends on
/// whether it was the sum's first value, and names the first such value
/// in its order. Each placement, on both stages: first summand, a later
/// one, and several.
#[tokio::test]
async fn a_sum_over_a_value_it_cannot_take_is_the_kernels_error_in_its_order() {
    let source = "program pots
predicate Cap(cap: Decimal)
predicate Pot(p: Subject, amount: Decimal)
invariant pots_within_cap:
    Cap(cap) implies sum(a | Pot(_, a)) <= cap
transformation add_pot(p, amount):
    admit Pot(p, amount)
transformation add_two(p, amount, q, other):
    admit Pot(p, amount)
    admit Pot(q, other)
transformation set_cap(cap):
    admit Cap(cap)
";
    let program = morpholog_surface::parse_program(source).expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    let subject = |s: &str| serde_json::json!({"type":"subject","value":s});
    let decimal = |s: &str| serde_json::json!({"type":"decimal","value":s});
    let mw = |s: &str| serde_json::json!({"type":"quantity","value":{"amount":s,"unit":"MW"}});
    // Every foreign value is history, since admission refuses one in the
    // proposal; the proposal's row is a decimal the sum can take.
    let cases: Vec<(&str, Vec<serde_json::Value>, &str, Vec<EvalValue>)> = vec![
        // History's foreign row is the sum's first value.
        (
            "first",
            vec![serde_json::json!([subject("a"), subject("legacy")])],
            "add_pot",
            vec![subj("p"), dec(1)],
        ),
        // History holds a decimal; its foreign row comes later.
        (
            "later",
            vec![
                serde_json::json!([subject("a"), decimal("1")]),
                serde_json::json!([subject("b"), subject("legacy")]),
            ],
            "add_pot",
            vec![subj("p"), dec(1)],
        ),
        // Two foreign rows in history: the first in the kernel's order.
        (
            "several",
            vec![
                serde_json::json!([subject("a"), decimal("1")]),
                serde_json::json!([subject("b"), subject("legacy")]),
                serde_json::json!([subject("c"), subject("other")]),
            ],
            "add_two",
            vec![subj("p"), dec(1), subj("q"), dec(2)],
        ),
        // A quantity first fixes the sum's kind, so the decimal after it
        // is the value the sum cannot mix.
        (
            "quantity first",
            vec![serde_json::json!([subject("c"), mw("1")])],
            "add_pot",
            vec![subj("p"), dec(1)],
        ),
        (
            "duration first",
            vec![serde_json::json!([subject("c"), {"type":"duration","value":"PT1H"}])],
            "add_pot",
            vec![subj("p"), dec(1)],
        ),
        (
            "quantity later",
            vec![
                serde_json::json!([subject("a"), decimal("1")]),
                serde_json::json!([subject("b"), mw("1")]),
            ],
            "add_pot",
            vec![subj("p"), dec(1)],
        ),
        (
            "two units",
            vec![
                serde_json::json!([subject("a"), mw("1")]),
                serde_json::json!([subject("b"), {"type":"quantity","value":{"amount":"1","unit":"GBP"}}]),
            ],
            "add_pot",
            vec![subj("p"), dec(1)],
        ),
        // Every value one quantity: the kernel's sum succeeds, and the
        // comparison with the decimal cap is what errors.
        (
            "one foreign kind throughout",
            vec![serde_json::json!([subject("a"), mw("1")])],
            "set_cap",
            vec![dec(50)],
        ),
    ];
    for (label, rows, transformation, args) in cases {
        reset_db(&pool).await;
        sqlx::query(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in) VALUES ('Cap', $1, $2)",
        )
        .bind(serde_json::json!([decimal("100")]))
        .bind(Uuid::nil())
        .execute(&pool)
        .await
        .expect("cap insert");
        for row in rows {
            sqlx::query(
                "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in) VALUES ('Pot', $1, $2)",
            )
            .bind(row)
            .bind(Uuid::nil())
            .execute(&pool)
            .await
            .expect("pot insert");
        }
        match probe_raw(&pool, &prepared, &sql_set, transformation, args).await {
            Ok(Probe::KernelErrorAgreed) => {}
            other => panic!(
                "{label}: the kernel errors and both stages agree, got {}",
                describe(other)
            ),
        }
    }
}

/// A sum whose values all share one quantity's unit: the kernel's sum
/// succeeds, so the invariant can hold or fail as written, and the
/// compiled check hands it to the kernel to say which. Every value is
/// history, as admission refuses a misfit in a proposal.
#[tokio::test]
async fn a_sum_over_values_of_one_other_kind_is_the_kernels_verdict() {
    let source = "program pots
predicate Cap(cap: Decimal)
predicate Pot(p: Subject, amount: Decimal)
invariant pots_within_cap:
    Cap(cap) implies sum(a | Pot(_, a)) <= cap
transformation drop_pot(p):
    retract Pot(p, _)
";
    let program = morpholog_surface::parse_program(source).expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    let mw = |s: &str| serde_json::json!({"type":"quantity","value":{"amount":s,"unit":"MW"}});
    let pot = |p: &str, a: &str| serde_json::json!([{"type":"subject","value":p}, mw(a)]);
    for (label, cap, admits) in [("holds", "100", true), ("fails", "1", false)] {
        reset_db(&pool).await;
        insert_rows(&pool, "Cap", &[serde_json::json!([mw(cap)])]).await;
        insert_rows(&pool, "Pot", &[pot("a", "2"), pot("b", "3")]).await;
        match probe_raw(&pool, &prepared, &sql_set, "drop_pot", vec![subj("b")]).await {
            Ok(Probe::Observed(obs)) => {
                assert_eq!(
                    matches!(obs.kernel, Some(Outcome::Accepted { .. })),
                    admits,
                    "{label}: the kernel's verdict, got {:?}",
                    obs.kernel
                );
                if let Err(d) = governed_contract(&obs) {
                    panic!("{label}: {d}");
                }
            }
            other => panic!("{label}: a verdict on both routes, got {}", describe(other)),
        }
    }
}

fn describe(probe: Result<Probe, ProbeFailure>) -> String {
    match probe {
        Ok(Probe::BodyRejected) => "a body rejection".to_string(),
        Ok(Probe::KernelErrorAgreed) => "an agreed kernel error".to_string(),
        Ok(Probe::Observed(obs)) => format!("an observed verdict {:?}", obs.kernel),
        Err(ProbeFailure::Kernel(e)) => format!("kernel error {e:?}"),
        Err(ProbeFailure::Pg(e)) => format!("pg error {e:?}"),
        Err(ProbeFailure::Disagreement(d)) => d,
    }
}

/// Attacker capability modelled: none. The dirty row stands in for history
/// admitted under an older programme or rule version, which commit-time
/// checking must tolerate.
#[tokio::test]
async fn dirty_history_blocks_only_the_writes_that_touch_it() {
    let program = morpholog_examples::double_entry_ledger::program();
    let validated = program.validated().expect("ledger validates");
    let sql_set = compile_invariants(&validated).expect("ledger is whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("ledger is valid");
    let pool = test_pool().await;
    reset_db(&pool).await;

    // One unbalanced legacy entry, bypassing the kernel.
    for (pred, args) in [
        (
            "JournalEntry",
            serde_json::json!([{"type":"subject","value":"e_dirty"}, {"type":"subject","value":"d0"}, {"type":"subject","value":"p0"}]),
        ),
        (
            "JournalLine",
            serde_json::json!([{"type":"subject","value":"e_dirty"}, {"type":"decimal","value":"1"}, {"type":"subject","value":"cash"}, {"type":"decimal","value":"100"}, {"type":"decimal","value":"0"}]),
        ),
    ] {
        sqlx::query("INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in) VALUES ($1, $2, $3)")
            .bind(pred)
            .bind(args)
            .bind(Uuid::nil())
            .execute(&pool)
            .await
            .expect("dirty fixture insert");
    }

    let balanced: Vec<EvalValue> = vec![
        subj("e_new"),
        date("2026-05-17"),
        subj("cash"),
        subj("rev"),
        dec(100),
    ];
    let obs = match probe_raw(&pool, &prepared, &sql_set, "post_simple_entry", balanced).await {
        Ok(Probe::Observed(obs)) => obs,
        other => panic!(
            "expected an observed probe, got {:?}",
            match other {
                Ok(Probe::BodyRejected) => "body rejection".to_string(),
                Ok(Probe::KernelErrorAgreed) => "an agreed kernel error".to_string(),
                Err(ProbeFailure::Kernel(e)) => format!("kernel error {e:?}"),
                Err(ProbeFailure::Pg(e)) => format!("pg error {e:?}"),
                Err(ProbeFailure::Disagreement(d)) => d,
                Ok(Probe::Observed(_)) => unreachable!(),
            }
        ),
    };

    // The kernel and the case-bound check both admit a write that leaves
    // the inherited bad row alone. The whole-state check refuses it: the
    // one place the three may lawfully differ.
    assert!(
        matches!(obs.kernel, Some(Outcome::Accepted { .. })),
        "the kernel admits the non-worsening write; got {:?}",
        obs.kernel
    );
    assert!(
        obs.stage2.is_none(),
        "the case-bound check admits the non-worsening write; got {:?}",
        summarise(&obs.stage2)
    );
    assert_eq!(
        summarise(&obs.stage1).as_deref(),
        Some("balanced_posted_entry v1"),
        "the whole-state check refuses on the inherited entry"
    );

    // A WORSENING write still refuses everywhere: the divergence never
    // runs the other way.
    let unbalanced: Vec<EvalValue> = vec![
        subj("e_worse"),
        date("2026-05-17"),
        subj("cash"),
        dec(100),
        subj("pay"),
        dec(60),
        subj("tax"),
        dec(30),
    ];
    let Ok(Probe::Observed(obs)) =
        probe_raw(&pool, &prepared, &sql_set, "post_split_entry", unbalanced).await
    else {
        panic!("expected an observed probe for the worsening write")
    };
    assert_stage1_keeps_kernel_identity(&obs);
    governed_contract(&obs).expect("the worsening write refuses everywhere, with one identity");
}

/// On any history, the full check keeps the kernel's rejection identity:
/// rule name, version, and witness variable set. Returns the rule name
/// for the caller's own pin.
fn assert_stage1_keeps_kernel_identity(obs: &ProbeObservation) -> String {
    let Some(Outcome::Rejected {
        reason:
            RejectionReason::Invariant {
                name,
                version,
                witness,
                ..
            },
    }) = &obs.kernel
    else {
        panic!("the kernel must refuse here");
    };
    let s1 = obs
        .stage1
        .as_ref()
        .expect("the full check must refuse alongside the kernel");
    assert_eq!(&s1.name, name, "stage 1 keeps the kernel's rule name");
    assert_eq!(
        s1.version, *version,
        "stage 1 keeps the kernel's rule version"
    );
    let s1_vars: Vec<_> = s1.witness.iter().map(|w| &w.var).collect();
    let k_vars: Vec<_> = witness.iter().map(|w| &w.var).collect();
    assert_eq!(
        s1_vars, k_vars,
        "stage 1 keeps the kernel's witness variables"
    );
    name.to_string()
}

/// Reports how much of the gallery compiles, without pinning a count. What
/// is pinned: every refusal names a real invariant of its programme.
#[test]
fn compile_coverage_census_attributes_every_refusal() {
    let mut compiled_count = 0usize;
    let mut refused_count = 0usize;
    for program in morpholog_examples::all_programs() {
        let validated = program.validated().expect("gallery programme validates");
        match compile_invariants(&validated) {
            Ok(set) => compiled_count += set.invariants.len(),
            Err(refusals) => {
                for refusal in &refusals {
                    assert!(
                        program
                            .invariants
                            .iter()
                            .any(|i| i.name == refusal.invariant),
                        "refusal names `{}`, which `{}` does not declare",
                        refusal.invariant,
                        program.name
                    );
                }
                compiled_count += program.invariants.len() - refusals.len();
                refused_count += refusals.len();
            }
        }
    }
    assert!(
        compiled_count > 0 && refused_count > 0,
        "anti-vacuity: the gallery exercises both sides of the fragment \
         (compiled {compiled_count}, refused {refused_count})"
    );
}

// ============================================================
// Orderings anywhere in a scope: the error the kernel meets first
// ============================================================

/// Two rows the kernel loads in the order given: loaded rows are read by
/// argument hash, so the labels are chosen until the first row's hash
/// sorts first. `make` builds both rows from two subject labels.
async fn rows_in_load_order(
    pool: &PgPool,
    make: impl Fn(&str, &str) -> (serde_json::Value, serde_json::Value),
) -> (serde_json::Value, serde_json::Value) {
    for (a, b) in [
        ("a", "b"),
        ("b", "a"),
        ("c", "d"),
        ("d", "c"),
        ("e", "f"),
        ("f", "e"),
    ] {
        let (first, second) = make(a, b);
        let ordered: bool = sqlx::query_scalar(
            "SELECT morpholog.claim_digest($1::jsonb) < morpholog.claim_digest($2::jsonb)",
        )
        .bind(&first)
        .bind(&second)
        .fetch_one(pool)
        .await
        .expect("digest order");
        if ordered {
            return (first, second);
        }
    }
    panic!("no label pair loads in the wanted order");
}

async fn insert_rows(pool: &PgPool, predicate: &str, rows: &[serde_json::Value]) {
    for row in rows {
        sqlx::query(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in) VALUES ($1, $2, $3)",
        )
        .bind(predicate)
        .bind(row)
        .bind(Uuid::nil())
        .execute(pool)
        .await
        .expect("fixture insert");
    }
}

fn subject(label: &str) -> serde_json::Value {
    serde_json::json!({"type": "subject", "value": label})
}

fn decimal(text: &str) -> serde_json::Value {
    serde_json::json!({"type": "decimal", "value": text})
}

fn instant(text: &str) -> serde_json::Value {
    serde_json::json!({"type": "timestamp", "value": text})
}

/// Stage the enabling act and demand that the kernel raised and both
/// compiled stages named the same error.
async fn expect_kernel_error_agreed(source: &str, transformation: &str, args: Vec<EvalValue>) {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(source).expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("valid");
    match probe_raw(&pool, &prepared, &sql_set, transformation, args).await {
        Ok(Probe::KernelErrorAgreed) => {}
        Ok(Probe::BodyRejected) => panic!("the body admits"),
        Ok(Probe::Observed(obs)) => panic!("the kernel must error, got {:?}", obs.kernel),
        Err(ProbeFailure::Disagreement(d)) => panic!("{d}"),
        Err(ProbeFailure::Kernel(e)) => panic!("body error {e:?}"),
        Err(ProbeFailure::Pg(e)) => panic!("pg error {e:?}"),
    }
}

/// The consequent is evaluated whole for each antecedent row: an error
/// in its second comparison on the first row wins over an error in its
/// first comparison on the second row.
#[tokio::test]
async fn a_consequents_later_comparison_on_an_earlier_row_raises_first() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let (first, second) = rows_in_load_order(&pool, |a, b| {
        (
            serde_json::json!([subject(a), decimal("1"), instant("2026-01-01T00:00:00Z")]),
            serde_json::json!([subject(b), subject("lo_of_the_second_row"), decimal("1")]),
        )
    })
    .await;
    insert_rows(&pool, "Band", &[first, second]).await;
    expect_kernel_error_agreed(
        "program crossed_consequent
predicate Enabled(flag: Subject)
predicate Band(x: Subject, lo: Decimal, hi: Decimal)
invariant band_is_a_band:
    Enabled(_) and Band(x, lo, hi) implies (0 <= lo and 0 < hi)
transformation enable(flag):
    admit Enabled(flag)
",
        "enable",
        vec![subj("f")],
    )
    .await;
}

/// On one row where both of a consequent's comparisons raise, the
/// kernel names the first. Two things keep the compiled check right,
/// and only breaking both makes this fail: the probes of a scope are
/// asked in order, and a later probe carries the earlier clause, which
/// is null where the earlier comparison raised.
#[tokio::test]
async fn a_consequents_first_comparison_is_named_when_both_raise_on_one_row() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    insert_rows(
        &pool,
        "Band",
        &[serde_json::json!([
            subject("x"),
            subject("lo_is_a_subject"),
            instant("2026-01-01T00:00:00Z")
        ])],
    )
    .await;
    expect_kernel_error_agreed(
        "program both_raise
predicate Enabled(flag: Subject)
predicate Band(x: Subject, lo: Decimal, hi: Decimal)
invariant band_is_a_band:
    Enabled(_) and Band(x, lo, hi) implies (0 <= lo and 0 < hi)
transformation enable(flag):
    admit Enabled(flag)
",
        "enable",
        vec![subj("f")],
    )
    .await;
}

/// A conjunction is evaluated stage by stage: an error in the first
/// comparison on the second row wins over an error in the second
/// comparison on the first row.
#[tokio::test]
async fn an_antecedents_earlier_comparison_on_a_later_row_raises_first() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let (first, second) = rows_in_load_order(&pool, |a, b| {
        (
            serde_json::json!([subject(a), decimal("1"), instant("2026-01-01T00:00:00Z")]),
            serde_json::json!([subject(b), subject("lo_of_the_second_row"), decimal("1")]),
        )
    })
    .await;
    insert_rows(&pool, "Band", &[first, second]).await;
    expect_kernel_error_agreed(
        "program crossed_antecedent
predicate Enabled(flag: Subject)
predicate Band(x: Subject, lo: Decimal, hi: Decimal)
predicate Ok(x: Subject)
invariant a_band_is_ok:
    Enabled(_) and Band(x, lo, hi) and 0 <= lo and 0 < hi implies Ok(x)
transformation enable(flag):
    admit Enabled(flag)
",
        "enable",
        vec![subj("f")],
    )
    .await;
}

/// A nested implication under a conjunction is evaluated whole for each
/// enclosing row, so the first row's inner error wins whatever its
/// stage.
#[tokio::test]
async fn a_nested_implications_error_on_the_first_enclosing_row_raises_first() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let (first_outer, second_outer) = rows_in_load_order(&pool, |a, b| {
        (
            serde_json::json!([subject(a)]),
            serde_json::json!([subject(b)]),
        )
    })
    .await;
    let x1 = first_outer[0]["value"].as_str().unwrap().to_string();
    let x2 = second_outer[0]["value"].as_str().unwrap().to_string();
    insert_rows(&pool, "Outer", &[first_outer.clone(), second_outer.clone()]).await;
    insert_rows(
        &pool,
        "Band",
        &[
            serde_json::json!([subject(&x1), decimal("1"), instant("2026-01-01T00:00:00Z")]),
            serde_json::json!([
                subject(&x2),
                subject("lo_of_the_second_outer"),
                decimal("1")
            ]),
        ],
    )
    .await;
    expect_kernel_error_agreed(
        "program crossed_nested
predicate Enabled(flag: Subject)
predicate Outer(x: Subject)
predicate Band(x: Subject, lo: Decimal, hi: Decimal)
predicate Ok(x: Subject)
invariant outer_bands_are_bands:
    Enabled(_) and Outer(x) and (Band(x, lo, hi) implies (0 <= lo and 0 < hi)) implies Ok(x)
transformation enable(flag):
    admit Enabled(flag)
",
        "enable",
        vec![subj("f")],
    )
    .await;
}

/// An ordering after a join in a consequent: the error is read from
/// the joined row, the laytime and biometric shape.
#[tokio::test]
async fn an_ordering_after_a_join_in_a_consequent_names_the_joined_row() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    insert_rows(
        &pool,
        "Seen",
        &[serde_json::json!([
            subject("m1"),
            subject("u1"),
            instant("2026-01-02T00:00:00Z")
        ])],
    )
    .await;
    insert_rows(
        &pool,
        "Started",
        &[serde_json::json!([
            subject("u1"),
            subject("not_an_instant")
        ])],
    )
    .await;
    expect_kernel_error_agreed(
        "program consequent_join_ordering
predicate Enabled(flag: Subject)
predicate Started(u: Subject, at: Timestamp)
predicate Seen(m: Subject, u: Subject, at: Timestamp)
invariant seen_after_start:
    Enabled(_) and Seen(m, u, at) implies (Started(u, started) and started at_or_before at)
transformation enable(flag):
    admit Enabled(flag)
",
        "enable",
        vec![subj("f")],
    )
    .await;
}

/// The in-force selector written by hand: an ordering in the
/// antecedent followed by a negated existence whose body orders again.
/// A foreign value in the later version raises inside the negation; one
/// in the selected version raises at the antecedent's own comparison.
#[tokio::test]
async fn the_in_force_selector_raises_where_the_kernel_does() {
    const SELECTOR: &str = "program in_force_by_hand
predicate Enabled(flag: Subject)
predicate Ask(k: Subject, as_of: Timestamp)
predicate Terms(k: Subject, effective_from: Timestamp, v: Decimal)
predicate Good(k: Subject)
invariant in_force_terms_are_good:
    Enabled(_) and Ask(k, as_of) and Terms(k, ef, _) and ef at_or_before as_of and not (exists later: Terms(k, later, _) and later at_or_before as_of and later strictly_after ef) implies Good(k)
transformation enable(flag):
    admit Enabled(flag)
";
    let pool = test_pool().await;
    for dirty in ["later", "selected"] {
        reset_db(&pool).await;
        insert_rows(
            &pool,
            "Ask",
            &[serde_json::json!([
                subject("k1"),
                instant("2026-06-01T00:00:00Z")
            ])],
        )
        .await;
        let rows = if dirty == "later" {
            vec![
                serde_json::json!([subject("k1"), instant("2026-01-01T00:00:00Z"), decimal("1")]),
                serde_json::json!([subject("k1"), subject("not_an_instant"), decimal("2")]),
            ]
        } else {
            vec![serde_json::json!([
                subject("k1"),
                subject("not_an_instant"),
                decimal("1")
            ])]
        };
        insert_rows(&pool, "Terms", &rows).await;
        expect_kernel_error_agreed(SELECTOR, "enable", vec![subj("f")]).await;
    }
}

/// A scope with no sources of its own: a filter-only antecedent whose
/// only raising sits inside a nested `exists`, and a top-level negation
/// of the same. The error query has no FROM item and no order to give;
/// the raising still reaches the kernel's error.
#[tokio::test]
async fn a_source_less_scope_raises_where_the_kernel_does() {
    let pool = test_pool().await;
    for source in [
        "program filter_only_antecedent
predicate Enabled(flag: Subject)
predicate Band(x: Subject, lo: Decimal, hi: Decimal)
predicate Marked(x: Subject)
invariant a_band_marks:
    (exists x: Enabled(_) and Band(x, lo, hi) and 0 <= lo) implies Marked(_)
transformation enable(flag):
    admit Enabled(flag)
",
        "program negated_existence
predicate Enabled(flag: Subject)
predicate Band(x: Subject, lo: Decimal, hi: Decimal)
invariant no_band:
    not (exists x: Enabled(_) and Band(x, lo, hi) and 0 <= lo)
transformation enable(flag):
    admit Enabled(flag)
",
    ] {
        reset_db(&pool).await;
        insert_rows(
            &pool,
            "Band",
            &[serde_json::json!([
                subject("x"),
                subject("lo_is_a_subject"),
                decimal("1")
            ])],
        )
        .await;
        expect_kernel_error_agreed(source, "enable", vec![subj("f")]).await;
    }
}

/// A sum-closing antecedent followed by a raising consequent: the
/// antecedent's LATERAL item serves both the truth query and the lifted
/// consequent probe, once.
#[tokio::test]
async fn an_antecedent_sum_and_a_raising_consequent_share_one_lateral() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    insert_rows(
        &pool,
        "Line",
        &[serde_json::json!([
            subject("b"),
            subject("side"),
            decimal("1")
        ])],
    )
    .await;
    insert_rows(
        &pool,
        "Limit",
        &[serde_json::json!([
            subject("b"),
            subject("limit_is_a_subject")
        ])],
    )
    .await;
    insert_rows(
        &pool,
        "Cap",
        &[serde_json::json!([subject("b"), decimal("5")])],
    )
    .await;
    expect_kernel_error_agreed(
        "program sum_then_ordering
predicate Enabled(flag: Subject)
predicate Cap(b: Subject, cap: Decimal)
predicate Line(b: Subject, side: Subject, v: Decimal)
predicate Limit(b: Subject, limit: Decimal)
invariant capped_within_limit:
    Enabled(_) and Cap(b, cap) and sum(v | Line(b, _, v)) <= cap implies (Limit(b, limit) and cap <= limit)
transformation enable(flag):
    admit Enabled(flag)
transformation set_cap(b, cap):
    admit Cap(b, cap)
",
        "enable",
        vec![subj("f")],
    )
    .await;
}

/// A nested implication's own antecedent matches several rows for one
/// enclosing row: its consequent is evaluated whole for each of them in
/// order, so the first row's second comparison wins over the second
/// row's first.
#[tokio::test]
async fn a_nested_implications_consequent_is_evaluated_whole_per_inner_row() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    insert_rows(&pool, "Outer", &[serde_json::json!([subject("x")])]).await;
    let (first, second) = rows_in_load_order(&pool, |a, b| {
        (
            serde_json::json!([
                subject("x"),
                subject(a),
                decimal("1"),
                instant("2026-01-01T00:00:00Z")
            ]),
            serde_json::json!([
                subject("x"),
                subject(b),
                subject("lo_is_a_subject"),
                decimal("1")
            ]),
        )
    })
    .await;
    insert_rows(&pool, "Band", &[first, second]).await;
    expect_kernel_error_agreed(
        "program crossed_inner_rows
predicate Enabled(flag: Subject)
predicate Outer(x: Subject)
predicate Band(x: Subject, row: Subject, lo: Decimal, hi: Decimal)
predicate Ok(x: Subject)
invariant outer_bands_are_bands:
    Enabled(_) and Outer(x) and (Band(x, row, lo, hi) implies (0 <= lo and 0 < hi)) implies Ok(x)
transformation enable(flag):
    admit Enabled(flag)
",
        "enable",
        vec![subj("f")],
    )
    .await;
}

/// A subject at a date position in history, ordered against a date: the
/// kernel's kind error, on both stages.
#[tokio::test]
async fn a_subject_that_reads_as_a_date_is_the_kernels_kind_error() {
    let program = morpholog_surface::parse_program(
        "program period
predicate Period(x: Subject, opened: Date, closed: Date)
predicate Checked(x: Subject)
invariant period_is_ordered:
    Checked(x) and Period(x, opened, closed) implies opened on_or_before closed
transformation check(x):
    admit Checked(x)
",
    )
    .expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    reset_db(&pool).await;
    insert_rows(
        &pool,
        "Period",
        &[serde_json::json!([
            {"type":"subject","value":"p"},
            {"type":"subject","value":"2026-01-01"},
            {"type":"date","value":"2026-01-02"}
        ])],
    )
    .await;
    let probe = probe_raw(&pool, &prepared, &sql_set, "check", vec![subj("p")]).await;
    match probe {
        Ok(Probe::KernelErrorAgreed) => {}
        other => panic!(
            "the kernel errors and both stages agree, got {}",
            describe(other)
        ),
    }
}

// ============================================================
// Defined calls: the body's errors in the kernel's order
// ============================================================

/// Two caller rows, each calling a body with two comparisons, crossing
/// their errors: the first caller's second comparison wins, since the
/// kernel evaluates the body whole per caller binding. Once through a
/// direct call, once through a definition that calls the definition.
#[tokio::test]
async fn a_calls_body_raises_per_caller_row_in_order() {
    let pool = test_pool().await;
    for (label, invariant) in [
        (
            "direct",
            "    Enabled(_) and Holder(x) and band(x) implies Ok(x)",
        ),
        (
            "nested",
            "    Enabled(_) and Holder(x) and outer_band(x) implies Ok(x)",
        ),
    ] {
        reset_db(&pool).await;
        let (first, second) = rows_in_load_order(&pool, |a, b| {
            (
                serde_json::json!([subject(a)]),
                serde_json::json!([subject(b)]),
            )
        })
        .await;
        let x1 = first[0]["value"].as_str().unwrap().to_string();
        let x2 = second[0]["value"].as_str().unwrap().to_string();
        insert_rows(&pool, "Holder", &[first.clone(), second.clone()]).await;
        insert_rows(
            &pool,
            "Band",
            &[
                serde_json::json!([subject(&x1), decimal("1"), instant("2026-01-01T00:00:00Z")]),
                serde_json::json!([subject(&x2), subject("lo_is_a_subject"), decimal("1")]),
            ],
        )
        .await;
        let source = format!(
            "program crossed_callers_{label}
predicate Enabled(flag: Subject)
predicate Holder(x: Subject)
predicate Band(x: Subject, lo: Decimal, hi: Decimal)
predicate Ok(x: Subject)
define band(x):
    Band(x, lo, hi) and 0 <= lo and 0 < hi
define outer_band(x):
    band(x)
invariant bands_are_ok:
{invariant}
transformation enable(flag):
    admit Enabled(flag)
"
        );
        expect_kernel_error_agreed(&source, "enable", vec![subj("f")]).await;
    }
}

/// The generated in-force selector called from an antecedent, dirtied
/// in the version the negation searches and, separately, in the version
/// the selector picks: two positions of the body's error plan.
#[tokio::test]
async fn the_generated_selector_raises_where_the_kernel_does() {
    const SELECTOR: &str = "program generated_selector
predicate Enabled(flag: Subject)
predicate Ask(trade: Subject, as_of: Timestamp)
predicate Terms(trade: Subject, effective_from: Timestamp, qty: Decimal)
    effective by (trade) on (effective_from)
predicate Good(trade: Subject, qty: Decimal)
invariant asked_terms_are_good:
    Enabled(_) and Ask(trade, as_of) and terms_in_force_on(trade, as_of, qty) implies Good(trade, qty)
transformation enable(flag):
    admit Enabled(flag)
";
    let pool = test_pool().await;
    for dirty in ["later", "selected"] {
        reset_db(&pool).await;
        insert_rows(
            &pool,
            "Ask",
            &[serde_json::json!([
                subject("t1"),
                instant("2026-06-01T00:00:00Z")
            ])],
        )
        .await;
        let rows = if dirty == "later" {
            vec![
                serde_json::json!([subject("t1"), instant("2026-01-01T00:00:00Z"), decimal("1")]),
                serde_json::json!([subject("t1"), subject("not_an_instant"), decimal("2")]),
            ]
        } else {
            vec![serde_json::json!([
                subject("t1"),
                subject("not_an_instant"),
                decimal("1")
            ])]
        };
        insert_rows(&pool, "Terms", &rows).await;
        expect_kernel_error_agreed(SELECTOR, "enable", vec![subj("f")]).await;
    }
}

/// Two internal witnesses projecting to one caller binding, then an
/// ordering over what the caller bound: the compiled check inlines the
/// body's joins, and the duplicate changes neither the verdict nor which
/// error is first.
#[tokio::test]
async fn duplicate_internal_witnesses_change_nothing_the_caller_sees() {
    const SOURCE: &str = "program duplicate_witnesses
predicate Enabled(flag: Subject)
predicate Route(x: Subject, via: Subject)
predicate Holder(x: Subject, n: Decimal)
predicate Ok(x: Subject)
define has_route(x):
    Route(x, via)
invariant routed_holders_are_positive:
    Enabled(_) and Holder(x, n) and has_route(x) implies n > 0
transformation enable(flag):
    admit Enabled(flag)
";
    let pool = test_pool().await;
    for n in [decimal("5"), subject("n_is_a_subject")] {
        reset_db(&pool).await;
        insert_rows(
            &pool,
            "Route",
            &[
                serde_json::json!([subject("x"), subject("via_1")]),
                serde_json::json!([subject("x"), subject("via_2")]),
            ],
        )
        .await;
        insert_rows(
            &pool,
            "Holder",
            &[serde_json::json!([subject("x"), n.clone()])],
        )
        .await;
        let program = morpholog_surface::parse_program(SOURCE).expect("parses");
        let validated = program.validated().expect("validates");
        let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
        let prepared = PreparedProgram::new(program).expect("valid");
        match probe_raw(&pool, &prepared, &sql_set, "enable", vec![subj("f")]).await {
            Ok(Probe::KernelErrorAgreed) => assert_eq!(n["type"], "subject"),
            Ok(Probe::Observed(obs)) => {
                assert_eq!(n["type"], "decimal");
                governed_contract(&obs).expect("the three agree");
            }
            other => panic!("{}", describe(other)),
        }
    }
}

/// Two antecedent rows failing the consequent at different depths: one
/// finds no joined row, the other joins and fails the comparison, so
/// their witnesses carry different variables. The kernel reports the
/// first in its state order, and so must the compiled check.
#[tokio::test]
async fn the_reported_violation_is_the_kernels_first() {
    const SOURCE: &str = "program first_violation
predicate Enabled(flag: Subject)
predicate A(x: Subject)
predicate B(x: Subject, y: Decimal)
invariant joined_rows_are_positive:
    Enabled(_) and A(x) implies B(x, y) and y > 0
transformation enable(flag):
    admit Enabled(flag)
";
    let pool = test_pool().await;
    let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
    for pair in names.chunks(2) {
        for (joined, unjoined) in [(pair[0], pair[1]), (pair[1], pair[0])] {
            reset_db(&pool).await;
            insert_rows(
                &pool,
                "A",
                &[
                    serde_json::json!([subject(joined)]),
                    serde_json::json!([subject(unjoined)]),
                ],
            )
            .await;
            insert_rows(
                &pool,
                "B",
                &[serde_json::json!([subject(joined), decimal("-1")])],
            )
            .await;
            let program = morpholog_surface::parse_program(SOURCE).expect("parses");
            let validated = program.validated().expect("validates");
            let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
            let prepared = PreparedProgram::new(program).expect("valid");
            match probe_raw(&pool, &prepared, &sql_set, "enable", vec![subj("f")]).await {
                Ok(Probe::Observed(obs)) => governed_contract(&obs)
                    .unwrap_or_else(|msg| panic!("joined {joined}, unjoined {unjoined}: {msg}")),
                other => panic!("{}", describe(other)),
            };
        }
    }
}

/// Two rows start the consequent and only one reaches its second
/// conjunct: the kernel's witness is the first row of the longest prefix
/// that matched, so it names the value that got furthest, whichever
/// starts first.
#[tokio::test]
async fn the_witness_reads_the_longest_prefix_that_matched() {
    const SOURCE: &str = "program longest_prefix
predicate Enabled(flag: Subject)
predicate A(x: Subject)
predicate B(x: Subject, y: Subject)
predicate C(y: Subject, z: Decimal)
invariant chains_end_positive:
    Enabled(_) and A(x) implies B(x, y) and C(y, z) and z > 0
transformation enable(flag):
    admit Enabled(flag)
";
    let pool = test_pool().await;
    for (reached, stopped) in [("y1", "y2"), ("y2", "y1")] {
        reset_db(&pool).await;
        insert_rows(&pool, "A", &[serde_json::json!([subject("p")])]).await;
        insert_rows(
            &pool,
            "B",
            &[
                serde_json::json!([subject("p"), subject(reached)]),
                serde_json::json!([subject("p"), subject(stopped)]),
            ],
        )
        .await;
        insert_rows(
            &pool,
            "C",
            &[serde_json::json!([subject(reached), decimal("-1")])],
        )
        .await;
        let program = morpholog_surface::parse_program(SOURCE).expect("parses");
        let validated = program.validated().expect("validates");
        let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
        let prepared = PreparedProgram::new(program).expect("valid");
        match probe_raw(&pool, &prepared, &sql_set, "enable", vec![subj("f")]).await {
            Ok(Probe::Observed(obs)) => {
                governed_contract(&obs).unwrap_or_else(|msg| panic!("reached {reached}: {msg}"))
            }
            other => panic!("{}", describe(other)),
        };
    }
}

// ============================================================
// Defined calls: the diagnosis enters the call's frame
// ============================================================

/// Probe `enable` over `rows` and hold the compiled witness to the
/// kernel's.
async fn probe_enable(
    pool: &PgPool,
    program: Program,
    rows: &[(&str, Vec<serde_json::Value>)],
) -> Box<ProbeObservation> {
    reset_db(pool).await;
    for (predicate, values) in rows {
        insert_rows(pool, predicate, values).await;
    }
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("valid");
    let obs = match probe_raw(pool, &prepared, &sql_set, "enable", vec![subj("f")]).await {
        Ok(Probe::Observed(obs)) => obs,
        other => panic!("{}", describe(other)),
    };
    governed_contract(&obs).unwrap_or_else(|msg| panic!("{rows:?}: {msg}"));
    obs
}

/// [`probe_enable`], then pin which variables the kernel reported, so the
/// state is known to reach the scope the caller means.
async fn assert_diagnosis(
    pool: &PgPool,
    program: Program,
    rows: &[(&str, Vec<serde_json::Value>)],
    expected: &[&str],
) {
    let obs = probe_enable(pool, program, rows).await;
    let Some(Outcome::Rejected {
        reason: RejectionReason::Invariant { witness, .. },
    }) = &obs.kernel
    else {
        panic!("{rows:?}: expected an invariant rejection");
    };
    let vars: Vec<&str> = witness.iter().map(|w| w.var.as_str()).collect();
    assert_eq!(vars, expected, "{rows:?}");
}

const FRAME_SOURCE: &str = "program frames
predicate Enabled(flag: Subject)
predicate A(x: Subject)
predicate Pair(x: Subject, y: Subject)
predicate B(x: Subject, y: Subject)
predicate Holder(item: Subject, amount: Decimal)
predicate Link(o: Subject, mid: Subject)
define positive(item):
    Holder(item, amount) and amount > 0
define positive_through(o):
    Link(o, mid) and positive(mid)
define positive_x(x):
    Holder(x, n) and n > 0
invariant renamed:
    Enabled(_) and A(x) implies positive(x)
invariant nested:
    Enabled(_) and A(x) implies positive_through(x)
invariant respelled:
    Enabled(_) and Pair(x, y) implies positive_x(y)
invariant two_scopes:
    Enabled(_) and A(x) implies B(x, y) and positive(y)
invariant under_exists:
    Enabled(_) and A(x) implies (exists m: Holder(x, m) and positive(x))
transformation enable(flag):
    admit Enabled(flag)
";

/// The programme with every invariant but `keep` removed.
fn only(keep: &str) -> Program {
    let mut program = morpholog_surface::parse_program(FRAME_SOURCE).expect("parses");
    program.invariants.retain(|inv| inv.name.as_str() == keep);
    program
}

/// A failing call reports the callee's frame: its parameter, named
/// differently from the caller's variable, and what the body bound before
/// it failed. A body that fails earlier binds less.
#[tokio::test]
async fn a_failing_call_reports_the_callees_frame() {
    let pool = test_pool().await;
    let a = ("A", vec![serde_json::json!([subject("p")])]);
    assert_diagnosis(
        &pool,
        only("renamed"),
        &[
            a.clone(),
            (
                "Holder",
                vec![serde_json::json!([subject("p"), decimal("-1")])],
            ),
        ],
        &["amount", "item"],
    )
    .await;
    assert_diagnosis(&pool, only("renamed"), &[a], &["item"]).await;
}

/// A call failing inside a nested call reports the inner frame only.
#[tokio::test]
async fn a_nested_call_reports_the_innermost_frame() {
    let pool = test_pool().await;
    assert_diagnosis(
        &pool,
        only("nested"),
        &[
            ("A", vec![serde_json::json!([subject("p")])]),
            (
                "Link",
                vec![serde_json::json!([subject("p"), subject("q")])],
            ),
            (
                "Holder",
                vec![serde_json::json!([subject("q"), decimal("-1")])],
            ),
        ],
        &["amount", "item"],
    )
    .await;
}

/// A parameter spelled like a caller variable is another variable: the
/// witness's `x` is the callee's, bound to the caller's `y`.
#[tokio::test]
async fn a_parameter_spelled_like_a_caller_variable_is_the_callees() {
    let pool = test_pool().await;
    assert_diagnosis(
        &pool,
        only("respelled"),
        &[
            (
                "Pair",
                vec![serde_json::json!([subject("p"), subject("q")])],
            ),
            (
                "Holder",
                vec![serde_json::json!([subject("q"), decimal("-1")])],
            ),
        ],
        &["n", "x"],
    )
    .await;
}

/// One invariant, two witness namespaces: the failing path picks the
/// scope. Failing at the join reports the caller's variables; failing
/// inside the call reports the callee's.
#[tokio::test]
async fn the_failing_path_picks_the_witness_scope() {
    let pool = test_pool().await;
    let a = ("A", vec![serde_json::json!([subject("p")])]);
    assert_diagnosis(&pool, only("two_scopes"), std::slice::from_ref(&a), &["x"]).await;
    assert_diagnosis(
        &pool,
        only("two_scopes"),
        &[
            a,
            ("B", vec![serde_json::json!([subject("p"), subject("q")])]),
        ],
        &["item"],
    )
    .await;
}

/// Under `exists` a call is evaluated, never diagnosed through: the
/// witness stays in the caller's scope.
#[tokio::test]
async fn a_call_under_exists_is_not_a_diagnostic_boundary() {
    let pool = test_pool().await;
    assert_diagnosis(
        &pool,
        only("under_exists"),
        &[
            ("A", vec![serde_json::json!([subject("p")])]),
            (
                "Holder",
                vec![serde_json::json!([subject("p"), decimal("-1")])],
            ),
        ],
        &["x"],
    )
    .await;
}

/// A nested conjunction the surface flattens but the IR can hold: the
/// kernel diagnoses it under the first row before it alone, so the second
/// antecedent row's deeper match does not count.
#[tokio::test]
async fn a_nested_conjunction_is_diagnosed_under_the_row_before_it() {
    const SOURCE: &str = "program nested_and
predicate Enabled(flag: Subject)
predicate A(x: Subject)
predicate B(x: Subject, y: Subject)
predicate C(y: Subject, z: Decimal)
invariant chain:
    Enabled(_) and A(x) implies B(x, y) and C(y, z) and z > 0
transformation enable(flag):
    admit Enabled(flag)
";
    let pool = test_pool().await;
    for (first, second) in [("y1", "y2"), ("y2", "y1")] {
        let mut program = morpholog_surface::parse_program(SOURCE).expect("parses");
        let Prop::Implies { right, .. } = &mut program.invariants[0].body else {
            panic!("an implication");
        };
        let Prop::And(conjuncts) = right.as_mut() else {
            panic!("a conjunction");
        };
        let nested = conjuncts.split_off(1);
        conjuncts.push(Prop::And(nested));
        // Only `second` reaches `C`; whichever sorts first, the nested
        // conjunction is judged under the first `B` row the kernel meets.
        probe_enable(
            &pool,
            program,
            &[
                ("A", vec![serde_json::json!([subject("p")])]),
                (
                    "B",
                    vec![
                        serde_json::json!([subject("p"), subject(first)]),
                        serde_json::json!([subject("p"), subject(second)]),
                    ],
                ),
                (
                    "C",
                    vec![serde_json::json!([subject(second), decimal("-1")])],
                ),
            ],
        )
        .await;
    }
}

/// A nested implication in the consequent is diagnosed through: the
/// kernel takes its first antecedent match whose consequent fails and
/// reports what that match bound. The same for `forall`.
#[tokio::test]
async fn a_nested_implication_is_diagnosed_through_its_first_failing_match() {
    let pool = test_pool().await;
    for consequent in ["(B(x, y) implies C(y))", "(forall y in B(x, y): C(y))"] {
        let source = format!(
            "program nested_implies
predicate Enabled(flag: Subject)
predicate A(x: Subject)
predicate B(x: Subject, y: Subject)
predicate C(y: Subject)
invariant nested:
    Enabled(_) and A(x) implies {consequent}
transformation enable(flag):
    admit Enabled(flag)
"
        );
        assert_diagnosis(
            &pool,
            morpholog_surface::parse_program(&source).expect("parses"),
            &[
                ("A", vec![serde_json::json!([subject("p")])]),
                ("B", vec![serde_json::json!([subject("p"), subject("q")])]),
            ],
            &["x", "y"],
        )
        .await;
    }
}

/// Bodies the compiled check denies whole, with no antecedent row to
/// start from, are still diagnosed as the kernel diagnoses them: a body
/// that is a call reports the callee's frame, a conjunction the prefix
/// that matched, and an implication whose antecedent only filters its
/// consequent's failing path.
#[tokio::test]
async fn a_body_without_an_antecedent_row_is_diagnosed_too() {
    let pool = test_pool().await;
    for (body, expected) in [
        ("required(#x)", &["p"][..]),
        ("A(y) and B(y)", &["y"][..]),
        ("1 > 0 implies (A(z) and B(z))", &["z"][..]),
    ] {
        let source = format!(
            "program no_antecedent_row
predicate A(p: Subject)
predicate B(p: Subject)
define required(p):
    A(p) and B(p)
invariant holds:
    {body}
transformation add_a(p):
    admit A(p)
"
        );
        reset_db(&pool).await;
        let program = morpholog_surface::parse_program(&source).expect("parses");
        let validated = program.validated().expect("validates");
        let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
        let prepared = PreparedProgram::new(program).expect("valid");
        let obs = match probe_raw(&pool, &prepared, &sql_set, "add_a", vec![subj("x")]).await {
            Ok(Probe::Observed(obs)) => obs,
            other => panic!("{body}: {}", describe(other)),
        };
        governed_contract(&obs).unwrap_or_else(|msg| panic!("{body}: {msg}"));
        let Some(Outcome::Rejected {
            reason: RejectionReason::Invariant { witness, .. },
        }) = &obs.kernel
        else {
            panic!("{body}: expected an invariant rejection");
        };
        let vars: Vec<&str> = witness.iter().map(|w| w.var.as_str()).collect();
        assert_eq!(vars, expected, "{body}");
    }
}

// ============================================================
// Arithmetic: the kernel's values, its quirks and its errors
// ============================================================

const MAX: &str = "79228162514264337593543950335";

enum Verdict {
    Accepted,
    Rejected,
    Errored(EvalError),
}

/// Which kernel error a case must reach.
type Expect = fn(&EvalError) -> bool;

/// Rows put on the record before a probe.
type Rows = Vec<(&'static str, serde_json::Value)>;

/// Put `rows` on the record, probe one act, and hold both compiled
/// stages to the kernel: the verdict, the rule, the witness and the
/// compared values, or the kernel's own error. The kernel's error is
/// also returned, so a case can say which one it must reach.
async fn arithmetic_probe(
    source: &str,
    rows: &[(&str, serde_json::Value)],
    transformation: &str,
    args: Vec<EvalValue>,
) -> Verdict {
    let program = morpholog_surface::parse_program(source).expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("whole-in-fragment");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    reset_db(&pool).await;
    for (predicate, args) in rows {
        insert_rows(&pool, predicate, std::slice::from_ref(args)).await;
    }
    let claims = rows
        .iter()
        .map(|(predicate, args)| morpholog_core::ClaimInstance {
            predicate: (*predicate).into(),
            args: serde_json::from_value(args.clone()).expect("a row decodes"),
        })
        .collect();
    let kernel = prepared.propose(
        &Transition {
            transformation_name: transformation.into(),
            args: args.clone(),
            actor: Subject::from("differential"),
            decided_at: None,
        },
        &morpholog_core::State::from_claims(claims),
        &mut crate::propose::runtime_subjects(),
    );
    match probe_raw(&pool, &prepared, &sql_set, transformation, args).await {
        Ok(Probe::KernelErrorAgreed) => match kernel {
            Err(e) => Verdict::Errored(e),
            other => panic!("the probe agreed an error the kernel did not raise: {other:?}"),
        },
        Ok(Probe::Observed(obs)) => match governed_contract(&obs) {
            Ok(true) => Verdict::Accepted,
            Ok(false) => Verdict::Rejected,
            Err(d) => panic!("{d}"),
        },
        Ok(Probe::BodyRejected) => panic!("the body refused"),
        Err(ProbeFailure::Disagreement(d)) => panic!("{d}"),
        Err(ProbeFailure::Kernel(e)) => panic!("body error {e:?}"),
        Err(ProbeFailure::Pg(e)) => panic!("pg error {e:?}"),
    }
}

fn amount_rule(body: &str) -> String {
    format!(
        "program arith
predicate Amount(x: Subject, n: Decimal)
invariant rule:
    Amount(x, n) implies {body}
transformation set(x, n):
    admit Amount(x, n)
"
    )
}

fn sum_rule(body: &str) -> String {
    format!(
        "program sums
predicate Price(x: Subject, p: Decimal)
predicate Cap(x: Subject, c: Decimal)
invariant rule:
    Cap(x, c) implies {body}
transformation cap(x, c):
    admit Cap(x, c)
"
    )
}

fn price(label: &str, p: &str) -> (&'static str, serde_json::Value) {
    ("Price", serde_json::json!([subject(label), decimal(p)]))
}

fn dec_text(text: &str) -> EvalValue {
    EvalValue::Decimal(text.parse().expect("a decimal"))
}

/// The kernel's `+`, `-` and `*` are exact or refused, `/` rounds by
/// its rule, and `round` is judged on the multiple it selects; the
/// compiled checks must decide the same way, or they admit and refuse
/// different proposals. `None` is a kernel error both stages must raise.
#[tokio::test]
async fn arithmetic_decides_on_the_kernels_exact_values() {
    let cases: &[(&str, &str, Option<bool>)] = &[
        ("n * 0.5 > 0", "0.0000000000000000000000000001", Some(true)),
        ("n * 0.5 > 0", "0.000000000000000000000000001", Some(true)),
        ("n + 0.4 = n", MAX, Some(false)),
        ("n - 0.25 < n", "10", Some(true)),
        ("(n / 3) * 3 = n", "1", Some(true)),
        ("round(n, 19) <= n", MAX, Some(true)),
        // The nearest multiple, ...334.1, is no decimal: compared exactly.
        (
            "round(n, 0.3) <= n",
            "79228162514264337593543950334",
            Some(false),
        ),
        ("round(n, 10) = n + 5", MAX, Some(true)),
        (
            "round(n, 40000000000000000000000000000) = 40000000000000000000000000000",
            "50000000000000000000000000000",
            Some(true),
        ),
        ("abs(0 - n) = n", "2.5", Some(true)),
        ("min(n, 5) + max(n, 5) = n + 5", "7.25", Some(true)),
        ("n % 3 = 1", "10", Some(true)),
        ("round(n, 0.01) = 2.35", "2.345", Some(true)),
        ("n * 9876543210.9876543219 > 0", "0.9876543219", Some(true)),
        ("n * n = n", MAX, Some(false)),
        // A value no decimal holds is handed to the kernel wherever it
        // sits: under `not`, in either arm of `or`, under `and`, inside a
        // builtin. SQL's NULL must not be lost to three-valued logic.
        ("not (n / 3 > 1)", "1", Some(true)),
        ("n / 3 > 1 or n < 100", "1", Some(true)),
        ("n / 3 > 1 or n > 100", "1", Some(false)),
        ("n / 3 < 1 and n < 100", "1", Some(true)),
        ("min(n / 3, 5) * 3 = n", "1", Some(true)),
        ("round(n / 3, 0.01) = 0.33", "1", Some(true)),
        ("n / 3 = 0.3333333333333333333333333333", "1", Some(false)),
        (
            "not (n / 3 = 0.3333333333333333333333333333)",
            "1",
            Some(true),
        ),
    ];
    for (body, n, accepted) in cases {
        let verdict =
            arithmetic_probe(&amount_rule(body), &[], "set", vec![subj("a"), dec_text(n)]).await;
        assert!(
            matches!(
                (&verdict, accepted),
                (Verdict::Accepted, Some(true))
                    | (Verdict::Rejected, Some(false))
                    | (Verdict::Errored(_), None)
            ),
            "{body} at n = {n}: {}",
            match verdict {
                Verdict::Accepted => "accepted".to_string(),
                Verdict::Rejected => "rejected".to_string(),
                Verdict::Errored(e) => format!("errored {e:?}"),
            }
        );
    }
}

/// Where the kernel errs, both stages name the same error, the
/// kernel-first one: the left side before the right, a failed argument
/// never skipped by `min` or `max`, an equality that errs never false.
#[tokio::test]
async fn arithmetic_errors_are_the_kernels_first_error() {
    let zero_div = "n / (n - n)";
    let cases: Vec<(String, &str, Expect)> = vec![
        ("round(n, n - n - 1) <= n".to_string(), MAX, |e| {
            matches!(e, EvalError::RoundQuantumNotPositive(_))
        }),
        (format!("min({zero_div}, 5) <= 10"), "1", |e| {
            *e == EvalError::DivisionByZero
        }),
        (format!("max(5, {zero_div}) <= 10"), "1", |e| {
            *e == EvalError::DivisionByZero
        }),
        // A quantum that is not positive is the second error source:
        // exact arithmetic overflows nothing a test can reach cheaply.
        ("round(n, n - n - 1) = n".to_string(), MAX, |e| {
            matches!(e, EvalError::RoundQuantumNotPositive(_))
        }),
        (
            format!("({zero_div}) + round(n, n - n - 1) <= n"),
            MAX,
            |e| *e == EvalError::DivisionByZero,
        ),
        (
            format!("round(n, n - n - 1) + ({zero_div}) <= n"),
            MAX,
            |e| matches!(e, EvalError::RoundQuantumNotPositive(_)),
        ),
        ("n % (n - n) = 0".to_string(), "4", |e| {
            *e == EvalError::DivisionByZero
        }),
        ("round(n, n - n) = n".to_string(), "4", |e| {
            matches!(e, EvalError::RoundQuantumNotPositive(_))
        }),
    ];
    for (body, n, expected) in cases {
        match arithmetic_probe(
            &amount_rule(&body),
            &[],
            "set",
            vec![subj("a"), dec_text(n)],
        )
        .await
        {
            Verdict::Errored(e) => assert!(expected(&e), "{body} at n = {n}: {e:?}"),
            _ => panic!("{body} at n = {n}: the kernel errs and both stages agree"),
        }
    }
}

/// Arithmetic over sums: the totals are the kernel's, a sum's own error
/// is reported where the kernel meets it, and an error on the left of a
/// sum wins over the sum's.
#[tokio::test]
async fn arithmetic_over_sums_is_the_kernels() {
    let mean = "round(sum(p | Price(_, p)) / sum(1 | Price(_, _)), 0.01) <= c";
    let prices = [price("a", "1"), price("b", "2"), price("c", "2")];
    for (cap, accepted) in [("1.67", true), ("1.66", false)] {
        let verdict = arithmetic_probe(
            &sum_rule(mean),
            &prices,
            "cap",
            vec![subj("k"), dec_text(cap)],
        )
        .await;
        assert!(
            matches!(
                (&verdict, accepted),
                (Verdict::Accepted, true) | (Verdict::Rejected, false)
            ),
            "the mean under a cap of {cap}"
        );
    }
    let two_max = [price("a", MAX), price("b", MAX)];
    // Two of the largest decimals total exactly, past the decimal range.
    let verdict = arithmetic_probe(
        &sum_rule("sum(p | Price(_, p)) + 1 <= c"),
        &two_max,
        "cap",
        vec![subj("k"), dec_text("1")],
    )
    .await;
    assert!(
        matches!(verdict, Verdict::Rejected),
        "an exact total past the range"
    );
    let cases: Vec<(&str, Rows, Expect)> = vec![
        (
            "sum(p | Price(_, p)) / sum(1 | Price(_, _)) <= c",
            vec![],
            |e| *e == EvalError::DivisionByZero,
        ),
        (
            "round(sum(p | Price(_, p)), c - c) <= c",
            vec![price("a", MAX)],
            |e| matches!(e, EvalError::RoundQuantumNotPositive(_)),
        ),
        (
            "(c / (c - c)) + sum(p | Price(_, p)) <= c",
            two_max.to_vec(),
            |e| *e == EvalError::DivisionByZero,
        ),
        // A sum's own error: a total no longer overflows, but it cannot
        // mix a decimal with a quantity.
        (
            "sum(p | Price(_, p)) + 1 <= c",
            vec![
                price("a", "1"),
                (
                    "Price",
                    serde_json::json!([subject("b"), {"type": "quantity", "value": {"amount": "1", "unit": "USD"}}]),
                ),
            ],
            |e| matches!(e, EvalError::TypeMismatch(m) if m.contains("Sum cannot mix")),
        ),
    ];
    for (body, rows, expected) in cases {
        match arithmetic_probe(
            &sum_rule(body),
            &rows,
            "cap",
            vec![subj("k"), dec_text("1")],
        )
        .await
        {
            Verdict::Errored(e) => assert!(expected(&e), "{body}: {e:?}"),
            _ => panic!("{body}: the kernel errs and both stages agree"),
        }
    }
}

/// Quantities carry the unit their values hold, not the one declared:
/// two units under `+` are the kernel's error, an equality across units
/// is false, and a bare decimal stored where a quantity is declared
/// computes as the decimal it is. Each drifted pair is history, which
/// admission no longer lets a proposal write; the act only touches its
/// case.
#[tokio::test]
async fn quantity_arithmetic_reads_the_values_own_units() {
    let source = |declared: &str, body: &str| {
        format!(
            "program qty
predicate Pair(x: Subject, a: {declared}, b: {declared})
predicate Checked(x: Subject)
invariant rule:
    Checked(x) and Pair(x, a, b) implies {body}
transformation check(x):
    admit Checked(x)
"
        )
    };
    let q = |amount: &str, unit: &str| -> EvalValue {
        serde_json::from_value(
            serde_json::json!({"type": "quantity", "value": {"amount": amount, "unit": unit}}),
        )
        .expect("a quantity")
    };
    let probe = async |declared: &str, body: &str, a: EvalValue, b: EvalValue| {
        let row = (
            "Pair",
            serde_json::json!([
                subject("p"),
                serde_json::to_value(a).unwrap(),
                serde_json::to_value(b).unwrap()
            ]),
        );
        arithmetic_probe(&source(declared, body), &[row], "check", vec![subj("p")]).await
    };
    match probe("Decimal[t]", "a + b > 0 t", q("1", "t"), q("1", "EUR")).await {
        Verdict::Errored(EvalError::TypeMismatch(m)) => assert!(m.contains("same unit"), "{m}"),
        _ => panic!("two units under + are the kernel's error"),
    }
    for (b, accepted) in [(q("2", "t"), true), (q("2", "EUR"), false)] {
        let verdict = probe("Decimal[t]", "a * 2 = b", q("1", "t"), b).await;
        assert!(matches!(
            (&verdict, accepted),
            (Verdict::Accepted, true) | (Verdict::Rejected, false)
        ));
    }
    // Bare decimals stored where quantities are declared compute and
    // compare as the decimals they are.
    let verdict = probe("Decimal[t]", "a * 2 > b", dec_text("2"), dec_text("3")).await;
    assert!(
        matches!(verdict, Verdict::Accepted),
        "two drifted bare decimals compare"
    );
    // Quantities of one unit stored where decimals are declared compare
    // as those quantities.
    let verdict = probe("Decimal", "a * 2 > b", q("2", "t"), q("3", "t")).await;
    assert!(
        matches!(verdict, Verdict::Accepted),
        "two drifted quantities of one unit compare"
    );
    let verdict = probe("Decimal", "a * 2 > b", q("1", "t"), q("3", "t")).await;
    assert!(
        matches!(verdict, Verdict::Rejected),
        "and refuse where the kernel does"
    );
    match probe("Decimal[t]", "a * 2 > 0 t", dec_text("1"), q("1", "t")).await {
        Verdict::Errored(EvalError::TypeMismatch(m)) => {
            assert!(m.contains("got decimal vs Decimal[t]"), "{m}")
        }
        _ => panic!("a bare decimal times 2 compared with a quantity is the kernel's error"),
    }
}

/// A quantity rounds by a quantum of its own unit and keeps it, as the
/// kernel rounds it. The SQL decides: a value it could not compute would
/// come back as a row for the kernel, so where the rule holds the
/// violation query finds none.
#[tokio::test]
async fn a_quantity_rounds_in_sql_by_its_own_unit() {
    const ROUNDS: &str = "program rounds
predicate Lot(x: Subject, a: Decimal[t], b: Decimal[t], c: Decimal[t])
predicate Checked(x: Subject)
invariant rule:
    Checked(x) and Lot(x, a, b, c) implies round(a, b) = c
transformation check(x):
    admit Checked(x)
";
    let probe = async |a: &str, b: EvalValue, c: &str| {
        let row = [qty(a, "t"), b, qty(c, "t")].map(|v| serde_json::to_value(v).unwrap());
        let [a, b, c] = row;
        let lot = ("Lot", serde_json::json!([subject("p"), a, b, c]));
        arithmetic_probe(ROUNDS, &[lot], "check", vec![subj("p")]).await
    };
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(ROUNDS).unwrap();
    let set = compile_invariants(&program.validated().unwrap()).expect("compiles");
    let violations = set.invariants[0].violation_sql(None, None);
    // Down, up, and the half, away from zero on either side of it.
    for (a, b, rounded, not) in [
        ("6.9", "2", "6", "8"),
        ("7.1", "2", "8", "6"),
        ("5", "2", "6", "4"),
        ("-5", "2", "-6", "-4"),
        ("0.125", "0.01", "0.13", "0.12"),
    ] {
        for (c, holds) in [(rounded, true), (not, false)] {
            let verdict = probe(a, qty(b, "t"), c).await;
            let expected = match verdict {
                Verdict::Accepted => holds,
                Verdict::Rejected => !holds,
                Verdict::Errored(_) => false,
            };
            assert!(expected, "{a} by {b} is {c}: {holds}");
            insert_rows(&pool, "Checked", &[serde_json::json!([subject("p")])]).await;
            let found = sqlx::query(sqlx::AssertSqlSafe(violations.clone()))
                .fetch_optional(&pool)
                .await
                .unwrap();
            assert_eq!(found.is_none(), holds, "{a} by {b} is {c}, in SQL");
        }
    }
    for quantum in ["0", "-2"] {
        match probe("7", qty(quantum, "t"), "7").await {
            Verdict::Errored(EvalError::RoundQuantumNotPositive(_)) => {}
            _ => panic!("{quantum} t is no quantum"),
        }
    }
    match probe("7", qty("2", "EUR"), "8").await {
        Verdict::Errored(EvalError::TypeMismatch(m)) => {
            assert!(m.contains("same kind and unit"), "{m}")
        }
        _ => panic!("tonnes do not round by euros"),
    }
}

/// A stored value's flavour decides a comparison of plain columns too:
/// bare decimals where quantities are declared order as decimals, and
/// quantities where decimals are declared order as quantities of their
/// own unit, refusing where the kernel does. The drifted pairs are
/// history, and the act only touches their case.
#[tokio::test]
async fn column_orderings_read_the_values_own_flavour() {
    let rule = |kind: &str, body: &str| {
        format!(
            "program flavour
predicate Pair(x: Subject, a: {kind}, b: {kind})
predicate Checked(x: Subject)
invariant rule:
    Checked(x) and Pair(x, a, b) implies {body}
transformation check(x):
    admit Checked(x)
"
        )
    };
    let q = |amount: &str, unit: &str| -> EvalValue {
        serde_json::from_value(
            serde_json::json!({"type": "quantity", "value": {"amount": amount, "unit": unit}}),
        )
        .expect("a quantity")
    };
    let cases: Vec<(String, EvalValue, EvalValue, &str)> = vec![
        (
            rule("Decimal[t]", "a < b"),
            dec_text("2"),
            dec_text("3"),
            "accepted",
        ),
        (
            rule("Decimal[t]", "a < b"),
            dec_text("3"),
            dec_text("2"),
            "rejected",
        ),
        (
            rule("Decimal", "a < b"),
            q("2", "t"),
            q("3", "t"),
            "accepted",
        ),
        (
            rule("Decimal", "a < b"),
            q("3", "t"),
            q("2", "t"),
            "rejected",
        ),
        (
            rule("Decimal", "a < b"),
            q("2", "t"),
            q("3", "EUR"),
            "errored",
        ),
        (
            rule("Decimal[t]", "a > 0 t"),
            dec_text("2"),
            dec_text("3"),
            "errored",
        ),
    ];
    for (source, a, b, expected) in cases {
        let row = (
            "Pair",
            serde_json::json!([
                subject("p"),
                serde_json::to_value(a).unwrap(),
                serde_json::to_value(b).unwrap()
            ]),
        );
        let verdict = arithmetic_probe(&source, &[row], "check", vec![subj("p")]).await;
        let got = match verdict {
            Verdict::Accepted => "accepted",
            Verdict::Rejected => "rejected",
            Verdict::Errored(_) => "errored",
        };
        assert_eq!(got, expected, "{source}");
    }
}

const SERIALS: &str = "program serials
predicate Item(item: Subject, quantity: Decimal)
predicate Serial(item: Subject, serial: Subject)
predicate Want(item: Subject, quantity: Decimal)
invariant serialised_hold_one:
    Serial(i, _) and Item(i, q) implies q = 1
transformation stock_two(i1, q1, i2, q2):
    admit Item(i1, q1)
    admit Item(i2, q2)
transformation stock_wanted(tag: Subject):
    for Want(i, q):
        admit Item(i, q)
transformation record_serial(item, serial):
    admit Serial(item, serial)
transformation want(item, quantity):
    admit Want(item, quantity)
";

/// Probe one act and return what the three evaluators saw.
async fn observe(
    pool: &PgPool,
    prepared: &PreparedProgram,
    sql_set: &CompiledInvariantSet,
    transformation: &str,
    args: Vec<EvalValue>,
) -> ProbeObservation {
    match probe_raw(pool, prepared, sql_set, transformation, args).await {
        Ok(Probe::Observed(obs)) => *obs,
        other => panic!("expected an observed probe: {}", describe(other)),
    }
}

/// An act touching several cases over two columns is checked against
/// arrays of their keys and their tuples. It must agree with the kernel:
/// a stored violation in a case the act does not touch refuses nothing,
/// and a violation the act makes refuses with the kernel's witness in
/// whatever order the act touches the cases, at two cases and at the
/// 750 InvenTree ships in one act (#796).
#[tokio::test]
async fn a_check_over_many_cases_agrees_with_the_kernel() {
    let program = morpholog_surface::parse_program(SERIALS).expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("compiles");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    reset_db(&pool).await;
    let serials: Vec<_> = ["a", "b"]
        .iter()
        .map(|i| serde_json::json!([subject(i), subject(&format!("s_{i}"))]))
        .collect();
    insert_rows(&pool, "Serial", &serials).await;
    // Inherited, bypassing the kernel: case (a, 2) already violates.
    insert_rows(
        &pool,
        "Item",
        &[serde_json::json!([subject("a"), decimal("2")])],
    )
    .await;

    let obs = observe(
        &pool,
        &prepared,
        &sql_set,
        "stock_two",
        vec![subj("a"), dec(1), subj("c"), dec(2)],
    )
    .await;
    assert!(
        matches!(obs.kernel, Some(Outcome::Accepted { .. })) && obs.stage2.is_none(),
        "cases (a, 1) and (c, 2) leave (a, 2) alone: kernel {:?}, case-bound {:?}",
        obs.kernel,
        summarise(&obs.stage2)
    );

    for args in [
        vec![subj("a"), dec(3), subj("b"), dec(4)],
        vec![subj("b"), dec(4), subj("a"), dec(3)],
    ] {
        let obs = observe(&pool, &prepared, &sql_set, "stock_two", args.clone()).await;
        assert_eq!(
            governed_contract(&obs),
            Ok(false),
            "{args:?} refuses as the kernel does"
        );
    }

    // Two violations deep in 750 cases: the witness is still the kernel's.
    let wanted: Vec<_> = (0..750)
        .map(|k| {
            let quantity = if k == 400 || k == 700 { "5" } else { "1" };
            serde_json::json!([subject(&format!("w{k:03}")), decimal(quantity)])
        })
        .collect();
    insert_rows(&pool, "Want", &wanted).await;
    let serials: Vec<_> = (0..750)
        .map(|k| serde_json::json!([subject(&format!("w{k:03}")), subject(&format!("t{k:03}"))]))
        .collect();
    insert_rows(&pool, "Serial", &serials).await;
    let obs = observe(&pool, &prepared, &sql_set, "stock_wanted", vec![subj("go")]).await;
    assert_eq!(
        governed_contract(&obs),
        Ok(false),
        "750 cases refuse as the kernel does"
    );
}

/// Two cases that share one column and differ in two others. The two that
/// differ must still be read as pairs: a stored violation that mixes one
/// case's item with the other's price belongs to neither case, and the
/// kernel admits the act.
#[tokio::test]
async fn cases_that_share_a_column_keep_the_others_in_pairs() {
    let program = morpholog_surface::parse_program(
        "program prices
predicate Listed(book: Subject, item: Subject)
predicate Price(book: Subject, item: Subject, amount: Decimal)
invariant listed_items_cost_one:
    Listed(b, i) and Price(b, i, p) implies p = 1
transformation price_two(book, i1, p1, i2, p2):
    admit Price(book, i1, p1)
    admit Price(book, i2, p2)
",
    )
    .expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("compiles");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    reset_db(&pool).await;
    insert_rows(
        &pool,
        "Listed",
        &[serde_json::json!([subject("book"), subject("a")])],
    )
    .await;
    // Inherited, bypassing the kernel: (book, a, 2) already violates.
    insert_rows(
        &pool,
        "Price",
        &[serde_json::json!([
            subject("book"),
            subject("a"),
            decimal("2")
        ])],
    )
    .await;
    let act = |p1, p2| vec![subj("book"), subj("a"), dec(p1), subj("c"), dec(p2)];

    let obs = observe(&pool, &prepared, &sql_set, "price_two", act(1, 2)).await;
    assert!(
        matches!(obs.kernel, Some(Outcome::Accepted { .. })) && obs.stage2.is_none(),
        "(a, 1) and (c, 2) leave (a, 2) alone: kernel {:?}, case-bound {:?}",
        obs.kernel,
        summarise(&obs.stage2)
    );
    let obs = observe(&pool, &prepared, &sql_set, "price_two", act(3, 2)).await;
    assert_eq!(
        governed_contract(&obs),
        Ok(false),
        "(a, 3) is refused as the kernel refuses it"
    );
}

/// A prior form can have conflicting rows inherited from an older programme.
/// Both exact matches must work. A mix of their fields matches neither row.
/// Only the case-bound check must agree with the kernel on this history.
#[tokio::test]
async fn looking_up_a_prior_form_keeps_all_its_fields_together() {
    let program = morpholog_surface::parse_program(
        "program forms
predicate Submitted(form: Subject, slot: Subject, week: Subject, person: Subject)
    unique by (form)
predicate Replaces(form: Subject, prior: Subject)
    unique by (form)
invariant replaced_form_is_the_persons_own:
    Replaces(form, prior) and Submitted(form, slot, week, person)
    implies Submitted(prior, slot, week, person)
transformation replace(form, prior, slot, week, person):
    admit Submitted(form, slot, week, person)
    admit Replaces(form, prior)
",
    )
    .expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("compiles");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    reset_db(&pool).await;
    let prior = |s, w, p| serde_json::json!([subject("old"), subject(s), subject(w), subject(p)]);
    insert_rows(
        &pool,
        "Submitted",
        &[prior("s1", "w1", "ana"), prior("s2", "w2", "ben")],
    )
    .await;

    for (key, slot, week, person, admit) in [
        ("old", "s1", "w1", "ana", true),
        ("old", "s2", "w2", "ben", true),
        ("old", "s1", "w2", "ben", false),
        ("old", "s2", "w1", "ben", false),
        ("old", "s2", "w2", "ana", false),
        ("missing", "s2", "w2", "ben", false),
    ] {
        let args = vec![subj("new"), subj(key), subj(slot), subj(week), subj(person)];
        let obs = observe(&pool, &prepared, &sql_set, "replace", args).await;
        let case = format!("{key} {slot} {week} {person}");
        if admit {
            assert!(
                matches!(obs.kernel, Some(Outcome::Accepted { .. })),
                "{case}"
            );
            assert!(obs.stage2.is_none(), "{case}: {:?}", obs.stage2);
        } else {
            let Some(Outcome::Rejected { reason }) = obs.kernel else {
                panic!("expected a rejection for {case}");
            };
            assert!(
                matches!(&reason, RejectionReason::Invariant { name, .. }
                    if name.as_str() == "replaced_form_is_the_persons_own"),
                "{case}: {reason:?}"
            );
            assert_eq!(
                obs.stage2.map(RejectionReason::from),
                Some(reason),
                "{case}"
            );
        }
    }
}

/// Outer rows each summing over a body that compares (#802). One sums
/// past the decimal range with a well-typed body; the other's body meets
/// a subject where it orders a quantity. The kernel evaluates the whole
/// sum for each outer row in turn, body first, so the first row's error
/// wins whichever kind it is: crossed both ways. And on one row with
/// both, the body's error wins over the total's range.
#[tokio::test]
async fn a_raising_sum_body_reports_per_outer_row_in_order() {
    let pool = test_pool().await;
    const SOURCE: &str = "program summed_bodies
predicate Enabled(flag: Subject)
predicate Holder(x: Subject)
predicate Line(x: Subject, line: Subject, q: Decimal)
invariant lines_are_bounded:
    Enabled(_) and Holder(x) implies sum(q | Line(x, _, q) and q > 0) <= 100
transformation enable(flag):
    admit Enabled(flag)
";
    let huge = "79228162514264337593543950335";
    for (label, overflow_on_first, mistype_on_first) in [
        ("range first", true, false),
        ("mistype first", false, true),
        ("both on one row", true, true),
    ] {
        reset_db(&pool).await;
        let (first, second) = rows_in_load_order(&pool, |a, b| {
            (
                serde_json::json!([subject(a)]),
                serde_json::json!([subject(b)]),
            )
        })
        .await;
        let x1 = first[0]["value"].as_str().unwrap().to_string();
        let x2 = second[0]["value"].as_str().unwrap().to_string();
        insert_rows(&pool, "Holder", &[first.clone(), second.clone()]).await;
        let overflowing = if overflow_on_first { &x1 } else { &x2 };
        let mistyped = if mistype_on_first { &x1 } else { &x2 };
        insert_rows(
            &pool,
            "Line",
            &[
                serde_json::json!([subject(overflowing), subject("l1"), decimal(huge)]),
                serde_json::json!([subject(overflowing), subject("l2"), decimal("1")]),
                serde_json::json!([subject(mistyped), subject("l3"), subject("lots")]),
            ],
        )
        .await;
        eprintln!("{label}");
        expect_kernel_error_agreed(SOURCE, "enable", vec![subj("f")]).await;
    }
}

/// A condition with an `or`, called with every argument bound under a
/// sum (#802), which the sum reads as a truth test. The kernel evaluates
/// every branch, so a branch that holds hides no other branch's error,
/// and the first branch to raise names the error; with no error, the
/// verdict is the kernel's whether two branches hold or none.
#[tokio::test]
async fn a_condition_with_an_or_under_a_sum_raises_and_counts_as_the_kernel() {
    const SOURCE: &str = "program ready_lines
predicate Enabled(flag: Subject)
predicate Holder(x: Subject)
predicate Line(x: Subject, line: Subject, q: Decimal)
predicate Mark(line: Subject)
predicate Shipped(line: Subject, shipped: Decimal)
predicate Alloc(line: Subject, a: Decimal)
define ready(l, q):
    Mark(l) or (Shipped(l, s) and q <= s) or q <= sum(a | Alloc(l, a))
invariant at_most_one_ready_line:
    Enabled(_) and Holder(x) implies sum(1 | Line(x, l, q) and ready(l, q)) <= 1
transformation enable(flag):
    admit Enabled(flag)
";
    let program = morpholog_surface::parse_program(SOURCE).expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("compiles");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    let huge = "79228162514264337593543950335";
    let line = |l: &str, q: &str| serde_json::json!([subject("h"), subject(l), decimal(q)]);
    // The rows a case adds, by predicate.
    type Rows<'a> = &'a [(&'a str, serde_json::Value)];
    let raising: [(&str, Rows); 2] = [
        (
            "a holding branch, then a raising one",
            &[
                ("Mark", serde_json::json!([subject("l1")])),
                (
                    "Shipped",
                    serde_json::json!([subject("l1"), subject("lots")]),
                ),
            ],
        ),
        (
            "two raising branches: the earlier one's error",
            &[
                (
                    "Shipped",
                    serde_json::json!([subject("l1"), subject("lots")]),
                ),
                ("Alloc", serde_json::json!([subject("l1"), decimal(huge)])),
                ("Alloc", serde_json::json!([subject("l1"), decimal("1")])),
            ],
        ),
    ];
    for (label, rows) in raising {
        reset_db(&pool).await;
        insert_rows(&pool, "Holder", &[serde_json::json!([subject("h")])]).await;
        insert_rows(&pool, "Line", &[line("l1", "5")]).await;
        for (predicate, row) in rows {
            insert_rows(&pool, predicate, std::slice::from_ref(row)).await;
        }
        eprintln!("{label}");
        expect_kernel_error_agreed(SOURCE, "enable", vec![subj("f")]).await;
    }
    let holding: [(&str, Rows, bool); 3] = [
        (
            "two branches hold for one line: it counts once",
            &[
                ("Mark", serde_json::json!([subject("l1")])),
                ("Shipped", serde_json::json!([subject("l1"), decimal("5")])),
            ],
            true,
        ),
        ("no branch holds", &[], true),
        (
            "two lines ready: over the limit",
            &[
                ("Mark", serde_json::json!([subject("l1")])),
                ("Mark", serde_json::json!([subject("l2")])),
            ],
            false,
        ),
    ];
    for (label, rows, accepted) in holding {
        reset_db(&pool).await;
        insert_rows(&pool, "Holder", &[serde_json::json!([subject("h")])]).await;
        insert_rows(&pool, "Line", &[line("l1", "5"), line("l2", "5")]).await;
        for (predicate, row) in rows {
            insert_rows(&pool, predicate, std::slice::from_ref(row)).await;
        }
        let obs = observe(&pool, &prepared, &sql_set, "enable", vec![subj("f")]).await;
        assert_eq!(governed_contract(&obs), Ok(accepted), "{label}");
    }
}

/// A sum may add a name its own body does not bind, once for each match
/// (#1086). PostgreSQL would give such a total to the outer query, so
/// every spelling is decided here with no match, one and several, on both
/// sides of the limit, and over a price of another kind.
#[tokio::test]
async fn a_sum_of_a_name_from_outside_adds_it_once_for_each_match() {
    let pool = test_pool().await;
    for rule in [
        "Order(o, price) implies sum(price | Line(o, _)) <= 30",
        "forall o in Order(o, price): sum(price | Line(o, _)) <= 30",
        "not (Order(o, price) and 30 < sum(price | Line(o, _)))",
        "Order(o, price) implies sum(price | Line(o, l) and Priced(l, price)) <= 30",
    ] {
        let source = format!(
            "program outside_name
predicate Order(o: Subject, price: Decimal)
predicate Line(o: Subject, line: Subject)
predicate Priced(line: Subject, price: Decimal)
invariant within_limit:
    {rule}
transformation order(o, price: Decimal):
    admit Order(o, price)
transformation line(o, line):
    admit Line(o, line)
"
        );
        let program = morpholog_surface::parse_program(&source).expect("parses");
        let sql_set = compile_invariants(&program.validated().expect("validates")).expect(rule);
        let prepared = PreparedProgram::new(program).expect("valid");
        let held = async |price: serde_json::Value, lines: usize| {
            reset_db(&pool).await;
            insert_rows(&pool, "Order", &[serde_json::json!([subject("o"), price])]).await;
            for l in 0..4 {
                let line = subject(&format!("l{l}"));
                let priced = serde_json::json!([line, decimal("10")]);
                insert_rows(&pool, "Priced", &[priced]).await;
                if l < lines {
                    insert_rows(&pool, "Line", &[serde_json::json!([subject("o"), line])]).await;
                }
            }
        };
        for (lines, accepted) in [(0, true), (1, true), (2, true), (3, false)] {
            held(decimal("10"), lines).await;
            let args = vec![subj("o"), subj("l3")];
            let obs = observe(&pool, &prepared, &sql_set, "line", args).await;
            assert_eq!(
                governed_contract(&obs),
                Ok(accepted),
                "{rule}: a line beside {lines}"
            );
        }
        reset_db(&pool).await;
        let args = vec![subj("o"), dec(10)];
        let obs = observe(&pool, &prepared, &sql_set, "order", args).await;
        assert_eq!(governed_contract(&obs), Ok(true), "{rule}: no line yet");
    }
    const FOREIGN: &str = "program outside_name
predicate Order(o: Subject, price: Decimal)
predicate Line(o: Subject, line: Subject)
invariant within_limit:
    Order(o, price) implies sum(price | Line(o, _)) <= 30
transformation line(o, line):
    admit Line(o, line)
";
    reset_db(&pool).await;
    let price = subject("ten");
    insert_rows(&pool, "Order", &[serde_json::json!([subject("o"), price])]).await;
    expect_kernel_error_agreed(FOREIGN, "line", vec![subj("o"), subj("l1")]).await;
}

/// Both branches of an antecedent's `or` bind the name its consequent
/// reads, inside a condition a sum only tests. The consequent is about
/// that value: a release of another does not clear the line.
#[tokio::test]
async fn a_name_an_or_binds_before_implies_is_the_one_its_consequent_reads() {
    const SOURCE: &str = "program names_from_an_or
predicate Order(o: Subject)
predicate Line(l: Subject, o: Subject)
predicate Held(l: Subject, y: Subject)
predicate Queried(l: Subject, y: Subject)
predicate Released(y: Subject)
define clear(l):
    (Held(l, y) or Queried(l, y)) implies Released(y)
invariant every_line_clear:
    Order(o) implies sum(1 | Line(l, o)) = sum(1 | Line(l, o) and clear(l))
transformation release(y):
    admit Released(y)
transformation hold(o, l, y):
    admit Order(o)
    admit Line(l, o)
    admit Held(l, y)
";
    let program = morpholog_surface::parse_program(SOURCE).expect("parses");
    let pool = test_pool().await;
    reset_db(&pool).await;
    let pg = PgProgram::new(PreparedProgram::new(program).expect("valid"));
    let act = |name: &str, args: &[&str]| Transition {
        transformation_name: name.into(),
        args: args.iter().map(|a| subj(a)).collect(),
        actor: test_actor(),
        decided_at: None,
    };
    for (transition, commits) in [
        (act("release", &["y1"]), true),
        (act("hold", &["o1", "l1", "y1"]), true),
        (act("hold", &["o2", "l2", "y2"]), false),
    ] {
        let outcome = propose_against_pg(&pool, &pg, &Proposal::gateway(&transition))
            .await
            .expect("decides");
        assert_eq!(
            matches!(outcome, PgProposalOutcome::Committed { .. }),
            commits,
            "{transition:?}: {outcome:?}"
        );
    }
}

/// The same condition, reached through a change inside it (#802): an
/// allocation the sum in the condition's third branch reads makes a line
/// ready while its `Line` claim is untouched. The full and the
/// case-bound checks decide it as the kernel does, refusing the
/// allocation that makes a second line ready and admitting one that
/// does not.
#[tokio::test]
async fn an_allocation_inside_a_condition_under_a_sum_is_decided_as_the_kernel() {
    const SOURCE: &str = "program ready_by_allocation
predicate Holder(x: Subject)
predicate Line(x: Subject, line: Subject, q: Decimal)
predicate Mark(line: Subject)
predicate Shipped(line: Subject, shipped: Decimal)
predicate Alloc(line: Subject, a: Decimal)
define ready(l, q):
    Mark(l) or (Shipped(l, s) and q <= s) or q <= sum(a | Alloc(l, a))
invariant at_most_one_ready_line:
    Holder(x) implies sum(1 | Line(x, l, q) and ready(l, q)) <= 1
transformation allocate(line, a):
    admit Alloc(line, a)
";
    let program = morpholog_surface::parse_program(SOURCE).expect("parses");
    let validated = program.validated().expect("validates");
    let sql_set = compile_invariants(&validated).expect("compiles");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    for (label, line, a, accepted) in [
        ("an allocation that leaves l2 short", "l2", "2", true),
        ("an allocation that makes l2 ready", "l2", "5", false),
        ("an allocation on the line already ready", "l1", "9", true),
    ] {
        reset_db(&pool).await;
        insert_rows(&pool, "Holder", &[serde_json::json!([subject("h")])]).await;
        insert_rows(
            &pool,
            "Line",
            &[
                serde_json::json!([subject("h"), subject("l1"), decimal("5")]),
                serde_json::json!([subject("h"), subject("l2"), decimal("5")]),
            ],
        )
        .await;
        insert_rows(&pool, "Mark", &[serde_json::json!([subject("l1")])]).await;
        let obs = observe(
            &pool,
            &prepared,
            &sql_set,
            "allocate",
            vec![subj(line), dec(a.parse().unwrap())],
        )
        .await;
        assert_eq!(governed_contract(&obs), Ok(accepted), "{label}");
    }
}

/// Rules that sum for every claim of a group, asked of one claim a group.
/// Over groups that hold, that break a rule and that hold a figure the sum
/// cannot take, each act is decided as the kernel decides it: the verdict,
/// the rule, the witness and the error.
#[tokio::test]
async fn a_sum_asked_once_a_group_decides_as_the_kernel() {
    const GROUPS: &str = "program groups
predicate Line(line: Subject, book: Subject, day: Date, size: Decimal)
predicate Closed(book: Subject)
invariant a_day_holds_ten:
    Line(_, book, day, _) implies sum(q | Line(_, book, day, q)) <= 10
invariant a_book_holds_twenty:
    Line(line, book, _, _) implies sum(q | Line(_, book, _, q)) <= 20
invariant a_closed_book_is_square:
    Line(_, #b1, day, _) implies sum(q | Line(_, #b1, day, q)) != 7
transformation add(line, book, day: Date, size):
    admit Line(line, book, day, size)
transformation add_two(line, book, other, day: Date, size):
    admit Line(line, book, day, size)
    admit Line(line, other, day, size)
transformation remove(book):
    for Line(line, book, day, size):
        if size = 1:
            retract Line(line, book, day, size)
";
    let program = morpholog_surface::parse_program(GROUPS).expect("parses");
    let sql_set = compile_invariants(&program.validated().expect("validates")).expect("compiles");
    let grouped = sql_set
        .invariants
        .iter()
        .filter(|i| i.violation_sql(None, None).contains("DISTINCT ON"));
    assert_eq!(grouped.count(), 3, "every rule here is asked once a group");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    let day = |d: usize| format!("2026-01-0{}", d + 1);
    let (mut accepted, mut refused, mut raised) = (0, 0, 0);
    for seed in 0..40usize {
        reset_db(&pool).await;
        let rows: Vec<_> = (0..12)
            .map(|k| {
                let roll = (seed * 7919 + k * 104_729 + seed * k * 31) % 97;
                let size = match roll % 9 {
                    0 if seed % 4 == 0 => subject("no_figure"),
                    1 if seed % 5 == 0 => decimal("79228162514264337593543950335"),
                    n => decimal(["1", "2", "-3", "1.0", "4"][n % 5]),
                };
                serde_json::json!([
                    subject(&format!("l{k}")),
                    subject(&format!("b{}", roll % 3)),
                    {"type": "date", "value": day(roll / 3 % 2)},
                    size
                ])
            })
            .collect();
        insert_rows(&pool, "Line", &rows).await;
        for (act, args) in [
            ("add", vec![subj("n"), subj("b1"), date(&day(0)), dec(1)]),
            ("add", vec![subj("n"), subj("b2"), date(&day(1)), dec(6)]),
            ("add", vec![subj("n"), subj("b9"), date(&day(1)), dec(11)]),
            (
                "add_two",
                vec![subj("n"), subj("b2"), subj("b0"), date(&day(0)), dec(5)],
            ),
            ("remove", vec![subj("b1")]),
        ] {
            match probe_raw(&pool, &prepared, &sql_set, act, args).await {
                Ok(Probe::KernelErrorAgreed) => raised += 1,
                Ok(Probe::Observed(obs)) => {
                    if matches!(obs.kernel, Some(Outcome::Accepted { .. })) {
                        // Groups the act leaves alone may be broken already.
                        assert!(obs.stage2.is_none(), "seed {seed}, {act}");
                        accepted += 1;
                    } else {
                        assert_eq!(governed_contract(&obs), Ok(false), "seed {seed}, {act}");
                        refused += 1;
                    }
                }
                other => panic!("seed {seed}, {act}: {}", describe(other)),
            }
        }
    }
    assert!(
        accepted > 20 && refused > 20 && raised > 5,
        "{accepted} accepted, {refused} refused, {raised} raised"
    );
}

/// A count given the values of the one case an act touches. The record may
/// hold what the rules forbid, and each act is decided as the kernel
/// decides it: the verdict, the rule, the witness and the error.
#[tokio::test]
async fn a_count_given_its_cases_values_decides_as_the_kernel() {
    const DAYS: &str = "program days
predicate Price(dataset: Subject, day: Subject, price: Decimal)
predicate DayLength(day: Subject, slots: Decimal)
    unique by (day)
predicate Watched(slots: Decimal)
define priced(day, price):
    Price(_, day, price)
invariant a_loaded_day_is_whole:
    Price(dataset, day, _) and DayLength(day, n)
    implies count(Price(dataset, day, _)) = n
invariant a_watched_price_is_rare:
    Price(_, _, p) and Watched(p) implies count(Price(_, _, p)) <= 1
invariant a_day_sums_low:
    Price(x, day, _) implies sum(p | Price(x, day, p)) <= 50
invariant a_day_is_short:
    Price(day, x, _) implies count(Price(_, x, p) and priced(x, p)) <= 4
transformation load(dataset, day, price):
    admit Price(dataset, day, price)
transformation load_two(dataset, day, other, next, price):
    admit Price(dataset, day, price)
    admit Price(other, next, price)
transformation lengthen(day, slots):
    admit DayLength(day, slots)
transformation watch(slots):
    admit Watched(slots)
";
    let program = morpholog_surface::parse_program(DAYS).expect("parses");
    let sql_set = compile_invariants(&program.validated().expect("validates")).expect("compiles");
    let prepared = PreparedProgram::new(program).expect("valid");
    let pool = test_pool().await;
    let price =
        |x: &str, day: &str, p: serde_json::Value| serde_json::json!([subject(x), subject(day), p]);
    let length = |day: &str, n: &str| serde_json::json!([subject(day), decimal(n)]);
    let load = |x: &str, day: &str, p: i64| ("load", vec![subj(x), subj(day), dec(p)]);
    let two = |x: &str, day: &str, y: &str, next: &str| {
        let args = vec![subj(x), subj(day), subj(y), subj(next), dec(3)];
        ("load_two", args)
    };
    let one = || price("x", "mon", decimal("1"));
    let no_figure = || price("x", "mon", subject("none"));
    let cases = [
        // Two lengths on record: whichever the count meets, one fails.
        (
            "two lengths",
            vec![one()],
            vec![length("mon", "2"), length("mon", "3")],
            vec![],
            load("x", "mon", 2),
            "refused",
        ),
        (
            "the other fails",
            vec![one()],
            vec![length("mon", "3"), length("mon", "2")],
            vec![],
            load("x", "mon", 2),
            "refused",
        ),
        (
            "a second length",
            vec![one()],
            vec![length("mon", "1")],
            vec![],
            ("lengthen", vec![subj("mon"), dec(2)]),
            "refused",
        ),
        (
            "whole",
            vec![one()],
            vec![length("mon", "2.0")],
            vec![],
            load("x", "mon", 2),
            "accepted",
        ),
        (
            "no length",
            vec![one()],
            vec![],
            vec![],
            load("x", "mon", 2),
            "accepted",
        ),
        (
            "no price",
            vec![],
            vec![],
            vec![],
            ("lengthen", vec![subj("mon"), dec(2)]),
            "accepted",
        ),
        (
            "a broken day left alone",
            vec![one()],
            vec![length("mon", "9")],
            vec![],
            load("x", "tue", 2),
            "accepted",
        ),
        // (x, tue) belongs to neither case.
        (
            "two days",
            vec![price("x", "tue", decimal("1"))],
            vec![length("mon", "1"), length("tue", "9")],
            vec![],
            two("x", "mon", "y", "wed"),
            "accepted",
        ),
        (
            "two whole days",
            vec![],
            vec![length("mon", "1"), length("tue", "1")],
            vec![],
            two("x", "mon", "y", "tue"),
            "accepted",
        ),
        (
            "two days, one short",
            vec![],
            vec![length("mon", "1"), length("tue", "2")],
            vec![],
            two("x", "mon", "y", "tue"),
            "refused",
        ),
        // One figure in two spellings.
        (
            "7 and 7.0",
            vec![price("x", "mon", decimal("7.0"))],
            vec![],
            vec![decimal("7.00")],
            load("y", "tue", 7),
            "refused",
        ),
        (
            "7.0 watched",
            vec![
                price("x", "mon", decimal("7.0")),
                price("x", "tue", decimal("7")),
            ],
            vec![],
            vec![],
            ("watch", vec![dec(7)]),
            "refused",
        ),
        // The rule's `day` is a dataset, and the definition's a day.
        (
            "a full day",
            vec![
                one(),
                price("y", "mon", decimal("1")),
                price("z", "mon", decimal("2")),
                price("w", "mon", decimal("2")),
            ],
            vec![],
            vec![],
            load("x", "mon", 3),
            "refused",
        ),
        (
            "no figure to add",
            vec![no_figure()],
            vec![],
            vec![],
            load("x", "mon", 1),
            "raised",
        ),
        (
            "no figure, unseen",
            vec![no_figure()],
            vec![],
            vec![],
            ("lengthen", vec![subj("tue"), dec(1)]),
            "accepted",
        ),
        (
            "no figure, another day",
            vec![no_figure()],
            vec![],
            vec![],
            load("x", "tue", 1),
            "accepted",
        ),
    ];
    for (label, prices, lengths, watched, (act, args), expected) in cases {
        reset_db(&pool).await;
        insert_rows(&pool, "Price", &prices).await;
        insert_rows(&pool, "DayLength", &lengths).await;
        let watched: Vec<_> = watched
            .into_iter()
            .map(|w| serde_json::json!([w]))
            .collect();
        insert_rows(&pool, "Watched", &watched).await;
        // Of an inherited record the full check may name another rule or
        // raise for another case, so only the case-bound one is compared.
        let Ok(Some(Judged { kernel, mut sets })) =
            judge(&pool, &prepared, &[&sql_set], act, args).await
        else {
            panic!("{label}: the act is not decided");
        };
        let (_, stage2) = sets.pop().expect("one set");
        let decided = match (kernel, stage2) {
            (Err(expected), Err(PgError::Kernel(got))) if got == expected => "raised",
            (Ok(Outcome::Accepted { .. }), Ok(None)) => "accepted",
            (Ok(kernel @ Outcome::Rejected { .. }), Ok(stage2)) => {
                let obs = ProbeObservation {
                    kernel: Some(kernel),
                    stage1: stage2.clone(),
                    stage2,
                };
                assert_eq!(governed_contract(&obs), Ok(false), "{label}");
                "refused"
            }
            (kernel, stage2) => panic!("{label}: kernel {kernel:?}, case-bound {stage2:?}"),
        };
        assert_eq!(decided, expected, "{label}");
    }
}

/// A comparison that calls calculations is refused, and fails, as if each
/// were written out where it is called: with the figures it compared, and
/// with the kernel's own error.
#[tokio::test]
async fn a_called_calculation_reports_as_if_written_out() {
    let source = |rule: &str| {
        format!(
            "program calls
predicate Price(dataset: Subject, day: Subject, price: Decimal)
define prices_on(day) = (count(Price(_, day, _)))
define total(dataset, day) = (sum(p | Price(dataset, day, p)))
define twice(x) = (x * 2)
define above(x, day) = (x - prices_on(day))
define share(day) = (12 / (prices_on(day) - 2))
invariant the_rule:
    Price(day, x, price) implies {rule}
transformation load(dataset, day, price):
    admit Price(dataset, day, price)
"
        )
    };
    let held = [(
        "Price",
        serde_json::json!([subject("x"), subject("mon"), decimal("3")]),
    )];
    // The act brings a price of 5 for the same day: two prices, 8 in all.
    for (rule, expected) in [
        ("prices_on(x) <= 1", "refused"),
        ("prices_on(x) <= 2", "accepted"),
        ("1 >= prices_on(x)", "refused"),
        ("prices_on(x) + 1 <= 2", "refused"),
        ("prices_on(x) + 1 <= 3", "accepted"),
        ("total(day, x) - prices_on(x) = 5", "refused"),
        ("total(day, x) - prices_on(x) = 6", "accepted"),
        // `above` has a `day` and an `x` of its own.
        ("above(price, x) <= 2", "refused"),
        ("twice(price) + above(price, x) <= 12", "refused"),
        ("twice(price) + above(price, x) <= 13", "accepted"),
        ("twice(2) >= price", "refused"),
        ("share(x) <= 5", "failed"),
        ("share(x) + 1 <= 5", "failed"),
        ("above(price, x) / (prices_on(x) - 2) <= 5", "failed"),
    ] {
        let act = vec![subj("x"), subj("mon"), dec(5)];
        let decided = match arithmetic_probe(&source(rule), &held, "load", act).await {
            Verdict::Accepted => "accepted",
            Verdict::Rejected => "refused",
            Verdict::Errored(e) => {
                assert_eq!(e, EvalError::DivisionByZero, "{rule}");
                "failed"
            }
        };
        assert_eq!(decided, expected, "{rule}");
    }
}

/// Additions of many operands, in tens so that the expression stays shallow.
fn added(operands: &[String]) -> String {
    let tens: Vec<String> = operands
        .chunks(10)
        .map(|ten| format!("({})", ten.join(" + ")))
        .collect();
    tens.join(" + ")
}

/// PostgreSQL takes at most 100 arguments in a call, so a calculation's
/// operands are gathered fifty at a time. At each side of that limit, and
/// over three groups, every one of them reaches the kernel: the values
/// compared and the error both turn on the last column.
#[tokio::test]
async fn a_calculation_over_many_operands_reports_as_the_kernel() {
    for count in [50_i64, 51, 120] {
        let columns: Vec<String> = (0..count).map(|i| format!("c{i}")).collect();
        let (names, sum) = (columns.join(", "), added(&columns));
        let source = |rule: &str| {
            format!(
                "program many
predicate Row({}: Decimal)
define repeated(x) = ({} + 0)
invariant the_rule:
    Row({names}) implies {rule}
transformation load({names}):
    admit Row({names})
",
                columns.join(": Decimal, "),
                added(&vec!["x".to_string(); columns.len()]),
            )
        };
        let last = columns.len() - 1;
        let total: i64 = (1..=count).sum();
        for (rule, fails) in [
            ("repeated(7) <= 5".to_string(), false),
            (format!("repeated(c{last}) <= 5"), false),
            (format!("{sum} <= 5"), false),
            (format!("1 / (repeated(7) - {}) <= 5", 7 * count), true),
            (
                format!("1 / (repeated(c{last}) - {}) <= 5", count * count),
                true,
            ),
            (format!("1 / ({sum} - {total}) <= 5"), true),
        ] {
            let act: Vec<EvalValue> = (1..=count).map(dec).collect();
            let decided = arithmetic_probe(&source(&rule), &[], "load", act).await;
            let expected = match decided {
                Verdict::Errored(e) => fails && e == EvalError::DivisionByZero,
                Verdict::Rejected => !fails,
                Verdict::Accepted => false,
            };
            assert!(expected, "{count} operands: {rule}");
        }
    }
}

/// The same for a calculation's totals: the last is the only one that is
/// not 1, so losing any of them changes the error.
#[tokio::test]
async fn a_calculation_over_many_totals_reports_as_the_kernel() {
    for count in [100_usize, 101, 120] {
        let mut totals = vec!["rows(x)".to_string(); count - 1];
        totals.push("weight(x)".to_string());
        let sum = added(&totals);
        let source = |rule: &str| {
            format!(
                "program many_totals
predicate Row(x: Subject, weight: Decimal)
define rows(x) = (count(Row(x, _)))
define weight(x) = (sum(w | Row(x, w)))
invariant the_rule:
    Row(x, _) implies {rule}
transformation load(x, weight):
    admit Row(x, weight)
"
            )
        };
        let total = count + 6;
        for (rule, fails) in [
            (format!("{sum} <= 5"), false),
            (format!("1 / ({sum} - {total}) <= 5"), true),
        ] {
            let act = vec![subj("a"), dec(7)];
            let decided = arithmetic_probe(&source(&rule), &[], "load", act).await;
            let expected = match decided {
                Verdict::Errored(e) => fails && e == EvalError::DivisionByZero,
                Verdict::Rejected => !fails,
                Verdict::Accepted => false,
            };
            assert!(expected, "{count} totals: {rule}");
        }
    }
}
