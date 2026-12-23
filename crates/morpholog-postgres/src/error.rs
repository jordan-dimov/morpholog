use jiff::Timestamp;
use morpholog_core::{EvalError, Subject, TransformationName};
use uuid::Uuid;
/// Errors returned by the PostgreSQL adapter.
///
/// A business rejection is **not** an error; it is returned as
/// [`crate::PgProposalOutcome::Rejected`].
///
/// On the proposal path (`propose_against_pg` and its traced twin), every
/// variant except [`PgError::CommitOutcomeUnknown`] means the proposal did
/// not commit: it was rolled back or never reached COMMIT. Other commit
/// sites in this crate make no such promise.
#[derive(thiserror::Error, Debug)]
pub enum PgError {
    /// SQLSTATE 40001 from PostgreSQL SSI. The transaction should be
    /// retried by the caller.
    #[error("SERIALIZABLE retry needed (SQLSTATE 40001)")]
    SerializationFailure,
    /// SQLSTATE 40P01: PostgreSQL broke a lock cycle by aborting this
    /// transaction. It rolled back and nothing was recorded; the same
    /// request is safe to submit again, as after a serialization failure.
    /// Kept apart from it because the cause differs: lock order between
    /// transactions, not overlapping read and write sets.
    #[error("deadlock detected, retry needed (SQLSTATE 40P01)")]
    DeadlockDetected,
    /// Evaluation error from the in-memory kernel (e.g. unbound variable,
    /// type mismatch). Distinct from a business [`crate::PgProposalOutcome::Rejected`].
    #[error(transparent)]
    Kernel(#[from] EvalError),
    /// Any other database error (connection, schema mismatch, etc.). On
    /// the proposal path: the proposal was not committed.
    #[error(transparent)]
    Database(sqlx::Error),
    /// The proposal's COMMIT failed without a PostgreSQL error response.
    /// It may have taken effect: the connection may have dropped after the
    /// server made it durable. Read the record before re-submitting.
    #[error("the commit outcome is unknown: {0}")]
    CommitOutcomeUnknown(sqlx::Error),
    /// The proposal was rejected and rolled back, but the rejection could
    /// not be written to the operational log. The verdict stands; only its
    /// record is missing.
    #[error("the rejection was decided but could not be recorded: {0}")]
    RejectionLogFailure(Box<PgError>),
    /// JSON serialisation or deserialisation error at the codec boundary.
    #[error(transparent)]
    Encoding(#[from] serde_json::Error),
    /// Persistent state does not match expectations (e.g. a retraction
    /// matched zero rows when exactly one was expected).
    #[error("invalid persistent state: {0}")]
    InvalidState(String),
    /// A provisioning call named no programme, so it has nothing to
    /// reconcile and its report would name none.
    #[error("no programme was named; name every programme the database serves")]
    NoProgramNamed,
    /// Two programmes in one provisioning call share an identity. Index
    /// requirements are kept per identity, so one would replace the other's.
    #[error(
        "two programmes in this call are both named `{0}`; index requirements are kept per programme name, so name each programme once"
    )]
    ProgramNamedTwice(String),
    /// The database schema is older than this binary: a query named a
    /// column the table does not have.
    ///
    /// The checked queries are verified against `sql/schema.sql` at build
    /// time, so this means the database lacks this release's migrations.
    /// Its own variant because the raw error gives no remedy, and the
    /// failure can hide until the first refusal.
    #[error(
        "the database schema is behind this binary ({detail}). \
         Run `morpholog migrate` to bring it up to date - the migrations are \
         embedded in this binary, so nothing needs fetching, and \
         `morpholog init` deliberately never migrates. Every query here is \
         checked against the schema at build time, so a missing column means \
         the database is out of date, not the query."
    )]
    SchemaBehind { detail: String },
    /// The database records a migration this binary does not carry: it was
    /// migrated by a newer Morpholog, so this build cannot tell whether the
    /// schema is still what it expects. Refused up front: a newer schema
    /// can accept an older binary's writes and leave them incomplete.
    #[error(
        "this binary (migration {binary}) is older than the database (migration {recorded}); \
         run the Morpholog the database was migrated by, or newer, rather than migrating the database"
    )]
    SchemaAhead { recorded: i32, binary: i32 },
    /// A brief ACCESS EXCLUSIVE lock a migration step needs could not be
    /// taken within its bounded attempts: a long-running statement holds
    /// the table. Nothing was changed; rerun when it has finished.
    #[error(
        "could not take the lock for `{statement}` in {attempts} attempt(s): a long-running \
         statement holds the table. Nothing was changed; rerun `morpholog migrate` when it \
         has finished"
    )]
    LockNotAcquired { statement: String, attempts: u32 },
    /// Another `morpholog migrate` holds this database's migration lock.
    #[error(
        "another `morpholog migrate` is running on this database; wait for it to finish, \
         then rerun"
    )]
    MigrationRunning,
    /// A preparation step found an object under a name it owns with
    /// another shape: someone else's column, constraint or index. The
    /// step refuses rather than change it; preparation stopped there.
    #[error(
        "migration 27 needs {object} as `{expected}` but the database has `{found}`; \
         preparation stopped before it. Drop or rename that object, then rerun \
         `morpholog migrate`"
    )]
    ObjectDiffers {
        object: String,
        expected: String,
        found: String,
    },
    /// The cutover of migration 27 would rest on a fact this login cannot
    /// establish, or would write a record the database cannot hold. Each
    /// reason names its remedy.
    #[error("the migration cannot activate the canonical order yet: {}", reasons.join("; "))]
    CutoverRefused { reasons: Vec<String> },
    /// This release removes the stored copies of derived claims, and
    /// something in the database still reads them.
    #[error(
        "nothing was migrated: this release removes the `morpholog_read` tables, and something \
         here still reads them; {detail}"
    )]
    DerivedCacheRead { detail: String },
    /// A ledger would be dropped or made beside the stored copies of
    /// derived claims an older release left, and a view over them would go
    /// on showing the old ledger's figures.
    #[error(
        "nothing was dropped or made: this database still holds the `morpholog_read` tables of \
         an older release, and a view over them would go on showing the old ledger's figures. \
         Save the definition and the grants of each view that is your own, then run: {removal}"
    )]
    DerivedCacheLeft { removal: String },
    /// Views over the stored copies read each other in a circle, and one of
    /// the views is materialised, so no order of statements surely drops
    /// them all.
    #[error(
        "nothing was changed: some of the views that read the `morpholog_read` tables read each \
         other in a circle, so there is no sure order to drop them in. Save the definition and \
         the grants of each view that is your own, drop them by hand, then run this again: {views}"
    )]
    DerivedCacheCircle { views: String },
    /// The database does not record the baseline migration, v0.0.14's
    /// head: an older release made it, and this binary carries nothing
    /// that brings it forward.
    #[error(
        "this database does not record migration {baseline}, the baseline this binary \
         starts from ({}); upgrade it with a v{} binary (`morpholog migrate`) first, \
         then run this one",
        match recorded { Some(v) => format!("its newest recorded migration is {v}"), None => "it records no migration".to_string() },
        crate::migrations::BASELINE_RELEASE
    )]
    SchemaBelowBaseline {
        recorded: Option<i32>,
        baseline: i32,
    },
    /// The database has no `morpholog` schema: `init` never ran on it.
    #[error(
        "this database has no `morpholog` schema. Run `morpholog init` to provision it - \
         a fresh database is created at the head and needs no migrations."
    )]
    SchemaMissing,
    /// The migration record holds a version past the baseline but not the
    /// baseline itself, which no release writes: it was changed outside
    /// `morpholog migrate`.
    #[error(
        "this database records migration {newest} but not migration {baseline}, which \
         every release since v{} records; its migration record was changed outside \
         `morpholog migrate`, and no release can be trusted to migrate it",
        crate::migrations::BASELINE_RELEASE
    )]
    MigrationRecordAltered { newest: i32, baseline: i32 },
    /// A supplied `transition_id` does not name an existing audit row.
    /// Every unknown id is refused, including one that sorts between known
    /// ids.
    #[error("transition_id {0} not found in morpholog.audit")]
    TransitionNotFound(Uuid),
    /// A transition used as a boundary (a resume cursor or an as-of
    /// target) while a transaction ordered before it is still open. Rows
    /// may still appear below it, so it names no fixed prefix yet. Retry
    /// once that transaction finishes.
    #[error(
        "transition {0} is not settled: a transaction ordered before it is still open; \
         retry when it finishes"
    )]
    TransitionNotSettled(Uuid),
    /// An as-of target that is a chunk of the activation baseline. The
    /// activation is one event, so no state after one chunk ever existed;
    /// its record is the coordinate.
    #[error(
        "transition {chunk} is a chunk of the activation baseline, not a transition; for the \
         state as of the activation use its record, {record}"
    )]
    BaselineChunk { chunk: Uuid, record: Uuid },
    /// A transition selected for disclosure, or one a checkpoint must
    /// cover, is not in the prefix the checkpoint commits to. It may exist
    /// after the checkpoint, so [`PgError::TransitionNotFound`] would be
    /// wrong. Remedy: checkpoint again after the prefix advances, or
    /// select from an earlier checkpoint's contents.
    #[error(
        "transition {id} is not in the prefix the covering checkpoint \
         (tree_size {tree_size}) commits to"
    )]
    TransitionNotCovered { id: Uuid, tree_size: i64 },
    /// A transformation emitted the same intent (same name and args) more
    /// than once, so two outbox rows collided on the idempotency key
    /// (SQLSTATE 23505). The whole transformation rolls back. A modelling
    /// bug, not a transient condition.
    #[error(
        "transformation emitted a duplicate intent (same name and args); \
         outbox idempotency keys collided"
    )]
    DuplicateIntent,
    /// An `--as-of` timestamp earlier than every transition's place in the
    /// audit order, so there is no state to reconstruct. Distinct from
    /// [`PgError::TransitionNotFound`]: the remedy is a later instant, not a
    /// corrected id.
    #[error("no transition placed in the audit order at or before {0}")]
    NoTransitionAtOrBefore(Timestamp),
    /// An as-of instant whose answer is not final: a transaction that
    /// could take a place at or before it is still open, or the instant
    /// has not passed. The remedy is to retry, or to name a transition.
    #[error(
        "the state as of {0} is not settled: a transaction that may be ordered at or before it \
         is still open, or the instant has not passed; retry, or give a transition id"
    )]
    InstantNotSettled(Timestamp),
    /// A programme declares one of the reserved actor-policy
    /// predicates in a shape the runtime does not match.
    ///
    /// Refused, not ignored: an unrecognised declaration never arms, so a
    /// restriction the author believes is in force would protect nothing.
    /// `morpholog check` reports it too, but callers need not run `check`.
    #[error("actor-assertion policy declaration is unusable: {}", findings.join("; "))]
    ActorPolicyDeclaration { findings: Vec<String> },
    /// The programme reads the stored claims otherwise than they were
    /// written, or nothing says how they were written. Nothing was
    /// evaluated: its rules would miss claims or read one field as another.
    #[error("programme `{program}` does not fit the claims this database holds, so its rules \
             would miss or misread them; nothing was decided: {}",
            misfits.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    ProgramDoesNotFit {
        program: String,
        misfits: Vec<crate::Misfit>,
    },
    /// The connecting login role is not authorised to propose as the
    /// named actor: an `ActorAssertionRestricted` claim arms the actor
    /// and no `ActorAssertionAuthority` grants this role.
    ///
    /// Never a business rejection: this is someone claiming to be the
    /// actor, not the actor being refused. Nothing is evaluated or
    /// recorded, so a caller cannot manufacture a history of attempts by
    /// an actor they cannot speak for.
    #[error(
        "login role `{login_role}` is not authorised to propose as actor \
         `{actor}`; admit ActorAssertionAuthority({actor}, {login_role}) to \
         grant it"
    )]
    ActorAssertionUnauthorised { actor: Subject, login_role: String },
    /// A closed deployment's root actor, asserted by a login other than
    /// the root login it records. No claim grants the root; only the
    /// owner can change it.
    #[error(
        "actor `{actor}` is this deployment's root, which only its root login \
         may assert; login role `{login_role}` is not it, and no claim can grant it"
    )]
    RootActorUnauthorised { actor: Subject, login_role: String },
    /// A closed deployment's actor would hold more than one `ActorKind`,
    /// so the logins of either kind could assert it: the act, or the
    /// closing, is refused.
    #[error(
        "actor `{actor}` would hold {kinds} ActorKind claims on a closed deployment; \
         an actor has at most one kind"
    )]
    ActorKindAmbiguous { actor: Subject, kinds: i64 },
    /// On a closed deployment, an act changed identity policy without the
    /// authority to: only the root changes a policy claim, and a registrar
    /// enrols only an actor its own act mints.
    #[error(
        "actor `{actor}` may not {write} on this closed deployment: only its root \
         changes identity policy, and a registrar enrols only an actor the same act \
         mints with `new Subject()`"
    )]
    PolicyWriteUnauthorised { actor: Subject, write: String },
    /// The database has no `morpholog.deployment_identity` row, so it
    /// cannot say who may assert an actor; every proposal is refused
    /// rather than treated as open.
    #[error(
        "this database records no deployment identity row \
         (`morpholog.deployment_identity`), so no actor can be authorised; \
         the owner restores it closed with \
         `morpholog init --skip-if-exists --root-actor A --root-login L`"
    )]
    DeploymentIdentityMissing,
    /// `init --root-login` named a login the cluster does not have.
    #[error("no login role `{0}` on this cluster to be the deployment's root login")]
    RootLoginMissing(String),
    /// `init --root-login` named a role that cannot log in, so nobody
    /// could act as the root.
    #[error("role `{0}` cannot log in (NOLOGIN), so it cannot be the deployment's root login")]
    RootLoginCannotLogIn(String),
    /// The deployment is already closed under another root, which only
    /// the owner's SQL changes.
    #[error(
        "this deployment is already closed with root actor `{root_actor}` \
         asserted by `{root_login}`; the root is changed only by the owner, in SQL"
    )]
    DeploymentRootDiffers {
        root_actor: String,
        root_login: String,
    },
    /// A [`morpholog_core::Transition`] named a transformation the
    /// [`morpholog_core::PreparedProgram`] does not declare.
    #[error("no transformation named `{name}` in the programme")]
    UnknownTransformation { name: TransformationName },
    /// `export_pack` found no checkpoint to cover the requested prefix -
    /// the chain is empty, or no checkpoint exists at the requested size.
    #[error(
        "no checkpoint to export; run `audit checkpoint` first (or pass an existing --tree-size)"
    )]
    NoCheckpoint,
    /// A checkpoint commits to more audit rows than the log now holds under
    /// it, so no pack can be exported against it. The covered prefix is no
    /// longer all present.
    #[error(
        "checkpoint commits to {tree_size} audit rows but only {rows_present} are present; \
         the audit log under it is incomplete"
    )]
    AuditPrefixIncomplete { tree_size: i64, rows_present: i64 },
    /// `export_window` was given an anchor (`--from-anchor`) whose tree head
    /// does not match the stored checkpoint at its size. The anchor held
    /// outside is what is trusted, so export refuses.
    #[error(
        "the supplied anchor does not match the stored checkpoint at tree_size {tree_size}; \
         the stored start has diverged from the anchor you hold"
    )]
    AnchorDivergedFromStart { tree_size: i64 },
    /// No `AuditSigningKey` claim authorises the signing key as of the
    /// prefix being signed, and the resume horizon is withholding no
    /// committed rows. The key itself is the problem. Signing refuses
    /// rather than produce a checkpoint verification would judge
    /// `unauthorized_key`.
    #[error(
        "signing key is not authorised as AuditSigningKey({key_id}, {purpose}, \
         {public_key}) as of tree_size {tree_size}; propose an AuditSigningKey \
         admission for it, or sign with a key the ledger has authorised"
    )]
    SigningKeyUnauthorised {
        key_id: String,
        purpose: String,
        public_key: String,
        tree_size: i64,
    },
    /// The signing key is not authorised in the stable prefix, AND
    /// committed rows sit at or above the resume horizon, so a recent
    /// authorisation may not be visible yet. Distinct from
    /// [`PgError::SigningKeyUnauthorised`] because it may be transient: the
    /// horizon advances once lower orders are resolved. The count is a
    /// floor: in-flight transactions' rows cannot be seen to count.
    #[error(
        "signing key is not authorised as AuditSigningKey({key_id}, {purpose}, \
         {public_key}) as of tree_size {tree_size}, and \
         {committed_beyond_horizon} committed audit row(s) at or above the \
         resume horizon (order {horizon}) are outside this stable prefix; if \
         the key was authorised in one of those rows the condition is \
         transient - retry after the horizon advances (it is held back while \
         a transaction that drew a lower order stays open or prepared)"
    )]
    SigningKeyUnauthorisedAtTruncatedPrefix {
        key_id: String,
        purpose: String,
        public_key: String,
        tree_size: i64,
        committed_beyond_horizon: i64,
        horizon: u64,
    },
}
/// Is this SQLSTATE the SSI serialization-failure code (`40001`)? A pure
/// function so it can be tested without mocking `sqlx::DatabaseError`.
pub(crate) fn is_serialization_failure_code(code: Option<&str>) -> bool {
    code == Some("40001")
}
/// Is this SQLSTATE the PostgreSQL `deadlock_detected` code (`40P01`)?
pub(crate) fn is_deadlock_detected_code(code: Option<&str>) -> bool {
    code == Some("40P01")
}
/// Is this SQLSTATE the PostgreSQL `unique_violation` code (`23505`)?
pub(crate) fn is_unique_violation_code(code: Option<&str>) -> bool {
    code == Some("23505")
}
/// Is this SQLSTATE the PostgreSQL `undefined_column` code (`42703`)?
pub(crate) fn is_undefined_column_code(code: Option<&str>) -> bool {
    code == Some("42703")
}
/// Maps a `sqlx::Error` to a [`PgError`]: SQLSTATE 40001 is the retryable
/// [`PgError::SerializationFailure`] and 40P01 the retryable
/// [`PgError::DeadlockDetected`], a 23505 on the outbox idempotency key
/// is [`PgError::DuplicateIntent`], and everything else is
/// [`PgError::Database`].
pub(crate) fn classify(err: sqlx::Error) -> PgError {
    let db = err.as_database_error();
    let code = db.and_then(sqlx::error::DatabaseError::code);
    if is_serialization_failure_code(code.as_deref()) {
        return PgError::SerializationFailure;
    }
    if is_deadlock_detected_code(code.as_deref()) {
        return PgError::DeadlockDetected;
    }
    if is_unique_violation_code(code.as_deref())
        && db
            .and_then(|e| e.constraint())
            .is_some_and(|c| c.contains("idempotency_key"))
    {
        return PgError::DuplicateIntent;
    }
    PgError::Database(err)
}

