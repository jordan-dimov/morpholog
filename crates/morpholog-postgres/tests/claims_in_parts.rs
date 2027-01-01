//! The migration that puts the claims table in parts, on a database that
//! an application has built on: what it must keep, and what it must name
//! rather than break.
//!
//! Attacker capability: none. An operator upgrades a database in use.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::format::canonical_hash;
use morpholog_examples::double_entry_ledger;
use morpholog_postgres::{PgPool, ViewsVerification, apply_migrations, render_views, verify_views};
use morpholog_test_support::subj;

mod common;
use common::run_sql;

const VIEWS: &str = "morpholog_views";

/// A database of the test's own, as migration 045 left it, with two
/// entries on record and the ledger's generated views.
struct Before {
    admin: PgPool,
    pool: PgPool,
    name: String,
}

impl Before {
    async fn new(label: &str) -> Self {
        let admin = common::test_pool().await;
        let options = (*admin.connect_options()).clone();
        let name = format!("morpholog_parts_{label}_{}", std::process::id());
        run_sql(
            &admin,
            &format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
        )
        .await;
        run_sql(&admin, &format!("CREATE DATABASE {name}")).await;
        let pool = PgPool::connect_with(options.database(&name)).await.unwrap();
        morpholog_postgres::initialise_schema(&pool).await.unwrap();
        common::commit_entry(&pool, "e1").await;
        common::commit_entry(&pool, "e2").await;
        run_sql(&pool, common::UNDO_46).await;
        let program = double_entry_ledger::program();
        let rendered = render_views(
            &program.validated().unwrap(),
            VIEWS,
            &canonical_hash(&program),
            &Default::default(),
            false,
        )
        .unwrap();
        run_sql(&pool, &rendered.sql).await;
        Self { admin, pool, name }
    }

    async fn texts(&self, sql: &str) -> Vec<String> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn drop(self) {
        self.pool.close().await;
        run_sql(
            &self.admin,
            &format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name),
        )
        .await;
    }
}

/// Stores one predicate apart, as an operator's move does.
const MOVE_ENTRIES: &str = "BEGIN;
    CREATE TABLE morpholog.claims_apart (LIKE morpholog.claims INCLUDING ALL, PRIMARY KEY (predicate_name, arguments_hash));
    WITH gone AS (DELETE FROM morpholog.claims_shared WHERE predicate_name = 'JournalEntry' RETURNING *)
    INSERT INTO morpholog.claims_apart (predicate_name, arguments, asserted_in, asserted_at)
    SELECT predicate_name, arguments, asserted_in, asserted_at FROM gone;
    ALTER TABLE morpholog.claims ATTACH PARTITION morpholog.claims_apart FOR VALUES IN ('JournalEntry');
    COMMIT;";

