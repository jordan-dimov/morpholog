//! Giving a predicate a part of its own, and bringing it back: where its
//! claims are kept changes, and nothing that is decided does.
//!
//! Attacker capability: none. An operator moves a predicate in a database
//! in use.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use std::time::Duration;

use morpholog_core::Transition;
use morpholog_examples::double_entry_ledger;
use morpholog_postgres::{
    LockPolicy, PgError, PgPool, PgProgram, move_predicate, plan_indexes, plan_move,
    propose_against_pg, provision_indexes, provision_least_privilege, stored_predicates,
};
use morpholog_test_support::subj;

mod common;
use common::{Deployment, commit_entry, pg_program, run_sql};

fn ledger() -> PgProgram {
    pg_program(double_entry_ledger::program())
}

fn name(label: &str) -> String {
    format!("morpholog_move_{label}_{}", std::process::id())
}

fn briefly() -> LockPolicy {
    LockPolicy {
        timeout: Duration::from_millis(50),
        attempts: 2,
        backoff: Duration::from_millis(1),
        ..LockPolicy::default()
    }
}

/// The names are printed in full, whichever connection of the pool it is.
async fn texts(pool: &PgPool, sql: &str) -> Vec<String> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql("SET LOCAL search_path = pg_catalog")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_all(&mut *tx)
        .await
        .unwrap()
}

const CLAIMS: &str = "SELECT to_jsonb(c)::text FROM morpholog.claims c ORDER BY 1";

/// The one part that is a predicate's own.
async fn own_part(pool: &PgPool) -> String {
    let parts = texts(
        pool,
        "SELECT 'morpholog.' || relname FROM pg_class WHERE relname LIKE 'claims\\_of\\_%' AND relkind = 'r'",
    )
    .await;
    assert_eq!(parts.len(), 1, "{parts:?}");
    parts[0].clone()
}

/// Each index and statistics object that is for some predicate or seek,
/// and the kind of part it is on.
const SEEKS: &str = "SELECT concat_ws(' ', CASE c.relname WHEN 'claims_shared' THEN 'shared' ELSE 'own' END,
                            pg_get_expr(i.indpred, i.indrelid), pg_get_indexdef(i.indexrelid, 1, true))
                       FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid
                      WHERE i.indpred IS NOT NULL AND c.relname LIKE 'claims\\_%'
                     UNION ALL
                     SELECT concat_ws(' ', CASE c.relname WHEN 'claims_shared' THEN 'shared' ELSE 'own' END,
                            'statistics', pg_get_statisticsobjdef_expressions(s.oid)::text)
                       FROM pg_statistic_ext s JOIN pg_class c ON c.oid = s.stxrelid
                     ORDER BY 1";

