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

/// The flag is a view's last column, so a predicate that gains a field
/// needs its one view dropped first. The script fails whole until then,
/// and the other views stay as they are.
#[tokio::test]
async fn appending_a_field_needs_that_view_dropped() {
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

    let v2 = parse_program(
        "program eden\n\
         predicate Rec(id: Subject, amount: Decimal, memo: Subject)\n\
         transformation t(id, amount, memo):\n    admit Rec(id, amount, memo)\n",
    )
    .unwrap();
    v2.validate().unwrap();
    let err = apply(&pool, &render(&v2, "morpholog_views"))
        .await
        .expect_err("the flag is in the new field's place");
    assert!(
        err.to_string()
            .contains("cannot change name of view column \"_morpholog_shape_matches\""),
        "{err}"
    );
    // The catalogue depends on each view, so it goes with this one.
    apply(&pool, "DROP VIEW morpholog_views.rec CASCADE")
        .await
        .unwrap();
    apply(&pool, &render(&v2, "morpholog_views"))
        .await
        .expect("applies once the view is dropped");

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

const STOCK_V23: &str = "program stock
predicate Lot(lot: Subject, item: Subject, size: Decimal[kg])
    unique by (lot)
predicate Shelf(lot: Subject, shelf: Subject)
    unique by (lot)
predicate ItemSize(item: Subject, size: Decimal[kg])
derived ItemSize(item):
    over Lot(item: item, ..)
    value size = sum(s | Lot(item: item, size: s, ..))
transformation add(lot, item, size, shelf):
    admit Lot(lot, item, size)
    admit Shelf(lot, shelf)
";

/// `src`'s script into `morpholog_views`, derived views live.
fn script(src: &str, history: bool) -> String {
    let program = parse_program(src).expect("parses");
    render_views(
        &program.validated().unwrap(),
        "morpholog_views",
        SENTINEL_HASH,
        morpholog_postgres::DerivedSource::Live,
        &Default::default(),
        history,
    )
    .expect("renders")
    .sql
}

/// Every generated view and history lookup in the schema, and that the
/// catalogue lists exactly the views.
async fn surface(pool: &PgPool) -> Vec<String> {
    let views: Vec<String> = sqlx::query_scalar(
        "SELECT relname::text FROM pg_class WHERE relnamespace = 'morpholog_views'::regnamespace
            AND relkind = 'v' AND obj_description(oid, 'pg_class') LIKE 'Generated by Morpholog;%'
            AND relname <> '_morpholog_catalog' ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let listed: Vec<String> =
        sqlx::query_scalar("SELECT view_name FROM morpholog_views._morpholog_catalog ORDER BY 1")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(views, listed, "the catalogue lists the views there are");
    let functions: Vec<String> = sqlx::query_scalar(
        "SELECT proname::text FROM pg_proc WHERE pronamespace = 'morpholog_views'::regnamespace ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    views.into_iter().chain(functions).collect()
}

async fn store(pool: &PgPool, predicate: &str, arguments: &serde_json::Value) {
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         VALUES ($1, $2, uuidv7())",
    )
    .bind(predicate)
    .bind(arguments)
    .execute(pool)
    .await
    .unwrap_or_else(|e| panic!("{arguments}: {e}"));
}

/// A typed column shows a stored value where the kernel reads it as the
/// declared kind, as the kernel writes it, and is NULL otherwise; the flag
/// is true exactly where it shows. A collection is the exception: it shows
/// as the stored list, whatever is in it. Held to the kernel's own reader, for
/// every kind, over values of every kind and text no kind accepts. The
/// rows are stored around the codec, as an older record or a direct edit
/// would leave them: no act can store one.
#[tokio::test]
async fn a_field_shows_exactly_what_the_kernel_reads_as_its_kind() {
    let pool = test_pool().await;
    reset(&pool).await;
    let kinds = [
        ("Subject", "subject"),
        ("Decimal", "decimal"),
        ("Decimal[MW]", "quantity"),
        ("Date", "date"),
        ("Timestamp", "timestamp"),
        ("Duration", "duration"),
        ("Bool", "bool"),
        ("Collection", "collection"),
    ];
    let mut src = String::from("program kinds\n");
    for (kind, tag) in kinds {
        src.push_str(&format!("predicate Of_{tag}(v: {kind})\n"));
    }
    src.push_str("transformation t(v):\n    admit Of_subject(v)\n");
    apply(&pool, &script(&src, false)).await.expect("applies");

    let digits = |n: usize| "9".repeat(n);
    let mut payloads: Vec<serde_json::Value> = [
        "",
        "0",
        "-0",
        "5",
        "5000",
        "-12.50",
        "00",
        "05",
        "+5",
        ".5",
        "5.",
        " 5",
        "5 ",
        "5\n",
        "1e3",
        "0x10",
        "1_000",
        "NaN",
        "Infinity",
        "-Infinity",
        "inf",
        "\u{663}",
        "gas",
        "true",
        "now",
        "today",
        "infinity",
        "epoch",
        "79228162514264337593543950335",
        "79228162514264337593543950336",
        "-79228162514264337593543950335",
        "7.9228162514264337593543950335",
        "7.9228162514264337593543950336",
        "0.0000000000000000000000000001",
        "0.00000000000000000000000000001",
        "2026-01-01",
        "2024-02-29",
        "2026-02-29",
        "2026-1-1",
        "20260101",
        "2026-13-01",
        "9999-12-31",
        "10000-01-01",
        "2026-01-01T00:00:00Z",
        "2026-01-01T00:00:00.123456789Z",
        "2026-01-01T24:00:00Z",
        "2026-01-01T23:59:60Z",
        "2026-01-01 00:00:00",
        "2026-01-01T00:00:00",
        "2026-02-30T00:00:00Z",
        "2026-01-01T00:00:00.1234567891Z",
        "PT6H",
        "-PT6H",
        "PT1H30M",
        "PT0.5S",
        "PT0S",
        "PT",
        "P1D",
        "pt6h",
        "6 hours",
        "--PT6H",
        "PT1.5H",
    ]
    .into_iter()
    .map(serde_json::Value::from)
    .collect();
    for text in [
        digits(28),
        digits(29),
        digits(30),
        format!("0.{}", digits(28)),
        format!("0.{}", digits(29)),
        digits(200_000),
    ] {
        payloads.push(text.into());
    }
    payloads.extend(
        serde_json::from_str::<Vec<serde_json::Value>>(
            r#"[null, 5, true, false, [], {}, [{"type": "decimal", "value": "5"}],
                [42, null, {}], [{"type": "decimal", "value": "NaN"}]]"#,
        )
        .unwrap(),
    );
    // What the kernel holds and the column's type does not: the flag is
    // false for these too, so a NULL always has it beside it.
    let beyond = [
        "0000-01-01",
        "-000004-02-29",
        "0000-01-01T00:00:00Z",
        "PT9000000000000H",
    ];
    payloads.extend(beyond.map(serde_json::Value::from));
    let mut stored: Vec<serde_json::Value> = Vec::new();
    for (_, tag) in kinds {
        stored.push(serde_json::json!({ "type": tag }));
        for payload in &payloads {
            stored.push(serde_json::json!({ "type": tag, "value": payload }));
            if tag == "quantity" {
                for unit in ["MW", "kW", ""] {
                    stored.push(serde_json::json!({ "type": tag, "value": {"amount": payload, "unit": unit} }));
                }
                stored.push(serde_json::json!({ "type": tag, "value": {"amount": payload} }));
            }
        }
    }
    stored.push(serde_json::json!({ "type": "quantity", "value": {"unit": "MW"} }));
    stored.push(serde_json::json!({}));

    // The table's key refuses much of this and takes two spellings of one
    // value for one claim, while the audit log, read by the same
    // expressions, refuses nothing. So the key is lifted, in a transaction
    // that is undone.
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql("ALTER TABLE morpholog.claims DROP COLUMN arguments_hash CASCADE")
        .execute(&mut *tx)
        .await
        .unwrap();
    for (kind, tag) in kinds {
        let mut shown_once = 0;
        for value in &stored {
            let brief: String = value.to_string().chars().take(90).collect();
            let a_list = tag == "collection" && value["type"] == tag && value["value"].is_array();
            let held = a_list
                || serde_json::from_value::<EvalValue>(value.clone()).is_ok_and(|read| {
                    // An instant is also read from text its writer never gives,
                    // which is no stored value.
                    let written = serde_json::to_value(&read).unwrap() == *value;
                    let holds = tag == "subject" || !beyond.iter().any(|b| value["value"] == **b);
                    holds
                        && (written
                            || !matches!(read, EvalValue::Date(_) | EvalValue::Timestamp(_)))
                        && value["type"] == tag
                        && (kind != "Decimal[MW]" || value["value"]["unit"] == "MW")
                });
            sqlx::raw_sql("SAVEPOINT one")
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
                 VALUES ($1, jsonb_build_array($2::jsonb), uuidv7())",
            )
            .bind(format!("Of_{tag}"))
            .bind(value)
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("{brief}: {e}"));
            let (has_value, flag): (bool, Option<bool>) =
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT v IS NOT NULL, _morpholog_shape_matches FROM morpholog_views.of_{tag}"
                )))
                .fetch_one(&mut *tx)
                .await
                .unwrap_or_else(|e| panic!("{kind}: {brief} stops the read: {e}"));
            assert_eq!((has_value, flag), (held, Some(held)), "{kind}: {brief}");
            shown_once += usize::from(held);
            sqlx::raw_sql("ROLLBACK TO one")
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        assert!(shown_once >= 2, "{kind} is shown at all");
    }
    tx.rollback().await.unwrap();

    // What is shown is the value, not only its presence.
    for (tag, value, text) in [
        ("decimal", serde_json::json!("-12.50"), "-12.50"),
        (
            "quantity",
            serde_json::json!({"amount": "5", "unit": "MW"}),
            "5",
        ),
        ("duration", serde_json::json!("-PT6H"), "-06:00:00"),
        ("bool", serde_json::json!(true), "true"),
    ] {
        sqlx::raw_sql("TRUNCATE morpholog.claims")
            .execute(&pool)
            .await
            .unwrap();
        store(
            &pool,
            &format!("Of_{tag}"),
            &serde_json::json!([{ "type": tag, "value": value }]),
        )
        .await;
        let shown: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT v::text FROM morpholog_views.of_{tag}"
        )))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(shown, text, "{tag}");
    }
}