/// Every view over the claims is the same object after, with its owner,
/// options, grants, comment and definition, and shows every row once a
/// predicate is stored apart. A view left on the old table would go on
/// reading the shared part, and lose the rows that moved.
#[tokio::test]
async fn views_are_kept_and_follow_a_predicate_that_moves() {
    let db = Before::new("views").await;
    run_sql(
        &db.pool,
        "CREATE SCHEMA app;
         CREATE VIEW app.\"Entries\" WITH (security_barrier = true, check_option = local) AS
             SELECT predicate_name, arguments FROM morpholog.claims WHERE predicate_name = 'JournalEntry';
         COMMENT ON VIEW app.\"Entries\" IS 'ours';
         GRANT SELECT ON app.\"Entries\" TO pg_monitor;
         CREATE VIEW app.how_many AS SELECT count(*) AS n FROM app.\"Entries\";
         CREATE VIEW app.itself AS SELECT a.arguments FROM morpholog.claims a JOIN morpholog.claims b
             USING (predicate_name, arguments_hash) WHERE a.predicate_name = 'JournalEntry';
         GRANT SELECT ON morpholog.claims TO pg_monitor WITH GRANT OPTION;
         GRANT SELECT, INSERT ON morpholog.claims TO PUBLIC;
         GRANT UPDATE (arguments), REFERENCES (predicate_name) ON morpholog.claims TO pg_monitor WITH GRANT OPTION;
         ALTER DEFAULT PRIVILEGES IN SCHEMA morpholog GRANT DELETE ON TABLES TO pg_monitor;",
    )
    .await;
    let views = "SELECT concat_ws(' ', oid, oid::regclass, relowner, reloptions, relacl, \
                        obj_description(oid), pg_get_viewdef(oid))
                   FROM pg_class WHERE relkind = 'v'
                    AND relnamespace IN ('app'::regnamespace, 'morpholog_views'::regnamespace) ORDER BY 1";
    let grants = "SELECT concat_ws(' ', a.grantor, a.grantee, a.privilege_type, a.is_grantable)
                    FROM pg_class c, aclexplode(c.relacl) a
                   WHERE c.oid = 'morpholog.claims'::regclass AND a.grantee <> c.relowner
                  UNION ALL
                  SELECT concat_ws(' ', t.attname, a.grantor, a.grantee, a.privilege_type, a.is_grantable)
                    FROM pg_attribute t, aclexplode(t.attacl) a WHERE t.attrelid = 'morpholog.claims'::regclass
                   ORDER BY 1";
    let file = "SELECT c.relname::text || ' ' || c.relfilenode FROM pg_class c
                 WHERE c.relkind IN ('r', 'i') AND c.relname LIKE 'claims%' ORDER BY 1";
    let (views_before, grants_before, files_before) = (
        db.texts(views).await,
        db.texts(grants).await,
        db.texts(file).await,
    );

    apply_migrations(&db.pool).await.unwrap();

    assert_eq!(db.texts(views).await, views_before);
    assert_eq!(db.texts(grants).await, grants_before);
    let renamed: Vec<String> = db
        .texts(file)
        .await
        .iter()
        .map(|f| f.replace("claims_shared ", "claims "))
        .collect();
    let sorted = |mut files: Vec<String>| {
        files.sort();
        files
    };
    assert_eq!(
        sorted(renamed),
        sorted(files_before),
        "the same files: nothing was copied or built again"
    );
    let held_over: Vec<String> = db
        .texts(
            "SELECT a.privilege_type::text FROM pg_class c, aclexplode(c.relacl) a
              WHERE c.oid = 'morpholog.claims_shared'::regclass AND a.grantee <> c.relowner
             UNION ALL
             SELECT a.privilege_type FROM pg_attribute t, aclexplode(t.attacl) a
              WHERE t.attrelid = 'morpholog.claims_shared'::regclass",
        )
        .await;
    assert!(
        held_over.is_empty(),
        "a part is reached through the whole: {held_over:?}"
    );

    let shown =
        "SELECT concat_ws(' ', (SELECT n FROM app.how_many), (SELECT count(*) FROM app.itself),
                                  (SELECT count(*) FROM morpholog_views.journal_entry))";
    assert_eq!(db.texts(shown).await, ["2 2 2"]);
    run_sql(&db.pool, MOVE_ENTRIES).await;
    assert_eq!(db.texts(shown).await, ["2 2 2"], "after the move");
    common::commit_entry(&db.pool, "e3").await;
    assert_eq!(db.texts(shown).await, ["3 3 3"], "and with a new one");
    assert!(
        matches!(
            verify_views(&db.pool, VIEWS).await.unwrap(),
            ViewsVerification::Intact { .. }
        ),
        "the seal still holds"
    );
    db.drop().await;
}

