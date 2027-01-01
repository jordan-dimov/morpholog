//! Shared test helpers for the morpholog-postgres integration tests.
//!
//! Sync helpers come from `morpholog-test-support`, re-exported below.
//! The async PostgreSQL wrappers live here: in test-support they would
//! create a dependency cycle and pull tokio and sqlx into every user.

#![allow(
    dead_code,
    unused_imports,
    reason = "each test binary uses a different subset of these helpers"
)]
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

pub(crate) mod routes;

use morpholog_core::{
    ClaimInstance, EvalValue, PreparedProgram, Program, Subject, Transformation, Transition,
};
use morpholog_postgres::{
    PgError, PgPool, PgProgram, PgProposalOutcome, PgTracedOutcome, Proposal, propose_against_pg,
    propose_against_pg_with_trace,
};
use uuid::Uuid;

/// Insert claims straight into the table, as a pre-state for a test.
/// They carry the nil transition id, which marks them as fixture rows.
pub(crate) async fn seed_claims(pool: &PgPool, claims: &[ClaimInstance]) {
    for claim in claims {
        sqlx::query(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             VALUES ($1, $2, $3)",
        )
        .bind(claim.predicate.as_str())
        .bind(serde_json::to_value(&claim.args).unwrap())
        .bind(Uuid::nil())
        .execute(pool)
        .await
        .unwrap();
    }
    morpholog_postgres::testing::accept_seeded_claims(pool)
        .await
        .unwrap();
}

/// What puts the claims back in one table, as migration 045 left them.
pub(crate) const UNDO_46: &str =
    "ALTER TABLE morpholog.claims DETACH PARTITION morpholog.claims_shared;
    DROP TABLE morpholog.claims;
    ALTER TABLE morpholog.claims_shared RENAME TO claims;
    ALTER TABLE morpholog.index_requirement DROP COLUMN predicate_name;
    DELETE FROM morpholog.schema_migrations WHERE version = 46;";

/// Takes away what migrations 42 and 45 add, for a test that winds a
/// database back past them and migrates again.
pub(crate) const UNDO_42_ON: &str = "DROP MATERIALIZED VIEW morpholog.audit_order_generation;
    ALTER TABLE morpholog.audit_order_txn DROP COLUMN generation,
        ADD CONSTRAINT audit_order_txn_pkey PRIMARY KEY (xid);
    DROP TRIGGER audit_program_fits ON morpholog.audit;
    DROP FUNCTION morpholog.audit_program_fits(), morpholog.program_misfits(text, jsonb),
        morpholog.fit_program(text, jsonb),
        morpholog.declare_fields(jsonb, text[], text), morpholog.compare_fields(jsonb, text[]);
    DROP TABLE morpholog.program_fit, morpholog.claim_fields;";

/// Connect to the integration-test database named by `DATABASE_URL`.
/// These suites share one schema and TRUNCATE it on entry, so point
/// `DATABASE_URL` at a disposable database (`postgres:///morpholog_dev`).
pub(crate) async fn test_pool() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect(
        "DATABASE_URL must be set for morpholog-postgres integration tests \
         (e.g. postgres:///morpholog_dev)",
    );
    let url = morpholog_postgres::with_connection_defaults(&url);
    PgPool::connect(&url)
        .await
        .expect("failed to connect to PostgreSQL test database")
}

/// Truncate the governed `morpholog.*` tables - the default reset every
/// integration test runs on entry.
///
/// First waits for other open transactions to end. A previous test's
/// pool closes asynchronously, and a transaction still open lowers the
/// audit watermark, so this test's checkpoints could cover none of its
/// own rows.
pub(crate) async fn reset_db(pool: &PgPool) {
    drain_open_transactions(pool).await;
    morpholog_postgres::testing::reset_database(pool)
        .await
        .expect("failed to truncate test DB");
}

/// Unwrap a committed outcome's transition id, panicking on rejection -
/// the common shape for tests that set up state they expect to commit.
pub(crate) fn expect_committed(outcome: PgProposalOutcome) -> Uuid {
    match outcome {
        PgProposalOutcome::Committed { transition_id, .. } => transition_id,
        PgProposalOutcome::Rejected { reason, .. } => {
            panic!("expected Committed; got Rejected({reason})")
        }
    }
}

