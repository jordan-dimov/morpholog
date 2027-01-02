use crate::audit::Operation;
use crate::audit::REPLAY_CHUNK;
use crate::audit_pages::{AuditPages, ReplayPages, ReplayRow};
use crate::checkpoints::TreeVerification;
use crate::claims::ClaimRead;
use crate::error::{PgError, classify, classify_checked_query};
use crate::history::{
    HistoryCheck, HistoryVerdict, LegacyDisagreement, ReplayConflict, RespeltClaim, sort_key,
};
use crate::propose::{
    REJECTION_KIND_BIND, REJECTION_KIND_EMIT, REJECTION_KIND_INVARIANT, REJECTION_KIND_REQUIRE,
};
use crate::replay::{EffectKind, Replay, RowEffect, Upkeep};
use crate::role_rebindings::RoleRebindings;
use crate::txn::{TxIsolation, begin_isolated_tx, begin_record_tx};
use crate::witnesses::WitnessesReport;
use jiff::Timestamp;
use jiff_sqlx::ToSqlx;
use morpholog_core::{
    ClaimInstance, CoverageReport, CoverageTracker, PredicateName, RefusalKind, State,
    ValidatedProgram,
};
use serde::Serialize;
use sqlx::{Connection, PgPool};
use std::collections::HashMap;
use uuid::Uuid;
/// The outcome of replaying the audit log against the claims table.
///
/// The claims table and the audit log are independent records of one
/// history. Replaying the log must land on the same claim set, each claim
/// admitted by the same transition; a difference means one was modified
/// outside the runtime.
///
/// Serialises with a `status` tag.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum VerifyOutcome {
    /// Replay reproduces the claims table exactly.
    Consistent {
        /// Transitions replayed: every audit row but the activation's
        /// control rows, which `tree_size` counts.
        transitions: i64,
        /// Currently-admitted claims confirmed.
        claims: usize,
    },
    /// Replay reproduces the claims table, and the history held a claim in
    /// two spellings on the way: a defect of the binaries before semantics
    /// version 11, not tampering. While both were held, a rule checked in
    /// SQL counted the claim twice, so a decision in that time may be
    /// wrong. It does not pass: `rehearse` names what would be decided
    /// otherwise, and the rules the record breaks now.
    Respelt {
        transitions: i64,
        claims: usize,
        /// In log order, whether or not the claim is still admitted.
        respelt: Vec<RespeltClaim>,
    },
    /// Everything holds except the legacy history, written before the log
    /// had one order: replayed from what it proposed, it does not reach
    /// the baseline the activation record names. Overlapping writers
    /// could commit something other than what they proposed, so this is
    /// uncertainty about that history, not evidence of tampering. Later
    /// transitions never settle it. It does not pass.
    Indeterminate {
        transitions: i64,
        claims: usize,
        /// Claims the baseline holds, each with its admitter, that the
        /// legacy replay does not hold with the same admitter.
        legacy_only_in_baseline: Vec<ClaimRead>,
        /// Claims the legacy replay holds, each with its admitter, that the
        /// baseline does not hold with the same admitter.
        legacy_only_in_replay: Vec<ClaimRead>,
        /// As [`VerifyOutcome::Respelt`] lists them, when there are any.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        respelt: Vec<RespeltClaim>,
    },
    /// The two records disagree, or the log contradicts itself.
    Divergent {
        /// Claims present in the claims table that replaying the audit
        /// log does not produce - out-of-band inserts or edits.
        only_in_claims_table: Vec<ClaimInstance>,
        /// Claims the audit log says should be current but the claims
        /// table lacks - out-of-band deletes or edits.
        only_in_replay: Vec<ClaimInstance>,
        /// Rows whose record contradicts the history before them or the
        /// claims table, in log order.
        conflicts: Vec<ReplayConflict>,
        /// As [`VerifyOutcome::Respelt`] lists them, when there are any:
        /// known, and not what makes the records disagree.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        respelt: Vec<RespeltClaim>,
    },
}

/// The claims table held against the one the log rebuilds, a row at a
/// time, so the two are never both in memory. A row agrees when the log
/// has the same claim, digit for digit, from the same transition.
pub(crate) struct AgainstTheLog {
    /// Its table loses each row the claims table turns out to hold.
    history: HistoryVerdict,
    claims: usize,
    only_in_claims_table: Vec<ClaimRead>,
    /// As the log has them, each with who the claims table says admitted
    /// it.
    admitted_otherwise: Vec<(ClaimRead, Uuid)>,
}