/// Remaking a view trusts nothing: one that was altered under its seal is
/// still found altered, by name.
#[tokio::test]
async fn a_view_altered_before_is_still_found_altered() {
    let db = Before::new("altered").await;
    run_sql(
        &db.pool,
        "DO $$ BEGIN EXECUTE 'CREATE OR REPLACE VIEW morpholog_views.journal_entry AS '
             || rtrim(pg_get_viewdef('morpholog_views.journal_entry'::regclass), ';') || ' LIMIT 1'; END $$",
    )
    .await;
    let altered = async || match verify_views(&db.pool, VIEWS).await.unwrap() {
        ViewsVerification::Tampered {
            mismatched,
            missing,
        } => (mismatched, missing),
        other => panic!("{other:?}"),
    };
    let before = altered().await;
    assert_eq!(before, (vec!["journal_entry".to_string()], vec![]));
    apply_migrations(&db.pool).await.unwrap();
    assert_eq!(altered().await, before);
    db.drop().await;
}

/// A claim that is held already is a no-op. One that another's unique index
/// keeps out is not held, so the act fails and nothing is recorded.
#[tokio::test]
async fn a_claim_kept_out_by_another_index_is_not_taken_for_a_held_one() {
    let db = Before::new("unique").await;
    apply_migrations(&db.pool).await.unwrap();
    run_sql(
        &db.pool,
        "CREATE UNIQUE INDEX theirs ON morpholog.claims_shared ((arguments ->> 0)) WHERE predicate_name = 'Mark'",
    )
    .await;
    let program = common::pg_program(
        morpholog_surface::parse_program(
            "program marks
predicate Mark(on: Subject, by: Subject)
transformation mark(on, by):
    admit Mark(on, by)
",
        )
        .unwrap(),
    );
    let mark = async |by: &str| {
        morpholog_postgres::propose_against_pg(
            &db.pool,
            &program,
            &common::attested(&morpholog_core::Transition {
                transformation_name: "mark".into(),
                args: vec![subj("page"), subj(by)],
                actor: "clerk".into(),
                decided_at: None,
            }),
        )
        .await
    };
    for _ in 0..2 {
        common::expect_committed(mark("ann").await.unwrap());
    }
    let records = "SELECT operations::text FROM morpholog.audit
                    WHERE operations::text LIKE '%Mark%' ORDER BY audit_order";
    let recorded = db.texts(records).await;
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    let refused = mark("bob").await.expect_err("their index").to_string();
    assert!(
        refused.contains("`Mark`") && refused.contains("unique index"),
        "{refused}"
    );
    assert_eq!(db.texts(records).await, recorded);
    db.drop().await;
}

/// A read of the record alone leaves the claims table free, so a slow
/// export holds up no move of a predicate.
#[tokio::test]
async fn an_export_of_the_record_leaves_the_claims_free() {
    let db = Before::new("exporting").await;
    apply_migrations(&db.pool).await.unwrap();
    let take = "BEGIN; LOCK TABLE morpholog.claims IN ACCESS EXCLUSIVE MODE NOWAIT; ROLLBACK";
    let mut tail = morpholog_postgres::begin_audit_tail(&db.pool, None)
        .await
        .unwrap();
    assert!(!tail.next_page().await.unwrap().is_empty());
    run_sql(&db.pool, take).await;
    drop(tail);
    db.drop().await;
}

