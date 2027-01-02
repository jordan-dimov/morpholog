//! A predicate moved to a part of its own while acts and reads begin.
//!
//! A snapshot taken before the move, used after it, would look for the
//! claims in a part where it cannot see them, and find none. So every
//! transaction takes its lock on the claims before its snapshot, and waits
//! for a move under way.
//!
//! The attacker capability modelled is none: an operator and honest
//! processes that overlap. `DATABASE_URL`-gated.

use morpholog_core::{PreparedProgram, Transition};
use morpholog_test_support::subj;
use sqlx::PgPool;

use crate::storage::{Place, move_predicate_holding};
use crate::txn::{TxIsolation, begin_isolated_tx};
use crate::{LockPolicy, PgProgram, PgProposalOutcome, Proposal, propose_against_pg};

const ORDERS: &str = "program clients
predicate Blocked(client: Subject)
predicate Order(order: Subject, client: Subject)
transformation block(client):
    admit Blocked(client)
transformation place(order, client):
    require not_blocked: not Blocked(client)
    admit Order(order, client)
";

fn act(name: &str, args: &[&str]) -> Proposal {
    Proposal::gateway(&Transition {
        transformation_name: name.into(),
        args: args.iter().map(|a| subj(a)).collect(),
        actor: "desk".into(),
        decided_at: None,
    })
}

/// A database with one client blocked, and the programme.
async fn blocked() -> (PgPool, PgProgram) {
    let url = std::env::var("DATABASE_URL")
        .expect("DATABASE_URL must be set for these tests (e.g. postgres:///morpholog_dev)");
    let pool = PgPool::connect(&crate::with_connection_defaults(&url))
        .await
        .expect("failed to connect to PostgreSQL test database");
    crate::testing::reset_database(&pool).await.expect("reset");
    if crate::stored_predicates(&pool)
        .await
        .expect("asks")
        .iter()
        .any(|s| s.apart)
    {
        bring_back(&pool).await;
    }
    let program = morpholog_surface::parse_program(ORDERS).expect("parses");
    let program = PgProgram::new(PreparedProgram::new(program).expect("prepares"));
    let done = propose_against_pg(&pool, &program, &act("block", &["acme"]))
        .await
        .expect("runs");
    assert!(matches!(done, PgProposalOutcome::Committed { .. }));
    (pool, program)
}

/// Until another session waits for a lock that the move holds.
pub(crate) async fn someone_waits(pool: &PgPool) {
    for _ in 0..500 {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM pg_locks l JOIN pg_database d ON d.oid = l.database
                             WHERE NOT l.granted AND l.relation = 'morpholog.claims'::regclass
                               AND d.datname = current_database())",
        )
        .fetch_one(pool)
        .await
        .expect("asks");
        if waiting {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("nothing waited for the move");
}

async fn bring_back(pool: &PgPool) {
    crate::move_predicate(pool, "Blocked", false, &LockPolicy::default())
        .await
        .expect("comes back");
}

/// An act that begins during a move is refused by the claim that moved.
/// With an older snapshot it would not see the client blocked, and would
/// place the order.
#[tokio::test]
async fn an_act_that_begins_during_a_move_sees_what_moved() {
    let policy = LockPolicy::default();
    let (pool, program) = blocked().await;
    let split = Place::Split(crate::split::Split {
        by: 0,
        listed: [0].into(),
    });
    for (order, to) in [("o1", Place::Apart), ("o2", split), ("o3", Place::Shared)] {
        let order = act("place", &[order, "acme"]);
        let (begin, begun) = tokio::sync::oneshot::channel();
        let (outcome, moved) = tokio::join!(
            async {
                begun.await.expect("the move got its lock");
                propose_against_pg(&pool, &program, &order).await
            },
            move_predicate_holding(&pool, "Blocked", &to, &policy, async || {
                begin.send(()).expect("listening");
                someone_waits(&pool).await;
            })
        );
        assert_eq!(moved.expect("moves").claims, 1);
        let outcome = outcome.expect("runs");
        assert!(
            matches!(&outcome, PgProposalOutcome::Rejected { rule: Some(rule), .. } if rule == "not_blocked"),
            "{to:?}: {outcome:?}"
        );
    }
}

