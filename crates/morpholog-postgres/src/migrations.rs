//! Schema evolution: the numbered migrations, compiled into the binary.
//!
//! The baseline is the schema v0.0.14 provisioned, migration 23. A
//! database that does not record it was made by an older release and is
//! brought to the baseline with a v0.0.14 binary first; this binary
//! carries only the migrations beyond it. Embedded like `SCHEMA_SQL`, so
//! a binary-only deployment carries exactly the migrations it expects.
//!
//! **What "pending" means.** `morpholog.schema_migrations` records applied
//! versions. A database provisioned from `schema.sql` is at the head, and
//! the file records the ledger up to the baseline, so none is pending.

use crate::error::{PgError, classify, classify_checked_query};
use crate::history::RespeltClaim;
use crate::preparation::{
    ActivationPreflight, LockPolicy, activation_preflight, clear_progress, prepare_canonical_order,
    take_migration_lock, try_and_roll_back,
};
use serde::{Deserialize, Serialize};
use sqlx::{Connection as _, PgPool};

/// The migration every database must record: v0.0.14's head.
pub const BASELINE_VERSION: i32 = 23;

/// The release whose `migrate` brings an older database to the baseline.
pub(crate) const BASELINE_RELEASE: &str = "0.0.14";

/// Every migration this build carries beyond the baseline, in order, as
/// `(version, name, sql)`; the SQL is `include_str!` of a file under
/// `crates/morpholog-postgres/sql/migrations/`.
pub(crate) const MIGRATIONS: &[(i32, &str, &str)] = &[
    (
        24,
        "gate_witness",
        include_str!("../sql/migrations/024_gate_witness.sql"),
    ),
    (
        25,
        "rejection_compared",
        include_str!("../sql/migrations/025_rejection_compared.sql"),
    ),
    (
        26,
        "decimal_arithmetic",
        include_str!("../sql/migrations/026_decimal_arithmetic.sql"),
    ),
    (
        27,
        "canonical_order",
        include_str!("../sql/migrations/027_canonical_order.sql"),
    ),
    (
        28,
        "exact_arithmetic",
        include_str!("../sql/migrations/028_exact_arithmetic.sql"),
    ),
    (
        29,
        "executor_role",
        include_str!("../sql/migrations/029_executor_role.sql"),
    ),
    (
        30,
        "state_snapshots",
        include_str!("../sql/migrations/030_state_snapshots.sql"),
    ),
    (
        31,
        "deployment_identity",
        include_str!("../sql/migrations/031_deployment_identity.sql"),
    ),
    (
        32,
        "rejection_compared_branches",
        include_str!("../sql/migrations/032_rejection_compared_branches.sql"),
    ),
    (
        33,
        "index_positions",
        include_str!("../sql/migrations/033_index_positions.sql"),
    ),
    (
        34,
        "exact_fractions",
        include_str!("../sql/migrations/034_exact_fractions.sql"),
    ),
    (
        35,
        "timestamp_nanos_calendar",
        include_str!("../sql/migrations/035_timestamp_nanos_calendar.sql"),
    ),
    (
        36,
        "function_bodies",
        include_str!("../sql/migrations/036_function_bodies.sql"),
    ),
    (
        37,
        "repeated_intent_refusals",
        include_str!("../sql/migrations/037_repeated_intent_refusals.sql"),
    ),
    (
        CLAIM_KEY_VERSION,
        "claim_key",
        include_str!("../sql/migrations/038_claim_key.sql"),
    ),
    (
        39,
        "date_ordinal_quick_path",
        include_str!("../sql/migrations/039_date_ordinal_quick_path.sql"),
    ),
    (
        40,
        "outbox_lease_count",
        include_str!("../sql/migrations/040_outbox_lease_count.sql"),
    ),
    (
        41,
        "audit_order_plan",
        include_str!("../sql/migrations/041_audit_order_plan.sql"),
    ),
    (
        42,
        "program_fit",
        include_str!("../sql/migrations/042_program_fit.sql"),
    ),
    (
        43,
        "no_derived_cache",
        include_str!("../sql/migrations/043_no_derived_cache.sql"),
    ),
];