/// What cannot follow the claims is named, all at once, and the database
/// is left as it was.
#[tokio::test]
async fn what_cannot_follow_is_named_and_nothing_changes() {
    let db = Before::new("held").await;
    for (make, named, unmake) in [
        (
            "CREATE MATERIALIZED VIEW public.kept AS SELECT count(*) FROM morpholog.claims",
            "kept",
            "DROP MATERIALIZED VIEW public.kept",
        ),
        (
            "CREATE FUNCTION public.held() RETURNS bigint LANGUAGE sql
             BEGIN ATOMIC SELECT count(*) FROM morpholog.claims; END",
            "function public.held()",
            "DROP FUNCTION public.held()",
        ),
        (
            "CREATE TABLE public.noted (p text, h bytea,
                 FOREIGN KEY (p, h) REFERENCES morpholog.claims (predicate_name, arguments_hash))",
            "noted_p_h_fkey",
            "DROP TABLE public.noted",
        ),
        (
            "CREATE FUNCTION public.told() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
             CREATE TRIGGER telling AFTER INSERT ON morpholog.claims
                 FOR EACH ROW EXECUTE FUNCTION public.told()",
            "trigger telling",
            "DROP TRIGGER telling ON morpholog.claims; DROP FUNCTION public.told()",
        ),
        (
            "CREATE POLICY mine ON morpholog.claims USING (true)",
            "policy mine",
            "DROP POLICY mine ON morpholog.claims",
        ),
        (
            "ALTER TABLE morpholog.claims ENABLE ROW LEVEL SECURITY",
            "row security",
            "ALTER TABLE morpholog.claims DISABLE ROW LEVEL SECURITY",
        ),
        (
            "CREATE PUBLICATION feed FOR TABLE morpholog.claims",
            "publication",
            "DROP PUBLICATION feed",
        ),
        (
            "CREATE PUBLICATION everything FOR ALL TABLES",
            "publication everything",
            "DROP PUBLICATION everything",
        ),
        (
            "CREATE PUBLICATION ours FOR TABLES IN SCHEMA morpholog",
            "publication ours",
            "DROP PUBLICATION ours",
        ),
        (
            "CREATE VIEW public.alone AS SELECT count(*) FROM ONLY morpholog.claims",
            "view public.alone, which reads ONLY",
            "DROP VIEW public.alone",
        ),
        (
            "CREATE FUNCTION public.named(morpholog.claims) RETURNS text LANGUAGE sql
                 AS 'SELECT $1.predicate_name';
             SELECT public.named(c) FROM morpholog.claims AS c",
            "function public.named(morpholog.claims), which uses the type of its rows",
            "SELECT public.named(c) FROM morpholog.claims AS c;
             DROP FUNCTION public.named(morpholog.claims)",
        ),
        (
            "CREATE TABLE public.copied (kept morpholog.claims[])",
            "column kept of table public.copied",
            "DROP TABLE public.copied",
        ),
        (
            "CREATE DOMAIN public.checked AS morpholog.claims CHECK ((VALUE).predicate_name <> '')",
            "type public.checked",
            "DROP DOMAIN public.checked",
        ),
        (
            "GRANT USAGE ON SCHEMA morpholog TO pg_monitor;
             GRANT SELECT, UPDATE (arguments) ON morpholog.claims TO pg_monitor WITH GRANT OPTION;
             SET ROLE pg_monitor;
             GRANT SELECT ON morpholog.claims TO pg_read_all_stats;
             RESET ROLE",
            "SELECT on table morpholog.claims granted to pg_read_all_stats by pg_monitor",
            "REVOKE SELECT ON morpholog.claims FROM pg_monitor CASCADE",
        ),
        (
            "SET ROLE pg_monitor;
             GRANT UPDATE (arguments) ON morpholog.claims TO PUBLIC;
             RESET ROLE",
            "UPDATE on column arguments of table morpholog.claims granted to PUBLIC by pg_monitor",
            "REVOKE UPDATE (arguments) ON morpholog.claims FROM pg_monitor CASCADE",
        ),
    ] {
        run_sql(&db.pool, make).await;
        let refused = apply_migrations(&db.pool)
            .await
            .expect_err(make)
            .to_string();
        assert!(
            refused.contains("cannot be put in parts") && refused.contains(named),
            "{make}: {refused}"
        );
        assert_eq!(
            db.texts("SELECT relkind::text FROM pg_class WHERE oid = 'morpholog.claims'::regclass")
                .await,
            ["r"],
            "{make}"
        );
        run_sql(&db.pool, unmake).await;
    }
    apply_migrations(&db.pool).await.unwrap();
    db.drop().await;
}

