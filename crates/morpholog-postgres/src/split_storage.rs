//! A predicate split by one field, and brought back: nothing is lost, the
//! lists say where every claim is, and what the record decides is as it was.
//!
//! The attacker capability modelled is none: an operator, and the roles the
//! database gives an application. `DATABASE_URL`-gated.

use morpholog_core::{PreparedProgram, Transition};
use morpholog_test_support::subj;
use sqlx::postgres::PgConnectOptions;
use sqlx::{ConnectOptions, PgPool};

use crate::storage::{move_predicate_holding, split_predicate};
use crate::{
    ListDifference, ListsVerification, LockPolicy, PgError, PgProgram, PgProposalOutcome, Proposal,
    propose_against_pg, verify_lists,
};

const DESK: &str = "program desk
predicate Placed(order: Subject, contract: Subject, trader: Subject)
    unique by (order)
predicate Halted(contract: Subject)
transformation place(order, contract, trader):
    require trading: not Halted(contract)
    require unused: not Placed(order, _, _)
    admit Placed(order, contract, trader)
transformation cancel(order):
    bind Placed(order, contract, trader)
    retract Placed(order, contract, trader)
transformation halt(contract):
    admit Halted(contract)
invariant one_order_a_trader:
    (Placed(a, contract, trader) and Placed(b, contract, trader)) implies a = b
";

fn programme(source: &str) -> PreparedProgram {
    PreparedProgram::new(morpholog_surface::parse_program(source).expect("parses"))
        .expect("prepares")
}

struct Desk {
    pool: PgPool,
    program: PgProgram,
}

impl Desk {
    /// An empty record that knows the programme.
    async fn empty() -> Self {
        let url = std::env::var("DATABASE_URL")
            .expect("DATABASE_URL must be set for these tests (e.g. postgres:///morpholog_dev)");
        let pool = PgPool::connect(&crate::with_connection_defaults(&url))
            .await
            .expect("failed to connect to PostgreSQL test database");
        crate::testing::reset_database(&pool).await.expect("reset");
        let desk = Self::over(pool);
        desk.back().await;
        desk.declared().await
    }

    fn over(pool: PgPool) -> Self {
        Self {
            pool,
            program: PgProgram::new(programme(DESK)),
        }
    }

    async fn declared(self) -> Self {
        crate::declare_fields(&self.pool, &[programme(DESK)], None)
            .await
            .expect("declares");
        self
    }

    /// With thirty orders in ten contracts.
    async fn trading() -> Self {
        Self::empty().await.traded().await
    }

    async fn traded(self) -> Self {
        let desk = self;
        for n in 0..30 {
            let (order, contract) = (format!("o{n}"), format!("c{}", n % 10));
            desk.accepts("place", &[&order, &contract, &format!("t{n}")])
                .await;
        }
        desk
    }

    async fn act(&self, name: &str, args: &[&str]) -> PgProposalOutcome {
        let act = Proposal::gateway(&Transition {
            transformation_name: name.into(),
            args: args.iter().map(|a| subj(a)).collect(),
            actor: "desk".into(),
            decided_at: None,
        });
        propose_against_pg(&self.pool, &self.program, &act)
            .await
            .expect("runs")
    }

    async fn accepts(&self, name: &str, args: &[&str]) {
        let done = self.act(name, args).await;
        assert!(
            matches!(done, PgProposalOutcome::Committed { .. }),
            "{name} {args:?}: {done:?}"
        );
    }

    async fn split(&self, listed: &[&str]) -> Result<crate::MovePlan, PgError> {
        let policy = LockPolicy::default();
        split_predicate(
            &self.pool,
            self.program.prepared(),
            "Placed",
            "contract",
            listed,
            &policy,
        )
        .await
    }

    async fn back(&self) {
        let stored = crate::stored_predicates(&self.pool).await.expect("asks");
        for predicate in stored.into_iter().filter(|s| s.apart) {
            let policy = LockPolicy::default();
            crate::move_predicate(&self.pool, &predicate.predicate, false, &policy)
                .await
                .expect("comes back");
        }
    }