/// Whether `migrate` stops before the one transaction that pauses writers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrateMode {
    /// Apply everything, the cutover included.
    Complete,
    /// Apply the plain migrations and every preparation step of the
    /// staged one, then stop with it still pending: `migrate --prepare`.
    Prepare,
}

/// The staged migration: prepared in steps outside any long lock
/// (`preparation`), then one transaction that runs its script, writes the
/// activation record (the legacy root comes from the Rust leaf encoder)
/// and records it.
const ACTIVATION_VERSION: i32 = crate::preparation::CANONICAL_ORDER_VERSION;

/// The migration that keys a claim by value, after merging the claims the
/// table held twice.
const CLAIM_KEY_VERSION: i32 = 38;

/// The migration that drops the copies of derived claims. A view may still
/// read them, and the migrations before this one stay applied when it
/// refuses, so what it needs is checked before the first of them.
const CACHE_REMOVAL_VERSION: i32 = 43;

/// The newest migration this binary carries.
pub fn head_version() -> i32 {
    MIGRATIONS.last().map_or(BASELINE_VERSION, |m| m.0)
}

/// One migration, as reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationRef {
    pub version: i32,
    pub name: String,
}

/// What `migrate` found and did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationReport {
    /// The newest version the database recorded before this run.
    pub recorded_version_before: i32,
    /// The newest version recorded after this run. Unchanged by `--check`.
    pub recorded_version_after: i32,
    /// The newest migration this binary carries.
    pub binary_version: i32,
    /// Applied by this run, in order. Empty when checking, and empty when
    /// the database was already current.
    pub applied: Vec<MigrationRef>,
    /// Still outstanding. Empty after a successful run; populated when
    /// checking a database that is behind.
    pub pending: Vec<MigrationRef>,
    /// Recorded by the database and unknown to this binary: the database
    /// is AHEAD, as after a rollback to an older binary.
    ///
    /// Refused, not ignored: the binary cannot know whether an unseen
    /// migration changed something it depends on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown: Vec<MigrationRef>,
    /// Present only when the database is older than the baseline. Nothing
    /// is pending then, since this binary can apply nothing to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub below_baseline: Option<BelowBaseline>,
    /// Present while the staged migration is pending: where its
    /// preparation stands, what its cutover would cost, and what refuses
    /// it. Absent once the database is current.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_preflight: Option<ActivationPreflight>,
    /// Claims the table holds twice, because a figure in them was written
    /// two ways: while the migration that merges them is pending, what it
    /// would merge; after it ran, what it merged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub respelt: Vec<RespeltClaim>,
    /// The statements that drop every view still reading the copies of
    /// derived claims that a pending migration removes, in an order that
    /// works. `migrate` applies nothing until they have been run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop_first: Vec<String>,
}

/// A database an older release made, which a binary of release
/// `upgrade_with` must migrate before this one can.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BelowBaseline {
    pub baseline: i32,
    /// The newest migration the database records; absent when it records
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded: Option<i32>,
    pub upgrade_with: String,
}

impl MigrationReport {
    /// What `migrate --check` reports for [`PgError::SchemaBelowBaseline`].
    pub fn below_baseline(recorded: Option<i32>) -> Self {
        Self {
            recorded_version_before: recorded.unwrap_or(0),
            recorded_version_after: recorded.unwrap_or(0),
            binary_version: head_version(),
            applied: Vec::new(),
            pending: Vec::new(),
            unknown: Vec::new(),
            activation_preflight: None,
            respelt: Vec::new(),
            drop_first: Vec::new(),
            below_baseline: Some(BelowBaseline {
                baseline: BASELINE_VERSION,
                recorded,
                upgrade_with: BASELINE_RELEASE.to_string(),
            }),
        }
    }

    /// Nothing outstanding, nothing unrecognised, and not below the
    /// baseline. What a deploy gate asks.
    pub fn is_current(&self) -> bool {
        self.pending.is_empty() && self.unknown.is_empty() && self.below_baseline.is_none()
    }
}

