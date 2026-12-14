//! The generated SQL views against real PostgreSQL. The renderer's unit
//! tests check the SQL text; these check what it does:
//!   - the views are non-updatable (INSERT/UPDATE/DELETE through them
//!     fail and never reach `morpholog.claims`);
//!   - the script applies atomically (a mid-script failure rolls the
//!     whole thing back);
//!   - append-only model evolution stays a compatible CREATE OR REPLACE,
//!     while rename/retype is correctly rejected;
//!   - the catalogue round-trips the model hash;
//!   - kind metadata survives as COMMENT ON COLUMN;
//!   - `Any` reads back the whole tagged object;
//!   - the temporal precision boundary holds (typed columns are
//!     microsecond; `_morpholog_arguments` keeps the exact source).

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;
use common::test_pool;

use jiff::{SignedDuration, Timestamp};
use morpholog_core::{EvalValue, Program, Unit};
use morpholog_postgres::{PgPool, refresh_derived, render_views};
use morpholog_surface::parse_program;
use rust_decimal::Decimal;

const SENTINEL_HASH: &str =
    "sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// Like `common::reset_db_and_read_cache`, but also drops the generated
/// `morpholog_views` and the `analytics` schema a test renames into.
async fn reset(pool: &PgPool) {
    morpholog_postgres::testing::reset_database(pool)
        .await
        .expect("reset");
    sqlx::raw_sql(
        "TRUNCATE morpholog_read.derived_claims, morpholog_read.derived_active, \
                  morpholog_read.derived_refreshes CASCADE; \
         DROP SCHEMA IF EXISTS morpholog_views CASCADE; \
         DROP SCHEMA IF EXISTS analytics CASCADE;",
    )
    .execute(pool)
    .await
    .expect("reset");
}

/// A programme exercising the kinds whose database behaviour matters:
/// Subject, unit-tagged Quantity, Duration, Timestamp, and Any.
fn fixture_program() -> Program {
    let p = parse_program(
        "program voyages\n\
         predicate Fixture(voyage: Subject, daily: Decimal[USD], allowed: Duration, \
         opened: Timestamp, note: Any)\n\
         transformation open(voyage, daily, allowed, opened, note):\n    \
             admit Fixture(voyage, daily, allowed, opened, note)\n",
    )
    .expect("voyages parses");
    p.validate().expect("voyages validates");
    p
}

async fn seed_fixture(
    pool: &PgPool,
    p: &Program,
    voyage: &str,
    allowed: SignedDuration,
    opened: &str,
    note: EvalValue,
) {
    let open = p.transformation("open").unwrap();
    let args = vec![
        EvalValue::Subject(voyage.into()),
        EvalValue::Quantity {
            amount: Decimal::from(25_000),
            unit: Unit::from("USD"),
        },
        EvalValue::Duration(allowed),
        EvalValue::Timestamp(opened.parse::<Timestamp>().expect("timestamp parses")),
        note,
    ];
    let outcome =
        common::propose_pg_with_test_actor(pool, &common::pg_program(p.clone()), open, args)
            .await
            .expect("seed proposes");
    assert!(
        matches!(
            outcome,
            morpholog_postgres::PgProposalOutcome::Committed { .. }
        ),
        "seed must commit, got {outcome:?}"
    );
}

fn render(p: &Program, schema: &str) -> String {
    render_views(
        &p.validated().unwrap(),
        schema,
        SENTINEL_HASH,
        morpholog_postgres::DerivedSource::Cache,
        &Default::default(),
        false,
    )
    .expect("renders")
    .sql
}

async fn claim_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM morpholog.claims")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn views_are_not_updatable() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = fixture_program();
    seed_fixture(
        &pool,
        &p,
        "v1",
        SignedDuration::from_hours(6),
        "2026-01-01T00:00:00Z",
        EvalValue::Decimal(Decimal::from(42)),
    )
    .await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");

    let before = claim_count(&pool).await;
    for write in [
        "INSERT INTO morpholog_views.fixture (voyage) VALUES ('hack')",
        "UPDATE morpholog_views.fixture SET voyage = 'hack'",
        "DELETE FROM morpholog_views.fixture",
    ] {
        let result = sqlx::query(write).execute(&pool).await;
        assert!(
            result.is_err(),
            "writing through the view must fail: {write}"
        );
    }
    assert_eq!(
        claim_count(&pool).await,
        before,
        "no write reached morpholog.claims"
    );
}

