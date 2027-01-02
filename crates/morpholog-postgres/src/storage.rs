//! Where a predicate's claims are kept, and moving them.
//!
//! The claims table is one table to read and several to store. Every
//! predicate starts in the shared part. An operator can give one a part of
//! its own, which has that predicate's indexes and statistics alone, so its
//! reads are planned by what it holds and nobody else's are. That part can
//! be split again by one field (see [`crate::split`]). Where a claim is kept
//! decides nothing: every read and every act goes through the whole.

use std::collections::{BTreeMap, BTreeSet};

use morpholog_core::PreparedProgram;
use sqlx::Connection as _;

use crate::PgPool;
use crate::compiled::{SHARED_PART, StatisticsSpec, short_digest};
use crate::error::{PgError, classify, classify_checked_query};
use crate::indexes::{
    managed_statistics, recorded_statistics, release_reconcile_lock, take_reconcile_lock,
};
use crate::migration_lock::{LockPolicy, lock_timed_out};
use crate::migrations::HAND_TO_THE_OWNER;
use crate::split::Split;
use crate::sql_quote::{quote_ident, quote_literal};

const LOCK_THE_CLAIMS: &str = "LOCK TABLE morpholog.claims IN ACCESS EXCLUSIVE MODE";

/// Where a predicate's claims are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Place {
    Shared,
    /// A part of its own.
    Apart,
    /// A part of its own, split by a field.
    Split(Split),
}

/// The parts that hold one predicate each, by predicate.
pub(crate) struct Parts(BTreeMap<String, (String, Place)>);

impl Parts {
    /// Whether no predicate has a part of its own.
    pub(crate) fn all_shared(&self) -> bool {
        self.0.is_empty()
    }

    /// The table that holds `predicate`.
    pub(crate) fn holding(&self, predicate: &str) -> &str {
        self.0
            .get(predicate)
            .map_or(SHARED_PART, |(table, _)| table.as_str())
    }

    /// The split predicates, by name.
    pub(crate) fn split(&self) -> impl Iterator<Item = (&str, &Split)> {
        self.0
            .iter()
            .filter_map(|(predicate, (_, place))| match place {
                Place::Split(split) => Some((predicate.as_str(), split)),
                Place::Shared | Place::Apart => None,
            })
    }

    pub(crate) fn place(&self, predicate: &str) -> &Place {
        self.0
            .get(predicate)
            .map_or(&Place::Shared, |(_, place)| place)
    }
}

pub(crate) async fn parts(conn: &mut sqlx::PgConnection) -> Result<Parts, PgError> {
    // `predicate!`: the shared part, the one without a list, is left out.
    // `listed!`: an array of a query is empty, never null. The trigger says
    // what should be listed, and the lists are asked too in case it is gone.
    let rows = sqlx::query!(
        r#"SELECT c.relname AS "part!",
                  substring(pg_get_expr(c.relpartbound, c.oid)
                            FROM '^FOR VALUES IN \(''(.*)''\)$') AS "predicate!",
                  pg_get_partkeydef(c.oid) AS "split_by?",
                  ARRAY(SELECT substring(pg_get_expr(f.relpartbound, f.oid) FROM '\((\d+)\)')::int
                          FROM pg_class l JOIN pg_inherits h ON h.inhparent = l.oid
                          JOIN pg_class f ON f.oid = h.inhrelid
                         WHERE l.relnamespace = c.relnamespace
                           AND l.relname = replace(c.relname, 'claims_of_', 'ids_of_')
                        UNION
                        SELECT field::int
                          FROM pg_trigger t, string_to_table(encode(t.tgargs, 'escape'), '\000') field
                         WHERE t.tgrelid = c.oid AND field <> ''
                           AND t.tgname = replace(c.relname, 'claims_of_', 'keep_ids_of_')) AS "listed!"
           FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
           WHERE i.inhparent = 'morpholog.claims'::regclass
             AND pg_get_expr(c.relpartbound, c.oid) <> 'DEFAULT'"#
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    rows.into_iter()
        .map(|r| {
            let place = match r.split_by {
                None => Place::Apart,
                Some(key) => Place::Split(Split::read(&key, &r.listed).ok_or_else(|| {
                    PgError::InvalidState(format!(
                        "morpholog.{} is split in a way this build does not know: {key}",
                        r.part
                    ))
                })?),
            };
            Ok((r.predicate, (r.part, place)))
        })
        .collect::<Result<_, PgError>>()
        .map(Parts)
}

/// A predicate with claims, or with a part of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPredicate {
    pub predicate: String,
    pub claims: i64,
    /// Whether it has a part of its own, split or not.
    pub apart: bool,
}