    async fn texts(&self, sql: &str) -> Vec<String> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .fetch_all(&self.pool)
            .await
            .expect("asks")
    }

    async fn run(&self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(&self.pool)
            .await
            .expect("runs");
    }

    async fn claims(&self) -> Vec<String> {
        self.texts(
            "SELECT concat_ws(' ', predicate_name, arguments, asserted_in, asserted_at)
               FROM morpholog.claims ORDER BY 1",
        )
        .await
    }

    /// The list, by name.
    async fn list(&self) -> String {
        let found = self
            .texts("SELECT relname::text FROM pg_class WHERE relname LIKE 'ids\\_of\\_%' AND relkind = 'p'")
            .await;
        assert_eq!(found.len(), 1, "{found:?}");
        found[0].clone()
    }

    /// The listed fields, after holding every row to a claim and every claim
    /// to its rows.
    async fn listed(&self) -> Vec<String> {
        let list = self.list().await;
        let fields = self
            .texts(&format!(
                "SELECT substring(relid::regclass::text FROM '\\d+$') FROM pg_partition_tree('morpholog.{list}')
                  WHERE isleaf ORDER BY 1"
            ))
            .await;
        let key = "morpholog.claim_digest(morpholog.value_key_v1";
        let due = fields
            .iter()
            .map(|f| {
                format!(
                    "SELECT {f}, {key}(arguments -> {f})), {key}(arguments -> 1)), arguments_hash
                       FROM morpholog.claims WHERE predicate_name = 'Placed'"
                )
            })
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        let differ = self
            .texts(&format!(
                "SELECT x::text FROM ((({due}) EXCEPT ALL TABLE morpholog.{list})
                            UNION ALL (TABLE morpholog.{list} EXCEPT ALL ({due}))) x"
            ))
            .await;
        assert_eq!(differ, Vec::<String>::new(), "the list is not exact");
        let held = self
            .texts(&format!("SELECT count(*)::text FROM morpholog.{list}"))
            .await;
        let rows = held[0].parse().expect("is a number");
        assert_eq!(
            self.verified().await,
            Some(ListsVerification::Exact { rows })
        );
        fields
    }

    async fn verified(&self) -> Option<ListsVerification> {
        verify_lists(&self.pool).await.expect("verifies")
    }

    /// Everything the record's schema holds, by kind and name.
    async fn objects(&self) -> Vec<String> {
        self.texts(
            "SELECT concat_ws(' ', relkind, relname) FROM pg_class WHERE relnamespace = 'morpholog'::regnamespace
             UNION ALL SELECT 'function ' || oid::regprocedure FROM pg_proc WHERE pronamespace = 'morpholog'::regnamespace
             UNION ALL SELECT 'statistics ' || stxname FROM pg_statistic_ext WHERE stxnamespace = 'morpholog'::regnamespace
             UNION ALL SELECT 'trigger ' || tgname FROM pg_trigger WHERE NOT tgisinternal
             ORDER BY 1",
        )
        .await
    }
}

fn refusal(done: Result<crate::MovePlan, PgError>) -> String {
    match done {
        Err(PgError::InvalidState(why)) => why,
        other => panic!("not refused: {other:?}"),
    }
}

/// Split, brought back and split again, the claims are the ones there were
/// and nothing is left behind.
#[tokio::test]
async fn a_split_and_its_return_lose_nothing() {
    let desk = Desk::trading().await;
    let (claims, objects) = (desk.claims().await, desk.objects().await);
    let made = |o: &&String| o.contains("claims_of_") || o.contains("ids_of_");
    assert_eq!(objects.iter().find(made), None, "left by another test");
    for _ in 0..2 {
        let moved = desk.split(&["order"]).await.expect("splits");
        assert!(
            moved.apart && !moved.there && moved.claims == 30,
            "{moved:?}"
        );
        assert_eq!(desk.claims().await, claims);
        assert_eq!(desk.listed().await, ["0"]);
        let used = desk
            .texts(
                "SELECT DISTINCT tableoid::regclass::text FROM morpholog.claims WHERE predicate_name = 'Placed'",
            )
            .await;
        assert!(
            (5..=10).contains(&used.len()),
            "ten contracts are in {used:?}"
        );
        assert!(desk.split(&["order"]).await.expect("splits").there);

        desk.back().await;
        assert_eq!(desk.claims().await, claims);
        assert_eq!(desk.objects().await, objects);
    }
}

/// From a part of its own, too.
#[tokio::test]
async fn a_predicate_apart_can_be_split() {
    let desk = Desk::trading().await;
    let claims = desk.claims().await;
    let policy = LockPolicy::default();
    crate::move_predicate(&desk.pool, "Placed", true, &policy)
        .await
        .expect("moves");
    desk.split(&["order"]).await.expect("splits");
    assert_eq!(desk.claims().await, claims);
    assert_eq!(desk.listed().await, ["0"]);
    let apart = crate::move_predicate(&desk.pool, "Placed", true, &policy)
        .await
        .expect("moves");
    assert!(!apart.there, "a split part is not one table");
    assert_eq!(desk.claims().await, claims);
    desk.back().await;
}

