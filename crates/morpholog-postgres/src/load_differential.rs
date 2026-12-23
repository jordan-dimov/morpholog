//! Holds the loader to the read plan, and the read plan's point to the
//! database. `DATABASE_URL`-gated.
//!
//! The first check: for every transformation of the corpus, the rows the
//! loader fetches for a transition are exactly the rows the plan's own
//! test admits, over seeded states that include values of another kind
//! than the position declares. The loader's equality is the key's, so a
//! row keyed by a value the kernel would match is fetched whatever kind
//! it is stored as.
//!
//! The second: two proposals keyed on different cases of one predicate
//! past the page threshold read, are held at a barrier, write, and both
//! commit; with whole reads one of them is refused by SERIALIZABLE. The
//! lock table is inspected while both are parked: a keyed read leaves no
//! relation-level SIRead lock on the claims table. The same pair is run
//! for a read keyed by a value a `bind` found, where the loader's key is
//! a subquery: the planner, not the SQL, decides what the read locks.

use std::sync::{Arc, Mutex};

use morpholog_core::{ClaimInstance, EvalValue, Transition};
use morpholog_test_support::differential::{sample_args, sample_state};
use morpholog_test_support::{claim_instance, dec, subj, test_actor};
use sqlx::PgPool;
use tokio::sync::Barrier;
use uuid::Uuid;

use crate::compiled_differential::test_pool;
use crate::error::PgError;
use crate::propose::{LoadScope, Reads, compute_load_scope, load_state, write_claim_delta};
use crate::scope_differential::{chain_state, corpus_with_hostiles, hostile_program};
use crate::txn::{TxIsolation, begin_isolated_tx};

async fn reset_db(pool: &PgPool) {
    crate::testing::reset_database(pool)
        .await
        .expect("failed to truncate test DB");
}

pub(crate) async fn seed(pool: &PgPool, claims: &[ClaimInstance]) {
    for claim in claims {
        sqlx::query(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in) VALUES ($1, $2, $3)
             ON CONFLICT (predicate_name, arguments_hash) DO NOTHING",
        )
        .bind(claim.predicate.as_str())
        .bind(serde_json::to_value(&claim.args).unwrap())
        .bind(Uuid::nil())
        .execute(pool)
        .await
        .expect("seed insert");
    }
    crate::testing::accept_seeded_claims(pool).await.unwrap();
}

/// As a multiset, so a row fetched twice is a disagreement.
fn sorted(claims: &[ClaimInstance]) -> Vec<String> {
    let mut rows: Vec<String> = claims.iter().map(|c| format!("{c:?}")).collect();
    rows.sort();
    rows
}

#[tokio::test]
async fn the_loader_fetches_exactly_the_rows_the_plan_admits() {
    let pool = test_pool().await;
    let mut cases = 0usize;
    for (name, program) in corpus_with_hostiles() {
        for t in &program.transformations {
            for salt in 0..2u64 {
                let Some(args) = sample_args(&program, t, salt) else {
                    continue;
                };
                let transition = Transition {
                    transformation_name: t.name.clone(),
                    args,
                    actor: test_actor(),
                    decided_at: None,
                };
                // A generated state can repeat a claim; the table holds one
                // row per claim, so the expectation must too.
                let mut full: Vec<ClaimInstance> =
                    sample_state(&program, 2, salt).claims().to_vec();
                full.sort_by_key(|c| format!("{c:?}"));
                full.dedup();
                reset_db(&pool).await;
                seed(&pool, &full).await;
                for reads in [Reads::BODY, Reads::BodyAndInvariants] {
                    let scope = compute_load_scope(
                        t,
                        Some(&transition),
                        &program.invariants,
                        &program.definitions,
                        reads,
                    );
                    let whole = morpholog_core::State::from_claims(full.clone());
                    let expected: Vec<ClaimInstance> = full
                        .iter()
                        .filter(|c| scope.admits(c, &whole))
                        .cloned()
                        .collect();
                    let mut tx = pool.begin().await.unwrap();
                    let loaded = load_state(&mut tx, &scope).await.unwrap();
                    tx.rollback().await.unwrap();
                    assert_eq!(
                        sorted(&loaded.claims().to_vec()),
                        sorted(&expected),
                        "{name}::{} salt {salt} {reads:?}: the loader and the plan disagree (scope {scope:?})",
                        t.name
                    );
                    cases += 1;
                }
            }
        }
    }
    assert!(cases >= 100, "generator collapse: {cases} cases");
}

