//! What an act's rule check reads must not grow with the record it leaves
//! alone. The same act runs beside a small record and one ten times the
//! size, with the indexes and statistics a deployment has, and the rows
//! read from the claims table are counted. The numbers themselves are not
//! pinned: only a check that goes back to reading the whole record fails.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use common::{expect_committed, pg_program, reset_db, subj, test_pool, test_transition};
use morpholog_postgres::{
    InvariantPlan, PgPool, PgProgram, Proposal, propose_against_pg, provision_indexes,
};

const SMALL: i64 = 1_000;
const LARGE: i64 = 10_000;

/// Every rule here forbids one thing, a shipped order that is not paid for;
/// the last asks it of each invoice for the order.
const SPELLINGS: [&str; 5] = [
    "Shipped(o) implies Paid(o)",
    "gone_out(o) implies Paid(o)",
    "not (Shipped(o) and not Paid(o))",
    "not (exists o: gone_out(o) and not Paid(o))",
    "Shipped(o) implies (Invoice(o, i) implies Paid(i))",
];

fn programme(rule: &str) -> PgProgram {
    pg_program(
        morpholog_surface::parse_program(&format!(
            "program cost_growth

predicate Shipped(order: Subject)
predicate Paid(order: Subject)
predicate Invoice(order: Subject, invoice: Subject)

define gone_out(order):
    Shipped(order)

invariant shipped_orders_are_paid:
    {rule}

transformation pay(o):
    admit Paid(o)

transformation ship(o):
    admit Shipped(o)
"
        ))
        .unwrap(),
    )
}

/// `orders` orders paid for, invoiced and shipped, none of them the act's.
async fn seed(pool: &PgPool, pg: &PgProgram, orders: i64) {
    reset_db(pool).await;
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT p, args, '00000000-0000-0000-0000-000000000000'
           FROM generate_series(1, $1) i,
                jsonb_build_object('type', 'subject', 'value', 'old' || i) one,
                LATERAL (VALUES ('Shipped', jsonb_build_array(one)),
                                ('Paid', jsonb_build_array(one)),
                                ('Invoice', jsonb_build_array(one, one))) row(p, args)",
    )
    .bind(orders)
    .execute(pool)
    .await
    .unwrap();
    morpholog_postgres::testing::accept_seeded_claims(pool)
        .await
        .unwrap();
    provision_indexes(pool, &[pg], true).await.unwrap();
    sqlx::query("ANALYZE morpholog.claims")
        .execute(pool)
        .await
        .unwrap();
}

/// Rows read from the claims table so far, by every session that has
/// reported. This session reports when it next commits after the call.
async fn rows_read(pool: &PgPool) -> i64 {
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query_scalar(
        "SELECT sum(seq_tup_read + idx_tup_fetch)::bigint FROM pg_stat_user_tables
          WHERE relid IN (SELECT relid FROM pg_partition_tree('morpholog.claims'))",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Rows read by paying for a new order and shipping it.
async fn cost(pool: &PgPool, pg: &PgProgram, orders: i64) -> i64 {
    seed(pool, pg, orders).await;
    let before = rows_read(pool).await;
    for act in &pg.prepared().program().transformations {
        let act = Proposal::gateway(&test_transition(act, vec![subj("new")]));
        expect_committed(propose_against_pg(pool, pg, &act).await.unwrap());
    }
    rows_read(pool).await - before
}

#[tokio::test]
async fn a_case_bound_rule_reads_no_more_beside_a_larger_record() {
    // One connection, so every read counted has been reported.
    let pool = sqlx::pool::PoolOptions::new()
        .max_connections(1)
        .connect_with((*test_pool().await.connect_options()).clone())
        .await
        .unwrap();
    for rule in SPELLINGS {
        let pg = programme(rule);
        assert!(matches!(pg.plan(), InvariantPlan::Compiled), "{rule}");
        let small = cost(&pool, &pg, SMALL).await;
        let large = cost(&pool, &pg, LARGE).await;
        assert!(small > 0, "the reads were counted: {rule}");
        assert!(
            large - small < (LARGE - SMALL) / 10,
            "{rule}: {small} rows read beside {SMALL} orders, {large} beside {LARGE}"
        );
    }
}