/// The same acts are accepted and refused, by the same rules, and the list
/// follows each.
#[tokio::test]
async fn acts_on_a_split_record_decide_what_they_did() {
    let acts: [(&str, &[&str]); 7] = [
        ("place", &["o1", "c5", "t90"]),
        ("place", &["new", "c5", "t5"]),
        ("place", &["new", "c5", "t90"]),
        ("cancel", &["o1"]),
        ("place", &["o1", "c7", "t1"]),
        ("halt", &["c7"]),
        ("place", &["more", "c7", "t91"]),
    ];
    let mut told = Vec::new();
    for split in [false, true] {
        let desk = Desk::trading().await;
        if split {
            desk.split(&["order", "trader"]).await.expect("splits");
        }
        let mut outcomes = Vec::new();
        for (name, args) in acts {
            outcomes.push(match desk.act(name, args).await {
                PgProposalOutcome::Committed { .. } => "committed".to_string(),
                PgProposalOutcome::Rejected {
                    reason,
                    rule,
                    witness,
                    ..
                } => format!("{rule:?} {reason} {witness:?}"),
            });
            if split {
                assert_eq!(desk.listed().await, ["0", "2"]);
            }
        }
        let kept = desk
            .texts("SELECT arguments::text FROM morpholog.claims ORDER BY 1")
            .await;
        desk.back().await;
        told.push((outcomes, kept));
    }
    assert!(
        told[0].0.iter().filter(|o| *o == "committed").count() == 4,
        "{told:?}"
    );
    assert_eq!(told[0], told[1]);
}

/// Verification compares whole rows with what the claims give, so it finds
/// one that is gone, one too many, and one that is there and wrong, and says
/// whose it is. The attacker can write the lists, or turn the trigger off.
#[tokio::test]
async fn verification_finds_every_way_a_list_can_be_wrong() {
    let desk = Desk::trading().await;
    assert_eq!(desk.verified().await, None, "nothing is split");
    desk.split(&[]).await.expect("splits");
    let none = Some(ListsVerification::Exact { rows: 0 });
    assert_eq!(desk.verified().await, none, "split, with no list");
    desk.split(&["order", "trader"]).await.expect("adds lists");
    let policy = LockPolicy::default();
    let halted = ["contract"];
    let prepared = desk.program.prepared();
    split_predicate(&desk.pool, prepared, "Halted", "contract", &halted, &policy)
        .await
        .expect("splits");
    desk.accepts("halt", &["c99"]).await;
    let exact = Some(ListsVerification::Exact { rows: 61 });
    assert_eq!(desk.verified().await, exact);

    let of = |predicate| {
        format!(
            "morpholog.ids_of_{}",
            crate::compiled::short_digest(predicate)
        )
    };
    let (placed, stopped) = (of("Placed"), of("Halted"));
    let one = format!("arguments_hash = (SELECT min(arguments_hash) FROM {placed}) AND field = 0");
    let differ = |found: &[(&str, i64, i64)]| {
        let predicates = found
            .iter()
            .map(|(predicate, missing, extra)| ListDifference {
                predicate: (*predicate).into(),
                missing: *missing,
                extra: *extra,
            });
        Some(ListsVerification::Differ {
            predicates: predicates.collect(),
        })
    };
    let wrong = "decode(repeat('00', 32), 'hex')";
    let stray = format!("VALUES (0, {wrong}, {wrong}, {wrong})");
    let changes = [
        ("gone", format!("DELETE FROM {placed} WHERE {one}"), (1, 0)),
        (
            "one too many",
            format!("INSERT INTO {placed} {stray}"),
            (0, 1),
        ),
        (
            "the place",
            format!("UPDATE {placed} SET place = {wrong} WHERE {one}"),
            (1, 1),
        ),
        (
            "the value",
            format!("UPDATE {placed} SET digest = {wrong} WHERE {one}"),
            (1, 1),
        ),
        (
            "the field",
            format!("UPDATE {placed} SET field = 2 WHERE {one}"),
            (1, 1),
        ),
        (
            "the claim",
            format!("UPDATE {placed} SET arguments_hash = {wrong} WHERE {one}"),
            (1, 1),
        ),
        (
            "twice",
            format!(
                "ALTER TABLE {placed} DROP CONSTRAINT {}_pkey;
                 INSERT INTO {placed} SELECT * FROM {placed} WHERE {one}",
                placed.trim_start_matches("morpholog.")
            ),
            (0, 1),
        ),
        (
            "the trigger off",
            format!(
                "ALTER TABLE {} DISABLE TRIGGER USER;
                 DELETE FROM morpholog.claims WHERE predicate_name = 'Placed' AND arguments_hash =
                     (SELECT min(arguments_hash) FROM {placed})",
                placed.replace("ids_of_", "claims_of_")
            ),
            (0, 2),
        ),
        ("a list dropped", format!("DROP TABLE {placed}_2"), (29, 0)),
        (
            "every list dropped",
            format!("DROP TABLE {placed}_0, {placed}_2"),
            (58, 0),
        ),
        (
            "and what they were parts of",
            format!("DROP TABLE {placed}"),
            (58, 0),
        ),
    ];
    for (what, change, (missing, extra)) in changes {
        let mut tx = desk.pool.begin().await.expect("begins");
        sqlx::raw_sql(sqlx::AssertSqlSafe(change))
            .execute(&mut *tx)
            .await
            .expect(what);
        tx.commit().await.expect("commits");
        let found = desk.verified().await;
        assert_eq!(found, differ(&[("Placed", missing, extra)]), "{what}");
        // Bringing it back and splitting it again makes the lists anew.
        crate::move_predicate(&desk.pool, "Placed", false, &policy)
            .await
            .expect("comes back");
        desk.split(&["order", "trader"]).await.expect("splits");
        assert!(
            matches!(desk.verified().await, Some(ListsVerification::Exact { .. })),
            "{what}"
        );
    }

    desk.run(&format!("DELETE FROM {placed}; DELETE FROM {stopped}"))
        .await;
    assert_eq!(
        desk.verified().await,
        differ(&[("Halted", 1, 0), ("Placed", 58, 0)])
    );
    desk.back().await;
}