/// The same for every longer read, whose first query is on another table.
#[tokio::test]
async fn a_read_that_begins_during_a_move_sees_what_moved() {
    let policy = LockPolicy::default();
    for isolation in [
        TxIsolation::Serializable,
        TxIsolation::SerializableReadOnlyDeferrable,
        TxIsolation::RepeatableReadReadOnly,
    ] {
        let (pool, _) = blocked().await;
        let (begin, begun) = tokio::sync::oneshot::channel();
        let (seen, moved) = tokio::join!(
            async {
                begun.await.expect("the move got its lock");
                let mut tx = begin_isolated_tx(&pool, isolation).await.expect("begins");
                let _: i64 = sqlx::query_scalar("SELECT count(*) FROM morpholog.audit")
                    .fetch_one(&mut *tx)
                    .await
                    .expect("reads");
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM morpholog.claims WHERE predicate_name = 'Blocked'",
                )
                .fetch_one(&mut *tx)
                .await
                .expect("reads")
            },
            move_predicate_holding(&pool, "Blocked", &Place::Apart, &policy, async || {
                begin.send(()).expect("listening");
                someone_waits(&pool).await;
            })
        );
        moved.expect("moves");
        bring_back(&pool).await;
        assert_eq!(seen, 1, "{isolation:?}");
    }
}

/// Verification that begins while a predicate is being split waits for it,
/// and holds the lists to the claims where both are now.
#[tokio::test]
async fn a_verification_that_begins_during_a_split_sees_its_lists() {
    let policy = LockPolicy::default();
    let (pool, _) = blocked().await;
    let split = Place::Split(crate::split::Split {
        by: 0,
        listed: [0].into(),
    });
    let (begin, begun) = tokio::sync::oneshot::channel();
    let (found, moved) = tokio::join!(
        async {
            begun.await.expect("the move got its lock");
            crate::verify_lists(&pool).await.expect("verifies")
        },
        move_predicate_holding(&pool, "Blocked", &split, &policy, async || {
            begin.send(()).expect("listening");
            someone_waits(&pool).await;
        })
    );
    moved.expect("moves");
    bring_back(&pool).await;
    assert_eq!(found, Some(crate::ListsVerification::Exact { rows: 1 }));
}

/// A move whose session is ended just before it commits has changed
/// nothing, and the next one goes through.
#[tokio::test]
async fn a_move_cut_off_changes_nothing() {
    let policy = LockPolicy::default();
    let (pool, program) = blocked().await;
    let cut = move_predicate_holding(
        &pool,
        "Blocked",
        &Place::Apart,
        &policy,
        async || {
            let ended: i64 = sqlx::query_scalar(
                "SELECT count(pg_terminate_backend(pid)) FROM pg_locks
                  WHERE relation = 'morpholog.claims'::regclass AND mode = 'AccessExclusiveLock'
                    AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            )
            .fetch_one(&pool)
            .await
            .expect("ends it");
            assert_eq!(ended, 1);
        },
    )
    .await;
    assert!(cut.is_err(), "{cut:?}");
    let stored = crate::stored_predicates(&pool).await.expect("asks");
    assert!(
        stored.iter().all(|s| !s.apart && s.claims == 1),
        "{stored:?}"
    );
    let outcome = propose_against_pg(&pool, &program, &act("place", &["o1", "acme"]))
        .await
        .expect("runs");
    assert!(matches!(outcome, PgProposalOutcome::Rejected { .. }));
    crate::move_predicate(&pool, "Blocked", true, &policy)
        .await
        .expect("moves");
    bring_back(&pool).await;
}

/// A move that is dropped halfway gives up its locks, and the next one need
/// not wait for it.
#[tokio::test]
async fn a_move_that_is_dropped_holds_nobody_up() {
    let policy = LockPolicy::default();
    let (pool, _) = blocked().await;
    let dropped = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        move_predicate_holding(
            &pool,
            "Blocked",
            &Place::Apart,
            &policy,
            std::future::pending::<()>,
        ),
    )
    .await;
    assert!(dropped.is_err());
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        crate::move_predicate(&pool, "Blocked", true, &policy)
            .await
            .expect("moves");
        bring_back(&pool).await;
    })
    .await
    .expect("nothing is held");
}
