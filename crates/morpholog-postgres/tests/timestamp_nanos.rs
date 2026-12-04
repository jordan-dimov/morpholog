//! `morpholog.timestamp_nanos` is the coordinate the compiled checks order
//! instants by, so it must agree with jiff's nanosecond count on every
//! stored timestamp: the epoch and its neighbours, both extremes, the leap
//! rules, every fraction width the codec trims to, year zero and negative
//! years, plus a pseudo-random sweep of the whole range.

#![expect(
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use common::test_pool;
use jiff::Timestamp;
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::PgPool;

async fn nanos(pool: &PgPool, value: serde_json::Value) -> Result<Option<Decimal>, sqlx::Error> {
    sqlx::query_scalar::<_, Option<Decimal>>("SELECT morpholog.timestamp_nanos($1)")
        .bind(value)
        .fetch_one(pool)
        .await
}

fn tagged(t: Timestamp) -> serde_json::Value {
    serde_json::to_value(morpholog_core::EvalValue::Timestamp(t)).expect("serialises")
}

const VECTORS: &[&str] = &[
    "1970-01-01T00:00:00Z",
    "1970-01-01T00:00:00.000000001Z",
    "1969-12-31T23:59:59.999999999Z",
    "1969-12-31T23:59:59Z",
    "2000-02-29T00:00:00Z",
    "2000-03-01T00:00:00Z",
    "1900-02-28T23:59:59Z",
    "1900-03-01T00:00:00Z",
    "2100-02-28T12:00:00Z",
    "2024-02-29T23:59:59.999999999Z",
    "1600-02-29T00:00:00Z",
    "2400-02-29T00:00:00Z",
    "-000004-02-29T00:00:00Z",
    "2026-01-01T12:00:00.5Z",
    "2026-01-01T12:00:00.123Z",
    "2026-01-01T12:00:00.123456Z",
    "2026-01-01T12:00:00.123456789Z",
    "2026-12-31T23:59:59Z",
    "0000-01-01T00:00:00Z",
    "0000-02-29T00:00:00Z",
    "0000-12-31T23:59:59.999999999Z",
    "-000001-12-31T23:59:59Z",
    "-000100-03-01T00:00:00Z",
    "-004713-11-24T00:00:00Z",
    "-009999-01-02T01:59:59Z",
    "9999-12-30T22:00:00.999999999Z",
];

#[tokio::test]
async fn the_coordinate_is_jiffs_nanosecond_count() {
    let pool = test_pool().await;
    let mut vectors: Vec<Timestamp> = VECTORS
        .iter()
        .map(|s| s.parse().expect("vector parses"))
        .collect();
    vectors.push(Timestamp::MIN);
    vectors.push(Timestamp::MAX);
    // A linear congruential sweep over the whole range, seeded so a
    // failure names a reproducible instant.
    let span = (Timestamp::MAX.as_nanosecond() - Timestamp::MIN.as_nanosecond()).unsigned_abs();
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    for _ in 0..500 {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        // The top 32 bits of x as a fraction of the span; the product
        // stays inside u128.
        let offset = (span * u128::from(x >> 32)) >> 32;
        let nanos = Timestamp::MIN.as_nanosecond() + i128::try_from(offset).unwrap();
        vectors.push(Timestamp::from_nanosecond(nanos).expect("inside the range"));
    }
    for t in vectors {
        let got = nanos(&pool, tagged(t))
            .await
            .unwrap_or_else(|e| panic!("{t}: {e}"))
            .unwrap_or_else(|| panic!("{t}: NULL for a timestamp"));
        let expected: Decimal = t.as_nanosecond().to_string().parse().unwrap();
        assert_eq!(got, expected, "{t}");
    }
}

#[tokio::test]
async fn another_tag_is_null_and_a_malformed_timestamp_is_an_error() {
    let pool = test_pool().await;
    // A subject whose text would parse as a timestamp is still a subject.
    let subject = json!({"type": "subject", "value": "2026-01-01T00:00:00Z"});
    assert_eq!(nanos(&pool, subject).await.unwrap(), None);
    let date = json!({"type": "date", "value": "2026-01-01"});
    assert_eq!(nanos(&pool, date).await.unwrap(), None);
    for bad in [
        json!({"type": "timestamp", "value": "2026-01-01T00:00:00+02:00"}),
        json!({"type": "timestamp", "value": "2026-01-01 00:00:00Z"}),
        json!({"type": "timestamp", "value": "2026-01-01T00:00:00.1234567890Z"}),
        json!({"type": "timestamp", "value": 5}),
        // Shaped like the codec's text, but no such instant exists, or
        // the codec would never spell it so.
        json!({"type": "timestamp", "value": "2026-02-30T00:00:00Z"}),
        json!({"type": "timestamp", "value": "2025-02-29T00:00:00Z"}),
        json!({"type": "timestamp", "value": "2026-13-01T00:00:00Z"}),
        json!({"type": "timestamp", "value": "2026-01-01T24:00:00Z"}),
        json!({"type": "timestamp", "value": "2026-01-01T25:00:00Z"}),
        json!({"type": "timestamp", "value": "2026-01-01T00:60:00Z"}),
        json!({"type": "timestamp", "value": "2026-01-01T00:00:60Z"}),
        json!({"type": "timestamp", "value": "2016-12-31T23:59:60Z"}),
        json!({"type": "timestamp", "value": "002026-01-01T00:00:00Z"}),
        json!({"type": "timestamp", "value": "-0001-01-01T00:00:00Z"}),
        json!({"type": "timestamp", "value": "-010000-01-01T00:00:00Z"}),
        json!({"type": "timestamp", "value": "-000000-01-01T00:00:00Z"}),
    ] {
        let err = nanos(&pool, bad.clone())
            .await
            .expect_err(&format!("{bad} must be refused"));
        assert!(
            err.to_string().contains("not a stored timestamp"),
            "{bad}: {err}"
        );
    }
}

/// Each month's last day is an instant and the day after it is not, whatever the
/// session's date settings.
#[tokio::test]
async fn a_month_ends_where_the_calendar_ends_it() {
    let mut conn = test_pool().await.acquire().await.unwrap().detach();
    sqlx::raw_sql("SET datestyle = 'German'; SET timezone = 'Pacific/Auckland'")
        .execute(&mut conn)
        .await
        .unwrap();
    for year in [-9999, -400, -100, -1, 0, 1900, 2000, 2023, 2024, 9998] {
        for month in 1..=12 {
            let last = jiff::civil::date(year, month, 1).last_of_month();
            let t = last
                .at(23, 59, 59, 999_999_999)
                .to_zoned(jiff::tz::TimeZone::UTC)
                .unwrap()
                .timestamp();
            let stored = tagged(t);
            let got: Decimal = sqlx::query_scalar("SELECT morpholog.timestamp_nanos($1)")
                .bind(&stored)
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(
                got,
                Decimal::from_i128_with_scale(t.as_nanosecond(), 0),
                "{t}"
            );

            let day = last.day();
            let next = stored["value"]
                .as_str()
                .unwrap()
                .replace(&format!("-{day:02}T"), &format!("-{:02}T", day + 1));
            let err = sqlx::query_scalar::<_, Decimal>("SELECT morpholog.timestamp_nanos($1)")
                .bind(json!({"type": "timestamp", "value": next}))
                .fetch_one(&mut conn)
                .await
                .expect_err(&next);
            assert!(err.to_string().contains("not a stored timestamp"), "{err}");
        }
    }
}