/// A split predicate with no claims needs its lists too: the next claim goes
/// into them. One that is gone is found before then.
#[tokio::test]
async fn verification_finds_an_empty_list_that_is_gone() {
    let desk = Desk::empty().await;
    let exact = Some(ListsVerification::Exact { rows: 0 });
    let differ = Some(ListsVerification::Differ {
        predicates: vec![ListDifference {
            predicate: "Placed".into(),
            missing: 0,
            extra: 0,
        }],
    });
    desk.split(&[]).await.expect("splits");
    assert_eq!(desk.verified().await, exact, "split, with no list");
    desk.split(&["order", "trader"]).await.expect("adds lists");
    assert_eq!(desk.verified().await, exact);
    let list = format!("morpholog.{}", desk.list().await);
    for change in [
        format!("DROP TABLE {list}_2"),
        format!("ALTER TABLE {list} DETACH PARTITION {list}_2"),
        format!("DROP TABLE {list}_0, {list}_2"),
        format!("DROP TABLE {list}"),
    ] {
        desk.run(&change).await;
        assert_eq!(desk.verified().await, differ, "{change}");
        desk.back().await;
        desk.run(&format!("DROP TABLE IF EXISTS {list}_2")).await;
        desk.split(&["order", "trader"]).await.expect("splits");
        assert_eq!(desk.verified().await, exact, "{change}");
    }
    desk.accepts("place", &["o1", "c1", "t1"]).await;
    assert_eq!(desk.listed().await, ["0", "2"]);
    desk.back().await;
}

/// Two programmes need different lists. The second adds its own, and what
/// the first needs stays.
#[tokio::test]
async fn a_list_is_added_and_none_is_taken_away() {
    let desk = Desk::trading().await;
    desk.split(&[]).await.expect("splits");
    for (wanted, held) in [
        (vec!["trader"], vec!["2"]),
        (vec!["order"], vec!["0", "2"]),
        (vec!["trader"], vec!["0", "2"]),
    ] {
        desk.split(&wanted).await.expect("adds");
        assert_eq!(desk.listed().await, held);
        desk.accepts(
            "place",
            &[
                &format!("after {wanted:?} {held:?}"),
                "c3",
                &format!("{held:?}{wanted:?}"),
            ],
        )
        .await;
        assert_eq!(desk.listed().await, held);
    }
    desk.back().await;
}

/// What a split cannot keep is refused before anything changes.
#[tokio::test]
async fn a_split_refuses_what_it_cannot_keep() {
    let desk = Desk::trading().await;
    desk.run(
        "CREATE UNIQUE INDEX theirs ON morpholog.claims_shared ((arguments -> 0)) WHERE predicate_name = 'Placed'",
    )
    .await;
    let why = refusal(desk.split(&["order"]).await);
    assert!(why.contains("unique index theirs"), "{why}");
    desk.run("DROP INDEX morpholog.theirs").await;

    desk.split(&["order"]).await.expect("splits");
    let policy = LockPolicy::default();
    let by_trader = split_predicate(
        &desk.pool,
        desk.program.prepared(),
        "Placed",
        "trader",
        &[],
        &policy,
    );
    let why = refusal(by_trader.await);
    assert!(why.contains("split by another field"), "{why}");

    // Put on one part, it would be lost with it.
    let part = desk
        .texts("SELECT min(relid::regclass::text) FROM pg_partition_tree('morpholog.claims') WHERE isleaf AND level = 2")
        .await;
    desk.run(&format!(
        "CREATE INDEX on_one ON {} (asserted_at);
         CREATE FUNCTION public.told_of() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NULL; END';
         CREATE TRIGGER telling AFTER INSERT ON {} FOR EACH ROW EXECUTE FUNCTION public.told_of()",
        part[0], part[0]
    ))
    .await;
    let why = refusal(crate::move_predicate(&desk.pool, "Placed", false, &policy).await);
    assert!(
        why.contains("index on_one") && why.contains("trigger telling"),
        "{why}"
    );
    desk.run(&format!(
        "DROP INDEX morpholog.on_one; DROP TRIGGER telling ON {}; DROP FUNCTION public.told_of()",
        part[0]
    ))
    .await;
    desk.back().await;
}