impl AgainstTheLog {
    pub(crate) fn new(mut history: HistoryVerdict) -> Self {
        // The claims table is keyed by value, so it has been merged.
        history.table.merge();
        AgainstTheLog {
            claims: history.table.len(),
            history,
            only_in_claims_table: Vec::new(),
            admitted_otherwise: Vec::new(),
        }
    }

    /// The next row of the claims table.
    pub(crate) fn push(&mut self, claim: ClaimInstance, asserted_in: Uuid) {
        match self.history.table.remove_row(&claim) {
            None => (self.only_in_claims_table).push(ClaimRead { claim, asserted_in }),
            Some(by) if by == asserted_in => {}
            Some(by) => {
                let logged = ClaimRead {
                    claim,
                    asserted_in: by,
                };
                self.admitted_otherwise.push((logged, asserted_in));
            }
        }
    }

    /// The verdict, once every row has been pushed.
    pub(crate) fn finish(self) -> VerifyOutcome {
        let HistoryVerdict {
            transitions,
            table: unmatched,
            legacy_disagreement,
            respelt,
            mut conflicts,
        } = self.history;
        let claims = self.claims;
        let in_order = |row: &ClaimRead| (sort_key(&row.claim), row.asserted_in);
        let mut only_in_claims_table = self.only_in_claims_table;
        only_in_claims_table.sort_by_cached_key(in_order);
        let mut admitted_otherwise = self.admitted_otherwise;
        admitted_otherwise.sort_by_cached_key(|(row, _)| in_order(row));
        for (ClaimRead { claim, asserted_in }, recorded) in admitted_otherwise {
            conflicts.push(ReplayConflict {
                transition_id: asserted_in,
                detail: format!(
                    "admits {} {}, which the claims table says {recorded} admitted",
                    claim.predicate,
                    serde_json::to_string(&claim.args).unwrap_or_default()
                ),
            });
        }
        let only_in_replay = unmatched.rows();
        if !conflicts.is_empty() || !only_in_claims_table.is_empty() || !only_in_replay.is_empty() {
            let claims_of = |rows: Vec<ClaimRead>| rows.into_iter().map(|row| row.claim).collect();
            return VerifyOutcome::Divergent {
                only_in_claims_table: claims_of(only_in_claims_table),
                only_in_replay: claims_of(only_in_replay),
                conflicts,
                respelt,
            };
        }
        match legacy_disagreement {
            Some(LegacyDisagreement {
                only_in_baseline,
                only_in_replay,
            }) => VerifyOutcome::Indeterminate {
                transitions,
                claims,
                legacy_only_in_baseline: only_in_baseline,
                legacy_only_in_replay: only_in_replay,
                respelt,
            },
            None if !respelt.is_empty() => VerifyOutcome::Respelt {
                transitions,
                claims,
                respelt,
            },
            None => VerifyOutcome::Consistent {
                transitions,
                claims,
            },
        }
    }
}

/// The `morpholog audit verify` envelope: the replay verdict (claims vs
/// audit log) and the tree verdict (Merkle tree vs checkpoints), plus what
/// the lists of split predicates are held to when there are any, the
/// view-surface verdict when requested and the witness report when any
/// checkpoint has witnesses. Serialised with [`Self::passes`] first; field
/// order is the wire contract.
#[derive(Debug, Clone)]
pub struct VerifyReport {
    pub replay: VerifyOutcome,
    pub tree: TreeVerification,
    /// Absent when no predicate is split.
    pub lists: Option<ListsVerification>,
    pub views: Option<ViewsVerification>,
    pub witnesses: Option<WitnessesReport>,
    /// Login-role names seen under a new OID in the checkpointed rows.
    /// Reported only when the tree is intact, and never a failure.
    pub role_rebindings: RoleRebindings,
}