/// A row of another kind at a keyed position, keyed by the value the
/// kernel would match: fetched, because the key is the kernel's equality;
/// a row of the same kind with another value: not.
#[tokio::test]
async fn the_loader_keys_by_kernel_equality_over_old_shape_rows() {
    let program = morpholog_surface::parse_program(
        "program old_shape_load
predicate Level(k: Subject, n: Decimal)
predicate Out(k: Subject)
transformation probe(k, n):
    require Level(k, n)
    admit Out(k)
",
    )
    .unwrap();
    let t = &program.transformations[0];
    let pool = test_pool().await;
    reset_db(&pool).await;
    // A subject where a decimal is declared, and two spellings of one
    // decimal.
    let rows = [
        claim_instance("Level", &[subj("a"), subj("legacy")]),
        claim_instance(
            "Level",
            &[subj("a"), morpholog_test_support::dec_str("1.0")],
        ),
        claim_instance(
            "Level",
            &[subj("b"), morpholog_test_support::dec_str("1.00")],
        ),
    ];
    seed(&pool, &rows).await;
    let load = |args: Vec<EvalValue>| {
        compute_load_scope(
            t,
            Some(&Transition {
                transformation_name: t.name.clone(),
                args,
                actor: test_actor(),
                decided_at: None,
            }),
            &program.invariants,
            &program.definitions,
            Reads::BODY,
        )
    };
    let mut tx = pool.begin().await.unwrap();
    let legacy = load_state(&mut tx, &load(vec![subj("a"), subj("legacy")]))
        .await
        .unwrap();
    assert_eq!(legacy.claims().to_vec(), vec![rows[0].clone()]);
    let scaled = load_state(&mut tx, &load(vec![subj("b"), dec(1)]))
        .await
        .unwrap();
    assert_eq!(
        scaled.claims().to_vec(),
        vec![rows[2].clone()],
        "1 keys 1.00"
    );
    let none = load_state(&mut tx, &load(vec![subj("a"), dec(2)]))
        .await
        .unwrap();
    assert!(none.claims().is_empty());
    tx.rollback().await.unwrap();
}

/// Over the chain fixture, where every link matches: the loader fetches
/// what the projection admits, and that is one stock row of three.
#[tokio::test]
async fn the_loader_follows_a_chain_of_binds_to_the_rows_the_links_name() {
    let program = hostile_program("bind_chain");
    let t = &program.transformations[0];
    let pool = test_pool().await;
    reset_db(&pool).await;
    let full = chain_state();
    seed(&pool, &full).await;
    let transition = Transition {
        transformation_name: t.name.clone(),
        args: vec![subj("a1")],
        actor: test_actor(),
        decided_at: None,
    };
    let scope = compute_load_scope(
        t,
        Some(&transition),
        &program.invariants,
        &program.definitions,
        Reads::BODY,
    );
    let whole = morpholog_core::State::from_claims(full.clone());
    let expected: Vec<ClaimInstance> = full
        .iter()
        .filter(|c| scope.admits(c, &whole))
        .cloned()
        .collect();
    let mut tx = pool.begin().await.unwrap();
    let loaded = load_state(&mut tx, &scope).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(sorted(&loaded.claims().to_vec()), sorted(&expected));
    assert_eq!(loaded.claims_for("Stock").count(), 1, "{loaded:?}");
    assert_eq!(loaded.claims_for("Good").count(), 1, "{loaded:?}");
}

/// Relation-level SIRead locks on the claims table held by the sessions
/// `pids`, seen from outside. Only theirs: a committed serializable
/// transaction keeps its SIRead locks while any transaction that overlapped
/// it runs, in any database on the cluster.
async fn relation_sireads(pool: &PgPool, pids: &[i32]) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks
          WHERE pid = ANY($1)
            AND mode = 'SIReadLock' AND locktype = 'relation'
            AND relation = 'morpholog.claims'::regclass",
    )
    .bind(pids)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The shape #396 describes: a gate that reads the predicate the body
/// then admits, keyed on the entry.
fn entries_program() -> morpholog_core::Program {
    morpholog_surface::parse_program(
        "program entries
predicate Entry(id: Subject, n: Decimal)
transformation post(id, n):
    require not Entry(id, _)
    admit Entry(id, n)
",
    )
    .unwrap()
}

fn posting_scope(id: &str, reads: Reads) -> LoadScope {
    let program = entries_program();
    let t = program.transformation("post").unwrap();
    let transition = Transition {
        transformation_name: t.name.clone(),
        args: vec![subj(id), dec(1)],
        actor: test_actor(),
        decided_at: None,
    };
    compute_load_scope(
        t,
        Some(&transition),
        &program.invariants,
        &program.definitions,
        reads,
    )
}

