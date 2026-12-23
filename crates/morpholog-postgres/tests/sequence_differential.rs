//! A sequence of acts, decided step by step by the kernel over an
//! in-memory state and by PostgreSQL over its tables. Attacker
//! capability: none. The defect modelled is one a single-act
//! differential cannot see: a missed retraction, a stale scoped load, a
//! refusal that leaks a row, an effect recorded twice, a drift that
//! changes a later decision. After every act the two sides decide alike,
//! the tables hold exactly the model's claims, and the audit, outbox and
//! rejection rows move only as the decision says and record what it
//! decided.
//!
//! Witness values are observational where several bindings break a rule,
//! so a refusal is compared by its reason, its kind and its witness's
//! variables.
//!
//! Every sequence runs twice, under the programme's own plan and with the
//! interpreter for every invariant, so both evaluators are held to the
//! kernel on the path that writes before it checks.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use std::cell::RefCell;
use std::collections::BTreeSet;

use morpholog_core::{
    ClaimInstance, EvalError, EvalValue, Outcome, ParamKind, PreparedProgram, Program,
    RejectionReason, State, Transition, transformation_param_kinds,
};
use morpholog_postgres::{
    PgError, PgPool, PgProgram, PgProposalOutcome, RefusedBy, list_audit_rows, list_outbox_rows,
    propose_against_pg, read_claims,
};
use morpholog_test_support::differential::{sample_args, sample_value};
use morpholog_test_support::{dec, fresh, propose, subj, test_actor};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};

mod common;

/// One act: a transformation, by position, and one choice per parameter.
/// Three choices in four take a value the record already holds, of the
/// parameter's kind, or a subject the programme names; the rest take a
/// fresh sample. So acts meet the keys earlier acts made, and the
/// literals the gates ask for, and a shrunk act is still a list of
/// numbers.
type Act = (usize, Vec<u64>);

const MOST_PARAMETERS: usize = 10;

/// The subjects a programme names as literals, such as a purpose a gate
/// asks for: an argument can match one only by naming it.
fn named_subjects(program: &Program) -> Vec<EvalValue> {
    let text = morpholog_core::format::format_program(program);
    let names: BTreeSet<&str> = text
        .split('#')
        .skip(1)
        .filter_map(|rest| {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            (end > 0).then(|| &rest[..end])
        })
        .collect();
    names.into_iter().map(subj).collect()
}

/// The arguments one act's choices name, against what the model holds.
fn arguments(
    program: &Program,
    kinds: &[ParamKind],
    t: usize,
    choices: &[u64],
    known: &[EvalValue],
) -> Vec<EvalValue> {
    let transformation = &program.transformations[t];
    kinds
        .iter()
        .zip(choices)
        .enumerate()
        .map(|(i, (kind, &choice))| {
            if let ParamKind::Concrete(kind) = kind {
                let held: Vec<&EvalValue> = known.iter().filter(|v| v.kind() == *kind).collect();
                if choice % 4 != 3 && !held.is_empty() {
                    return held[usize::try_from(choice / 4).unwrap() % held.len()].clone();
                }
                if let Some(value) = sample_value(kind, choice) {
                    return value;
                }
            }
            sample_args(program, transformation, choice).expect("arguments of every kind")[i]
                .clone()
        })
        .collect()
}

/// What one side decided, by meaning.
#[derive(Debug, PartialEq)]
enum Decided {
    Accepted {
        asserted: Vec<String>,
        retracted: Vec<String>,
        emitted: Vec<String>,
    },
    Rejected {
        reason: String,
        rule: Option<String>,
        by_invariant: bool,
        witness: BTreeSet<String>,
    },
    Error(EvalError),
}

fn sorted<T: std::fmt::Debug>(items: &[T]) -> Vec<String> {
    let mut out: Vec<String> = items.iter().map(|i| format!("{i:?}")).collect();
    out.sort();
    out
}

fn intents<'a>(items: impl Iterator<Item = (&'a str, &'a [EvalValue])>) -> Vec<String> {
    let mut out: Vec<String> = items
        .map(|(name, args)| format!("{name}{args:?}"))
        .collect();
    out.sort();
    out
}

fn variables(witness: &[morpholog_core::WitnessBinding]) -> BTreeSet<String> {
    witness
        .iter()
        .map(|b| format!("{:?}{:?}", b.var, b.index))
        .collect()
}

/// The rule a refusal names, if it names one.
fn named_rule(reason: &RejectionReason) -> Option<String> {
    match reason {
        RejectionReason::Invariant { name, .. } => Some(name.to_string()),
        RejectionReason::Require { name, .. } | RejectionReason::BindNone { name, .. } => {
            name.as_ref().map(ToString::to_string)
        }
        RejectionReason::RepeatedIntent { .. } => None,
    }
}