pub(crate) use morpholog_test_support::{
    bool_, claim_instance, coll, date, dec, dec_str, has_claim, intent_instance, role, subj,
    test_actor, test_transition, ts,
};

/// Refused by the invariant or the named gate `rule`.
pub(crate) fn refused_by(outcome: &PgProposalOutcome, rule: &str) {
    match outcome {
        PgProposalOutcome::Rejected { rule: Some(r), .. } => assert_eq!(r, rule),
        other => panic!("expected a refusal by `{rule}`, got {other:?}"),
    }
}

/// Prepare a test programme and bind it to PostgreSQL, on
/// whatever route it is eligible for.
pub(crate) fn pg_program(program: Program) -> PgProgram {
    PgProgram::new(PreparedProgram::new(program).expect("test programme is valid"))
}

/// Wrap a kernel transition in a gateway-attested proposal - the shape
/// the durable commit paths accept.
pub(crate) fn attested(transition: &Transition) -> Proposal {
    Proposal::gateway(transition)
}

/// Propose `transformation` with `args` as `test_actor()`.
pub(crate) async fn propose_pg_with_test_actor(
    pool: &PgPool,
    pg: &PgProgram,
    transformation: &Transformation,
    args: Vec<EvalValue>,
) -> Result<PgProposalOutcome, PgError> {
    let transition = test_transition(transformation, args);
    propose_against_pg(pool, pg, &attested(&transition)).await
}

/// Admit an `AuditSigningKey(key_id, purpose, public_key)` claim, so a
/// checkpoint signed with that key verifies as authorised.
pub(crate) async fn authorize_signing_key(
    pool: &PgPool,
    key_id: &str,
    purpose: &str,
    public_key: &str,
) {
    use morpholog_core::ir_builder::{assert_, params, predicate, program, transformation, var};
    let t = transformation(
        "authorize_signing_key",
        params(&["key_id", "purpose", "public_key"]),
        vec![assert_(
            "AuditSigningKey",
            vec![var("key_id"), var("purpose"), var("public_key")],
        )],
    );
    let prog = program("key_governance")
        .predicates(vec![
            predicate("AuditSigningKey")
                .subject("key_id")
                .subject("purpose")
                .subject("public_key")
                .build(),
        ])
        .transformations(vec![t.clone()])
        .build();
    let outcome = propose_pg_with_test_actor(
        pool,
        &pg_program(prog),
        &t,
        vec![subj(key_id), subj(purpose), subj(public_key)],
    )
    .await
    .unwrap();
    expect_committed(outcome);
}

/// Retract an `AuditSigningKey(...)` claim, revoking the key.
pub(crate) async fn retract_signing_key(
    pool: &PgPool,
    key_id: &str,
    purpose: &str,
    public_key: &str,
) {
    use morpholog_core::ir_builder::{params, predicate, program, retract, transformation, var};
    let t = transformation(
        "retract_signing_key",
        params(&["key_id", "purpose", "public_key"]),
        vec![retract(
            "AuditSigningKey",
            vec![var("key_id"), var("purpose"), var("public_key")],
        )],
    );
    let prog = program("key_governance")
        .predicates(vec![
            predicate("AuditSigningKey")
                .subject("key_id")
                .subject("purpose")
                .subject("public_key")
                .build(),
        ])
        .transformations(vec![t.clone()])
        .build();
    let outcome = propose_pg_with_test_actor(
        pool,
        &pg_program(prog),
        &t,
        vec![subj(key_id), subj(purpose), subj(public_key)],
    )
    .await
    .unwrap();
    expect_committed(outcome);
}

/// `propose_pg_with_test_actor` plus structured trace.
pub(crate) async fn propose_pg_with_trace_using_test_actor(
    pool: &PgPool,
    pg: &PgProgram,
    transformation: &Transformation,
    args: Vec<EvalValue>,
) -> Result<PgTracedOutcome, PgError> {
    let transition = test_transition(transformation, args);
    propose_against_pg_with_trace(pool, pg, &attested(&transition)).await
}

/// Propose as an explicit actor.
pub(crate) async fn propose_pg_as(
    pool: &PgPool,
    pg: &PgProgram,
    transformation: &Transformation,
    args: Vec<EvalValue>,
    actor: impl Into<Subject>,
) -> Result<PgProposalOutcome, PgError> {
    let transition = Transition {
        transformation_name: transformation.name.clone(),
        args,
        actor: actor.into(),
        decided_at: None,
    };
    propose_against_pg(pool, pg, &attested(&transition)).await
}