#[tokio::test]
async fn the_script_applies_atomically() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = fixture_program();
    // A plain table in the view's place makes CREATE OR REPLACE VIEW fail
    // ("not a view"). The catalogue must then not be created either.
    sqlx::raw_sql("CREATE SCHEMA morpholog_views; CREATE TABLE morpholog_views.fixture (x int);")
        .execute(&pool)
        .await
        .expect("pre-create collides");

    let result = sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await;
    assert!(result.is_err(), "the colliding name must abort the script");

    // The catalogue, rendered after the views, must not exist: the whole
    // script rolled back.
    let catalog_exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_views \
         WHERE schemaname = 'morpholog_views' AND viewname = '_morpholog_catalog')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!catalog_exists, "atomic rollback left no catalogue behind");
}

#[tokio::test]
async fn appending_a_field_is_a_compatible_replace() {
    let pool = test_pool().await;
    reset(&pool).await;
    let v1 = parse_program(
        "program eden\n\
         predicate Rec(id: Subject, amount: Decimal)\n\
         transformation t(id, amount):\n    admit Rec(id, amount)\n",
    )
    .unwrap();
    v1.validate().unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&v1, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("v1 applies");

    // A new trailing field lands at the end of the view, which CREATE OR
    // REPLACE allows.
    let v2 = parse_program(
        "program eden\n\
         predicate Rec(id: Subject, amount: Decimal, memo: Subject)\n\
         transformation t(id, amount, memo):\n    admit Rec(id, amount, memo)\n",
    )
    .unwrap();
    v2.validate().unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&v2, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("appending a field stays a compatible replace");

    let has_memo = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
         WHERE table_schema='morpholog_views' AND table_name='rec' AND column_name='memo')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(has_memo, "the appended field is now a column");
}

#[tokio::test]
async fn renaming_a_field_is_rejected_atomically() {
    let pool = test_pool().await;
    reset(&pool).await;
    let v1 = parse_program(
        "program eden\n\
         predicate Rec(id: Subject, amount: Decimal)\n\
         transformation t(id, amount):\n    admit Rec(id, amount)\n",
    )
    .unwrap();
    v1.validate().unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&v1, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("v1 applies");

    // Renaming a field renames a view column, which CREATE OR REPLACE
    // forbids; this needs a manual migration.
    let renamed = parse_program(
        "program eden\n\
         predicate Rec(id: Subject, total: Decimal)\n\
         transformation t(id, total):\n    admit Rec(id, total)\n",
    )
    .unwrap();
    renamed.validate().unwrap();
    let result = sqlx::raw_sql(sqlx::AssertSqlSafe(render(&renamed, "morpholog_views")))
        .execute(&pool)
        .await;
    assert!(result.is_err(), "renaming a column must be rejected");
}

#[tokio::test]
async fn catalog_round_trips_the_model_hash() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = fixture_program();
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");

    let hash = sqlx::query_scalar::<_, String>(
        "SELECT model_hash FROM morpholog_views._morpholog_catalog LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(hash, SENTINEL_HASH);
}

#[tokio::test]
async fn quantity_unit_survives_as_a_column_comment() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = fixture_program();
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");

    let comment = sqlx::query_scalar::<_, String>(
        "SELECT pgd.description \
         FROM pg_description pgd \
         JOIN pg_class c ON c.oid = pgd.objoid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = pgd.objsubid \
         WHERE n.nspname='morpholog_views' AND c.relname='fixture' AND a.attname='daily'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(comment.contains("amount in USD"), "got: {comment}");
}

#[tokio::test]
async fn any_column_reads_back_the_whole_tagged_object() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = fixture_program();
    seed_fixture(
        &pool,
        &p,
        "v1",
        SignedDuration::from_hours(6),
        "2026-01-01T00:00:00Z",
        EvalValue::Decimal(Decimal::from(42)),
    )
    .await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");

    let note =
        sqlx::query_scalar::<_, serde_json::Value>("SELECT note FROM morpholog_views.fixture")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        note["type"], "decimal",
        "Any keeps the discriminant: {note}"
    );
    assert_eq!(note["value"], "42");
}

