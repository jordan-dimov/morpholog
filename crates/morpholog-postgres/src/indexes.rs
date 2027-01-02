//! `provision indexes`: reconcile the indexes a programme's executions
//! seek on against the database.
//!
//! The programme names the index specifications its loads and its
//! compiled checks need; this module reconciles them. The catalogue says
//! what exists; the registry says what Morpholog manages and which
//! programmes require it. Neither affects correctness: the loads and the
//! checks are right with no index, only slower and wider in what they
//! lock.
//!
//! Each specification lands in one state; a dry run prints the same plan
//! the executor applies:
//!
//! - absent -> `CREATE`;
//! - present under Morpholog's name, exact, valid -> `KEEP` (and adopted
//!   into the registry if a crash left it unrecorded);
//! - present under Morpholog's name, exact, invalid (a failed concurrent
//!   build) -> `REPAIR`: concurrent drop, concurrent create;
//! - present under Morpholog's name with another definition -> `CONFLICT`,
//!   never touched, reported for an operator;
//! - an equivalent index under another name -> `SATISFIED EXTERNALLY`,
//!   unmanaged, never pruned;
//! - managed but required by no programme -> `STALE`, dropped only under
//!   `prune`.
//!
//! Indexes are built and dropped `CONCURRENTLY`, each as its own statement
//! outside any transaction, so the table stays writable. A session advisory
//! lock lets only one provisioner run at a time. Equivalence is structural:
//! the one expression and the partial predicate as PostgreSQL renders them,
//! and the access method. Never `CREATE` strings or
//! `IF NOT EXISTS`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::Serialize;
use sqlx::Row as _;

use crate::PgPool;
use crate::compiled::{IndexSpec, SEEK_REPRESENTATION, StatisticsSpec};
use crate::error::{PgError, classify, classify_checked_query};
use crate::migration_lock::{LockPolicy, lock_timed_out};
use crate::program::PgProgram;
use crate::sql_quote::quote_ident;
use crate::storage::{Parts, Place, parts};

/// One advisory lock for index reconciliation on the claims table.
const RECONCILE_LOCK_KEY: i64 = 0x4d4f_5250_4849_4458;
/// How long a provisioner waits for another to finish.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexAction {
    Keep,
    Create,
    RepairInvalid,
    SatisfiedExternally,
    Stale,
    Conflict,
}

impl fmt::Display for IndexAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            IndexAction::Keep => "KEEP",
            IndexAction::Create => "CREATE",
            IndexAction::RepairInvalid => "REPAIR INVALID",
            IndexAction::SatisfiedExternally => "SATISFIED EXTERNALLY",
            IndexAction::Stale => "STALE",
            IndexAction::Conflict => "CONFLICT",
        })
    }
}

/// What in a programme needs an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NeedKind {
    /// The invariant's compiled SQL seeks on it.
    Invariant,
    /// The transformation's reads, or the check that an admit is new,
    /// seek on it.
    Transformation,
    /// The derived claim's live view seeks on it at a join or a literal;
    /// without it each row's sum scans its predicate.
    Derived,
}

impl fmt::Display for NeedKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            NeedKind::Invariant => "invariant",
            NeedKind::Transformation => "transformation",
            NeedKind::Derived => "derived",
        })
    }
}

/// One part of a named programme that needs an index. Sorted by programme,
/// then kind, then name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct IndexNeed {
    pub program: String,
    pub kind: NeedKind,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct IndexPlanEntry {
    pub action: IndexAction,
    pub index_name: String,
    pub predicate: String,
    /// The argument positions the index covers, in order: one, or the
    /// fields of a unique key, sought as one value.
    pub positions: Vec<usize>,
    pub representation: &'static str,
    /// The indexed expression and the partial predicate; empty on a stale
    /// entry.
    pub expression_sql: String,
    pub partial_predicate_sql: String,
    /// What the action rests on: the external index that satisfies, what
    /// a conflict differs in, why a stale index is stale.
    pub detail: String,
    /// The programmes that require the index once every named programme's
    /// requirements are replaced, by identity; none on a stale entry.
    pub required_by: Vec<String>,
    /// What in the programmes named in this call needs the index. A
    /// programme outside the call is in `required_by` only: the registry
    /// records that it needs an index, not why. Empty does not mean the
    /// index is unneeded.
    pub needed_by: Vec<IndexNeed>,
}

/// What reconciling one statistics object does. An object under
/// Morpholog's name with another definition is a conflict whatever
/// requires it; one nobody requires is stale, dropped under `prune`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StatisticsAction {
    Keep,
    Create,
    Conflict,
    Stale,
}

impl fmt::Display for StatisticsAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            StatisticsAction::Keep => "KEEP",
            StatisticsAction::Create => "CREATE",
            StatisticsAction::Conflict => "CONFLICT",
            StatisticsAction::Stale => "STALE",
        })
    }
}

/// Statistics on one seek expression, across the claims table: what lets
/// the planner see that a seek on a partial index is selective. Every
/// object Morpholog manages is reconciled, the named programmes' and other
/// programmes' alike, since the positions say all there is to know about
/// it.
#[derive(Debug, Clone)]
pub struct StatisticsPlanEntry {
    pub action: StatisticsAction,
    pub statistics_name: String,
    /// The argument positions of the expression, in order: one, or the
    /// fields of a unique key.
    pub positions: Vec<usize>,
    pub expression_sql: String,
    /// What a conflict differs in, why a stale object is stale, or what
    /// keeps an unrequired one; empty otherwise.
    pub detail: String,
    /// The programmes known to require the object once every named
    /// programme's requirements are replaced, by identity.
    pub required_by: Vec<String>,
}

/// A programme named in the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedProgram {
    pub identity: String,
    pub hash: String,
}

/// A managed index the call did not reconcile: no named programme requires
/// it, and a programme outside the call does, which keeps a prune from
/// dropping it. It says nothing about the catalogue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredElsewhere {
    pub index_name: String,
    pub required_by: Vec<String>,
}