/// Five thousand entries: well past the page count at which PostgreSQL
/// holds a whole read as one lock on the relation.
async fn populate_entries(pool: &PgPool) {
    sqlx::raw_sql(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Entry', jsonb_build_array(jsonb_build_object('type','subject','value','e' || i), jsonb_build_object('type','decimal','value','1')), '00000000-0000-0000-0000-000000000000'
         FROM generate_series(1, 5000) AS i;
         ANALYZE morpholog.claims",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// One act in the race: what it loads, then what it writes.
struct Contender {
    scope: LoadScope,
    asserted: Vec<ClaimInstance>,
    retracted: Vec<ClaimInstance>,
}

fn posting(id: &str, reads: Reads) -> Contender {
    Contender {
        scope: posting_scope(id, reads),
        asserted: vec![claim_instance("Entry", &[subj(id), dec(1)])],
        retracted: vec![],
    }
}

/// One writer: a SERIALIZABLE transaction that records its session in
/// `pids`, loads its scope, waits at the barrier twice (after its read,
/// and after its write), writes its delta, and commits.
async fn writer(
    pool: PgPool,
    act: Contender,
    barrier: Arc<Barrier>,
    pids: Arc<Mutex<Vec<i32>>>,
) -> Result<(), PgError> {
    let mut tx = pool.begin().await.map_err(crate::error::classify)?;
    sqlx::raw_sql("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
        .execute(&mut *tx)
        .await
        .map_err(crate::error::classify)?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .map_err(crate::error::classify)?;
    pids.lock().unwrap().push(pid);
    let _ = load_state(&mut tx, &act.scope).await?;
    barrier.wait().await;
    write_claim_delta(&mut tx, Uuid::now_v7(), &act.asserted, &act.retracted).await?;
    barrier.wait().await;
    tx.commit().await.map_err(crate::error::classify)
}

/// Both writers' outcomes on a populated, provisioned database, with the
/// relation locks observed while both were parked after their reads.
async fn race(
    pool: &PgPool,
    a: Contender,
    b: Contender,
) -> (Result<(), PgError>, Result<(), PgError>, i64) {
    let barrier = Arc::new(Barrier::new(3));
    let pids = Arc::new(Mutex::new(Vec::new()));
    let a = tokio::spawn(writer(pool.clone(), a, barrier.clone(), pids.clone()));
    let b = tokio::spawn(writer(pool.clone(), b, barrier.clone(), pids.clone()));
    // Both have read; look before either writes.
    barrier.wait().await;
    let pids = pids.lock().unwrap().clone();
    let relation_locks = relation_sireads(pool, &pids).await;
    barrier.wait().await;
    (a.await.unwrap(), b.await.unwrap(), relation_locks)
}

async fn entries_pool() -> PgPool {
    let pool = test_pool().await;
    reset_db(&pool).await;
    populate_entries(&pool).await;
    let program = crate::program::PgProgram::new(
        morpholog_core::PreparedProgram::new(entries_program()).unwrap(),
    );
    crate::indexes::provision_indexes(&pool, &[&program], false)
        .await
        .unwrap();
    pool
}

#[tokio::test]
async fn two_postings_on_disjoint_entries_commit_together_under_keyed_reads() {
    let pool = entries_pool().await;
    let (a, b, relation_locks) = race(
        &pool,
        posting("e_new_a", Reads::BODY),
        posting("e_new_b", Reads::BODY),
    )
    .await;
    assert!(a.is_ok() && b.is_ok(), "keyed reads: {a:?} / {b:?}");
    assert_eq!(
        relation_locks, 0,
        "a keyed read must leave no relation-level SIRead lock"
    );
}

/// Every filter of the scope made whole: the control each pair runs.
fn whole(mut act: Contender) -> Contender {
    for filter in act.scope.filters.values_mut() {
        *filter = crate::propose::LoadFilter::Whole;
    }
    act
}

/// The control: the same two postings reading the predicate whole
/// conflict, and the lock table says why.
#[tokio::test]
async fn the_same_postings_conflict_under_whole_reads() {
    let pool = entries_pool().await;
    let (a, b, relation_locks) = race(
        &pool,
        whole(posting("e_new_a", Reads::BODY)),
        whole(posting("e_new_b", Reads::BODY)),
    )
    .await;
    assert!(
        matches!(a, Err(PgError::SerializationFailure))
            || matches!(b, Err(PgError::SerializationFailure)),
        "whole reads must conflict: {a:?} / {b:?}"
    );
    assert!(
        relation_locks > 0,
        "a whole read past the page threshold holds a relation-level SIRead lock"
    );
}

/// The shape #726 describes: a ship act whose stock read is keyed by
/// the item its allocation names, and which writes what it read.
pub(crate) fn shipments_program() -> morpholog_core::Program {
    morpholog_surface::parse_program(
        "program shipments
predicate Allocation(a: Subject, item: Subject)
predicate Stock(item: Subject, on_hand: Decimal)
transformation ship(a):
    bind Allocation(a, item)
    bind Stock(item, on_hand)
    require on_hand >= 1
    let left = on_hand - 1
    retract Stock(item, on_hand)
    admit Stock(item, left)
",
    )
    .unwrap()
}

/// `n` allocations, each of its own item, and each item's stock of 5:
/// past the page count at which a whole read is one relation lock.
pub(crate) async fn populate_shipments(pool: &PgPool, n: i64) {
    // Safe: the one interpolated value is this test's row count.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Allocation', jsonb_build_array(jsonb_build_object('type','subject','value','a' || i), jsonb_build_object('type','subject','value','i' || i)), '00000000-0000-0000-0000-000000000000'
         FROM generate_series(1, {n}) AS i;
         INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Stock', jsonb_build_array(jsonb_build_object('type','subject','value','i' || i), jsonb_build_object('type','decimal','value','5')), '00000000-0000-0000-0000-000000000000'
         FROM generate_series(1, {n}) AS i;
         ANALYZE morpholog.claims"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// `ship(a)` as a contender: its load, and the stock move it writes.
fn shipment(a: &str, item: &str) -> Contender {
    let program = shipments_program();
    let t = program.transformation("ship").unwrap();
    let transition = Transition {
        transformation_name: t.name.clone(),
        args: vec![subj(a)],
        actor: test_actor(),
        decided_at: None,
    };
    Contender {
        scope: compute_load_scope(
            t,
            Some(&transition),
            &program.invariants,
            &program.definitions,
            Reads::BODY,
        ),
        asserted: vec![claim_instance("Stock", &[subj(item), dec(4)])],
        retracted: vec![claim_instance("Stock", &[subj(item), dec(5)])],
    }
}

async fn shipments_pool() -> PgPool {
    let pool = test_pool().await;
    reset_db(&pool).await;
    populate_shipments(&pool, 5000).await;
    let program = crate::program::PgProgram::new(
        morpholog_core::PreparedProgram::new(shipments_program()).unwrap(),
    );
    crate::indexes::provision_indexes(&pool, &[&program], false)
        .await
        .unwrap();
    pool
}

/// Two shipments of different allocations, each moving its own item's
/// stock: both commit, and the stock read keyed through the allocation
/// leaves no relation-level lock.
#[tokio::test]
async fn two_shipments_of_different_items_commit_together_under_bind_keyed_reads() {
    let pool = shipments_pool().await;
    let (a, b, relation_locks) = race(&pool, shipment("a1", "i1"), shipment("a2", "i2")).await;
    assert!(a.is_ok() && b.is_ok(), "bind-keyed reads: {a:?} / {b:?}");
    assert_eq!(
        relation_locks, 0,
        "a read keyed through a bind must leave no relation-level SIRead lock"
    );
}

/// The control: the same two shipments reading stock whole conflict.
#[tokio::test]
async fn the_same_shipments_conflict_under_whole_reads() {
    let pool = shipments_pool().await;
    let (a, b, relation_locks) = race(
        &pool,
        whole(shipment("a1", "i1")),
        whole(shipment("a2", "i2")),
    )
    .await;
    assert!(
        matches!(a, Err(PgError::SerializationFailure))
            || matches!(b, Err(PgError::SerializationFailure)),
        "whole reads must conflict: {a:?} / {b:?}"
    );
    assert!(relation_locks > 0);
}

/// An order completes once its every shipment is sent: the shipments
/// are found inside the gate, and the sent claims keyed by them.
fn orders_program() -> morpholog_core::Program {
    morpholog_surface::parse_program(
        "program orders
predicate Ship(s: Subject, order: Subject)
predicate Sent(s: Subject)
predicate Done(order: Subject)
transformation complete(order):
    require not (exists s: Ship(s, order) and not Sent(s))
    admit Done(order)
",
    )
    .unwrap()
}

/// `n` orders, each with one sent shipment.
async fn populate_orders(pool: &PgPool, n: i64) {
    // Safe: the one interpolated value is this test's row count.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Ship', jsonb_build_array(jsonb_build_object('type','subject','value','s' || i), jsonb_build_object('type','subject','value','o' || i)), '00000000-0000-0000-0000-000000000000'
         FROM generate_series(1, {n}) AS i;
         INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Sent', jsonb_build_array(jsonb_build_object('type','subject','value','s' || i)), '00000000-0000-0000-0000-000000000000'
         FROM generate_series(1, {n}) AS i;
         ANALYZE morpholog.claims"
    )))
    .execute(pool)
    .await
    .unwrap();
}

fn completion(order: &str) -> Contender {
    let program = orders_program();
    let t = program.transformation("complete").unwrap();
    let transition = Transition {
        transformation_name: t.name.clone(),
        args: vec![subj(order)],
        actor: test_actor(),
        decided_at: None,
    };
    Contender {
        scope: compute_load_scope(
            t,
            Some(&transition),
            &program.invariants,
            &program.definitions,
            Reads::BODY,
        ),
        asserted: vec![claim_instance("Done", &[subj(order)])],
        retracted: vec![],
    }
}

async fn orders_pool() -> PgPool {
    let pool = test_pool().await;
    reset_db(&pool).await;
    populate_orders(&pool, 5000).await;
    let program = crate::program::PgProgram::new(
        morpholog_core::PreparedProgram::new(orders_program()).unwrap(),
    );
    crate::indexes::provision_indexes(&pool, &[&program], false)
        .await
        .unwrap();
    pool
}

/// Two orders complete together: the sent claims, keyed by the shipments
/// the gate finds, leave no relation-level lock.
#[tokio::test]
async fn two_orders_complete_together_under_keys_found_inside_the_gate() {
    let pool = orders_pool().await;
    let (a, b, relation_locks) = race(&pool, completion("o1"), completion("o2")).await;
    assert!(a.is_ok() && b.is_ok(), "keyed reads: {a:?} / {b:?}");
    assert_eq!(
        relation_locks, 0,
        "a read keyed inside a proposition must leave no relation-level SIRead lock"
    );
}

/// The completion's load seeks both predicates by their own indexes,
/// planned with its values and as a cached generic plan alike: no scan
/// of the table. The planner may seek the sent claims by a bitmap over
/// their index, as it may any key read through a parent.
#[tokio::test]
async fn a_completion_loads_through_its_indexes() {
    let pool = orders_pool().await;
    let scope = completion("o1").scope;
    for generic in [false, true] {
        let plan = load_plan(&pool, &scope, generic).await;
        assert!(
            !plan.iter().any(|node| node.starts_with("Seq Scan")),
            "generic={generic}: {plan:?}"
        );
        for index in ["morpholog_ci_ship_1_", "morpholog_ci_sent_0_"] {
            assert!(
                plan.iter()
                    .any(|node| node.contains(&format!("Scan using {index}"))),
                "generic={generic}: no seek on {index}: {plan:?}"
            );
        }
    }
}

/// The control: the same two completions reading the sent claims whole
/// conflict.
#[tokio::test]
async fn the_same_completions_conflict_under_whole_reads() {
    let pool = orders_pool().await;
    let (a, b, relation_locks) =
        race(&pool, whole(completion("o1")), whole(completion("o2"))).await;
    assert!(
        matches!(a, Err(PgError::SerializationFailure))
            || matches!(b, Err(PgError::SerializationFailure)),
        "whole reads must conflict: {a:?} / {b:?}"
    );
    assert!(relation_locks > 0);
}

/// The merge shape: a target's stock, the stock of the items a collection
/// names, summed and retracted, the target's row rewritten.
pub(crate) fn merges_program() -> morpholog_core::Program {
    morpholog_surface::parse_program(
        "program merges
predicate Stock(item: Subject, n: Decimal)
transformation merge(t, others):
    bind Stock(t, before)
    let added = sum(q | Stock(o, q) and o in others)
    for o in others:
        retract Stock(o, _)
    let merged = before + added
    retract Stock(t, before)
    admit Stock(t, merged)
",
    )
    .unwrap()
}

/// `n` items, each with stock 5.
pub(crate) async fn populate_merges(pool: &PgPool, n: i64) {
    // Safe: the one interpolated value is this test's row count.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Stock', jsonb_build_array(jsonb_build_object('type','subject','value','i' || i), jsonb_build_object('type','decimal','value','5')), '00000000-0000-0000-0000-000000000000'
         FROM generate_series(1, {n}) AS i;
         ANALYZE morpholog.claims"
    )))
    .execute(pool)
    .await
    .unwrap();
}