/// There and back: the same claims to the byte, the same answers, and each
/// index and statistics object where its predicate is. `provision indexes`
/// has nothing to do at any point, and builds a missing one where it
/// belongs.
#[tokio::test]
async fn a_predicate_moves_with_its_indexes_and_comes_back() {
    let d = Deployment::new(&name("there")).await;
    let program = ledger();
    commit_entry(&d.pool, "e1").await;
    commit_entry(&d.pool, "e2").await;
    provision_indexes(&d.pool, &[&program], false)
        .await
        .unwrap();
    run_sql(
        &d.pool,
        "CREATE INDEX ours ON morpholog.claims_shared (asserted_at) WHERE predicate_name = 'JournalLine';
         CREATE INDEX everyones ON morpholog.claims_shared (asserted_at);",
    )
    .await;
    let (claims, seeks) = (texts(&d.pool, CLAIMS).await, texts(&d.pool, SEEKS).await);
    let current = async || {
        plan_indexes(&d.pool, &[&program], false)
            .await
            .unwrap()
            .is_current()
    };
    assert!(current().await);

    let plan = plan_move(&d.pool, "JournalLine", true).await.unwrap();
    assert_eq!((plan.there, plan.claims, plan.staying), (false, 4, 2));
    assert_eq!(plan.left_behind, ["everyones"]);
    assert_eq!(texts(&d.pool, SEEKS).await, seeks, "a plan changes nothing");

    let moved = move_predicate(&d.pool, "JournalLine", true, &briefly())
        .await
        .unwrap();
    assert_eq!(moved, plan, "it did what it said it would");
    assert_eq!(texts(&d.pool, CLAIMS).await, claims);
    let apart = texts(&d.pool, SEEKS).await;
    assert_ne!(apart, seeks);
    for seek in &apart {
        let own = seek.starts_with("own");
        assert!(
            seek.contains("statistics") || own == seek.contains("JournalLine"),
            "{seek}"
        );
    }
    assert!(apart.iter().any(|s| s.starts_with("own statistics")));
    assert!(current().await, "its statistics went with it");
    assert_eq!(
        texts(
            &d.pool,
            "SELECT count(*)::text FROM pg_stats WHERE tablename LIKE 'claims\\_of\\_%' AND attname = 'predicate_name'"
        )
        .await,
        ["1"],
        "analysed before anyone reads it"
    );
    let stored = stored_predicates(&d.pool).await.unwrap();
    let stored: Vec<_> = stored
        .iter()
        .map(|s| (s.predicate.as_str(), s.claims, s.apart))
        .collect();
    assert_eq!(
        stored,
        [("JournalLine", 4, true), ("JournalEntry", 2, false)]
    );

    // The same connections go on, and a lost index is built where the predicate is.
    commit_entry(&d.pool, "e3").await;
    let lost = texts(
        &d.pool,
        "SELECT i.indexrelid::regclass::text
           FROM morpholog.managed_index m
           JOIN pg_index i ON i.indexrelid = to_regclass('morpholog.' || quote_ident(m.index_name))
          WHERE m.predicate_name = 'JournalLine'",
    )
    .await;
    run_sql(&d.pool, &format!("DROP INDEX {}", lost[0])).await;
    assert!(!current().await);
    provision_indexes(&d.pool, &[&program], false)
        .await
        .unwrap();
    assert!(current().await);
    assert_eq!(texts(&d.pool, SEEKS).await, apart);

    let again = move_predicate(&d.pool, "JournalLine", true, &briefly())
        .await
        .unwrap();
    assert!(again.there);

    let claims = texts(&d.pool, CLAIMS).await;
    move_predicate(&d.pool, "JournalLine", false, &briefly())
        .await
        .unwrap();
    assert_eq!(texts(&d.pool, CLAIMS).await, claims);
    assert_eq!(texts(&d.pool, SEEKS).await, seeks);
    assert!(current().await);
    commit_entry(&d.pool, "e4").await;
    d.finish().await;
}

/// A reader under way holds a move off. It gives up after the tries it was
/// given, and has changed nothing and holds nothing.
#[tokio::test]
async fn a_move_gives_up_while_someone_reads() {
    let d = Deployment::new(&name("busy")).await;
    commit_entry(&d.pool, "e1").await;
    let seeks = texts(&d.pool, SEEKS).await;
    let mut reading = d.pool.begin().await.unwrap();
    sqlx::raw_sql("SELECT FROM morpholog.claims")
        .execute(&mut *reading)
        .await
        .unwrap();
    let refused = move_predicate(&d.pool, "JournalLine", true, &briefly())
        .await
        .expect_err("someone reads");
    assert!(
        matches!(refused, PgError::LockNotAcquired { attempts: 2, .. }),
        "{refused}"
    );
    commit_entry(&d.pool, "e2").await;
    reading.commit().await.unwrap();
    assert_eq!(texts(&d.pool, SEEKS).await, seeks);
    move_predicate(&d.pool, "JournalLine", true, &briefly())
        .await
        .unwrap();
    d.finish().await;
}

/// A name the database has never met is a slip of the keyboard.
#[tokio::test]
async fn an_unknown_predicate_is_refused() {
    let d = Deployment::new(&name("unknown")).await;
    commit_entry(&d.pool, "e1").await;
    for done in [
        plan_move(&d.pool, "JournalLines", true).await,
        move_predicate(&d.pool, "JournalLines", true, &briefly()).await,
    ] {
        let refused = done.expect_err("no such predicate").to_string();
        assert!(refused.contains("`JournalLines`"), "{refused}");
    }
    d.finish().await;
}