/// Which versions the database records as applied, or `None` when the
/// record table itself does not exist.
async fn recorded_versions(pool: &PgPool) -> Result<Option<Vec<MigrationRef>>, PgError> {
    let present = sqlx::query!(
        "SELECT 1 AS one FROM pg_tables
         WHERE schemaname = 'morpholog' AND tablename = 'schema_migrations'"
    )
    .fetch_optional(pool)
    .await
    .map_err(classify_checked_query)?;
    if present.is_none() {
        return Ok(None);
    }
    let rows =
        sqlx::query!("SELECT version, name FROM morpholog.schema_migrations ORDER BY version")
            .fetch_all(pool)
            .await
            .map_err(classify_checked_query)?;
    Ok(Some(
        rows.into_iter()
            .map(|r| MigrationRef {
                version: r.version,
                name: r.name,
            })
            .collect(),
    ))
}

/// Refuse a database that has never been provisioned, rather than running
/// migrations against nothing and reporting success.
async fn ensure_schema_present(pool: &PgPool) -> Result<(), PgError> {
    let exists = sqlx::query!("SELECT 1 AS one FROM pg_namespace WHERE nspname = 'morpholog'")
        .fetch_optional(pool)
        .await
        .map_err(classify_checked_query)?;
    if exists.is_none() {
        return Err(PgError::SchemaMissing);
    }
    Ok(())
}

fn refuse_if_ahead(status: &MigrationReport) -> Result<(), PgError> {
    match status.unknown.iter().map(|m| m.version).max() {
        Some(recorded) => Err(PgError::SchemaAhead {
            recorded,
            binary: head_version(),
        }),
        None => Ok(()),
    }
}

/// Refuse a database this binary cannot serve, before its first query:
/// one with no `morpholog` schema, one below the baseline, one ahead of
/// this binary, or one behind it, asked in that order, so an older binary
/// never advises a migration against a database it does not understand.
/// What every database-backed command asks once after connecting, except
/// the two that make a database current, `init` and `migrate`.
pub async fn require_current_schema(pool: &PgPool) -> Result<(), PgError> {
    let status = migration_status(pool).await?;
    refuse_if_ahead(&status)?;
    if let Some(first) = status.pending.first() {
        return Err(PgError::SchemaBehind {
            detail: format!(
                "{} migration(s) pending, from {} ({})",
                status.pending.len(),
                first.version,
                first.name
            ),
        });
    }
    Ok(())
}

/// Report the database's migration state, changing nothing. A database
/// that does not record the baseline is refused: nothing this binary
/// carries can bring it forward.
pub async fn migration_status(pool: &PgPool) -> Result<MigrationReport, PgError> {
    ensure_schema_present(pool).await?;
    let rows = recorded_versions(pool).await?.unwrap_or_default();
    if !rows.iter().any(|r| r.version == BASELINE_VERSION) {
        let recorded = rows.iter().map(|r| r.version).max();
        // No release records a later migration without the baseline, so
        // no release's `migrate` is the remedy.
        if let Some(newest) = recorded.filter(|v| *v > BASELINE_VERSION) {
            return Err(PgError::MigrationRecordAltered {
                newest,
                baseline: BASELINE_VERSION,
            });
        }
        return Err(PgError::SchemaBelowBaseline {
            recorded,
            baseline: BASELINE_VERSION,
        });
    }
    let pending: Vec<MigrationRef> = MIGRATIONS
        .iter()
        .filter(|m| !rows.iter().any(|r| r.version == m.0))
        .map(|m| MigrationRef {
            version: m.0,
            name: m.1.to_string(),
        })
        .collect();
    // Recorded here, beyond the baseline and unknown to this build: the
    // database is ahead. Versions below the baseline are its history.
    let unknown: Vec<MigrationRef> = rows
        .iter()
        .filter(|r| r.version > BASELINE_VERSION && !MIGRATIONS.iter().any(|m| m.0 == r.version))
        .cloned()
        .collect();
    let newest = rows
        .iter()
        .map(|r| r.version)
        .max()
        .unwrap_or(BASELINE_VERSION);
    Ok(MigrationReport {
        recorded_version_before: newest,
        recorded_version_after: newest,
        binary_version: head_version(),
        applied: Vec::new(),
        pending,
        unknown,
        below_baseline: None,
        activation_preflight: None,
        respelt: Vec::new(),
        drop_first: Vec::new(),
    })
}