/// Every predicate the database holds and where, those with most claims
/// first. It counts the claims, so it reads them all.
pub async fn stored_predicates(pool: &PgPool) -> Result<Vec<StoredPredicate>, PgError> {
    let mut conn = pool.acquire().await.map_err(classify)?;
    let parts = parts(&mut conn).await?;
    let mut held: BTreeMap<String, i64> = parts.0.keys().map(|p| (p.clone(), 0)).collect();
    let counted = sqlx::query!(
        r#"SELECT predicate_name, count(*) AS "claims!" FROM morpholog.claims GROUP BY predicate_name"#
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    held.extend(counted.into_iter().map(|r| (r.predicate_name, r.claims)));
    let mut stored: Vec<StoredPredicate> = held
        .into_iter()
        .map(|(predicate, claims)| StoredPredicate {
            apart: parts.0.contains_key(&predicate),
            predicate,
            claims,
        })
        .collect();
    stored.sort_by_key(|s| std::cmp::Reverse(s.claims));
    Ok(stored)
}

/// What moving one predicate does. Everyone who reads or writes claims
/// waits while it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovePlan {
    pub predicate: String,
    /// To a part of its own, or back to the shared one.
    pub apart: bool,
    /// Whether it is there already, and nothing is to be done.
    pub there: bool,
    /// The claims that move.
    pub claims: i64,
    /// The claims that stay in the shared part. PostgreSQL reads them too
    /// when a predicate leaves it, to be sure that none was left behind.
    pub staying: i64,
    /// Indexes on the part it leaves that serve other predicates too, so
    /// they stay there and no longer serve this one.
    pub left_behind: Vec<String>,
}

/// What [`move_predicate`] would do. Changes nothing.
pub async fn plan_move(pool: &PgPool, predicate: &str, apart: bool) -> Result<MovePlan, PgError> {
    let mut conn = pool.acquire().await.map_err(classify)?;
    plan(&mut conn, predicate, &unsplit(apart)).await
}

fn unsplit(apart: bool) -> Place {
    if apart { Place::Apart } else { Place::Shared }
}