/// A predicate nobody declared, or declared otherwise, would have every part
/// read by the first act that brings it.
#[tokio::test]
async fn a_split_asks_for_the_fields_declared_here() {
    let desk = Desk::empty().await;
    desk.split(&["order"]).await.expect("an empty one splits");
    desk.back().await;
    desk.run(
        "UPDATE morpholog.claim_fields SET replaced_at = now() WHERE predicate_name = 'Placed'",
    )
    .await;
    let why = refusal(desk.split(&["order"]).await);
    assert!(why.contains("is not declared in this database"), "{why}");
    for (predicate, by, says) in [
        ("Nobody", "contract", "keeps no claims of `Nobody`"),
        ("Placed", "nothing", "has no field `nothing`"),
    ] {
        let policy = LockPolicy::default();
        let asked = split_predicate(
            &desk.pool,
            desk.program.prepared(),
            predicate,
            by,
            &[],
            &policy,
        );
        let why = refusal(asked.await);
        assert!(why.contains(says), "{why}");
    }
}

/// Stopped when all is done but the commit, a split has changed nothing.
#[tokio::test]
async fn a_split_that_is_stopped_changes_nothing() {
    let desk = Desk::trading().await;
    let (claims, objects) = (desk.claims().await, desk.objects().await);
    let to = crate::storage::Place::Split(crate::split::Split {
        by: 1,
        listed: [0].into(),
    });
    let policy = LockPolicy::default();
    let (done, ready) = tokio::sync::oneshot::channel();
    let cut = move_predicate_holding(&desk.pool, "Placed", &to, &policy, async || {
        done.send(()).expect("waits");
        std::future::pending::<()>().await;
    });
    tokio::select! {
        ended = cut => panic!("it did not wait: {ended:?}"),
        _ = ready => {}
    }
    assert_eq!(desk.claims().await, claims);
    assert_eq!(desk.objects().await, objects);
    desk.accepts("place", &["next", "c1", "t99"]).await;
}

impl Desk {
    async fn provision(&self, prune: bool) -> Vec<(crate::IndexAction, String)> {
        let report = crate::provision_indexes(&self.pool, &[&self.program], prune)
            .await
            .expect("provisions");
        assert!(report.applied, "{report:?}");
        let entries = report.entries.into_iter();
        entries
            .map(|e| (e.action, format!("{} {:?}", e.predicate, e.positions)))
            .collect()
    }

    /// Morpholog's indexes on the predicate that can be split: what each is
    /// over, where it is, whether it has a condition, and whether it is good.
    async fn indexes(&self) -> Vec<String> {
        self.texts(
            "SELECT concat_ws(' ', pg_get_expr(i.indexprs, i.indrelid), c.relkind,
                              CASE WHEN i.indpred IS NULL THEN 'for all' ELSE 'for one' END,
                              CASE WHEN i.indisvalid THEN 'good' ELSE 'broken' END,
                              (SELECT count(*) FROM pg_inherits h JOIN pg_index p ON p.indexrelid = h.inhrelid
                                WHERE h.inhparent = c.oid AND p.indisvalid))
               FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
              WHERE c.relname LIKE 'morpholog\\_ci\\_placed\\_%' ORDER BY 1",
        )
        .await
    }
}

/// The indexes go where the predicate goes, over its parts and back, and
/// provisioning finds them there.
#[tokio::test]
async fn indexes_follow_a_split_and_its_return() {
    use crate::IndexAction::Keep;
    let desk = Desk::trading().await;
    desk.provision(true).await;
    let (shared, known) = (desk.indexes().await, desk.provision(true).await);
    assert!(
        shared.len() > 1 && shared.iter().all(|i| i.ends_with(" i for one good 0")),
        "{shared:?}"
    );
    desk.split(&["order"]).await.expect("splits");
    let over: Vec<String> = shared
        .iter()
        .map(|i| i.replace(" i for one good 0", " I for all good 64"))
        .collect();
    assert_eq!(desk.indexes().await, over);
    assert!(known.iter().all(|(action, _)| *action == Keep), "{known:?}");
    assert_eq!(desk.provision(true).await, known);
    let about = desk
        .texts(
            "SELECT stxname::text FROM pg_statistic_ext s JOIN pg_class c ON c.oid = s.stxrelid
              WHERE c.relname LIKE 'claims\\_of\\_%'",
        )
        .await;
    assert_eq!(
        about,
        Vec::<String>::new(),
        "PostgreSQL estimates from the indexes"
    );
    desk.back().await;
    assert_eq!(desk.indexes().await, shared);
    assert_eq!(desk.provision(true).await, known);
}

