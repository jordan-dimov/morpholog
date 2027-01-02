//! The upgrade path for an existing database.
//!
//! `morpholog init` never migrates, so an existing deployment upgrades with
//! `morpholog migrate`, which carries the migrations beyond the baseline
//! inside the binary. The baseline is the schema v0.0.17 provisioned, and
//! a database that does not record it is refused by name. A missing column
//! shows up on the refusal path: the rejection log insert fails, so a
//! lawful rejection becomes a database error.
//!
//! `reset_db` only truncates, so DDL on the shared `morpholog` schema would
//! leak into every later test. Tests that change the schema work in a
//! database they create and drop, and restore anything shared before
//! asserting.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use common::{reset_db, test_pool, with_database};
use morpholog_postgres::{BASELINE_VERSION, LockPolicy, PgError};
use sqlx::PgPool;

/// The schema v0.0.17 provisioned, as `git show v0.0.17:crates/morpholog-core/sql/schema.sql`
/// prints it: where every deployment stands before this binary's
/// migrations.
const BASELINE_SCHEMA: &str = include_str!("fixtures/schema_v0.0.17.sql");

/// Run one statement whose text this test owns. The database name is a
/// literal here, never external input.
async fn ddl(pool: &PgPool, sql: String) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .map(|_| ())
}

