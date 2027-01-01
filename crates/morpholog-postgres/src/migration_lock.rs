//! The locks `migrate` takes: one that lets a single runner in, and the
//! brief ones on the tables a migration drops.

use std::time::Duration;

use jiff::Timestamp;
use sqlx::PgPool;

use crate::error::{PgError, classify, classify_checked_query};

/// The advisory lock one runner holds while it migrates a database.
pub const MIGRATION_LOCK_KEY: i64 = 0x6d6f_7270_686f_6c6f;

/// How a brief ACCESS EXCLUSIVE lock is taken: with a short timeout and
/// bounded retries, so a request never queues behind a long-running
/// reader and holds every later reader with it.
#[derive(Debug, Clone)]
pub struct LockPolicy {
    pub timeout: Duration,
    pub attempts: u32,
    pub backoff: Duration,
    pub jitter: Duration,
    pub cap: Duration,
}

impl Default for LockPolicy {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(1),
            attempts: 10,
            backoff: Duration::from_millis(200),
            jitter: Duration::from_millis(300),
            cap: Duration::from_secs(5),
        }
    }
}

impl LockPolicy {
    pub(crate) fn delay(&self, attempt: u32) -> Duration {
        let base = self
            .backoff
            .saturating_mul(1 << attempt.min(16))
            .min(self.cap);
        let nanos = Timestamp::now().subsec_nanosecond().unsigned_abs();
        let jitter_ms = u64::from(nanos) % (self.jitter.as_millis().max(1) as u64);
        base + Duration::from_millis(jitter_ms)
    }
}

/// Run `sql` and roll it back, to learn whether it would succeed: each
/// attempt in its own transaction with `lock_timeout`, retried only when
/// that timeout fired (`55P03`); any other error stops the run.
pub(crate) async fn try_and_roll_back(
    pool: &PgPool,
    policy: &LockPolicy,
    sql: &str,
) -> Result<(), PgError> {
    for attempt in 0..policy.attempts {
        let mut tx = pool.begin().await.map_err(classify)?;
        let set = format!(
            "SET LOCAL lock_timeout = '{}ms'",
            policy.timeout.as_millis()
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(set))
            .execute(&mut *tx)
            .await
            .map_err(classify)?;
        match sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(&mut *tx)
            .await
        {
            Ok(_) => return tx.rollback().await.map_err(classify),
            Err(err) if lock_timed_out(&err) => {
                drop(tx);
                tokio::time::sleep(policy.delay(attempt)).await;
            }
            Err(err) => return Err(classify(err)),
        }
    }
    Err(PgError::LockNotAcquired {
        statement: first_line(sql),
        attempts: policy.attempts,
    })
}

pub(crate) fn lock_timed_out(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| code == "55P03")
}

fn first_line(sql: &str) -> String {
    sql.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("--"))
        .unwrap_or("")
        .to_string()
}

/// Take the migration lock without waiting. The connection holds it
/// until closed; a second runner is refused.
pub(crate) async fn take_migration_lock(pool: &PgPool) -> Result<sqlx::PgConnection, PgError> {
    let mut conn = pool.acquire().await.map_err(classify)?.detach();
    // `taken!`: pg_try_advisory_lock is never null.
    let taken = sqlx::query_scalar!(
        r#"SELECT pg_try_advisory_lock($1) AS "taken!""#,
        MIGRATION_LOCK_KEY
    )
    .fetch_one(&mut conn)
    .await
    .map_err(classify_checked_query)?;
    if taken {
        Ok(conn)
    } else {
        Err(PgError::MigrationRunning)
    }
}