/// Each way a live view comes by a figure: a total, in a unit too, a
/// computed one, a count of rows that compare, an extremum, arithmetic
/// over the key, and a field looked up.
const FIGURES: &str = "program figures
predicate Part(part: Subject)
predicate Lot(lot: Subject, part: Subject, n: Decimal)
predicate Load(lot: Subject, part: Subject, weight: Decimal[kg])
predicate Rate(part: Subject, rate: Decimal)
predicate Total(part: Subject, figure: Decimal)
predicate Weight(part: Subject, figure: Decimal[kg])
predicate Doubled(part: Subject, figure: Decimal)
predicate Above(part: Subject, figure: Decimal)
predicate Highest(part: Subject, figure: Decimal)
predicate Less(part: Subject, figure: Decimal)
predicate Looked(part: Subject, figure: Decimal)
predicate Level(part: Subject, n: Decimal, figure: Decimal)
derived Total(part):
    over Part(part)
    value figure = sum(n | Lot(_, part, n))
derived Weight(part):
    over Part(part)
    value figure = sum(w | Load(_, part, w))
derived Doubled(part):
    over Part(part)
    value figure = sum(n * 2 | Lot(_, part, n))
derived Above(part):
    over Part(part)
    value figure = sum(1 | Lot(_, part, n) and n > 0)
