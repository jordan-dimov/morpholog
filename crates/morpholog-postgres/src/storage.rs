//! Where a predicate's claims are kept, and moving them.
//!
//! The claims table is one table to read and several to store. Every
//! predicate starts in the shared part. An operator can give one a part of
//! its own, which has that predicate's indexes and statistics alone, so its
//! reads are planned by what it holds and nobody else's are. Where a claim
//! is kept decides nothing: every read and every act goes through the
//! whole.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::Connection as _;

use crate::PgPool;
use crate::compiled::{SHARED_PART, StatisticsSpec, short_digest};
use crate::error::{PgError, classify, classify_checked_query};
use crate::indexes::{
    managed_statistics, recorded_statistics, release_reconcile_lock, take_reconcile_lock,
};
use crate::migration_lock::{LockPolicy, lock_timed_out};
use crate::migrations::HAND_TO_THE_OWNER;
use crate::sql_quote::{quote_ident, quote_literal};

const LOCK_THE_CLAIMS: &str = "LOCK TABLE morpholog.claims IN ACCESS EXCLUSIVE MODE";

/// The parts that hold one predicate each, by predicate.
pub(crate) struct Parts(BTreeMap<String, String>);

impl Parts {
    /// Whether no predicate has a part of its own.
    pub(crate) fn all_shared(&self) -> bool {
        self.0.is_empty()
    }

    /// The table that holds `predicate`.
    pub(crate) fn holding(&self, predicate: &str) -> &str {
        self.0.get(predicate).map_or(SHARED_PART, String::as_str)
    }
}

pub(crate) async fn parts(conn: &mut sqlx::PgConnection) -> Result<Parts, PgError> {
    // `predicate!`: the shared part, the one without a list, is left out.
    let rows = sqlx::query!(
        r#"SELECT c.relname AS "part!",
                  substring(pg_get_expr(c.relpartbound, c.oid)
                            FROM '^FOR VALUES IN \(''(.*)''\)$') AS "predicate!"
           FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
           WHERE i.inhparent = 'morpholog.claims'::regclass
             AND pg_get_expr(c.relpartbound, c.oid) <> 'DEFAULT'"#
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    Ok(Parts(
        rows.into_iter().map(|r| (r.predicate, r.part)).collect(),
    ))
}

/// A predicate with claims, or with a part of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPredicate {
    pub predicate: String,
    pub claims: i64,
    /// Whether it has a part of its own.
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
    plan(&mut conn, predicate, apart).await
}

