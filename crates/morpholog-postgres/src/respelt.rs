//! Merging the claims a table held twice.
//!
//! Before migration 038 the table kept a claim by the text of its
//! arguments, so a figure written `1` and `1.0` made two rows of one claim
//! (#995). The new key can hold one. Which one the log decides: the
//! spelling held first, of those held now. So the log is replayed as the
//! table kept it, and a table that differs from it in any claim, spelling
//! or admitter is refused rather than repaired: something other than this
//! defect is wrong with it, and a merge would hide that.
//!
//! A table that holds no claim twice is left as it is, uncompared: to
//! check it against the log is the verifier's work, not the migration's.

use morpholog_core::ClaimInstance;
use sqlx::{Acquire as _, PgConnection, PgPool, Postgres, Transaction};

use crate::audit_pages::AuditPages;
use crate::claims::ClaimRead;
use crate::error::{PgError, classify, classify_checked_query};
use crate::history::{HistoryCheck, HistoryVerdict, RespeltClaim};
use crate::replay::Table;

/// What the pending merge would do to `pool`'s claims table, or why it
/// would refuse. Empty when the table holds no claim twice.
pub async fn claims_held_twice(pool: &PgPool) -> Result<Vec<RespeltClaim>, PgError> {
    let mut conn = pool.acquire().await.map_err(classify)?;
    let mut tx = conn.begin().await.map_err(classify)?;
    sqlx::raw_sql("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(classify)?;
    held_twice(&mut tx).await
}

/// Leave one row for each claim, the spelling the log held first, and say
/// what was merged. Holds the table against writers until `tx` ends.
pub(crate) async fn merge(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<Vec<RespeltClaim>, PgError> {
    sqlx::raw_sql("LOCK TABLE morpholog.claims IN ACCESS EXCLUSIVE MODE")
        .execute(&mut **tx)
        .await
        .map_err(classify)?;
    let merged = held_twice(tx).await?;
    for RespeltClaim { again, .. } in &merged {
        let gone = sqlx::query!(
            "DELETE FROM morpholog.claims WHERE predicate_name = $1 AND arguments = $2",
            again.claim.predicate.as_str(),
            serde_json::to_value(&again.claim.args)?,
        )
        .execute(&mut **tx)
        .await
        .map_err(classify_checked_query)?
        .rows_affected();
        if gone != 1 {
            return Err(unexplained(&format!("{gone} rows for one spelling")));
        }
    }
    Ok(merged)
}

async fn held_twice(conn: &mut PgConnection) -> Result<Vec<RespeltClaim>, PgError> {
    // `claim_key_v1` by its parts: the function arrives with the migration.
    let any = sqlx::query_scalar!(
        r#"SELECT EXISTS (
               SELECT FROM morpholog.claims
               GROUP BY predicate_name,
                        morpholog.claim_digest(morpholog.value_key_v1(
                            jsonb_build_object('type', 'collection', 'value', arguments)))
               HAVING count(*) > 1) AS "any!""#
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    if !any {
        return Ok(Vec::new());
    }

    let mut history = HistoryCheck::default();
    let mut pages = AuditPages::new(None);
    loop {
        let page = pages.next(&mut *conn).await?;
        if page.is_empty() {
            break;
        }
        for row in &page {
            history.push(row)?;
        }
    }
    let HistoryVerdict {
        table: log,
        conflicts,
        ..
    } = history.finish();
    if let Some(conflict) = conflicts.first() {
        return Err(unexplained(&format!(
            "transition {}: {}",
            conflict.transition_id, conflict.detail
        )));
    }

    let table = table(&mut *conn).await?;
    let odd = (table.lacking(&log).into_iter())
        .map(|row| ("the table", row))
        .chain(log.lacking(&table).into_iter().map(|row| ("the log", row)))
        .next();
    if let Some((side, ClaimRead { claim, asserted_in })) = odd {
        return Err(unexplained(&format!(
            "only {side} holds {} {} as admitted by {asserted_in}",
            claim.predicate,
            serde_json::to_string(&claim.args)?
        )));
    }

    let mut found: Vec<RespeltClaim> = log.respelt().collect();
    found.sort_by_cached_key(|r| serde_json::to_string(r).unwrap_or_default());
    Ok(found)
}

async fn table(conn: &mut PgConnection) -> Result<Table, PgError> {
    let rows = sqlx::query!("SELECT predicate_name, arguments, asserted_in FROM morpholog.claims")
        .fetch_all(conn)
        .await
        .map_err(classify_checked_query)?
        .into_iter()
        .map(|row| {
            let claim = ClaimInstance {
                predicate: row.predicate_name.into(),
                args: serde_json::from_value(row.arguments)?,
            };
            Ok((claim, row.asserted_in))
        })
        .collect::<Result<Vec<_>, PgError>>()?;
    Ok(Table::of(rows))
}

fn unexplained(what: &str) -> PgError {
    PgError::InvalidState(format!(
        "the claims table holds a claim twice, and cannot be merged because the table and the \
         log also differ in another way: {what}. Nothing was changed. `audit verify` of the \
         release that last wrote this database lists every difference"
    ))
}