/// The statements that drop the views reading the stored copies, at any
/// depth: a generated view, the catalogue over it, an application's own.
/// A view is dropped after every view that reads it, and a materialised
/// view needs a statement of its own kind.
///
/// Only a view's own query is followed. A rule for INSERT, UPDATE or
/// DELETE says nothing about what its table shows. Views can read each
/// other in a circle, so the search stops one step deeper than there are
/// views, which only a circle reaches. One statement drops views in any
/// order, so a circle matters only where a materialised view needs a
/// statement of its own: then no order is sure, and the views are named for
/// a person to drop.
pub async fn views_over_the_derived_cache(
    executor: impl sqlx::PgExecutor<'_>,
) -> Result<Vec<String>, PgError> {
    let views = sqlx::query!(
        r#"WITH RECURSIVE readers(oid, depth) AS (
               SELECT c.oid, 0 FROM pg_class c
                WHERE c.relnamespace = to_regnamespace('morpholog_read')
                  AND c.relname IN ('derived_active', 'derived_claims', 'derived_refreshes')
               UNION
               SELECT r.ev_class, x.depth + 1
                 FROM readers x
                 JOIN pg_depend d ON d.refclassid = 'pg_class'::regclass
                                 AND d.refobjid = x.oid AND d.classid = 'pg_rewrite'::regclass
                 JOIN pg_rewrite r ON r.oid = d.objid AND r.ev_class <> x.oid
                                  AND r.ev_type = '1'
                WHERE x.depth <= (SELECT count(*) FROM pg_class WHERE relkind IN ('v', 'm'))
           )
           SELECT format('%I.%I', n.nspname, c.relname) AS "name!",
                  c.relkind = 'm' AS "materialised!",
                  max(x.depth) > (SELECT count(*) FROM pg_class
                                   WHERE relkind IN ('v', 'm')) AS "circular!"
             FROM readers x
             JOIN pg_class c ON c.oid = x.oid AND c.relkind IN ('v', 'm')
             JOIN pg_namespace n ON n.oid = c.relnamespace
            GROUP BY n.nspname, c.relname, c.relkind
            ORDER BY max(x.depth) DESC, c.relkind, n.nspname, c.relname"#
    )
    .fetch_all(executor)
    .await
    .map_err(classify_checked_query)?;
    if views.iter().any(|v| v.circular) && views.iter().any(|v| v.materialised) {
        let names: Vec<&str> = views.iter().map(|v| v.name.as_str()).collect();
        return Err(PgError::DerivedCacheCircle {
            views: names.join(", "),
        });
    }
    Ok(views
        .chunk_by(|a, b| a.materialised == b.materialised)
        .map(|run| {
            let names: Vec<&str> = run.iter().map(|v| v.name.as_str()).collect();
            let kind = if run[0].materialised {
                "MATERIALIZED VIEW"
            } else {
                "VIEW"
            };
            format!("DROP {kind} {};", names.join(", "))
        })
        .collect())
}

/// Refuse while anything still reads the copies the removal drops. The
/// views are named with the statements that drop them. For the rest, a
/// function or a foreign key, the removal is tried and rolled back, so
/// what would stop it stops the run before anything is applied.
async fn refuse_if_the_cache_is_read(pool: &PgPool, policy: &LockPolicy) -> Result<(), PgError> {
    let statements = views_over_the_derived_cache(pool).await?;
    if !statements.is_empty() {
        return Err(PgError::DerivedCacheRead {
            detail: format!(
                "save the definition and the grants of each view that is your own, then run: {}",
                statements.join(" ")
            ),
        });
    }
    match try_and_roll_back(pool, policy, cache_removal()).await {
        Err(PgError::Database(err)) => Err(match still_depended_on(&err) {
            Some(detail) => PgError::DerivedCacheRead {
                detail: format!("remove these first: {detail}"),
            },
            None => PgError::Database(err),
        }),
        tried => tried,
    }
}