#[tokio::test]
async fn duration_casts_including_negative_spans() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = fixture_program();
    seed_fixture(
        &pool,
        &p,
        "neg",
        SignedDuration::from_hours(-6),
        "2026-01-01T00:00:00Z",
        EvalValue::Decimal(Decimal::from(1)),
    )
    .await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");

    let is_negative = sqlx::query_scalar::<_, bool>(
        "SELECT allowed < interval '0' FROM morpholog_views.fixture WHERE voyage='neg'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        is_negative,
        "a negative Duration casts to a negative interval"
    );
}

#[tokio::test]
async fn temporal_precision_boundary_holds() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = fixture_program();
    // Two instants one nanosecond apart: below timestamptz's microsecond
    // resolution, so the typed column collapses them, but the raw
    // _morpholog_arguments preserves the distinction.
    for opened in [
        "2026-01-01T00:00:00.000000001Z",
        "2026-01-01T00:00:00.000000002Z",
    ] {
        seed_fixture(
            &pool,
            &p,
            "v1",
            SignedDuration::from_hours(6),
            opened,
            EvalValue::Subject(format!("note-{opened}").as_str().into()),
        )
        .await;
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");

    let distinct_typed =
        sqlx::query_scalar::<_, i64>("SELECT count(DISTINCT opened) FROM morpholog_views.fixture")
            .fetch_one(&pool)
            .await
            .unwrap();
    let distinct_raw = sqlx::query_scalar::<_, i64>(
        "SELECT count(DISTINCT _morpholog_arguments) FROM morpholog_views.fixture",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(distinct_typed, 1, "microsecond column collapses the pair");
    assert_eq!(distinct_raw, 2, "the exact source preserves both");
}

// ---- derived views over the morpholog_read cache ----
//
// A derived view reads the kernel-computed cache, not `morpholog.claims`,
// and only the active generation for its own model hash. A read fails
// until `refresh derived` has run for the same programme: "not computed"
// is never shown as "there are none" (#1012).

const DERIVED_FIXTURE: &str = "program dv\n\
    predicate Entry(account: Subject, amount: Decimal)\n\
    predicate AccountTotal(account: Subject, total: Decimal)\n\
    transformation post(account, amount):\n    admit Entry(account, amount)\n\
    derived AccountTotal(account):\n    over Entry(account, _)\n    \
        value total = sum(a | Entry(account, a))\n";

fn derived_fixture() -> Program {
    let p = parse_program(DERIVED_FIXTURE).expect("dv parses");
    p.validate().expect("dv validates");
    p
}

async fn seed_entry(pool: &PgPool, p: &Program, account: &str, amount: i64) {
    let post = p.transformation("post").unwrap();
    let args = vec![
        EvalValue::Subject(account.into()),
        EvalValue::Decimal(Decimal::from(amount)),
    ];
    let outcome =
        common::propose_pg_with_test_actor(pool, &common::pg_program(p.clone()), post, args)
            .await
            .expect("post proposes");
    assert!(
        matches!(
            outcome,
            morpholog_postgres::PgProposalOutcome::Committed { .. }
        ),
        "post commits: {outcome:?}"
    );
}

async fn account_total(pool: &PgPool, account: &str) -> Option<Decimal> {
    sqlx::query_scalar::<_, Decimal>(
        "SELECT total FROM morpholog_views.account_total WHERE account = $1",
    )
    .bind(account)
    .fetch_optional(pool)
    .await
    .expect("query account_total view")
}

#[tokio::test]
async fn derived_view_returns_kernel_rows_after_refresh() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = derived_fixture();
    seed_entry(&pool, &p, "a1", 10).await;
    seed_entry(&pool, &p, "a1", 5).await;
    refresh_derived(&pool, &p.validated().unwrap(), SENTINEL_HASH)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");
    assert_eq!(account_total(&pool, "a1").await, Some(Decimal::from(15)));
}

