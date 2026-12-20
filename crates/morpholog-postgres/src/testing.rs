//! Test-support [`Deliverer`] implementations.
//!
//! Constant-outcome deliverers, one per [`DeliveryOutcome`] variant, for
//! tests that exercise the processor or worker without a real target.
//!
//! Always compiled (no feature flag) so integration tests can use them.
//! Production code should not import them.

use jiff::Timestamp;

use crate::{Deliverer, DeliveryOutcome, OutboxRow};

/// The one reset for a disposable test database: every governed table.
/// The test suites and the bench's `--reset` all use it, so a governed
/// table added to the schema must be added here.
pub async fn reset_database(pool: &sqlx::PgPool) -> Result<(), crate::PgError> {
    sqlx::raw_sql(RESET_SQL)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(crate::error::classify)
}

/// [`reset_database`] as a database stood before the canonical order:
/// the ordering and fit triggers off, so a test can write the rows an older binary
/// wrote, and claims keyed by their text, which the baseline's order
/// follows. [`activate`] then does what the migration does.
pub async fn reset_before_activation(pool: &sqlx::PgPool) -> Result<(), crate::PgError> {
    use crate::error::classify;
    let mut tx = pool.begin().await.map_err(classify)?;
    sqlx::raw_sql(RESET_SQL)
        .execute(&mut *tx)
        .await
        .map_err(classify)?;
    sqlx::raw_sql(
        "ALTER TABLE morpholog.audit DISABLE TRIGGER audit_order;
         ALTER TABLE morpholog.audit DISABLE TRIGGER audit_program_fits;",
    )
    .execute(&mut *tx)
    .await
    .map_err(classify)?;
    sqlx::raw_sql(KEYED_BY_TEXT)
        .execute(&mut *tx)
        .await
        .map_err(classify)?;
    tx.commit().await.map_err(classify)
}

/// Take the kinds of the claims a test wrote by hand as known, with no
/// names, as if a commit had admitted them: the next programme that
/// declares those kinds is checked against them and fits.
pub async fn accept_seeded_claims(pool: &sqlx::PgPool) -> Result<(), crate::PgError> {
    sqlx::raw_sql(
        "INSERT INTO morpholog.claim_shape (predicate_name, fields, set_by)
         SELECT DISTINCT ON (c.predicate_name) c.predicate_name,
                (SELECT coalesce(jsonb_agg(jsonb_build_object(
                            'kind', jsonb_build_array(e.v ->> 'type', e.v -> 'value' ->> 'unit'),
                            'names', '[]'::jsonb) ORDER BY e.i), '[]')
                   FROM jsonb_array_elements(c.arguments) WITH ORDINALITY e(v, i)),
                'a test'
           FROM morpholog.claims c
             ON CONFLICT DO NOTHING",
    )
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(crate::error::classify)
}

/// Let `prepared` commit whatever the claims hold, for a test of what its
/// rules make of claims no programme of this release would have admitted.
pub async fn accept_program(
    pool: &sqlx::PgPool,
    prepared: &morpholog_core::PreparedProgram,
) -> Result<(), crate::PgError> {
    sqlx::query(
        "INSERT INTO morpholog.program_fit (model_hash, declares, basis)
         VALUES ($1, '{}', 'checked') ON CONFLICT DO NOTHING",
    )
    .bind(prepared.model_hash())
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(crate::error::classify)
}

/// Key the claims table by the arguments' text until the next reset, as
/// before migration 38: a claim can be held twice, and a row no codec
/// writes can be stored.
pub async fn key_claims_by_text(pool: &sqlx::PgPool) -> Result<(), crate::PgError> {
    sqlx::raw_sql(KEYED_BY_TEXT)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(crate::error::classify)
}

/// Turn the ordering trigger back on and write the activation over
/// the rows already in the log, as migration 27 does, key claims by value,
/// as migration 38 does, then check programmes, as migration 42 does, with
/// the claims' kinds taken as known.
pub async fn activate(pool: &sqlx::PgPool) -> Result<(), crate::PgError> {
    activate_in_chunks_of(pool, crate::activation::CHUNK_CLAIMS).await?;
    key_claims_by_value(pool).await?;
    sqlx::raw_sql("ALTER TABLE morpholog.audit ENABLE TRIGGER audit_program_fits")
        .execute(pool)
        .await
        .map_err(crate::error::classify)?;
    accept_seeded_claims(pool).await
}