async fn plan(
    conn: &mut sqlx::PgConnection,
    predicate: &str,
    to: &Place,
) -> Result<MovePlan, PgError> {
    let parts = parts(conn).await?;
    let from = parts.place(predicate);
    let counted = sqlx::query!(
        r#"SELECT (SELECT count(*) FROM morpholog.claims WHERE predicate_name = $1) AS "claims!",
                  (SELECT count(*) FROM morpholog.claims_shared WHERE predicate_name <> $1) AS "staying!",
                  EXISTS (SELECT 1 FROM morpholog.claim_fields WHERE predicate_name = $1) AS "known!""#,
        predicate
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    let held = *from != Place::Shared;
    if !(counted.known || counted.claims > 0 || held) {
        return Err(PgError::InvalidState(format!(
            "this database knows no predicate `{predicate}`: it learns one from the first act that \
             commits it, or from `morpholog provision baseline`"
        )));
    }
    let there = match (from, to) {
        (Place::Split(is), Place::Split(wanted)) if is.by != wanted.by => {
            return Err(PgError::InvalidState(format!(
                "`{predicate}` is split by another field. Bring it back to the shared part first"
            )));
        }
        (Place::Split(is), Place::Split(wanted)) => wanted.listed.is_subset(&is.listed),
        _ => from == to,
    };
    // A split that lacks only a list stays where it is.
    let leaves = !matches!((from, to), (Place::Split(_), Place::Split(_)));
    let mut left_behind = Vec::new();
    if !there && leaves {
        let part = parts.holding(predicate);
        let (its, others): (Vec<_>, Vec<_>) = indexes_on(conn, part, predicate)
            .await?
            .into_iter()
            .partition(|ix| ix.for_it);
        if let (Place::Split(_), Some(unique)) = (to, its.iter().find(|ix| ix.guards)) {
            return Err(PgError::InvalidState(format!(
                "`{predicate}` cannot be split while it has the unique index {}: PostgreSQL keeps \
                 none over parts chosen by a hash. A `unique by` in the programme says the same \
                 and can be split. Drop the index first",
                unique.name
            )));
        }
        let others = others.into_iter().filter(|ix| held || ix.may_hold_it);
        // What refuses claims must not stop doing so unasked, and the part a
        // predicate leaves for good is dropped with what is on it.
        let (lost, stay): (Vec<_>, Vec<_>) = others.partition(|ix| held || ix.guards);
        let mut kept_from: Vec<String> = lost
            .into_iter()
            .map(|ix| format!("index {}", ix.name))
            .collect();
        kept_from.extend(attached_to(conn, part).await?);
        if !kept_from.is_empty() {
            return Err(PgError::InvalidState(format!(
                "`{predicate}` cannot move while these are on morpholog.{part}, because they would not \
                 go with it: {}. Drop each. An index `WHERE predicate_name = {}`, and with no \
                 other condition, goes with it",
                kept_from.join(", "),
                quote_literal(predicate)
            )));
        }
        left_behind = stay.into_iter().map(|ix| ix.name).collect();
    }
    Ok(MovePlan {
        predicate: predicate.to_string(),
        apart: *to != Place::Shared,
        there,
        claims: counted.claims,
        staying: counted.staying,
        left_behind,
    })
}

/// Give `predicate` a part of its own, or bring it back to the shared one,
/// with its indexes and statistics. All of it is one transaction, so a move
/// that fails or is cancelled has changed nothing.
///
/// It waits for the acts and reads under way, and everyone else waits for
/// it. `policy` bounds how long it asks for that before it gives up.
pub async fn move_predicate(
    pool: &PgPool,
    predicate: &str,
    apart: bool,
    policy: &LockPolicy,
) -> Result<MovePlan, PgError> {
    move_predicate_holding(pool, predicate, &unsplit(apart), policy, async || {}).await
}

/// Split `predicate`, as `prepared` declares it, by the field `by`, with a
/// list for each of `listed`. What another programme had listed stays.
///
/// It asks for the fields to be declared here already, as the programme has
/// them: an act that brings a predicate nobody declared reads all its
/// claims, and so every part, to see that they fit.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no command reaches it until acts find their parts"
    )
)]
pub(crate) async fn split_predicate(
    pool: &PgPool,
    prepared: &PreparedProgram,
    predicate: &str,
    by: &str,
    listed: &[&str],
    policy: &LockPolicy,
) -> Result<MovePlan, PgError> {
    let declares = crate::fit::declares(prepared.program());
    let Some(fields) = declares.get(predicate) else {
        return Err(PgError::InvalidState(format!(
            "the programme keeps no claims of `{predicate}`"
        )));
    };
    let position = |name: &str| {
        let found = (fields.as_array().into_iter().flatten()).position(|f| f["name"] == name);
        found.ok_or_else(|| PgError::InvalidState(format!("`{predicate}` has no field `{name}`")))
    };
    let to = Place::Split(Split {
        by: position(by)?,
        listed: listed
            .iter()
            .map(|f| position(f))
            .collect::<Result<_, _>>()?,
    });
    move_declared(pool, predicate, &to, Some(fields), policy, async || {}).await
}

/// Refuse a predicate whose known fields are not `fields`.
async fn require_declared(
    conn: &mut sqlx::PgConnection,
    predicate: &str,
    fields: &serde_json::Value,
) -> Result<(), PgError> {
    let known = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT FROM morpholog.claim_fields
                           WHERE predicate_name = $1 AND fields = $2 AND replaced_at IS NULL) AS "known!""#,
        predicate,
        fields
    )
    .fetch_one(conn)
    .await
    .map_err(classify_checked_query)?;
    if known {
        return Ok(());
    }
    Err(PgError::InvalidState(format!(
        "`{predicate}` is not declared in this database as the programme has it. \
         `morpholog provision baseline` declares it"
    )))
}

/// [`move_predicate`] held when all is done but the commit.
pub(crate) async fn move_predicate_holding(
    pool: &PgPool,
    predicate: &str,
    to: &Place,
    policy: &LockPolicy,
    before_commit: impl AsyncFnOnce(),
) -> Result<MovePlan, PgError> {
    move_declared(pool, predicate, to, None, policy, before_commit).await
}

