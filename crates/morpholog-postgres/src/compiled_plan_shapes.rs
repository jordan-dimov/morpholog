//! The plan-shape gate on the compiled checks: the indexes the compiler
//! says its SQL can seek on are the ones PostgreSQL actually seeks on.
//! Asserted structurally, not by pinning a plan tree, because the planner
//! may choose any reasonable plan:
//!
//! - **Eligibility.** With unordered scans disabled, a seek on each
//!   required index's extractor uses that index, for every
//!   whole-in-fragment gallery programme. One probe per index, because a
//!   scan uses one index and a lookup filtered on two positions may use
//!   either. This catches an extractor drifting from its index expression.
//! - **Planner regression.** On a populated, ANALYZEd ledger with the
//!   planner left alone, every index an invariant's SQL seeks on at a
//!   join or a literal appears in that invariant's case-bound plan, and
//!   each predicate its case is keyed by is reached through one of the
//!   case's own indexes, since the filter constrains every one and the
//!   planner picks. The JIT cost and the ORDER BY choice are
//!   guarded where they bite (`jit = off` in the check transaction, ORDER
//!   BY over the extractor expressions) and would show here as a missing
//!   index.
//! - **Planner memory.** A check bound to hundreds of cases plans in a
//!   few MB, not the hundreds an `OR` of one arm per case took.
//!
//! There is deliberately no test that every full violation query uses its
//! own indexes: a full uniqueness check is a self-join over the whole
//! predicate, which the planner rightly serves as a hash join of two full
//! scans. The indexes pay in correlated lookups and the case-bound check,
//! which the ledger regression covers.
//!
//! Compiled SQL has no bind parameters, so there is no generic plan to
//! force. `DATABASE_URL`-gated.

use std::collections::BTreeSet;

use morpholog_core::{PreparedProgram, Program};
use morpholog_test_support::{claim_instance, date, dec, subj};
use serde_json::json;
use sqlx::Row as _;

use crate::PgPool;
use crate::compiled::{CaseFilter, CompiledInvariantSet, Stage, compile_invariants};
use crate::compiled_differential::{test_pool, whole_in_fragment};
use crate::derived_differential::{SCHEMA, apply};
use crate::indexes::provision_indexes;
use crate::program::PgProgram;

pub(crate) async fn reset(pool: &PgPool) {
    crate::testing::reset_database(pool)
        .await
        .expect("truncate");
    let ours: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
         WHERE i.indrelid = 'morpholog.claims_shared'::regclass AND c.relname LIKE 'morpholog_ci_%'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    for name in ours {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP INDEX IF EXISTS morpholog.\"{name}\""
        )))
        .execute(pool)
        .await
        .unwrap();
    }
}

/// The indexes a plan seeks through: those named with an index
/// condition. A partial index also serves as a cheap scan of its
/// predicate, which would count as "used" without the condition.
async fn indexes_in_plan(pool: &PgPool, sql: &str, planner_left_alone: bool) -> BTreeSet<String> {
    indexes_in_plan_with(pool, sql, &[], planner_left_alone).await
}

/// As [`indexes_in_plan`], for a statement with bound values: the plan
/// is the one PostgreSQL makes for those values.
async fn indexes_in_plan_with(
    pool: &PgPool,
    sql: &str,
    binds: &[serde_json::Value],
    planner_left_alone: bool,
) -> BTreeSet<String> {
    explained_indexes(pool, "", sql, binds, planner_left_alone).await
}

/// As [`indexes_in_plan`], with `only` the one Morpholog index on the
/// claims table, the rest dropped inside the rolled-back transaction: what
/// an index can serve, whatever else could serve it too.
async fn indexes_in_plan_alone(pool: &PgPool, sql: &str, only: &str) -> BTreeSet<String> {
    let setup = format!(
        "DO $$ DECLARE r record; BEGIN
           FOR r IN SELECT c.relname FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
                    WHERE i.indrelid = 'morpholog.claims_shared'::regclass
                      AND c.relname LIKE 'morpholog\\_ci\\_%' AND c.relname <> '{only}' LOOP
             EXECUTE format('DROP INDEX morpholog.%I', r.relname);
           END LOOP;
         END $$"
    );
    explained_indexes(pool, &setup, sql, &[], false).await
}