impl VerifyReport {
    /// Whether this verification passed under the checks it was asked
    /// for: replay reproduces the claims, the tree is intact, the lists say
    /// where the claims are, the view surface (when checked) was not
    /// tampered with, and no witness was judged invalid. An unsealed surface has nothing to contradict, so it
    /// passes. The exit code and the serialised `passes` are both this.
    pub fn passes(&self) -> bool {
        matches!(self.replay, VerifyOutcome::Consistent { .. })
            && matches!(self.tree, TreeVerification::Intact { .. })
            && !matches!(self.lists, Some(ListsVerification::Differ { .. }))
            && !matches!(self.views, Some(ViewsVerification::Tampered { .. }))
            && self.witnesses.as_ref().is_none_or(WitnessesReport::passes)
    }
}

impl Serialize for VerifyReport {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            passes: bool,
            replay: &'a VerifyOutcome,
            tree: &'a TreeVerification,
            #[serde(skip_serializing_if = "Option::is_none")]
            lists: Option<&'a ListsVerification>,
            #[serde(skip_serializing_if = "Option::is_none")]
            views: Option<&'a ViewsVerification>,
            #[serde(skip_serializing_if = "Option::is_none")]
            witnesses: Option<&'a WitnessesReport>,
            role_rebindings: &'a RoleRebindings,
        }
        Wire {
            passes: self.passes(),
            replay: &self.replay,
            tree: &self.tree,
            lists: self.lists.as_ref(),
            views: self.views.as_ref(),
            witnesses: self.witnesses.as_ref(),
            role_rebindings: &self.role_rebindings,
        }
        .serialize(serializer)
    }
}

/// The lists that say where the claims of split predicates are, held to the
/// claims. A difference says that they disagree. It does not say why, or
/// which earlier decisions it touched. Bringing the predicate back to the
/// shared part and splitting it again makes its lists anew.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum ListsVerification {
    /// Every list has a row for each claim, the right one, and no other.
    /// `rows` counts them in all lists: a claim has one in each list of its
    /// predicate.
    Exact { rows: i64 },
    /// The predicates whose lists disagree with their claims, by name.
    Differ { predicates: Vec<ListDifference> },
}

/// How far one predicate's lists are from its claims. Whole rows are
/// compared, so one that gives a claim the wrong place counts on both sides.
/// Both counts are 0 where a list is gone and the predicate has no claims.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListDifference {
    pub predicate: PredicateName,
    /// Rows the claims give and the lists lack.
    pub missing: i64,
    /// Rows the lists hold and the claims do not give, repeats included.
    pub extra: i64,
}