/// What migration 27 does, the baseline in chunks of `claims`.
pub(crate) async fn activate_in_chunks_of(
    pool: &sqlx::PgPool,
    claims: usize,
) -> Result<(), crate::PgError> {
    use crate::activation::{CHUNK_BYTES, write_activation_record_with};
    use crate::error::classify;
    let mut tx = pool.begin().await.map_err(classify)?;
    sqlx::raw_sql(
        "ALTER TABLE morpholog.audit ENABLE TRIGGER audit_order;
         LOCK TABLE morpholog.claims, morpholog.audit IN EXCLUSIVE MODE;
         SELECT setval('morpholog.audit_ordered_at_us',
                       greatest((SELECT last_value FROM morpholog.audit_ordered_at_us),
                                coalesce((SELECT floor(extract(epoch FROM max(committed_at)) * 1000000)::bigint
                                            FROM morpholog.audit), 0)));",
    )
    .execute(&mut *tx)
    .await
    .map_err(classify)?;
    write_activation_record_with(&mut tx, claims, CHUNK_BYTES).await?;
    tx.commit().await.map_err(classify)
}

/// What migration 38 does: merge the claims held twice, and key the table
/// by value.
pub(crate) async fn key_claims_by_value(pool: &sqlx::PgPool) -> Result<(), crate::PgError> {
    use crate::error::classify;
    let mut tx = pool.begin().await.map_err(classify)?;
    crate::respelt::merge(&mut tx).await?;
    sqlx::raw_sql(
        "ALTER TABLE morpholog.claims
             ALTER COLUMN arguments_hash SET EXPRESSION AS (morpholog.claim_key_v1(arguments))",
    )
    .execute(&mut *tx)
    .await
    .map_err(classify)?;
    tx.commit().await.map_err(classify)
}

/// The claims table's key as it was before migration 38, which keeps a
/// claim once for each spelling.
const KEYED_BY_TEXT: &str = "ALTER TABLE morpholog.claims
    ALTER COLUMN arguments_hash SET EXPRESSION AS (morpholog.claim_digest(arguments))";

const RESET_SQL: &str = "DO $$
DECLARE
    ix text;
BEGIN
    TRUNCATE morpholog.outbox, morpholog.claims, morpholog.audit,
        morpholog.audit_checkpoints, morpholog.rejections, morpholog.index_requirement,
        morpholog.managed_index, morpholog.audit_order_txn, morpholog.state_snapshots,
        morpholog.state_snapshot_claims, morpholog.program_fit, morpholog.claim_shape CASCADE;
    ALTER SEQUENCE morpholog.audit_order_seq RESTART;
    ALTER SEQUENCE morpholog.audit_ordered_at_us RESTART;
    ALTER TABLE morpholog.audit ENABLE TRIGGER audit_order;
    ALTER TABLE morpholog.audit ENABLE TRIGGER audit_program_fits;
    -- The programmes of the audit rows a test writes by hand.
    INSERT INTO morpholog.program_fit (model_hash, declares, basis)
    SELECT 'sha256:' || repeat(digit, 64), '{}', 'checked'
      FROM unnest(ARRAY['0', '1', 'd']) digit;
    -- A test may have put the key back as it was before migration 38.
    IF NOT EXISTS (SELECT 1 FROM pg_attrdef d JOIN pg_attribute a
                     ON a.attrelid = d.adrelid AND a.attnum = d.adnum
                    WHERE d.adrelid = 'morpholog.claims'::regclass
                      AND a.attname = 'arguments_hash'
                      AND pg_get_expr(d.adbin, d.adrelid) LIKE '%claim_key_v1%') THEN
        ALTER TABLE morpholog.claims
            ALTER COLUMN arguments_hash SET EXPRESSION AS (morpholog.claim_key_v1(arguments));
    END IF;
    DELETE FROM morpholog.deployment_identity;
    INSERT INTO morpholog.deployment_identity DEFAULT VALUES;
    -- The managed indexes go with their registry, so a test starts from the
    -- indexes it provisions and none another test left behind.
    FOR ix IN SELECT indexname FROM pg_indexes
               WHERE schemaname = 'morpholog' AND indexname LIKE 'morpholog\\_ci\\_%'
    LOOP
        EXECUTE format('DROP INDEX morpholog.%I', ix);
    END LOOP;
    FOR ix IN SELECT stxname FROM pg_statistic_ext
               WHERE stxnamespace = 'morpholog'::regnamespace AND stxname LIKE 'morpholog\\_cs\\_%'
    LOOP
        EXECUTE format('DROP STATISTICS morpholog.%I', ix);
    END LOOP;
