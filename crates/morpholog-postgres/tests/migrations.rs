//! The upgrade path for an existing database.
//!
//! `morpholog init` never migrates, so an existing deployment upgrades with
//! `morpholog migrate`, which carries the migrations beyond the baseline
//! inside the binary. The baseline is the schema v0.0.14 provisioned, and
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
use morpholog_postgres::BASELINE_VERSION;
use sqlx::PgPool;

/// The schema v0.0.14 provisioned, as `git show v0.0.14:crates/morpholog-core/sql/schema.sql`
/// prints it: where every deployment stands before this binary's
/// migrations.
const BASELINE_SCHEMA: &str = include_str!("fixtures/schema_v0.0.14.sql");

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
    sqlx::raw_sql("DROP SCHEMA morpholog CASCADE; DROP SCHEMA IF EXISTS morpholog_read CASCADE")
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

/// The baseline is the newest migration the v0.0.14 schema records, so a
/// database that release provisioned is exactly at it.
#[test]
fn the_baseline_is_the_v0_0_14_heads_version() {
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

/// A database that does not record the baseline was made by an older
/// release: refused by name, with the remedy, by every reading. A record
/// missing altogether says so too. A record holding later migrations
/// without the baseline was changed by hand: refused before ahead is
/// judged, and no release is offered as the remedy.
#[tokio::test]
async fn a_database_below_the_baseline_is_refused_by_name() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    morpholog_postgres::require_current_schema(&pool)
        .await
        .expect("the test database starts current");
    let record: Vec<(i32, String)> =
        sqlx::query_as("SELECT version, name FROM morpholog.schema_migrations")
            .fetch_all(&pool)
            .await
            .unwrap();

    sqlx::query("DELETE FROM morpholog.schema_migrations WHERE version = $1")
        .bind(BASELINE_VERSION)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO morpholog.schema_migrations (version, name) VALUES ($1, 'from_a_newer_morpholog')")
        .bind(morpholog_postgres::head_version() + 1)
        .execute(&pool)
        .await
        .unwrap();
    let hand_changed = [
        morpholog_postgres::require_current_schema(&pool)
            .await
            .map(|()| String::new()),
        morpholog_postgres::migration_status(&pool)
            .await
            .map(|r| format!("{r:?}")),
        morpholog_postgres::apply_migrations(&pool)
            .await
            .map(|r| format!("{r:?}")),
    ];
    sqlx::query("DELETE FROM morpholog.schema_migrations WHERE version >= $1")
        .bind(BASELINE_VERSION)
        .execute(&pool)
        .await
        .unwrap();
    let with_older = morpholog_postgres::require_current_schema(&pool).await;
    let status = morpholog_postgres::migration_status(&pool).await;
    let applied = morpholog_postgres::apply_migrations(&pool).await;
    sqlx::raw_sql("DELETE FROM morpholog.schema_migrations")
        .execute(&pool)
        .await
        .unwrap();
    let with_no_record = morpholog_postgres::require_current_schema(&pool).await;
    sqlx::raw_sql("ALTER TABLE morpholog.schema_migrations RENAME TO schema_migrations_away")
        .execute(&pool)
        .await
        .unwrap();
    let with_no_table = morpholog_postgres::require_current_schema(&pool).await;
    // Put the whole record back before asserting, so a failure cannot leave
    // the shared database below the baseline.
    sqlx::raw_sql("ALTER TABLE morpholog.schema_migrations_away RENAME TO schema_migrations")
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

    for outcome in hand_changed {
        let err = outcome.unwrap_err();
        let rendered = err.to_string();
        assert!(
            matches!(
                err,
                morpholog_postgres::PgError::MigrationRecordAltered { .. }
            ) && rendered.contains(&format!("but not migration {BASELINE_VERSION}"))
                && !rendered.contains("upgrade"),
            "{err:?}"
        );
    }
    for (case, outcome) in [
        ("require", with_older.map(|()| "ok".to_string())),
        ("status", status.map(|r| format!("{r:?}"))),
        ("apply", applied.map(|r| format!("{r:?}"))),
    ] {
        let err = outcome.unwrap_err();
        assert!(
            matches!(
                &err,
                morpholog_postgres::PgError::SchemaBelowBaseline { recorded: Some(v), baseline }
                    if *v == BASELINE_VERSION - 1 && *baseline == BASELINE_VERSION
            ),
            "{case}: {err:?}"
        );
        let rendered = err.to_string();
        assert!(
            rendered.contains("v0.0.14") && rendered.contains("morpholog migrate"),
            "{case}: {rendered}"
        );
    }
    for (case, outcome) in [("no record", with_no_record), ("no table", with_no_table)] {
        let err = outcome.unwrap_err();
        assert!(
            matches!(
                &err,
                morpholog_postgres::PgError::SchemaBelowBaseline { recorded: None, .. }
            ),
            "{case}: {err:?}"
        );
        assert!(
            err.to_string().contains("records no migration"),
            "{case}: {err}"
        );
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
         WHERE c.relnamespace IN ('morpholog'::regnamespace, 'morpholog_read'::regnamespace)
           AND c.relkind IN ('r', 'p', 'v', 'm')
           AND a.attnum > 0 AND NOT a.attisdropped
         UNION ALL
         SELECT 'view ' || c.oid::regclass || ' ' || pg_get_viewdef(c.oid)
         FROM pg_class c
         WHERE c.relnamespace IN ('morpholog'::regnamespace, 'morpholog_read'::regnamespace)
           AND c.relkind IN ('v', 'm')
         UNION ALL
         SELECT 'constraint ' || conrelid::regclass || ' ' || conname || ' '
                || pg_get_constraintdef(oid)
         FROM pg_constraint
         WHERE connamespace IN ('morpholog'::regnamespace, 'morpholog_read'::regnamespace)
         UNION ALL
         SELECT 'index ' || indexdef FROM pg_indexes
         WHERE schemaname IN ('morpholog', 'morpholog_read')
         UNION ALL
         SELECT 'function ' || pg_get_functiondef(p.oid) || ' marked '
                || coalesce(obj_description(p.oid, 'pg_proc'), '')
         FROM pg_proc p
         WHERE p.pronamespace IN ('morpholog'::regnamespace, 'morpholog_read'::regnamespace)
           AND p.prokind IN ('f', 'p')
         UNION ALL
         SELECT 'aggregate ' || a.aggfnoid::regprocedure || ' ' || a.aggtransfn::regprocedure
                || ' ' || a.aggfinalfn::regprocedure || ' ' || coalesce(a.agginitval, '')
                || ' marked ' || coalesce(obj_description(a.aggfnoid, 'pg_proc'), '')
         FROM pg_aggregate a JOIN pg_proc p ON p.oid = a.aggfnoid
         WHERE p.pronamespace IN ('morpholog'::regnamespace, 'morpholog_read'::regnamespace)
         UNION ALL
         SELECT 'trigger ' || pg_get_triggerdef(t.oid)
         FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
         WHERE NOT t.tgisinternal
           AND c.relnamespace IN ('morpholog'::regnamespace, 'morpholog_read'::regnamespace)
         UNION ALL
         SELECT 'grant ' || table_schema || '.' || table_name || ' ' || privilege_type
                || ' to ' || grantee
         FROM information_schema.role_table_grants
         WHERE table_schema IN ('morpholog', 'morpholog_read')
           AND grantee <> current_user
         UNION ALL
         SELECT 'policy ' || schemaname || '.' || tablename || ' ' || policyname || ' '
                || permissive || ' ' || cmd || ' ' || coalesce(qual, '') || ' '
                || coalesce(with_check, '')
         FROM pg_policies
         WHERE schemaname IN ('morpholog', 'morpholog_read')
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

/// A database v0.0.14 provisioned, migrated to the head, has the schema a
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
/// reads as before. The real chronology: a database at migration 33 with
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

    // The database as migration 33 left it: the division of migration 026,
    // none of the fraction functions 34 creates, and no record of 34 or
    // anything after it.
    morpholog_postgres::initialise_schema(&pool).await.unwrap();
    sqlx::raw_sql(
        "DROP FUNCTION morpholog.decimal_div_v1(numeric, numeric);
         DROP AGGREGATE morpholog.rat_sum_v1(numeric[]);
         DROP FUNCTION morpholog.rat_sum_final_v1(numeric[]),
             morpholog.rat_sum_step_v1(numeric[], numeric[]),
             morpholog.rat_tagged_v1(numeric[], text),
             morpholog.rat_decimal_v1(numeric[]),
             morpholog.rat_round_v1(numeric[], numeric[]),
             morpholog.rat_max_v1(numeric[], numeric[]),
             morpholog.rat_min_v1(numeric[], numeric[]),
             morpholog.rat_abs_v1(numeric[]),
             morpholog.rat_cmp_v1(numeric[], numeric[]),
             morpholog.rat_rem_v1(numeric[], numeric[]),
             morpholog.rat_div_v1(numeric[], numeric[]),
             morpholog.rat_mul_v1(numeric[], numeric[]),
             morpholog.rat_sub_v1(numeric[], numeric[]),
             morpholog.rat_add_v1(numeric[], numeric[]),
             morpholog.dec_budget_v1(numeric),
             morpholog.rat_v1(numeric),
             morpholog.rat_norm_v1(numeric, numeric);
         DELETE FROM morpholog.schema_migrations WHERE version >= 34;",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!("../sql/migrations/026_decimal_arithmetic.sql"))
        .execute(&pool)
        .await
        .expect("migration 026's division");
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
    let report = report.expect("the database at 33 migrates");
    assert_eq!(
        report.applied.iter().map(|m| m.version).collect::<Vec<_>>(),
        (34..=morpholog_postgres::head_version()).collect::<Vec<_>>()
    );
    let error = share.expect_err("the old quotient is not read").to_string();
    assert!(
        error.contains("regenerate it with `morpholog generate views`"),
        "{error}"
    );
    assert_eq!(total.unwrap(), "4.0");
}

/// The upgrade a v0.0.14 deployment makes: its database is behind this
/// binary until migrated and says so; migrated, it keeps the bindings a
/// refused gate was judged under, which the baseline's constraint
/// forbade, and reads them back.
#[tokio::test]
async fn a_baseline_database_is_behind_until_migrated_and_then_keeps_a_gate_witness() {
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
        .expect("the v0.0.14 schema");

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
    .expect("a row in the v0.0.14 shape");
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
        "a v0.0.14 database is behind this binary: {behind:?}"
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
        "a row from before the columns decodes with them absent"
    );
}

/// The upgrade a v0.0.22 deployment makes to migration 036. Its claims,
/// their stored digests, the primary key and a programme's expression
/// index were all written with the old `claim_digest`. Migrated, every
/// stored digest is the one the new body computes, the indexes find
/// every claim, a new claim is written and a duplicate refused, nothing
/// was rewritten or rebuilt, the replaced functions are the same
/// objects, and the audit record verifies against a checkpoint taken
/// before. The new body cannot be redirected by the caller's
/// `search_path`.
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
    sqlx::raw_sql(include_str!("fixtures/functions_v0.0.22.sql"))
        .execute(&pool)
        .await
        .expect("v0.0.22's functions");
    sqlx::raw_sql("DELETE FROM morpholog.schema_migrations WHERE version >= 36")
        .execute(&pool)
        .await
        .unwrap();
    for id in ["e1", "e2", "e3"] {
        common::commit_entry(&pool, id).await;
    }
    sqlx::raw_sql(
        "CREATE INDEX journal_entry_by_entry ON morpholog.claims \
         ((morpholog.claim_digest(morpholog.value_key_v1(arguments -> 0)))) \
         WHERE predicate_name = 'JournalEntry'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let anchor = common::make_checkpoint(&pool).await;
    let state = "SELECT predicate_name || ' ' || arguments::text || ' ' || encode(arguments_hash, 'hex') \
                 FROM morpholog.claims ORDER BY 1";
    let storage = "SELECT c.relname::text || ' ' || c.relfilenode::text FROM pg_class c \
                   WHERE c.oid = 'morpholog.claims'::regclass \
                      OR c.oid IN (SELECT indexrelid FROM pg_index WHERE indrelid = 'morpholog.claims'::regclass) \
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
    let (state_before, storage_before, functions_before) = (
        read(state).await,
        read(storage).await,
        read(functions).await,
    );
    let old_digest: String = sqlx::query_scalar(
        "SELECT encode(morpholog.claim_digest('[{\"a\": \"\\u00e9\"}]'), 'hex')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    let report = morpholog_postgres::apply_migrations(&pool)
        .await
        .expect("the database at 35 migrates");
    assert_eq!(
        report.applied.iter().map(|m| m.version).collect::<Vec<_>>(),
        vec![36]
    );
    let language: String = sqlx::query_scalar(
        "SELECT lanname::text FROM pg_proc p JOIN pg_language l ON l.oid = p.prolang \
         WHERE p.oid = 'morpholog.claim_digest(jsonb)'::regprocedure",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(language, "plpgsql", "the migration replaced the body");

    assert_eq!(read(state).await, state_before, "every claim and digest");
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
    drop(conn);

    // New writes, and a duplicate refused by the key.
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
    let old = include_str!("fixtures/functions_v0.0.22.sql")
        .replace("FUNCTION morpholog.", "FUNCTION v0022.");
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
    tx.rollback().await.unwrap();
    assert!(disagreements.is_empty(), "{disagreements:#?}");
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