/// Every way of reading the view that could answer "none" fails instead,
/// and names the claim and the command: the whole view, a count, a filter
/// on a key, one on a refresh column, `EXISTS`, a join, and the plans
/// that could start from the empty cache and stop there. The failed read
/// rolls its `SET` back.
async fn every_read_says_not_computed(pool: &PgPool, when: &str) {
    for read in [
        "SELECT * FROM morpholog_views.account_total",
        "SELECT count(*) FROM morpholog_views.account_total",
        "SELECT total FROM morpholog_views.account_total WHERE account = 'nobody'",
        "SELECT account FROM morpholog_views.account_total WHERE _morpholog_refreshed_at > now()",
        "SELECT account FROM morpholog_views.account_total WHERE _morpholog_model_hash = 'x'",
        "SELECT EXISTS (SELECT 1 FROM morpholog_views.account_total)",
        "SELECT e.account FROM morpholog_views.entry e
         JOIN morpholog_views.account_total t ON t.account = e.account",
        "SET enable_nestloop = off; SELECT * FROM morpholog_views.account_total",
        "SET enable_nestloop = off; SET enable_hashjoin = off;
         SELECT * FROM morpholog_views.account_total",
    ] {
        let failed = sqlx::raw_sql(sqlx::AssertSqlSafe(read))
            .execute(pool)
            .await
            .expect_err(&format!("{when}: {read}"))
            .to_string();
        assert!(
            failed.contains("AccountTotal is not computed for this programme")
                && failed.contains("`morpholog refresh derived`"),
            "{when}: {read}: {failed}"
        );
    }
}

#[tokio::test]
async fn a_derived_view_fails_before_any_refresh() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = derived_fixture();
    seed_entry(&pool, &p, "a1", 10).await;
    // Views applied, but no refresh has published a generation yet.
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");
    every_read_says_not_computed(&pool, "never refreshed").await;
}

/// A refresh that finds nothing is an answer: the view is empty and says
/// so without an error.
#[tokio::test]
async fn a_derived_view_refreshed_over_nothing_is_empty() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = derived_fixture();
    refresh_derived(&pool, &p.validated().unwrap(), SENTINEL_HASH)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");
    assert_eq!(account_total(&pool, "a1").await, None);
}

#[tokio::test]
async fn a_derived_view_fails_when_the_refresh_was_for_another_programme() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = derived_fixture();
    seed_entry(&pool, &p, "a1", 10).await;
    // The active generation is from a different model, as after every change
    // of programme, so the view shows neither that model's rows nor none.
    refresh_derived(&pool, &p.validated().unwrap(), "sha256:another-model")
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");
    every_read_says_not_computed(&pool, "refreshed for another programme").await;
    // Refreshing for the matching model surfaces the row.
    refresh_derived(&pool, &p.validated().unwrap(), SENTINEL_HASH)
        .await
        .unwrap();
    assert_eq!(account_total(&pool, "a1").await, Some(Decimal::from(10)));
}

#[tokio::test]
async fn derived_view_is_not_updatable() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = derived_fixture();
    seed_entry(&pool, &p, "a1", 10).await;
    refresh_derived(&pool, &p.validated().unwrap(), SENTINEL_HASH)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");
    let err = sqlx::query("DELETE FROM morpholog_views.account_total")
        .execute(&pool)
        .await
        .expect_err("a write through the derived view must fail");
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("cannot") || msg.contains("updat"),
        "expected a non-updatable-view error, got: {msg}"
    );
}

#[tokio::test]
async fn derived_view_reflects_a_new_generation() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = derived_fixture();
    seed_entry(&pool, &p, "a1", 10).await;
    refresh_derived(&pool, &p.validated().unwrap(), SENTINEL_HASH)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(render(&p, "morpholog_views")))
        .execute(&pool)
        .await
        .expect("script applies");
    assert_eq!(account_total(&pool, "a1").await, Some(Decimal::from(10)));
    // A new claim and a new refresh generation: the view follows the
    // active-generation pointer.
    seed_entry(&pool, &p, "a1", 7).await;
    refresh_derived(&pool, &p.validated().unwrap(), SENTINEL_HASH)
        .await
        .unwrap();
    assert_eq!(account_total(&pool, "a1").await, Some(Decimal::from(17)));
}