async fn explained_indexes(
    pool: &PgPool,
    setup: &str,
    sql: &str,
    binds: &[serde_json::Value],
    planner_left_alone: bool,
) -> BTreeSet<String> {
    let mut tx = pool.begin().await.unwrap();
    if !setup.is_empty() {
        sqlx::raw_sql(sqlx::AssertSqlSafe(setup.to_string()))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    if !planner_left_alone {
        sqlx::raw_sql("SET LOCAL enable_seqscan = off; SET LOCAL enable_bitmapscan = off")
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    let mut query = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {sql}")));
    for value in binds {
        query = query.bind(value.clone());
    }
    let plan: serde_json::Value = query.fetch_one(&mut *tx).await.unwrap().get(0);
    tx.rollback().await.unwrap();
    let mut out = BTreeSet::new();
    fn walk(node: &serde_json::Value, out: &mut BTreeSet<String>) {
        match node {
            serde_json::Value::Object(map) => {
                if let Some(name) = map.get("Index Name").and_then(|v| v.as_str())
                    && map.contains_key("Index Cond")
                {
                    out.insert(name.to_string());
                }
                for v in map.values() {
                    walk(v, out);
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    walk(&plan, &mut out);
    out
}

fn compiled_set(program: &Program) -> CompiledInvariantSet {
    compile_invariants(&program.validated().expect("gallery programme validates"))
        .expect("whole-in-fragment programme compiles")
}

/// Every index the compiler required for an invariant is used in the
/// plan of the check production runs: the one bounded to the cases a
/// posting touches. The whole-state check may lawfully merge or hash
/// its joins instead, since it reads every row anyway.
async fn assert_required_indexes_used(pool: &PgPool, program: &Program, planner_left_alone: bool) {
    let set = compiled_set(program);
    let asserted = vec![
        claim_instance("JournalEntry", &[subj("e_probe"), subj("d1"), subj("p1")]),
        claim_instance(
            "JournalLine",
            &[subj("e_probe"), dec(1), subj("cash"), dec(100), dec(0)],
        ),
        claim_instance("Supersedes", &[subj("e_probe"), subj("e_prior")]),
    ];
    for inv in &set.invariants {
        let sql = inv
            .check_sql(Stage::CaseBound, &asserted, &[])
            .unwrap_or_else(|| panic!("{}: the probe delta touches every ledger rule", inv.name));
        let used = indexes_in_plan(pool, &sql, planner_left_alone).await;
        for spec in &inv.required_indexes {
            let name = spec.index_name();
            assert!(
                used.contains(&name),
                "{}::{}: the case-bound plan does not use {name} ({}[{}] {}); it uses {used:?}",
                program.name,
                inv.name,
                spec.predicate,
                spec.positions_joined(","),
                crate::compiled::SEEK_REPRESENTATION
            );
        }
        // A case keyed by several columns of one predicate is served by
        // whichever of their indexes the optimiser judges enough, as a
        // keyed load is; the predicate must be reached through one of
        // them.
        let case_predicates: BTreeSet<_> = inv.case_indexes.iter().map(|s| &s.predicate).collect();
        for predicate in case_predicates {
            let reached = inv
                .case_indexes
                .iter()
                .filter(|s| &s.predicate == predicate)
                .any(|s| used.contains(&s.index_name()));
            assert!(
                reached,
                "{}::{}: the case-bound plan reaches {predicate} through none of its case indexes; it uses {used:?}",
                program.name, inv.name
            );
        }
    }
}

#[tokio::test]
async fn every_required_index_is_eligible_for_every_whole_in_fragment_programme() {
    let pool = test_pool().await;
    let programmes = whole_in_fragment();
    assert!(!programmes.is_empty());
    for program in programmes {
        reset(&pool).await;
        let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
        populate_for_probes(&pool, &pg.required_indexes()).await;
        provision_indexes(&pool, &[&pg], false).await.unwrap();
        for spec in pg.required_indexes() {
            // The seek spelled as the compiled SQL spells it, against the
            // digests of a literal's key. A specification one position off
            // would build an index this seek cannot use.
            let digest = r#"morpholog.claim_digest(morpholog.value_key_v1('{"type":"subject","value":"probe"}'::jsonb))"#;
            let probe = format!(
                "SELECT 1 FROM morpholog.claims t0 WHERE t0.{} AND ({}) = {}",
                spec.partial_predicate_sql(),
                spec.seek_expression("t0."),
                crate::compiled::keys::joint(spec.positions.iter().map(|_| digest.to_string()))
            );
            let name = spec.index_name();
            let used = indexes_in_plan_alone(&pool, &probe, &name).await;
            assert!(
                used.contains(&name),
                "{}: a seek on {}[{}] {} does not use {name}; it uses {used:?}",
                program.name,
                spec.predicate,
                spec.positions_joined(","),
                crate::compiled::SEEK_REPRESENTATION
            );
        }
    }
}

/// Two hundred distinct rows per indexed predicate, subjects at every
/// position, so a seek is genuinely cheaper rather than a tie on an empty
/// table.
async fn populate_for_probes(pool: &PgPool, specs: &[crate::compiled::IndexSpec]) {
    let mut by_predicate: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for spec in specs {
        let arity = by_predicate.entry(spec.predicate.to_string()).or_default();
        *arity = (*arity).max(spec.positions.iter().max().map_or(0, |p| p + 1));
    }
    for (predicate, arity) in by_predicate {
        let elements: Vec<String> = (0..arity)
            .map(|pos| format!("jsonb_build_object('type','subject','value','p{pos}_' || i)"))
            .collect();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             SELECT '{}', jsonb_build_array({}), $1 FROM generate_series(1, 200) AS i",
            predicate.replace('\'', "''"),
            elements.join(", ")
        )))
        .bind(uuid::Uuid::nil())
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::raw_sql("ANALYZE morpholog.claims")
        .execute(pool)
        .await
        .unwrap();
}

/// Ledger entries laid out as the bench lays them out, plus restatements.
pub(crate) async fn populate_ledger(pool: &PgPool, entries: i64) {
    let nil = uuid::Uuid::nil();
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'JournalEntry',
                jsonb_build_array(
                    jsonb_build_object('type','subject','value','entry_' || i),
                    jsonb_build_object('type','subject','value','d_2026_05_17'),
                    jsonb_build_object('type','subject','value','p_gate')),
                $1
         FROM generate_series(1, $2) AS i",
    )
    .bind(nil)
    .bind(entries)
    .execute(pool)
    .await
    .unwrap();
    for (line, debit, credit, account) in [
        ("1", "100", "0", "account_cash"),
        ("2", "0", "100", "account_revenue"),
    ] {
        sqlx::query(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             SELECT 'JournalLine',
                    jsonb_build_array(
                        jsonb_build_object('type','subject','value','entry_' || i),
                        jsonb_build_object('type','decimal','value',$6::text),
                        jsonb_build_object('type','subject','value',$3::text),
                        jsonb_build_object('type','decimal','value',$4::text),
                        jsonb_build_object('type','decimal','value',$5::text)),
                    $1
             FROM generate_series(1, $2) AS i",
        )
        .bind(nil)
        .bind(entries)
        .bind(account)
        .bind(debit)
        .bind(credit)
        .bind(line)
        .execute(pool)
        .await
        .unwrap();
    }
    // A tenth of the entries restated, so the fork invariant's
    // self-join has rows to seek and the planner has statistics for it.
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Supersedes',
                jsonb_build_array(
                    jsonb_build_object('type','subject','value','entry_' || (i + $2)),
                    jsonb_build_object('type','subject','value','entry_' || i)),
                $1
         FROM generate_series(1, $2 / 10) AS i",
    )
    .bind(nil)
    .bind(entries)
    .execute(pool)
    .await
    .unwrap();
    // Other periods already closed, so a keyed read of whether this one
    // is has rows to pass over: on an empty predicate any access path is
    // free and the planner's pick says nothing.
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'PeriodClosed',
                jsonb_build_array(jsonb_build_object('type','subject','value','p_closed_' || i)),
                $1
         FROM generate_series(1, $2 / 20) AS i",
    )
    .bind(nil)
    .bind(entries)
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql("ANALYZE morpholog.claims")
        .execute(pool)
        .await
        .unwrap();
}

/// Large enough that a seek the planner cannot see is selective loses to
/// a walk of the predicate: that crossover sits near twenty thousand
/// entries, and a smaller ledger passes whether or not it can see it.
const POPULATED: i64 = 20_000;

#[tokio::test]
async fn the_planner_chooses_the_provisioned_indexes_on_a_populated_ledger() {
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_examples::double_entry_ledger::program();
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    // Populated first, then provisioned, as a deployment upgrades: the
    // statistics must come from provisioning's own ANALYZE.
    populate_ledger(&pool, POPULATED).await;
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    assert_required_indexes_used(&pool, &program, true).await;
}

/// A key the probe's case is bounded to, crowding another predicate at the
/// same position: statistics over the position see the value as common,
/// and the selective case check must still seek its case index.
#[tokio::test]
async fn a_case_index_is_still_chosen_where_another_predicate_crowds_the_key() {
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_examples::double_entry_ledger::program();
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Crowd',
                jsonb_build_array(
                    jsonb_build_object('type','subject','value','e_probe'),
                    jsonb_build_object('type','decimal','value',i::text)),
                $1
         FROM generate_series(1, $2) AS i",
    )
    .bind(uuid::Uuid::nil())
    .bind(POPULATED)
    .execute(&pool)
    .await
    .unwrap();
    populate_ledger(&pool, POPULATED).await;
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    assert_required_indexes_used(&pool, &program, true).await;
}

/// A filtered claims read finds its rows through the field's index, and
/// the index changes no answer: a figure of another kind never matches,
/// and a row of another shape always comes back, to be refused (#257).
#[tokio::test]
async fn a_filtered_claims_read_seeks_and_answers_as_it_does_without_an_index() {
    use crate::claims::{ClaimFilter, claims_where_sql, list_claims_where};
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_examples::double_entry_ledger::program();
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    populate_ledger(&pool, POPULATED).await;
    let subject = |v: &str| json!({"type": "subject", "value": v});
    let decimal = |v: &str| json!({"type": "decimal", "value": v});
    for arguments in [
        json!([
            subject("entry_7"),
            subject("x"),
            subject("a"),
            subject("x"),
            decimal("0")
        ]),
        json!([subject("entry_8")]),
        json!([]),
    ] {
        sqlx::query(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             VALUES ('JournalLine', $1, $2)",
        )
        .bind(arguments)
        .bind(uuid::Uuid::nil())
        .execute(&pool)
        .await
        .unwrap();
    }
    let filter = |position: i32, value: serde_json::Value, numeric: bool| ClaimFilter {
        position,
        value,
        numeric,
    };
    let of_entry = filter(0, subject("entry_7"), false);
    let figure = filter(3, decimal("100.0"), true);
    let asked = [
        (vec![of_entry.clone()], 5),
        (vec![of_entry.clone(), figure], 3),
        (vec![filter(0, subject("nobody"), false)], 2),
        (vec![filter(3, decimal("7"), true)], 2),
    ];
    let mut unindexed = Vec::new();
    for (filters, rows) in &asked {
        let found = list_claims_where(&pool, "JournalLine", filters, 5)
            .await
            .unwrap();
        assert_eq!(found.len(), *rows, "{filters:?}");
        unindexed.push(found);
    }
    let sql = claims_where_sql("JournalLine", std::slice::from_ref(&of_entry), 5).unwrap();
    let field = crate::compiled::IndexSpec::new("JournalLine".into(), 0).index_name();
    let used = indexes_in_plan_with(&pool, &sql, std::slice::from_ref(&of_entry.value), true).await;
    assert!(!used.contains(&field), "no index is made yet: {used:?}");

    provision_indexes(&pool, &[&pg], false).await.unwrap();
    let used = indexes_in_plan_with(&pool, &sql, std::slice::from_ref(&of_entry.value), true).await;
    assert!(
        used.contains(&field),
        "the read walks the predicate: {used:?}"
    );
    for ((filters, _), before) in asked.iter().zip(unindexed) {
        let found = list_claims_where(&pool, "JournalLine", filters, 5)
            .await
            .unwrap();
        assert_eq!(found, before, "{filters:?}");
    }
}