/// [`move_predicate_holding`] where `to` was worked out from `fields`.
async fn move_declared(
    pool: &PgPool,
    predicate: &str,
    to: &Place,
    fields: Option<&serde_json::Value>,
    policy: &LockPolicy,
    before_commit: impl AsyncFnOnce(),
) -> Result<MovePlan, PgError> {
    // Its own connection, which closes if this is cancelled and gives the
    // lock up with it.
    let mut conn = pool.acquire().await.map_err(classify)?.detach();
    // An index built for the old part while this ran would be left there.
    take_reconcile_lock(&mut conn).await?;
    let moved = move_locked(&mut conn, predicate, to, fields, policy, before_commit).await;
    release_reconcile_lock(&mut conn).await;
    moved
}

async fn move_locked(
    conn: &mut sqlx::PgConnection,
    predicate: &str,
    to: &Place,
    fields: Option<&serde_json::Value>,
    policy: &LockPolicy,
    before_commit: impl AsyncFnOnce(),
) -> Result<MovePlan, PgError> {
    if let Some(fields) = fields {
        require_declared(conn, predicate, fields).await?;
    }
    let planned = plan(conn, predicate, to).await?;
    if planned.there {
        return Ok(planned);
    }
    let mut attempt = 0;
    let mut tx = loop {
        let mut tx = conn.begin().await.map_err(classify)?;
        if lock_the_claims(&mut tx, policy).await? {
            break tx;
        }
        tx.rollback().await.map_err(classify)?;
        attempt += 1;
        if attempt >= policy.attempts {
            return Err(PgError::LockNotAcquired {
                statement: LOCK_THE_CLAIMS.to_string(),
                attempts: policy.attempts,
            });
        }
        tokio::time::sleep(policy.delay(attempt)).await;
    };
    // Asked and counted again under the lock: a change of the fields, or an
    // act, may have committed since.
    if let Some(fields) = fields {
        require_declared(&mut tx, predicate, fields).await?;
    }
    let planned = plan(&mut tx, predicate, to).await?;
    let held = parts(&mut tx).await?;
    match (held.place(predicate), to) {
        (Place::Split(is), Place::Split(wanted)) => {
            add_lists(&mut tx, predicate, held.holding(predicate), is, wanted).await?;
        }
        (from, _) => relocate(&mut tx, predicate, from, to).await?,
    }
    before_commit().await;
    tx.commit().await.map_err(classify)?;
    Ok(planned)
}

/// The lists `wanted` has and `is` lacks.
async fn add_lists(
    tx: &mut sqlx::PgConnection,
    predicate: &str,
    table: &str,
    is: &Split,
    wanted: &Split,
) -> Result<(), PgError> {
    let missing: BTreeSet<usize> = wanted.listed.difference(&is.listed).copied().collect();
    let both = Split {
        by: is.by,
        listed: is.listed.union(&wanted.listed).copied().collect(),
    };
    let new = is.listed.is_empty();
    run(tx, &both.create_lists(predicate, table, &missing, new)).await?;
    settle_lists(tx, predicate, &both).await?;
    run(tx, HAND_TO_THE_OWNER).await
}

/// Who may use the lists of `split`, and what is in them.
async fn settle_lists(
    tx: &mut sqlx::PgConnection,
    predicate: &str,
    split: &Split,
) -> Result<(), PgError> {
    let Some(list) = split.list(predicate) else {
        return Ok(());
    };
    run(
        tx,
        &format!(
            "{} {} ANALYZE morpholog.{list}",
            for_nobody_else(&list),
            Split::let_readers_read(predicate)
        ),
    )
    .await
}