derived Highest(part):
    over Part(part)
    value figure = max(n | Lot(_, part, n))
derived Less(part):
    over Part(part)
    value figure = 100 - sum(n | Lot(_, part, n))
derived Looked(part):
    over Part(part)
    value figure = value Rate(part, _)
derived Level(part, n):
    over Lot(_, part, n)
    value figure = n * 2
transformation add(part):
    admit Part(part)
";

/// A number written past Morpholog, which the kernel does not read, is in
/// no live figure (#1025). Whoever edits the table directly can write one,
/// and no act can. Every figure that meets it names a failure, in each text
/// the table takes, and another part's figures stay.
#[tokio::test]
async fn a_live_figure_over_text_that_is_no_number_names_a_failure() {
    let pool = test_pool().await;
    reset(&pool).await;
    apply(&pool, &script(FIGURES, false)).await.unwrap();
    let subject = |s: &str| serde_json::json!({"type": "subject", "value": s});
    let decimal = |n: &serde_json::Value| serde_json::json!({"type": "decimal", "value": n});
    let weight = |n: &serde_json::Value| serde_json::json!({"type": "quantity", "value": {"amount": n, "unit": "kg"}});
    let five = serde_json::Value::from("5");
    for part in ["good", "bad"] {
        store(&pool, "Part", &serde_json::json!([subject(part)])).await;
        let (lot, part) = (subject(&format!("{part}_lot")), subject(part));
        store(
            &pool,
            "Lot",
            &serde_json::json!([lot, part, decimal(&five)]),
        )
        .await;
        store(
            &pool,
            "Load",
            &serde_json::json!([lot, part, weight(&five)]),
        )
        .await;
    }
    store(
        &pool,
        "Rate",
        &serde_json::json!([subject("good"), decimal(&five)]),
    )
    .await;

    let figures = [
        ("total", "5"),
        ("weight", "5"),
        ("doubled", "10"),
        ("above", "1"),
        ("highest", "5"),
        ("less", "95"),
        ("looked", "5"),
        ("level", "10"),
    ];
    let mut payloads: Vec<serde_json::Value> = [
        "NaN",
        "Infinity",
        "-Infinity",
        "1e3",
        "1E-3",
        "+5",
        ".5",
        "5.",
        " 5",
        "5 ",
        "1_000",
        "0x10",
        "abc",
        "",
    ]
    .map(serde_json::Value::from)
    .to_vec();
    payloads.push("9".repeat(30).into());
    payloads.push(format!("0.{}1", "0".repeat(28)).into());
    payloads.push(serde_json::Value::Null);
    payloads.push(5.into());

    let mut taken = Vec::new();
    for payload in payloads {
        assert!(
            serde_json::from_value::<EvalValue>(decimal(&payload)).is_err(),
            "the kernel reads {payload}"
        );
        let mut tx = pool.begin().await.unwrap();
        let mut refused = false;
        for (predicate, arguments) in [
            (
                "Lot",
                serde_json::json!([subject("odd"), subject("bad"), decimal(&payload)]),
            ),
            (
                "Load",
                serde_json::json!([subject("odd"), subject("bad"), weight(&payload)]),
            ),
            (
                "Rate",
                serde_json::json!([subject("bad"), decimal(&payload)]),
            ),
        ] {
            refused |= sqlx::query(
                "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
                 VALUES ($1, $2, uuidv7())",
            )
            .bind(predicate)
            .bind(arguments)
            .execute(&mut *tx)
            .await
            .is_err();
            if refused {
                break;
            }
        }
        if refused {
            continue;
        }
        taken.push(payload.to_string());
        for (view, good) in figures {
            let rows: Vec<(String, Option<String>, Option<String>)> =
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT part, trim_scale(figure)::text, _morpholog_error
                     FROM morpholog_views.{view} ORDER BY part DESC, figure NULLS LAST"
                )))
                .fetch_all(&mut *tx)
                .await
                .unwrap_or_else(|e| panic!("{view}: {payload} stops the read: {e}"));
            let good = ("good".to_string(), Some(good.to_string()), None);
            assert_eq!(rows[0], good, "{view}: {payload}");
            let (part, figure, error) = rows.last().unwrap();
            assert_eq!(
                (part.as_str(), figure),
                ("bad", &None),
                "{view}: {payload}: {rows:?}"
            );
            assert!(error.is_some(), "{view}: {payload}: {rows:?}");
        }
        tx.rollback().await.unwrap();
    }
    for text in ["\"NaN\"", "\"Infinity\"", "\"1e3\"", "null"] {
        assert!(
            taken.iter().any(|t| t == text),
            "{text} reached no view: {taken:?}"
        );
    }
}