/// The writer commits to a part of its own through the whole table and may
/// touch no part directly. Neither it nor the reader can move anything.
#[tokio::test]
async fn the_roles_read_and_write_a_part_through_the_whole() {
    let d = Deployment::new(&name("roles")).await;
    provision_least_privilege(&d.pool, &d.roles).await.unwrap();
    run_sql(
        &d.pool,
        &format!(
            "ALTER DEFAULT PRIVILEGES IN SCHEMA morpholog GRANT ALL ON TABLES TO {}, {}",
            d.roles.writer(),
            d.roles.reader()
        ),
    )
    .await;
    commit_entry(&d.pool, "e1").await;
    move_predicate(&d.pool, "JournalLine", true, &briefly())
        .await
        .unwrap();
    let writer = d.acting_as(d.roles.writer()).await;
    let reader = d.acting_as(d.roles.reader()).await;
    commit_entry(&writer, "e2").await;
    assert_eq!(texts(&reader, CLAIMS).await.len(), 6);
    let part = own_part(&d.pool).await;
    for pool in [&writer, &reader] {
        for refused in [format!("SELECT FROM {part}"), format!("DELETE FROM {part}")] {
            let said = sqlx::raw_sql(sqlx::AssertSqlSafe(refused.clone()))
                .execute(pool)
                .await
                .expect_err(&refused)
                .to_string();
            assert!(said.contains("permission denied"), "{refused}: {said}");
        }
        let said = move_predicate(pool, "JournalEntry", true, &briefly())
            .await
            .expect_err("not the owner")
            .to_string();
        assert!(said.contains("permission denied"), "{said}");
    }
    writer.close().await;
    reader.close().await;
    d.finish().await;
}

/// What an act locks is what it reads and writes, and here it admits,
/// repeats and retracts. Predicates it never names can each
/// have a part, and it takes no more locks for them. The same session acts
/// often enough for PostgreSQL to settle on plans made once for any value.
#[tokio::test]
async fn unrelated_parts_cost_an_act_no_locks() {
    const OTHERS: usize = 12;
    let d = Deployment::new(&name("locks")).await;
    let others: Vec<String> = (0..OTHERS).map(|n| format!("Other{n}")).collect();
    let declared: String = others
        .iter()
        .map(|p| format!("predicate {p}(n: Subject)\n"))
        .collect();
    let admitted: String = others
        .iter()
        .map(|p| format!("    admit {p}(#one)\n"))
        .collect();
    let program = pg_program(
        morpholog_surface::parse_program(&format!(
            "program orders
predicate Blocked(client: Subject)
predicate Order(order: Subject, client: Subject)
    unique by (order)
{declared}transformation others():
{admitted}predicate Waiting(order: Subject)
predicate Desk(name: Subject)
transformation place(order, client):
    require not_blocked: not Blocked(client)
    admit Order(order, client)
    admit Waiting(order)
    admit Desk(actor)
transformation send(order):
    bind waits: Waiting(order)
    retract Waiting(order)
invariant no_order_of_a_blocked_client:
    Order(_, client) implies not Blocked(client)
"
        ))
        .unwrap(),
    );
    provision_indexes(&d.pool, &[&program], false)
        .await
        .unwrap();
    run_sql(
        &d.pool,
        "CREATE TABLE public.locked (relations bigint);
         CREATE FUNCTION public.count_locks() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
             INSERT INTO public.locked SELECT count(DISTINCT relation) FROM pg_locks
              WHERE pid = pg_backend_pid() AND relation IN (
                  SELECT 'morpholog.claims'::regclass
                  UNION ALL SELECT inhrelid FROM pg_inherits WHERE inhparent = 'morpholog.claims'::regclass);
             RETURN NEW; END $$;
         CREATE TRIGGER count_locks BEFORE INSERT ON morpholog.audit
             FOR EACH ROW EXECUTE FUNCTION public.count_locks();",
    )
    .await;
    let act = async |pool: &PgPool, name: &str, args: &[&str]| {
        let done = propose_against_pg(
            pool,
            &program,
            &common::attested(&Transition {
                transformation_name: name.into(),
                args: args.iter().map(|a| subj(a)).collect(),
                actor: "desk".into(),
                decided_at: None,
            }),
        )
        .await
        .unwrap();
        common::expect_committed(done);
    };
    let most = async |run: &str| {
        let one = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with((*d.pool.connect_options()).clone())
            .await
            .unwrap();
        run_sql(&d.pool, "TRUNCATE public.locked").await;
        for n in 0..12 {
            act(&one, "place", &[&format!("{run}{n}"), "acme"]).await;
            act(&one, "send", &[&format!("{run}{n}")]).await;
        }
        one.close().await;
        texts(&d.pool, "SELECT max(relations)::text FROM public.locked").await
    };
    act(&d.pool, "others", &[]).await;
    act(&d.pool, "place", &["first", "acme"]).await;
    move_predicate(&d.pool, "Order", true, &LockPolicy::default())
        .await
        .unwrap();
    let before = most("before").await;
    for predicate in &others {
        move_predicate(&d.pool, predicate, true, &LockPolicy::default())
            .await
            .unwrap();
    }
    assert_eq!(most("after").await, before);
    d.finish().await;
}