async fn plan(
    conn: &mut sqlx::PgConnection,
    predicate: &str,
    apart: bool,
) -> Result<MovePlan, PgError> {
    let parts = parts(conn).await?;
    let counted = sqlx::query!(
        r#"SELECT (SELECT count(*) FROM morpholog.claims WHERE predicate_name = $1) AS "claims!",
                  (SELECT count(*) FROM morpholog.claims_shared WHERE predicate_name <> $1) AS "staying!",
                  EXISTS (SELECT 1 FROM morpholog.claim_fields WHERE predicate_name = $1) AS "known!""#,
        predicate
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(classify_checked_query)?;
    let held = parts.0.contains_key(predicate);
    if !(counted.known || counted.claims > 0 || held) {
        return Err(PgError::InvalidState(format!(
            "this database knows no predicate `{predicate}`: it learns one from the first act that \
             commits it, or from `morpholog provision baseline`"
        )));
    }
    let mut left_behind = Vec::new();
    if held != apart {
        let part = parts.holding(predicate);
        let others = indexes_on(conn, part, predicate)
            .await?
            .into_iter()
            .filter(|ix| !ix.for_it && (held || ix.may_hold_it));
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
        apart,
        there: held == apart,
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
    move_predicate_holding(pool, predicate, apart, policy, async || {}).await
}

/// [`move_predicate`] held when all is done but the commit.
pub(crate) async fn move_predicate_holding(
    pool: &PgPool,
    predicate: &str,
    apart: bool,
    policy: &LockPolicy,
    before_commit: impl AsyncFnOnce(),
) -> Result<MovePlan, PgError> {
    // Its own connection, which closes if this is cancelled and gives the
    // lock up with it.
    let mut conn = pool.acquire().await.map_err(classify)?.detach();
    // An index built for the old part while this ran would be left there.
    take_reconcile_lock(&mut conn).await?;
    let moved = move_locked(&mut conn, predicate, apart, policy, before_commit).await;
    release_reconcile_lock(&mut conn).await;
    moved
}

async fn move_locked(
    conn: &mut sqlx::PgConnection,
    predicate: &str,
    apart: bool,
    policy: &LockPolicy,
    before_commit: impl AsyncFnOnce(),
) -> Result<MovePlan, PgError> {
    let planned = plan(conn, predicate, apart).await?;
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
    // Counted again under the lock: an act may have committed since.
    let planned = plan(&mut tx, predicate, apart).await?;
    let own = format!("claims_of_{}", short_digest(predicate));
    let (from, to) = if apart {
        (SHARED_PART, own.as_str())
    } else {
        (own.as_str(), SHARED_PART)
    };
    let indexes = indexes_on(&mut tx, from, predicate).await?;
    let quoted = quote_literal(predicate);
    let columns = "predicate_name, arguments, asserted_in, asserted_at";
    if apart {
        run(
            &mut tx,
            &format!(
                "CREATE TABLE morpholog.{own} (LIKE morpholog.{SHARED_PART}
                     INCLUDING DEFAULTS INCLUDING GENERATED INCLUDING CONSTRAINTS);
                 {}
                 COMMENT ON TABLE morpholog.{own} IS {};
                 INSERT INTO morpholog.{own} ({columns})
                     SELECT {columns} FROM morpholog.{SHARED_PART} WHERE predicate_name = {quoted};
                 DELETE FROM morpholog.{SHARED_PART} WHERE predicate_name = {quoted};
                 ALTER TABLE morpholog.{own} ADD PRIMARY KEY (predicate_name, arguments_hash);
                 CREATE INDEX ON morpholog.{own} (asserted_in);",
                for_nobody_else(&own),
                quote_literal(&format!("The claims of {predicate}.")),
            ),
        )
        .await?;
    } else {
        run(
            &mut tx,
            &format!(
                "ALTER TABLE morpholog.claims DETACH PARTITION morpholog.{own};
                 INSERT INTO morpholog.{SHARED_PART} ({columns}) SELECT {columns} FROM morpholog.{own};"
            ),
        )
        .await?;
    }
    for index in indexes.iter().filter(|ix| ix.for_it) {
        let on = format!(" ON morpholog.{from} ");
        let Some((create, over)) = index.definition.split_once(&on) else {
            return Err(PgError::InvalidState(format!(
                "the index `{}` is not defined on morpholog.{from}: {}",
                index.name, index.definition
            )));
        };
        run(
            &mut tx,
            &format!(
                "DROP INDEX morpholog.{}; {create} ON morpholog.{to} {over}",
                quote_ident(&index.name)
            ),
        )
        .await?;
    }
    if apart {
        run(
            &mut tx,
            &format!(
                "ALTER TABLE morpholog.claims ATTACH PARTITION morpholog.{own} FOR VALUES IN ({quoted})"
            ),
        )
        .await?;
    } else {
        run(&mut tx, &format!("DROP TABLE morpholog.{own}")).await?;
    }
    settle_statistics(&mut tx, predicate).await?;
    run(&mut tx, HAND_TO_THE_OWNER).await?;
    // Before the commit, so that no act is planned without them.
    run(&mut tx, &format!("ANALYZE morpholog.{to}")).await?;
    before_commit().await;
    tx.commit().await.map_err(classify)?;
    Ok(planned)
}

/// A part is reached through the whole. Takes away what the schema's
/// default privileges give on a new table.
fn for_nobody_else(part: &str) -> String {
    format!(
        "DO $$ DECLARE given record; BEGIN
             FOR given IN
                 SELECT DISTINCT CASE a.grantee WHEN 0 THEN 'PUBLIC' ELSE a.grantee::regrole::text END AS grantee
                   FROM pg_class c, aclexplode(c.relacl) a
                  WHERE c.oid = 'morpholog.{part}'::regclass AND a.grantee <> c.relowner
             LOOP
                 EXECUTE format('REVOKE ALL ON morpholog.{part} FROM %s CASCADE', given.grantee);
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
    /// It holds the one predicate's claims and no others.
    for_it: bool,
    /// It can hold them, among others.
    may_hold_it: bool,
    /// It refuses claims, or belongs to a constraint that does.
    guards: bool,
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
                  i.indisunique AS "unique!", k.oid IS NOT NULL AS "constraint!"
           FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
           LEFT JOIN pg_constraint k ON k.conindid = c.oid AND k.conrelid = i.indrelid
           WHERE i.indrelid = ('morpholog.' || $1)::regclass AND NOT i.indisprimary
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
            for_it: r.only == r.its && !r.constraint,
            may_hold_it: r.only == r.its || !names_one_predicate(&r.only),
            name: r.name,
            definition: r.definition,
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
        r#"WITH part AS (SELECT ('morpholog.' || $1)::regclass AS oid)
           SELECT DISTINCT pg_describe_object(d.classid, d.objid, d.objsubid) AS "what!"
           FROM part, pg_depend d
           WHERE d.deptype IN ('n', 'a')
             AND CASE d.refclassid
                     WHEN 'pg_class'::regclass THEN d.refobjid = part.oid
                     WHEN 'pg_type'::regclass THEN d.refobjid IN (
                         SELECT unnest(ARRAY[t.oid, t.typarray]) FROM pg_type t WHERE t.typrelid = part.oid)
                     ELSE false
                 END
             AND CASE d.classid
                     WHEN 'pg_class'::regclass THEN d.objid NOT IN (
                         SELECT indexrelid FROM pg_index WHERE indrelid = part.oid)
                     WHEN 'pg_constraint'::regclass THEN EXISTS (
                         SELECT FROM pg_constraint k
                          WHERE k.oid = d.objid AND k.contype NOT IN ('p', 'u', 'x') AND k.conparentid = 0
                            AND (k.contype NOT IN ('c', 'n') OR NOT EXISTS (
                                SELECT FROM pg_constraint s
                                 WHERE s.conrelid = 'morpholog.claims_shared'::regclass
                                   AND s.contype = k.contype
                                   AND pg_get_constraintdef(s.oid) = pg_get_constraintdef(k.oid))))
                     WHEN 'pg_trigger'::regclass THEN EXISTS (
                         SELECT FROM pg_trigger t WHERE t.oid = d.objid AND t.tgparentid = 0)
                     WHEN 'pg_attrdef'::regclass THEN false
                     WHEN 'pg_statistic_ext'::regclass THEN part.oid <> 'morpholog.claims_shared'::regclass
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
