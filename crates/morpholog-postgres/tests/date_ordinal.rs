//! `morpholog.date_ordinal` is the coordinate the compiled checks order
//! civil dates by, so it must order every stored date as jiff does and
//! agree with the literal ordinal the compiler computes: the epoch and
//! its neighbours, both extremes, the leap rules, year zero and negative
//! years, plus a pseudo-random sweep of the whole range.

#![expect(
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use common::test_pool;
use jiff::ToSpan as _;
use jiff::civil::Date;
use serde_json::json;
use sqlx::PgPool;

async fn ordinal(pool: &PgPool, value: serde_json::Value) -> Result<Option<i32>, sqlx::Error> {
    sqlx::query_scalar::<_, Option<i32>>("SELECT morpholog.date_ordinal($1)")
        .bind(value)
        .fetch_one(pool)
        .await
}

fn tagged(d: Date) -> serde_json::Value {
    serde_json::to_value(morpholog_core::EvalValue::Date(d)).expect("serialises")
}

fn expected(d: Date) -> i32 {
    i32::from(d.year()) * 10000 + i32::from(d.month()) * 100 + i32::from(d.day())
}

const VECTORS: &[&str] = &[
    "1970-01-01",
    "1969-12-31",
    "2000-02-29",
    "2000-03-01",
    "1900-02-28",
    "1900-03-01",
    "2024-02-29",
    "1600-02-29",
    "-000004-02-29",
    "2026-12-31",
    "0000-01-01",
    "0000-02-29",
    "0000-12-31",
    "-000001-12-31",
    "-000001-01-01",
    "-000100-03-01",
    "-009999-01-01",
    "9999-12-31",
];

#[tokio::test]
async fn the_coordinate_orders_dates_as_jiff_does() {
    let pool = test_pool().await;
    let mut vectors: Vec<Date> = VECTORS
        .iter()
        .map(|s| s.parse().expect("vector parses"))
        .collect();
    vectors.push(Date::MIN);
    vectors.push(Date::MAX);
    let span_days = Date::MIN.until(Date::MAX).unwrap().get_days();
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    for _ in 0..500 {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let offset =
            i32::try_from((u64::from(span_days.unsigned_abs()) * (x >> 32)) >> 32).unwrap();
        vectors.push(
            Date::MIN
                .checked_add(offset.days())
                .expect("inside the range"),
        );
    }
    let mut previous: Option<(Date, i32)> = None;
    vectors.sort();
    for d in vectors {
        let got = ordinal(&pool, tagged(d))
            .await
            .unwrap_or_else(|e| panic!("{d}: {e}"))
            .unwrap_or_else(|| panic!("{d}: NULL for a date"));
        assert_eq!(got, expected(d), "{d}");
        if let Some((earlier, ordinal)) = previous
            && earlier < d
        {
            assert!(ordinal < got, "{earlier} before {d} but {ordinal} >= {got}");
        }
        previous = Some((d, got));
    }
}

#[tokio::test]
async fn another_tag_is_null_and_a_malformed_date_is_an_error() {
    let pool = test_pool().await;
    let subject = json!({"type": "subject", "value": "2026-01-01"});
    assert_eq!(ordinal(&pool, subject).await.unwrap(), None);
    let timestamp = json!({"type": "timestamp", "value": "2026-01-01T00:00:00Z"});
    assert_eq!(ordinal(&pool, timestamp).await.unwrap(), None);
    for bad in [
        json!({"type": "date", "value": "2026-1-1"}),
        json!({"type": "date", "value": "2026-01-01T00:00:00Z"}),
        json!({"type": "date", "value": 5}),
        json!({"type": "date", "value": "2026-02-30"}),
        json!({"type": "date", "value": "2025-02-29"}),
        json!({"type": "date", "value": "2026-13-01"}),
        json!({"type": "date", "value": "002026-01-01"}),
        json!({"type": "date", "value": "-0001-01-01"}),
        json!({"type": "date", "value": "-010000-01-01"}),
        json!({"type": "date", "value": "-000000-01-01"}),
    ] {
        let err = ordinal(&pool, bad.clone())
            .await
            .expect_err(&format!("{bad} must be refused"));
        assert!(
            err.to_string().contains("not a stored date"),
            "{bad}: {err}"
        );
    }
}

