//! A programme in flight while another gives one of its predicates other
//! fields.
//!
//! The predicate is empty when the other programme is checked, so nothing
//! in its way shows the claim the first is about to write. Both read the
//! record of fitted programmes inside a serializable transaction, so
//! PostgreSQL lets the two stand only in an order where neither misread
//! the other. Each test stops one at a different point.
//!
//! The attacker capability modelled is none: honest processes that
//! overlap. `DATABASE_URL`-gated.

use morpholog_core::{EvalValue, PreparedProgram, Transition};
use morpholog_test_support::subj;
use sqlx::PgPool;
use tokio::sync::oneshot;

use crate::propose::{propose_against_pg_holding, propose_against_pg_pausing};
use crate::{MisfitKind, PgError, PgProgram, PgProposalOutcome, Proposal, propose_against_pg};

const BEFORE: &str = "program clients
predicate Blocked(client: Subject)
predicate Order(order: Subject, client: Subject)
transformation block(client):
    admit Blocked(client)
transformation place(order, client):
    require not_blocked: not Blocked(client)
    admit Order(order, client)
";

const AFTER: &str = "program clients
predicate Blocked(client: Subject, reason: Subject)
predicate Order(order: Subject, client: Subject)
transformation block(client):
    admit Blocked(client, #unpaid)
transformation place(order, client):
    require not_blocked: not Blocked(client, _)
    admit Order(order, client)
";

async fn pool() -> PgPool {
    let url = std::env::var("DATABASE_URL")
        .expect("DATABASE_URL must be set for these tests (e.g. postgres:///morpholog_dev)");
    let pool = PgPool::connect(&crate::with_connection_defaults(&url))
        .await
        .expect("failed to connect to PostgreSQL test database");
    crate::testing::reset_database(&pool).await.expect("reset");
    pool
}

fn programme(source: &str) -> PgProgram {
    let program = morpholog_surface::parse_program(source).expect("parses");
    PgProgram::new(PreparedProgram::new(program).expect("prepares"))
}

fn act(name: &str, args: Vec<EvalValue>) -> Proposal {
    Proposal::gateway(&Transition {
        transformation_name: name.into(),
        args,
        actor: "desk".into(),
        decided_at: None,
    })
}

fn place(order: &str) -> Proposal {
    act("place", vec![subj(order), subj("acme")])
}

fn committed(outcome: &Result<PgProposalOutcome, PgError>) -> bool {
    matches!(outcome, Ok(PgProposalOutcome::Committed { .. }))
}

async fn blocked(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM morpholog.claims WHERE predicate_name = 'Blocked'")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The old rules block a client and, before they commit, the new rules
/// are activated and commit an order. The block must not commit: the new
/// rules would never see it.
async fn activated_meanwhile(held_after_decide: bool) {
    let pool = pool().await;
    let (before, after) = (programme(BEFORE), programme(AFTER));
    assert!(committed(
        &propose_against_pg(&pool, &before, &place("o1")).await
    ));

    let block = act("block", vec![subj("acme")]);
    let (there, there_rx) = oneshot::channel::<()>();
    let (go, go_rx) = oneshot::channel::<()>();
    let stop = async move || {
        there.send(()).unwrap();
        go_rx.await.unwrap();
    };
    let held = async {
        if held_after_decide {
            propose_against_pg_holding(&pool, &before, &block, stop).await
        } else {
            propose_against_pg_pausing(&pool, &before, &block, stop).await
        }
    };
    let activation = async {
        there_rx.await.unwrap();
        let outcome = propose_against_pg(&pool, &after, &place("o2")).await;
        go.send(()).unwrap();
        outcome
    };
    let (held, activation) = tokio::join!(held, activation);
    assert!(committed(&activation), "{activation:?}");
    assert!(
        matches!(held, Err(PgError::SerializationFailure)),
        "a retryable abort, not a success or a lost answer: {held:?}"
    );
    assert_eq!(blocked(&pool).await, 0, "its claim went with it");
    // The retry is told why.
    match propose_against_pg(&pool, &before, &block).await {
        Err(PgError::ProgramDoesNotFit { misfits, .. }) => {
            assert_eq!(misfits[0].kind, MisfitKind::Retired);
        }
        other => panic!("the retired rules are refused: {other:?}"),
    }
}

#[tokio::test]
async fn rules_replaced_after_a_proposal_decided_cannot_commit_it() {
    activated_meanwhile(true).await;
}

#[tokio::test]
async fn rules_replaced_after_a_proposal_read_its_claims_cannot_commit_it() {
    activated_meanwhile(false).await;
}

/// The other order: the new rules have been checked and wait to be
/// recorded while the old ones block a client. The block stands, so the
/// check is run again and refuses the new rules.
#[tokio::test]
async fn a_claim_admitted_during_a_check_is_seen_by_it() {
    let pool = pool().await;
    let (before, after) = (programme(BEFORE), programme(AFTER));
    assert!(committed(
        &propose_against_pg(&pool, &before, &place("o1")).await
    ));

    let mut check = crate::txn::begin_isolated_tx(&pool, crate::txn::TxIsolation::Serializable)
        .await
        .unwrap();
    let misfits: serde_json::Value = sqlx::query_scalar("SELECT morpholog.fit_program($1, $2)")
        .bind(after.prepared().model_hash())
        .bind(crate::fit::declares(after.prepared().program()))
        .fetch_one(&mut *check)
        .await
        .unwrap();
    assert_eq!(misfits, serde_json::json!([]), "no claim is in its way yet");
    let block = act("block", vec![subj("acme")]);
    assert!(committed(&propose_against_pg(&pool, &before, &block).await));
    let late = check.commit().await.unwrap_err();
    assert_eq!(
        late.as_database_error().unwrap().code().as_deref(),
        Some("40001")
    );

    match propose_against_pg(&pool, &after, &place("o2")).await {
        Err(PgError::ProgramDoesNotFit { misfits, .. }) => {
            assert_eq!(misfits[0].kind, MisfitKind::FieldCount);
        }
        other => panic!("the new rules would miss the block: {other:?}"),
    }
    assert!(committed(
        &propose_against_pg(&pool, &before, &act("block", vec![subj("bo")])).await
    ));
    assert_eq!(blocked(&pool).await, 2);
}