/// What one call planned and did. Every list has one order whatever order
/// the programmes were named in: programmes by identity, indexes and
/// `required_elsewhere` by name, statistics by positions.
#[derive(Debug, Clone)]
pub struct ProvisionReport {
    pub programs: Vec<ProvisionedProgram>,
    pub entries: Vec<IndexPlanEntry>,
    pub statistics: Vec<StatisticsPlanEntry>,
    pub required_elsewhere: Vec<RequiredElsewhere>,
    /// Programmes outside the call with a recorded requirement whose
    /// position is not known: one recorded before positions were, for a
    /// specification no managed index or named programme resolves. While
    /// any, no statistics object is stale; provisioning them again
    /// records it.
    pub positions_unknown_for: Vec<String>,
    pub dry_run: bool,
    pub prune: bool,
    /// Whether the plan was executed: false for a dry run, and false when
    /// a conflict made the run apply nothing.
    pub applied: bool,
    /// Every managed object physically dropped, by name: the stale
    /// indexes and statistics of a run that applied under `prune`.
    pub pruned: Vec<String>,
}

impl ProvisionReport {
    /// Whether the database already holds everything the plan asks for:
    /// every index kept or satisfied by another, every statistics object
    /// kept. Anything to create or repair, anything stale and any conflict
    /// make it not current.
    pub fn is_current(&self) -> bool {
        self.entries.iter().all(|e| {
            matches!(
                e.action,
                IndexAction::Keep | IndexAction::SatisfiedExternally
            )
        }) && self
            .statistics
            .iter()
            .all(|s| s.action == StatisticsAction::Keep)
    }

    pub fn has_conflict(&self) -> bool {
        self.entries
            .iter()
            .any(|e| e.action == IndexAction::Conflict)
            || self
                .statistics
                .iter()
                .any(|s| s.action == StatisticsAction::Conflict)
    }
}

/// Whether a call may name these programmes: at least one, and no name
/// twice. A requirement set is kept per name, so the second of two
/// programmes under one name would replace the first's. Needs no database,
/// so a caller can ask before connecting; both entry points ask it too.
pub fn check_named_programs(programs: &[&PgProgram]) -> Result<(), PgError> {
    if programs.is_empty() {
        return Err(PgError::NoProgramNamed);
    }
    let mut seen = BTreeSet::new();
    for program in programs {
        let name = program.prepared().program().name.clone();
        if !seen.insert(name.clone()) {
            return Err(PgError::ProgramNamedTwice(name));
        }
    }
    Ok(())
}

/// Plan the reconciliation of the programmes' union and change nothing;
/// `prune` is what the plan is for, so the stale entries say what an
/// applying run would drop.
pub async fn plan_indexes(
    pool: &PgPool,
    programs: &[&PgProgram],
    prune: bool,
) -> Result<ProvisionReport, PgError> {
    reconcile(pool, programs, false, prune).await
}

/// Reconcile the database to the union of the programmes' specifications;
/// with `prune`, also drop managed indexes no programme requires. A
/// conflict in any programme applies nothing for any of them.
pub async fn provision_indexes(
    pool: &PgPool,
    programs: &[&PgProgram],
    prune: bool,
) -> Result<ProvisionReport, PgError> {
    reconcile(pool, programs, true, prune).await
}

/// One index on the claims table as the catalogue describes it. One made
/// over the whole table is known by the name it was given there, not the
/// name PostgreSQL gives its piece on a part.
struct CatalogueIndex {
    name: String,
    /// Made over the whole table, so not one this build made.
    whole: bool,
    /// The part it is on.
    part: String,
    valid: bool,
    /// A btree over one expression and nothing else: the only shape a
    /// specification produces, so anything else cannot be equivalent.
    one_expression: bool,
    expression: Option<String>,
    partial: Option<String>,
}

async fn catalogue(conn: &mut sqlx::PgConnection) -> Result<Vec<CatalogueIndex>, PgError> {
    let rows = sqlx::query!(
        r#"SELECT coalesce((SELECT whole.relname FROM pg_inherits h
                             JOIN pg_class whole ON whole.oid = h.inhparent
                            WHERE h.inhrelid = c.oid), c.relname) AS "name!",
                  c.relispartition AS "whole!",
                  p.relname AS "part!",
                  i.indisvalid AS "valid!",
                  am.amname AS "am!",
                  i.indnkeyatts AS "keys!",
                  i.indkey::text AS "indkey!",
                  pg_get_expr(i.indexprs, i.indrelid) AS "expression?",
                  pg_get_expr(i.indpred, i.indrelid) AS "partial?"
           FROM pg_index i
           JOIN pg_class c ON c.oid = i.indexrelid
           JOIN pg_am am ON am.oid = c.relam
           JOIN pg_class p ON p.oid = i.indrelid
           WHERE i.indrelid IN (SELECT inhrelid FROM pg_inherits
                                 WHERE inhparent = 'morpholog.claims'::regclass)"#
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    Ok(rows
        .into_iter()
        .map(|r| CatalogueIndex {
            name: r.name,
            whole: r.whole,
            part: r.part,
            valid: r.valid,
            one_expression: r.am == "btree" && r.keys == 1 && r.indkey == "0",
            expression: r.expression,
            partial: r.partial,
        })
        .collect())
}

/// A specification's expression and partial predicate as PostgreSQL
/// renders them. Built on a temporary copy of the claims table in a
/// rolled-back transaction, so the real table is untouched and both sides
/// of the comparison come from the same renderer.
async fn normalise(
    conn: &mut sqlx::PgConnection,
    spec: &IndexSpec,
) -> Result<(Option<String>, Option<String>), PgError> {
    sqlx::raw_sql("BEGIN")
        .execute(&mut *conn)
        .await
        .map_err(classify)?;
    let result: Result<(Option<String>, Option<String>), PgError> = async {
        sqlx::raw_sql(
            "CREATE TEMP TABLE morpholog_index_probe (LIKE morpholog.claims) ON COMMIT DROP",
        )
        .execute(&mut *conn)
        .await
        .map_err(classify)?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE INDEX morpholog_index_probe_ix ON morpholog_index_probe USING btree (({})) WHERE {}",
            spec.expression_sql(),
            spec.partial_predicate_sql()
        )))
        .execute(&mut *conn)
        .await
        .map_err(classify)?;
        let row = sqlx::query(
            "SELECT pg_get_expr(indexprs, indrelid), pg_get_expr(indpred, indrelid)
             FROM pg_index WHERE indexrelid = 'morpholog_index_probe_ix'::regclass",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(classify)?;
        Ok((row.get(0), row.get(1)))
    }
    .await;
    sqlx::raw_sql("ROLLBACK")
        .execute(&mut *conn)
        .await
        .map_err(classify)?;
    result
}