pub(crate) fn merge_transition(t: &str, others: &[&str]) -> Transition {
    Transition {
        transformation_name: "merge".into(),
        args: vec![
            subj(t),
            morpholog_test_support::coll(others.iter().map(|o| subj(o)).collect()),
        ],
        actor: test_actor(),
        decided_at: None,
    }
}

fn merge_scope(t: &str, others: &[&str]) -> LoadScope {
    let program = merges_program();
    compute_load_scope(
        program.transformation("merge").unwrap(),
        Some(&merge_transition(t, others)),
        &program.invariants,
        &program.definitions,
        Reads::BODY,
    )
}

/// Over a populated table the loader fetches the target's row and the
/// collection's rows, however many elements and whatever kind they are
/// stored as; a subject stored where a decimal is declared, or an element
/// of another kind than the position, keys by the kernel's equality.
#[tokio::test]
async fn the_loader_fetches_a_collection_parameter_s_rows_at_every_size() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    populate_merges(&pool, 1200).await;
    seed(&pool, &[claim_instance("Stock", &[dec(7), dec(5)])]).await;
    let big: Vec<String> = (1..=1000).map(|i| format!("i{i}")).collect();
    let big: Vec<&str> = big.iter().map(String::as_str).collect();
    for others in [vec![], vec!["i2", "i3"], vec!["i2", "i2", "i1"], big] {
        let scope = merge_scope("i1", &others);
        let mut tx = pool.begin().await.unwrap();
        let loaded = load_state(&mut tx, &scope).await.unwrap();
        tx.rollback().await.unwrap();
        let mut distinct: Vec<&str> = others.clone();
        distinct.sort_unstable();
        distinct.dedup();
        let expected = 1 + distinct.iter().filter(|o| **o != "i1").count();
        assert_eq!(
            loaded.claims().len(),
            expected,
            "{} elements: a row two patterns match is loaded once",
            others.len()
        );
    }
    // Past the cap the read is whole: every stock row.
    let beyond: Vec<String> = (2..=1002).map(|i| format!("i{i}")).collect();
    let beyond: Vec<&str> = beyond.iter().map(String::as_str).collect();
    let scope = merge_scope("i1", &beyond);
    assert_eq!(
        scope.filters[&"Stock".into()],
        crate::propose::LoadFilter::Whole,
        "{} elements read whole",
        beyond.len()
    );
    // An element of another kind than the position: the row stored with
    // that value is fetched, by the kernel's equality.
    let program = merges_program();
    let transition = Transition {
        args: vec![subj("i1"), morpholog_test_support::coll(vec![dec(7)])],
        ..merge_transition("i1", &[])
    };
    let scope = compute_load_scope(
        program.transformation("merge").unwrap(),
        Some(&transition),
        &program.invariants,
        &program.definitions,
        Reads::BODY,
    );
    let mut tx = pool.begin().await.unwrap();
    let loaded = load_state(&mut tx, &scope).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(loaded.claims().len(), 2, "{loaded:?}");
}