/// A choice reads the numbers of the branch it takes, and no other. Text
/// that is no number, `NaN` here, in a branch the test does not choose,
/// fails nothing, as the kernel evaluates only the chosen branch. Each
/// group counts one claim through a comparison over a choice, so the
/// numbers are the claim's own fields, not keys, which fail by themselves.
#[tokio::test]
async fn a_choice_fails_only_for_the_numbers_of_its_chosen_branch() {
    let pool = test_pool().await;
    reset(&pool).await;
    apply(
        &pool,
        &script(
            "program choice
predicate Group(g: Subject)
predicate Pair(g: Subject, c: Decimal, a: Decimal, b: Decimal)
predicate Picked(g: Subject, figure: Decimal)
predicate Nested(g: Subject, figure: Decimal)
derived Picked(g):
    over Group(g)
    value figure = sum(1 | Pair(g, c, a, b) and if(c > 0, a, b) > 3)
derived Nested(g):
    over Group(g)
    value figure = sum(1 | Pair(g, c, a, b) and if(c > 0, if(c > 5, a, b), a + b) > 3)
transformation add(g):
    admit Group(g)
",
            false,
        ),
    )
    .await
    .unwrap();
    let subject = |s: &str| serde_json::json!({"type": "subject", "value": s});
    let decimal = |n: &str| serde_json::json!({"type": "decimal", "value": n});
    for (g, c, a, b) in [
        ("a_bad_chosen", "1", "NaN", "5"),
        ("a_bad_unchosen", "-1", "NaN", "5"),
        ("b_bad_chosen", "-1", "5", "NaN"),
        ("b_bad_unchosen", "1", "5", "NaN"),
        ("inner_a_bad_unchosen", "2", "NaN", "5"),
        ("inner_b_bad_unchosen", "9", "5", "NaN"),
    ] {
        store(&pool, "Group", &serde_json::json!([subject(g)])).await;
        store(
            &pool,
            "Pair",
            &serde_json::json!([subject(g), decimal(c), decimal(a), decimal(b)]),
        )
        .await;
    }
    let read = |view: &'static str| {
        let pool = pool.clone();
        async move {
            let rows: Vec<(String, Option<String>, bool)> =
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT g, trim_scale(figure)::text, _morpholog_error IS NOT NULL
                     FROM morpholog_views.{view} ORDER BY g"
                )))
                .fetch_all(&pool)
                .await
                .unwrap();
            rows
        }
    };
    // One claim counted, or a failure named.
    let row = |g: &str, counted: bool| (g.to_string(), counted.then(|| "1".to_string()), !counted);
    assert_eq!(
        read("picked").await,
        [
            row("a_bad_chosen", false),
            row("a_bad_unchosen", true),
            row("b_bad_chosen", false),
            row("b_bad_unchosen", true),
            row("inner_a_bad_unchosen", false),
            row("inner_b_bad_unchosen", true),
        ]
    );
    assert_eq!(
        read("nested").await,
        [
            row("a_bad_chosen", true),
            row("a_bad_unchosen", false),
            row("b_bad_chosen", false),
            row("b_bad_unchosen", false),
            row("inner_a_bad_unchosen", true),
            row("inner_b_bad_unchosen", true),
        ]
    );
}