/// A refusal's identity as a rejection row stores it: its kind, its rule
/// (an unnamed gate stores its rendered expression), and an invariant's
/// version.
fn stored_identity(reason: &RejectionReason) -> (String, String, Option<i64>) {
    let (kind, rule, version) = match reason {
        RejectionReason::Invariant { name, version, .. } => {
            ("invariant", name.to_string(), Some(i64::from(*version)))
        }
        RejectionReason::Require { name, rendered, .. } => (
            "require",
            name.as_ref().map_or(rendered.clone(), ToString::to_string),
            None,
        ),
        RejectionReason::BindNone { name, rendered, .. } => (
            "bind",
            name.as_ref().map_or(rendered.clone(), ToString::to_string),
            None,
        ),
        RejectionReason::RepeatedIntent { rendered, .. } => ("emit", rendered.clone(), None),
    };
    (kind.to_owned(), rule, version)
}

/// The durable rows an act can add: audit, outbox, rejections.
async fn rows(pool: &PgPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM morpholog.audit),
                (SELECT count(*) FROM morpholog.outbox),
                (SELECT count(*) FROM morpholog.rejections)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[derive(Default)]
struct Seen {
    accepted: usize,
    retracting: usize,
    emitting: usize,
    rejected: usize,
    errors: usize,
}

/// Run the acts on an empty record on both sides, checking every prefix.
async fn agree(
    pool: &PgPool,
    program: &Program,
    pg: &PgProgram,
    kinds: &[Vec<ParamKind>],
    acts: &[Act],
    seen: &RefCell<Seen>,
) -> Result<(), TestCaseError> {
    common::reset_db(pool).await;
    let named = named_subjects(program);
    let mut model = State::default();
    for (step, (t, choices)) in acts.iter().enumerate() {
        let transformation = &program.transformations[*t];
        let mut known: Vec<EvalValue> = named.clone();
        for claim in model.claims().iter() {
            for value in &claim.args {
                if !known.contains(value) {
                    known.push(value.clone());
                }
            }
        }
        let args = arguments(program, &kinds[*t], *t, choices, &known);
        let transition = Transition {
            transformation_name: transformation.name.clone(),
            args,
            actor: test_actor(),
            decided_at: None,
        };
        let at = format!("step {step}, {} {:?}", transformation.name, transition.args);
        decide_alike(pool, program, pg, &mut model, &transition, &at, seen).await?;
    }
    Ok(())
}