/// Classify a failed proposal COMMIT. A PostgreSQL error response means
/// the server rolled back, so [`classify`] applies. Any other failure
/// (dropped connection, broken protocol, closed pool) has no server
/// verdict and the commit may have happened, so it is unknown. A false
/// "unknown" costs a read; a false "not committed" could duplicate a
/// business action.
pub(crate) fn classify_commit(err: sqlx::Error) -> PgError {
    match err {
        sqlx::Error::Database(_) => classify(err),
        other => PgError::CommitOutcomeUnknown(other),
    }
}

/// As [`classify`], plus: a missing column means the database is behind.
///
/// Only for `sqlx::query!` / `query_as!` / `query_scalar!` queries, which
/// are checked against `sql/schema.sql` at build time, so the database must
/// be the out-of-date side.
///
/// Raw or generated SQL uses [`classify`]: a typo in `schema.sql` would
/// otherwise tell an operator setting up a FRESH database to apply
/// migrations.
pub(crate) fn classify_checked_query(err: sqlx::Error) -> PgError {
    let code = err
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code);
    if is_undefined_column_code(code.as_deref()) {
        return PgError::SchemaBehind {
            detail: err
                .as_database_error()
                .map_or_else(|| err.to_string(), ToString::to_string),
        };
    }
    classify(err)
}
#[cfg(test)]
mod tests {
    use super::{
        classify_commit, is_deadlock_detected_code, is_serialization_failure_code,
        is_undefined_column_code,
    };
    use crate::PgError;
    use sqlx::error::DatabaseError;