/// Commit one balanced double-entry-ledger posting and return its
/// transition id.
pub(crate) async fn commit_entry(pool: &PgPool, id: &str) -> Uuid {
    let pg = pg_program(morpholog_examples::double_entry_ledger::program());
    let t = morpholog_examples::double_entry_ledger::post_simple_entry();
    let outcome = propose_pg_with_test_actor(pool, &pg, &t, ledger_args(id))
        .await
        .unwrap();
    expect_committed(outcome)
}

/// A balanced ledger posting's arguments, keyed by `id` so each is its own
/// entry and pair of accounts.
pub(crate) fn ledger_args(id: &str) -> Vec<EvalValue> {
    vec![
        morpholog_test_support::subj(id),
        morpholog_test_support::date("2026-05-17"),
        morpholog_test_support::subj(&format!("cash_{id}")),
        morpholog_test_support::subj(&format!("rev_{id}")),
        morpholog_test_support::dec(100),
    ]
}

/// Wait (bounded) for other sessions' open transactions to end. A
/// leftover from a prior test lowers the audit watermark, so a checkpoint
/// or tail taken now could cover none of this test's rows.
///
/// On timeout this panics, listing the offending sessions. Carrying on
/// would fail later with a misleading symptom instead.
pub(crate) async fn drain_open_transactions(pool: &PgPool) {
    for _ in 0..300 {
        let open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database()
               AND pid != pg_backend_pid()
               AND xact_start IS NOT NULL
               AND backend_type IS DISTINCT FROM 'autovacuum worker'",
        )
        .fetch_one(pool)
        .await
        .expect("failed to count open transactions");
        if open == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let census: Vec<(i32, String, String)> = sqlx::query_as(
        "SELECT pid, coalesce(state, '?'),
                left(coalesce(query, ''), 120) || ' [open ' ||
                round(extract(epoch FROM now() - xact_start))::text || 's]'
         FROM pg_stat_activity
         WHERE datname = current_database()
           AND pid != pg_backend_pid()
           AND xact_start IS NOT NULL
           AND backend_type IS DISTINCT FROM 'autovacuum worker'",
    )
    .fetch_all(pool)
    .await
    .expect("failed to census open transactions");
    panic!(
        "foreign open transaction(s) on the test database did not drain; \
         they lower the audit watermark and any checkpoint/tail this test \
         takes will see an empty tree. Offenders: {census:?}"
    );
}

/// A checkpoint over every audit row committed so far. Rows the
/// watermark withholds are waited for, not silently left out.
pub(crate) async fn make_checkpoint(pool: &PgPool) -> morpholog_postgres::Checkpoint {
    checkpoint_everything(pool, None).await
}

/// [`make_checkpoint`], signed. A head that already covers every row
/// takes the signature instead of a new checkpoint.
pub(crate) async fn make_signed_checkpoint(
    pool: &PgPool,
    signer: &morpholog_postgres::CheckpointSigner,
) -> morpholog_postgres::Checkpoint {
    checkpoint_everything(pool, Some(signer)).await
}

async fn checkpoint_everything(
    pool: &PgPool,
    signer: Option<&morpholog_postgres::CheckpointSigner>,
) -> morpholog_postgres::Checkpoint {
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM morpholog.audit")
        .fetch_one(pool)
        .await
        .expect("count audit rows");
    assert!(rows > 0, "a checkpoint needs committed rows to cover");
    checkpoint_at(pool, rows, signer).await
}

/// A checkpoint covering exactly `tree_size` rows.
///
/// A transaction still open elsewhere can hold the watermark back, so
/// each attempt drains them first. Only an attempt that created nothing
/// is retried. A short checkpoint that was created is persisted, and a
/// retry would chain onto it, so that fails at once, naming who held
/// the watermark back.
pub(crate) async fn make_checkpoint_at(
    pool: &PgPool,
    tree_size: i64,
) -> morpholog_postgres::Checkpoint {
    checkpoint_at(pool, tree_size, None).await
}