/// Decide one act on both sides, then read back what PostgreSQL stored:
/// the audit row and outbox rows of a commit, the rejection row of a
/// refusal, and the claims.
async fn decide_alike(
    pool: &PgPool,
    program: &Program,
    pg: &PgProgram,
    model: &mut State,
    transition: &Transition,
    at: &str,
    seen: &RefCell<Seen>,
) -> Result<(), TestCaseError> {
    let kernel_outcome = propose(program, transition, model, &mut fresh());
    let kernel = match &kernel_outcome {
        Ok(Outcome::Accepted {
            asserted_claims,
            retracted_claims,
            emitted_intents,
            ..
        }) => Decided::Accepted {
            asserted: sorted(asserted_claims),
            retracted: sorted(retracted_claims),
            emitted: sorted(emitted_intents),
        },
        Ok(Outcome::Rejected { reason }) => Decided::Rejected {
            reason: reason.to_string(),
            rule: named_rule(reason),
            by_invariant: matches!(reason, RejectionReason::Invariant { .. }),
            witness: variables(reason.witness()),
        },
        Err(e) => Decided::Error(e.clone()),
    };

    let before = rows(pool).await;
    let mut committed = None;
    let durable = match propose_against_pg(pool, pg, &common::attested(transition)).await {
        Ok(PgProposalOutcome::Committed {
            transition_id,
            asserted_claims,
            retracted_claims,
            emitted_intents,
            ..
        }) => {
            committed = Some(transition_id);
            Decided::Accepted {
                asserted: sorted(&asserted_claims),
                retracted: sorted(&retracted_claims),
                emitted: sorted(&emitted_intents),
            }
        }
        Ok(PgProposalOutcome::Rejected {
            reason,
            rule,
            witness,
            refused_by,
            ..
        }) => Decided::Rejected {
            reason,
            rule,
            by_invariant: refused_by == RefusedBy::Invariant,
            witness: variables(&witness),
        },
        Err(PgError::Kernel(e)) => Decided::Error(e),
        Err(e) => panic!("{at}: failed operationally: {e:?}"),
    };
    prop_assert_eq!(&durable, &kernel, "{}", at);

    let (audit, outbox, rejections) = rows(pool).await;
    let added = (audit - before.0, outbox - before.1, rejections - before.2);
    let expected = match kernel_outcome {
        Ok(Outcome::Accepted {
            asserted_claims,
            retracted_claims,
            emitted_intents,
            candidate_state,
        }) => {
            {
                let mut seen = seen.borrow_mut();
                seen.accepted += 1;
                seen.retracting += usize::from(!retracted_claims.is_empty());
                seen.emitting += usize::from(!emitted_intents.is_empty());
            }
            let id = committed.expect("a commit");
            let row = list_audit_rows(pool)
                .await
                .unwrap()
                .into_iter()
                .find(|row| row.transition_id == id);
            prop_assert!(row.is_some(), "{}: no audit row for the commit", at);
            let row = row.unwrap();
            prop_assert_eq!(
                (&row.transformation_name, &row.arguments, &row.actor),
                (
                    &transition.transformation_name,
                    &transition.args,
                    &transition.actor
                ),
                "{}: the audit row's act",
                at
            );
            prop_assert_eq!(
                (
                    sorted(&row.asserted_claims),
                    sorted(&row.retracted_claims),
                    sorted(&row.emitted_intents)
                ),
                (
                    sorted(&asserted_claims),
                    sorted(&retracted_claims),
                    sorted(&emitted_intents)
                ),
                "{}: the audit row's changes",
                at
            );
            let queued = list_outbox_rows(pool, None, None).await.unwrap();
            prop_assert_eq!(
                intents(
                    queued
                        .iter()
                        .filter(|row| row.transition_id == id)
                        .map(|row| (row.intent_type.as_str(), row.arguments.as_slice()))
                ),
                intents(
                    emitted_intents
                        .iter()
                        .map(|i| (i.name.as_str(), i.args.as_slice()))
                ),
                "{}: the outbox rows",
                at
            );
            let expected = (1, i64::try_from(emitted_intents.len()).unwrap(), 0);
            *model = candidate_state;
            expected
        }
        Ok(Outcome::Rejected { reason }) => {
            seen.borrow_mut().rejected += 1;
            let (name, arguments, kind, rule, version): (
                String,
                serde_json::Value,
                String,
                String,
                Option<i64>,
            ) = sqlx::query_as(
                "SELECT transformation_name, arguments, kind, rule, invariant_version
                 FROM morpholog.rejections ORDER BY rejected_at DESC, rejection_id DESC LIMIT 1",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            prop_assert_eq!(
                (name, arguments),
                (
                    transition.transformation_name.to_string(),
                    serde_json::to_value(&transition.args).unwrap()
                ),
                "{}: the rejection row's act",
                at
            );
            prop_assert_eq!(
                (kind, rule, version),
                stored_identity(&reason),
                "{}: the rejection row's rule",
                at
            );
            (0, 0, 1)
        }
        Err(_) => {
            seen.borrow_mut().errors += 1;
            (0, 0, 0)
        }
    };
    prop_assert_eq!(
        added,
        expected,
        "{}: audit, outbox and rejection rows added",
        at
    );

    let stored: Vec<ClaimInstance> = read_claims(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|read| read.claim)
        .collect();
    let modelled: Vec<ClaimInstance> = model.claims().iter().cloned().collect();
    prop_assert_eq!(sorted(&stored), sorted(&modelled), "{}: the claims", at);
    Ok(())
}

/// The programme's own plan, and the interpreter for every invariant.
fn plans(program: &Program) -> [PgProgram; 2] {
    let prepared = || PreparedProgram::new(program.clone()).expect("the programme is valid");
    [
        PgProgram::new(prepared()),
        PgProgram::interpreted(prepared()),
    ]
}