/// The owner of the schema upgrades it, and so does an administrator. The
/// whole table belongs to the owner either way. An owner who may not
/// change a view another role made over the claims is told which.
#[tokio::test]
async fn the_owner_keeps_the_table_whoever_migrates() {
    let db = Before::new("owner").await;
    let (owner, other) = (
        format!("parts_owner_{}", std::process::id()),
        format!("parts_other_{}", std::process::id()),
    );
    run_sql(
        &db.pool,
        &format!(
            "CREATE ROLE {owner} NOLOGIN; CREATE ROLE {other} NOLOGIN;
             GRANT CREATE ON DATABASE {} TO {owner};
             ALTER SCHEMA morpholog OWNER TO {owner};
             DO $$ DECLARE t text; BEGIN
                 FOR t IN SELECT format('ALTER %s %s OWNER TO {owner}',
                                        CASE relkind WHEN 'S' THEN 'SEQUENCE' WHEN 'm' THEN 'MATERIALIZED VIEW' ELSE 'TABLE' END,
                                        oid::regclass)
                            FROM pg_class c WHERE relnamespace = 'morpholog'::regnamespace
                             AND relkind IN ('r', 'S', 'm')
                             AND NOT EXISTS (SELECT FROM pg_depend WHERE objid = c.oid AND deptype IN ('a', 'i') AND relkind = 'S')
                          UNION ALL
                          SELECT format('ALTER ROUTINE %s OWNER TO {owner}', oid::regprocedure)
                            FROM pg_proc WHERE pronamespace = 'morpholog'::regnamespace
                 LOOP EXECUTE t; END LOOP;
             END $$;
             GRANT USAGE ON SCHEMA morpholog TO {other};
             GRANT SELECT ON morpholog.claims TO {other};
             CREATE SCHEMA theirs; GRANT USAGE ON SCHEMA theirs TO {other};
             CREATE VIEW theirs.mine AS SELECT arguments FROM morpholog.claims;
             ALTER VIEW theirs.mine OWNER TO {other};",
            db.name
        ),
    )
    .await;
    let as_owner = sqlx::postgres::PgPoolOptions::new()
        .connect_with(
            (*db.pool.connect_options())
                .clone()
                .options([("role", owner.as_str())]),
        )
        .await
        .unwrap();
    let refused = apply_migrations(&as_owner).await.expect_err("not its view");
    assert!(
        refused
            .to_string()
            .contains(&format!("view theirs.mine, which belongs to {other}")),
        "{refused}"
    );

    apply_migrations(&db.pool).await.unwrap();
    let owners = "SELECT DISTINCT relname || ' ' || relowner::regrole FROM pg_class
                   WHERE relnamespace = 'morpholog'::regnamespace AND relname IN ('claims', 'claims_shared')
                   ORDER BY 1";
    let theirs = [format!("claims {owner}"), format!("claims_shared {owner}")];
    assert_eq!(db.texts(owners).await, theirs);
    assert_eq!(
        db.texts(
            "SELECT relowner::regrole::text FROM pg_class WHERE oid = 'theirs.mine'::regclass"
        )
        .await,
        std::slice::from_ref(&other)
    );
    run_sql(
        &db.pool,
        &format!("SET ROLE {other}; SELECT count(*) FROM theirs.mine; RESET ROLE"),
    )
    .await;

    // Again, by the owner alone, and with no view of anyone else's.
    run_sql(
        &db.pool,
        &format!(
            "DROP SCHEMA theirs CASCADE; DROP SCHEMA {VIEWS} CASCADE; {}",
            common::UNDO_46
        ),
    )
    .await;
    apply_migrations(&as_owner).await.unwrap();
    assert_eq!(db.texts(owners).await, theirs);

    as_owner.close().await;
    let Before { admin, pool, name } = db;
    pool.close().await;
    run_sql(&admin, &format!("DROP DATABASE {name} WITH (FORCE)")).await;
    run_sql(&admin, &format!("DROP ROLE {owner}; DROP ROLE {other}")).await;
}