/// Migration 039 changes how fast the coordinate is read, never what it
/// is. v0.0.23's function, loaded beside the current one, gives the same
/// number or the same error for days 0 to 32 of months 0 to 13 in years
/// across the range, and for a date with other characters written into it.
/// Nothing of it outlives the transaction.
#[tokio::test]
async fn the_coordinate_is_the_one_v0_0_23_gave() {
    let pool = test_pool().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(concat!(
        "CREATE SCHEMA v0023;",
        include_str!("fixtures/date_ordinal_v0.0.23.sql"),
        r#"
        CREATE FUNCTION v0023.answer(old boolean, v jsonb) RETURNS text LANGUAGE plpgsql AS $$
        BEGIN
            RETURN CASE WHEN old THEN v0023.date_ordinal(v) ELSE morpholog.date_ordinal(v) END;
        EXCEPTION WHEN others THEN
            RETURN SQLSTATE || ' ' || SQLERRM;
        END $$;
        CREATE TEMP TABLE written ON COMMIT DROP AS
            SELECT 'grid' AS part, lpad(y::text, 4, '0') || '-' || lpad(m::text, 2, '0') || '-' || lpad(d::text, 2, '0') AS value
              FROM generate_series(0, 9999) y, generate_series(0, 13) m, generate_series(0, 32) d
             WHERE y % 101 = 0 OR y BETWEEN 1996 AND 2028
            UNION ALL
            SELECT 'text', overlay(day PLACING other FROM place FOR length)
              FROM unnest(ARRAY['2026-02-28', '2024-02-29', '-000004-02-29', '2026-12-31']) day,
                   unnest(ARRAY['', '-', '0', '9', ' ', 'a', '+', '.', E'\n', '--', '29', '31', '00', chr(1635), chr(65297)]) other,
                   generate_series(1, 14) place, generate_series(0, 3) length;
        "#
    ))
    .execute(&mut *tx)
    .await
    .expect("v0.0.23's function loads beside the current one");
    let differ: Vec<String> = sqlx::query_scalar(
        "SELECT v::text || ': ' || coalesce(v0023.answer(true, v), 'NULL') || ' | ' || coalesce(v0023.answer(false, v), 'NULL')
           FROM (SELECT jsonb_build_object('type', 'date', 'value', value) FROM written
                 UNION ALL SELECT jsonb_build_object('type', 'subject', 'value', value) FROM written WHERE part = 'text'
                 UNION ALL SELECT unnest(ARRAY['{\"type\": \"date\"}', '{\"type\": \"date\", \"value\": null}',
                     '{\"type\": \"date\", \"value\": 20260101}', '{\"type\": \"date\", \"value\": [\"2026-01-01\"]}',
                     '\"2026-01-01\"', '[]']::jsonb[])) q(v)
          WHERE v0023.answer(true, v) IS DISTINCT FROM v0023.answer(false, v) LIMIT 20",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    let (grid, refused): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE v0023.answer(false, jsonb_build_object('type', 'date', 'value', value)) LIKE 'P0001%')
           FROM written WHERE part = 'grid'",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert!(differ.is_empty(), "{differ:#?}");
    assert!(
        refused > 10_000 && grid - refused > 10_000,
        "{grid} written, {refused} refused"
    );
}

/// The migration replaces the body and nothing else: the function keeps
/// its identity, owner, grants, marker, and every property a plan or a
/// caller's rights depend on.
#[tokio::test]
async fn migration_039_changes_only_the_body() {
    let pool = test_pool().await;
    let mut tx = pool.begin().await.unwrap();
    let before = include_str!("fixtures/date_ordinal_v0.0.23.sql").replace(
        "CREATE FUNCTION v0023.",
        "CREATE OR REPLACE FUNCTION morpholog.",
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "{before} REVOKE EXECUTE ON FUNCTION morpholog.date_ordinal(jsonb) FROM PUBLIC;"
    )))
    .execute(&mut *tx)
    .await
    .unwrap();
    const FACTS: &str = "SELECT to_jsonb(p) - 'prosrc' || jsonb_build_object('oid', p.oid, 'marker', obj_description(p.oid, 'pg_proc')),
                prosrc FROM pg_proc p WHERE p.oid = 'morpholog.date_ordinal(jsonb)'::regprocedure";
    let (facts, body): (serde_json::Value, String) =
        sqlx::query_as(FACTS).fetch_one(&mut *tx).await.unwrap();
    assert!(
        !facts["proacl"].is_null(),
        "the grants were changed: {facts}"
    );
    sqlx::raw_sql(include_str!(
        "../sql/migrations/039_date_ordinal_quick_path.sql"
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    let (after, new_body): (serde_json::Value, String) =
        sqlx::query_as(FACTS).fetch_one(&mut *tx).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(after, facts);
    assert_ne!(new_body, body, "the body is replaced");
}