/// Generated sequences of a programme's acts, each checked at every
/// prefix. The shrunk sequence is printed on a failure; pin it as a test.
fn sequences_agree(program: &Program, pg: &PgProgram) -> Seen {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pool = runtime.block_on(common::test_pool());
    let seen = RefCell::new(Seen::default());
    let validated = program.validated().expect("the programme validates");
    let kinds: Vec<Vec<ParamKind>> = program
        .transformations
        .iter()
        .map(|t| {
            let kinds = transformation_param_kinds(&validated, &t.name).expect("parameter kinds");
            assert!(
                kinds.len() <= MOST_PARAMETERS,
                "{} has too many parameters",
                t.name
            );
            kinds.into_iter().map(|(_, kind)| kind).collect()
        })
        .collect();
    let act = (
        0..program.transformations.len(),
        proptest::collection::vec(0u64..32, MOST_PARAMETERS),
    );
    let acts = proptest::collection::vec(act, 1..30);
    let mut runner = TestRunner::new(Config {
        cases: 64,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&acts, |acts| {
            runtime.block_on(agree(&pool, program, pg, &kinds, &acts, &seen))
        })
        .unwrap_or_else(|e| panic!("{}: {e}", program.name));
    let seen = seen.into_inner();
    eprintln!(
        "{}: {} acceptances, {} retracting, {} emitting, {} refusals, {} errors",
        program.name, seen.accepted, seen.retracting, seen.emitting, seen.rejected, seen.errors
    );
    seen
}

#[test]
fn a_ledgers_sequences_decide_and_persist_as_the_kernel_does() {
    let program = morpholog_examples::double_entry_ledger::program();
    for pg in plans(&program) {
        let seen = sequences_agree(&program, &pg);
        assert!(
            seen.accepted > 0 && seen.emitting > 0 && seen.rejected > 0,
            "anti-vacuity"
        );
    }
}

#[test]
fn verified_revenues_sequences_decide_and_persist_as_the_kernel_does() {
    let program = morpholog_examples::verified_revenue::program();
    for pg in plans(&program) {
        let seen = sequences_agree(&program, &pg);
        assert!(seen.accepted > 0 && seen.rejected > 0, "anti-vacuity");
    }
}

/// A pinned sequence that retracts, which a drawn one may never do: a
/// figure with a standing, its correction, and a standing revoked.
#[test]
fn a_pinned_sequence_retracts() {
    let program = morpholog_examples::verified_revenue::program();
    for pg in plans(&program) {
        let seen = pinned_sequence_agrees(
            &program,
            &pg,
            &[
                (
                    "admit_independent_verification",
                    vec![subj("asset"), subj("period"), dec(100), subj("v1")],
                ),
                (
                    "grant_standing",
                    vec![subj("v1"), subj("lending"), subj("bank"), subj("g1")],
                ),
                (
                    "correct_independent_verification",
                    vec![
                        subj("asset"),
                        subj("period"),
                        dec(90),
                        subj("v2"),
                        subj("v1"),
                    ],
                ),
                (
                    "grant_standing",
                    vec![subj("v2"), subj("lending"), subj("bank"), subj("g2")],
                ),
                (
                    "revoke_standing",
                    vec![subj("v2"), subj("lending"), subj("r1")],
                ),
            ],
        );
        assert_eq!((seen.accepted, seen.retracting, seen.rejected), (5, 2, 0));
    }
}

/// Rates set one after another: a gate that divides, an invariant that
/// caps, and a message queued for every rate set.
const RATES: &str = "\
program rates

predicate Rate(market: Subject, divisor: Decimal)
intent RateSet(market: Subject, divisor: Decimal)

invariant rates_are_capped:
    forall r in Rate(_, d): d <= 100

transformation set_rate(market: Subject, divisor: Decimal):
    require divides_ten: 10 / divisor > 0
    admit Rate(market, divisor)
    emit RateSet(market, divisor)
";

/// Decide a written sequence alike on both sides, each act by its name
/// and arguments.
fn pinned_sequence_agrees(
    program: &Program,
    pg: &PgProgram,
    acts: &[(&str, Vec<EvalValue>)],
) -> Seen {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pool = runtime.block_on(common::test_pool());
    runtime.block_on(common::reset_db(&pool));
    let seen = RefCell::new(Seen::default());
    let mut model = State::default();
    for (step, (name, args)) in acts.iter().enumerate() {
        let transition = Transition {
            transformation_name: (*name).into(),
            args: args.clone(),
            actor: test_actor(),
            decided_at: None,
        };
        let at = format!("step {step}, {name} {args:?}");
        runtime
            .block_on(decide_alike(
                &pool,
                program,
                pg,
                &mut model,
                &transition,
                &at,
                &seen,
            ))
            .unwrap_or_else(|e| panic!("{e}"));
    }
    seen.into_inner()
}

/// A pinned sequence that meets every outcome: a commit with a message,
/// a division by zero, a gate's refusal, an invariant's refusal, and a
/// commit after them all.
#[test]
fn a_pinned_sequence_meets_an_error_and_both_kinds_of_refusal() {
    let program = morpholog_surface::parse_program(RATES).unwrap();
    let acts = [("a", 2), ("b", 0), ("c", -1), ("d", 200), ("a", 5)]
        .map(|(market, divisor)| ("set_rate", vec![subj(market), dec(divisor)]));
    for pg in plans(&program) {
        let seen = pinned_sequence_agrees(&program, &pg, &acts);
        assert_eq!(
            (seen.accepted, seen.emitting, seen.rejected, seen.errors),
            (2, 2, 2, 1)
        );
    }
}