async fn checkpoint_at(
    pool: &PgPool,
    tree_size: i64,
    signer: Option<&morpholog_postgres::CheckpointSigner>,
) -> morpholog_postgres::Checkpoint {
    use morpholog_postgres::CheckpointOutcome::{Created, NoNewRows};
    for attempt in 0..3 {
        drain_open_transactions(pool).await;
        match morpholog_postgres::create_checkpoint(pool, signer, None)
            .await
            .unwrap()
        {
            Created(c) | NoNewRows(c) if c.tree_size == tree_size => return c,
            Created(c) => panic!(
                "a checkpoint at tree size {} was persisted where {tree_size} was wanted; \
                 a retry would chain onto it. Open transactions lowering the watermark: {:?}",
                c.tree_size,
                open_transaction_census(pool).await
            ),
            NoNewRows(c) => {
                let census = open_transaction_census(pool).await;
                assert!(
                    attempt < 2,
                    "expected a checkpoint at tree size {tree_size}, still at {}; \
                     open transactions: {census:?}",
                    c.tree_size
                );
                eprintln!(
                    "no checkpoint beyond tree size {} (wanted {tree_size}); retrying. \
                     Open transactions lowering the watermark: {census:?}",
                    c.tree_size
                );
            }
        }
    }
    unreachable!("the loop returns or panics")
}

async fn open_transaction_census(pool: &PgPool) -> Vec<(i32, String, String)> {
    sqlx::query_as(
        "SELECT pid, coalesce(state, '?'), left(coalesce(query, ''), 120)
         FROM pg_stat_activity
         WHERE datname = current_database()
           AND pid != pg_backend_pid()
           AND xact_start IS NOT NULL
           AND backend_type IS DISTINCT FROM 'autovacuum worker'",
    )
    .fetch_all(pool)
    .await
    .expect("census open transactions")
}

/// Round-trip a serialisable value through a JSON edit - the tamper
/// harness every pack suite uses.
pub(crate) fn edit_json<T: serde::Serialize + serde::de::DeserializeOwned>(
    value: &T,
    edit: impl FnOnce(&mut serde_json::Value),
) -> T {
    let mut v = serde_json::to_value(value).unwrap();
    edit(&mut v);
    serde_json::from_value(v).unwrap()
}

/// The connecting role's name.
pub(crate) async fn session_user(pool: &PgPool) -> String {
    let (name,): (String,) = sqlx::query_as("SELECT session_user::text")
        .fetch_one(pool)
        .await
        .unwrap();
    name
}

/// Hand-write one attested audit row inside an open transaction, to act
/// as an in-flight writer. `committed_at` defaults to the transaction's
/// start.
pub(crate) async fn insert_in_flight_audit_row(conn: &mut sqlx::PgConnection, transition_id: Uuid) {
    sqlx::query(
        "INSERT INTO morpholog.audit (
            transition_id, transformation_name, arguments, actor,
            invariant_epoch, invariants_checked,
            asserted_claims, retracted_claims, emitted_intents,
            attestation, parameters, model_hash, semantics_version, drawn_subjects,
            operations
         ) VALUES ($1, 'post', '[]'::jsonb,
                   '{\"type\":\"subject\",\"value\":\"in_flight\"}'::jsonb,
                   1, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
                   '{\"mode\":\"gateway\",\"authenticated_by\":\"test\"}'::jsonb,
                   '[]'::jsonb, 'sha256:' || repeat('0', 64), 1, '[]'::jsonb, '[]'::jsonb)",
    )
    .bind(transition_id)
    .execute(conn)
    .await
    .unwrap();
}

/// Whether the connecting role is a superuser. Tests that need to act
/// as another role need this.
pub(crate) async fn session_is_superuser(pool: &PgPool) -> bool {
    let (rolsuper,): (bool,) =
        sqlx::query_as("SELECT rolsuper FROM pg_roles WHERE rolname = session_user")
            .fetch_one(pool)
            .await
            .unwrap();
    rolsuper
}

/// Drop, then recreate, the named roles with the caller's own setup
/// statements.
///
/// Roles are cluster-wide and outlive `reset_db` and the test binary. A
/// leftover role that can write `morpholog.audit` breaks the writer-role
/// census in other suites, so each test uses its own roles and drops them.
pub(crate) async fn recreate_roles(pool: &PgPool, roles: &[&str], setup: &[&str]) {
    drop_roles_if_present(pool, roles).await;
    for statement in setup {
        // Audited: `setup` is a literal slice each caller writes inline.
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement.to_string()))
            .execute(pool)
            .await
            .unwrap();
    }
}

