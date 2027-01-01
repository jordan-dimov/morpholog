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

use crate::txn::{TxIsolation, begin_isolated_tx};
use crate::{PgProgram, PgProposalOutcome, Proposal, propose_against_pg};

const ORDERS: &str = "program clients
predicate Blocked(client: Subject)
predicate Order(order: Subject, client: Subject)
transformation block(client):
    admit Blocked(client)
transformation place(order, client):
    require not_blocked: not Blocked(client)
    admit Order(order, client)
";

const MOVE: &str = "LOCK TABLE ONLY morpholog.claims IN ACCESS EXCLUSIVE MODE;
    CREATE TABLE morpholog.claims_apart (LIKE morpholog.claims INCLUDING ALL, PRIMARY KEY (predicate_name, arguments_hash));
    WITH gone AS (DELETE FROM morpholog.claims_shared WHERE predicate_name = 'Blocked' RETURNING *)
    INSERT INTO morpholog.claims_apart (predicate_name, arguments, asserted_in, asserted_at)
    SELECT predicate_name, arguments, asserted_in, asserted_at FROM gone;
    ALTER TABLE morpholog.claims ATTACH PARTITION morpholog.claims_apart FOR VALUES IN ('Blocked')";

const UNDO: &str = "DROP TABLE IF EXISTS morpholog.claims_apart";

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
    sqlx::raw_sql(UNDO).execute(&pool).await.expect("undo");
    crate::testing::reset_database(&pool).await.expect("reset");
    let program = morpholog_surface::parse_program(ORDERS).expect("parses");
    let program = PgProgram::new(PreparedProgram::new(program).expect("prepares"));
    let done = propose_against_pg(&pool, &program, &act("block", &["acme"]))
        .await
        .expect("runs");
    assert!(matches!(done, PgProposalOutcome::Committed { .. }));
    (pool, program)
}

/// Until another session waits for a lock that the move holds.
async fn someone_waits(pool: &PgPool) {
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

/// An act that begins during a move is refused by the claim that moved.
/// With an older snapshot it would not see the client blocked, and would
/// place the order.
#[tokio::test]
async fn an_act_that_begins_during_a_move_sees_what_moved() {
    let (pool, program) = blocked().await;
    let mut moving = pool.begin().await.expect("begins");
    sqlx::raw_sql(MOVE)
        .execute(&mut *moving)
        .await
        .expect("moves");
    let order = act("place", &["o1", "acme"]);
    let (outcome, ()) = tokio::join!(propose_against_pg(&pool, &program, &order), async {
        someone_waits(&pool).await;
        moving.commit().await.expect("commits");
    });
    let again = propose_against_pg(&pool, &program, &act("place", &["o2", "acme"])).await;
    sqlx::raw_sql(UNDO).execute(&pool).await.expect("undo");
    for outcome in [outcome.expect("runs"), again.expect("runs")] {
        assert!(
            matches!(&outcome, PgProposalOutcome::Rejected { rule: Some(rule), .. } if rule == "not_blocked"),
            "{outcome:?}"
        );
    }
}

/// The same for every longer read, whose first query is on another table.
#[tokio::test]
async fn a_read_that_begins_during_a_move_sees_what_moved() {
    for isolation in [
        TxIsolation::Serializable,
        TxIsolation::SerializableReadOnlyDeferrable,
        TxIsolation::RepeatableReadReadOnly,
    ] {
        let (pool, _) = blocked().await;
        let mut moving = pool.begin().await.expect("begins");
        sqlx::raw_sql(MOVE)
            .execute(&mut *moving)
            .await
            .expect("moves");
        let reading = tokio::spawn({
            let pool = pool.clone();
            async move {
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
            }
        });
        someone_waits(&pool).await;
        moving.commit().await.expect("commits");
        let seen = reading.await.expect("joins");
        sqlx::raw_sql(UNDO).execute(&pool).await.expect("undo");
        assert_eq!(seen, 1, "{isolation:?}");
    }
}