/// The flag covers the whole claim: one field of another unit, or a claim
/// of another arity, makes it false, while every field that can be read
/// still shows. `SUM` passes over the NULL, which is why a total must ask
/// for the flag.
#[tokio::test]
async fn the_flag_marks_a_row_a_total_would_pass_over() {
    let pool = test_pool().await;
    reset(&pool).await;
    apply(&pool, &script(STOCK_V23, false)).await.unwrap();
    let subject = |s: &str| serde_json::json!({"type": "subject", "value": s});
    let size = |n: &str, unit: &str| serde_json::json!({"type": "quantity", "value": {"amount": n, "unit": unit}});
    for row in [
        serde_json::json!([subject("l1"), subject("i"), size("5", "kg")]),
        serde_json::json!([subject("l2"), subject("i"), size("5000", "g")]),
        serde_json::json!([subject("l3"), subject("i")]),
        serde_json::json!([
            subject("l4"),
            subject("i"),
            size("7", "kg"),
            subject("extra")
        ]),
    ] {
        store(&pool, "Lot", &row).await;
    }
    let rows: Vec<(String, Option<String>, bool)> = sqlx::query_as(
        "SELECT lot, size::text, _morpholog_shape_matches FROM morpholog_views.lot ORDER BY lot",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let row = |lot: &str, size: Option<&str>, ok| (lot.to_string(), size.map(str::to_string), ok);
    assert_eq!(
        rows,
        [
            row("l1", Some("5"), true),
            row("l2", None, false),
            row("l3", None, false),
            row("l4", Some("7"), false),
        ]
    );
    let (total, whole): (String, bool) = sqlx::query_as(
        "SELECT sum(size)::text, bool_and(_morpholog_shape_matches) FROM morpholog_views.lot",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((total.as_str(), whole), ("12", false));
}

/// The script goes over the one v0.0.23 wrote, in place: a reader's grant
/// and an application's own view over a generated one both stay.
#[tokio::test]
async fn the_script_replaces_the_one_v0_0_23_wrote() {
    let pool = test_pool().await;
    reset(&pool).await;
    apply(&pool, include_str!("fixtures/views_v0.0.23.sql"))
        .await
        .unwrap();
    let before = surface(&pool).await;
    apply(
        &pool,
        "CREATE SCHEMA analytics;
         CREATE VIEW analytics.big AS SELECT lot, size FROM morpholog_views.lot WHERE size > 1;
         GRANT SELECT ON morpholog_views.lot TO PUBLIC;",
    )
    .await
    .unwrap();

    apply(&pool, &script(STOCK_V23, true))
        .await
        .expect("applies over v0.0.23's views");
    assert_eq!(surface(&pool).await, before);
    assert_eq!(
        columns_of(&pool, "lot").await,
        [
            "_morpholog_asserted_in",
            "_morpholog_asserted_at",
            "_morpholog_arguments",
            "lot",
            "item",
            "size",
            "_morpholog_shape_matches"
        ]
    );
    store(
        &pool,
        "Lot",
        &serde_json::json!([
            {"type": "subject", "value": "l"}, {"type": "subject", "value": "i"},
            {"type": "quantity", "value": {"amount": "5", "unit": "kg"}}
        ]),
    )
    .await;
    let (kept, granted): (i64, bool) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM analytics.big),
                (SELECT relacl::text LIKE '%=r/%' FROM pg_class WHERE oid = 'morpholog_views.lot'::regclass)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((kept, granted), (1, true));
}

/// After the script the generated views are the ones it creates. A claim
/// removed or renamed takes its view, its history view and that view's
/// lookups with it; a key no longer declared takes its lookup; and a
/// script without `--history` takes the history away. Over the script
/// v0.0.23 wrote, as over this one's. What the application made stays.
#[tokio::test]
async fn the_script_removes_the_views_it_no_longer_creates() {
    let pool = test_pool().await;
    let renamed = STOCK_V23.replace("Shelf(", "Place(");
    let unkeyed = STOCK_V23.replacen("    unique by (lot)\n", "", 1);
    for first in [
        include_str!("fixtures/views_v0.0.23.sql").to_string(),
        script(STOCK_V23, true),
    ] {
        reset(&pool).await;
        apply(&pool, &first).await.unwrap();
        // The application's own, in the generated schema: a view, and a
        // function that returns a generated view's rows.
        apply(
            &pool,
            "CREATE VIEW morpholog_views.mine AS SELECT 1 AS one;
             CREATE FUNCTION morpholog_views.shelf_history_by_me() RETURNS SETOF morpholog_views.lot_history
                 LANGUAGE sql AS 'SELECT * FROM morpholog_views.lot_history';",
        )
        .await
        .unwrap();
        assert_eq!(
            surface(&pool).await,
            [
                "item_size",
                "lot",
                "lot_history",
                "shelf",
                "shelf_history",
                "lot_history_by_lot",
                "shelf_history_by_lot",
                "shelf_history_by_me"
            ]
        );
        apply(&pool, &script(&unkeyed, true)).await.unwrap();
        assert_eq!(
            surface(&pool).await,
            [
                "item_size",
                "lot",
                "lot_history",
                "shelf",
                "shelf_history",
                "shelf_history_by_lot",
                "shelf_history_by_me"
            ],
            "a key no longer declared"
        );
        apply(&pool, &script(&renamed, true)).await.unwrap();
        assert_eq!(
            surface(&pool).await,
            [
                "item_size",
                "lot",
                "lot_history",
                "place",
                "place_history",
                "lot_history_by_lot",
                "place_history_by_lot",
                "shelf_history_by_me"
            ],
            "a claim renamed"
        );
        apply(&pool, "DROP FUNCTION morpholog_views.shelf_history_by_me()")
            .await
            .unwrap();
        apply(&pool, &script(&renamed, false)).await.unwrap();
        assert_eq!(
            surface(&pool).await,
            ["item_size", "lot", "place"],
            "no history asked for"
        );
        let mine: i32 = sqlx::query_scalar("SELECT one FROM morpholog_views.mine")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(mine, 1);
    }
}

/// A view the application's own depends on is never taken from under it:
/// the script fails naming the dependent, and changes nothing.
#[tokio::test]
async fn a_view_the_application_depends_on_stops_the_script() {
    let pool = test_pool().await;
    reset(&pool).await;
    apply(&pool, &script(STOCK_V23, false)).await.unwrap();
    apply(
        &pool,
        "CREATE SCHEMA analytics; CREATE VIEW analytics.shelves AS SELECT shelf FROM morpholog_views.shelf;",
    )
    .await
    .unwrap();
    let before = surface(&pool).await;
    let err = apply(
        &pool,
        &script(&STOCK_V23.replace("Shelf(", "Place("), false),
    )
    .await
    .expect_err("shelf cannot go");
    let detail = err
        .as_database_error()
        .unwrap()
        .downcast_ref::<sqlx::postgres::PgDatabaseError>()
        .detail()
        .unwrap()
        .to_string();
    assert!(
        detail.contains("view analytics.shelves depends on view morpholog_views.shelf"),
        "{err} {detail}"
    );
    assert_eq!(surface(&pool).await, before);
}

/// One schema holds one programme's views. Another's are refused before
/// anything changes, whether the catalogue is theirs or the two were
/// already mixed, when the catalogue names only the last one applied. The
/// hint says what to do, and doing it works.
#[tokio::test]
async fn another_programme_s_views_are_refused_not_removed() {
    let pool = test_pool().await;
    reset(&pool).await;
    let other = "program yard
predicate Gate(gate: Subject, open: Bool)
transformation open(gate, open):
    admit Gate(gate, open)
";
    let hint = |err: &sqlx::Error| {
        let pg = err
            .as_database_error()
            .unwrap()
            .downcast_ref::<sqlx::postgres::PgDatabaseError>();
        format!("{} / {}", pg.message(), pg.hint().unwrap_or_default())
    };
    apply(&pool, &script(STOCK_V23, true)).await.unwrap();
    let before = surface(&pool).await;
    let err = apply(&pool, &script(other, false))
        .await
        .expect_err("the schema is stock's");
    assert!(
        hint(&err).starts_with(
            "schema morpholog_views holds the views of programme stock, not of yard / "
        ),
        "{}",
        hint(&err)
    );
    assert_eq!(surface(&pool).await, before);

    // Two programmes mixed by v0.0.23, whose later script replaced the
    // catalogue: neither may take the other's away.
    apply(&pool, "DROP VIEW morpholog_views._morpholog_catalog")
        .await
        .unwrap();
    for src in [
        other,
        &STOCK_V23
            .replace("program stock", "program renamed")
            .replace("Shelf(", "Place("),
    ] {
        let err = apply(&pool, &script(src, false))
            .await
            .expect_err("whose views are these");
        let said = hint(&err);
        assert!(
            said.contains("generated views its catalogue does not list"),
            "{said}"
        );
        assert!(said.contains("DROP VIEW morpholog_views.shelf;"), "{said}");
    }

    // A programme renamed, with no view left over, needs only its old
    // catalogue dropped.
    reset(&pool).await;
    apply(&pool, &script(STOCK_V23, false)).await.unwrap();
    let renamed = STOCK_V23.replace("program stock", "program stores");
    let said = hint(
        &apply(&pool, &script(&renamed, false))
            .await
            .expect_err("another name"),
    );
    let fix = said
        .split("If the programme was renamed: ")
        .nth(1)
        .expect("a remedy")
        .to_string();
    apply(&pool, &fix).await.unwrap();
    apply(&pool, &script(&renamed, false))
        .await
        .expect("applies after the hint is followed");
    assert_eq!(surface(&pool).await, ["item_size", "lot", "shelf"]);
}

/// A host can index a typed column by the expression the script gives it,
/// as the guide says: a lookup by key and a join on it then seek instead
/// of reading the predicate.
#[tokio::test]
async fn a_column_s_own_expression_can_be_indexed() {
    let pool = test_pool().await;
    reset(&pool).await;
    let sql = script(STOCK_V23, false);
    apply(&pool, &sql).await.unwrap();
    let expression = |view: &str, column: &str| {
        let body = sql
            .split(&format!("VIEW \"morpholog_views\".\"{view}\" AS"))
            .nth(1)
            .unwrap();
        let line = body
            .lines()
            .find(|l| l.contains(&format!(" AS \"{column}\"")))
            .unwrap();
        line.split(" AS \"").next().unwrap().trim().to_string()
    };
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT p, jsonb_build_array(
                    jsonb_build_object('type', 'subject', 'value', 'l' || n),
                    jsonb_build_object('type', 'subject', 'value', 'x' || n % 50))
                || CASE WHEN p = 'Lot' THEN jsonb_build_array(jsonb_build_object('type', 'quantity',
                       'value', jsonb_build_object('amount', n::text, 'unit', 'kg'))) ELSE '[]' END,
                uuidv7()
           FROM generate_series(1, 5000) n, unnest(ARRAY['Lot', 'Shelf']) p;
         CREATE INDEX my_lot ON morpholog.claims (({})) WHERE predicate_name = 'Lot';
         CREATE INDEX my_size ON morpholog.claims (({})) WHERE predicate_name = 'Lot';
         CREATE INDEX my_shelf ON morpholog.claims (({})) WHERE predicate_name = 'Shelf';
         ANALYZE morpholog.claims;",
        expression("lot", "lot"),
        expression("lot", "size"),
        expression("shelf", "lot"),
    )))
    .execute(&mut *tx)
    .await
    .unwrap();
    for (query, wanted) in [
        (
            "SELECT * FROM morpholog_views.lot WHERE lot = 'l77'",
            vec!["my_lot"],
        ),
        (
            "SELECT * FROM morpholog_views.lot WHERE size = 77",
            vec!["my_size"],
        ),
        (
            "SELECT * FROM morpholog_views.lot JOIN morpholog_views.shelf USING (lot) WHERE lot = 'l77'",
            vec!["my_lot", "my_shelf"],
        ),
    ] {
        let plan = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (COSTS OFF) {query}"
        )))
        .fetch_all(&mut *tx)
        .await
        .unwrap()
        .join("\n");
        assert!(
            wanted.iter().all(|index| plan.contains(index)) && !plan.contains("Seq Scan"),
            "{query}\n{plan}"
        );
        let found = sqlx::query(sqlx::AssertSqlSafe(query))
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(found.len(), 1, "{query}");
    }
    tx.rollback().await.unwrap();
}