/// The loader seeks through the provisioned indexes: on the populated
/// ledger, a posting's keyed load uses at least one managed index per
/// keyed predicate, with an index condition, and spells each predicate as
/// a literal so the partial index's predicate is provable. The optimiser
/// may judge one position's index enough for a pattern with several.
#[tokio::test]
async fn the_loader_seeks_through_the_provisioned_indexes() {
    use crate::propose::{LoadFilter, Reads, compute_load_scope, load_sql};
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_examples::double_entry_ledger::program();
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    populate_ledger(&pool, POPULATED).await;
    let post = program.transformation("post_simple_entry").unwrap();
    let transition = morpholog_core::Transition {
        transformation_name: post.name.clone(),
        args: vec![
            subj("e_probe"),
            date("2026-05-17"),
            subj("account_cash"),
            subj("account_revenue"),
            dec(1),
        ],
        actor: morpholog_test_support::test_actor(),
        decided_at: None,
    };
    for reads in [Reads::BODY, Reads::BodyAndInvariants] {
        let scope = compute_load_scope(&program, post, &transition, reads);
        let (sql, binds) = load_sql(&scope).unwrap();
        let used = indexes_in_plan_with(&pool, &sql, &binds, true).await;
        let required: Vec<crate::compiled::IndexSpec> = pg.required_indexes();
        for (predicate, filter) in &scope.filters {
            assert!(
                sql.contains(&format!("predicate_name = '{predicate}'")),
                "{reads:?}: {predicate} is spelled as a literal"
            );
            if let LoadFilter::Keyed(patterns) = filter {
                let candidates: Vec<String> = required
                    .iter()
                    .filter(|spec| {
                        &spec.predicate == predicate
                            && patterns
                                .iter()
                                .flatten()
                                .any(|(position, _)| spec.positions.contains(position))
                    })
                    .map(crate::compiled::IndexSpec::index_name)
                    .collect();
                assert!(
                    !candidates.is_empty(),
                    "{reads:?}: {predicate} is keyed but no index is required for its positions"
                );
                assert!(
                    candidates.iter().any(|name| used.contains(name)),
                    "{reads:?}: the load of {predicate} seeks no managed index; candidates {candidates:?}, used {used:?}"
                );
            }
        }
    }
}

/// A read keyed by a value a `bind` found is a subquery in the loader's
/// statement. On a populated ledger the planner must still seek the
/// dependent predicate's index with a condition, or the semi-join widens
/// the read to the relation and the key protects nothing.
#[tokio::test]
async fn the_loader_seeks_a_bind_keyed_read_through_its_index() {
    use crate::load_differential::{populate_shipments, shipments_program};
    use crate::propose::{Reads, compute_load_scope, load_sql};
    let pool = test_pool().await;
    reset(&pool).await;
    let program = shipments_program();
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    populate_shipments(&pool, POPULATED).await;
    let ship = program.transformation("ship").unwrap();
    let transition = morpholog_core::Transition {
        transformation_name: ship.name.clone(),
        args: vec![subj("a7")],
        actor: morpholog_test_support::test_actor(),
        decided_at: None,
    };
    let scope = compute_load_scope(&program, ship, &transition, Reads::BODY);
    let (sql, binds) = load_sql(&scope).unwrap();
    assert!(
        sql.contains("= ANY(ARRAY(SELECT"),
        "the stock read is keyed by a subquery's keys: {sql}"
    );
    let plan = analyzed_plan(&pool, &sql, &binds).await;
    let stock = crate::compiled::IndexSpec::new("Stock".into(), 0).index_name();
    assert!(
        executed_index_conditions(&plan).contains(&stock),
        "the stock read seeks no executed index condition on the item: {plan:#}"
    );
    assert_eq!(
        rows_removed_by_filters(&plan),
        0,
        "the load read rows it then discarded: {plan:#}"
    );
}

/// A read keyed by a collection parameter's elements binds one parameter
/// per element. The planner must seek the index at every size, no
/// elements, a few and the thousand the key allows, with no row read and
/// discarded, and at a few elements as a plain index scan, not a bitmap
/// one, since a bitmap scan locks heap pages and a neighbouring row's
/// writer then conflicts.
#[tokio::test]
async fn the_loader_seeks_an_element_keyed_read_through_its_index_at_every_size() {
    use crate::load_differential::{merge_transition, merges_program, populate_merges};
    use crate::propose::{Reads, compute_load_scope, load_sql};
    let pool = test_pool().await;
    reset(&pool).await;
    let program = merges_program();
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    populate_merges(&pool, POPULATED).await;
    let merge = program.transformation("merge").unwrap();
    let stock = crate::compiled::IndexSpec::new("Stock".into(), 0).index_name();
    let big: Vec<String> = (2..=1001).map(|i| format!("i{i}")).collect();
    let big: Vec<&str> = big.iter().map(String::as_str).collect();
    for others in [vec![], vec!["i2", "i3", "i4"], big] {
        let scope = compute_load_scope(
            &program,
            merge,
            &merge_transition("i1", &others),
            Reads::BODY,
        );
        let (sql, binds) = load_sql(&scope).unwrap();
        let plan = analyzed_plan(&pool, &sql, &binds).await;
        assert_eq!(
            rows_returned(&plan),
            1 + others.len() as u64,
            "{} elements: the load returns the target's row and the elements' and nothing else: {plan:#}",
            others.len()
        );
        if others.len() == 3 {
            assert!(
                !plan.to_string().contains("Bitmap"),
                "{} elements: a bitmap scan locks heap pages: {plan:#}",
                others.len()
            );
        }
        assert!(
            executed_index_conditions(&plan).contains(&stock),
            "{} elements: the stock read seeks no executed index condition: {plan:#}",
            others.len()
        );
        assert_eq!(
            rows_removed_by_filters(&plan),
            0,
            "{} elements: the load read rows it then discarded: {plan:#}",
            others.len()
        );
    }
}

/// `EXPLAIN (ANALYZE, FORMAT JSON)` of a statement with its binds, the
/// planner left alone.
async fn analyzed_plan(pool: &PgPool, sql: &str, binds: &[serde_json::Value]) -> serde_json::Value {
    let mut tx = pool.begin().await.unwrap();
    let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, FORMAT JSON) {sql}"
    )));
    for value in binds {
        query = query.bind(value.clone());
    }
    let plan: serde_json::Value = query.fetch_one(&mut *tx).await.unwrap().get(0);
    tx.rollback().await.unwrap();
    plan
}