/// Built where the predicate is split already, and by a run that carries on
/// from one that stopped with one part built and not joined, one broken,
/// and the others without any.
#[tokio::test]
async fn a_build_over_the_parts_carries_on_where_it_stopped() {
    use crate::IndexAction::{Create, Keep, RepairInvalid};
    let desk = Desk::trading().await;
    desk.provision(true).await;
    let whole = desk.indexes().await.len();
    desk.split(&["order"]).await.expect("splits");
    let over = desk.indexes().await;
    desk.run(
        "DO $$ DECLARE name text; BEGIN
             FOR name IN SELECT relname FROM pg_class WHERE relkind = 'I' AND relname LIKE 'morpholog\\_ci\\_placed\\_%'
             LOOP EXECUTE format('DROP INDEX morpholog.%I', name); END LOOP; END $$",
    )
    .await;
    let made = |done: &[(crate::IndexAction, String)], action| {
        done.iter()
            .filter(|(a, what)| *a == action && what.starts_with("Placed"))
            .count()
    };
    let first = desk.provision(false).await;
    assert_eq!(made(&first, Create), whole, "{first:?}");
    assert_eq!(desk.indexes().await, over);

    let one = desk
        .texts("SELECT min(relname)::text FROM pg_class WHERE relkind = 'I' AND relname LIKE 'morpholog\\_ci\\_placed\\_%'")
        .await;
    let digest = one[0].rsplit('_').next().expect("ends in its digest");
    let expression = desk
        .texts(&format!(
            "SELECT pg_get_expr(indexprs, indrelid) FROM pg_index WHERE indexrelid = 'morpholog.{}'::regclass",
            one[0]
        ))
        .await;
    let table = format!("claims_of_{}", crate::compiled::short_digest("Placed"));
    desk.run(&format!(
        "DROP INDEX morpholog.{whole};
         CREATE INDEX {whole} ON ONLY morpholog.{table} (({on}));
         CREATE INDEX morpholog_ci_part_{digest}_0 ON morpholog.{table}_0 (({on}));
         CREATE INDEX morpholog_ci_part_{digest}_1 ON morpholog.{table}_1 (({on}));
         UPDATE pg_index SET indisvalid = false
          WHERE indexrelid = 'morpholog.morpholog_ci_part_{digest}_1'::regclass;",
        whole = one[0],
        on = expression[0],
    ))
    .await;
    let second = desk.provision(false).await;
    assert_eq!(made(&second, RepairInvalid), 1, "{second:?}");
    assert_eq!(made(&second, Keep), whole - 1, "{second:?}");
    assert_eq!(desk.indexes().await, over);

    // What no programme needs is dropped, over the parts as elsewhere. Also
    // by a run that carries on from one that stopped with the whole dropped
    // and two parts that were not joined still there, one broken.
    desk.run(&format!(
        "DELETE FROM morpholog.index_requirement;
         DROP INDEX morpholog.{};
         CREATE INDEX morpholog_ci_part_{digest}_0 ON morpholog.{table}_0 (({on}));
         CREATE INDEX morpholog_ci_part_{digest}_1 ON morpholog.{table}_1 (({on}));
         UPDATE pg_index SET indisvalid = false
          WHERE indexrelid = 'morpholog.morpholog_ci_part_{digest}_1'::regclass;",
        one[0],
        on = expression[0],
    ))
    .await;
    let other = PgProgram::new(programme("program desk\npredicate Else(a: Subject)\n"));
    crate::provision_indexes(&desk.pool, &[&other], true)
        .await
        .expect("prunes");
    assert_eq!(desk.indexes().await, Vec::<String>::new());
    let left = desk
        .texts("SELECT relname::text FROM pg_class WHERE relname LIKE 'morpholog\\_ci\\_part\\_%'")
        .await;
    assert_eq!(left, Vec::<String>::new());
    desk.back().await;
}

/// The desk with other fields for an order, which it places with a contract
/// where it has one.
fn with_fields(fields: &str) -> PreparedProgram {
    programme(&format!(
        "program desk\npredicate Placed({fields})\npredicate Halted(contract: Subject)\n"
    ))
}

/// Nothing is stored, so the fields may change, but not so that the split or
/// a list has nothing to read: the next act would fail for it.
#[tokio::test]
async fn a_declaration_keeps_the_fields_a_split_reads() {
    for (listed, fields, lost) in [
        ("order", "order: Subject", "contract"),
        ("trader", "order: Subject, contract: Subject", "trader"),
        ("order", "order: Subject, trader: Subject", "contract"),
    ] {
        let desk = Desk::empty().await;
        desk.split(&[listed]).await.expect("splits");
        let other = [with_fields(fields)];
        let refused = crate::declare_fields(&desk.pool, &other, None).await;
        let why = refused.expect_err(fields).to_string();
        let said = format!("`Placed` is split in this database and needs its field `{lost}`");
        assert!(why.contains(&said), "{why}");
        assert!(why.contains("provision storage Placed --shared"), "{why}");
        desk.accepts("place", &["o1", "c1", "t1"]).await;
        desk.accepts("cancel", &["o1"]).await;
        desk.back().await;
        crate::declare_fields(&desk.pool, &other, None)
            .await
            .expect("once it is back");
    }

    // What the split does not read may go, and a field may come.
    let desk = Desk::empty().await;
    desk.split(&["order"]).await.expect("splits");
    for fields in [
        "order: Subject, contract: Subject",
        "order: Subject, contract: Subject, trader: Subject, desk: Subject",
        "order: Subject, contract: Subject, trader: Subject",
    ] {
        crate::declare_fields(&desk.pool, &[with_fields(fields)], None)
            .await
            .expect(fields);
    }
    desk.accepts("place", &["o1", "c1", "t1"]).await;
    desk.back().await;
}