async fn relocate(
    tx: &mut sqlx::PgConnection,
    predicate: &str,
    from: &Place,
    to: &Place,
) -> Result<(), PgError> {
    let own = format!("claims_of_{}", short_digest(predicate));
    let quoted = quote_literal(predicate);
    let columns = "predicate_name, arguments, asserted_in, asserted_at";
    let left = if *from == Place::Shared {
        SHARED_PART.to_string()
    } else {
        // Out of the way of the part that takes its place.
        let left = format!("{own}_left");
        run(
            tx,
            &format!(
                "ALTER TABLE morpholog.claims DETACH PARTITION morpholog.{own};
                 ALTER TABLE morpholog.{own} RENAME TO {left}"
            ),
        )
        .await?;
        left
    };
    let indexes = indexes_on(tx, &left, predicate).await?;
    let table = if *to == Place::Shared {
        SHARED_PART
    } else {
        own.as_str()
    };
    let (partition_by, parts, keys) = match to {
        Place::Shared => (String::new(), String::new(), String::new()),
        Place::Apart => (
            String::new(),
            String::new(),
            format!(
                "ALTER TABLE morpholog.{own} ADD PRIMARY KEY (predicate_name, arguments_hash);"
            ),
        ),
        Place::Split(split) => (
            split.partition_by(),
            Split::create_parts(&own),
            Split::key_parts(&own),
        ),
    };
    if *to != Place::Shared {
        run(
            tx,
            &format!(
                "CREATE TABLE morpholog.{own} (LIKE morpholog.{SHARED_PART}
                     INCLUDING DEFAULTS INCLUDING GENERATED INCLUDING CONSTRAINTS) {partition_by};
                 {parts}
                 COMMENT ON TABLE morpholog.{own} IS {};",
                quote_literal(&format!("The claims of {predicate}.")),
            ),
        )
        .await?;
    }
    run(
        tx,
        &format!(
            "INSERT INTO morpholog.{table} ({columns})
                 SELECT {columns} FROM morpholog.{left} WHERE predicate_name = {quoted};"
        ),
    )
    .await?;
    for index in indexes.iter().filter(|ix| ix.for_it) {
        let sql = index.made_on(&left, table, matches!(to, Place::Split(_)))?;
        run(tx, &sql).await?;
    }
    match from {
        Place::Shared => {
            run(
                tx,
                &format!("DELETE FROM morpholog.{left} WHERE predicate_name = {quoted}"),
            )
            .await?;
        }
        Place::Apart => run(tx, &format!("DROP TABLE morpholog.{left}")).await?,
        Place::Split(_) => {
            let lists = Split::drop_lists(predicate);
            run(tx, &format!("DROP TABLE morpholog.{left}; {lists}")).await?;
        }
    }
    if *to != Place::Shared {
        run(
            tx,
            &format!(
                "{keys}
                 CREATE INDEX ON morpholog.{own} (asserted_in);
                 {}
                 ALTER TABLE morpholog.claims ATTACH PARTITION morpholog.{own} FOR VALUES IN ({quoted})",
                for_nobody_else(&own)
            ),
        )
        .await?;
    }
    if let Place::Split(split) = to {
        run(
            tx,
            &split.create_lists(predicate, &own, &split.listed, true),
        )
        .await?;
        settle_lists(tx, predicate, split).await?;
    }
    settle_statistics(tx, predicate).await?;
    run(tx, HAND_TO_THE_OWNER).await?;
    // Before the commit, so that no act is planned without them.
    run(tx, &format!("ANALYZE morpholog.{table}")).await
}

/// A part is reached through the whole. Takes away what the schema's
/// default privileges give on a new table, and on its parts.
fn for_nobody_else(table: &str) -> String {
    format!(
        "DO $$ DECLARE given record; BEGIN
             FOR given IN
                 SELECT DISTINCT c.oid::regclass AS part,
                        CASE a.grantee WHEN 0 THEN 'PUBLIC' ELSE a.grantee::regrole::text END AS grantee
                   FROM pg_class c, aclexplode(c.relacl) a
                  WHERE a.grantee <> c.relowner
                    AND (c.oid = 'morpholog.{table}'::regclass
                         OR c.oid IN (SELECT relid FROM pg_partition_tree('morpholog.{table}')))
             LOOP
                 EXECUTE format('REVOKE ALL ON %s FROM %s CASCADE', given.part, given.grantee);
             END LOOP;
         END $$;"
    )
}