/// `merge(t, others)` as a contender: its load, and the stock move it writes.
fn merge(t: &str, other: &str) -> Contender {
    Contender {
        scope: merge_scope(t, &[other]),
        asserted: vec![claim_instance("Stock", &[subj(t), dec(10)])],
        retracted: vec![
            claim_instance("Stock", &[subj(other), dec(5)]),
            claim_instance("Stock", &[subj(t), dec(5)]),
        ],
    }
}

async fn merges_pool() -> PgPool {
    let pool = test_pool().await;
    reset_db(&pool).await;
    populate_merges(&pool, 5000).await;
    let program = crate::program::PgProgram::new(
        morpholog_core::PreparedProgram::new(merges_program()).unwrap(),
    );
    crate::indexes::provision_indexes(&pool, &[&program], false)
        .await
        .unwrap();
    pool
}

/// Two merges over disjoint item pairs: both commit, and the reads keyed
/// by the collection's elements leave no relation-level lock. The pairs
/// are chosen so their keys sit on different leaf pages of the stock
/// index: an index seek locks the leaf page it read, and a merge writes
/// its target's key back to that page, so two merges whose keys share a
/// leaf page conflict there whatever the loader does. The first fixture,
/// items 1 to 4, shared one and conflicted every time.
#[tokio::test]
async fn two_merges_of_disjoint_items_commit_together_under_element_keyed_reads() {
    let pool = merges_pool().await;
    let (a, b, relation_locks) = race(&pool, merge("i1", "i2"), merge("i100", "i101")).await;
    assert!(a.is_ok() && b.is_ok(), "element-keyed reads: {a:?} / {b:?}");
    assert_eq!(
        relation_locks, 0,
        "a read keyed by a collection's elements must leave no relation-level SIRead lock"
    );
}