    /// The commit boundary: a server error response is a known
    /// non-commit, a failure without one is unknown.
    #[test]
    fn a_commit_failure_without_a_server_verdict_is_unknown() {
        let dropped = sqlx::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset by peer",
        ));
        assert!(matches!(
            classify_commit(dropped),
            PgError::CommitOutcomeUnknown(sqlx::Error::Io(_))
        ));
        assert!(matches!(
            classify_commit(sqlx::Error::Protocol("half a message".into())),
            PgError::CommitOutcomeUnknown(_)
        ));
        assert!(matches!(
            classify_commit(sqlx::Error::PoolClosed),
            PgError::CommitOutcomeUnknown(_)
        ));
    }
    /// Pins `"40001"` so the retry contract cannot regress silently.
    #[test]
    fn sqlstate_40001_classified_as_serialization_failure() {
        assert!(is_serialization_failure_code(Some("40001")));
    }
    /// Negative cases: other SQLSTATEs and the absence of a code must not
    /// be treated as retryable serialization failures.
    #[test]
    fn other_sqlstates_are_not_serialization_failures() {
        assert!(!is_serialization_failure_code(None));
        assert!(!is_serialization_failure_code(Some("40000")));
        assert!(!is_serialization_failure_code(Some("23505"))); // unique_violation
        assert!(!is_serialization_failure_code(Some("40P01"))); // deadlock_detected
    }

    /// Pins `"40P01"` as the deadlock code, and only it: a deadlock is
    /// retryable but is never reported as a serialization failure.
    #[test]
    fn sqlstate_40p01_classified_as_deadlock_detected() {
        assert!(is_deadlock_detected_code(Some("40P01")));
        assert!(!is_deadlock_detected_code(None));
        assert!(!is_deadlock_detected_code(Some("40001")));
        assert!(!is_deadlock_detected_code(Some("40000")));
    }

    /// Pins `"42703"` so the upgrade diagnosis cannot regress silently.
    #[test]
    fn undefined_column_code_is_42703() {
        assert!(is_undefined_column_code(Some("42703")));
        assert!(!is_undefined_column_code(Some("42P01")));
        assert!(!is_undefined_column_code(None));
    }

    /// The two classifiers must disagree about a real `undefined_column`:
    /// only a build-checked query proves the database is behind.
    ///
    /// Skipped without a database.
    #[tokio::test]
    async fn raw_sql_is_not_diagnosed_as_a_stale_schema() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let url = crate::with_connection_defaults(&url);
        let pool = sqlx::PgPool::connect(&url).await.expect("connect");
        // A genuine 42703 that touches nothing: no DDL, no shared state.
        let err = sqlx::query("SELECT no_such_column FROM (SELECT 1) AS t")
            .execute(&pool)
            .await
            .expect_err("selecting an absent column must fail");
        assert_eq!(
            err.as_database_error()
                .and_then(DatabaseError::code)
                .as_deref(),
            Some("42703"),
            "the fixture must actually produce the code under test"
        );

        let raw = super::classify(err);
        assert!(
            matches!(raw, super::PgError::Database(_)),
            "raw SQL must not be diagnosed as a stale schema, got {raw:?}"
        );

        let err = sqlx::query("SELECT no_such_column FROM (SELECT 1) AS t")
            .execute(&pool)
            .await
            .expect_err("selecting an absent column must fail");
        let checked = super::classify_checked_query(err);
        assert!(
            matches!(checked, super::PgError::SchemaBehind { .. }),
            "a checked query's missing column IS a stale schema, got {checked:?}"
        );
    }
}
