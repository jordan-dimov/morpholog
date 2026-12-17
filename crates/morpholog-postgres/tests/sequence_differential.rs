//! A sequence of acts, decided step by step by the kernel over an
//! in-memory state and by PostgreSQL over its tables. Attacker
//! capability: none. The defect modelled is one a single-act
//! differential cannot see: a missed retraction, a stale scoped load, a
//! refusal that leaks a row, an effect recorded twice, a drift that
//! changes a later decision. After every act the two sides decide alike,
//! the tables hold exactly the model's claims, and the audit, outbox and
//! rejection rows move only as the decision says.
//!
//! Witness values are observational where several bindings break a rule,
//! so a refusal is compared by its reason, its kind and its witness's
//! variables.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use std::cell::RefCell;
use std::collections::BTreeSet;

use morpholog_core::{
    ClaimInstance, EvalValue, Outcome, ParamKind, Program, RejectionReason, State, Transition,
    transformation_param_kinds,
};
use morpholog_postgres::{
    PgError, PgPool, PgProgram, PgProposalOutcome, RefusedBy, propose_against_pg, read_claims,
};
use morpholog_test_support::differential::{sample_args, sample_value};
use morpholog_test_support::{fresh, propose, subj, test_actor};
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
        by_invariant: bool,
        witness: BTreeSet<String>,
    },
    Error(String),
}

fn sorted<T: std::fmt::Debug>(items: &[T]) -> Vec<String> {
    let mut out: Vec<String> = items.iter().map(|i| format!("{i:?}")).collect();
    out.sort();
    out
}

fn variables(witness: &[morpholog_core::WitnessBinding]) -> BTreeSet<String> {
    witness
        .iter()
        .map(|b| format!("{:?}{:?}", b.var, b.index))
        .collect()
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
    rejected: usize,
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
        let kernel = match propose(program, &transition, &model, &mut fresh()) {
            Ok(Outcome::Accepted {
                asserted_claims,
                retracted_claims,
                emitted_intents,
                candidate_state,
            }) => {
                model = candidate_state;
                Decided::Accepted {
                    asserted: sorted(&asserted_claims),
                    retracted: sorted(&retracted_claims),
                    emitted: sorted(&emitted_intents),
                }
            }
            Ok(Outcome::Rejected { reason }) => Decided::Rejected {
                reason: reason.to_string(),
                by_invariant: matches!(reason, RejectionReason::Invariant { .. }),
                witness: variables(reason.witness()),
            },
            Err(e) => Decided::Error(format!("{e:?}")),
        };

        let before = rows(pool).await;
        let durable = match propose_against_pg(pool, pg, &common::attested(&transition)).await {
            Ok(PgProposalOutcome::Committed {
                asserted_claims,
                retracted_claims,
                emitted_intents,
                ..
            }) => Decided::Accepted {
                asserted: sorted(&asserted_claims),
                retracted: sorted(&retracted_claims),
                emitted: sorted(&emitted_intents),
            },
            Ok(PgProposalOutcome::Rejected {
                reason,
                witness,
                refused_by,
                ..
            }) => Decided::Rejected {
                reason,
                by_invariant: refused_by == RefusedBy::Invariant,
                witness: variables(&witness),
            },
            Err(PgError::Kernel(e)) => Decided::Error(format!("{e:?}")),
            Err(e) => panic!("{at}: failed operationally: {e:?}"),
        };
        prop_assert_eq!(&durable, &kernel, "{}", at);

        let (audit, outbox, rejections) = rows(pool).await;
        let added = (audit - before.0, outbox - before.1, rejections - before.2);
        let expected = match &kernel {
            Decided::Accepted {
                emitted, retracted, ..
            } => {
                let mut seen = seen.borrow_mut();
                seen.accepted += 1;
                seen.retracting += usize::from(!retracted.is_empty());
                (1, i64::try_from(emitted.len()).unwrap(), 0)
            }
            Decided::Rejected { .. } => {
                seen.borrow_mut().rejected += 1;
                (0, 0, 1)
            }
            Decided::Error(_) => (0, 0, 0),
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
    }
    Ok(())
}

/// Generated sequences of a programme's acts, each checked at every
/// prefix. The shrunk sequence is printed on a failure; pin it as a test.
fn sequences_agree(program: &Program) -> Seen {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pool = runtime.block_on(common::test_pool());
    let pg = common::pg_program(program.clone());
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
            runtime.block_on(agree(&pool, program, &pg, &kinds, &acts, &seen))
        })
        .unwrap_or_else(|e| panic!("{}: {e}", program.name));
    let seen = seen.into_inner();
    eprintln!(
        "{}: {} acceptances, {} retracting, {} refusals",
        program.name, seen.accepted, seen.retracting, seen.rejected
    );
    seen
}

#[test]
fn a_ledgers_sequences_decide_and_persist_as_the_kernel_does() {
    let seen = sequences_agree(&morpholog_examples::double_entry_ledger::program());
    assert!(seen.accepted > 0 && seen.rejected > 0, "anti-vacuity");
}

#[test]
fn verified_revenues_sequences_decide_and_persist_as_the_kernel_does() {
    let seen = sequences_agree(&morpholog_examples::verified_revenue::program());
    assert!(
        seen.accepted > 0 && seen.retracting > 0 && seen.rejected > 0,
        "anti-vacuity"
    );
}