/// A split that waits for its lock while the fields change is refused: the
/// positions it was going to use are those of the old fields.
#[tokio::test]
async fn a_split_asks_again_once_it_has_its_lock() {
    use crate::txn::{TxIsolation, begin_isolated_tx};
    let desk = Desk::empty().await;
    let mut change = begin_isolated_tx(&desk.pool, TxIsolation::Serializable)
        .await
        .expect("begins");
    let other = with_fields("order: Subject");
    let split = desk.split(&["order"]);
    let changed = async {
        crate::move_race::someone_waits(&desk.pool).await;
        let found: serde_json::Value =
            sqlx::query_scalar("SELECT morpholog.declare_fields($1, $2, NULL)")
                .bind(crate::fit::declares(other.program()))
                .bind([other.model_hash()])
                .fetch_one(&mut *change)
                .await
                .expect("declares");
        assert_eq!(found, serde_json::json!([]));
        change.commit().await.expect("commits");
    };
    let (split, ()) = tokio::join!(split, changed);
    let why = split.expect_err("is refused").to_string();
    assert!(why.contains("is not declared in this database"), "{why}");
    let stored = crate::stored_predicates(&desk.pool).await.expect("asks");
    assert!(stored.iter().all(|s| !s.apart), "{stored:?}");
}

/// A test that starts from a reset finds a split record empty, its lists
/// too, and can write what was there before.
#[tokio::test]
async fn a_reset_empties_a_split_record() {
    let desk = Desk::trading().await;
    desk.split(&["order"]).await.expect("splits");
    desk.provision(true).await;
    crate::testing::reset_database(&desk.pool)
        .await
        .expect("reset");
    assert_eq!(desk.listed().await, ["0"]);
    desk.accepts("place", &["o1", "c1", "t1"]).await;
    assert_eq!(desk.listed().await, ["0"]);
    desk.back().await;
}

/// A database of its own on the same server, with the roles a deployment
/// has, and nothing of either once it is done.
struct Own {
    admin: PgPool,
    name: String,
}

impl Own {
    async fn new(name: &str) -> Self {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
        let admin = PgPool::connect(&crate::with_connection_defaults(&url))
            .await
            .expect("connects");
        let own = Self {
            admin,
            // Two runs against one server must not drop each other's.
            name: format!("{name}_{}", std::process::id()),
        };
        own.clean().await;
        own.run(&format!("CREATE DATABASE {}", own.name)).await;
        own
    }

    async fn run(&self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(&self.admin)
            .await
            .expect("runs");
    }

    fn roles(&self) -> crate::DeploymentRoles {
        crate::DeploymentRoles::with_prefix(&format!("{}_", self.name)).expect("names them")
    }

    /// A pool whose every connection has `role`'s rights and no others.
    async fn pool(&self, role: Option<&str>) -> PgPool {
        let set = role.map_or("RESET ROLE".to_string(), |r| format!("SET ROLE \"{r}\""));
        let options = (*self.admin.connect_options()).clone();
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
            .connect_with(options.database(&self.name))
            .await
            .expect("connects")
    }

    async fn clean(&self) {
        self.run(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ))
        .await;
        let roles = self.roles();
        for role in [Some(roles.writer()), Some(roles.reader()), roles.executor()] {
            let role = role.expect("has every role");
            self.run(&format!("DROP ROLE IF EXISTS {role}")).await;
        }
    }
}