/// The control: the same two merges reading stock whole conflict.
#[tokio::test]
async fn the_same_merges_conflict_under_whole_reads() {
    let pool = merges_pool().await;
    let (a, b, relation_locks) = race(
        &pool,
        whole(merge("i1", "i2")),
        whole(merge("i100", "i101")),
    )
    .await;
    assert!(
        matches!(a, Err(PgError::SerializationFailure))
            || matches!(b, Err(PgError::SerializationFailure)),
        "whole reads must conflict: {a:?} / {b:?}"
    );
    assert!(relation_locks > 0);
}

/// A scope the budget cannot widen, value keys alone past the limit,
/// is refused before any statement is sent.
#[tokio::test]
async fn a_load_the_budget_cannot_fit_is_refused_explicitly() {
    use crate::propose::{LoadFilter, PG_BIND_LIMIT};
    use morpholog_core::Key;
    let pool = test_pool().await;
    let mut scope = LoadScope::default();
    scope.filters.insert(
        "V".into(),
        LoadFilter::Keyed(
            (0..=PG_BIND_LIMIT)
                .map(|i| vec![(0, Key::Value(subj(&format!("v{i}"))))])
                .collect(),
        ),
    );
    scope.within_parameter_budget();
    assert!(scope.parameters() > PG_BIND_LIMIT, "nothing to widen");
    let mut tx = pool.begin().await.unwrap();
    let refused = load_state(&mut tx, &scope).await;
    tx.rollback().await.unwrap();
    assert!(
        matches!(&refused, Err(PgError::InvalidState(m)) if m.contains("more than PostgreSQL accepts")),
        "{refused:?}"
    );
}

/// A scope of more patterns than one statement takes loads what the plan's
/// own test admits: each claim once, though two statements find it, and
/// each predicate's claims in the order one statement gives. The two names
/// sort one way by bytes and the other by a language's collation, so only
/// the order within each is promised.
#[tokio::test]
async fn a_load_of_many_statements_is_the_load_of_one() {
    use crate::propose::LoadFilter;
    use morpholog_core::Key;
    let pool = test_pool().await;
    reset_db(&pool).await;
    let predicates = ["SeatRow", "Seat_row"];
    let full: Vec<ClaimInstance> = predicates
        .iter()
        .flat_map(|predicate| {
            (0..900).map(move |i| {
                let (hall, place) = (format!("h{}", i % 300), format!("p{i}"));
                claim_instance(predicate, &[subj(&hall), subj(&place)])
            })
        })
        .collect();
    seed(&pool, &full).await;
    let by = |position: usize, name: String| vec![(position, Key::Value(subj(&name)))];
    // Halls first, then one place in each: a later statement finds rows
    // an earlier one has found.
    let halls = || (0..300).filter(|i| *i != 7);
    let patterns: Vec<_> = halls()
        .map(|i| by(0, format!("h{i}")))
        .chain(halls().map(|i| by(1, format!("p{i}"))))
        .collect();
    let (mut scope, mut everything) = (LoadScope::default(), LoadScope::default());
    for predicate in predicates {
        let keyed = LoadFilter::Keyed(patterns.clone());
        scope.filters.insert(predicate.into(), keyed);
        everything
            .filters
            .insert(predicate.into(), LoadFilter::Whole);
    }
    let whole = morpholog_core::State::from_claims(full.clone());
    let mut tx = begin_isolated_tx(&pool, TxIsolation::RepeatableReadReadOnly)
        .await
        .unwrap();
    let split = load_state(&mut tx, &scope).await.unwrap();
    let one = load_state(&mut tx, &everything).await.unwrap();
    tx.rollback().await.unwrap();
    for predicate in predicates {
        let loaded: Vec<&ClaimInstance> = split.claims_for(predicate).collect();
        let expected: Vec<&ClaimInstance> = one
            .claims_for(predicate)
            .filter(|c| scope.admits(c, &whole))
            .collect();
        assert_eq!(expected.len(), 897);
        assert_eq!(loaded, expected, "{predicate}");
    }
}