/// Drop roles that exist, leaving absent ones alone - the entry half
/// of [`recreate_roles`], and the safe form for a cleanup path that
/// may run after a test failed partway.
pub(crate) async fn drop_roles_if_present(pool: &PgPool, roles: &[&str]) {
    for role in roles {
        // DDL takes no bind parameters, so the name is checked here.
        assert!(
            !role.is_empty()
                && role
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "test role names are plain identifiers: got `{role}`"
        );
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)")
                .bind(role)
                .fetch_one(pool)
                .await
                .unwrap();
        if exists {
            // Audited: `role` is asserted above to be a plain
            // identifier, and is quoted here regardless.
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "DROP OWNED BY \"{role}\"; DROP ROLE \"{role}\""
            )))
            .execute(pool)
            .await
            .unwrap();
        }
    }
}

/// The keys `morpholog.value_key_v1` gives a fixed corpus, pinned: a
/// fresh database and one migrated to 017 must both produce these, and a
/// key that changes is a new function, never this one.
pub(crate) fn pinned_value_keys() -> Vec<(serde_json::Value, serde_json::Value)> {
    use serde_json::json;
    vec![
        (
            json!({"type":"decimal","value":"1.00"}),
            json!(["decimal", "1"]),
        ),
        (
            json!({"type":"decimal","value":"-0.0"}),
            json!(["decimal", "0"]),
        ),
        (
            json!({"type":"quantity","value":{"amount":"25000.0","unit":"USD"}}),
            json!(["quantity", "USD", "25000"]),
        ),
        (
            json!({"type":"subject","value":"s"}),
            json!(["subject", "s"]),
        ),
        (json!({"type":"bool","value":true}), json!(["bool", true])),
        (
            json!({"type":"date","value":"2026-01-01"}),
            json!(["date", "2026-01-01"]),
        ),
        (
            json!({"type":"timestamp","value":"2026-01-01T00:00:00.5Z"}),
            json!(["timestamp", "2026-01-01T00:00:00.5Z"]),
        ),
        (
            json!({"type":"duration","value":"PT1H"}),
            json!(["duration", "PT1H"]),
        ),
        (
            json!({"type":"collection","value":[{"type":"decimal","value":"2.50"},{"type":"subject","value":"s"}]}),
            json!(["collection", [["decimal", "2.5"], ["subject", "s"]]]),
        ),
    ]
}

/// [`insert_in_flight_audit_row`] whose arguments name a subject, for the
/// filtered tail's withholding test.
pub(crate) async fn insert_in_flight_audit_row_mentioning(
    conn: &mut sqlx::PgConnection,
    transition_id: Uuid,
    subject: &str,
) {
    sqlx::query(
        "INSERT INTO morpholog.audit (
            transition_id, transformation_name, arguments, actor,
            invariant_epoch, invariants_checked,
            asserted_claims, retracted_claims, emitted_intents,
            attestation, parameters, model_hash, semantics_version, drawn_subjects,
            operations
         ) VALUES ($1, 'post', jsonb_build_array(jsonb_build_object('type', 'subject', 'value', $2::text)),
                   '{\"type\":\"subject\",\"value\":\"in_flight\"}'::jsonb,
                   1, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb, '[]'::jsonb,
                   '{\"mode\":\"gateway\",\"authenticated_by\":\"test\"}'::jsonb,
                   '[\"entry_id\"]'::jsonb, 'sha256:' || repeat('0', 64), 1, '[]'::jsonb, '[]'::jsonb)",
    )
    .bind(transition_id)
    .bind(subject)
    .execute(conn)
    .await
    .unwrap();
}

/// Logins standing in for gateway processes. Each can hold its own
/// session and reach the governed tables, like a real embedder.
pub(crate) async fn recreate_gateway_roles(pool: &PgPool, roles: &[&str]) {
    let statements: Vec<String> = roles
        .iter()
        .flat_map(|r| {
            [
                format!("CREATE ROLE {r} LOGIN"),
                format!("GRANT USAGE ON SCHEMA morpholog TO {r}"),
                format!("GRANT ALL ON ALL TABLES IN SCHEMA morpholog TO {r}"),
                format!("GRANT EXECUTE ON FUNCTION morpholog.fit_program(text, jsonb) TO {r}"),
            ]
        })
        .collect();
    let borrowed: Vec<&str> = statements.iter().map(String::as_str).collect();
    recreate_roles(pool, roles, &borrowed).await;
}