/// An un-migrated database says so, on the path that actually breaks.
///
/// That path is the post-rollback INSERT in `write_rejection`: with the
/// column absent, a lawful refusal becomes an operational error. Commits
/// keep working, so nothing looks wrong until the first refusal.
///
/// It runs on its own database, so a panic midway cannot leave the shared
/// schema missing a column.
#[tokio::test]
async fn an_unmigrated_database_names_the_remedy_on_the_refusal_path() {
    let Ok(base) = std::env::var("DATABASE_URL") else {
        return;
    };
    // Unique per process: two runs against one server (a developer and CI on
    // the same box, or two jobs) must not drop each other's database.
    let name = format!("morpholog_drift_probe_{}", std::process::id());
    let name = name.as_str();
    let admin = morpholog_postgres::with_connection_defaults(&with_database(&base, "postgres"));
    let admin_pool = sqlx::PgPool::connect(&admin)
        .await
        .expect("connect to the maintenance database");
    ddl(&admin_pool, format!("DROP DATABASE IF EXISTS {name}"))
        .await
        .unwrap();
    ddl(&admin_pool, format!("CREATE DATABASE {name}"))
        .await
        .expect("create the throwaway database");

    let probe_url = morpholog_postgres::with_connection_defaults(&with_database(&base, name));
    let outcome = drift_probe(&probe_url).await;

    // Drop the database before asserting, so a failed assertion cannot leave
    // it behind for the next run to trip over.
    let pools_closed = sqlx::PgPool::connect(&probe_url).await;
    drop(pools_closed);
    ddl(
        &admin_pool,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await
    .unwrap();

    let err = outcome.expect_err("a refusal against a stale schema must fail operationally");
    let rendered = err.to_string();
    // The refusal was decided and only its record failed, so the error
    // says that, with the stale-schema diagnosis inside.
    assert!(
        matches!(
            &err,
            morpholog_postgres::PgError::RejectionLogFailure(inner)
                if matches!(**inner, morpholog_postgres::PgError::SchemaBehind { .. })
        ),
        "the refusal path must diagnose a stale schema, got {err:?}"
    );
    // The remedy must be something the reader can run, not a path in the
    // source tree a release user does not have.
    assert!(
        rendered.contains("morpholog migrate"),
        "the message must name the command that fixes it, got: {rendered}"
    );
}

/// The connection that creates the schema goes back to the caller's pool as
/// it came.
#[tokio::test]
async fn creating_the_schema_leaves_the_connection_as_it_was() {
    let base = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let name = format!("morpholog_as_it_was_{}", std::process::id());
    let admin = sqlx::PgPool::connect(&morpholog_postgres::with_connection_defaults(
        &with_database(&base, "postgres"),
    ))
    .await
    .unwrap();
    ddl(&admin, format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&morpholog_postgres::with_connection_defaults(
            &with_database(&base, &name),
        ))
        .await
        .unwrap();
    let settings = "SELECT string_agg(name || '=' || setting, ' ' ORDER BY name)
                      FROM pg_settings WHERE source = 'session'";
    ddl(&pool, "SET search_path = 'a b', public".to_string())
        .await
        .unwrap();
    let before: Option<String> = sqlx::query_scalar(settings).fetch_one(&pool).await.unwrap();
    morpholog_postgres::initialise_schema(&pool).await.unwrap();
    let after: Option<String> = sqlx::query_scalar(settings).fetch_one(&pool).await.unwrap();
    pool.close().await;
    ddl(&admin, format!("DROP DATABASE {name} WITH (FORCE)"))
        .await
        .unwrap();
    assert!(before.is_some());
    assert_eq!(after, before);
}

/// Provision a database at the PREVIOUS release's shape, commit once, then
/// refuse once. Returns what the refusal produced.
async fn drift_probe(
    url: &str,
) -> Result<morpholog_postgres::PgProposalOutcome, morpholog_postgres::PgError> {
    use morpholog_test_support::{dec, subj};

    let pool = sqlx::PgPool::connect(url)
        .await
        .expect("connect to the probe");
    morpholog_postgres::initialise_schema(&pool)
        .await
        .expect("provision the head schema");
    // Wind it back to the previous release: the column this binary writes.
    ddl(
        &pool,
        "ALTER TABLE morpholog.rejections DROP COLUMN witness".to_string(),
    )
    .await
    .expect("simulate a database from before the migration");

    let program = morpholog_surface::parse_program(DRIFT_FIXTURE).expect("fixture parses");
    program.validate().expect("fixture validates");
    let program = morpholog_postgres::PgProgram::new(
        morpholog_core::PreparedProgram::new(program).expect("fixture compiles"),
    );
    let post = program
        .prepared()
        .program()
        .transformations
        .iter()
        .find(|t| t.name == "post")
        .expect("fixture declares post")
        .clone();

    let propose = |args: Vec<morpholog_core::EvalValue>| {
        let program = &program;
        let post = &post;
        let pool = &pool;
        async move {
            let transition = morpholog_core::Transition {
                transformation_name: post.name.clone(),
                args,
                actor: morpholog_core::Subject::from("alex"),
                decided_at: None,
            };
            morpholog_postgres::propose_against_pg(
                pool,
                program,
                &morpholog_postgres::Proposal::gateway(&transition),
            )
            .await
        }
    };

    // A commit still works against the stale schema, which is why the
    // failure hides until something is refused. Asserted, because if this
    // were refused the refusal below would prove nothing.
    let accepted = propose(vec![subj("e1"), dec(100)])
        .await
        .expect("an accepted proposal touches no rejection row");
    assert!(
        matches!(
            accepted,
            morpholog_postgres::PgProposalOutcome::Committed { .. }
        ),
        "the stale schema must not affect the commit path, got {accepted:?}"
    );

    // The same entry id again: refused by the uniqueness discipline, and the
    // refusal is what tries to write the missing column.
    propose(vec![subj("e1"), dec(999)]).await
}

const DRIFT_FIXTURE: &str = r#"
program drift_probe

predicate Entry(entry_id: Subject, amount: Decimal)
    unique by (entry_id)

transformation post(entry_id, amount):
    admit Entry(entry_id, amount)
"#;

/// The URL rewrite, including CI's URL shape.
///
/// Needs no database, so it runs even where the PG suites are skipped.
#[test]
fn with_database_only_moves_the_last_segment() {
    let ci = "postgres://postgres:postgres@localhost:5432/postgres";
    assert_eq!(
        with_database(ci, "probe"),
        "postgres://postgres:postgres@localhost:5432/probe"
    );
    assert_eq!(
        with_database("postgres:///morpholog_dev", "probe"),
        "postgres:///probe"
    );
    assert_eq!(
        with_database("postgres:///morpholog_dev?port=55432", "probe"),
        "postgres:///probe?port=55432"
    );
}

/// The bare schema file records exactly the baseline the binary starts
/// from, and a database made from it is current.
#[tokio::test]
async fn the_bare_schema_file_records_the_baseline() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    sqlx::raw_sql("DROP SCHEMA morpholog CASCADE")
        .execute(&pool)
        .await
        .expect("a bare database");
    sqlx::raw_sql(include_str!("../../morpholog-core/sql/schema.sql"))
        .execute(&pool)
        .await
        .expect("the file applies");
    let recorded: Vec<i32> =
        sqlx::query_scalar("SELECT version FROM morpholog.schema_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    let head = morpholog_postgres::head_version();
    assert_eq!(recorded, (1..=head).collect::<Vec<i32>>());
    let status = morpholog_postgres::migration_status(&pool).await.unwrap();
    assert!(status.is_current(), "{status:?}");
    assert_eq!(status.recorded_version_before, head);
    morpholog_postgres::require_current_schema(&pool)
        .await
        .expect("a database from the bare file is current");
}

/// The baseline is the newest migration the v0.0.17 schema records, so a
/// database that release provisioned is exactly at it.
#[test]
fn the_baseline_is_the_v0_0_17_heads_version() {
    let records = BASELINE_SCHEMA
        .split_once("INSERT INTO schema_migrations (version, name) VALUES")
        .expect("the fixture records its migrations")
        .1;
    let records = records.split_once(';').unwrap().0;
    let newest = records
        .split('(')
        .skip(1)
        .map(|row| {
            row.split(',')
                .next()
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap()
        })
        .max()
        .unwrap();
    assert_eq!(newest, BASELINE_VERSION);
}

/// What the database records decides what it is told. Below the baseline it
/// was made by an older release, and is told the release that takes it
/// forward: v0.0.24 from 23 to 27, v0.0.14 before that or with no record.
/// A record with a gap from 23 to 28 is one no release wrote, so it is called altered and no release is offered, even
/// where it also lies below the baseline or ahead of this binary.
#[tokio::test]
async fn what_a_database_records_decides_what_it_is_told() {
    #[derive(Debug)]
    enum Told {
        Older(Option<i32>, &'static str),
        Altered(i32, i32),
        Behind,
        Current,
    }
    let up_to = |newest: i32| (1..=newest).collect::<Vec<_>>();
    let without = |gap: i32, newest: i32| (1..=newest).filter(|v| *v != gap).collect::<Vec<_>>();
    let head = morpholog_postgres::head_version();
    let cases = [
        (Vec::new(), Told::Older(None, "v0.0.14")),
        (up_to(22), Told::Older(Some(22), "v0.0.14")),
        (up_to(23), Told::Older(Some(23), "v0.0.24")),
        (up_to(26), Told::Older(Some(26), "v0.0.24")),
        (up_to(27), Told::Older(Some(27), "v0.0.24")),
        (up_to(28), Told::Behind),
        (up_to(head), Told::Current),
        (without(23, 25), Told::Altered(25, 23)),
        (without(23, 28), Told::Altered(28, 23)),
        (without(23, head), Told::Altered(head, 23)),
        (without(24, 25), Told::Altered(25, 24)),
        (without(27, head), Told::Altered(head, 27)),
        (without(28, 29), Told::Altered(29, 28)),
        (without(28, head), Told::Altered(head, 28)),
        (without(28, head + 1), Told::Altered(head + 1, 28)),
    ];

    let pool = test_pool().await;
    reset_db(&pool).await;
    let record: Vec<(i32, String)> =
        sqlx::query_as("SELECT version, name FROM morpholog.schema_migrations")
            .fetch_all(&pool)
            .await
            .unwrap();
    let mut told = Vec::new();
    for (versions, expected) in cases {
        sqlx::query(
            "WITH gone AS (DELETE FROM morpholog.schema_migrations WHERE NOT version = ANY($1))
             INSERT INTO morpholog.schema_migrations (version, name)
             SELECT v, 'recorded' FROM unnest($1) v ON CONFLICT DO NOTHING",
        )
        .bind(&versions)
        .execute(&pool)
        .await
        .unwrap();
        let mut outcomes = vec![
            morpholog_postgres::require_current_schema(&pool).await,
            morpholog_postgres::migration_status(&pool)
                .await
                .map(|_| ()),
        ];
        // Migrating a database that is only behind would change it.
        if !matches!(expected, Told::Behind) {
            outcomes.push(
                morpholog_postgres::apply_migrations(&pool)
                    .await
                    .map(|_| ()),
            );
        }
        told.push((versions, expected, outcomes));
    }
    sqlx::raw_sql("ALTER TABLE morpholog.schema_migrations RENAME TO schema_migrations_away")
        .execute(&pool)
        .await
        .unwrap();
    let with_no_table = morpholog_postgres::require_current_schema(&pool).await;
    // Put the whole record back before asserting, so a failure cannot leave
    // the shared database below the baseline.
    sqlx::raw_sql(
        "ALTER TABLE morpholog.schema_migrations_away RENAME TO schema_migrations;
         DELETE FROM morpholog.schema_migrations;",
    )
    .execute(&pool)
    .await
    .unwrap();
    for (version, name) in record {
        sqlx::query("INSERT INTO morpholog.schema_migrations (version, name) VALUES ($1, $2)")
            .bind(version)
            .bind(name)
            .execute(&pool)
            .await
            .unwrap();
    }
    morpholog_postgres::require_current_schema(&pool)
        .await
        .expect("current again");

    told.push((
        Vec::new(),
        Told::Older(None, "v0.0.14"),
        vec![with_no_table],
    ));
    for (versions, expected, outcomes) in told {
        let case = format!("{versions:?} should be {expected:?}");
        for (asked, outcome) in outcomes.into_iter().enumerate() {
            let said = outcome.as_ref().err().map(ToString::to_string);
            let said = said.unwrap_or_default();
            match (&expected, &outcome) {
                (
                    Told::Older(newest, release),
                    Err(PgError::SchemaBelowBaseline { recorded, baseline }),
                ) => {
                    assert_eq!((recorded, *baseline), (newest, BASELINE_VERSION), "{case}");
                    assert!(
                        said.contains(&format!("a {release} binary (`morpholog migrate`)")),
                        "{case}: {said}"
                    );
                }
                (
                    Told::Altered(recorded, missing),
                    Err(PgError::MigrationRecordAltered {
                        newest,
                        missing: gap,
                    }),
                ) => {
                    assert_eq!((newest, gap), (recorded, missing), "{case}");
                    assert!(!said.contains("upgrade"), "{case}: {said}");
                }
                (Told::Behind, Err(PgError::SchemaBehind { .. })) if asked == 0 => {}
                (Told::Behind, Ok(())) if asked == 1 => {}
                (Told::Current, Ok(())) => {}
                _ => panic!("{case}: {outcome:?}"),
            }
        }
    }
}

/// A database recording a migration this binary has never seen is not
/// current, and migrating it is refused.
///
/// This is a rollback to an older binary. Nothing is pending, so a naive
/// check would say all is well when the binary cannot know whether the
/// schema is compatible.
#[tokio::test]
async fn a_database_ahead_of_the_binary_is_not_current() {
    let pool = test_pool().await;
    let head = morpholog_postgres::head_version();
    let future = head + 1;

    ddl(
        &pool,
        format!(
            "INSERT INTO morpholog.schema_migrations (version, name)
             VALUES ({future}, 'from_a_newer_morpholog') ON CONFLICT DO NOTHING"
        ),
    )
    .await
    .expect("record a version from the future");

    let status = morpholog_postgres::migration_status(&pool).await;
    let applied = morpholog_postgres::apply_migrations(&pool).await;

    // Clean up before asserting, so a failure cannot leave the shared
    // database claiming to be from the future.
    ddl(
        &pool,
        format!("DELETE FROM morpholog.schema_migrations WHERE version = {future}"),
    )
    .await
    .expect("remove it again");

    let status = status.expect("status still reads");
    assert!(
        status.pending.is_empty(),
        "the trap is that nothing is pending: {:?}",
        status.pending
    );
    assert_eq!(
        status.unknown.iter().map(|m| m.version).collect::<Vec<_>>(),
        vec![future],
        "the unknown version must be named"
    );
    assert!(!status.is_current(), "an ahead database is not current");
    assert!(
        matches!(applied, Err(morpholog_postgres::PgError::SchemaAhead { recorded, .. }) if recorded == future),
        "migrating an ahead database must be refused by name, got {applied:?}"
    );
}

/// Everything about a database's schema but the order of its columns:
/// columns by name with type, nullability, default, identity and
/// generation; constraints; indexes; views; whole function definitions;
/// triggers. A column added by a migration lands last, where a fresh
/// `init` may place it elsewhere, so order is the one thing a database's
/// history may decide.
async fn schema_but_order(pool: &PgPool) -> Vec<String> {
    // Names print qualified only outside the search path, so pin it.
    let mut conn = pool.acquire().await.unwrap();
    sqlx::raw_sql("SET search_path TO pg_catalog")
        .execute(&mut *conn)
        .await
        .unwrap();
    let schema = sqlx::query_scalar::<_, String>(
        "SELECT 'column ' || a.attrelid::regclass || '.' || a.attname || ' '
                || format_type(a.atttypid, a.atttypmod)
                || CASE WHEN a.attnotnull THEN ' not null' ELSE '' END
                || CASE a.attidentity WHEN 'a' THEN ' identity always'
                                      WHEN 'd' THEN ' identity by default' ELSE '' END
                || CASE WHEN a.attgenerated = 's' THEN ' generated ' ELSE ' default ' END
                || coalesce(pg_get_expr(d.adbin, d.adrelid), '')
         FROM pg_attribute a
         JOIN pg_class c ON c.oid = a.attrelid
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
         WHERE c.relnamespace = 'morpholog'::regnamespace
           AND c.relkind IN ('r', 'p', 'v', 'm')
           AND a.attnum > 0 AND NOT a.attisdropped
         UNION ALL
         SELECT 'schema ' || nspname FROM pg_namespace WHERE nspname LIKE 'morpholog%'
         UNION ALL
         SELECT 'view ' || c.oid::regclass || ' ' || pg_get_viewdef(c.oid)
         FROM pg_class c
         WHERE c.relnamespace = 'morpholog'::regnamespace
           AND c.relkind IN ('v', 'm')
         UNION ALL
         SELECT 'constraint ' || conrelid::regclass || ' ' || conname || ' '
                || pg_get_constraintdef(oid)
         FROM pg_constraint
         WHERE connamespace = 'morpholog'::regnamespace
         UNION ALL
         SELECT 'index ' || indexdef FROM pg_indexes
         WHERE schemaname = 'morpholog'
         UNION ALL
         SELECT 'function ' || pg_get_functiondef(p.oid) || ' marked '
                || coalesce(obj_description(p.oid, 'pg_proc'), '')
         FROM pg_proc p
         WHERE p.pronamespace = 'morpholog'::regnamespace
           AND p.prokind IN ('f', 'p')
         UNION ALL
         SELECT 'aggregate ' || a.aggfnoid::regprocedure || ' ' || a.aggtransfn::regprocedure
                || ' ' || a.aggfinalfn::regprocedure || ' ' || coalesce(a.agginitval, '')
                || ' marked ' || coalesce(obj_description(a.aggfnoid, 'pg_proc'), '')
         FROM pg_aggregate a JOIN pg_proc p ON p.oid = a.aggfnoid
         WHERE p.pronamespace = 'morpholog'::regnamespace
         UNION ALL
         SELECT 'trigger ' || pg_get_triggerdef(t.oid)
         FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
         WHERE NOT t.tgisinternal
           AND c.relnamespace = 'morpholog'::regnamespace
         UNION ALL
         SELECT 'grant ' || table_schema || '.' || table_name || ' ' || privilege_type
                || ' to ' || grantee
         FROM information_schema.role_table_grants
         WHERE table_schema = 'morpholog'
           AND grantee <> current_user
         UNION ALL
         SELECT 'policy ' || schemaname || '.' || tablename || ' ' || policyname || ' '
                || permissive || ' ' || cmd || ' ' || coalesce(qual, '') || ' '
                || coalesce(with_check, '')
         FROM pg_policies
         WHERE schemaname = 'morpholog'
         ORDER BY 1",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    sqlx::raw_sql("RESET search_path")
        .execute(&mut *conn)
        .await
        .unwrap();
    schema
}

/// A database v0.0.17 provisioned, migrated to the head, has the schema a
/// fresh `init` builds, but for the order of its columns, which its
/// history decides: a column a migration adds lands last. The check that
/// holds every migration beyond the baseline to the schema file.
#[tokio::test]
async fn a_baseline_database_migrated_to_the_head_has_the_fresh_schema() {
    let Ok(base) = std::env::var("DATABASE_URL") else {
        return;
    };
    let fresh = format!("morpholog_schema_fresh_{}", std::process::id());
    let upgraded = format!("morpholog_schema_upgraded_{}", std::process::id());
    let (fresh, upgraded) = (fresh.as_str(), upgraded.as_str());
    let admin = morpholog_postgres::with_connection_defaults(&with_database(&base, "postgres"));
    let admin_pool = sqlx::PgPool::connect(&admin).await.expect("maintenance db");
    for db in [fresh, upgraded] {
        ddl(
            &admin_pool,
            format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"),
        )
        .await
        .unwrap();
        ddl(&admin_pool, format!("CREATE DATABASE {db}"))
            .await
            .unwrap();
    }
    let connect = |db: &str| {
        sqlx::PgPool::connect_lazy(&morpholog_postgres::with_connection_defaults(
            &with_database(&base, db),
        ))
        .unwrap()
    };
    let (fresh_pool, upgraded_pool) = (connect(fresh), connect(upgraded));

    morpholog_postgres::initialise_schema(&fresh_pool)
        .await
        .unwrap();
    sqlx::raw_sql(BASELINE_SCHEMA)
        .execute(&upgraded_pool)
        .await
        .expect("the baseline schema");
    let report = morpholog_postgres::apply_migrations(&upgraded_pool)
        .await
        .expect("the baseline migrates to the head");

    let expected = schema_but_order(&fresh_pool).await;
    let found = schema_but_order(&upgraded_pool).await;
    // Dropped before asserting: the names are this process's, so a later
    // run would never drop what a failed one left behind.
    fresh_pool.close().await;
    upgraded_pool.close().await;
    for db in [fresh, upgraded] {
        ddl(
            &admin_pool,
            format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"),
        )
        .await
        .unwrap();
    }
    assert_eq!(
        report.recorded_version_after,
        morpholog_postgres::head_version()
    );
    assert!(report.is_current(), "{report:?}");
    let fresh_only: Vec<_> = expected.iter().filter(|e| !found.contains(e)).collect();
    let migrated_only: Vec<_> = found.iter().filter(|f| !expected.contains(f)).collect();
    assert!(
        fresh_only.is_empty() && migrated_only.is_empty(),
        "fresh only: {fresh_only:#?}\nmigrated only: {migrated_only:#?}"
    );
    assert_eq!(found.len(), expected.len());
}

/// A live view generated before semantics version 9 divides with
/// `decimal_div_v1`, which rounded a quotient to 28 places where the
/// kernel's quotient is now exact. Migrated, such a view fails naming the
/// fix instead of keeping the old answer; a view that does not divide
/// reads as before. The real chronology: a database v0.0.17 made with
/// the view applied, then the migration, then the reads.
#[tokio::test]
async fn a_view_that_divided_before_the_migration_fails_naming_the_fix() {
    let Ok(base) = std::env::var("DATABASE_URL") else {
        return;
    };
    let name = format!("morpholog_old_views_{}", std::process::id());
    let name = name.as_str();
    let admin = morpholog_postgres::with_connection_defaults(&with_database(&base, "postgres"));
    let admin_pool = sqlx::PgPool::connect(&admin).await.expect("maintenance db");
    ddl(
        &admin_pool,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await
    .unwrap();
    ddl(&admin_pool, format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let pool = sqlx::PgPool::connect_lazy(&morpholog_postgres::with_connection_defaults(
        &with_database(&base, name),
    ))
    .unwrap();

    sqlx::raw_sql(BASELINE_SCHEMA)
        .execute(&pool)
        .await
        .expect("the baseline schema");
    sqlx::raw_sql(
        "CREATE SCHEMA old_views;
         CREATE VIEW old_views.shares AS SELECT morpholog.decimal_div_v1(1, 3) AS share;
         CREATE VIEW old_views.totals AS SELECT morpholog.decimal_exact_v1(1.5 + 2.5) AS total;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before: String = sqlx::query_scalar("SELECT share::text FROM old_views.shares")
        .fetch_one(&pool)
        .await
        .unwrap();

    let report = morpholog_postgres::apply_migrations(&pool).await;
    let share = sqlx::query_scalar::<_, String>("SELECT share::text FROM old_views.shares")
        .fetch_one(&pool)
        .await;
    let total: Result<String, _> = sqlx::query_scalar("SELECT total::text FROM old_views.totals")
        .fetch_one(&pool)
        .await;
    pool.close().await;
    ddl(
        &admin_pool,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await
    .unwrap();

    assert_eq!(before, "0.3333333333333333333333333333");
    let report = report.expect("the baseline migrates");
    assert_eq!(
        report.applied.iter().map(|m| m.version).collect::<Vec<_>>(),
        (BASELINE_VERSION + 1..=morpholog_postgres::head_version()).collect::<Vec<_>>()
    );
    let error = share.expect_err("the old quotient is not read").to_string();
    assert!(
        error.contains("regenerate it with `morpholog generate views`"),
        "{error}"
    );
    assert_eq!(total.unwrap(), "4.0");
}

/// The upgrade a v0.0.17 deployment makes: its database is behind this
/// binary until migrated and says so; migrated, it reads back a refusal
/// the old release logged, and logs a new one with the values it was
/// judged under.
#[tokio::test]
async fn a_baseline_database_is_behind_until_migrated_and_then_logs_refusals() {
    let Ok(base) = std::env::var("DATABASE_URL") else {
        return;
    };
    let name = format!("morpholog_gate_witness_{}", std::process::id());
    let name = name.as_str();
    let admin = morpholog_postgres::with_connection_defaults(&with_database(&base, "postgres"));
    let admin_pool = sqlx::PgPool::connect(&admin).await.expect("maintenance db");
    ddl(
        &admin_pool,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await
    .unwrap();
    ddl(&admin_pool, format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let url = morpholog_postgres::with_connection_defaults(&with_database(&base, name));
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::raw_sql(BASELINE_SCHEMA)
        .execute(&pool)
        .await
        .expect("the baseline schema");

    // A refusal the old release logged, in its own shape: it survives the
    // upgrade with nothing it did not carry.
    sqlx::raw_sql(
        "INSERT INTO morpholog.rejections
             (rejection_id, transformation_name, arguments, actor, kind, rule, reason)
         VALUES ('01900000-0000-7000-8000-000000000009', 'issue', '[]'::jsonb,
                 '{\"type\":\"subject\",\"value\":\"alex\"}'::jsonb,
                 'require', 'within_limit', 'require `within_limit` failed')",
    )
    .execute(&pool)
    .await
    .expect("a row in the old shape");
    let behind = morpholog_postgres::require_current_schema(&pool).await;
    let report = morpholog_postgres::apply_migrations(&pool).await;
    let outcome = {
        let p = morpholog_surface::parse_program(
            "program gated\n\
             predicate Approved(doc: Subject, limit: Decimal)\n\
             predicate Issued(doc: Subject, amount: Decimal)\n\
             transformation approve(doc, limit):\n\
             \x20   admit Approved(doc, limit)\n\
             transformation issue(doc, amount):\n\
             \x20   require within_limit: Approved(doc, limit) and amount <= limit\n\
             \x20   admit Issued(doc, amount)\n",
        )
        .unwrap();
        let pg = common::pg_program(p);
        let act = |name: &str| pg.prepared().transformation(&name.into()).unwrap().clone();
        common::propose_pg_with_test_actor(
            &pool,
            &pg,
            &act("approve"),
            vec![
                morpholog_test_support::subj("inv_1"),
                morpholog_test_support::dec(5000),
            ],
        )
        .await
        .map(common::expect_committed)
        .expect("the approval commits on the migrated database");
        common::propose_pg_with_test_actor(
            &pool,
            &pg,
            &act("issue"),
            vec![
                morpholog_test_support::subj("inv_1"),
                morpholog_test_support::dec(9000),
            ],
        )
        .await
    };
    let rows = morpholog_postgres::list_rejection_rows(&pool, 10, None).await;
    pool.close().await;
    ddl(
        &admin_pool,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await
    .unwrap();

    assert!(
        matches!(
            behind,
            Err(morpholog_postgres::PgError::SchemaBehind { .. })
        ),
        "a baseline database is behind this binary: {behind:?}"
    );
    let report = report.expect("the baseline migrates");
    assert_eq!(
        report.recorded_version_after,
        morpholog_postgres::head_version()
    );
    let outcome = outcome.expect("a refusal is a lawful outcome");
    let morpholog_postgres::PgProposalOutcome::Rejected { witness, rule, .. } = outcome else {
        panic!("expected the gate to refuse: {outcome:?}");
    };
    assert_eq!(rule.as_deref(), Some("within_limit"));
    assert_eq!(
        witness.iter().map(|w| w.var.as_str()).collect::<Vec<_>>(),
        ["amount", "doc", "limit"]
    );
    let rows = rows.expect("the log reads back");
    assert_eq!(rows.len(), 2, "the old row and the new one");
    assert_eq!(rows[0].witness.as_deref(), Some(witness.as_slice()));
    assert_eq!(
        rows[0].compared,
        Some(morpholog_core::Compared {
            op: "<=".to_string(),
            left: morpholog_test_support::dec(9000),
            right: morpholog_test_support::dec(5000),
        }),
        "the comparison the gate blamed"
    );
    assert_eq!(rows[1].rule, "within_limit");
    assert!(
        rows[1].witness.is_none()
            && rows[1].compared.is_none()
            && rows[1].compared_branches.is_none(),
        "a row that carried neither decodes with them absent"
    );
}

/// A programme keyed by collections, declared and held by a field of
/// any kind, for the expression indexes migration 036 must leave usable.
const BASKETS: &str = "program baskets
predicate Tagged(item: Subject, tags: Collection, qty: Decimal)
predicate Noted(item: Subject, note: Any, qty: Decimal)
transformation tag(item, tags, qty: Decimal):
    admit Tagged(item, tags, qty)
transformation note(item, note: Any, qty: Decimal):
    admit Noted(item, note, qty)
";

async fn admit_basket(pool: &PgPool, act: &str, item: &str, key: morpholog_core::EvalValue) {
    let p = morpholog_surface::parse_program(BASKETS).expect("baskets parses");
    let args = vec![
        morpholog_test_support::subj(item),
        key,
        morpholog_test_support::dec(1),
    ];
    let outcome = common::propose_pg_with_test_actor(
        pool,
        &common::pg_program(p.clone()),
        p.transformation(act).unwrap(),
        args,
    )
    .await
    .unwrap();
    common::expect_committed(outcome);
}

/// `{1.<zeros>, x}` and `{{2.5<zeros>}, {}}`: collections whose decimal
/// is spelled with as many trailing zeros as asked, one key however many.
fn basket(zeros: usize, nested: bool) -> morpholog_core::EvalValue {
    use morpholog_core::EvalValue::Collection;
    use morpholog_test_support::{dec_str, subj};
    if nested {
        Collection(vec![
            Collection(vec![dec_str(&format!("2.5{}", "0".repeat(zeros)))]),
            Collection(vec![]),
        ])
    } else {
        Collection(vec![
            dec_str(&format!("1.{}", "0".repeat(zeros + 1))),
            subj("x"),
        ])
    }
}

/// The upgrade a v0.0.22 deployment makes to migration 036. Its claims,
/// their stored digests, the primary key and programmes' expression
/// indexes, over subjects and over collections, were all written with
/// the old `claim_digest` and `value_key_v1`. Migrated:
/// - every stored digest of the raw arguments is unchanged, and is what
///   the new body computes;
/// - apart from it, every value key an expression index is built on is
///   unchanged, position by position;
/// - the indexes find every claim, collections spelled differently as one
///   key; a new claim is written and a duplicate refused;
/// - nothing was rewritten or rebuilt, and the replaced functions are the
///   same objects;
/// - the audit record verifies against a checkpoint taken before.
///
/// The new digest cannot be redirected by the caller's `search_path`.
#[tokio::test]
async fn migration_036_leaves_every_digest_index_and_audit_row_as_it_was() {
    let Ok(base) = std::env::var("DATABASE_URL") else {
        return;
    };
    let name = format!("morpholog_function_bodies_{}", std::process::id());
    let name = name.as_str();
    let admin = morpholog_postgres::with_connection_defaults(&with_database(&base, "postgres"));
    let admin_pool = sqlx::PgPool::connect(&admin).await.expect("maintenance db");
    ddl(
        &admin_pool,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await
    .unwrap();
    ddl(&admin_pool, format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let pool = sqlx::PgPool::connect(&morpholog_postgres::with_connection_defaults(
        &with_database(&base, name),
    ))
    .await
    .unwrap();

    // The database as v0.0.22 left it, with claims, an audit record and
    // an expression index a programme provisioned.
    morpholog_postgres::initialise_schema(&pool).await.unwrap();
    // The key is a digest again; `claim_key_v1` stays, since this binary
    // writes the rows.
    morpholog_postgres::testing::key_claims_by_text(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("fixtures/functions_v0.0.22.sql"))
        .execute(&pool)
        .await
        .expect("v0.0.22's functions");
    for id in ["e1", "e2", "e3"] {
        common::commit_entry(&pool, id).await;
    }
    for (item, zeros, nested) in [("t1", 0, false), ("t2", 1, false), ("t3", 0, true)] {
        admit_basket(&pool, "tag", item, basket(zeros, nested)).await;
        admit_basket(&pool, "note", item, basket(zeros, nested)).await;
    }
    admit_basket(&pool, "note", "n1", morpholog_test_support::dec_str("1.0")).await;
    sqlx::raw_sql(
        "CREATE INDEX journal_entry_by_entry ON morpholog.claims_shared \
         ((morpholog.claim_digest(morpholog.value_key_v1(arguments -> 0)))) \
         WHERE predicate_name = 'JournalEntry';
         CREATE INDEX tagged_by_tags ON morpholog.claims_shared \
         ((morpholog.claim_digest(morpholog.value_key_v1(arguments -> 1)))) \
         WHERE predicate_name = 'Tagged';
         CREATE INDEX noted_by_note ON morpholog.claims_shared \
         ((morpholog.claim_digest(morpholog.value_key_v1(arguments -> 1)))) \
         WHERE predicate_name = 'Noted';",
    )
    .execute(&pool)
    .await
    .unwrap();
    let anchor = common::make_checkpoint(&pool).await;
    let state = "SELECT predicate_name || ' ' || arguments::text || ' ' || encode(arguments_hash, 'hex') \
                 FROM morpholog.claims ORDER BY 1";
    let keys = "SELECT predicate_name || ' ' || arguments::text || ' ' || k || ' ' \
                || encode(morpholog.claim_digest(morpholog.value_key_v1(arguments -> k)), 'hex') \
                FROM morpholog.claims, generate_series(0, jsonb_array_length(arguments) - 1) k ORDER BY 1";
    let storage = "SELECT c.relname::text || ' ' || c.relfilenode::text FROM pg_class c \
                   WHERE c.oid = 'morpholog.claims_shared'::regclass \
                      OR c.oid IN (SELECT indexrelid FROM pg_index WHERE indrelid = 'morpholog.claims_shared'::regclass) \
                   ORDER BY 1";
    let functions = "SELECT proname::text || '(' || pg_get_function_identity_arguments(oid) || ') ' || oid::text || ' ' || proowner::text || ' ' \
                     || coalesce(proacl::text, '') FROM pg_proc \
                     WHERE pronamespace = 'morpholog'::regnamespace ORDER BY 1";
    let read = async |sql: &str| -> Vec<String> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .fetch_all(&pool)
            .await
            .unwrap()
    };
    let (state_before, keys_before, storage_before, functions_before) = (
        read(state).await,
        read(keys).await,
        read(storage).await,
        read(functions).await,
    );
    let old_digest: String = sqlx::query_scalar(
        "SELECT encode(morpholog.claim_digest('[{\"a\": \"\\u00e9\"}]'), 'hex')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    // The script alone: migration 38 does change the claims table's key.
    sqlx::raw_sql(include_str!("../sql/migrations/036_function_bodies.sql"))
        .execute(&pool)
        .await
        .expect("migration 036");
    let language: String = sqlx::query_scalar(
        "SELECT lanname::text FROM pg_proc p JOIN pg_language l ON l.oid = p.prolang \
         WHERE p.oid = 'morpholog.claim_digest(jsonb)'::regprocedure",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(language, "plpgsql", "the migration replaced the body");
    let walks: bool = sqlx::query_scalar(
        "SELECT prosrc NOT LIKE '%morpholog.%' FROM pg_proc \
         WHERE oid = 'morpholog.value_key_v1(jsonb)'::regprocedure",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(walks, "the migration replaced the value key's body");

    assert_eq!(read(state).await, state_before, "every claim and digest");
    assert_eq!(read(keys).await, keys_before, "every indexed value key");
    assert_eq!(
        read(storage).await,
        storage_before,
        "no rewrite, no rebuild"
    );
    assert_eq!(
        read(functions).await,
        functions_before,
        "same objects, owner, grants"
    );
    let stale: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM morpholog.claims WHERE arguments_hash <> morpholog.claim_digest(arguments)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stale, 0, "each stored digest is what the new body computes");
    let new_digest: String = sqlx::query_scalar(
        "SELECT encode(morpholog.claim_digest('[{\"a\": \"\\u00e9\"}]'), 'hex')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(new_digest, old_digest);

    // Through the indexes alone, each claim is found by its own key.
    let mut conn = pool.acquire().await.unwrap();
    sqlx::raw_sql("SET enable_seqscan = off; SET enable_bitmapscan = off")
        .execute(&mut *conn)
        .await
        .unwrap();
    let rows: Vec<(String, serde_json::Value)> =
        sqlx::query_as("SELECT predicate_name, arguments FROM morpholog.claims")
            .fetch_all(&mut *conn)
            .await
            .unwrap();
    assert!(rows.len() > 6, "the ledger admitted claims");
    for (predicate, arguments) in &rows {
        let found: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM morpholog.claims \
             WHERE predicate_name = $1 AND arguments_hash = morpholog.claim_digest($2)",
        )
        .bind(predicate)
        .bind(arguments)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        assert_eq!(found, 1, "{predicate} {arguments}");
    }
    let by_entry = "SELECT count(*) FROM morpholog.claims WHERE predicate_name = 'JournalEntry' \
                    AND morpholog.claim_digest(morpholog.value_key_v1(arguments -> 0)) \
                      = morpholog.claim_digest(morpholog.value_key_v1('{\"type\":\"subject\",\"value\":\"e2\"}'))";
    let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("EXPLAIN {by_entry}")))
        .fetch_all(&mut *conn)
        .await
        .unwrap();
    assert!(
        plan.iter()
            .any(|line| line.contains("journal_entry_by_entry")),
        "{plan:#?}"
    );
    let found: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(by_entry.to_string()))
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(found, 1);
    let by_basket = async |conn: &mut sqlx::PgConnection,
                           predicate: &str,
                           index: &str,
                           zeros: usize,
                           nested: bool|
           -> i64 {
        let sought = serde_json::to_value(basket(zeros, nested)).unwrap();
        let sql = format!(
            "SELECT count(*) FROM morpholog.claims WHERE predicate_name = '{predicate}' \
             AND morpholog.claim_digest(morpholog.value_key_v1(arguments -> 1)) \
               = morpholog.claim_digest(morpholog.value_key_v1('{sought}'::jsonb))"
        );
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("EXPLAIN {sql}")))
            .fetch_all(&mut *conn)
            .await
            .unwrap();
        assert!(plan.iter().any(|line| line.contains(index)), "{plan:#?}");
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(&mut *conn)
            .await
            .unwrap()
    };
    for (predicate, index) in [("Tagged", "tagged_by_tags"), ("Noted", "noted_by_note")] {
        assert_eq!(
            by_basket(&mut conn, predicate, index, 2, false).await,
            2,
            "{predicate}"
        );
        assert_eq!(
            by_basket(&mut conn, predicate, index, 3, true).await,
            1,
            "{predicate}"
        );
    }

    // New writes, and a duplicate refused by the key.
    admit_basket(&pool, "tag", "t4", basket(4, false)).await;
    admit_basket(&pool, "note", "t4", basket(4, true)).await;
    assert_eq!(
        by_basket(&mut conn, "Tagged", "tagged_by_tags", 0, false).await,
        3
    );
    assert_eq!(
        by_basket(&mut conn, "Noted", "noted_by_note", 0, true).await,
        2
    );
    drop(conn);
    common::commit_entry(&pool, "e4").await;
    let duplicate = sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in) \
         SELECT predicate_name, arguments, asserted_in FROM morpholog.claims LIMIT 1",
    )
    .execute(&pool)
    .await
    .expect_err("a claim already admitted is the same key");
    assert!(duplicate.to_string().contains("claims_pkey"), "{duplicate}");

    let verified = morpholog_postgres::verify_audit_tree(&pool, Some(anchor))
        .await
        .expect("verifies");
    assert!(
        matches!(
            verified,
            morpholog_postgres::TreeVerification::Intact {
                anchor: Some(_),
                ..
            }
        ),
        "{verified:?}"
    );

    // A caller's search_path cannot reach the built-ins the body calls.
    sqlx::raw_sql(
        "CREATE SCHEMA decoy;
         CREATE FUNCTION decoy.sha256(bytea) RETURNS bytea LANGUAGE sql RETURN '\\x00'::bytea;
         CREATE FUNCTION decoy.convert_to(text, name) RETURNS bytea LANGUAGE sql RETURN '\\x00'::bytea;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    sqlx::raw_sql("SET search_path = decoy, pg_catalog")
        .execute(&mut *conn)
        .await
        .unwrap();
    let under_decoy: String = sqlx::query_scalar(
        "SELECT encode(morpholog.claim_digest('[{\"a\": \"\\u00e9\"}]'), 'hex')",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    drop(conn);
    pool.close().await;
    ddl(
        &admin_pool,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await
    .unwrap();
    assert_eq!(under_decoy, old_digest);
}

/// Values to key with v0.0.22's `value_key_v1` and the current one: every
/// kind, decimal spellings, quantity units, duplicates in order, empty,
/// missing and nested collections, unknown tags, bare JSON, and malformed
/// values, two faults in one value among them. Each is compared as its key
/// or as its error's code and message, so the error a value raises first
/// is part of the contract. Generated wide and deep collections follow.
const VALUE_KEY_CORPUS: &str = r#"
CREATE FUNCTION v0022.key_or_error(old bool, v jsonb) RETURNS text LANGUAGE plpgsql AS $$
DECLARE k jsonb;
BEGIN
    IF old THEN k := v0022.value_key_v1(v); ELSE k := morpholog.value_key_v1(v); END IF;
    RETURN coalesce(k::text, 'SQL NULL');
EXCEPTION WHEN others THEN
    RETURN 'ERROR ' || SQLSTATE || ': ' || SQLERRM;
END
$$;
CREATE TEMP TABLE corpus(v jsonb) ON COMMIT DROP;
INSERT INTO corpus VALUES (NULL), ('null'), ('"bare"'), ('1'), ('[1, 2]'), ('{}'), ('{"x": 1}'), ('{"type": null}'),
 ('{"type": "decimal", "value": "1.500"}'), ('{"type": "decimal", "value": "-0.000"}'), ('{"type": "decimal", "value": "1e3"}'),
 ('{"type": "decimal", "value": "x"}'), ('{"type": "decimal"}'),
 ('{"type": "quantity", "value": {"amount": "2.50", "unit": "MWh"}}'), ('{"type": "quantity", "value": {"amount": "2.5", "unit": "GWh"}}'),
 ('{"type": "quantity", "value": {"amount": "bad", "unit": "MWh"}}'), ('{"type": "quantity"}'),
 ('{"type": "subject", "value": "s"}'), ('{"type": "bool", "value": true}'), ('{"type": "date", "value": "2026-01-01"}'),
 ('{"type": "future", "value": {"a": [1]}}'), ('{"type": "future", "value": {"type": "collection", "value": []}}'),
 ('{"type": "collection"}'), ('{"type": "collection", "value": null}'), ('{"type": "collection", "value": []}'),
 ('{"type": "collection", "value": {"a": 1}}'), ('{"type": "collection", "value": "s"}'), ('{"type": "collection", "value": 3}'),
 ('{"type": "collection", "value": [1, null, "x", [1], {}, {"type": null}]}'),
 ('{"type": "collection", "value": [{"type": "decimal", "value": "1.0"}, {"type": "decimal", "value": "1.00"}, {"type": "decimal", "value": "1.0"}]}'),
 ('{"type": "collection", "value": [{"type": "collection", "value": []}, {"type": "collection"}, {"type": "collection", "value": [{"type": "collection", "value": [{"type": "decimal", "value": "0.10"}]}]}]}'),
 ('{"type": "collection", "value": [{"type": "quantity", "value": {"amount": "1.0", "unit": "MWh"}}, {"type": "quantity", "value": {"amount": "1.0", "unit": "GWh"}}]}'),
 ('{"type": "collection", "value": [{"type": "decimal", "value": "x"}, {"type": "collection", "value": 3}]}'),
 ('{"type": "collection", "value": [{"type": "collection", "value": 3}, {"type": "decimal", "value": "x"}]}'),
 ('{"type": "collection", "value": [{"type": "collection", "value": {"a": 1}}, {"type": "collection", "value": 3}]}'),
 ('{"type": "collection", "value": [{"type": "collection", "value": 3}, {"type": "collection", "value": {"a": 1}}]}'),
 ('{"type": "collection", "value": [{"type": "collection", "value": [{"type": "decimal", "value": "y"}]}, {"type": "decimal", "value": "x"}]}'),
 ('{"type": "collection", "value": [{"type": "decimal", "value": "x"}, {"type": "collection", "value": [{"type": "collection", "value": "s"}]}]}');
INSERT INTO corpus
SELECT jsonb_build_object('type', 'collection', 'value', (
           SELECT coalesce(jsonb_agg(CASE (n + k) % 5
               WHEN 0 THEN jsonb_build_object('type', 'decimal', 'value', (k / 8.0)::text)
               WHEN 1 THEN jsonb_build_object('type', 'subject', 'value', 's' || (k % 3))
               WHEN 2 THEN jsonb_build_object('type', 'quantity', 'value', jsonb_build_object('amount', (k * 1.50)::text, 'unit', 'MWh'))
               WHEN 3 THEN jsonb_build_object('type', 'collection', 'value', jsonb_build_array(jsonb_build_object('type', 'decimal', 'value', '2.00'), jsonb_build_object('type', 'subject', 'value', 'x')))
               ELSE jsonb_build_object('type', 'collection', 'value', '[]'::jsonb) END ORDER BY k), '[]'::jsonb)
             FROM generate_series(1, n) k))
  FROM generate_series(0, 400) n;
INSERT INTO corpus
SELECT v FROM generate_series(1, 60) d, LATERAL (
    WITH RECURSIVE nest(level, v) AS (
        SELECT 0, jsonb_build_object('type', 'decimal', 'value', d || '.50')
        UNION ALL
        SELECT level + 1, jsonb_build_object('type', 'collection', 'value', jsonb_build_array(v, jsonb_build_object('type', 'subject', 'value', 'l' || level)))
          FROM nest WHERE level < d
    ) SELECT v FROM nest WHERE level = d
) deepest;
"#;

/// Migration 036 changes how each replaced function's body is stored,
/// never what it answers. v0.0.22's bodies, loaded beside the current
/// ones, give the same answer for every pair of a grid of fractions,
/// with zero divisors, quanta that are not positive, and decimals past
/// the budget. The grid's schema is made inside a transaction that is
/// rolled back, so the shared database keeps nothing of it.
#[tokio::test]
async fn the_replaced_functions_answer_as_v0_0_22_did() {
    let pool = test_pool().await;
    let mut tx = pool.begin().await.unwrap();
    // Each old body calls the old ones it names, never their replacements.
    let fixture = include_str!("fixtures/functions_v0.0.22.sql");
    let mut old = fixture.to_string();
    for name in fixture
        .split("FUNCTION morpholog.")
        .skip(1)
        .filter_map(|rest| rest.split_once('('))
        .map(|(name, _)| name)
    {
        old = old.replace(&format!("morpholog.{name}("), &format!("v0022.{name}("));
    }
    assert!(
        !old.contains("v0022.rat_norm_v1("),
        "rat_norm_v1 is not replaced"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA v0022;\n{old}")))
        .execute(&mut *tx)
        .await
        .expect("v0.0.22's functions load beside the current ones");
    let disagreements: Vec<String> = sqlx::query_scalar(
        "WITH r AS (
             SELECT DISTINCT morpholog.rat_norm_v1(n, d) AS v
               FROM generate_series(-9, 9) n, generate_series(1, 4) d
         ),
         p AS (SELECT a.v AS a, b.v AS b FROM r a, r b),
         x AS (
             SELECT x FROM unnest(ARRAY[0, 1.5, -2.25, 0.001, 1e599, -1e650, 1e-650, 123456789.987654321]::numeric[]) x
         )
         SELECT f || ' ' || a::text || ' ' || b::text FROM (
             SELECT 'add' f, a, b, v0022.rat_add_v1(a, b) o, morpholog.rat_add_v1(a, b) n FROM p
             UNION ALL SELECT 'sub', a, b, v0022.rat_sub_v1(a, b), morpholog.rat_sub_v1(a, b) FROM p
             UNION ALL SELECT 'mul', a, b, v0022.rat_mul_v1(a, b), morpholog.rat_mul_v1(a, b) FROM p
             UNION ALL SELECT 'div', a, b, v0022.rat_div_v1(a, b), morpholog.rat_div_v1(a, b) FROM p
             UNION ALL SELECT 'rem', a, b, v0022.rat_rem_v1(a, b), morpholog.rat_rem_v1(a, b) FROM p
             UNION ALL SELECT 'min', a, b, v0022.rat_min_v1(a, b), morpholog.rat_min_v1(a, b) FROM p
             UNION ALL SELECT 'max', a, b, v0022.rat_max_v1(a, b), morpholog.rat_max_v1(a, b) FROM p
             UNION ALL SELECT 'round', a, b, v0022.rat_round_v1(a, b), morpholog.rat_round_v1(a, b) FROM p
             UNION ALL SELECT 'final', a, NULL, v0022.rat_sum_final_v1(a), morpholog.rat_sum_final_v1(a) FROM r AS s(a)
             UNION ALL SELECT 'final', NULL, NULL, v0022.rat_sum_final_v1(NULL), morpholog.rat_sum_final_v1(NULL)
             UNION ALL SELECT 'rat', ARRAY[x], NULL, v0022.rat_v1(x), morpholog.rat_v1(x) FROM x
             UNION ALL SELECT 'budget', ARRAY[x], NULL, ARRAY[v0022.dec_budget_v1(x)], ARRAY[morpholog.dec_budget_v1(x)] FROM x
         ) t WHERE o IS DISTINCT FROM n
         UNION ALL
         SELECT 'tagged ' || a::text || ' ' || coalesce(u, 'none') FROM r AS s(a), unnest(ARRAY[NULL, 'EUR']) u
          WHERE v0022.rat_tagged_v1(a, u) IS DISTINCT FROM morpholog.rat_tagged_v1(a, u)
         UNION ALL
         SELECT 'digest ' || j::text FROM unnest(ARRAY['[]', '[1, \"\\u00e9\", {\"a\": null}]']::jsonb[]) j
          WHERE v0022.claim_digest(j) IS DISTINCT FROM morpholog.claim_digest(j)",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    sqlx::raw_sql(VALUE_KEY_CORPUS)
        .execute(&mut *tx)
        .await
        .expect("the value-key corpus");
    let key_disagreements: Vec<String> = sqlx::query_scalar(
        "SELECT coalesce(v::text, 'NULL') || ': ' || v0022.key_or_error(true, v) || ' | ' || v0022.key_or_error(false, v)
           FROM corpus WHERE v0022.key_or_error(true, v) IS DISTINCT FROM v0022.key_or_error(false, v)",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    let corpus: i64 = sqlx::query_scalar("SELECT count(*) FROM corpus")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(disagreements.is_empty(), "{disagreements:#?}");
    assert_eq!(corpus, 499, "every value went in");
    assert!(key_disagreements.is_empty(), "{key_disagreements:#?}");
}

/// The answers a live view's remainder, rounding and budget give, named:
/// exact arithmetic, negative operands, halves away from zero, a zero
/// divisor or quantum, NULL in and out, and each side of the 4096-bit
/// budget. A fraction is `{numerator,denominator}`; NULL is the error.
#[tokio::test]
async fn the_view_arithmetic_answers_these_cases() {
    let pool = test_pool().await;
    let cases: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT c, v::text FROM (VALUES
             ('1/3 + 1/6', morpholog.rat_add_v1('{1,3}', '{1,6}')),
             ('1/3 - 1/2', morpholog.rat_sub_v1('{1,3}', '{1,2}')),
             ('-2/3 * 3/4', morpholog.rat_mul_v1('{-2,3}', '{3,4}')),
             ('1/3 / -2', morpholog.rat_div_v1('{1,3}', '{-2,1}')),
             ('1 / 0', morpholog.rat_div_v1('{1,1}', '{0,1}')),
             ('7 % 3', morpholog.rat_rem_v1('{7,1}', '{3,1}')),
             ('-7 % 3', morpholog.rat_rem_v1('{-7,1}', '{3,1}')),
             ('7 % -3', morpholog.rat_rem_v1('{7,1}', '{-3,1}')),
             ('7/2 % 1/3', morpholog.rat_rem_v1('{7,2}', '{1,3}')),
             ('7 % 0', morpholog.rat_rem_v1('{7,1}', '{0,1}')),
             ('round(5/2, 1)', morpholog.rat_round_v1('{5,2}', '{1,1}')),
             ('round(-5/2, 1)', morpholog.rat_round_v1('{-5,2}', '{1,1}')),
             ('round(-7/4, 1/2)', morpholog.rat_round_v1('{-7,4}', '{1,2}')),
             ('round(1/3, 1/100)', morpholog.rat_round_v1('{1,3}', '{1,100}')),
             ('round(-1/3, 1/100)', morpholog.rat_round_v1('{-1,3}', '{1,100}')),
             ('round(5/2, 0)', morpholog.rat_round_v1('{5,2}', '{0,1}')),
             ('round(5/2, -1)', morpholog.rat_round_v1('{5,2}', '{-1,1}')),
             ('round(NULL, 1)', morpholog.rat_round_v1(NULL, '{1,1}')),
             ('NULL % 1', morpholog.rat_rem_v1(NULL, '{1,1}')),
             ('1 % NULL', morpholog.rat_rem_v1('{1,1}', NULL)),
             ('min(1/2, -1/2)', morpholog.rat_min_v1('{1,2}', '{-1,2}')),
             ('max(1/2, -1/2)', morpholog.rat_max_v1('{1,2}', '{-1,2}')),
             ('rat 1.250', morpholog.rat_v1(1.250)),
             ('final NULL', morpholog.rat_sum_final_v1(NULL)),
             ('final 2/4', morpholog.rat_sum_final_v1('{2,4}')),
             ('2^4095 * 1 within', ARRAY[(morpholog.rat_mul_v1(ARRAY[2::numeric ^ 4095, 1], '{1,1}') IS NOT NULL)::int]::numeric[]),
             ('2^4095 * 2 past', morpholog.rat_mul_v1(ARRAY[2::numeric ^ 4095, 1], '{2,1}')),
             ('round(2^4096 - 3, 2) within', ARRAY[(morpholog.rat_round_v1(ARRAY[2::numeric ^ 4096 - 3, 1], '{2,1}') IS NOT NULL)::int]::numeric[]),
             ('round(2^4096 - 1, 2) past', morpholog.rat_round_v1(ARRAY[2::numeric ^ 4096 - 1, 1], '{2,1}')),
             ('budget 1e599', ARRAY[morpholog.dec_budget_v1(1e599) / 1e599]),
             ('budget 2^4095 within', ARRAY[(morpholog.dec_budget_v1(trunc(2::numeric ^ 4095)) IS NOT NULL)::int]::numeric[]),
             ('budget 2^4096 past', ARRAY[morpholog.dec_budget_v1(trunc(2::numeric ^ 4096))]),
             ('budget NULL', ARRAY[morpholog.dec_budget_v1(NULL)])
         ) AS t(c, v)",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let expected = [
        ("1/3 + 1/6", Some("{1,2}")),
        ("1/3 - 1/2", Some("{-1,6}")),
        ("-2/3 * 3/4", Some("{-1,2}")),
        ("1/3 / -2", Some("{-1,6}")),
        ("1 / 0", None),
        ("7 % 3", Some("{1,1}")),
        ("-7 % 3", Some("{-1,1}")),
        ("7 % -3", Some("{1,1}")),
        ("7/2 % 1/3", Some("{1,6}")),
        ("7 % 0", None),
        ("round(5/2, 1)", Some("{3,1}")),
        ("round(-5/2, 1)", Some("{-3,1}")),
        ("round(-7/4, 1/2)", Some("{-2,1}")),
        ("round(1/3, 1/100)", Some("{33,100}")),
        ("round(-1/3, 1/100)", Some("{-33,100}")),
        ("round(5/2, 0)", None),
        ("round(5/2, -1)", None),
        ("round(NULL, 1)", None),
        ("NULL % 1", None),
        ("1 % NULL", None),
        ("min(1/2, -1/2)", Some("{-1,2}")),
        ("max(1/2, -1/2)", Some("{1,2}")),
        ("rat 1.250", Some("{5,4}")),
        ("final NULL", None),
        ("final 2/4", Some("{1,2}")),
        ("2^4095 * 1 within", Some("{1}")),
        ("2^4095 * 2 past", None),
        ("round(2^4096 - 3, 2) within", Some("{1}")),
        ("round(2^4096 - 1, 2) past", None),
        ("budget 1e599", Some("{1.00000000000000000000}")),
        ("budget 2^4095 within", Some("{1}")),
        ("budget 2^4096 past", Some("{NULL}")),
        ("budget NULL", Some("{NULL}")),
    ];
    let expected: Vec<(String, Option<String>)> = expected
        .iter()
        .map(|&(c, v)| (c.to_string(), v.map(str::to_string)))
        .collect();
    assert_eq!(cases, expected);
}

/// `rat_rem_v1` and `rat_round_v1` reduce their result with a copy of
/// `rat_norm_v1`'s steps, so a reader needs no access to the schema. Each
/// answers as a call to `rat_norm_v1` would, over a grid that reaches
/// a fraction, an undefined operation and a result past the budget, so
/// a change to the budget or the reduction cannot reach one copy alone.
#[tokio::test]
async fn remainder_and_rounding_reduce_as_rat_norm_does() {
    let pool = test_pool().await;
    let (pairs, rem_differs, round_differs, rem_past, round_past, rem_fraction, round_fraction): (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = sqlx::query_as(
        "WITH r AS (
             SELECT DISTINCT morpholog.rat_norm_v1(n, d) AS v
             FROM generate_series(-12, 12) n, generate_series(1, 6) d
             UNION SELECT ARRAY[2::numeric ^ 4096 - 1, 1]
             UNION SELECT ARRAY[1 - 2::numeric ^ 4096, 1]
             UNION SELECT ARRAY[2::numeric ^ 4095, 3]
             UNION SELECT ARRAY[1, 2::numeric ^ 4096 - 1]
         ), w AS (
             SELECT morpholog.rat_rem_v1(a.v, b.v) AS rem,
                    CASE WHEN b.v[1] = 0 THEN NULL ELSE morpholog.rat_norm_v1(
                        a.v[1] * b.v[2] - div(a.v[1] * b.v[2], a.v[2] * b.v[1]) * b.v[1] * a.v[2],
                        a.v[2] * b.v[2]) END AS rem_norm,
                    morpholog.rat_round_v1(a.v, b.v) AS rnd,
                    CASE WHEN b.v[1] <= 0 THEN NULL ELSE morpholog.rat_norm_v1(
                        (div(a.v[1] * b.v[2], a.v[2] * b.v[1])
                         + CASE WHEN 2 * abs(a.v[1] * b.v[2]
                                    - div(a.v[1] * b.v[2], a.v[2] * b.v[1]) * (a.v[2] * b.v[1]))
                                    >= a.v[2] * b.v[1]
                                THEN sign(a.v[1] * b.v[2]) ELSE 0 END) * b.v[1],
                        b.v[2]) END AS rnd_norm,
                    b.v[1] <> 0 AS rem_defined,
                    b.v[1] > 0 AS rnd_defined
             FROM r a, r b
         )
         SELECT count(*),
                count(*) FILTER (WHERE rem IS DISTINCT FROM rem_norm),
                count(*) FILTER (WHERE rnd IS DISTINCT FROM rnd_norm),
                count(*) FILTER (WHERE rem_defined AND rem IS NULL),
                count(*) FILTER (WHERE rnd_defined AND rnd IS NULL),
                count(*) FILTER (WHERE rem[2] <> 1),
                count(*) FILTER (WHERE rnd[2] <> 1)
         FROM w",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((rem_differs, round_differs), (0, 0), "over {pairs} pairs");
    for (what, n) in [
        ("a remainder past the budget", rem_past),
        ("a rounding past the budget", round_past),
        ("a remainder that is a fraction", rem_fraction),
        ("a rounding that is a fraction", round_fraction),
    ] {
        assert!(n > 0, "the grid reaches {what}");
    }
}

/// The functions whose body names this schema and is resolved as its
/// caller, a string or PL/pgSQL body, each with why no view's reader
/// reaches it. Such a body refuses a caller without access to the schema,
/// so a new one is a decision, not a drift. The behavioural tests in
/// `sql_views_pg` remain the authority on what a reader can read.
#[tokio::test]
async fn only_these_functions_name_the_schema_as_their_caller() {
    let pool = test_pool().await;
    let found: Vec<String> = sqlx::query_scalar(
        "SELECT proname::text FROM pg_proc
          WHERE pronamespace = 'morpholog'::regnamespace
            AND prosqlbody IS NULL AND prosrc LIKE '%morpholog.%'
          ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let allowed = [
        // The audit log's insert trigger: only a writer reaches it.
        "audit_order_assign",
        // The claims table's key: an insert computes it, so only a writer.
        "claim_key_v1",
        // Called only by views a binary before v0.0.17 generated, which
        // v0.0.22 required regenerating.
        "decimal_round_v1",
        // Called only by compiled checks, which run as the writer: a live
        // view's `round` is exact, `rat_round_v1`.
        "decimal_round_v2",
    ];
    assert_eq!(found, allowed);
}

/// A row enqueued before migration 040 keeps its attempts and counts its
/// leases from zero: the count starts at the migration, not before it.
/// Its own database, since the test takes the column away.
#[tokio::test]
async fn migration_040_counts_leases_from_zero_on_a_row_with_attempts() {
    let Ok(base) = std::env::var("DATABASE_URL") else {
        return;
    };
    let name = format!("morpholog_lease_count_{}", std::process::id());
    let name = name.as_str();
    let admin = morpholog_postgres::with_connection_defaults(&with_database(&base, "postgres"));
    let admin_pool = sqlx::PgPool::connect(&admin).await.expect("maintenance db");
    ddl(
        &admin_pool,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await
    .unwrap();
    ddl(&admin_pool, format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let pool = sqlx::PgPool::connect(&morpholog_postgres::with_connection_defaults(
        &with_database(&base, name),
    ))
    .await
    .unwrap();
    morpholog_postgres::initialise_schema(&pool).await.unwrap();
    common::commit_entry(&pool, "e1").await;
    sqlx::raw_sql(
        "UPDATE morpholog.outbox SET attempt_count = 3;
         ALTER TABLE morpholog.outbox DROP COLUMN lease_count;
         DELETE FROM morpholog.schema_migrations WHERE version >= 40;",
    )
    .execute(&pool)
    .await
    .unwrap();
    common::run_sql(&pool, common::UNDO_46).await;
    common::run_sql(&pool, common::UNDO_42_ON).await;

    morpholog_postgres::apply_migrations(&pool).await.unwrap();
    let rows: Vec<(i32, i32)> =
        sqlx::query_as("SELECT lease_count, attempt_count FROM morpholog.outbox")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    ddl(
        &admin_pool,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await
    .unwrap();
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| *r == (0, 3)), "{rows:?}");
}

/// A database of this test's own, made from the baseline schema, and the
/// pool that drops it.
async fn baseline_database(label: &str) -> (PgPool, PgPool, String) {
    let base = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let name = format!("morpholog_{label}_{}", std::process::id());
    let connect =
        |db: &str| morpholog_postgres::with_connection_defaults(&with_database(&base, db));
    let admin = PgPool::connect(&connect("postgres")).await.unwrap();
    drop_database(&admin, &name).await;
    ddl(&admin, format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let pool = PgPool::connect(&connect(&name)).await.unwrap();
    sqlx::raw_sql(BASELINE_SCHEMA).execute(&pool).await.unwrap();
    (pool, admin, name)
}

async fn drop_database(admin: &PgPool, name: &str) {
    ddl(
        admin,
        format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
    )
    .await
    .unwrap();
}

async fn newest_recorded(pool: &PgPool) -> i32 {
    sqlx::query_scalar("SELECT max(version) FROM morpholog.schema_migrations")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_second_runner_is_refused_while_one_holds_the_lock() {
    let (pool, admin, name) = baseline_database("runner").await;
    let mut holder = pool.acquire().await.unwrap();
    let lock = async |held: &mut sqlx::PgConnection, call: &str| {
        sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(format!("SELECT {call}($1)")))
            .bind(morpholog_postgres::MIGRATION_LOCK_KEY)
            .fetch_one(held)
            .await
            .unwrap()
    };
    assert!(lock(&mut holder, "pg_try_advisory_lock").await);
    let refused = morpholog_postgres::apply_migrations(&pool).await;
    let after_refusal = newest_recorded(&pool).await;
    assert!(lock(&mut holder, "pg_advisory_unlock").await);
    let alone = morpholog_postgres::apply_migrations(&pool).await;
    // With nothing to apply, a run waits for the other and then succeeds.
    assert!(lock(&mut holder, "pg_try_advisory_lock").await);
    let other = pool.clone();
    let waiting = tokio::spawn(async move { morpholog_postgres::apply_migrations(&other).await });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let waited = !waiting.is_finished();
    assert!(lock(&mut holder, "pg_advisory_unlock").await);
    drop(holder);
    let after_waiting = waiting.await.unwrap();
    pool.close().await;
    drop_database(&admin, &name).await;

    assert!(
        matches!(refused, Err(PgError::MigrationRunning)),
        "{refused:?}"
    );
    assert_eq!(after_refusal, BASELINE_VERSION, "it changed nothing");
    assert!(alone.unwrap().is_current());
    assert!(waited && after_waiting.unwrap().is_current());
}

/// Another runner finishes between this one's first look at the database
/// and its lock. What it saw pending is done, so it applies nothing.
#[tokio::test]
async fn a_runner_looks_again_once_it_holds_the_lock() {
    let (pool, admin, name) = baseline_database("reread").await;
    let other = pool.clone();
    let report =
        morpholog_postgres::apply_migrations_paused(&pool, &LockPolicy::default(), async move {
            morpholog_postgres::apply_migrations(&other).await.unwrap();
        })
        .await;
    pool.close().await;
    drop_database(&admin, &name).await;
    let report = report.unwrap();
    assert!(
        report.applied.is_empty() && report.is_current(),
        "{report:?}"
    );
}

/// Each migration is saved with its own record, so a run that stops half
/// way leaves a database that says exactly how far it got, and the next
/// run does the rest.
#[tokio::test]
async fn a_run_that_stops_between_migrations_is_finished_by_the_next() {
    let (pool, admin, name) = baseline_database("resume").await;
    // Migration 31 makes this table, so its own transaction fails.
    let in_the_way = "morpholog.deployment_identity";
    ddl(&pool, format!("CREATE TABLE {in_the_way} (n int)"))
        .await
        .unwrap();
    let stopped = morpholog_postgres::apply_migrations(&pool).await;
    let reached = newest_recorded(&pool).await;
    ddl(&pool, format!("DROP TABLE {in_the_way}"))
        .await
        .unwrap();
    let finished = morpholog_postgres::apply_migrations(&pool).await;
    pool.close().await;
    drop_database(&admin, &name).await;

    let why = stopped.expect_err("the table is in the way").to_string();
    assert!(why.contains("already exists"), "{why}");
    assert_eq!(reached, 30, "29 and 30 are saved, 31 is not");
    let finished = finished.unwrap();
    assert!(finished.is_current(), "{finished:?}");
    assert_eq!(
        finished
            .applied
            .iter()
            .map(|m| m.version)
            .collect::<Vec<_>>(),
        (31..=morpholog_postgres::head_version()).collect::<Vec<_>>()
    );
}

/// A database that already dropped the stored copies and still has the
/// progress table, as a build between the two migrations left it. Only the
/// pending removal is asked about, and it is still asked about.
#[tokio::test]
async fn a_removal_is_checked_when_it_is_the_only_one_pending() {
    let (pool, admin, name) = baseline_database("onlylast").await;
    morpholog_postgres::apply_migrations(&pool).await.unwrap();
    sqlx::raw_sql(
        "DELETE FROM morpholog.schema_migrations WHERE version = 44;
         CREATE TABLE morpholog.migration_progress (step text);
         CREATE VIEW public.progress AS SELECT step FROM morpholog.migration_progress;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let refused = morpholog_postgres::apply_migrations(&pool).await;
    ddl(&pool, "DROP VIEW public.progress".to_string())
        .await
        .unwrap();
    let applied = morpholog_postgres::apply_migrations(&pool).await;
    pool.close().await;
    drop_database(&admin, &name).await;

    let said = refused.expect_err("a view reads the table").to_string();
    assert!(said.contains("DROP VIEW public.progress;"), "{said}");
    assert_eq!(
        applied
            .unwrap()
            .applied
            .iter()
            .map(|m| m.version)
            .collect::<Vec<_>>(),
        [44]
    );
}