/// Over a small forest with a loop in it: the loader follows the walk up
/// from each part to exactly the rows the plan's own test admits, round
/// the loop too.
#[tokio::test]
async fn the_loader_follows_a_walk_up_the_tree_to_the_chain() {
    let program = hostile_program("recursive_condition");
    let t = &program.transformations[0];
    let pool = test_pool().await;
    reset_db(&pool).await;
    let full = crate::scope_differential::a_forest();
    seed(&pool, &full).await;
    let whole = morpholog_core::State::from_claims(full.clone());
    for (part, chain) in [("e", 4), ("s", 3), ("x", 2), ("a", 0)] {
        let transition = Transition {
            transformation_name: t.name.clone(),
            args: vec![subj(part), subj("a")],
            actor: test_actor(),
            decided_at: None,
        };
        let scope = compute_load_scope(
            t,
            Some(&transition),
            &program.invariants,
            &program.definitions,
            Reads::BODY,
        );
        let expected: Vec<ClaimInstance> = full
            .iter()
            .filter(|c| scope.admits(c, &whole))
            .cloned()
            .collect();
        let mut tx = pool.begin().await.unwrap();
        let loaded = load_state(&mut tx, &scope).await.unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(
            sorted(&loaded.claims().to_vec()),
            sorted(&expected),
            "{part}"
        );
        assert_eq!(loaded.claims_for("Parent").count(), chain, "{part}");
    }
}

/// A gate that walks a variant tree up from an item's part, and writes
/// one claim of its own.
fn variants_program() -> morpholog_core::Program {
    morpholog_surface::parse_program(
        "program variants
predicate Parent(part: Subject, parent: Subject)
predicate Item(item: Subject, part: Subject)
predicate Filled(item: Subject, line_part: Subject)
define descends_from(part, ancestor):
    Parent(part, ancestor) or (Parent(part, between) and descends_from(between, ancestor))
transformation fill(item, line_part):
    bind Item(item, part)
    require descends_from(part, line_part)
    admit Filled(item, line_part)
",
    )
    .unwrap()
}

/// Ten roots, each with ten children, each with ten, each with ten, and
/// one item on every leaf: past the page count at which a whole read of
/// the tree is one lock on the relation.
async fn variants_pool() -> PgPool {
    let pool = test_pool().await;
    reset_db(&pool).await;
    sqlx::raw_sql(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Parent', jsonb_build_array(jsonb_build_object('type','subject','value',child), jsonb_build_object('type','subject','value',parent)), '00000000-0000-0000-0000-000000000000'
         FROM (
             SELECT 'p' || r || '.' || a AS child, 'p' || r AS parent FROM generate_series(0, 9) r, generate_series(0, 9) a
             UNION ALL
             SELECT 'p' || r || '.' || a || '.' || b, 'p' || r || '.' || a FROM generate_series(0, 9) r, generate_series(0, 9) a, generate_series(0, 9) b
             UNION ALL
             SELECT 'p' || r || '.' || a || '.' || b || '.' || c, 'p' || r || '.' || a || '.' || b FROM generate_series(0, 9) r, generate_series(0, 9) a, generate_series(0, 9) b, generate_series(0, 9) c
         ) AS tree;
         INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Item', jsonb_build_array(jsonb_build_object('type','subject','value','i' || r || '.' || a || '.' || b || '.' || c), jsonb_build_object('type','subject','value','p' || r || '.' || a || '.' || b || '.' || c)), '00000000-0000-0000-0000-000000000000'
         FROM generate_series(0, 9) r, generate_series(0, 9) a, generate_series(0, 9) b, generate_series(0, 9) c;
         ANALYZE morpholog.claims",
    )
    .execute(&pool)
    .await
    .unwrap();
    let program = crate::program::PgProgram::new(
        morpholog_core::PreparedProgram::new(variants_program()).unwrap(),
    );
    crate::indexes::provision_indexes(&pool, &[&program], false)
        .await
        .unwrap();
    pool
}

/// `fill(item, line_part)` as a contender: its load, and the claim it
/// writes.
fn filling(item: &str, line_part: &str) -> Contender {
    let program = variants_program();
    let t = program.transformation("fill").unwrap();
    let transition = Transition {
        transformation_name: t.name.clone(),
        args: vec![subj(item), subj(line_part)],
        actor: test_actor(),
        decided_at: None,
    };
    Contender {
        scope: compute_load_scope(
            t,
            Some(&transition),
            &program.invariants,
            &program.definitions,
            Reads::BODY,
        ),
        asserted: vec![claim_instance("Filled", &[subj(item), subj(line_part)])],
        retracted: vec![],
    }
}