fn classify_spec(
    spec: &IndexSpec,
    normalised: &(Option<String>, Option<String>),
    catalogue: &[CatalogueIndex],
    part: &str,
    split: bool,
) -> (IndexAction, String) {
    let name = spec.index_name();
    // A split table holds the one predicate, so its index says nothing of it.
    let condition = if split { &None } else { &normalised.1 };
    let equivalent = |ix: &CatalogueIndex| {
        ix.one_expression && ix.expression == normalised.0 && ix.partial == *condition
    };
    if let Some(ours) = catalogue.iter().find(|ix| ix.name == name) {
        if ours.whole {
            return (
                IndexAction::Conflict,
                "the index under this name is made over the whole claims table, and Morpholog's \
                 is made on the part that holds the predicate"
                    .to_string(),
            );
        }
        if ours.part != part {
            return (
                IndexAction::Conflict,
                format!(
                    "the index under this name is on morpholog.{}, and the predicate is stored in morpholog.{part}",
                    ours.part
                ),
            );
        }
        if !equivalent(ours) {
            return (
                IndexAction::Conflict,
                format!(
                    "the index under this name is defined as {} where {}, not {} where {}",
                    ours.expression.as_deref().unwrap_or("<no expression>"),
                    ours.partial.as_deref().unwrap_or("<no predicate>"),
                    normalised.0.as_deref().unwrap_or("<no expression>"),
                    condition.as_deref().unwrap_or("<no predicate>")
                ),
            );
        }
        return if ours.valid {
            (IndexAction::Keep, String::new())
        } else {
            (
                IndexAction::RepairInvalid,
                if split {
                    "an interrupted build left some of its parts without one".to_string()
                } else {
                    "an interrupted concurrent build left it invalid".to_string()
                },
            )
        };
    }
    if let Some(external) = catalogue
        .iter()
        .find(|ix| ix.valid && ix.name != name && ix.part == part && equivalent(ix))
    {
        return (
            IndexAction::SatisfiedExternally,
            format!("{} is equivalent and stays unmanaged", external.name),
        );
    }
    (IndexAction::Create, String::new())
}

/// A statistics object as the catalogue describes it, looked up by name in
/// Morpholog's own schema only.
struct CatalogueStatistics {
    /// The table it is on, whether or not that is a part of the claims.
    table: String,
    /// The plain columns it also covers, by name; none for ours.
    columns: Option<String>,
    /// The statistics kinds, as PostgreSQL spells the array: `{e}` for
    /// expression statistics alone.
    kinds: String,
    /// An explicit statistics target; none means the default. A target of
    /// zero collects nothing, so an altered target is never ours.
    target: Option<i32>,
    expressions: Option<Vec<String>>,
}

async fn catalogue_statistics(
    conn: &mut sqlx::PgConnection,
    name: &str,
) -> Result<Option<CatalogueStatistics>, PgError> {
    let row = sqlx::query!(
        r#"SELECT (SELECT relnamespace::regnamespace || '.' || relname FROM pg_class
                    WHERE oid = s.stxrelid) AS "table!",
                  (SELECT string_agg(a.attname::text, ', ' ORDER BY a.attnum)
                   FROM pg_attribute a
                   WHERE a.attrelid = s.stxrelid AND a.attnum = ANY(s.stxkeys)) AS "columns?",
                  s.stxkind::text AS "kinds!",
                  s.stxstattarget::integer AS "target?",
                  pg_get_statisticsobjdef_expressions(s.oid) AS "expressions?"
           FROM pg_statistic_ext s
           WHERE s.stxnamespace = 'morpholog'::regnamespace AND s.stxname = $1"#,
        name
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    Ok(row.map(|r| CatalogueStatistics {
        table: r.table,
        columns: r.columns,
        kinds: r.kinds,
        target: r.target,
        expressions: r.expressions,
    }))
}

/// A statistics specification's expression as PostgreSQL renders it, from
/// a probe on a temporary copy of the claims table in a rolled-back
/// transaction, as the indexes are normalised.
async fn normalise_statistics(
    conn: &mut sqlx::PgConnection,
    spec: &StatisticsSpec,
) -> Result<Option<Vec<String>>, PgError> {
    sqlx::raw_sql("BEGIN")
        .execute(&mut *conn)
        .await
        .map_err(classify)?;
    let result: Result<Option<Vec<String>>, PgError> = async {
        sqlx::raw_sql(
            "CREATE TEMP TABLE morpholog_index_probe (LIKE morpholog.claims) ON COMMIT DROP",
        )
        .execute(&mut *conn)
        .await
        .map_err(classify)?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE STATISTICS pg_temp.morpholog_statistics_probe ON ({}) FROM morpholog_index_probe",
            spec.expression_sql()
        )))
        .execute(&mut *conn)
        .await
        .map_err(classify)?;
        let row = sqlx::query(
            "SELECT pg_get_statisticsobjdef_expressions(oid) FROM pg_statistic_ext
             WHERE stxname = 'morpholog_statistics_probe' AND stxnamespace = pg_my_temp_schema()",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(classify)?;
        Ok(row.get(0))
    }
    .await;
    sqlx::raw_sql("ROLLBACK")
        .execute(&mut *conn)
        .await
        .map_err(classify)?;
    result
}

fn classify_statistics(
    spec: &StatisticsSpec,
    normalised: &Option<Vec<String>>,
    existing: Option<&CatalogueStatistics>,
) -> (StatisticsAction, String) {
    let Some(ours) = existing else {
        return (StatisticsAction::Create, String::new());
    };
    let table = format!("morpholog.{}", spec.part);
    let listed = |expressions: &Option<Vec<String>>| {
        expressions
            .as_ref()
            .map_or_else(|| "no expressions".to_string(), |e| e.join(", "))
    };
    let mut differences = Vec::new();
    if ours.table != table {
        differences.push("it is on another table".to_string());
    }
    if &ours.expressions != normalised {
        differences.push(format!("it covers {}", listed(&ours.expressions)));
    }
    if let Some(columns) = &ours.columns {
        differences.push(format!("it also covers the columns {columns}"));
    }
    if ours.kinds != "{e}" {
        differences.push(format!("its statistics kinds are {}", ours.kinds));
    }
    if let Some(target) = ours.target {
        differences.push(format!(
            "its statistics target is {target}, which `ALTER STATISTICS morpholog.{} SET STATISTICS DEFAULT` restores",
            quote_ident(&spec.name())
        ));
    }
    if differences.is_empty() {
        return (StatisticsAction::Keep, String::new());
    }
    (
        StatisticsAction::Conflict,
        format!(
            "the statistics under this name differ from Morpholog's ({} on {table}, default target): {}",
            listed(normalised),
            differences.join("; ")
        ),
    )
}