/// Hold the lists of every split predicate to its claims, or `None` when
/// none is split.
///
/// The layout, the claims and the lists are read in one `REPEATABLE READ
/// READ ONLY` snapshot that no move can come into. What a list should hold
/// is worked out from the claims alone.
pub async fn verify_lists(pool: &PgPool) -> Result<Option<ListsVerification>, PgError> {
    let mut tx = begin_isolated_tx(pool, TxIsolation::RepeatableReadReadOnly).await?;
    let parts = crate::storage::parts(&mut tx).await?;
    let mut split = parts.split().peekable();
    if split.peek().is_none() {
        return Ok(None);
    }
    let (mut rows, mut predicates) = (0, Vec::new());
    for (predicate, split) in split {
        let Some(list) = split.list(predicate) else {
            continue;
        };
        let found = sqlx::query!(
            r#"SELECT to_regclass('morpholog.' || $1) IS NOT NULL AS "there!",
                      (SELECT count(*) FROM pg_inherits
                        WHERE inhparent = to_regclass('morpholog.' || $1)) AS "fields!""#,
            list
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(classify_checked_query)?;
        // Asked apart from the rows: with no claims, a list that is gone
        // lacks none, and the next claim still needs it.
        let whole = usize::try_from(found.fields) == Ok(split.listed.len());
        let sql = split.compare_lists(predicate, found.there.then_some(&list));
        // Audited for AssertSqlSafe: the predicate is a quoted literal, and
        // the rest is made from its digest and from field positions.
        let (held, missing, extra): (i64, i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .fetch_one(&mut *tx)
            .await
            .map_err(classify)?;
        rows += held;
        if !whole || missing > 0 || extra > 0 {
            predicates.push(ListDifference {
                predicate: predicate.into(),
                missing,
                extra,
            });
        }
    }
    tx.commit().await.map_err(classify)?;
    Ok(Some(if predicates.is_empty() {
        ListsVerification::Exact { rows }
    } else {
        ListsVerification::Differ { predicates }
    }))
}

/// The verdict over a generated SQL view surface: the seal recorded at
/// apply time (each view's `pg_get_viewdef` hashed as it was created)
/// against a live re-read. A view redefined in place under the same name
/// passes the inventory but not this.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ViewsVerification {
    /// Every catalogued view (and the catalogue itself) has a seal, a
    /// live definition, and the two hashes agree.
    Intact { views_checked: u64 },
    /// The surface disagrees with its seal: `mismatched` names views
    /// whose live definition no longer hashes to the sealed value;
    /// `missing` names views the surface expects but that lack a seal
    /// row or a live definition (dropped, replaced by a table, or
    /// unsealed out of band).
    Tampered {
        mismatched: Vec<String>,
        missing: Vec<String>,
    },
    /// No seal table in the schema: the views predate sealing or were
    /// never applied. Nothing to compare - visible, not a failure.
    NotSealed,
}

/// Verify the generated view surface in `schema`. Cross-checks the
/// intended inventory (`_morpholog_catalog`), the seal
/// (`_morpholog_view_defs`), and the live views: a view missing from
/// any leg is named, so deleting a seal row hides nothing.
pub async fn verify_views(pool: &PgPool, schema: &str) -> Result<ViewsVerification, PgError> {
    let mut tx = pool.begin().await.map_err(classify)?;
    // A definition's text depends on the search path it is read under, so
    // it is read under the one it was sealed under.
    // Audited for AssertSqlSafe: only a crate constant is interpolated.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET LOCAL search_path = {}",
        crate::sql_views::SEAL_SEARCH_PATH
    )))
    .execute(&mut *tx)
    .await
    .map_err(classify)?;
    let sealed_exists = sqlx::query_scalar!(
        r#"SELECT EXISTS (
             SELECT 1 FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'r'
           ) AS "sealed!""#,
        schema,
        crate::sql_views::VIEW_DEFS_TABLE,
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(classify_checked_query)?;
    if !sealed_exists {
        return Ok(ViewsVerification::NotSealed);
    }

    // The schema is a runtime input, so these reads cannot be
    // compile-checked; it is quoted by the generator's own rule.
    let sealed_sql = format!(
        "SELECT view_name, definition_sha256 FROM {}.{}",
        crate::sql_quote::quote_ident(schema),
        crate::sql_quote::quote_ident(crate::sql_views::VIEW_DEFS_TABLE),
    );
    // Audited for AssertSqlSafe: only a caller's schema name and a crate
    // constant are interpolated, both through `quote_ident`.
    let sealed: HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(sealed_sql))
            .fetch_all(&mut *tx)
            .await
            .map_err(classify)?
            .into_iter()
            .collect();

    let mut missing: Vec<String> = Vec::new();
    let mut intended: Vec<String>;
    let catalog_live = live_view_hash(&mut tx, schema, crate::sql_views::CATALOG_VIEW).await?;
    if catalog_live.is_some() {
        let catalog_sql = format!(
            "SELECT DISTINCT view_name FROM {}.{}",
            crate::sql_quote::quote_ident(schema),
            crate::sql_quote::quote_ident(crate::sql_views::CATALOG_VIEW),
        );
        // Audited: same shape as the sealed-table read above.
        // In a savepoint: a read that fails here leaves the rest to be read.
        let mut inner = tx.begin().await.map_err(classify)?;
        let names = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(catalog_sql))
            .fetch_all(&mut *inner)
            .await;
        inner.rollback().await.map_err(classify)?;
        intended = match names {
            Ok(names) => names,
            // A catalogue without a readable `view_name` column is
            // tampering, not an operational failure: fall back to the
            // seal's inventory and let the hash check name it. Anything
            // else stays an error.
            Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("42703") => {
                sealed.keys().cloned().collect()
            }
            Err(sqlx::Error::ColumnDecode { .. } | sqlx::Error::ColumnNotFound(_)) => {
                sealed.keys().cloned().collect()
            }
            Err(e) => return Err(classify(e)),
        };
    } else {
        // The catalogue itself is gone: name it, and fall back to the
        // seal's own inventory so its views are still checked.
        missing.push(crate::sql_views::CATALOG_VIEW.to_string());
        intended = sealed.keys().cloned().collect();
    }
    intended.push(crate::sql_views::CATALOG_VIEW.to_string());
    intended.sort();
    intended.dedup();

    let mut mismatched: Vec<String> = Vec::new();
    let mut views_checked: u64 = 0;
    for name in &intended {
        match (
            sealed.get(name),
            live_view_hash(&mut tx, schema, name).await?,
        ) {
            (Some(sealed_hash), Some(live_hash)) if *sealed_hash == live_hash => {
                views_checked += 1;
            }
            (Some(_), Some(_)) => mismatched.push(name.clone()),
            _ if missing.contains(name) => {}
            _ => missing.push(name.clone()),
        }
    }
    if mismatched.is_empty() && missing.is_empty() {
        Ok(ViewsVerification::Intact { views_checked })
    } else {
        mismatched.sort();
        missing.sort();
        Ok(ViewsVerification::Tampered {
            mismatched,
            missing,
        })
    }
}