// Live or cache per derived claim. Two claims over one fixture: each
// view reads from the source chosen for it, a view switched between the
// two is recreated rather than replaced, and a refresh still computes
// every claim, the live ones included.

const MIXED_FIXTURE: &str = "program mixed\n\
    predicate Entry(account: Subject, amount: Decimal)\n\
    predicate AccountTotal(account: Subject, total: Decimal)\n\
    predicate AccountEntries(account: Subject, entries: Decimal)\n\
    transformation post(account, amount):\n    admit Entry(account, amount)\n\
    derived AccountTotal(account):\n    over Entry(account, _)\n    \
        value total = sum(a | Entry(account, a))\n\
    derived AccountEntries(account):\n    over Entry(account, _)\n    \
        value entries = sum(1 | Entry(account, a))\n";

fn mixed_fixture() -> Program {
    let p = parse_program(MIXED_FIXTURE).expect("mixed parses");
    p.validate().expect("mixed validates");
    p
}

/// The surface with `live` read live and every other derived claim from
/// the cache.
fn render_with_live(p: &Program, live: &[&str]) -> String {
    let overrides = live
        .iter()
        .map(|name| (name.to_string(), morpholog_postgres::DerivedSource::Live))
        .collect();
    render_views(
        &p.validated().unwrap(),
        "morpholog_views",
        SENTINEL_HASH,
        morpholog_postgres::DerivedSource::Cache,
        &overrides,
        false,
    )
    .expect("renders")
    .sql
}

/// Apply a script on one connection, rolling back what a failure left
/// open, as `psql -v ON_ERROR_STOP=1` does by ending its session.
async fn apply(pool: &PgPool, sql: &str) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let applied = sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
        .execute(&mut *conn)
        .await;
    if applied.is_err() {
        sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await?;
    }
    applied.map(|_| ())
}

async fn entries(pool: &PgPool, account: &str) -> Option<Decimal> {
    sqlx::query_scalar::<_, Decimal>(
        "SELECT entries FROM morpholog_views.account_entries WHERE account = $1",
    )
    .bind(account)
    .fetch_optional(pool)
    .await
    .expect("query account_entries view")
}

async fn columns_of(pool: &PgPool, view: &str) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT column_name::text FROM information_schema.columns \
         WHERE table_schema = 'morpholog_views' AND table_name = $1 ORDER BY ordinal_position",
    )
    .bind(view)
    .fetch_all(pool)
    .await
    .expect("columns")
}

#[tokio::test]
async fn a_mixed_surface_reads_each_view_from_its_own_source() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = mixed_fixture();
    seed_entry(&pool, &p, "a1", 10).await;
    refresh_derived(&pool, &p.validated().unwrap(), SENTINEL_HASH)
        .await
        .unwrap();
    apply(&pool, &render_with_live(&p, &["AccountTotal"]))
        .await
        .expect("script applies");
    assert_eq!(account_total(&pool, "a1").await, Some(Decimal::from(10)));
    assert_eq!(entries(&pool, "a1").await, Some(Decimal::from(1)));

    // A commit: the live view shows it at once, the cached one at the
    // next refresh.
    seed_entry(&pool, &p, "a1", 5).await;
    assert_eq!(account_total(&pool, "a1").await, Some(Decimal::from(15)));
    assert_eq!(entries(&pool, "a1").await, Some(Decimal::from(1)));
    refresh_derived(&pool, &p.validated().unwrap(), SENTINEL_HASH)
        .await
        .unwrap();
    assert_eq!(entries(&pool, "a1").await, Some(Decimal::from(2)));
}