/// Walk every node of a plan that ran at least once.
fn executed_nodes(
    plan: &serde_json::Value,
    visit: &mut dyn FnMut(&serde_json::Map<String, serde_json::Value>),
) {
    match plan {
        serde_json::Value::Object(map) => {
            let ran = map
                .get("Actual Loops")
                .and_then(serde_json::Value::as_u64)
                .is_none_or(|loops| loops > 0);
            if ran {
                visit(map);
                for v in map.values() {
                    executed_nodes(v, visit);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for v in items {
                executed_nodes(v, visit);
            }
        }
        _ => {}
    }
}

/// The indexes an executed node seeks with a condition. A never-executed
/// subplan's index is not one of them.
fn executed_index_conditions(plan: &serde_json::Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    executed_nodes(plan, &mut |node| {
        if let Some(name) = node.get("Index Name").and_then(|v| v.as_str())
            && node.contains_key("Index Cond")
        {
            out.insert(name.to_string());
        }
    });
    out
}

/// Rows the whole statement returned.
fn rows_returned(plan: &serde_json::Value) -> u64 {
    // A float since PostgreSQL 18, which averages rows over loops.
    let rows = plan[0]["Plan"]["Actual Rows"]
        .as_f64()
        .expect("an analyzed plan reports its rows");
    rows.round() as u64
}

/// Rows the statement read and then dropped, over every executed node.
fn rows_removed_by_filters(plan: &serde_json::Value) -> u64 {
    let mut total = 0;
    executed_nodes(plan, &mut |node| {
        total += node
            .get("Rows Removed by Filter")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
    });
    total
}

/// A rule whose case is keyed by a column no read or join touches: the
/// shape Glasshouse's `delivery_period_is_ordered` has. The case-bound
/// check must seek on that column and leave no relation-level SIRead
/// lock behind, or the bound protects nothing under SERIALIZABLE.
#[tokio::test]
async fn a_case_column_off_the_read_positions_seeks_and_leaves_no_relation_lock() {
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(
        "program bounded
predicate Bounded(item: Subject, amount: Decimal)
invariant non_negative:
    Bounded(item, amount) implies 0 <= amount
transformation record(item, amount):
    admit Bounded(item, amount)
",
    )
    .expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    let required: BTreeSet<(String, Vec<usize>)> = pg
        .required_indexes()
        .iter()
        .map(|s| (s.predicate.to_string(), s.positions.clone()))
        .collect();
    assert!(
        required.contains(&("Bounded".to_string(), vec![1])),
        "the case column is a required index: {required:?}"
    );
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Bounded',
                jsonb_build_array(jsonb_build_object('type', 'subject', 'value', 'item_' || i),
                                  jsonb_build_object('type', 'decimal', 'value', i::text)),
                gen_random_uuid()
         FROM generate_series(1, 5000) i;
         ANALYZE morpholog.claims;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let set = compiled_set(&program);
    let inv = &set.invariants[0];
    let CaseFilter::Bounded(cases) =
        inv.case_filter(&[claim_instance("Bounded", &[subj("item_7"), dec(7)])], &[])
    else {
        panic!("the delta bounds the rule to its case");
    };
    let sql = inv.violation_sql(Some(&cases.filter()), Some(&cases));
    let used = indexes_in_plan(&pool, &sql, true).await;
    assert!(
        used.iter().any(|n| n.starts_with("morpholog_ci_bounded_")),
        "the case-bound plan seeks through a managed index; it uses {used:?}"
    );
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
    let relation_locks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks
          WHERE pid = pg_backend_pid() AND mode = 'SIReadLock' AND locktype = 'relation'
            AND relation = 'morpholog.claims_shared'::regclass",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(
        relation_locks, 0,
        "the case-bound check took a relation lock"
    );
}

const PRICE_CURVE: &str = "program price_curve
predicate PriceFile(file: Subject)
predicate Price(file: Subject, date: Date, slot: Decimal, minute: Decimal, price: Decimal)
    unique by (file, date, slot)
transformation open_file(file):
    require file_new: not PriceFile(file)
    admit PriceFile(file)
transformation set_price(file, date: Date, slot: Decimal, minute: Decimal, price: Decimal):
    require file_open: PriceFile(file)
    admit Price(file, date, slot, minute, price)
";

/// A `unique by` key of several fields: the uniqueness check seeks one
/// index over the key and no other. One file of a month of half-hourly
/// prices, the statistics taken while the table was small, as in a long
/// batch: with an index per field the planner sought on `file`, which
/// every row shares.
#[tokio::test]
async fn a_uniqueness_check_seeks_its_key_index_whatever_the_statistics_say() {
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(PRICE_CURVE).expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    let price: BTreeSet<Vec<usize>> = pg
        .required_indexes()
        .iter()
        .filter(|s| s.predicate.as_str() == "Price")
        .map(|s| s.positions.clone())
        .collect();
    assert_eq!(
        price,
        BTreeSet::from([vec![0, 1, 2]]),
        "the key serves `set_price` too"
    );
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    let rows = |days: i32| {
        format!(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             SELECT 'Price',
                    jsonb_build_array(
                        jsonb_build_object('type', 'subject', 'value', 'file_1'),
                        jsonb_build_object('type', 'date', 'value', to_char(date '2026-04-01' + d, 'YYYY-MM-DD')),
                        jsonb_build_object('type', 'decimal', 'value', s::text),
                        jsonb_build_object('type', 'decimal', 'value', (s * 30)::text),
                        jsonb_build_object('type', 'decimal', 'value', (40 + s)::text)),
                    gen_random_uuid()
             FROM generate_series(0, {days} - 1) d, generate_series(0, 47) s"
        )
    };
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "{}; ANALYZE morpholog.claims;",
        rows(2)
    )))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql("DELETE FROM morpholog.claims WHERE predicate_name = 'Price'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(rows(30)))
        .execute(&pool)
        .await
        .unwrap();
    let set = compiled_set(&program);
    let inv = set
        .invariants
        .iter()
        .find(|i| i.name.as_str() == "price_unique_by_file_date_slot")
        .unwrap();
    let admitted = claim_instance(
        "Price",
        &[
            subj("file_1"),
            date("2026-04-30"),
            dec(47),
            dec(1410),
            dec(87),
        ],
    );
    let CaseFilter::Bounded(cases) = inv.case_filter(&[admitted], &[]) else {
        panic!("the admission bounds the rule to its key");
    };
    let sql = inv.violation_sql(Some(&cases.filter()), Some(&cases));
    let key = crate::compiled::IndexSpec::over("Price".into(), vec![0, 1, 2]).index_name();
    let used = indexes_in_plan(&pool, &sql, true).await;
    assert_eq!(
        used,
        BTreeSet::from([key]),
        "the check seeks the key index alone"
    );
}

const SERIALS: &str = "program serials
predicate Item(item: Subject, quantity: Decimal)
predicate Serial(item: Subject, serial: Subject)
invariant serialised_hold_one:
    Serial(i, _) and Item(i, q) implies q = 1
transformation stock(item, quantity):
    admit Item(item, quantity)
transformation record_serial(item, serial):
    admit Serial(item, serial)
";

/// The case-bound check of `serialised_hold_one` for one act stocking
/// `items`: one case per (item, quantity).
fn serials_case_check(program: &Program, items: &[(String, i64)]) -> String {
    let set = compiled_set(program);
    let inv = &set.invariants[0];
    let asserted: Vec<_> = items
        .iter()
        .map(|(item, q)| claim_instance("Item", &[subj(item), dec(*q)]))
        .collect();
    let CaseFilter::Bounded(cases) = inv.case_filter(&asserted, &[]) else {
        panic!("stocking items bounds the rule to their cases");
    };
    inv.violation_sql(Some(&cases.filter()), Some(&cases))
}

/// One act touching hundreds of claims gave the case-bound check one
/// `OR` arm per case, and over two patterns with distinct literals the
/// planner's memory grew with the square of the arms: 508 MB at 240
/// cases on this table, and an out-of-memory kill at InvenTree's 750
/// allocations in one shipment (#796). Held as arrays, 240 cases plan in
/// a few MB. One size cannot show how memory grows; the bound leaves room
/// for the planner and none for the 508 MB.
#[tokio::test]
async fn a_check_over_hundreds_of_cases_plans_in_a_few_megabytes() {
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(SERIALS).expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Item', jsonb_build_array(jsonb_build_object('type', 'subject', 'value', 'i' || g),
                                          jsonb_build_object('type', 'decimal', 'value', (1 + g % 5)::text)),
                gen_random_uuid()
         FROM generate_series(1, 2000) g;
         INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Serial', jsonb_build_array(jsonb_build_object('type', 'subject', 'value', 'i' || g),
                                            jsonb_build_object('type', 'subject', 'value', 's' || g)),
                gen_random_uuid()
         FROM generate_series(1, 2000, 7) g;
         ANALYZE morpholog.claims;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let items: Vec<(String, i64)> = (0..240).map(|k| (format!("n{k}"), 1 + k % 5)).collect();
    let sql = serials_case_check(&program, &items);
    let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (MEMORY, COSTS OFF, FORMAT JSON) {sql}"
    )))
    .fetch_one(&pool)
    .await
    .unwrap();
    let used_kb = plan[0]["Planning"]["Memory Used"]
        .as_u64()
        .expect("the planner reports its memory");
    assert!(used_kb < 32 * 1024, "240 cases took {used_kb} kB to plan");
}