/// The plan the loader's own statement gets for a scope: every node
/// type, with the index each scan uses. Unforced, or `generic`: the
/// statement prepared and planned as PostgreSQL may plan it once cached,
/// without its values.
async fn load_plan(pool: &PgPool, scope: &LoadScope, generic: bool) -> Vec<String> {
    let (sql, binds) = crate::propose::load_sql(scope).unwrap();
    let mut tx = pool.begin().await.unwrap();
    let plan: serde_json::Value = if generic {
        // Safe: the loader's own statement; the values are this test's.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "SET LOCAL plan_cache_mode = force_generic_plan; PREPARE walk AS {sql}"
        )))
        .execute(&mut *tx)
        .await
        .unwrap();
        let args: Vec<String> = binds
            .iter()
            .map(|v| format!("'{}'::jsonb", v.to_string().replace('\'', "''")))
            .collect();
        let plan = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) EXECUTE walk({})",
            args.join(", ")
        )))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::raw_sql("DEALLOCATE walk")
            .execute(&mut *tx)
            .await
            .unwrap();
        plan
    } else {
        // Safe: the loader's own statement, every value a bound parameter.
        let mut query = sqlx::query_scalar::<_, serde_json::Value>(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {sql}"
        )));
        for value in binds {
            query = query.bind(value);
        }
        query.fetch_one(&mut *tx).await.unwrap()
    };
    tx.rollback().await.unwrap();
    fn walk(node: &serde_json::Value, out: &mut Vec<String>) {
        if let Some(kind) = node.get("Node Type").and_then(|t| t.as_str()) {
            let index = node.get("Index Name").and_then(|i| i.as_str());
            out.push(match index {
                Some(index) => format!("{kind} using {index}"),
                None => kind.to_string(),
            });
        }
        for child in node
            .get("Plans")
            .and_then(|p| p.as_array())
            .into_iter()
            .flatten()
        {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    walk(&plan[0]["Plan"], &mut out);
    out
}

/// Both plans, unforced and generic, are index seeks alone: one on
/// `index` per step of the walk and one for the rows it reached, and no
/// scan of the table.
async fn assert_seeks_only(pool: &PgPool, scope: &LoadScope, index: &str) {
    for generic in [false, true] {
        let plan = load_plan(pool, scope, generic).await;
        assert!(
            !plan
                .iter()
                .any(|node| node.starts_with("Seq Scan") || node.starts_with("Bitmap")),
            "generic={generic}: {plan:?}"
        );
        assert_eq!(
            plan.iter()
                .filter(|node| node.starts_with(&format!("Index Scan using {index}")))
                .count(),
            2,
            "generic={generic}: one seek per step, one for the rows reached: {plan:?}"
        );
    }
}

/// Two fills in different branches of an eleven-thousand-row tree, each
/// walking three steps up from its item's part: both commit, and the
/// walk leaves no relation-level lock. The loader's statement is index
/// seeks alone, as the hand-written walk was: the item, each step up,
/// and the rows the walk reached.
#[tokio::test]
async fn two_walks_up_different_branches_commit_together() {
    let pool = variants_pool().await;
    assert_seeks_only(
        &pool,
        &filling("i1.2.3.4", "p1").scope,
        "morpholog_ci_parent_0",
    )
    .await;
    let (a, b, relation_locks) = race(
        &pool,
        filling("i1.2.3.4", "p1"),
        filling("i7.6.5.4", "p7.6"),
    )
    .await;
    assert!(a.is_ok() && b.is_ok(), "keyed walks: {a:?} / {b:?}");
    assert_eq!(
        relation_locks, 0,
        "a walk up the tree must leave no relation-level SIRead lock"
    );
}

/// The control: the same fills reading the tree whole conflict, and the
/// lock table says why.
#[tokio::test]
async fn the_same_walks_conflict_when_the_tree_is_read_whole() {
    let pool = variants_pool().await;
    let (a, b, relation_locks) = race(
        &pool,
        whole(filling("i1.2.3.4", "p1")),
        whole(filling("i7.6.5.4", "p7.6")),
    )
    .await;
    assert!(
        matches!(a, Err(PgError::SerializationFailure))
            || matches!(b, Err(PgError::SerializationFailure)),
        "whole reads must conflict: {a:?} / {b:?}"
    );
    assert!(relation_locks > 0);
}

/// A condition written to walk down from a known ancestor follows the
/// link from its second coordinate. The index it seeks is the one
/// `provision indexes` makes for that coordinate, and the plan is index
/// seeks alone, as the walk up is.
#[tokio::test]
async fn a_walk_down_seeks_its_own_provisioned_index() {
    let pool = variants_pool().await;
    let program = morpholog_surface::parse_program(
        "program variants_below
predicate Parent(part: Subject, parent: Subject)
predicate Filled(part: Subject, ancestor: Subject)
define above(ancestor, part):
    Parent(part, ancestor) or (Parent(between, ancestor) and above(between, part))
transformation fill(ancestor, part):
    require above(ancestor, part)
    admit Filled(part, ancestor)
",
    )
    .unwrap();
    let pg = crate::program::PgProgram::new(
        morpholog_core::PreparedProgram::new(program.clone()).unwrap(),
    );
    crate::indexes::provision_indexes(&pool, &[&pg], false)
        .await
        .unwrap();
    let t = program.transformation("fill").unwrap();
    let transition = Transition {
        transformation_name: t.name.clone(),
        args: vec![subj("p3.4"), subj("p3.4.5.6")],
        actor: test_actor(),
        decided_at: None,
    };
    let scope = compute_load_scope(
        t,
        Some(&transition),
        &program.invariants,
        &program.definitions,
        Reads::BODY,
    );
    assert_seeks_only(&pool, &scope, "morpholog_ci_parent_1").await;
    let mut tx = pool.begin().await.unwrap();
    let loaded = load_state(&mut tx, &scope).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(
        loaded.claims_for("Parent").count(),
        110,
        "the ten children of p3.4 and their hundred"
    );
}