/// The migration that drops `morpholog_read`.
fn cache_removal() -> &'static str {
    MIGRATIONS
        .iter()
        .find(|m| m.0 == CACHE_REMOVAL_VERSION)
        .map_or("", |m| m.2)
}

/// Refuse to drop or make a ledger while the stored copies are there. They
/// are in a schema of their own, so they outlive the ledger they came from.
pub(crate) async fn refuse_beside_the_derived_cache(
    conn: &mut sqlx::PgConnection,
) -> Result<(), PgError> {
    let there = sqlx::query_scalar!(
        r#"SELECT EXISTS (
               SELECT 1 FROM pg_class c
                WHERE c.relnamespace = to_regnamespace('morpholog_read')
                  AND c.relname IN ('derived_active', 'derived_claims', 'derived_refreshes')
           ) AS "there!""#
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    if !there {
        return Ok(());
    }
    let mut removal = views_over_the_derived_cache(&mut *conn).await?;
    removal.extend(
        cache_removal()
            .lines()
            .filter(|line| line.starts_with("DROP"))
            .map(str::to_string),
    );
    Err(PgError::DerivedCacheLeft {
        removal: removal.join(" "),
    })
}

/// What PostgreSQL lists when a drop is refused because something depends
/// on what it would drop.
fn still_depended_on(err: &sqlx::Error) -> Option<String> {
    let db = err
        .as_database_error()?
        .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()?;
    (db.code() == "2BP01").then(|| db.detail().unwrap_or(db.message()).replace('\n', "; "))
}

/// Apply every migration the database has not recorded, in order, then
/// re-apply the privilege floor to the roles the database records.
///
/// Each plain migration runs in its own transaction with its record, so a
/// failure part-way leaves the earlier versions applied and recorded,
/// never a half-migrated database claiming to be current. The staged
/// migration prepares first, in idempotent steps outside any long lock,
/// then runs its own transaction the same way.
pub async fn apply_migrations(pool: &PgPool) -> Result<MigrationReport, PgError> {
    apply_migrations_with(pool, MigrateMode::Complete, &LockPolicy::default()).await
}

pub async fn apply_migrations_with(
    pool: &PgPool,
    mode: MigrateMode,
    policy: &LockPolicy,
) -> Result<MigrationReport, PgError> {
    apply_migrations_paused(pool, mode, policy, async {}).await
}