/// Which pass of `audit verify` is reading the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyPass {
    /// Replaying every transition to rebuild the claims.
    Replay,
    /// Recomputing the Merkle tree up to the latest checkpoint.
    Tree,
}

/// How far a pass has read: rows done out of the rows it will read.
/// Reported after each page, so a long verification can say it is
/// working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyProgress {
    pub pass: VerifyPass,
    pub done: u64,
    pub total: u64,
}

/// The live definition hash of one view, as the seal records it:
/// `sha256(pg_get_viewdef(oid, true))`. `None` when no view of that name
/// exists in the schema.
async fn live_view_hash(
    conn: &mut sqlx::PgConnection,
    schema: &str,
    view: &str,
) -> Result<Option<String>, PgError> {
    sqlx::query_scalar!(
        r#"SELECT encode(sha256(convert_to(pg_get_viewdef(c.oid, true), 'UTF8')), 'hex') AS "hash!"
           FROM pg_catalog.pg_class c
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
           WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'v'"#,
        schema,
        view,
    )
    .fetch_optional(conn)
    .await
    .map_err(classify_checked_query)
}
/// Report, per invariant of `program`, whether its antecedent ever bound
/// and whether it ever refused a real proposal: "which rules have done
/// work?" and "which have said no?". Replays the audit log through a
/// [`CoverageTracker`], then counts the rejection log into it. See
/// `morpholog_core::coverage` for the verdicts.
///
/// One `SERIALIZABLE READ ONLY DEFERRABLE` transaction reads everything:
/// it waits for a safe snapshot, then reads with no SSI footprint.
///
/// Cost: one pass over the log, plus a state snapshot and antecedent
/// evaluation for each transition whose delta touches a tracked
/// antecedent. An offline auditor command, not a hot path.
pub async fn coverage_replay(
    pool: &PgPool,
    program: &ValidatedProgram<'_>,
) -> Result<CoverageReport, PgError> {
    let mut tx = begin_record_tx(pool, TxIsolation::SerializableReadOnlyDeferrable).await?;
    let mut tracker = CoverageTracker::new(program);
    let needs_pre = tracker.needs_pre_state();
    // The ordinary upkeep: this fold copies its state after a row when a
    // rule reads the previous one.
    let mut replay = Replay::new(Upkeep::Ordinary);
    // The previous transition's state, kept only when some antecedent uses
    // pre(...). Otherwise, and before the first transition, it is empty,
    // never absent, so pre(...) evaluates rather than errors.
    let mut pre_state = State::from_claims(Vec::new());
    // Paged inside the snapshot: one chunk in memory at a time.
    let mut pages = ReplayPages::new(None);
    loop {
        let rows = pages.next(&mut tx).await?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let semantics_version = row.semantics_version();
            let ReplayRow {
                transition_id,
                transformation_name,
                asserted_claims: asserted_json,
                retracted_claims: retracted_json,
                operations,
                act_ordinal,
                ..
            } = row;
            let asserted: Vec<ClaimInstance> = serde_json::from_value(asserted_json)?;
            let retracted: Vec<ClaimInstance> = serde_json::from_value(retracted_json)?;
            let operations: Option<Vec<Operation>> =
                operations.map(serde_json::from_value).transpose()?;
            let kind = EffectKind::of(
                &transformation_name,
                Some(act_ordinal.cast_unsigned()),
                &retracted,
                &asserted,
                operations.as_deref(),
            );
            let activation = kind.is_control();
            let delta: std::collections::BTreeSet<PredicateName> = retracted
                .iter()
                .chain(asserted.iter())
                .map(|c| c.predicate.clone())
                .collect();
            replay.apply(&RowEffect {
                transition_id,
                semantics_version,
                kind,
            });
            if activation {
                continue;
            }
            // Rules the change cannot fire are skipped inside observe;
            // the transition still counts.
            tracker
                .observe(
                    replay.state(),
                    &pre_state,
                    &delta,
                    &transition_id.to_string(),
                    &transformation_name,
                )
                .map_err(PgError::Kernel)?;
            if needs_pre {
                pre_state = replay.state().clone();
            }
        }
    }
    // Second pass: the rejection log, in the same snapshot so refusals
    // and committed history describe one moment. Counting only.
    struct RejRow {
        rejection_id: Uuid,
        transformation_name: String,
        kind: String,
        rule: String,
        rejected_at: Timestamp,
    }
    let mut rej_cursor: Option<(Timestamp, Uuid)> = None;
    loop {
        let rows: Vec<RejRow> = match &rej_cursor {
            None => {
                sqlx::query_as!(
                    RejRow,
                    "SELECT rejection_id, transformation_name, kind, rule, rejected_at
                     FROM morpholog.rejections
                     ORDER BY rejected_at, rejection_id
                     LIMIT $1",
                    REPLAY_CHUNK,
                )
                .fetch_all(&mut *tx)
                .await
            }
            Some((after_at, after_id)) => {
                sqlx::query_as!(
                    RejRow,
                    "SELECT rejection_id, transformation_name, kind, rule, rejected_at
                     FROM morpholog.rejections
                     WHERE (rejected_at, rejection_id) > ($2, $3)
                     ORDER BY rejected_at, rejection_id
                     LIMIT $1",
                    REPLAY_CHUNK,
                    after_at.to_sqlx(),
                    *after_id,
                )
                .fetch_all(&mut *tx)
                .await
            }
        }
        .map_err(classify)?;
        let Some(last) = rows.last() else {
            break;
        };
        rej_cursor = Some((last.rejected_at, last.rejection_id));
        let exhausted = (rows.len() as i64) < REPLAY_CHUNK;
        for row in rows {
            let kind = match row.kind.as_str() {
                REJECTION_KIND_INVARIANT => RefusalKind::Invariant,
                REJECTION_KIND_REQUIRE => RefusalKind::Require,
                REJECTION_KIND_BIND => RefusalKind::Bind,
                REJECTION_KIND_EMIT => RefusalKind::Emit,
                other => {
                    return Err(PgError::InvalidState(format!(
                        "rejection {} records kind `{other}`, which this binary does not know",
                        row.rejection_id
                    )));
                }
            };
            tracker.observe_rejection(
                kind,
                &row.rule,
                &row.transformation_name,
                &row.rejection_id.to_string(),
            );
        }
        if exhausted {
            break;
        }
    }
    tx.commit().await.map_err(classify)?;
    Ok(tracker.into_report())
}
/// Replay the audit log to its latest row, checking each row against the
/// history before it, and compare the result with the claims table.
///
/// All reads share one `REPEATABLE READ READ ONLY` snapshot, so a
/// concurrent commit cannot fake a divergence by appearing in one record
/// but not the other. Safe against a live system.
///
/// An empty database is consistent. Divergences are sorted by
/// `(predicate, args)` so the report is deterministic.
pub async fn verify_replay(
    pool: &PgPool,
    on_progress: &mut dyn FnMut(VerifyProgress),
) -> Result<VerifyOutcome, PgError> {
    let mut tx = begin_isolated_tx(pool, TxIsolation::RepeatableReadReadOnly).await?;
    // count(*) is never null, but Postgres cannot prove it.
    let rows = sqlx::query!(r#"SELECT count(*) AS "count!" FROM morpholog.audit"#)
        .fetch_one(&mut *tx)
        .await
        .map_err(classify_checked_query)?
        .count;
    let total = u64::try_from(rows).unwrap_or(0);
    let mut history = HistoryCheck::default();
    let mut pages = AuditPages::new(None);
    let mut done = 0u64;
    loop {
        let page = pages.next(&mut tx).await?;
        if page.is_empty() {
            break;
        }
        for row in &page {
            history.push(row)?;
        }
        done += page.len() as u64;
        on_progress(VerifyProgress {
            pass: VerifyPass::Replay,
            done,
            total,
        });
    }
    // Keyset over the primary key, so the claims table is paged rather
    // than read in one statement.
    struct ClaimRow {
        predicate_name: String,
        arguments: serde_json::Value,
        arguments_hash: Vec<u8>,
        asserted_in: Uuid,
    }
    let mut against = AgainstTheLog::new(history.finish());
    let mut claims_cursor: Option<(String, Vec<u8>)> = None;
    loop {
        let page: Vec<ClaimRow> = match &claims_cursor {
            None => {
                sqlx::query_as!(
                    ClaimRow,
                    "SELECT predicate_name, arguments, arguments_hash, asserted_in
                     FROM morpholog.claims
                     ORDER BY predicate_name, arguments_hash
                     LIMIT $1",
                    REPLAY_CHUNK,
                )
                .fetch_all(&mut *tx)
                .await
            }
            Some((pred, hash)) => {
                sqlx::query_as!(
                    ClaimRow,
                    "SELECT predicate_name, arguments, arguments_hash, asserted_in
                     FROM morpholog.claims
                     WHERE (predicate_name, arguments_hash) > ($2, $3)
                     ORDER BY predicate_name, arguments_hash
                     LIMIT $1",
                    REPLAY_CHUNK,
                    pred,
                    hash,
                )
                .fetch_all(&mut *tx)
                .await
            }
        }
        .map_err(classify)?;
        let Some(last) = page.last() else {
            break;
        };
        claims_cursor = Some((last.predicate_name.clone(), last.arguments_hash.clone()));
        let exhausted = (page.len() as i64) < REPLAY_CHUNK;
        for row in page {
            let claim = ClaimInstance {
                predicate: PredicateName::from(row.predicate_name),
                args: serde_json::from_value(row.arguments)?,
            };
            against.push(claim, row.asserted_in);
        }
        if exhausted {
            break;
        }
    }
    tx.commit().await.map_err(classify)?;
    Ok(against.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::Table;
    use crate::witnesses::{WitnessStanding, witnesses_judged};
    use morpholog_core::EvalValue;

    fn report(
        replay: VerifyOutcome,
        tree: TreeVerification,
        views: Option<ViewsVerification>,
        witnesses: Option<WitnessStanding>,
    ) -> VerifyReport {
        VerifyReport {
            replay,
            tree,
            lists: None,
            views,
            witnesses: witnesses.map(witnesses_judged),
            role_rebindings: RoleRebindings::NotEvaluated,
        }
    }

    fn consistent() -> VerifyOutcome {
        VerifyOutcome::Consistent {
            transitions: 1,
            claims: 1,
        }
    }

    fn intact() -> TreeVerification {
        TreeVerification::Intact {
            checkpoints: 1,
            tree_size: 1,
            anchor: None,
        }
    }

    fn history(table: Table) -> HistoryVerdict {
        HistoryVerdict {
            transitions: 1,
            table,
            legacy_disagreement: None,
            respelt: Vec::new(),
            conflicts: Vec::new(),
        }
    }

    /// The comparison with both tables in memory, as it was first written.
    fn with_two_tables(log: &Table, live: &Table) -> VerifyOutcome {
        let only_in_claims_table: Vec<_> = (live.lacking(log).into_iter())
            .map(|row| row.claim)
            .filter(|claim| log.admitter(claim).is_none())
            .collect();
        let mut only_in_replay = Vec::new();
        let mut conflicts = Vec::new();
        for ClaimRead { claim, asserted_in } in log.lacking(live) {
            let Some(recorded) = live.admitter(&claim) else {
                only_in_replay.push(claim);
                continue;
            };
            conflicts.push(ReplayConflict {
                transition_id: asserted_in,
                detail: format!(
                    "admits {} {}, which the claims table says {recorded} admitted",
                    claim.predicate,
                    serde_json::to_string(&claim.args).unwrap()
                ),
            });
        }
        if conflicts.is_empty() && only_in_claims_table.is_empty() && only_in_replay.is_empty() {
            return VerifyOutcome::Consistent {
                transitions: 1,
                claims: log.len(),
            };
        }
        VerifyOutcome::Divergent {
            only_in_claims_table,
            only_in_replay,
            conflicts,
            respelt: Vec::new(),
        }
    }

    /// Every pair of tables of three claims, each absent, or held from
    /// either of two transitions in either of two spellings, the claims
    /// table read forwards and backwards: a row at a time gives the report
    /// two tables do.
    #[test]
    fn a_row_at_a_time_gives_the_report_two_tables_do() {
        let held = |figure: i64, state: usize| -> Option<(ClaimInstance, Uuid)> {
            let state = state.checked_sub(1)?;
            let text = format!("{figure}{}", ["", ".0"][state / 2]);
            let claim = ClaimInstance {
                predicate: PredicateName::from("Price"),
                args: vec![EvalValue::Decimal(text.parse().unwrap())],
            };
            Some((claim, Uuid::from_u128(1 + (state % 2) as u128)))
        };
        let tables: Vec<Vec<_>> = (0..125)
            .map(|n| {
                [(3, n % 5), (1, n / 5 % 5), (2, n / 25)]
                    .into_iter()
                    .filter_map(|(figure, state)| held(figure, state))
                    .collect()
            })
            .collect();
        let mut divergent = 0;
        for log in &tables {
            for live in &tables {
                let expected = with_two_tables(&Table::of(log.clone()), &Table::of(live.clone()));
                let expected = serde_json::to_value(expected).unwrap();
                divergent += usize::from(expected["status"] == "divergent");
                for backwards in [false, true] {
                    let mut rows = live.clone();
                    if backwards {
                        rows.reverse();
                    }
                    let mut against = AgainstTheLog::new(history(Table::of(log.clone())));
                    for (claim, by) in rows {
                        against.push(claim, by);
                    }
                    let found = serde_json::to_value(against.finish()).unwrap();
                    assert_eq!(found, expected, "log {log:?}\nlive {live:?}");
                }
            }
        }
        assert_eq!(divergent, 125 * 124, "only a table and itself agree");
    }

    /// Each axis that can fail fails it alone; an unsealed view surface
    /// has nothing to contradict, so it passes.
    #[test]
    fn a_verify_report_passes_only_when_every_checked_axis_holds() {
        assert!(report(consistent(), intact(), None, None).passes());
        for views in [
            ViewsVerification::Intact { views_checked: 2 },
            ViewsVerification::NotSealed,
        ] {
            assert!(report(consistent(), intact(), Some(views), None).passes());
        }
        assert!(
            report(
                consistent(),
                intact(),
                None,
                Some(WitnessStanding::Unverified)
            )
            .passes()
        );

        let over_lists = |lists| VerifyReport {
            lists: Some(lists),
            ..report(consistent(), intact(), None, None)
        };
        assert!(over_lists(ListsVerification::Exact { rows: 0 }).passes());
        for (missing, extra) in [(1, 0), (0, 1)] {
            let predicates = vec![ListDifference {
                predicate: "Placed".into(),
                missing,
                extra,
            }];
            assert!(!over_lists(ListsVerification::Differ { predicates }).passes());
        }

        let divergent = VerifyOutcome::Divergent {
            only_in_claims_table: Vec::new(),
            only_in_replay: Vec::new(),
            conflicts: Vec::new(),
            respelt: Vec::new(),
        };
        let indeterminate = VerifyOutcome::Indeterminate {
            transitions: 1,
            claims: 1,
            legacy_only_in_baseline: Vec::new(),
            legacy_only_in_replay: Vec::new(),
            respelt: Vec::new(),
        };
        let respelt = VerifyOutcome::Respelt {
            transitions: 1,
            claims: 1,
            respelt: Vec::new(),
        };
        let broken = TreeVerification::ChainBroken {
            detail: "a prev link is broken".to_string(),
        };
        let tampered_views = ViewsVerification::Tampered {
            mismatched: vec!["v".to_string()],
            missing: Vec::new(),
        };
        for failing in [
            report(divergent, intact(), None, None),
            report(indeterminate, intact(), None, None),
            report(respelt, intact(), None, None),
            report(consistent(), broken, None, None),
            report(consistent(), intact(), Some(tampered_views), None),
            report(consistent(), intact(), None, Some(WitnessStanding::Invalid)),
        ] {
            assert!(!failing.passes(), "{failing:?}");
            assert_eq!(serde_json::to_value(&failing).unwrap()["passes"], false);
        }
    }
}
