//! A proposal under way while the owner gives a predicate other fields.
//!
//! What must hold is that no claim is stored in fields nobody reads any
//! more. Both sides run in serializable transactions and each reads what
//! the other writes, so PostgreSQL lets them stand only in an order where
//! that is so. It is not that nothing of the old rules commits later: a
//! proposal that touches none of the changed predicates counts as before
//! the change.
//!
//! The attacker capability modelled is none: honest processes that
//! overlap. `DATABASE_URL`-gated.

use morpholog_core::{EvalValue, PreparedProgram, Transition};
use morpholog_test_support::subj;
use sqlx::PgPool;
use tokio::sync::oneshot;

use crate::propose::{propose_against_pg_holding, propose_against_pg_pausing};
use crate::{
    MisfitKind, PgError, PgProgram, PgProposalOutcome, Proposal, declare_fields, propose_against_pg,
};

const BEFORE: &str = "program clients
predicate Blocked(client: Subject)
predicate Order(order: Subject, client: Subject)
predicate Note(client: Subject)
transformation note(client):
    admit Note(client)
transformation block(client):
    admit Blocked(client)
transformation place(order, client):
    require not_blocked: not Blocked(client)
    admit Order(order, client)
";

const AFTER: &str = "program clients
predicate Blocked(client: Subject, reason: Subject)
predicate Order(order: Subject, client: Subject)
predicate Note(client: Subject)
transformation note(client):
    admit Note(client)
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

/// The old rules propose `held` and, before it commits, the owner gives
/// `Blocked` other fields and the new rules commit.
async fn changed_meanwhile(
    held: &Proposal,
    after_decide: bool,
) -> (PgPool, Result<PgProposalOutcome, PgError>) {
    let pool = pool().await;
    let (before, after) = (programme(BEFORE), programme(AFTER));
    assert!(committed(
        &propose_against_pg(&pool, &before, &place("o1")).await
    ));
    let (there, there_rx) = oneshot::channel::<()>();
    let (go, go_rx) = oneshot::channel::<()>();
    let stop = async move || {
        there.send(()).unwrap();
        go_rx.await.unwrap();
    };
    let proposal = async {
        if after_decide {
            propose_against_pg_holding(&pool, &before, held, stop).await
        } else {
            propose_against_pg_pausing(&pool, &before, held, stop).await
        }
    };
    let change = async {
        there_rx.await.unwrap();
        let declared = declare_fields(&pool, &[after.prepared().clone()], None).await;
        let outcome = propose_against_pg(&pool, &after, &place("o2")).await;
        go.send(()).unwrap();
        (declared, outcome)
    };
    let (outcome, (declared, after)) = tokio::join!(proposal, change);
    declared.unwrap();
    assert!(committed(&after), "{after:?}");
    // Whatever became of it, the next one is told.
    match propose_against_pg(&pool, &before, held).await {
        Err(PgError::ProgramDoesNotFit { misfits, .. }) => {
            assert_eq!(misfits[0].kind, MisfitKind::FieldCount);
        }
        other => panic!("the old rules are refused: {other:?}"),
    }
    (pool, outcome)
}

/// A block in the old fields must not commit: the new rules would never
/// see it.
async fn a_block_in_the_old_fields(after_decide: bool) {
    let (pool, outcome) = changed_meanwhile(&act("block", vec![subj("acme")]), after_decide).await;
    assert!(
        matches!(outcome, Err(PgError::SerializationFailure)),
        "a retryable abort, not a success or a lost answer: {outcome:?}"
    );
    assert_eq!(blocked(&pool).await, 0, "its claim went with it");
}

/// A note is the same under both rules. It may commit after the change, as
/// if before it, and leaves nothing the new rules misread.
#[tokio::test]
async fn a_proposal_that_touches_nothing_changed_may_still_commit() {
    let (pool, outcome) = changed_meanwhile(&act("note", vec![subj("acme")]), true).await;
    assert!(
        committed(&outcome) || matches!(outcome, Err(PgError::SerializationFailure)),
        "{outcome:?}"
    );
    assert_eq!(blocked(&pool).await, 0);
}

#[tokio::test]
async fn fields_changed_after_a_proposal_decided_stop_its_claim() {
    a_block_in_the_old_fields(true).await;
}

#[tokio::test]
async fn fields_changed_after_a_proposal_read_its_claims_stop_its_claim() {
    a_block_in_the_old_fields(false).await;
}

/// The other order: the owner's change has been compared and waits to
/// commit while the old rules block a client. The block stands, so the
/// change does not.
#[tokio::test]
async fn a_claim_admitted_during_a_change_stops_it() {
    let pool = pool().await;
    let (before, after) = (programme(BEFORE), programme(AFTER));
    assert!(committed(
        &propose_against_pg(&pool, &before, &place("o1")).await
    ));

    let mut change = crate::txn::begin_isolated_tx(&pool, crate::txn::TxIsolation::Serializable)
        .await
        .unwrap();
    let misfits: serde_json::Value =
        sqlx::query_scalar("SELECT morpholog.declare_fields($1, $2, NULL)")
            .bind(crate::fit::declares(after.prepared().program()))
            .bind([after.prepared().model_hash()])
            .fetch_one(&mut *change)
            .await
            .unwrap();
    assert_eq!(misfits, serde_json::json!([]), "no claim is in its way yet");
    let block = act("block", vec![subj("acme")]);
    assert!(committed(&propose_against_pg(&pool, &before, &block).await));
    let late = change.commit().await.unwrap_err();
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
