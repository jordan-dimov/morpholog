use crate::error::{PgError, classify, classify_checked_query};
use morpholog_core::{PreparedProgram, Subject};
use sqlx::{PgPool, Postgres, Transaction};

/// The transaction isolation levels the adapter opens. A closed enum, so
/// no caller can pick an arbitrary level.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TxIsolation {
    Serializable,
    SerializableReadOnlyDeferrable,
    RepeatableReadReadOnly,
}

impl TxIsolation {
    fn setting(self) -> &'static str {
        match self {
            TxIsolation::Serializable => "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            TxIsolation::SerializableReadOnlyDeferrable => {
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE"
            }
            TxIsolation::RepeatableReadReadOnly => {
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY"
            }
        }
    }
}

/// Keeps every predicate where it is until the transaction ends. It comes
/// before the snapshot, which the first query takes. Otherwise a move could
/// finish between the two, and the transaction would look for the claims
/// where they are now with a snapshot from before they were there, and find
/// none.
const KEEP_THE_PARTS: &str = "LOCK TABLE ONLY morpholog.claims IN ACCESS SHARE MODE";

/// Begin a transaction that may read or write claims.
pub(crate) async fn begin_isolated_tx(
    pool: &PgPool,
    isolation: TxIsolation,
) -> Result<Transaction<'_, Postgres>, PgError> {
    let mut tx = begin_record_tx(pool, isolation).await?;
    sqlx::raw_sql(KEEP_THE_PARTS)
        .execute(&mut *tx)
        .await
        .map_err(classify)?;
    Ok(tx)
}

/// Begin a transaction that reads the record and no claim, so that a long
/// export holds up no move.
pub(crate) async fn begin_record_tx(
    pool: &PgPool,
    isolation: TxIsolation,
) -> Result<Transaction<'_, Postgres>, PgError> {
    let mut tx = pool.begin().await.map_err(classify)?;
    sqlx::raw_sql(isolation.setting())
        .execute(&mut *tx)
        .await
        .map_err(classify)?;
    Ok(tx)
}

/// Begin the proposal transaction, resolve the connection's
/// authenticated identity, and settle whether that identity may
/// propose as this actor - before anything is loaded or evaluated.
///
/// The programme must be one the database has checked against its claims:
/// a rule that reads a claim's fields as they were not written answers
/// wrongly, and a refusal would be as wrong as a commit. One that has not
/// committed here is checked now, in this transaction and after the actor,
/// so a proposal that is refused leaves no trace of the check.
///
/// Every durable proposal path goes through here, traced or not, so the
/// policy check cannot be skipped by asking for a trace.
///
/// `session_user` is the role PostgreSQL authenticated at login. `SET ROLE`
/// cannot change it, so a caller cannot shed or borrow an identity. A
/// superuser still can, via `SET SESSION AUTHORIZATION`; that is accepted,
/// like a superuser writing audit rows directly.
///
/// The role is returned with the transaction for the audit row, so the
/// identity checked and the identity recorded are the same read.
///
/// So is the decision time: the transaction's start, which the audit
/// row's `committed_at` defaults to. It is fixed at `BEGIN`, before this
/// statement takes the snapshot, so a transaction that waits between
/// the two is decided as of its start against a later state.
pub(crate) async fn begin_authorised_proposal_tx<'a>(
    pool: &'a PgPool,
    prepared: &PreparedProgram,
    actor: &Subject,
) -> Result<(Transaction<'a, Postgres>, LoginRole, jiff::Timestamp), PgError> {
    let mut tx = pool.begin().await.map_err(classify)?;
    // One round trip. JIT is off for the whole proposal: a check's
    // correlated subqueries push its estimated cost past the threshold,
    // and compiling then costs over 100ms for a sub-millisecond plan.
    // Parallel workers are off too: PostgreSQL offers one for every part of
    // a partitioned table however small, and starting it costs about 4ms.
    // The lock is before the snapshot: see `KEEP_THE_PARTS`.
    sqlx::raw_sql(
        "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; SET LOCAL jit = off;
         SET LOCAL max_parallel_workers_per_gather = 0;
         LOCK TABLE ONLY morpholog.claims IN ACCESS SHARE MODE",
    )
    .execute(&mut *tx)
    .await
    .map_err(classify)?;
    // Name and OID in one statement. If the session's role was dropped,
    // or dropped and created again, `session_user` itself errors, so a
    // session never records its successor's OID.
    let row = sqlx::query!(
        r#"SELECT session_user AS "name!",
                  (SELECT oid FROM pg_roles WHERE rolname = session_user) AS oid,
                  transaction_timestamp() AS "decided_at!",
                  EXISTS (SELECT 1 FROM morpholog.program_fit f
                           WHERE f.model_hash = $1) AS "fitted!""#,
        prepared.model_hash(),
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(classify_checked_query)?;
    let Some(oid) = row.oid else {
        return Err(PgError::InvalidState(format!(
            "the login role `{}` has no entry in pg_roles",
            row.name
        )));
    };
    let login = LoginRole {
        name: row.name,
        oid: oid.0,
    };
    crate::actor_policy::authorise(&mut tx, actor, &login.name).await?;
    if !row.fitted {
        crate::fit::fit_program(&mut tx, prepared).await?;
    }
    Ok((tx, login, row.decided_at.into()))
}

/// The role PostgreSQL authenticated the pool's connection as: the name
/// every proposal through it is attested by. A caller that chose a login
/// for the connection checks it here rather than trusting the URL.
pub async fn session_login(pool: &PgPool) -> Result<String, PgError> {
    let row = sqlx::query!(r#"SELECT session_user AS "name!""#)
        .fetch_one(pool)
        .await
        .map_err(classify_checked_query)?;
    Ok(row.name)
}

/// The role that asserted a proposal's actor: its name, which the actor
/// policy grants by, and its OID, which tells one incarnation of the name
/// from another.
#[derive(Debug, Clone)]
pub(crate) struct LoginRole {
    pub(crate) name: String,
    pub(crate) oid: u32,
}