/// A view's columns differ between the cache and live, so switching one
/// view's source is refused as a replacement, and the whole script rolls
/// back. Dropping that one view first lets it apply. Both directions.
#[tokio::test]
async fn switching_one_view_s_source_recreates_it() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = mixed_fixture();
    let cached = render_with_live(&p, &[]);
    let live = render_with_live(&p, &["AccountTotal"]);
    for (from, to) in [(&cached, &live), (&live, &cached)] {
        sqlx::raw_sql("DROP SCHEMA IF EXISTS morpholog_views CASCADE")
            .execute(&pool)
            .await
            .unwrap();
        apply(&pool, from).await.expect("the first surface applies");
        let before = columns_of(&pool, "account_total").await;
        let err = apply(&pool, to)
            .await
            .expect_err("a source switch is not a compatible replace");
        let msg = err.to_string();
        assert!(
            msg.contains("cannot drop columns from view")
                || msg.contains("cannot change name of view column"),
            "{msg}"
        );
        assert_eq!(
            columns_of(&pool, "account_total").await,
            before,
            "rolled back"
        );

        apply(&pool, "DROP VIEW morpholog_views.account_total CASCADE")
            .await
            .unwrap();
        apply(&pool, to)
            .await
            .expect("applies once the view is dropped");
        assert_ne!(columns_of(&pool, "account_total").await, before);
    }
}