/// An index for the predicate alone moves with it. Any other that may hold
/// its claims stays and is named, or stops the move if it refuses claims:
/// what it lets in is not worked out from its condition. So does anything
/// else on the part that would not go with the claims. A move that is
/// stopped changes nothing.
#[tokio::test]
async fn what_an_operator_added_moves_or_stops_the_move() {
    let d = Deployment::new(&name("theirs")).await;
    commit_entry(&d.pool, "e1").await;
    let on = "SELECT concat_ws(' ', indexname, CASE tablename WHEN 'claims_shared' THEN 'shared' ELSE 'own' END)
                FROM pg_indexes WHERE schemaname = 'morpholog' AND indexname LIKE 'their_%' ORDER BY 1";
    let layout = "SELECT concat_ws(' ', c.relname, pg_get_constraintdef(k.oid))
                    FROM pg_class c LEFT JOIN pg_constraint k ON k.conrelid = c.oid
                   WHERE c.relname LIKE 'claims%' AND c.relkind IN ('r', 'p') ORDER BY 1";
    let refuses = async |apart: bool, make: &str, named: &str, unmake: &str| {
        run_sql(&d.pool, make).await;
        let before = (texts(&d.pool, on).await, texts(&d.pool, layout).await);
        for done in [
            plan_move(&d.pool, "JournalLine", apart).await,
            move_predicate(&d.pool, "JournalLine", apart, &briefly()).await,
        ] {
            let said = done.expect_err(make).to_string();
            assert!(said.contains(named), "{make}: {said}");
        }
        let after = (texts(&d.pool, on).await, texts(&d.pool, layout).await);
        assert_eq!(after, before, "{make}");
        run_sql(&d.pool, unmake).await;
    };
    run_sql(
        &d.pool,
        "CREATE INDEX their_own ON morpholog.claims_shared (asserted_at) WHERE predicate_name = 'JournalLine';
         CREATE INDEX their_pair ON morpholog.claims_shared (asserted_at)
             WHERE predicate_name = 'JournalLine' OR predicate_name = 'JournalEntry';
         CREATE INDEX their_recent ON morpholog.claims_shared (asserted_at)
             WHERE predicate_name = 'JournalLine' AND asserted_at > '2020-01-01';
         CREATE UNIQUE INDEX their_entries ON morpholog.claims_shared (arguments_hash) WHERE predicate_name = 'JournalEntry';",
    )
    .await;
    for condition in [
        "predicate_name <> 'Other'",
        "(predicate_name = 'JournalLine') IS NOT TRUE",
        "predicate_name = 'JournalLine' AND asserted_at > '2020-01-01'",
        "asserted_at > '2020-01-01'",
    ] {
        refuses(
            true,
            &format!(
                "CREATE UNIQUE INDEX their_key ON morpholog.claims_shared (arguments_hash) WHERE {condition}"
            ),
            "index their_key",
            "DROP INDEX morpholog.their_key",
        )
        .await;
    }
    refuses(
        true,
        "ALTER TABLE morpholog.claims_shared ADD CONSTRAINT their_rule UNIQUE (asserted_in, arguments_hash)",
        "index their_rule",
        "ALTER TABLE morpholog.claims_shared DROP CONSTRAINT their_rule",
    )
    .await;
    refuses(
        true,
        "CREATE FUNCTION public.told() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         CREATE TRIGGER telling AFTER INSERT ON morpholog.claims_shared FOR EACH ROW EXECUTE FUNCTION public.told()",
        "trigger telling",
        "DROP TRIGGER telling ON morpholog.claims_shared",
    )
    .await;
    // One on the whole acts on every part, a new one too.
    run_sql(
        &d.pool,
        "CREATE TRIGGER on_all AFTER INSERT ON morpholog.claims FOR EACH ROW EXECUTE FUNCTION public.told();
         ALTER TABLE morpholog.claims_shared ADD CONSTRAINT copied CHECK (asserted_at > '2020-01-01')",
    )
    .await;
    let plan = move_predicate(&d.pool, "JournalLine", true, &briefly())
        .await
        .unwrap();
    assert_eq!(plan.left_behind, ["their_pair", "their_recent"]);
    assert_eq!(
        texts(&d.pool, on).await,
        [
            "their_entries shared",
            "their_own own",
            "their_pair shared",
            "their_recent shared"
        ]
    );

    let part = own_part(&d.pool).await;
    for (make, named, unmake) in [
        (
            "CREATE INDEX their_new ON {part} (asserted_at)",
            "index their_new",
            "DROP INDEX morpholog.their_new",
        ),
        (
            "ALTER TABLE {part} ADD CONSTRAINT small CHECK (jsonb_array_length(arguments) < 9)",
            "constraint small",
            "ALTER TABLE {part} DROP CONSTRAINT small",
        ),
        (
            "CREATE TRIGGER telling AFTER INSERT ON {part} FOR EACH ROW EXECUTE FUNCTION public.told()",
            "trigger telling",
            "DROP TRIGGER telling ON {part}",
        ),
        (
            "CREATE VIEW public.direct AS SELECT arguments FROM {part}",
            "view direct",
            "DROP VIEW public.direct",
        ),
        (
            "CREATE FUNCTION public.named({part}) RETURNS text LANGUAGE sql AS 'SELECT $1.predicate_name'",
            "function named(",
            "DROP FUNCTION public.named",
        ),
        (
            "CREATE STATISTICS public.theirs ON asserted_in, asserted_at FROM {part}",
            "statistics object theirs",
            "DROP STATISTICS public.theirs",
        ),
        (
            "CREATE PUBLICATION theirs FOR TABLE {part}",
            "publication",
            "DROP PUBLICATION theirs",
        ),
    ] {
        let on_part = |sql: &str| sql.replace("{part}", &part);
        refuses(false, &on_part(make), named, &on_part(unmake)).await;
    }
    move_predicate(&d.pool, "JournalLine", false, &briefly())
        .await
        .unwrap();
    assert_eq!(
        texts(&d.pool, on).await,
        [
            "their_entries shared",
            "their_own shared",
            "their_pair shared",
            "their_recent shared"
        ]
    );
    d.finish().await;
}