/// A sum whose body compares (#802) carries its body's probe as a
/// correlated scope beside its aggregate. Bound to one holder's case, on
/// a populated table, the check still seeks the holder's lines through
/// the managed index and leaves no relation-level SIRead lock.
#[tokio::test]
async fn a_sum_whose_body_compares_seeks_and_leaves_no_relation_lock() {
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(
        "program bounded_lines
predicate Holder(x: Subject)
predicate Line(x: Subject, line: Subject, q: Decimal)
invariant lines_are_bounded:
    Holder(x) implies sum(q | Line(x, _, q) and q > 0) <= 100
transformation hold(x):
    admit Holder(x)
transformation add_line(x, line, q):
    admit Line(x, line, q)
",
    )
    .expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Holder', jsonb_build_array(jsonb_build_object('type', 'subject', 'value', 'h' || i)),
                gen_random_uuid()
         FROM generate_series(1, 500) i;
         INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Line', jsonb_build_array(jsonb_build_object('type', 'subject', 'value', 'h' || (i % 500)),
                                          jsonb_build_object('type', 'subject', 'value', 'l' || i),
                                          jsonb_build_object('type', 'decimal', 'value', (i % 7)::text)),
                gen_random_uuid()
         FROM generate_series(1, 5000) i;
         ANALYZE morpholog.claims;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let set = compiled_set(&program);
    let inv = &set.invariants[0];
    let CaseFilter::Bounded(cases) = inv.case_filter(
        &[claim_instance("Line", &[subj("h7"), subj("l_new"), dec(3)])],
        &[],
    ) else {
        panic!("the delta bounds the rule to its holder");
    };
    let sql = inv.violation_sql(Some(&cases.filter()), Some(&cases));
    let used = indexes_in_plan(&pool, &sql, true).await;
    assert!(
        used.iter().any(|n| n.starts_with("morpholog_ci_line_")),
        "the holder's lines are sought through a managed index; it uses {used:?}"
    );
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_optional(&mut *tx)
        .await
        .unwrap();
    let relation_locks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks
          WHERE pid = pg_backend_pid() AND mode = 'SIReadLock' AND locktype = 'relation'
            AND relation = 'morpholog.claims_shared'::regclass",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(
        relation_locks, 0,
        "the case-bound check took a relation lock"
    );
}

/// The rows every step of a plan handled, kept or dropped, as the run
/// counted them: the work, whatever plan the planner chose.
async fn rows_handled(pool: &PgPool, sql: &str) -> f64 {
    rows_handled_with(pool, sql, &[]).await
}

/// As [`rows_handled`], for a statement with bound values.
pub(crate) async fn rows_handled_with(
    pool: &PgPool,
    sql: &str,
    binds: &[serde_json::Value],
) -> f64 {
    fn walk(node: &serde_json::Value) -> f64 {
        match node {
            serde_json::Value::Object(map) => {
                let read = |key: &str| map.get(key).and_then(serde_json::Value::as_f64);
                let own: f64 = [
                    "Actual Rows",
                    "Rows Removed by Filter",
                    "Rows Removed by Join Filter",
                ]
                .iter()
                .filter_map(|key| read(key))
                .sum();
                own * read("Actual Loops").unwrap_or(0.0) + map.values().map(walk).sum::<f64>()
            }
            serde_json::Value::Array(items) => items.iter().map(walk).sum(),
            _ => 0.0,
        }
    }
    walk(&analyzed_plan(pool, sql, binds).await)
}

/// A limit on a book's total, written over the book's lines, added up the
/// whole book for each of its lines: 1.4 seconds for an act on a book of
/// 1,900 (#639). The check of one act handles each line a few times.
#[tokio::test]
async fn a_total_checked_for_every_line_of_a_book_is_worked_out_once() {
    const BOOKS: &str = "program books
predicate Line(line: Subject, book: Subject, size: Decimal)
invariant book_within_limit:
    Line(_, book, _) implies sum(q | Line(_, book, q)) <= 100000
transformation add(line, book, size):
    admit Line(line, book, size)
";
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(BOOKS).expect("parses");
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Line', jsonb_build_array(
                    jsonb_build_object('type', 'subject', 'value', 'l' || i),
                    jsonb_build_object('type', 'subject', 'value', 'b' || i % 5),
                    jsonb_build_object('type', 'decimal', 'value', '1')),
                gen_random_uuid()
         FROM generate_series(1, 2000) i",
    )
    .execute(&pool)
    .await
    .unwrap();
    let set = compiled_set(&program);
    let inv = &set.invariants[0];
    let added = claim_instance("Line", &[subj("l1"), subj("b1"), dec(1)]);
    let CaseFilter::Bounded(cases) = inv.case_filter(&[added], &[]) else {
        panic!("a line bounds the rule to its book");
    };
    // 400 lines in the book, 2,000 in all, and no index to seek by: a few
    // walks of the table, not one for each line of the book.
    let handled = rows_handled(
        &pool,
        &inv.violation_sql(Some(&cases.filter()), Some(&cases)),
    )
    .await;
    assert!(handled < 20_000.0, "{handled} rows handled");
}

/// A day's prices counted against its length read every price of the
/// dataset (#1159). The figures for a field cover every predicate: where
/// another keeps many values in the same field, the dataset all prices
/// share looks like the narrow one. Given the day itself, the count reads
/// the day, however many other days there are.
#[tokio::test]
async fn a_count_for_one_day_does_not_read_the_other_days() {
    const DAYS: &str = "program days
predicate Price(dataset: Subject, day: Subject, slot: Decimal, price: Decimal)
    unique by (dataset, day, slot)
predicate DayLength(day: Subject, slots: Decimal)
    unique by (day)
invariant a_loaded_day_is_whole:
    Price(dataset, day, _, _) and DayLength(day, n)
    implies count(Price(dataset, day, _, _)) = n
transformation load(dataset, day, slot, price):
    admit Price(dataset, day, slot, price)
";
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(DAYS).expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    let set = compiled_set(&program);
    let inv = set
        .invariants
        .iter()
        .find(|i| i.name.as_str() == "a_loaded_day_is_whole")
        .unwrap();
    let price = claim_instance("Price", &[subj("x"), subj("d7"), dec(3), dec(1)]);
    let CaseFilter::Bounded(cases) = inv.case_filter(&[price], &[]) else {
        panic!("a price bounds the rule to its dataset and day");
    };
    let mut handled = Vec::new();
    for days in [20, 200] {
        reset(&pool).await;
        provision_indexes(&pool, &[&pg], false).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             SELECT 'Price', jsonb_build_array(
                        jsonb_build_object('type', 'subject', 'value', 'x'),
                        jsonb_build_object('type', 'subject', 'value', 'd' || d),
                        jsonb_build_object('type', 'decimal', 'value', s::text),
                        jsonb_build_object('type', 'decimal', 'value', '1')),
                    gen_random_uuid()
             FROM generate_series(1, {days}) d, generate_series(1, 48) s;
             INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             SELECT 'DayLength', jsonb_build_array(
                        jsonb_build_object('type', 'subject', 'value', 'd' || d),
                        jsonb_build_object('type', 'decimal', 'value', '48')),
                    gen_random_uuid()
             FROM generate_series(1, 4000) d;
             ANALYZE morpholog.claims;"
        )))
        .execute(&pool)
        .await
        .unwrap();
        let sql = inv.violation_sql(Some(&cases.filter()), Some(&cases));
        handled.push(rows_handled(&pool, &sql).await);
    }
    assert!(
        handled[1] < 1.5 * handled[0],
        "{handled:?} rows handled with 20 days and with 200"
    );
}