/// Ask for every part of the claims alone, once. Whether it was given.
async fn lock_the_claims(
    tx: &mut sqlx::PgConnection,
    policy: &LockPolicy,
) -> Result<bool, PgError> {
    let asked = format!(
        "SET LOCAL lock_timeout = '{}ms'; {LOCK_THE_CLAIMS}; SET LOCAL lock_timeout = DEFAULT",
        policy.timeout.as_millis()
    );
    match sqlx::raw_sql(sqlx::AssertSqlSafe(asked))
        .execute(&mut *tx)
        .await
    {
        Ok(_) => Ok(true),
        Err(err) if lock_timed_out(&err) => Ok(false),
        Err(err) => Err(classify(err)),
    }
}

/// Make the statistics that what programmes ask of `predicate` needs now,
/// and drop those it needed where it was.
async fn settle_statistics(conn: &mut sqlx::PgConnection, predicate: &str) -> Result<(), PgError> {
    let sought = sqlx::query_scalar!(
        r#"SELECT DISTINCT positions AS "positions!" FROM morpholog.index_requirement
           WHERE predicate_name = $1 AND positions IS NOT NULL"#,
        predicate
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    let sought: BTreeSet<Vec<usize>> = sought
        .iter()
        .map(|ps| ps.iter().filter_map(|p| usize::try_from(*p).ok()).collect())
        .collect();
    let about = |spec: &&StatisticsSpec| sought.contains(&spec.positions);
    let parts = parts(conn).await?;
    let (required, all_known) = recorded_statistics(conn, &parts).await?;
    let held = managed_statistics(conn).await?;
    for spec in required.difference(&held).filter(about) {
        run(conn, &spec.create_sql()).await?;
    }
    if all_known {
        for spec in held.difference(&required).filter(about) {
            let name = quote_ident(&spec.name());
            run(conn, &format!("DROP STATISTICS morpholog.{name}")).await?;
        }
    }
    Ok(())
}

/// An index on one part that Morpholog's own key does not need.
struct PartIndex {
    name: String,
    definition: String,
    /// The condition that lets in the one predicate and nothing else.
    its: String,
    /// It holds the one predicate's claims and no others.
    for_it: bool,
    /// It can hold them, among others.
    may_hold_it: bool,
    /// It refuses claims, or belongs to a constraint that does.
    guards: bool,
}

impl PartIndex {
    /// The statements that make it on `table` and not on `left`. A split
    /// table holds one predicate, and its index no condition: PostgreSQL
    /// estimates nothing from an index that has one.
    fn made_on(&self, left: &str, table: &str, split: bool) -> Result<String, PgError> {
        let on = [
            format!(" ON morpholog.{left} "),
            format!(" ON ONLY morpholog.{left} "),
        ];
        let Some((create, over)) = on.iter().find_map(|on| self.definition.split_once(on)) else {
            return Err(PgError::InvalidState(format!(
                "the index `{}` is not defined on morpholog.{left}: {}",
                self.name, self.definition
            )));
        };
        let condition = format!(" WHERE {}", self.its);
        let over = over.strip_suffix(&condition).unwrap_or(over);
        let condition = if split { "" } else { &condition };
        Ok(format!(
            "DROP INDEX morpholog.{}; {create} ON morpholog.{table} {over}{condition}",
            quote_ident(&self.name)
        ))
    }
}

/// The indexes on `part`, as they concern `predicate`. One made over the
/// whole table is on every part already.
async fn indexes_on(
    conn: &mut sqlx::PgConnection,
    part: &str,
    predicate: &str,
) -> Result<Vec<PartIndex>, PgError> {
    let rows = sqlx::query!(
        r#"SELECT c.relname AS "name!", pg_get_indexdef(c.oid) AS "definition!",
                  coalesce(pg_get_expr(i.indpred, i.indrelid), '') AS "only!",
                  format('(predicate_name = %L::text)', $2::text) AS "its!",
                  i.indisunique AS "unique!", k.oid IS NOT NULL AS "constraint!",
                  i.indrelid = whole.oid AS "on_all_of_it!",
                  whole.relkind = 'p' AS "split!"
           FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
           JOIN pg_class whole ON whole.oid = ('morpholog.' || $1)::regclass
           LEFT JOIN pg_constraint k ON k.conindid = c.oid AND k.conrelid = i.indrelid
           WHERE (i.indrelid = whole.oid
                  OR i.indrelid IN (SELECT relid FROM pg_partition_tree(whole.oid))
                     AND c.relname NOT LIKE 'morpholog\_ci\_%')
             AND NOT i.indisprimary
             AND NOT EXISTS (SELECT 1 FROM pg_inherits h WHERE h.inhrelid = c.oid)
             AND NOT (i.indpred IS NULL AND NOT i.indisunique
                      AND pg_get_indexdef(c.oid) LIKE '%USING btree (asserted\_in)')
           ORDER BY c.relname"#,
        part,
        predicate
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    Ok(rows
        .into_iter()
        .map(|r| PartIndex {
            for_it: !r.constraint
                && r.on_all_of_it
                && (r.only == r.its || (r.split && r.only.is_empty())),
            may_hold_it: r.only == r.its || !names_one_predicate(&r.only),
            name: r.name,
            definition: r.definition,
            its: r.its,
            guards: r.unique || r.constraint,
        })
        .collect())
}

/// Whether an index's condition is `predicate_name = '...'` and nothing
/// more. What any other condition lets in is not worked out: it may hold
/// any predicate.
fn names_one_predicate(condition: &str) -> bool {
    condition
        .strip_prefix("(predicate_name = '")
        .and_then(|rest| rest.strip_suffix("'::text)"))
        .is_some_and(|name| !name.replace("''", "").contains('\''))
}

/// What is attached to `part`, its indexes aside, and would not act on the
/// claims once they are in another: each by the name PostgreSQL gives it.
/// The checks of the shared part are copied to a part made from it, and what
/// is on the whole is on every part.
async fn attached_to(conn: &mut sqlx::PgConnection, part: &str) -> Result<Vec<String>, PgError> {
    sqlx::query_scalar!(
        r#"WITH part AS (SELECT ('morpholog.' || $1)::regclass AS oid
                         UNION SELECT relid FROM pg_partition_tree(('morpholog.' || $1)::regclass)),
                on_it AS (SELECT oid AS part, 'pg_class'::regclass AS class, oid FROM part
                          UNION ALL
                          SELECT t.typrelid, 'pg_type'::regclass, unnest(ARRAY[t.oid, t.typarray])
                            FROM pg_type t WHERE t.typrelid IN (SELECT oid FROM part))
           SELECT DISTINCT pg_describe_object(d.classid, d.objid, d.objsubid) AS "what!"
           FROM on_it JOIN pg_depend d ON d.refclassid = on_it.class AND d.refobjid = on_it.oid
           WHERE d.deptype IN ('n', 'a')
             AND CASE d.classid
                     WHEN 'pg_class'::regclass THEN d.objid NOT IN (
                         SELECT indexrelid FROM pg_index WHERE indrelid = on_it.part)
                         AND d.objid NOT IN (SELECT oid FROM part)
                     WHEN 'pg_constraint'::regclass THEN EXISTS (
                         SELECT FROM pg_constraint k
                          WHERE k.oid = d.objid AND k.contype NOT IN ('p', 'u', 'x') AND k.conparentid = 0
                            AND (k.contype NOT IN ('c', 'n') OR NOT EXISTS (
                                SELECT FROM pg_constraint s
                                 WHERE s.conrelid = 'morpholog.claims_shared'::regclass
                                   AND s.contype = k.contype
                                   AND pg_get_constraintdef(s.oid) = pg_get_constraintdef(k.oid))))
                     WHEN 'pg_trigger'::regclass THEN EXISTS (
                         SELECT FROM pg_trigger t JOIN pg_proc p ON p.oid = t.tgfoid
                          WHERE t.oid = d.objid AND t.tgparentid = 0
                            AND NOT (p.pronamespace = 'morpholog'::regnamespace
                                     AND p.proname LIKE 'keep\_ids\_of\_%'))
                     WHEN 'pg_attrdef'::regclass THEN false
                     WHEN 'pg_statistic_ext'::regclass THEN on_it.part <> 'morpholog.claims_shared'::regclass
                         AND NOT EXISTS (SELECT FROM pg_statistic_ext s
                                          WHERE s.oid = d.objid AND s.stxname LIKE 'morpholog\_cs\_%')
                     ELSE true
                 END
           ORDER BY 1"#,
        part
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)
}

async fn run(conn: &mut sqlx::PgConnection, sql: &str) -> Result<(), PgError> {
    // Audited for AssertSqlSafe: names quoted, or made here from a digest.
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
        .execute(&mut *conn)
        .await
        .map_err(classify)?;
    Ok(())
}