/// Whether the roles came before the split or after it, the writer's acts
/// go through and keep the list, and nobody but the owner can write one.
#[tokio::test]
async fn a_writer_acts_on_a_split_record_and_cannot_touch_its_lists() {
    for roles_first in [true, false] {
        let own = Own::new("morpholog_split_roles").await;
        let pool = own.pool(None).await;
        crate::initialise_schema(&pool).await.expect("initialises");
        let desk = Desk::over(pool).declared().await.traded().await;
        let roles = own.roles();
        if roles_first {
            crate::provision_least_privilege(&desk.pool, &roles)
                .await
                .expect("provisions");
        }
        desk.split(&[]).await.expect("splits");
        desk.split(&["order"]).await.expect("adds a list");
        if !roles_first {
            crate::provision_least_privilege(&desk.pool, &roles)
                .await
                .expect("provisions");
        }

        let writer = Desk::over(own.pool(Some(roles.writer())).await);
        writer.accepts("place", &["w", "c1", "t90"]).await;
        writer.accepts("cancel", &["o1"]).await;
        assert_eq!(desk.listed().await, ["0"]);
        let list = desk.list().await;
        let digest = crate::compiled::short_digest("Placed");
        for role in [roles.writer(), roles.reader()] {
            let as_role = Desk::over(own.pool(Some(role)).await);
            let can = as_role
                .texts(&format!(
                    "SELECT concat_ws(' ', privilege, has_table_privilege(c.oid, privilege))
                       FROM pg_class c, unnest(ARRAY['INSERT', 'UPDATE', 'DELETE', 'TRUNCATE', 'TRIGGER']) privilege
                      WHERE c.relname LIKE '{list}%' AND c.relkind IN ('r', 'p') AND has_table_privilege(c.oid, privilege)
                     UNION ALL SELECT 'calls the keeper'
                      WHERE has_function_privilege('morpholog.keep_ids_of_{digest}()', 'EXECUTE')"
                ))
                .await;
            assert_eq!(
                can,
                Vec::<String>::new(),
                "{role}, roles first: {roles_first}"
            );
            let read = as_role
                .texts(&format!("SELECT count(*)::text FROM morpholog.{list}"))
                .await;
            assert_eq!(read, ["30"], "{role}");
            let exact = Some(ListsVerification::Exact { rows: 30 });
            assert_eq!(as_role.verified().await, exact, "{role}");
            as_role.pool.close().await;
        }
        writer.pool.close().await;
        desk.pool.close().await;
        own.clean().await;
    }
}

/// The password as it was given: the URL holds it percent-encoded.
fn password(options: &PgConnectOptions) -> String {
    let url = options.to_url_lossy();
    percent_encoding::percent_decode_str(url.password().unwrap_or_default())
        .decode_utf8()
        .expect("is text")
        .into_owned()
}

#[test]
fn a_password_reaches_the_tools_as_it_was_given() {
    for given in ["", "plain", "a@b:c/d%40 e"] {
        let options = PgConnectOptions::new_without_pgpass()
            .host("localhost")
            .password(given);
        assert_eq!(password(&options), given);
    }
}

/// A dump of a split record restores as it was: each claim in its part, the
/// lists exact, and kept by the next act.
#[tokio::test]
async fn a_split_record_survives_a_dump_and_its_restore() {
    let bin = std::env::var("PG_BINDIR").unwrap_or("/usr/lib/postgresql/18/bin".to_string());
    if !std::path::Path::new(&bin).join("pg_dump").exists() {
        assert!(std::env::var_os("CI").is_none(), "no pg_dump in {bin}");
        eprintln!("skipped: no pg_dump in {bin}; set PG_BINDIR");
        return;
    }
    let desk = Desk::trading().await;
    desk.provision(true).await;
    desk.split(&["order", "trader"]).await.expect("splits");
    let placed =
        "SELECT concat_ws(' ', tableoid::regclass, arguments) FROM morpholog.claims ORDER BY 1";
    let (claims, parts, objects, indexes) = (
        desk.claims().await,
        desk.texts(placed).await,
        desk.objects().await,
        desk.indexes().await,
    );

    let own = Own::new("morpholog_split_restored").await;
    let options = own.admin.connect_options();
    let server = [
        (
            "PGHOST",
            options
                .get_socket()
                .map_or(options.get_host().to_string(), |s| s.display().to_string()),
        ),
        ("PGPORT", options.get_port().to_string()),
        ("PGUSER", options.get_username().to_string()),
        ("PGPASSWORD", password(&options)),
    ];
    let from = options.get_database().expect("names one").to_string();
    let program = |name: &str, args: &[&str]| {
        let mut program = std::process::Command::new(format!("{bin}/{name}"));
        program.args(args).envs(server.clone());
        program
    };
    let mut dump = program("pg_dump", &["-Fc", "-n", "morpholog", "-d", &from])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("dumps");
    let restore = program("pg_restore", &["-e", "-d", &own.name])
        .stdin(dump.stdout.take().expect("is piped"))
        .output()
        .expect("restores");
    assert!(dump.wait().expect("ends").success());
    assert!(restore.status.success(), "{restore:?}");
    desk.back().await;

    let restored = Desk::over(own.pool(None).await);
    assert_eq!(restored.claims().await, claims);
    assert_eq!(restored.texts(placed).await, parts);
    assert_eq!(restored.objects().await, objects);
    assert_eq!(restored.indexes().await, indexes);
    assert_eq!(restored.listed().await, ["0", "2"]);
    restored.accepts("cancel", &["o1"]).await;
    restored.accepts("place", &["o1", "c9", "t80"]).await;
    assert_eq!(restored.listed().await, ["0", "2"]);
    restored.back().await;
    assert_eq!(restored.claims().await.len(), claims.len());
    restored.pool.close().await;
    own.clean().await;
}