/// Ten orders on a resting book compared every buy with every sell on
/// the contracts they touched: 2.4 seconds at 8,000 orders, and a first
/// act of 8,000 orders had not ended after ten minutes (#965). Asked for
/// the highest bid and the lowest ask first, the check handles each
/// resting order a few times, whichever plan serves it.
#[tokio::test]
async fn a_check_of_one_side_against_the_other_handles_orders_not_pairs() {
    const BOOK: &str = "program book
predicate Resting(order: Subject, contract: Subject, side: Subject, price: Decimal)
    unique by (order)
invariant never_crossed:
    Resting(_, c, #buy, bid) and Resting(_, c, #sell, ask) implies bid < ask
transformation rest(order, contract, side, price):
    admit Resting(order, contract, side, price)
";
    const HELD: i64 = 8000;
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(BOOK).expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Resting', jsonb_build_array(
                    jsonb_build_object('type', 'subject', 'value', 'o' || i),
                    jsonb_build_object('type', 'subject', 'value', 'c' || (i % 20)),
                    jsonb_build_object('type', 'subject', 'value',
                                       CASE WHEN i % 40 < 20 THEN 'buy' ELSE 'sell' END),
                    jsonb_build_object('type', 'decimal', 'value',
                                       (CASE WHEN i % 40 < 20 THEN 50 - i % 9 ELSE 51 + i % 9 END)::text)),
                gen_random_uuid()
         FROM generate_series(1, $1) i",
    )
    .bind(HELD)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql("ANALYZE morpholog.claims")
        .execute(&pool)
        .await
        .unwrap();

    let set = compiled_set(&program);
    let inv = set
        .invariants
        .iter()
        .find(|i| i.name.as_str() == "never_crossed")
        .unwrap();
    // Orders already in the book, so the state is the one after the act.
    let act: Vec<_> = [1, 21, 41, 61, 81, 2, 22, 42, 62, 82]
        .into_iter()
        .map(|i| {
            let (side, price) = if i % 40 < 20 {
                ("buy", 50 - i % 9)
            } else {
                ("sell", 51 + i % 9)
            };
            claim_instance(
                "Resting",
                &[
                    subj(&format!("o{i}")),
                    subj(&format!("c{}", i % 20)),
                    subj(side),
                    dec(price),
                ],
            )
        })
        .collect();
    let CaseFilter::Bounded(cases) = inv.case_filter(&act, &[]) else {
        panic!("the orders bound the rule to their contracts");
    };
    #[expect(clippy::cast_precision_loss, reason = "a small count")]
    let held = HELD as f64;
    // Two contracts of twenty are touched.
    for (what, cases, orders) in [
        ("the orders' cases", Some(&cases), held / 10.0),
        ("the whole book", None, held),
    ] {
        let bound = inv.bound(cases);
        let handled = rows_handled(&pool, &inv.violation_sql(bound.as_deref(), cases)).await;
        assert!(
            handled < 10.0 * orders,
            "{what}: {handled} rows handled for {orders} orders"
        );
    }
    let pairs = rows_handled(
        &pool,
        &inv.violation_sql(Some(&cases.filter()), Some(&cases)),
    )
    .await;
    assert!(
        pairs > 10.0 * held,
        "the pairs are what the extremes save: {pairs}"
    );
}

/// Two rules merged into one: "every item is in a box" and "someone allowed
/// to entered it". With both in one `EXISTS`, PostgreSQL paired every box
/// with every entry, 18 seconds at 2,000 items. The merged rule handles
/// each item a few times, as the two rules do.
#[tokio::test]
async fn a_rule_that_names_two_claims_apart_handles_items_not_pairs() {
    const BOXES: &str = "program boxes
predicate Item(item: Subject, box: Subject)
    unique by (item)
predicate Box(box: Subject, place: Subject)
    unique by (box)
predicate Entered(id: Subject, by: Subject)
    unique by (id)
predicate MayEnter(who: Subject, role: Subject)
    unique by (who)
predicate Barred(who: Subject, reason: Subject)
    unique by (who)
define entered_properly(id):
    Entered(id, by) and MayEnter(by, _) and not Barred(by, _)
invariant boxed_and_entered_properly:
    Item(i, b) implies Box(b, _) and entered_properly(i)
transformation bar(who):
    admit Barred(who, #left)
";
    const HELD: i64 = 1000;
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(BOXES).expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT p, jsonb_build_array(jsonb_build_object('type', 'subject', 'value', a),
                                     jsonb_build_object('type', 'subject', 'value', b)),
                gen_random_uuid()
         FROM generate_series(1, $1) i,
              LATERAL (VALUES ('Item', 'i' || i, 'b' || i), ('Box', 'b' || i, 'shed'),
                              ('Entered', 'i' || i, 'ann')) v(p, a, b)
         UNION ALL
         SELECT 'MayEnter', '[{\"type\":\"subject\",\"value\":\"ann\"},
                              {\"type\":\"subject\",\"value\":\"clerk\"}]', gen_random_uuid()",
    )
    .bind(HELD)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql("ANALYZE morpholog.claims")
        .execute(&pool)
        .await
        .unwrap();

    let set = compiled_set(&program);
    let inv = set
        .invariants
        .iter()
        .find(|i| i.name.as_str() == "boxed_and_entered_properly")
        .unwrap();
    let handled = rows_handled(&pool, &inv.violation_sql(None, None)).await;
    #[expect(clippy::cast_precision_loss, reason = "a small count")]
    let held = HELD as f64;
    assert!(
        handled < 20.0 * held,
        "{handled} rows handled for {held} items"
    );
}

/// Replacing a claim touches two cases, the one that goes and the one that
/// comes, and they share a person with a long history. With the shared
/// person written as an array, PostgreSQL could not carry the value into
/// the lookup, took the person's index for as good as the form's and read
/// the whole history (#1066). The check handles the two cases' rows,
/// whichever index serves it.
#[tokio::test]
async fn a_check_of_a_replaced_claim_does_not_read_a_shared_keys_history() {
    const FORMS: &str = "program forms
predicate Slot(slot: Subject)
predicate Submitted(form: Subject, week: Subject, slot: Subject, person: Subject)
    unique by (form)
predicate Current(week: Subject, slot: Subject, person: Subject, form: Subject)
    unique by (week, slot, person)
invariant current_form_was_submitted:
    Current(week, slot, person, form) implies Submitted(form, week, slot, person)
invariant form_is_for_a_slot:
    Submitted(slot: slot, ..) implies Slot(slot)
transformation submit(week, slot, form):
    admit Submitted(form, week, slot, actor)
    admit Current(week, slot, actor, form)
";
    const HELD: i64 = 5000;
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(FORMS).expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    // Twenty forms a week: five slots, four people, no key used twice.
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT c.p, (SELECT jsonb_agg(jsonb_build_object('type', 'subject', 'value', v) ORDER BY n)
                      FROM unnest(vs) WITH ORDINALITY AS a(v, n)),
                gen_random_uuid()
         FROM generate_series(1, $1) i,
              LATERAL (SELECT 'f' || i, 'w' || i / 20, 's' || i / 4 % 5, 'p' || i % 4) k(f, w, s, p),
              LATERAL (VALUES ('Submitted', ARRAY[f, w, s, k.p]),
                              ('Current', ARRAY[w, s, k.p, f])) c(p, vs)",
    )
    .bind(HELD)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql("ANALYZE morpholog.claims")
        .execute(&pool)
        .await
        .unwrap();

    let set = compiled_set(&program);
    let inv = set
        .invariants
        .iter()
        .find(|i| i.name.as_str() == "current_form_was_submitted")
        .unwrap();
    let current = |form: &str| {
        claim_instance(
            "Current",
            &[subj("w50"), subj("s0"), subj("p1"), subj(form)],
        )
    };
    let CaseFilter::Bounded(cases) = inv.case_filter(&[current("new")], &[current("f1001")]) else {
        panic!("a replaced claim bounds the rule to its two cases");
    };
    let handled = rows_handled(
        &pool,
        &inv.violation_sql(Some(&cases.filter()), Some(&cases)),
    )
    .await;
    assert!(
        handled < 50.0,
        "{handled} rows handled for two cases, with {HELD} forms on record"
    );
}