END $$";

/// Always returns [`DeliveryOutcome::Delivered`].
#[derive(Debug, Default, Clone, Copy)]
pub struct AlwaysDelivers;

impl Deliverer for AlwaysDelivers {
    async fn deliver(&self, _row: &OutboxRow) -> DeliveryOutcome {
        DeliveryOutcome::Delivered
    }
}

/// Always returns [`DeliveryOutcome::Transient`] with the configured
/// `next_attempt_at`, for tests of the retry path.
#[derive(Debug, Clone, Copy)]
pub struct AlwaysTransient {
    pub next_attempt_at: Timestamp,
}

impl Deliverer for AlwaysTransient {
    async fn deliver(&self, _row: &OutboxRow) -> DeliveryOutcome {
        DeliveryOutcome::Transient {
            next_attempt_at: self.next_attempt_at,
        }
    }
}

/// Always returns [`DeliveryOutcome::NonRetryable`] with the configured
/// `reason`, for tests of the failed-state and compensation paths.
#[derive(Debug, Clone)]
pub struct AlwaysNonRetryable {
    pub reason: String,
}

impl AlwaysNonRetryable {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl Deliverer for AlwaysNonRetryable {
    async fn deliver(&self, _row: &OutboxRow) -> DeliveryOutcome {
        DeliveryOutcome::NonRetryable {
            reason: self.reason.clone(),
        }
    }
}

/// Keep a snapshot of the state as of `transition_id`, wherever it is,
/// for a test that places snapshots off any grid. `Ok(false)` when one
/// was already kept there.
pub async fn build_state_snapshot(
    pool: &sqlx::PgPool,
    transition_id: uuid::Uuid,
) -> Result<bool, crate::PgError> {
    crate::snapshots::build_state_snapshot(pool, transition_id)
        .await
        .map(|built| !built.already_kept)
}

/// The claims as of `transition_id`, with their admitting transitions,
/// replayed from the first row whatever snapshots are kept: the oracle a
/// snapshot read is held to. `predicates` scopes the replay as the as-of
/// reads do.
pub async fn read_claims_at_replayed(
    pool: &sqlx::PgPool,
    transition_id: uuid::Uuid,
    predicates: Option<&[String]>,
) -> Result<Vec<crate::ClaimRead>, crate::PgError> {
    let mut conn = pool.acquire().await.map_err(crate::error::classify)?;
    let replay = crate::as_of::reconstruct_from(
        &mut conn,
        crate::as_of::Start::Beginning,
        transition_id,
        predicates,
        None,
    )
    .await?;
    Ok(crate::as_of::with_asserted_in(&replay))
}

/// The nearest snapshot at or before `transition_id`, as an as-of read
/// scoped to `predicates` loads it: the transition it is as of and its
/// claims. `between` runs after the snapshot is chosen and before its
/// claims are read, so a test can delete it there.
pub async fn nearest_snapshot_pausing(
    pool: &sqlx::PgPool,
    transition_id: uuid::Uuid,
    predicates: &[&str],
    between: impl AsyncFnOnce(),
) -> Result<Option<(uuid::Uuid, Vec<crate::ClaimRead>)>, crate::PgError> {
    let mut conn = pool.acquire().await.map_err(crate::error::classify)?;
    let target = crate::as_of::settled_target(&mut conn, transition_id).await?;
    let scope: std::collections::HashSet<&str> = predicates.iter().copied().collect();
    let found = crate::snapshots::nearest_pausing(&mut conn, target, Some(&scope), between).await?;
    Ok(found.map(|snapshot| {
        let claims = crate::as_of::with_asserted_in(&snapshot.replay);
        (snapshot.position.transition_id, claims)
    }))
}