/// [`apply_migrations_with`] pausing between its first look at the
/// database and the lock: the seam a test uses to let another runner
/// finish in between.
#[doc(hidden)]
pub async fn apply_migrations_paused(
    pool: &PgPool,
    mode: MigrateMode,
    policy: &LockPolicy,
    before_lock: impl Future<Output = ()>,
) -> Result<MigrationReport, PgError> {
    let mut before = migration_status(pool).await?;
    // Migrating a database that is ahead would apply nothing and report
    // success, although an unseen migration may have broken this binary.
    refuse_if_ahead(&before)?;
    crate::require_deployment_roles(pool).await?;
    let mut lock = None;
    if !before.pending.is_empty() {
        before_lock.await;
        // One runner at a time: a second would race the first over the
        // prepared frontier and the progress rows. What this one saw
        // before the lock may be another's finished work, so it looks
        // again under it.
        lock = Some(take_migration_lock(pool).await?);
        before = migration_status(pool).await?;
        refuse_if_ahead(&before)?;
        if before
            .pending
            .iter()
            .any(|p| p.version == CACHE_REMOVAL_VERSION)
        {
            refuse_if_the_cache_is_read(pool, policy).await?;
        }
    }
    let mut applied = Vec::new();
    let mut preflight = None;
    let mut respelt = Vec::new();
    for &(version, name, sql) in MIGRATIONS {
        if !before.pending.iter().any(|p| p.version == version) {
            continue;
        }
        if version == ACTIVATION_VERSION {
            prepare_canonical_order(pool, policy).await?;
            let checked = activation_preflight(pool).await?;
            if mode == MigrateMode::Prepare {
                preflight = Some(checked);
                break;
            }
            if !checked.refusals.is_empty() {
                return Err(PgError::CutoverRefused {
                    reasons: checked.refusals,
                });
            }
        }
        let mut tx = pool.begin().await.map_err(classify)?;
        if version == CLAIM_KEY_VERSION {
            respelt = crate::respelt::merge(&mut tx).await?;
        }
        sqlx::raw_sql(sql)
            .execute(&mut *tx)
            .await
            .map_err(classify)?;
        if version == ACTIVATION_VERSION {
            crate::activation::write_activation_record(&mut tx).await?;
            clear_progress(&mut tx).await?;
        }
        sqlx::query!(
            "INSERT INTO morpholog.schema_migrations (version, name)
             VALUES ($1, $2) ON CONFLICT (version) DO NOTHING",
            version,
            name,
        )
        .execute(&mut *tx)
        .await
        .map_err(classify_checked_query)?;
        tx.commit().await.map_err(classify)?;
        applied.push(MigrationRef {
            version,
            name: name.to_string(),
        });
    }
    if let Some(conn) = lock {
        conn.close().await.map_err(classify)?;
    }
    // Grants are per table and do not cover tables created later, so the
    // floor is re-applied on every run (it is idempotent), not only after
    // a migration: a restore or a hand change can have narrowed it too.
    crate::reapply_least_privilege(pool).await?;
    let after = migration_status(pool).await?;
    Ok(MigrationReport {
        recorded_version_before: before.recorded_version_before,
        recorded_version_after: after.recorded_version_after,
        binary_version: head_version(),
        applied,
        pending: after.pending,
        unknown: after.unknown,
        below_baseline: None,
        activation_preflight: preflight,
        respelt,
        drop_first: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lines of `sql` that control a transaction. Such a statement
    /// starts on a line of its own, so an `END;` inside a function body,
    /// or closing a `CASE` in a statement already open, is not one.
    fn transaction_statements(sql: &str) -> Vec<usize> {
        let mut in_body = false;
        let mut open = false;
        sql.lines()
            .enumerate()
            .filter_map(|(n, line)| {
                let code = line.split("--").next().unwrap_or("");
                let (was_in_body, was_open) = (in_body, open);
                in_body ^= code.matches("$$").count() % 2 == 1;
                let bare = code.trim().to_ascii_uppercase();
                if !in_body && !bare.is_empty() {
                    open = !bare.ends_with(';');
                }
                (!was_in_body
                    && !was_open
                    && matches!(bare.as_str(), "BEGIN;" | "COMMIT;" | "ROLLBACK;" | "END;"))
                .then_some(n + 1)
            })
            .collect()
    }

    /// The runner owns each migration's transaction, and a COMMIT inside
    /// one would separate the schema change from its version record.
    #[test]
    fn no_migration_controls_its_own_transaction() {
        let offenders: Vec<String> = MIGRATIONS
            .iter()
            .flat_map(|&(_, name, sql)| {
                transaction_statements(sql)
                    .into_iter()
                    .map(move |line| format!("{name}:{line}"))
            })
            .collect();
        assert!(offenders.is_empty(), "{}", offenders.join(", "));
    }

    #[test]
    fn a_function_bodys_end_is_not_transaction_control() {
        let sql = "CREATE FUNCTION f() RETURNS void AS $$\nBEGIN\nEND;\n$$ LANGUAGE plpgsql;\nCOMMIT;\nEND;\n";
        assert_eq!(transaction_statements(sql), vec![5, 6]);
    }

    #[test]
    fn the_end_of_a_case_is_not_transaction_control() {
        let sql = "CREATE FUNCTION f(x int) RETURNS int\n    RETURN CASE WHEN x > 0 THEN x\n    END;\nEND;\n";
        assert_eq!(transaction_statements(sql), vec![4]);
    }

    #[test]
    fn migrations_are_numbered_from_the_baseline_in_order() {
        let mut expected = BASELINE_VERSION;
        for &(version, _, _) in MIGRATIONS {
            expected += 1;
            assert_eq!(version, expected);
        }
        assert_eq!(head_version(), expected);
    }
}