/// A form replaced by the same person's next one, found by its unique
/// name. The rule also compares the slot, the week and the person, and the
/// act's two cases share none of them as a column, so PostgreSQL took the
/// slot's index for as good as the form's and read every form of the slot
/// (#1066).
#[tokio::test]
async fn a_claim_named_by_its_unique_key_is_not_looked_up_by_a_shared_field() {
    const FORMS: &str = "program forms
predicate Submitted(form: Subject, slot: Subject, week: Subject, person: Subject)
    unique by (form)
predicate Replaces(form: Subject, prior: Subject)
    unique by (form)
invariant replaced_form_is_the_persons_own:
    Replaces(form, prior) and Submitted(form, slot, week, person)
    implies Submitted(prior, slot, week, person)
transformation replace(form, prior, slot, week):
    admit Submitted(form, slot, week, actor)
    admit Replaces(form, prior)
";
    const HELD: i64 = 5000;
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(FORMS).expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    // Forty forms a week: five slots, four people, two forms each a slot.
    // One more names a form nobody submitted.
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT c.p, (SELECT jsonb_agg(jsonb_build_object('type', 'subject', 'value', v) ORDER BY n)
                      FROM unnest(vs) WITH ORDINALITY AS a(v, n)),
                gen_random_uuid()
         FROM (SELECT 'Submitted', ARRAY['f' || i, 's' || i / 8 % 5, 'w' || i / 40, 'p' || i % 4]
               FROM generate_series(1, $1) i
               UNION ALL
               SELECT 'Replaces', ARRAY['f' || i + 4, 'f' || i]
               FROM generate_series(1, $1) i WHERE i % 8 < 4
               UNION ALL
               VALUES ('Submitted', ARRAY['new', 's0', 'w50', 'p1']),
                      ('Replaces', ARRAY['new', 'gone'])) c(p, vs)",
    )
    .bind(HELD)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql("ANALYZE morpholog.claims")
        .execute(&pool)
        .await
        .unwrap();

    let set = compiled_set(&program);
    let inv = set
        .invariants
        .iter()
        .find(|i| i.name.as_str() == "replaced_form_is_the_persons_own")
        .unwrap();
    for (form, prior, held) in [("f2005", "f2001", true), ("new", "gone", false)] {
        let asserted = [
            claim_instance(
                "Submitted",
                &[subj(form), subj("s0"), subj("w50"), subj("p1")],
            ),
            claim_instance("Replaces", &[subj(form), subj(prior)]),
        ];
        let CaseFilter::Bounded(cases) = inv.case_filter(&asserted, &[]) else {
            panic!("a replaced form bounds the rule to its cases");
        };
        let sql = inv.violation_sql(Some(&cases.filter()), Some(&cases));
        let violated = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .fetch_optional(&pool)
            .await
            .unwrap()
            .is_some();
        assert_eq!(violated, !held, "{prior}");
        let handled = rows_handled(&pool, &sql).await;
        assert!(
            handled < 50.0,
            "{handled} rows handled to look up {prior}, with {HELD} forms on record"
        );
    }
}

/// A view over a condition's name read every desk's orders to show one
/// desk's, to ask whether any could not be decided (#1013). Named or
/// written out, the condition is the same work.
#[tokio::test]
async fn a_condition_named_in_the_domain_reads_what_it_reads_written_out() {
    const DESKS: &str = "program desks
predicate Order(order: Subject, desk: Subject)
    unique by (order)
predicate Terms(order: Subject, version: Subject, from: Date)
    unique by (version)
define latest(order, version):
    Terms(order, version, d) and not (exists later: Terms(order, _, later) and later after d)
define desk_order(desk, order, version):
    Order(order, desk) and latest(order, version)
predicate Named(desk: Subject, order: Subject, version: Subject)
predicate Written(desk: Subject, order: Subject, version: Subject)
derived Named(desk, order, version):
    over desk_order(desk, order, version)
derived Written(desk, order, version):
    over Order(order, desk) and latest(order, version)
transformation open(order, desk):
    admit Order(order, desk)
";
    const ORDERS: i32 = 2000;
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(DESKS).expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT c.predicate, c.arguments, gen_random_uuid()
         FROM generate_series(0, $1 - 1) o,
              LATERAL (SELECT jsonb_build_object('type', 'subject', 'value', 'o' || o) AS id) i,
              LATERAL (VALUES
                  ('Order', jsonb_build_array(id, jsonb_build_object('type', 'subject', 'value', 'd' || o / 100))),
                  ('Terms', jsonb_build_array(id, jsonb_build_object('type', 'subject', 'value', 'v' || o), '{\"type\": \"date\", \"value\": \"2026-01-01\"}'::jsonb)),
                  ('Terms', jsonb_build_array(id, jsonb_build_object('type', 'subject', 'value', 'w' || o), '{\"type\": \"date\", \"value\": \"2026-02-01\"}'::jsonb))
              ) c(predicate, arguments)",
    )
    .bind(ORDERS)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql("ANALYZE morpholog.claims")
        .execute(&pool)
        .await
        .unwrap();
    let validated = program.validated().unwrap();
    assert!(apply(&pool, &validated).await.is_some(), "renders live");
    let read = |view: &str| format!("SELECT * FROM {SCHEMA}.{view} WHERE desk = 'd1'");
    let named = rows_handled(&pool, &read("named")).await;
    let written = rows_handled(&pool, &read("written")).await;
    assert!(
        named <= written,
        "one desk of {}: {named} rows handled by name, {written} written out",
        ORDERS / 100
    );
}