/// A pool that presents itself as `role`: one simulated gateway.
pub(crate) async fn gateway_pool(role: impl Into<String>) -> PgPool {
    let role = role.into();
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let url = morpholog_postgres::with_connection_defaults(&url);
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .after_connect(move |conn, _| {
            let role = role.clone();
            Box::pin(async move {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "SET SESSION AUTHORIZATION {role}"
                )))
                .execute(&mut *conn)
                .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap()
}

/// Run `scenario` with these cluster-wide gateway roles, dropping them
/// afterwards even when it panics: left behind, they would fail other
/// suites' census of who can write the audit log.
pub(crate) async fn with_gateway_roles(
    pool: &PgPool,
    roles: &[&str],
    scenario: impl std::future::Future<Output = ()> + Send + 'static,
) {
    recreate_gateway_roles(pool, roles).await;
    let outcome = tokio::spawn(scenario).await;
    drop_roles_if_present(pool, roles).await;
    if let Err(failure) = outcome {
        std::panic::resume_unwind(failure.into_panic());
    }
}

// ============================================================
// Scratch deployments
// ============================================================

pub(crate) fn with_database(url: &str, name: &str) -> String {
    let (base, query) = url
        .split_once('?')
        .map_or((url, None), |(b, q)| (b, Some(q)));
    let swapped = match base.rsplit_once('/') {
        Some((prefix, _)) => format!("{prefix}/{name}"),
        None => base.to_string(),
    };
    match query {
        Some(q) => format!("{swapped}?{q}"),
        None => swapped,
    }
}

pub(crate) async fn run_sql(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
        .execute(pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// One scratch deployment of its own: a database with the schema, its
/// least-privilege role names (not yet provisioned), and a superuser pool
/// on it. Removed before it starts, in case an earlier run died, and by
/// `finish`.
pub(crate) struct Deployment {
    pub admin: PgPool,
    pub pool: PgPool,
    pub name: String,
    pub roles: morpholog_postgres::DeploymentRoles,
}

impl Deployment {
    pub(crate) async fn new(name: &str) -> Self {
        let base = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
        let admin = PgPool::connect(&morpholog_postgres::with_connection_defaults(
            &with_database(&base, "postgres"),
        ))
        .await
        .expect("maintenance database");
        let roles = morpholog_postgres::DeploymentRoles::with_prefix(&format!("{name}_")).unwrap();
        clean(&admin, name, &roles).await;
        run_sql(&admin, &format!("CREATE DATABASE {name}")).await;
        let pool = PgPool::connect(&morpholog_postgres::with_connection_defaults(
            &with_database(&base, name),
        ))
        .await
        .expect("scratch database");
        morpholog_postgres::initialise_schema(&pool)
            .await
            .expect("initialise");
        Self {
            admin,
            pool,
            name: name.to_string(),
            roles,
        }
    }

    pub(crate) fn executor(&self) -> &str {
        self.roles.executor().expect("a provisioned executor")
    }

    /// A pool whose every connection acts with `role`'s privileges only.
    pub(crate) async fn acting_as(&self, role: &str) -> PgPool {
        let set = format!("SET ROLE \"{role}\"");
        let base = std::env::var("DATABASE_URL").unwrap();
        sqlx::postgres::PgPoolOptions::new()
            .after_connect(move |conn, _| {
                let set = set.clone();
                Box::pin(async move {
                    sqlx::raw_sql(sqlx::AssertSqlSafe(set))
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&morpholog_postgres::with_connection_defaults(
                &with_database(&base, &self.name),
            ))
            .await
            .unwrap()
    }

    pub(crate) async fn finish(self) {
        self.pool.close().await;
        clean(&self.admin, &self.name, &self.roles).await;
    }
}

async fn clean(admin: &PgPool, name: &str, roles: &morpholog_postgres::DeploymentRoles) {
    run_sql(
        admin,
        &format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await;
    for role in [roles.writer(), roles.reader(), roles.executor().unwrap()] {
        run_sql(admin, &format!("DROP ROLE IF EXISTS {role}")).await;
    }
}