/// A requirement that an operator's index meets has no index of ours to
/// say which predicate it is about. Its statistics still follow the
/// predicate, and provisioning another programme does not prune them.
#[tokio::test]
async fn statistics_follow_a_requirement_an_operators_index_meets() {
    let d = Deployment::new(&name("external")).await;
    let program = ledger();
    commit_entry(&d.pool, "e1").await;
    let wanted = plan_indexes(&d.pool, &[&program], false).await.unwrap();
    for (n, entry) in wanted
        .entries
        .iter()
        .filter(|e| e.predicate == "JournalLine")
        .enumerate()
    {
        run_sql(
            &d.pool,
            &format!(
                "CREATE INDEX theirs_{n} ON morpholog.claims_shared (({})) WHERE {}",
                entry.expression_sql, entry.partial_predicate_sql
            ),
        )
        .await;
    }
    provision_indexes(&d.pool, &[&program], false)
        .await
        .unwrap();
    move_predicate(&d.pool, "JournalLine", true, &briefly())
        .await
        .unwrap();
    let statistics =
        "SELECT s.stxname::text FROM pg_statistic_ext s JOIN pg_class c ON c.oid = s.stxrelid
                       WHERE c.relname LIKE 'claims\\_of\\_%' ORDER BY 1";
    let held = texts(&d.pool, statistics).await;
    assert!(!held.is_empty());

    let other = pg_program(
        morpholog_surface::parse_program(
            "program other
predicate Unrelated(n: Subject)
transformation note(n):
    admit Unrelated(n)
",
        )
        .unwrap(),
    );
    provision_indexes(&d.pool, &[&other], true).await.unwrap();
    assert_eq!(texts(&d.pool, statistics).await, held);

    // As a binary from before the predicate was recorded left it.
    run_sql(
        &d.pool,
        "UPDATE morpholog.index_requirement SET predicate_name = NULL
          WHERE spec_digest NOT IN (SELECT spec_digest FROM morpholog.managed_index)",
    )
    .await;
    let report = provision_indexes(&d.pool, &[&other], true).await.unwrap();
    assert_eq!(report.positions_unknown_for, ["double_entry_ledger"]);
    assert_eq!(texts(&d.pool, statistics).await, held);
    d.finish().await;
}