/// A programme named in the call, as reconciliation reads it.
struct Named {
    identity: String,
    hash: String,
    needs: BTreeMap<IndexSpec, BTreeSet<(NeedKind, String)>>,
}

impl Named {
    fn specs(&self) -> impl Iterator<Item = &IndexSpec> {
        self.needs.keys()
    }
}

async fn reconcile(
    pool: &PgPool,
    programs: &[&PgProgram],
    apply: bool,
    prune: bool,
) -> Result<ProvisionReport, PgError> {
    check_named_programs(programs)?;
    let mut named: Vec<Named> = programs
        .iter()
        .map(|program| Named {
            identity: program.prepared().program().name.clone(),
            hash: program.prepared().model_hash().to_string(),
            needs: program.index_needs(),
        })
        .collect();
    named.sort_by(|a, b| a.identity.cmp(&b.identity));

    // The lock holder also runs the DDL: concurrent builds cannot run
    // inside a transaction, and the lock keeps provisioning single-writer.
    let mut conn = pool.acquire().await.map_err(classify)?;
    take_reconcile_lock(&mut conn).await?;
    let outcome = reconcile_locked(&mut conn, &named, apply, prune).await;
    release_reconcile_lock(&mut conn).await;
    outcome
}

/// Wait until no other provisioner or move of a predicate runs.
pub(crate) async fn take_reconcile_lock(conn: &mut sqlx::PgConnection) -> Result<(), PgError> {
    // Polled, not a blocking `pg_advisory_lock`: a blocked session holds a
    // snapshot, and a concurrent index build waits for every snapshot to
    // end, which deadlocks. Short separate tries let that build finish.
    let started = std::time::Instant::now();
    loop {
        let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(RECONCILE_LOCK_KEY)
            .fetch_one(&mut *conn)
            .await
            .map_err(classify)?;
        if got {
            return Ok(());
        }
        if started.elapsed() > LOCK_WAIT {
            return Err(PgError::InvalidState(
                "another provisioner has held the index reconciliation lock for over ten minutes"
                    .to_string(),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Explicit, so a pooled connection never hands the lock to another caller.
pub(crate) async fn release_reconcile_lock(conn: &mut sqlx::PgConnection) {
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(RECONCILE_LOCK_KEY)
        .execute(&mut *conn)
        .await;
}

/// The requirements as they will stand once every named programme's
/// requirements are replaced: the named programmes' own specifications,
/// and what the registry records for every other identity. The report,
/// the stale sets and the prune all read this one relation.
struct Prospective {
    /// Who requires each specification, by spec digest.
    required: BTreeMap<String, BTreeSet<String>>,
    /// The positions each required specification seeks on, where known: a
    /// named programme's specification says them, a recorded requirement
    /// may, and the managed index of the same specification does.
    position_of: BTreeMap<String, Vec<usize>>,
    /// The predicate each is over, where a named programme or the recorded
    /// requirement says.
    predicate_of: BTreeMap<String, String>,
    /// Outside identities with a requirement whose position none of those
    /// resolve, or whose part: its predicate is not recorded, and some
    /// predicate is stored apart.
    positions_unknown_for: Vec<String>,
}

impl Prospective {
    fn required_by(&self, digest: &str) -> Vec<String> {
        self.required
            .get(digest)
            .map(|identities| identities.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Who requires each statistics object, over the specifications whose
    /// positions are known. One over a predicate nobody names is on the
    /// shared part.
    fn required_statistics(&self, parts: &Parts) -> BTreeMap<StatisticsSpec, BTreeSet<String>> {
        let mut required: BTreeMap<StatisticsSpec, BTreeSet<String>> = BTreeMap::new();
        for (digest, identities) in &self.required {
            if let Some(positions) = self.position_of.get(digest) {
                let part = match self.predicate_of.get(digest) {
                    // Its indexes have no condition, so PostgreSQL
                    // estimates from them.
                    Some(predicate) if matches!(parts.place(predicate), Place::Split(_)) => {
                        continue;
                    }
                    Some(predicate) => parts.holding(predicate),
                    None => crate::compiled::SHARED_PART,
                };
                required
                    .entry(StatisticsSpec {
                        positions: positions.clone(),
                        part: part.to_string(),
                    })
                    .or_default()
                    .extend(identities.iter().cloned());
            }
        }
        required
    }
}

async fn prospective_requirements(
    conn: &mut sqlx::PgConnection,
    named: &[Named],
    parts: &Parts,
) -> Result<Prospective, PgError> {
    let identities: Vec<String> = named.iter().map(|p| p.identity.clone()).collect();
    // A subquery, not an outer join: the cache's nullability inference
    // reads the planner's plan, and an outer join's plan changes with
    // the rows, which made the committed cache differ from a checked one.
    let outside = sqlx::query!(
        r#"SELECT r.program_identity AS "identity!", r.spec_digest AS "digest!",
                  r.positions AS "recorded?",
                  (SELECT m.positions FROM morpholog.managed_index m
                    WHERE m.spec_digest = r.spec_digest) AS "managed?",
                  r.predicate_name AS "predicate?"
           FROM morpholog.index_requirement r
           WHERE NOT (r.program_identity = ANY($1))"#,
        &identities,
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    let mut required: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut position_of: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut predicate_of: BTreeMap<String, String> = BTreeMap::new();
    // Positions decide what a prune drops, so every source that knows
    // them for a specification must say the same; a disagreement is
    // refused before any change rather than settled by whichever came
    // first.
    let mut learn = |digest: &str, positions: &[i32], source: &str| -> Result<(), PgError> {
        let positions = positions
            .iter()
            .map(|p| usize::try_from(*p))
            .collect::<Result<Vec<usize>, _>>()
            .map_err(|_| {
                PgError::InvalidState(format!(
                    "the {source} of specification {digest} records positions {positions:?}"
                ))
            })?;
        match position_of.insert(digest.to_string(), positions.clone()) {
            Some(known) if known != positions => Err(PgError::InvalidState(format!(
                "specification {digest} seeks on positions {known:?}, but the {source} records {positions:?}; \
                 provisioning refuses to drop anything until the registry agrees with itself"
            ))),
            _ => Ok(()),
        }
    };
    for program in named {
        for spec in program.specs() {
            required
                .entry(spec.digest())
                .or_default()
                .insert(program.identity.clone());
            let positions: Vec<i32> = spec.positions.iter().map(|p| *p as i32).collect();
            learn(&spec.digest(), &positions, "named programme")?;
            predicate_of.insert(spec.digest(), spec.predicate.to_string());
        }
    }
    for row in &outside {
        required
            .entry(row.digest.clone())
            .or_default()
            .insert(row.identity.clone());
        if let Some(positions) = &row.managed {
            learn(&row.digest, positions, "managed index")?;
        }
        if let Some(positions) = &row.recorded {
            learn(&row.digest, positions, "recorded requirement")?;
        }
        if let Some(predicate) = &row.predicate {
            predicate_of.insert(row.digest.clone(), predicate.clone());
        }
    }
    let positions_unknown_for: Vec<String> = outside
        .iter()
        .filter(|row| {
            !position_of.contains_key(&row.digest)
                || !(parts.all_shared() || predicate_of.contains_key(&row.digest))
        })
        .map(|row| row.identity.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(Prospective {
        required,
        position_of,
        predicate_of,
        positions_unknown_for,
    })
}

/// Every statistics object under Morpholog's exact naming in its schema,
/// whatever its definition.
pub(crate) async fn managed_statistics(
    conn: &mut sqlx::PgConnection,
) -> Result<BTreeSet<StatisticsSpec>, PgError> {
    let objects = sqlx::query!(
        r#"SELECT stxname AS "name!",
                  (SELECT relname FROM pg_class WHERE oid = stxrelid) AS "table!",
                  pg_get_statisticsobjdef_expressions(oid) AS "expressions?"
           FROM pg_statistic_ext
           WHERE stxnamespace = 'morpholog'::regnamespace AND stxname LIKE 'morpholog\_cs\_%'"#
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    Ok(objects
        .iter()
        .filter_map(|row| {
            StatisticsSpec::of_object(
                &row.name,
                &row.table,
                row.expressions.as_deref().unwrap_or_default(),
            )
        })
        .collect())
}

/// The statistics the recorded programmes require, and whether every
/// requirement says what it seeks on.
pub(crate) async fn recorded_statistics(
    conn: &mut sqlx::PgConnection,
    parts: &Parts,
) -> Result<(BTreeSet<StatisticsSpec>, bool), PgError> {
    let recorded = prospective_requirements(conn, &[], parts).await?;
    Ok((
        recorded.required_statistics(parts).into_keys().collect(),
        recorded.positions_unknown_for.is_empty(),
    ))
}

/// What in the named programmes needs `spec`, from the same map that put
/// it in the plan.
fn needed_by(named: &[Named], spec: &IndexSpec) -> Vec<IndexNeed> {
    let mut needs: Vec<IndexNeed> = named
        .iter()
        .flat_map(|p| {
            p.needs
                .get(spec)
                .into_iter()
                .flatten()
                .map(|(kind, name)| IndexNeed {
                    program: p.identity.clone(),
                    kind: *kind,
                    name: name.clone(),
                })
        })
        .collect();
    needs.sort();
    needs.dedup();
    needs
}

async fn reconcile_locked(
    conn: &mut sqlx::PgConnection,
    named: &[Named],
    apply: bool,
    prune: bool,
) -> Result<ProvisionReport, PgError> {
    let specs: Vec<IndexSpec> = named
        .iter()
        .flat_map(|p| p.specs().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let parts = parts(conn).await?;
    let prospective = prospective_requirements(conn, named, &parts).await?;
    let required_by = |digest: &str| prospective.required_by(digest);

    let catalogue = catalogue(conn).await?;
    // Every object some programme is known to require, and every one under
    // Morpholog's name: an object is fully known from its positions, so
    // another programme's is reconciled here too.
    let required_statistics = prospective.required_statistics(&parts);
    let statistics_specs: BTreeSet<StatisticsSpec> = required_statistics
        .keys()
        .cloned()
        .chain(managed_statistics(conn).await?)
        .collect();
    let mut statistics = Vec::with_capacity(statistics_specs.len());
    for spec in &statistics_specs {
        let normalised = normalise_statistics(conn, spec).await?;
        let existing = catalogue_statistics(conn, &spec.name()).await?;
        let (found, mut detail) = classify_statistics(spec, &normalised, existing.as_ref());
        let required_by: Vec<String> = required_statistics
            .get(spec)
            .map(|identities| identities.iter().cloned().collect())
            .unwrap_or_default();
        let action = match found {
            StatisticsAction::Conflict => StatisticsAction::Conflict,
            StatisticsAction::Create => StatisticsAction::Create,
            _ if !required_by.is_empty() => StatisticsAction::Keep,
            _ if !prospective.positions_unknown_for.is_empty() => {
                detail = format!(
                    "required by no programme known; kept while positions are unknown for {}",
                    prospective.positions_unknown_for.join(", ")
                );
                StatisticsAction::Keep
            }
            _ => {
                detail = "required by no programme; `--prune` drops it".to_string();
                StatisticsAction::Stale
            }
        };
        statistics.push(StatisticsPlanEntry {
            action,
            statistics_name: spec.name(),
            positions: spec.positions.clone(),
            expression_sql: spec.expression_sql(),
            detail,
            required_by,
        });
    }
    let mut entries = Vec::with_capacity(specs.len());
    for spec in &specs {
        let normalised = normalise(conn, spec).await?;
        let split = is_split(&parts, spec);
        let (action, detail) = classify_spec(
            spec,
            &normalised,
            &catalogue,
            parts.holding(spec.predicate.as_str()),
            split,
        );
        entries.push(IndexPlanEntry {
            action,
            index_name: spec.index_name(),
            predicate: spec.predicate.to_string(),
            positions: spec.positions.clone(),
            representation: SEEK_REPRESENTATION,
            expression_sql: spec.expression_sql(),
            partial_predicate_sql: if split {
                String::new()
            } else {
                spec.partial_predicate_sql()
            },
            detail,
            required_by: required_by(&spec.digest()),
            needed_by: needed_by(named, spec),
        });
    }

    // Managed indexes no named programme requires: stale when nobody else
    // does either, required elsewhere otherwise.
    let current: BTreeSet<String> = specs.iter().map(IndexSpec::digest).collect();
    let managed = sqlx::query!(
        r#"SELECT m.spec_digest AS "digest!", m.index_name AS "index_name!",
                  m.predicate_name AS "predicate!", m.positions AS "positions!",
                  m.representation AS "representation!"
           FROM morpholog.managed_index m
           ORDER BY m.index_name"#,
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    let mut stale = Vec::new();
    let mut required_elsewhere = Vec::new();
    for row in managed {
        if current.contains(&row.digest) {
            continue;
        }
        let elsewhere = required_by(&row.digest);
        if elsewhere.is_empty() {
            stale.push(row);
        } else {
            required_elsewhere.push(RequiredElsewhere {
                index_name: row.index_name,
                required_by: elsewhere,
            });
        }
    }

    // Fail closed. A conflict means an index under Morpholog's name differs
    // from the specification. Reconciling around it would drop a
    // programme's requirement, and a later prune could then drop the
    // operator's index as stale. Nothing is applied; the report says why.
    let applied = apply
        && !entries.iter().any(|e| e.action == IndexAction::Conflict)
        && !statistics
            .iter()
            .any(|s| s.action == StatisticsAction::Conflict);
    if applied {
        for (spec, entry) in specs.iter().zip(&entries) {
            match entry.action {
                IndexAction::Create | IndexAction::RepairInvalid if is_split(&parts, spec) => {
                    build_over_parts(conn, spec, parts.holding(spec.predicate.as_str())).await?;
                }
                IndexAction::RepairInvalid => {
                    drop_concurrently(conn, &entry.index_name).await?;
                    sqlx::raw_sql(sqlx::AssertSqlSafe(
                        spec.create_sql(parts.holding(spec.predicate.as_str())),
                    ))
                    .execute(&mut *conn)
                    .await
                    .map_err(classify)?;
                }
                IndexAction::Create => {
                    sqlx::raw_sql(sqlx::AssertSqlSafe(
                        spec.create_sql(parts.holding(spec.predicate.as_str())),
                    ))
                    .execute(&mut *conn)
                    .await
                    .map_err(classify)?;
                }
                IndexAction::Keep
                | IndexAction::SatisfiedExternally
                | IndexAction::Conflict
                | IndexAction::Stale => {}
            }
        }
        for (spec, entry) in statistics_specs.iter().zip(&statistics) {
            if entry.action == StatisticsAction::Create {
                sqlx::raw_sql(sqlx::AssertSqlSafe(spec.create_sql()))
                    .execute(&mut *conn)
                    .await
                    .map_err(classify)?;
            }
        }
        // Statistics over an expression index exist only from the first
        // ANALYZE after it is built. Without them the planner cannot tell
        // a selective key from one every row shares. Every applied run
        // analyzes, so an index adopted or kept from an earlier run that
        // stopped short has them too.
        sqlx::raw_sql("ANALYZE morpholog.claims")
            .execute(&mut *conn)
            .await
            .map_err(classify)?;
        // Record every managed specification, then replace every named
        // programme's requirement set whole, all in one transaction and
        // before any drop: a prune never sees some programmes replaced and
        // others not. The sets include specifications an operator's index
        // satisfies, so a requirement outlives the index serving it. Runs
        // on the held connection; the session lock outlives the
        // transaction.
        let mut tx = sqlx::Connection::begin(&mut *conn)
            .await
            .map_err(classify)?;
        for (spec, entry) in specs.iter().zip(&entries) {
            if !matches!(
                entry.action,
                IndexAction::Keep | IndexAction::Create | IndexAction::RepairInvalid
            ) {
                continue;
            }
            sqlx::query!(
                "INSERT INTO morpholog.managed_index
                    (spec_digest, index_name, predicate_name, positions, representation,
                     expression_sql, partial_predicate)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (spec_digest) DO NOTHING",
                spec.digest(),
                spec.index_name(),
                spec.predicate.as_str(),
                &spec
                    .positions
                    .iter()
                    .map(|p| *p as i32)
                    .collect::<Vec<i32>>(),
                SEEK_REPRESENTATION,
                spec.expression_sql(),
                spec.partial_predicate_sql(),
            )
            .execute(&mut *tx)
            .await
            .map_err(classify_checked_query)?;
        }
        for program in named {
            sqlx::query!(
                "DELETE FROM morpholog.index_requirement WHERE program_identity = $1",
                program.identity
            )
            .execute(&mut *tx)
            .await
            .map_err(classify_checked_query)?;
            for spec in program.specs() {
                sqlx::query!(
                    "INSERT INTO morpholog.index_requirement
                        (program_identity, spec_digest, program_hash, positions, predicate_name)
                     VALUES ($1, $2, $3, $4, $5)",
                    program.identity,
                    spec.digest(),
                    program.hash,
                    &spec
                        .positions
                        .iter()
                        .map(|p| *p as i32)
                        .collect::<Vec<i32>>(),
                    spec.predicate.as_str(),
                )
                .execute(&mut *tx)
                .await
                .map_err(classify_checked_query)?;
            }
        }
        tx.commit().await.map_err(classify)?;
    }

    let mut pruned = Vec::new();
    for row in stale {
        let representation = match row.representation.as_str() {
            SEEK_REPRESENTATION => SEEK_REPRESENTATION,
            "numeric" => "numeric",
            "jsonb" => "jsonb",
            "quantity_amount" => "quantity_amount",
            _ => "text",
        };
        if applied && prune {
            drop_managed(conn, &row.index_name, &row.digest).await?;
            sqlx::query!(
                "DELETE FROM morpholog.managed_index WHERE index_name = $1",
                row.index_name
            )
            .execute(&mut *conn)
            .await
            .map_err(classify_checked_query)?;
            pruned.push(row.index_name.clone());
        }
        entries.push(IndexPlanEntry {
            action: IndexAction::Stale,
            index_name: row.index_name,
            predicate: row.predicate,
            positions: row.positions.iter().map(|p| *p as usize).collect(),
            representation,
            expression_sql: String::new(),
            partial_predicate_sql: String::new(),
            detail: if applied && prune {
                "required by no programme; dropped".to_string()
            } else {
                "required by no programme; `--prune` drops it".to_string()
            },
            required_by: Vec::new(),
            needed_by: Vec::new(),
        });
    }
    entries.sort_by(|a, b| a.index_name.cmp(&b.index_name));
    if applied && prune {
        for entry in &mut statistics {
            if entry.action == StatisticsAction::Stale {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "DROP STATISTICS IF EXISTS morpholog.{}",
                    quote_ident(&entry.statistics_name)
                )))
                .execute(&mut *conn)
                .await
                .map_err(classify)?;
                entry.detail = "required by no programme; dropped".to_string();
                pruned.push(entry.statistics_name.clone());
            }
        }
    }

    Ok(ProvisionReport {
        programs: named
            .iter()
            .map(|p| ProvisionedProgram {
                identity: p.identity.clone(),
                hash: p.hash.clone(),
            })
            .collect(),
        entries,
        statistics,
        required_elsewhere,
        positions_unknown_for: prospective.positions_unknown_for,
        dry_run: !apply,
        prune,
        applied,
        pruned,
    })
}

/// The audit log's index for history reads: one GIN index over every
/// recorded operation, which a history view's containment condition and
/// its lookups' read through, so a read scales with the history it returns
/// rather than with the log. Built by `provision indexes --history`. It is
/// a deployment's choice, not a programme's requirement, so it is
/// reconciled against the catalogue alone, by this reserved name, and no
/// run prunes it.
pub const HISTORY_INDEX: &str = "morpholog_audit_operations";

/// What a `--history` run planned and did for [`HISTORY_INDEX`].
#[derive(Debug, Clone)]
pub struct HistoryIndexEntry {
    pub index_name: String,
    pub action: IndexAction,
    /// For an operator to read; nothing to decide on.
    pub detail: String,
}

impl HistoryIndexEntry {
    pub fn is_current(&self) -> bool {
        matches!(
            self.action,
            IndexAction::Keep | IndexAction::SatisfiedExternally
        )
    }
}

/// Plan [`HISTORY_INDEX`] and change nothing.
pub async fn plan_history_index(pool: &PgPool) -> Result<HistoryIndexEntry, PgError> {
    let mut conn = pool.acquire().await.map_err(classify)?;
    classify_history_index(&mut conn).await
}

/// Build [`HISTORY_INDEX`] if it is missing, and rebuild it if an
/// interrupted build left it invalid; a conflicting definition under its
/// name is reported and left alone. Concurrent, so the log stays writable.
pub async fn provision_history_index(pool: &PgPool) -> Result<HistoryIndexEntry, PgError> {
    let mut conn = pool.acquire().await.map_err(classify)?;
    let entry = classify_history_index(&mut conn).await?;
    let create = format!(
        "CREATE INDEX CONCURRENTLY {} ON morpholog.audit USING gin (operations jsonb_path_ops)",
        quote_ident(HISTORY_INDEX)
    );
    match entry.action {
        IndexAction::Create => {}
        IndexAction::RepairInvalid => drop_concurrently(&mut conn, HISTORY_INDEX).await?,
        _ => return Ok(entry),
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(create))
        .execute(&mut *conn)
        .await
        .map_err(classify)?;
    Ok(entry)
}

async fn classify_history_index(
    conn: &mut sqlx::PgConnection,
) -> Result<HistoryIndexEntry, PgError> {
    let rows = sqlx::query!(
        r#"SELECT c.relname AS "name!",
                  i.indisvalid AS "valid!",
                  am.amname = 'gin'
                      AND i.indnkeyatts = 1
                      AND i.indexprs IS NULL
                      AND i.indpred IS NULL
                      AND (SELECT a.attname FROM pg_attribute a
                           WHERE a.attrelid = i.indrelid AND a.attnum = i.indkey[0]) = 'operations'
                      AND (SELECT o.opcname FROM pg_opclass o WHERE o.oid = i.indclass[0])
                          = 'jsonb_path_ops'
                      AS "equivalent!"
           FROM pg_index i
           JOIN pg_class c ON c.oid = i.indexrelid
           JOIN pg_am am ON am.oid = c.relam
           WHERE i.indrelid = 'morpholog.audit'::regclass"#
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    let entry = |action, detail: String| HistoryIndexEntry {
        index_name: HISTORY_INDEX.to_string(),
        action,
        detail,
    };
    if let Some(ours) = rows.iter().find(|r| r.name == HISTORY_INDEX) {
        return Ok(if !ours.equivalent {
            entry(
                IndexAction::Conflict,
                "the index under this name is not a GIN index over operations jsonb_path_ops"
                    .to_string(),
            )
        } else if ours.valid {
            entry(IndexAction::Keep, String::new())
        } else {
            entry(
                IndexAction::RepairInvalid,
                "an interrupted concurrent build left it invalid".to_string(),
            )
        });
    }
    if let Some(external) = rows.iter().find(|r| r.valid && r.equivalent) {
        return Ok(entry(
            IndexAction::SatisfiedExternally,
            format!("{} is equivalent and stays unmanaged", external.name),
        ));
    }
    Ok(entry(IndexAction::Create, String::new()))
}

fn is_split(parts: &Parts, spec: &IndexSpec) -> bool {
    matches!(parts.place(spec.predicate.as_str()), Place::Split(_))
}

/// Build `spec` over a split predicate, or carry on where a build stopped.
/// PostgreSQL makes no index over several parts without holding up their
/// writers, so each part's is built by itself, concurrently, and joined to
/// the whole. The whole is valid once every part's is joined.
async fn build_over_parts(
    conn: &mut sqlx::PgConnection,
    spec: &IndexSpec,
    table: &str,
) -> Result<(), PgError> {
    let whole = spec.index_name();
    briefly(conn, &spec.create_over_parts_sql(table)).await?;
    // `built?`: a part that has none yet.
    let parts = sqlx::query!(
        r#"SELECT p.relname AS "part!", x.indisvalid AS "built?"
           FROM pg_partition_tree(('morpholog.' || $1)::regclass) t
           JOIN pg_class p ON p.oid = t.relid
           LEFT JOIN pg_class n ON n.relnamespace = p.relnamespace
                AND n.relname = replace(p.relname, $1, $3)
           LEFT JOIN pg_index x ON x.indexrelid = n.oid
           WHERE t.isleaf
             AND NOT EXISTS (SELECT FROM pg_index j JOIN pg_inherits h ON h.inhrelid = j.indexrelid
                              WHERE j.indrelid = p.oid
                                AND h.inhparent = ('morpholog.' || quote_ident($2))::regclass)
           ORDER BY p.relname"#,
        table,
        whole,
        spec.part_prefix(),
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    for row in parts {
        let name = row.part.replace(table, &spec.part_prefix());
        if row.built == Some(false) {
            drop_concurrently(conn, &name).await?;
        }
        if row.built != Some(true) {
            let build = spec.create_on_part_sql(&name, &row.part);
            sqlx::raw_sql(sqlx::AssertSqlSafe(build))
                .execute(&mut *conn)
                .await
                .map_err(classify)?;
        }
        briefly(
            conn,
            &format!(
                "ALTER INDEX morpholog.{} ATTACH PARTITION morpholog.{}",
                quote_ident(&whole),
                quote_ident(&name)
            ),
        )
        .await?;
    }
    let valid = sqlx::query_scalar!(
        r#"SELECT indisvalid AS "valid!" FROM pg_index
           WHERE indexrelid = ('morpholog.' || quote_ident($1))::regclass"#,
        whole
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    if !valid {
        return Err(PgError::InvalidState(format!(
            "morpholog.{whole} is joined on every part and still not valid: an index on one of them \
             is broken. `REINDEX INDEX CONCURRENTLY` mends it"
        )));
    }
    Ok(())
}

/// Run what needs a lock that writers would wait behind, but only for a
/// moment: it gives up quickly and asks again, so nobody queues for long.
async fn briefly(conn: &mut sqlx::PgConnection, sql: &str) -> Result<(), PgError> {
    let policy = LockPolicy::default();
    let bounded = format!(
        "BEGIN; SET LOCAL lock_timeout = '{}ms'; {sql}; COMMIT",
        policy.timeout.as_millis()
    );
    let mut attempt = 0;
    loop {
        let done = sqlx::raw_sql(sqlx::AssertSqlSafe(bounded.clone()))
            .execute(&mut *conn)
            .await;
        let Err(err) = done else { return Ok(()) };
        sqlx::raw_sql("ROLLBACK")
            .execute(&mut *conn)
            .await
            .map_err(classify)?;
        attempt += 1;
        if !lock_timed_out(&err) {
            return Err(classify(err));
        }
        if attempt >= policy.attempts {
            return Err(PgError::LockNotAcquired {
                statement: sql.to_string(),
                attempts: policy.attempts,
            });
        }
        tokio::time::sleep(policy.delay(attempt)).await;
    }
}

/// Drop an index nothing requires, with what a stopped build over parts
/// left beside it.
async fn drop_managed(
    conn: &mut sqlx::PgConnection,
    name: &str,
    digest: &str,
) -> Result<(), PgError> {
    let over_parts = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT FROM pg_class WHERE relnamespace = 'morpholog'::regnamespace
                                                AND relname = $1 AND relkind = 'I') AS "over_parts!""#,
        name
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    if over_parts {
        // Not concurrently: PostgreSQL refuses that for an index over parts.
        briefly(conn, &format!("DROP INDEX morpholog.{}", quote_ident(name))).await?;
    } else {
        drop_concurrently(conn, name).await?;
    }
    // Asked even where the index is gone: a run may have stopped after that.
    let left = sqlx::query_scalar!(
        r#"SELECT relname AS "name!" FROM pg_class
           WHERE relnamespace = 'morpholog'::regnamespace AND relkind = 'i'
             AND starts_with(relname, $1 || '_')"#,
        IndexSpec::part_prefix_of(digest)
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    for name in left {
        drop_concurrently(conn, &name).await?;
    }
    Ok(())
}

async fn drop_concurrently(conn: &mut sqlx::PgConnection, name: &str) -> Result<(), PgError> {
    // The only dynamic part is the name, quoted like every generated view.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP INDEX CONCURRENTLY IF EXISTS morpholog.{}",
        quote_ident(name)
    )))
    .execute(&mut *conn)
    .await
    .map_err(classify)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(index: IndexAction, statistics: StatisticsAction) -> ProvisionReport {
        ProvisionReport {
            programs: Vec::new(),
            entries: vec![IndexPlanEntry {
                action: index,
                index_name: "morpholog_ci_x".to_string(),
                predicate: "P".to_string(),
                positions: vec![0],
                representation: "key",
                expression_sql: String::new(),
                partial_predicate_sql: String::new(),
                detail: String::new(),
                required_by: Vec::new(),
                needed_by: Vec::new(),
            }],
            statistics: vec![StatisticsPlanEntry {
                action: statistics,
                statistics_name: "morpholog_cs_0".to_string(),
                positions: vec![0],
                expression_sql: String::new(),
                detail: String::new(),
                required_by: Vec::new(),
            }],
            required_elsewhere: Vec::new(),
            positions_unknown_for: Vec::new(),
            dry_run: true,
            prune: false,
            applied: false,
            pruned: Vec::new(),
        }
    }

    /// Current means nothing to do: an index kept or satisfied by another,
    /// a statistics object kept. Every other action is outstanding.
    #[test]
    fn current_is_nothing_left_to_do() {
        for index in [IndexAction::Keep, IndexAction::SatisfiedExternally] {
            assert!(
                report(index, StatisticsAction::Keep).is_current(),
                "{index}"
            );
        }
        for index in [
            IndexAction::Create,
            IndexAction::RepairInvalid,
            IndexAction::Stale,
            IndexAction::Conflict,
        ] {
            assert!(
                !report(index, StatisticsAction::Keep).is_current(),
                "{index}"
            );
        }
        for statistics in [
            StatisticsAction::Create,
            StatisticsAction::Stale,
            StatisticsAction::Conflict,
        ] {
            assert!(
                !report(IndexAction::Keep, statistics).is_current(),
                "{statistics}"
            );
        }
    }
}