/// A total was computed once for every claim its key matched (#1011): a
/// customer with twice the invoices cost four times the work. A key's
/// values are computed once, however many claims share it.
#[tokio::test]
async fn a_live_views_total_is_computed_once_for_its_key() {
    const BILLING: &str = "program billing
predicate Invoice(invoice: Subject, customer: Subject, amount: Decimal)
    unique by (invoice)
predicate CustomerTotal(customer: Subject, total: Decimal)
derived CustomerTotal(customer):
    over Invoice(_, customer, _)
    value total = sum(a | Invoice(_, customer, a))
transformation bill(invoice, customer, amount: Decimal):
    admit Invoice(invoice, customer, amount)
";
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(BILLING).expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    for invoices in [200, 400] {
        sqlx::query(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             SELECT 'Invoice', jsonb_build_array(
                 jsonb_build_object('type', 'subject', 'value', $1 || '-' || i),
                 jsonb_build_object('type', 'subject', 'value', $1),
                 jsonb_build_object('type', 'decimal', 'value', '1')), gen_random_uuid()
             FROM generate_series(1, $2) i",
        )
        .bind(format!("c{invoices}"))
        .bind(invoices)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::raw_sql("ANALYZE morpholog.claims")
        .execute(&pool)
        .await
        .unwrap();
    let validated = program.validated().unwrap();
    assert!(apply(&pool, &validated).await.is_some(), "renders live");
    for invoices in [200, 400] {
        let handled = rows_handled(
            &pool,
            &format!(
                "SELECT customer, total FROM {SCHEMA}.customer_total WHERE customer = 'c{invoices}'"
            ),
        )
        .await;
        let allowed = f64::from(invoices * 20);
        assert!(
            handled < allowed,
            "{invoices} invoices: {handled} rows handled, {allowed} allowed"
        );
    }
}

/// An `if` computed the totals of the branch it did not choose (#831), and
/// a lookup those of a default it did not need. Each view here reads the
/// notes of a line only where the line is over-allocated, or has no set
/// figure.
#[tokio::test]
async fn a_branch_that_is_not_chosen_reads_nothing() {
    const LINES: &str = "program lines
predicate Line(line: Subject)
predicate Alloc(line: Subject, q: Decimal)
predicate Note(line: Subject, note: Subject, a: Decimal)
predicate Fixed(line: Subject, a: Decimal)
    unique by (line)
define crowded(line):
    Alloc(line, q) and q > 10
predicate Whole(line: Subject, v: Decimal)
predicate Second(line: Subject, v: Decimal)
predicate Within(line: Subject, v: Decimal)
predicate Nested(line: Subject, v: Decimal)
predicate Most(line: Subject, v: Decimal)
predicate Default(line: Subject, v: Decimal)
derived Whole(line):
    over Line(line)
    value v = if(sum(q | Alloc(line, q)) > 10, sum(a | Note(line, _, a)), 0)
derived Second(line):
    over Line(line)
    value v = if(not crowded(line), 0, sum(a | Note(line, _, a)))
derived Within(line):
    over Line(line)
    value v = 1 + 2 * if(crowded(line), sum(a | Note(line, _, a)) / 3, 0)
derived Nested(line):
    over Line(line)
    value v = if(crowded(line), if(sum(a | Note(line, _, a)) > 1, 1, 2), 0)
derived Most(line):
    over Line(line)
    value v = if(crowded(line), max(a | Note(line, _, a)), 0)
derived Default(line):
    over Line(line)
    value v = value Fixed(line, _) default sum(a | Note(line, _, a))
transformation open(line):
    admit Line(line)
";
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(LINES).expect("parses");
    let subject = |v: String| json!({"type": "subject", "value": v});
    let decimal = |v: i32| json!({"type": "decimal", "value": v.to_string()});
    let mut rows = Vec::new();
    for l in 0..20 {
        let line = subject(format!("l{l}"));
        rows.push(json!(["Line", [line]]));
        rows.push(json!(["Alloc", [line, decimal(l + 1)]]));
        if l < 10 {
            rows.push(json!(["Fixed", [line, decimal(l)]]));
        }
        for n in 0..20 {
            rows.push(json!([
                "Note",
                [line, subject(format!("n{l}-{n}")), decimal(n)]
            ]));
        }
    }
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT r ->> 0, r -> 1, gen_random_uuid() FROM jsonb_array_elements($1) r",
    )
    .bind(serde_json::Value::from(rows))
    .execute(&pool)
    .await
    .unwrap();
    let validated = program.validated().unwrap();
    assert!(apply(&pool, &validated).await.is_some(), "renders live");
    let mut wrong = Vec::new();
    for view in ["whole", "second", "within", "nested", "most", "default"] {
        // Lines 0 to 9 choose the other branch, 10 to 19 the notes.
        for (line, chosen) in [("l3", false), ("l13", true)] {
            let plan = analyzed_plan(
                &pool,
                &format!("SELECT * FROM {SCHEMA}.\"{view}\" WHERE line = '{line}'"),
                &[],
            )
            .await;
            let mut read = 0.0;
            executed_nodes(&plan, &mut |node| {
                let conditions = ["Filter", "Index Cond", "Recheck Cond"];
                if conditions.iter().any(|c| {
                    node.get(*c)
                        .and_then(|v| v.as_str())
                        .is_some_and(|text| text.contains("'Note'"))
                }) {
                    read += node["Actual Rows"].as_f64().unwrap()
                        * node["Actual Loops"].as_f64().unwrap();
                }
            });
            if (read > 0.0) != chosen {
                wrong.push(format!("{view} of {line}: {read} notes read"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A page of ten orders took a hundred times as long as two (#970). Each
/// value's error test stood in the view twice, and past a few keys
/// PostgreSQL answered each copy by reading every line there is. Asked
/// once per key, a page handles its own orders' rows and one scan of the
/// orders, whatever plan is chosen, and a row that fails costs no more.
#[tokio::test]
async fn a_page_of_a_live_view_handles_its_own_keys_rows() {
    const PRICING: &str = "program pricing
predicate Rate(currency: Subject, effective: Timestamp, rate: Decimal)
predicate Order(order: Subject)
predicate Line(line: Subject, order: Subject, q: Decimal, p: Decimal, currency: Subject)
    unique by (line)
define current_rate(c, r):
    Rate(c, e, r) and not (exists later: Rate(c, later, _) and later strictly_after e)
predicate OrderTotal(order: Subject, total: Decimal, dearest: Decimal)
derived OrderTotal(order):
    over Order(order)
    value total = sum(round(q * (p / r), 0.0001) | Line(_, order, q, p, c) and current_rate(c, r))
    value dearest = max(p | Line(_, order, _, p, _))
transformation open(order):
    admit Order(order)
";
    const ORDERS: i32 = 1000;
    const LINES: i32 = 5;
    let pool = test_pool().await;
    reset(&pool).await;
    let program = morpholog_surface::parse_program(PRICING).expect("parses");
    let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    provision_indexes(&pool, &[&pg], false).await.unwrap();
    // Order 105 has a line at a rate of zero, and order 107 one in a
    // currency with a rate whose moment is no moment.
    let subject = |v: String| json!({"type": "subject", "value": v});
    let decimal = |v: i32| json!({"type": "decimal", "value": v.to_string()});
    let mut rows = vec![json!([
        "Rate",
        [subject("odd".into()), subject("never".into()), decimal(9)]
    ])];
    for currency in ["c0", "c1", "c2", "c3", "c4", "zero", "odd"] {
        for month in 1..=3 {
            let rate = if currency == "zero" { 0 } else { month };
            let from = json!({"type": "timestamp", "value": format!("2026-0{month}-01T00:00:00Z")});
            rows.push(json!([
                "Rate",
                [subject(currency.into()), from, decimal(rate)]
            ]));
        }
    }
    for o in 1..=ORDERS {
        let order = subject(format!("o{o}"));
        rows.push(json!(["Order", [order]]));
        for l in 1..=LINES {
            let currency = match (o, l) {
                (105, 3) => "zero".to_string(),
                (107, 3) => "odd".to_string(),
                _ => format!("c{}", (o + l) % 5),
            };
            let line = subject(format!("l{o}-{l}"));
            rows.push(json!([
                "Line",
                [
                    line,
                    order,
                    decimal(l),
                    decimal(o % 13 + l),
                    subject(currency)
                ]
            ]));
        }
    }
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT r ->> 0, r -> 1, gen_random_uuid() FROM jsonb_array_elements($1) r",
    )
    .bind(serde_json::Value::from(rows))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql("ANALYZE morpholog.claims")
        .execute(&pool)
        .await
        .unwrap();
    let validated = program.validated().unwrap();
    assert!(apply(&pool, &validated).await.is_some(), "renders live");

    for keys in [1, 2, 5, 10, 25, 100] {
        let page: Vec<String> = (100..100 + keys).map(|o| format!("'o{o}'")).collect();
        let sql = format!(
            "SELECT \"order\", _morpholog_error FROM {SCHEMA}.order_total
             WHERE \"order\" = ANY (ARRAY[{}])",
            page.join(", ")
        );
        let handled = rows_handled(&pool, &sql).await;
        let allowed = f64::from(2 * ORDERS + 60 * LINES * keys);
        assert!(
            handled < allowed,
            "{keys} orders of {LINES} lines: {handled} rows handled, {allowed} allowed"
        );
        let failing: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT * FROM ({sql}) q WHERE _morpholog_error IS NOT NULL ORDER BY 1"
        )))
        .fetch_all(&pool)
        .await
        .unwrap();
        let expected: Vec<(String, String)> = [(105, "value"), (107, "scope")]
            .into_iter()
            .filter(|(o, _)| *o < 100 + keys)
            .map(|(o, class)| (format!("o{o}"), class.to_string()))
            .collect();
        assert_eq!(failing, expected, "{keys} orders");
    }
}

/// An act's reads start no parallel worker. PostgreSQL offers one for each
/// part of the claims table however small, and starting it costs more than
/// the whole of a small act's checks.
#[tokio::test]
async fn an_act_starts_no_parallel_worker() {
    let pool = test_pool().await;
    let program = PreparedProgram::new(morpholog_examples::double_entry_ledger::program()).unwrap();
    let plan = async |tx: &mut sqlx::PgConnection| {
        sqlx::raw_sql("SET LOCAL parallel_setup_cost = 0; SET LOCAL parallel_tuple_cost = 0")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query_scalar::<_, String>("EXPLAIN SELECT count(*) FROM morpholog.claims")
            .fetch_all(&mut *tx)
            .await
            .unwrap()
            .join("\n")
    };
    let mut tx = pool.begin().await.unwrap();
    let otherwise = plan(&mut tx).await;
    tx.rollback().await.unwrap();
    assert!(otherwise.contains("Gather"), "{otherwise}");
    let (mut tx, _, _) = crate::txn::begin_authorised_proposal_tx(&pool, &program, &"clerk".into())
        .await
        .unwrap();
    let in_an_act = plan(&mut tx).await;
    tx.rollback().await.unwrap();
    assert!(!in_an_act.contains("Gather"), "{in_an_act}");
}
