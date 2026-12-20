use crate::error::{PgError, classify, classify_checked_query};
use morpholog_core::{PreparedProgram, Subject};
use sqlx::{PgPool, Postgres, Transaction};

/// The transaction isolation levels the adapter opens. A closed enum, so
/// no caller can pick an arbitrary level.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TxIsolation {
    Serializable,
    SerializableReadOnlyDeferrable,
    RepeatableRead,
    RepeatableReadReadOnly,
}

impl TxIsolation {
    /// The full `SET TRANSACTION` statement, as a `'static` literal so
    /// per-transaction setup allocates nothing.
    fn set_statement(self) -> &'static str {
        match self {
            TxIsolation::Serializable => "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            TxIsolation::SerializableReadOnlyDeferrable => {
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE"
            }
            TxIsolation::RepeatableRead => "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
            TxIsolation::RepeatableReadReadOnly => {
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY"
            }
        }
    }
}

/// Begin a transaction at the given isolation level.
pub(crate) async fn begin_isolated_tx(
    pool: &PgPool,
    isolation: TxIsolation,
) -> Result<Transaction<'_, Postgres>, PgError> {
    let mut tx = pool.begin().await.map_err(classify)?;
    sqlx::query(isolation.set_statement())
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
/// wrongly, and a refusal would be as wrong as a commit. The first
/// proposal of a programme has it checked, in a transaction of its own.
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
    if let Some(begun) = begin_if_fitted(pool, prepared, actor).await? {
        return Ok(begun);
    }
    crate::fit::fit_program(pool, prepared).await?;
    // Retired again between the two: the caller retries, and is told why.
    begin_if_fitted(pool, prepared, actor)
        .await?
        .ok_or(PgError::SerializationFailure)
}

/// [`begin_authorised_proposal_tx`], or `None` when the database has not
/// checked the programme.
async fn begin_if_fitted<'a>(
    pool: &'a PgPool,
    prepared: &PreparedProgram,
    actor: &Subject,
) -> Result<Option<(Transaction<'a, Postgres>, LoginRole, jiff::Timestamp)>, PgError> {
    let mut tx = begin_isolated_tx(pool, TxIsolation::Serializable).await?;
    // Name and OID in one statement. If the session's role was dropped,
    // or dropped and created again, `session_user` itself errors, so a
    // session never records its successor's OID.
    let row = sqlx::query!(
        r#"SELECT session_user AS "name!",
                  (SELECT oid FROM pg_roles WHERE rolname = session_user) AS oid,
                  transaction_timestamp() AS "decided_at!",
                  EXISTS (SELECT 1 FROM morpholog.program_fit f
                           WHERE f.model_hash = $1 AND f.declares IS NOT NULL
                             AND f.retired_by IS NULL) AS "fitted!""#,
        prepared.model_hash(),
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(classify_checked_query)?;
    if !row.fitted {
        tx.rollback().await.map_err(classify)?;
        return Ok(None);
    }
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
    Ok(Some((tx, login, row.decided_at.into())))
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