/// `refresh derived` computes every derived claim, the ones read live
/// included. A live claim the kernel cannot compute (a sum past the
/// decimal range) fails the whole refresh, so the cached claim keeps its
/// last generation, while the live view names the failure.
#[tokio::test]
async fn a_live_claim_that_cannot_compute_still_fails_the_refresh() {
    let pool = test_pool().await;
    reset(&pool).await;
    let p = mixed_fixture();
    seed_entry(&pool, &p, "a1", 10).await;
    refresh_derived(&pool, &p.validated().unwrap(), SENTINEL_HASH)
        .await
        .unwrap();
    apply(&pool, &render_with_live(&p, &["AccountTotal"]))
        .await
        .expect("script applies");

    let big = "50000000000000000000000000000";
    let bigger = "60000000000000000000000000000";
    for amount in [big, bigger] {
        let post = p.transformation("post").unwrap();
        let args = vec![
            EvalValue::Subject("a2".into()),
            EvalValue::Decimal(amount.parse().unwrap()),
        ];
        let outcome =
            common::propose_pg_with_test_actor(&pool, &common::pg_program(p.clone()), post, args)
                .await
                .expect("post proposes");
        assert!(
            matches!(
                outcome,
                morpholog_postgres::PgProposalOutcome::Committed { .. }
            ),
            "{outcome:?}"
        );
    }
    seed_entry(&pool, &p, "a1", 5).await;

    refresh_derived(&pool, &p.validated().unwrap(), SENTINEL_HASH)
        .await
        .expect_err("the live claim's sum overflows in the kernel");
    assert_eq!(
        entries(&pool, "a1").await,
        Some(Decimal::from(1)),
        "the last generation"
    );
    assert_eq!(entries(&pool, "a2").await, None);
    let error: Option<String> = sqlx::query_scalar(
        "SELECT _morpholog_error FROM morpholog_views.account_total WHERE account = 'a2'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(error.as_deref(), Some("sum_range"));
}

const FIGURES_FIXTURE: &str = "program figures\n\
    predicate Line(order: Subject, line: Subject, qty: Decimal, price: Decimal)\n\
    transformation add(order, line, qty, price):\n    admit Line(order, line, qty, price)\n\
    predicate OrderFigures(order: Subject, total: Decimal, net: Decimal, thirds: Decimal, \
    tenths: Decimal, left: Decimal, share: Decimal)\n\
    derived OrderFigures(order):\n    over Line(order: order, ..)\n    \
        value total = sum(q * p | Line(order: order, qty: q, price: p, ..))\n    \
        value net = sum(q | Line(order: order, qty: q, ..)) - sum(p | Line(order: order, price: p, ..))\n    \
        value thirds = round(sum(q | Line(order: order, qty: q, ..)) / 3, 0.01)\n    \
        value tenths = round(sum(q | Line(order: order, qty: q, ..)), 0.1)\n    \
        value left = sum(q | Line(order: order, qty: q, ..)) % 7\n    \
        value share = sum(q | Line(order: order, qty: q, ..)) / 3\n";

/// What a reader holds who is granted only the view surface: USAGE on its
/// schema and SELECT on its views, and nothing on Morpholog's own schema.
/// Every column of a live view that adds, subtracts, multiplies, divides,
/// rounds and takes a remainder reads for it exactly as for the owner,
/// the row whose share no decimal holds included, while the claims table
/// stays closed to it for reading and writing. Each read is on a fresh
/// connection, where nothing the owner ran is cached.
#[tokio::test]
async fn a_reader_granted_only_the_views_reads_every_live_column() {
    let pool = test_pool().await;
    if !common::session_is_superuser(&pool).await {
        eprintln!("skipped: acting as another role needs a superuser session");
        return;
    }
    reset(&pool).await;
    let p = parse_program(FIGURES_FIXTURE).expect("figures parses");
    p.validate().expect("figures validates");
    for (order, line, qty, price) in [
        ("o1", "l1", "10", "2.5"),
        ("o1", "l2", "4", "1.1"),
        ("o2", "l3", "9", "3"),
    ] {
        let args = vec![
            EvalValue::Subject(order.into()),
            EvalValue::Subject(line.into()),
            EvalValue::Decimal(qty.parse().unwrap()),
            EvalValue::Decimal(price.parse().unwrap()),
        ];
        let outcome = common::propose_pg_with_test_actor(
            &pool,
            &common::pg_program(p.clone()),
            p.transformation("add").unwrap(),
            args,
        )
        .await
        .expect("add proposes");
        assert!(
            matches!(
                outcome,
                morpholog_postgres::PgProposalOutcome::Committed { .. }
            ),
            "{outcome:?}"
        );
    }
    apply(&pool, &render_with_live(&p, &["OrderFigures"]))
        .await
        .expect("script applies");

    // Roles belong to the cluster, and the gate runs this suite in several
    // databases at once, so each run makes a role of its own.
    let reader = format!("views_reader_{}", std::process::id());
    common::recreate_roles(
        &pool,
        &[&reader],
        &[
            &format!("CREATE ROLE {reader} NOLOGIN"),
            &format!("GRANT USAGE ON SCHEMA morpholog_views TO {reader}"),
            &format!("GRANT SELECT ON ALL TABLES IN SCHEMA morpholog_views TO {reader}"),
        ],
    )
    .await;
    let rows = "SELECT to_jsonb(v)::text FROM morpholog_views.order_figures v ORDER BY v.\"order\"";
    let as_owner: Vec<String> = sqlx::query_scalar(rows).fetch_all(&pool).await.unwrap();
    let reader_pool = common::gateway_pool(reader.clone()).await;
    let as_reader = sqlx::query_scalar::<_, String>(rows)
        .fetch_all(&reader_pool)
        .await;
    let claims_read = sqlx::query("SELECT count(*) FROM morpholog.claims")
        .execute(&reader_pool)
        .await;
    let claims_write = sqlx::query("DELETE FROM morpholog.claims")
        .execute(&reader_pool)
        .await;
    reader_pool.close().await;
    common::drop_roles_if_present(&pool, &[&reader]).await;

    let as_reader = as_reader.expect("the reader reads the live view");
    assert_eq!(as_reader, as_owner);
    let o1: serde_json::Value = serde_json::from_str(&as_owner[0]).unwrap();
    let o2: serde_json::Value = serde_json::from_str(&as_owner[1]).unwrap();
    assert_eq!(o1["_morpholog_error"], "value", "{o1}");
    assert_eq!(
        (
            &o2["total"],
            &o2["net"],
            &o2["thirds"],
            &o2["tenths"],
            &o2["left"],
            &o2["share"]
        ),
        (
            &serde_json::json!(27),
            &serde_json::json!(6),
            &serde_json::json!(3),
            &serde_json::json!(9),
            &serde_json::json!(2),
            &serde_json::json!(3)
        ),
        "{o2}"
    );
    for refused in [claims_read, claims_write] {
        let error = refused
            .expect_err("the claims table stays closed")
            .to_string();
        assert!(
            error.contains("permission denied for schema morpholog"),
            "{error}"
        );
    }
}

const BASKETS_FIXTURE: &str = "program baskets\n\
    predicate Tagged(item: Subject, tags: Collection, qty: Decimal)\n\
    predicate Noted(item: Subject, note: Any, qty: Decimal)\n\
    transformation tag(item, tags, qty: Decimal):\n    admit Tagged(item, tags, qty)\n\
    transformation note(item, note: Any, qty: Decimal):\n    admit Noted(item, note, qty)\n\
    predicate TagTotal(tags: Collection, total: Decimal)\n\
    derived TagTotal(tags):\n    over Tagged(tags: tags, ..)\n    \
        value total = sum(q | Tagged(tags: tags, qty: q, ..))\n\
    predicate NoteTotal(note: Any, total: Decimal)\n\
    derived NoteTotal(note):\n    over Noted(note: note, ..)\n    \
        value total = sum(q | Noted(note: note, qty: q, ..))\n";

/// A reader granted only the views groups and joins on keys that are
/// collections, declared or held by a field of any kind, as the owner
/// does. Collections that differ only in how a decimal is spelled are one
/// key, nested ones included, so each total sums across them. Each read
/// is on a fresh connection, and the claims table stays closed.
#[tokio::test]
async fn a_reader_granted_only_the_views_groups_and_joins_on_collections() {
    let pool = test_pool().await;
    if !common::session_is_superuser(&pool).await {
        eprintln!("skipped: acting as another role needs a superuser session");
        return;
    }
    reset(&pool).await;
    let p = parse_program(BASKETS_FIXTURE).expect("baskets parses");
    p.validate().expect("baskets validates");
    let d = |s: &str| EvalValue::Decimal(s.parse().unwrap());
    let coll = |items: Vec<EvalValue>| EvalValue::Collection(items);
    let pair = |n: &str| coll(vec![d(n), EvalValue::Subject("x".into())]);
    let nested = |n: &str| coll(vec![coll(vec![d(n)]), coll(vec![])]);
    let rows = [
        ("tag", "i1", pair("1.0"), "3"),
        ("tag", "i2", pair("1.00"), "4"),
        ("tag", "i3", nested("2.5"), "5"),
        ("tag", "i4", nested("2.50"), "6"),
        ("tag", "i5", coll(vec![]), "7"),
        ("note", "n1", pair("1.0"), "1"),
        ("note", "n2", pair("1.000"), "2"),
        ("note", "n3", d("1.0"), "10"),
        ("note", "n4", d("1"), "20"),
    ];
    for (act, item, key, qty) in rows {
        let args = vec![EvalValue::Subject(item.into()), key, d(qty)];
        let outcome = common::propose_pg_with_test_actor(
            &pool,
            &common::pg_program(p.clone()),
            p.transformation(act).unwrap(),
            args,
        )
        .await
        .expect("proposes");
        assert!(
            matches!(
                outcome,
                morpholog_postgres::PgProposalOutcome::Committed { .. }
            ),
            "{outcome:?}"
        );
    }
    apply(&pool, &render_with_live(&p, &["TagTotal", "NoteTotal"]))
        .await
        .expect("script applies");

    let reader = format!("baskets_reader_{}", std::process::id());
    common::recreate_roles(
        &pool,
        &[&reader],
        &[
            &format!("CREATE ROLE {reader} NOLOGIN"),
            &format!("GRANT USAGE ON SCHEMA morpholog_views TO {reader}"),
            &format!("GRANT SELECT ON ALL TABLES IN SCHEMA morpholog_views TO {reader}"),
        ],
    )
    .await;
    let totals = "SELECT total::text FROM morpholog_views.tag_total \
                  UNION ALL SELECT 'note ' || total::text FROM morpholog_views.note_total ORDER BY 1";
    let as_owner: Vec<String> = sqlx::query_scalar(totals).fetch_all(&pool).await.unwrap();
    let reader_pool = common::gateway_pool(reader.clone()).await;
    let as_reader = sqlx::query_scalar::<_, String>(totals)
        .fetch_all(&reader_pool)
        .await;
    let claims_read = sqlx::query("SELECT count(*) FROM morpholog.claims")
        .execute(&reader_pool)
        .await;
    reader_pool.close().await;
    common::drop_roles_if_present(&pool, &[&reader]).await;

    let as_reader = as_reader.expect("the reader groups and joins on collections");
    assert_eq!(as_reader, as_owner);
    assert_eq!(as_owner, ["11", "7", "7", "note 3", "note 30"]);
    let error = claims_read
        .expect_err("the claims table stays closed")
        .to_string();
    assert!(
        error.contains("permission denied for schema morpholog"),
        "{error}"
    );
}
