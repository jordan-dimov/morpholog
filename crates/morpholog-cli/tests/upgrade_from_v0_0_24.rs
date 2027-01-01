//! A database the v0.0.24 release wrote, upgraded under sessions of that
//! release that keep running. Its rules read claims by position and it did
//! not look at field names, so a file with two fields exchanged paid a
//! request its director only asked for. The migration takes nobody's word
//! for what the fields are, least of all the last to commit: each claim's
//! record names the rules that admitted it, and where that settles nothing
//! the owner has to say.
//!
//! The attacker capability modelled is none: a deployment of the wrong
//! file, by processes that know nothing of this release.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};

use serde_json::{Value, json};
use sqlx::PgPool;

const IN_FORCE: &str = "program approvals
predicate Approval(request: Subject, approved_by: Subject, requested_by: Subject)
predicate Paid(request: Subject)
transformation approve(request, requested_by):
    admit Approval(request, actor, requested_by)
transformation pay(request):
    require approved_by_the_director: Approval(request, #director, _)
    admit Paid(request)
";

/// The same rules with the two people exchanged in the declaration.
const EXCHANGED: &str = "program approvals
predicate Approval(request: Subject, requested_by: Subject, approved_by: Subject)
predicate Paid(request: Subject)
transformation approve(request, requested_by):
    admit Approval(request, requested_by, actor)
transformation pay(request):
    require approved_by_the_director: Approval(request, _, #director)
    admit Paid(request)
";

fn run(binary: &Path, url: &str, args: &[&str]) -> Output {
    Command::new(binary)
        .args(args)
        .env("DATABASE_URL", url)
        .output()
        .expect("spawn morpholog")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn act(binary: &Path, url: &str, file: &Path, name: &str, args: &Value) -> Value {
    let output = run(
        binary,
        url,
        &[
            "propose",
            file.to_str().unwrap(),
            name,
            "--actor",
            "clerk",
            "--args-named",
            &args.to_string(),
        ],
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", stderr(&output)))
}

/// A resident process of one release on one file.
struct Session {
    child: Child,
    requests: Option<ChildStdin>,
    answers: BufReader<ChildStdout>,
}

impl Session {
    fn open(binary: &Path, url: &str, file: &Path) -> Self {
        let mut child = Command::new(binary)
            .arg("session")
            .arg(file)
            .env("DATABASE_URL", url)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn a session");
        let requests = child.stdin.take();
        let answers = BufReader::new(child.stdout.take().unwrap());
        let mut session = Self {
            child,
            requests,
            answers,
        };
        assert_eq!(session.answer()["status"], "ready");
        session
    }

    fn answer(&mut self) -> Value {
        let mut line = String::new();
        self.answers.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("no answer: {line:?}"))
    }

    fn act(&mut self, name: &str, args: Value) -> Value {
        let request = json!({
            "op": "propose", "transformation": name, "actor": "clerk", "args_named": args,
        });
        writeln!(self.requests.as_mut().unwrap(), "{request}").unwrap();
        self.answer()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.requests.take());
        let _ = self.child.wait();
    }
}

/// A database of its own that the release made, dropped at the end.
struct Upgrade {
    old: PathBuf,
    admin: PgPool,
    name: String,
    url: String,
}

impl Upgrade {
    async fn new(old: &Path, label: &str) -> Self {
        Self::made_with(old, label, &["init"]).await
    }

    async fn made_with(old: &Path, label: &str, init: &[&str]) -> Self {
        let base = morpholog_postgres::with_connection_defaults(&common::database_url());
        let name = format!("morpholog_cli_v0024_{label}_{}", std::process::id());
        let admin = PgPool::connect(&common::with_database(&base, "postgres"))
            .await
            .unwrap();
        for sql in [
            format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
            format!("CREATE DATABASE {name}"),
        ] {
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(&admin)
                .await
                .unwrap();
        }
        let url = common::with_database(&base, &name);
        let init = run(old, &url, init);
        assert!(init.status.success(), "{}", stderr(&init));
        Self {
            old: old.to_path_buf(),
            admin,
            name,
            url,
        }
    }

    fn session(&self, file: &Path) -> Session {
        Session::open(&self.old, &self.url, file)
    }

    /// This release's binary on the database.
    fn new_run(&self, args: &[&str]) -> Output {
        run(Path::new(common::bin()), &self.url, args)
    }

    fn new_act(&self, file: &Path, name: &str, args: &Value) -> Value {
        act(Path::new(common::bin()), &self.url, file, name, args)
    }

    fn migrate(&self) {
        let migrated = self.new_run(&["migrate"]);
        assert!(migrated.status.success(), "{}", stderr(&migrated));
    }

    async fn paid(&self) -> i64 {
        let pool = PgPool::connect(&self.url).await.unwrap();
        let paid = sqlx::query_scalar(
            "SELECT count(*) FROM morpholog.claims WHERE predicate_name = 'Paid'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        paid
    }

    async fn drop_it(self) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        )))
        .execute(&self.admin)
        .await
        .unwrap();
    }
}

fn asked(request: &str) -> Value {
    json!({"request": request, "requested_by": "director"})
}

fn pay(request: &str) -> Value {
    json!({ "request": request })
}

/// Not `outcome_unknown`: the caller learns that nothing was written.
fn refused_for(answer: &Value, why: &str) {
    assert_eq!(answer["code"], "not_committed", "{answer}");
    assert!(answer["error"].as_str().unwrap().contains(why), "{answer}");
}

/// Where a process of the release stops once the claims are in parts: it
/// writes by a key they no longer have as a whole. It gets no further, so
/// nothing it says about the programme is reached.
const OLD_PROCESS: &str = "ON CONFLICT";
const UNKNOWN: &str = "nothing says what the fields of the stored `Approval` claims are";

/// The exchanged file pays `r1`, and either file commits last.
async fn the_exchanged_file_pays_nothing_more(old: &Path, it_committed_last: bool) {
    let right = common::write_fixture("right", IN_FORCE);
    let exchanged = common::write_fixture("exchanged", EXCHANGED);
    let (right_file, wrong_file) = (right.to_str().unwrap(), exchanged.to_str().unwrap());
    let label = if it_committed_last { "wrong" } else { "right" };
    let db = Upgrade::new(old, label).await;
    let mut right_session = db.session(&right);
    let mut wrong_session = db.session(&exchanged);
    for request in ["r1", "r2"] {
        let approved = right_session.act("approve", asked(request));
        assert_eq!(approved["status"], "committed");
    }
    let rejected = right_session.act("pay", pay("r1"));
    assert_eq!(rejected["status"], "rejected");
    let paid = wrong_session.act("pay", pay("r1"));
    assert_eq!(paid["status"], "committed", "the defect");
    if !it_committed_last {
        let approved = right_session.act("approve", asked("r3"));
        assert_eq!(approved["status"], "committed");
    }
    db.migrate();

    // The release's processes still run, and can save nothing.
    refused_for(&wrong_session.act("pay", pay("r2")), OLD_PROCESS);
    refused_for(&right_session.act("approve", asked("r4")), OLD_PROCESS);
    // This release does not let either file speak for the other's claims,
    // and the two files do not agree.
    refused_for(&db.new_act(&exchanged, "pay", &pay("r2")), UNKNOWN);
    refused_for(
        &db.new_act(&right, "approve", &asked("r4")),
        "stored `Paid` claims",
    );
    for files in [
        vec![wrong_file],
        vec![right_file],
        vec![right_file, wrong_file],
        vec![wrong_file, right_file],
    ] {
        let refused = db.new_run(&[&["provision", "baseline"], &files[..]].concat());
        assert!(!refused.status.success(), "{files:?}");
    }
    let checked = db.new_run(&["check", wrong_file, "--database-url", &db.url]);
    assert!(!checked.status.success() && stderr(&checked).contains(UNKNOWN));

    // The owner says which one is right, and it alone goes on, in this
    // release.
    let reason = ["--declare", "the exchanged file was a mistake"];
    let declared = db.new_run(&[&["provision", "baseline", right_file], &reason[..]].concat());
    assert!(declared.status.success(), "{}", stderr(&declared));
    assert!(
        stderr(&declared).contains("warning: taken on your word"),
        "the other file admitted claims too, and it was not shown: {}",
        stderr(&declared)
    );
    refused_for(&right_session.act("approve", asked("r4")), OLD_PROCESS);
    let approved = db.new_act(&right, "approve", &asked("r4"));
    assert_eq!(approved["status"], "committed", "{approved}");
    refused_for(&right_session.act("approve", asked("r5")), OLD_PROCESS);
    refused_for(&wrong_session.act("pay", pay("r2")), OLD_PROCESS);
    refused_for(
        &db.new_act(&exchanged, "pay", &pay("r2")),
        "its fields here are (request: Subject, approved_by: Subject, requested_by: Subject)",
    );
    let verified = db.new_run(&["audit", "verify"]);
    assert!(verified.status.success(), "{}", stderr(&verified));
    assert_eq!(db.paid().await, 1, "only the release paid");
    drop((right_session, wrong_session));
    db.drop_it().await;
}

#[tokio::test(flavor = "current_thread")]
async fn rules_that_misread_the_claims_do_not_become_the_baseline() {
    let Some(old) = common::v0_0_24() else {
        return;
    };
    the_exchanged_file_pays_nothing_more(&old, true).await;
    the_exchanged_file_pays_nothing_more(&old, false).await;
}

/// A database that only ever had one programme, whose hash this release
/// keeps, needs nothing: its own record proves what the fields are.
#[tokio::test(flavor = "current_thread")]
async fn a_database_with_one_programme_upgrades_without_a_word() {
    let Some(old) = common::v0_0_24() else {
        return;
    };
    let file = common::write_fixture("only", IN_FORCE);
    let edited = common::write_fixture(
        "edited",
        &IN_FORCE.replace("approved_by_the_director:", "the_director_approved:"),
    );
    let db = Upgrade::new(&old, "one").await;
    let mut session = db.session(&file);
    let approved = session.act("approve", asked("r1"));
    assert_eq!(approved["status"], "committed");
    db.migrate();
    // New rules cannot vouch for claims they did not admit.
    refused_for(&db.new_act(&edited, "approve", &asked("r2")), UNKNOWN);
    for (rules, request) in [(&file, "r2"), (&edited, "r3")] {
        let approved = db.new_act(rules, "approve", &asked(request));
        assert_eq!(approved["status"], "committed", "{approved}");
    }
    // A session of the release, still connected, is told nothing was saved.
    refused_for(&session.act("approve", asked("r4")), OLD_PROCESS);
    drop(session);
    db.drop_it().await;
}

/// The same database, with a programme whose hash this release moved: its
/// `default` is arithmetic (#1096). No file gives the hash its claims
/// carry, so its owner has to say, once.
#[tokio::test(flavor = "current_thread")]
async fn one_programme_whose_hash_moved_is_declared_once() {
    let Some(old) = common::v0_0_24() else {
        return;
    };
    let file = common::write_fixture(
        "moved",
        "program orders
predicate Order(order: Subject)
predicate Fee(order: Subject, amount: Decimal)
transformation place(order):
    let fee = value Fee(order, _) default (10 - 2)
    require fee_is_small: fee <= 19
    admit Order(order)
",
    );
    let path = file.to_str().unwrap();
    let place = |order: &str| json!({ "order": order });
    let db = Upgrade::new(&old, "moved").await;
    let placed = act(&old, &db.url, &file, "place", &place("o1"));
    assert_eq!(placed["status"], "committed", "{placed}");
    let [before, after] = [old.as_path(), Path::new(common::bin())].map(|binary| {
        let hashed = run(binary, &db.url, &["hash", path]);
        serde_json::from_slice::<Value>(&hashed.stdout).unwrap()["hash"].clone()
    });
    assert_ne!(before, after);

    db.migrate();
    let unknown = "nothing says what the fields of the stored `Order` claims are";
    refused_for(&db.new_act(&file, "place", &place("o2")), unknown);
    let shown = db.new_run(&["provision", "baseline", path]);
    assert!(!shown.status.success());
    assert!(
        stderr(&shown).contains(before.as_str().unwrap()),
        "the refusal names the hash the claims carry: {}",
        stderr(&shown)
    );
    let reason = ["--declare", "v0.0.25 moved this programme's hash"];
    let declared = db.new_run(&[&["provision", "baseline", path], &reason[..]].concat());
    assert!(declared.status.success(), "{}", stderr(&declared));
    let placed = db.new_act(&file, "place", &place("o2"));
    assert_eq!(placed["status"], "committed", "{placed}");
    let verified = db.new_run(&["audit", "verify"]);
    assert!(verified.status.success(), "{}", stderr(&verified));
    db.drop_it().await;
}

const TOTALS: &str = "program totals
predicate Entry(entry: Subject, account: Subject, amount: Decimal)
    unique by (entry)
predicate Total(account: Subject, amount: Decimal)
derived Total(account):
    over Entry(account: account, ..)
    value amount = sum(a | Entry(_, account, a))
transformation post(entry, account, amount):
    admit Entry(entry, account, amount)
";

fn entry(entry: &str, amount: &str) -> Value {
    json!({"entry": entry, "account": "a", "amount": amount})
}

/// The release kept copies of derived claims, its generated views read
/// them, and the application reads those views. This release drops the
/// copies. It must find every reader before it applies the first
/// migration: each commits on its own, and the release's processes stop
/// working once one has. Refused, the database is as it was and the
/// release goes on. The statements printed clear the way, and nothing of
/// the application's is dropped for it.
#[tokio::test(flavor = "current_thread")]
async fn the_derived_cache_goes_only_once_nothing_reads_it() {
    let Some(old) = common::v0_0_24() else {
        return;
    };
    let file = common::write_fixture("totals", TOTALS);
    let path = file.to_str().unwrap();
    let prefix = |n: u8| format!("morpholog_cli_v0024_{}_{n}_", std::process::id());
    let (first, second) = (prefix(1), prefix(2));
    let reader = format!("{first}reader");
    let init = ["init", "--least-privilege", "--role-prefix", &first];
    let db = Upgrade::made_with(&old, "cache", &init).await;
    let pool = PgPool::connect(&db.url).await.unwrap();
    let sql = async |sql: String| {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
    };
    let release_commits = |name: &str| {
        let posted = act(&old, &db.url, &file, "post", &entry(name, "1"));
        assert_eq!(posted["status"], "committed", "{posted}");
    };
    let recorded = async || {
        sqlx::query_scalar::<_, i32>("SELECT max(version) FROM morpholog.schema_migrations")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let refused_naming = async |what: &[String]| {
        let migrated = db.new_run(&["migrate"]);
        let said = stderr(&migrated);
        assert!(!migrated.status.success(), "{said}");
        assert!(said.contains("nothing was migrated"), "{said}");
        for name in what {
            assert!(said.contains(name), "it does not name {name}: {said}");
        }
        assert_eq!(recorded().await, 41);
    };

    release_commits("e1");
    let views = run(&old, &db.url, &["generate", "views", path]);
    assert!(views.status.success(), "{}", stderr(&views));
    sql(String::from_utf8(views.stdout).unwrap()).await;
    let refreshed = run(&old, &db.url, &["refresh", "derived", path]);
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    sql("CREATE SCHEMA \"Reports\";
         CREATE VIEW \"Reports\".\"Big Totals\" AS
             SELECT account, amount FROM morpholog_views.total WHERE amount > 0;
         CREATE MATERIALIZED VIEW \"Reports\".kept AS SELECT * FROM \"Reports\".\"Big Totals\";
         CREATE VIEW \"Reports\".of_kept AS SELECT account FROM \"Reports\".kept;
         CREATE VIEW \"Reports\".unrelated AS SELECT entry FROM morpholog_views.entry;
         CREATE TABLE \"Reports\".inbox (note text);
         CREATE RULE keep AS ON INSERT TO \"Reports\".inbox DO ALSO
             SELECT count(*) FROM morpholog_read.derived_claims;
         CREATE VIEW \"Reports\".inbox_notes AS SELECT note FROM \"Reports\".inbox;
         CREATE TABLE morpholog_read.notes (note text);
         CREATE VIEW \"Reports\".notes_shown AS SELECT note FROM morpholog_read.notes;"
        .to_string())
    .await;

    // Asking changes nothing and gives every view that reads the tables, in
    // an order to drop. A table whose rule reads them is no view, and a view
    // over that table reads the table alone. A table of the application's own
    // beside them is not one of them.
    let checked = db.new_run(&["migrate", "--check"]);
    assert!(!checked.status.success());
    let report: Value = serde_json::from_slice(&checked.stdout).unwrap();
    let statements: Vec<String> = serde_json::from_value(report["drop_first"].clone()).unwrap();
    assert_eq!(
        statements,
        [
            "DROP VIEW \"Reports\".of_kept;",
            "DROP MATERIALIZED VIEW \"Reports\".kept;",
            "DROP VIEW \"Reports\".\"Big Totals\", morpholog_views._morpholog_catalog, \
             morpholog_views.total;",
        ]
    );
    refused_naming(&statements).await;
    release_commits("e2");

    // Run as printed, they clear the views. A rule or a function that reads
    // the tables is no view, and stops the run as early.
    for statement in &statements {
        sql(statement.clone()).await;
    }
    refused_naming(&["rule keep on table \"Reports\".inbox".to_string()]).await;
    sql("DROP RULE keep ON \"Reports\".inbox".to_string()).await;
    sql(
        "CREATE FUNCTION \"Reports\".copies() RETURNS bigint LANGUAGE sql
         BEGIN ATOMIC SELECT count(*) FROM morpholog_read.derived_claims; END;"
            .to_string(),
    )
    .await;
    refused_naming(&["copies()".to_string()]).await;
    sql("DROP FUNCTION \"Reports\".copies()".to_string()).await;
    refused_naming(&["table morpholog_read.notes".to_string()]).await;
    sql("ALTER TABLE morpholog_read.notes SET SCHEMA \"Reports\"".to_string()).await;
    release_commits("e3");

    db.migrate();
    let left: (bool, i64) = sqlx::query_as(
        "SELECT to_regnamespace('morpholog_read') IS NULL,
                (SELECT count(entry) FROM \"Reports\".unrelated)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, (true, 3), "the tables went and the rest stayed");

    // The new views over the old record, read as the deployment's reader.
    let views = db.new_run(&["generate", "views", path]);
    assert!(views.status.success(), "{}", stderr(&views));
    sql(String::from_utf8(views.stdout).unwrap()).await;
    sql(format!(
        "GRANT USAGE ON SCHEMA morpholog_views TO {reader};
         GRANT SELECT ON ALL TABLES IN SCHEMA morpholog_views TO {reader};"
    ))
    .await;
    let mut as_reader = pool.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET LOCAL ROLE {reader}")))
        .execute(&mut *as_reader)
        .await
        .unwrap();
    let total: (String, String, Option<String>) =
        sqlx::query_as("SELECT account, amount::text, _morpholog_error FROM morpholog_views.total")
            .fetch_one(&mut *as_reader)
            .await
            .unwrap();
    as_reader.rollback().await.unwrap();
    assert_eq!(total, ("a".to_string(), "3".to_string(), None));
    let derived = db.new_run(&["inspect", "derived", path, "Total"]);
    let derived: Value = serde_json::from_slice(&derived.stdout).unwrap();
    assert_eq!(derived[0]["args"][1]["value"], "3", "{derived}");

    // The move revokes the floor alone, so the grants on the views go first.
    sql(format!(
        "REVOKE ALL ON ALL TABLES IN SCHEMA morpholog_views FROM {reader};
         REVOKE ALL ON SCHEMA morpholog_views FROM {reader};"
    ))
    .await;
    let moved = db.new_run(&["roles", "move", "--role-prefix", &second]);
    assert!(moved.status.success(), "{}", stderr(&moved));

    pool.close().await;
    let admin = db.admin.clone();
    db.drop_it().await;
    for role in ["writer", "reader", "executor"] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP ROLE IF EXISTS {first}{role}, {second}{role}"
        )))
        .execute(&admin)
        .await
        .unwrap();
    }
}

/// The release's database with one entry, its cached view in place and the
/// cache filled.
async fn with_a_cached_view(old: &Path, label: &str, file: &Path) -> (Upgrade, PgPool) {
    let path = file.to_str().unwrap();
    let db = Upgrade::new(old, label).await;
    let posted = act(old, &db.url, file, "post", &entry("e1", "5"));
    assert_eq!(posted["status"], "committed", "{posted}");
    let views = run(old, &db.url, &["generate", "views", path]);
    let pool = PgPool::connect(&db.url).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        String::from_utf8(views.stdout).unwrap(),
    ))
    .execute(&pool)
    .await
    .unwrap();
    let refreshed = run(old, &db.url, &["refresh", "derived", path]);
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    (db, pool)
}

/// The stored copies are in a schema of their own, so dropping the ledger
/// leaves them, and a view over them goes on showing the ledger that was.
/// So a reset refuses while they are there and drops nothing, and a fresh
/// `init` refuses beside copies whose ledger is already gone. What the
/// refusal prints clears the way.
#[tokio::test(flavor = "current_thread")]
async fn a_new_ledger_is_never_made_beside_the_old_ones_figures() {
    let Some(old) = common::v0_0_24() else {
        return;
    };
    let file = common::write_fixture("reset", TOTALS);
    let (db, pool) = with_a_cached_view(&old, "reset", &file).await;
    let total = async || {
        sqlx::query_scalar::<_, String>("SELECT amount::text FROM morpholog_views.total")
            .fetch_optional(&pool)
            .await
    };
    let reset = &["init", "--reset", "--i-know-this-deletes-data"][..];
    let removal = "DROP TABLE IF EXISTS morpholog_read.derived_active; \
                   DROP TABLE IF EXISTS morpholog_read.derived_claims; \
                   DROP TABLE IF EXISTS morpholog_read.derived_refreshes; \
                   DROP SCHEMA IF EXISTS morpholog_read;";
    let refused = |args: &[&str], views: &str| {
        let printed = format!("DROP VIEW {views}; {removal}");
        let out = db.new_run(args);
        let said = stderr(&out);
        assert!(!out.status.success(), "{args:?}: {said}");
        assert!(said.contains(&printed), "{args:?}: {said}");
        printed
    };

    refused(
        reset,
        "morpholog_views._morpholog_catalog, morpholog_views.total",
    );
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM morpholog.claims")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kept, 1, "a refused reset drops nothing");

    // Someone drops the ledger alone. The catalogue goes with it, and its
    // figure is still being shown.
    sqlx::raw_sql("DROP SCHEMA morpholog CASCADE")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(total().await.unwrap().as_deref(), Some("5"));
    refused(&["init"], "morpholog_views.total");
    // The schema file on its own is a way to make a ledger too.
    let bare = sqlx::raw_sql(include_str!("../../morpholog-core/sql/schema.sql"))
        .execute(&pool)
        .await
        .expect_err("the schema file refuses as well")
        .to_string();
    assert!(bare.contains("`morpholog_read`"), "{bare}");
    let printed = refused(reset, "morpholog_views.total");
    let made: bool = sqlx::query_scalar("SELECT to_regnamespace('morpholog') IS NOT NULL")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!made, "a refused `init` makes nothing");

    sqlx::raw_sql(sqlx::AssertSqlSafe(printed))
        .execute(&pool)
        .await
        .unwrap();
    assert!(total().await.is_err(), "the old figure is gone");
    let made = db.new_run(&["init"]);
    assert!(made.status.success(), "{}", stderr(&made));
    let again = db.new_run(reset);
    assert!(again.status.success(), "{}", stderr(&again));
    pool.close().await;
    db.drop_it().await;
}

/// Two views can read each other, though neither can then be read. The
/// search for what reads the stored copies still ends. One statement drops
/// views in any order, but a materialised view needs its own, and beside a
/// circle no order of statements is sure: then nothing is printed to run.
#[tokio::test(flavor = "current_thread")]
async fn views_that_read_each_other_are_listed_once() {
    let Some(old) = common::v0_0_24() else {
        return;
    };
    let file = common::write_fixture("cycle", TOTALS);
    let (db, pool) = with_a_cached_view(&old, "cycle", &file).await;
    sqlx::raw_sql(
        "CREATE VIEW public.a AS SELECT account FROM morpholog_views.total;
         CREATE VIEW public.b AS SELECT account FROM public.a;
         CREATE MATERIALIZED VIEW public.m AS
             SELECT account FROM public.a UNION ALL SELECT account FROM public.b
             WITH NO DATA;
         CREATE VIEW public.c AS SELECT account FROM public.m;
         CREATE OR REPLACE VIEW public.a AS
             SELECT t.account FROM morpholog_views.total t JOIN public.b ON b.account = t.account;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let pending = morpholog_postgres::migration_status(&pool)
        .await
        .unwrap()
        .pending;
    let search = || async {
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            morpholog_postgres::views_to_drop_first(&pool, &pending),
        )
        .await
        .expect("the search ends")
    };
    let unsure = search().await.expect_err("no order is sure").to_string();
    for args in [
        &["migrate", "--check"][..],
        &["migrate"][..],
        &["init", "--reset", "--i-know-this-deletes-data"][..],
    ] {
        let out = db.new_run(args);
        assert!(!out.status.success(), "{args:?}");
        for view in ["public.a", "public.b", "public.c", "public.m"] {
            assert!(unsure.contains(view), "{view}: {unsure}");
        }
        assert!(stderr(&out).contains(&unsure), "{args:?}: {}", stderr(&out));
    }
    let recorded: i32 = sqlx::query_scalar("SELECT max(version) FROM morpholog.schema_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(recorded, 41, "nothing was applied or dropped");

    // With the materialised view gone by hand, one statement does the rest.
    sqlx::raw_sql("DROP VIEW public.c; DROP MATERIALIZED VIEW public.m")
        .execute(&pool)
        .await
        .unwrap();
    let statements = search().await.unwrap();
    let [statement] = &statements[..] else {
        panic!("one statement: {statements:?}");
    };
    for view in ["public.a", "public.b", "morpholog_views.total"] {
        assert_eq!(statement.matches(view).count(), 1, "{statement}");
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(statement.clone()))
        .execute(&pool)
        .await
        .expect("it drops them together");
    pool.close().await;
    db.drop_it().await;
}

/// The last migration drops the table the staged migration kept its
/// progress in, and a deployment may watch that table. What reads it is
/// named before the first migration, not after two of them are saved, so
/// the release the database came from can go on writing.
#[tokio::test(flavor = "current_thread")]
async fn what_watches_the_progress_table_is_named_before_anything_is_applied() {
    let Some(old) = common::v0_0_24() else {
        return;
    };
    let file = common::write_fixture("watched", TOTALS);
    let db = Upgrade::new(&old, "watched").await;
    let pool = PgPool::connect(&db.url).await.unwrap();
    let sql = async |sql: &'static str| sqlx::raw_sql(sql).execute(&pool).await.unwrap();
    sql(
        "CREATE VIEW public.upgrade_progress AS SELECT step FROM morpholog.migration_progress;
         CREATE FUNCTION public.steps_done() RETURNS bigint LANGUAGE sql
         BEGIN ATOMIC SELECT count(*) FROM morpholog.migration_progress; END;",
    )
    .await;
    let refused = |names: &str, entry_name: &str| {
        let migrated = db.new_run(&["migrate"]);
        let said = stderr(&migrated);
        let posted = act(&old, &db.url, &file, "post", &entry(entry_name, "1"));
        assert!(!migrated.status.success(), "{said}");
        assert!(
            said.contains("nothing was migrated") && said.contains(names),
            "{said}"
        );
        assert_eq!(posted["status"], "committed", "still v0.0.24's: {posted}");
    };
    let recorded = async || {
        sqlx::query_scalar::<_, i32>("SELECT max(version) FROM morpholog.schema_migrations")
            .fetch_one(&pool)
            .await
            .unwrap()
    };

    let checked = db.new_run(&["migrate", "--check"]);
    let report: Value = serde_json::from_slice(&checked.stdout).unwrap();
    let drop_view = "DROP VIEW public.upgrade_progress;";
    refused(drop_view, "e1");
    assert_eq!(recorded().await, 41);
    assert_eq!(report["drop_first"], json!([drop_view]), "{report}");
    sql(drop_view).await;
    refused("steps_done()", "e2");
    assert_eq!(recorded().await, 41);
    sql("DROP FUNCTION public.steps_done()").await;
    db.migrate();
    assert_eq!(recorded().await, morpholog_postgres::head_version());
    pool.close().await;
    db.drop_it().await;
}

/// Trying the removal takes an exclusive lock, and while it waits for one
/// every later reader waits behind it. So it waits briefly, and gives up
/// with nothing applied.
#[tokio::test(flavor = "current_thread")]
async fn trying_the_removal_does_not_wait_behind_a_long_read() {
    let Some(old) = common::v0_0_24() else {
        return;
    };
    let db = Upgrade::new(&old, "lock").await;
    let pool = PgPool::connect(&db.url).await.unwrap();
    let mut reader = pool.begin().await.unwrap();
    sqlx::raw_sql("SELECT count(*) FROM morpholog_read.derived_claims")
        .execute(&mut *reader)
        .await
        .unwrap();
    let policy = morpholog_postgres::LockPolicy {
        timeout: std::time::Duration::from_millis(50),
        attempts: 2,
        ..Default::default()
    };
    let migrate = || morpholog_postgres::apply_migrations_with(&pool, &policy);
    let waited = tokio::time::timeout(std::time::Duration::from_secs(20), migrate())
        .await
        .expect("it gives up");
    assert!(
        matches!(
            waited,
            Err(morpholog_postgres::PgError::LockNotAcquired { attempts: 2, .. })
        ),
        "{waited:?}"
    );
    let recorded: i32 = sqlx::query_scalar("SELECT max(version) FROM morpholog.schema_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(recorded, 41, "nothing was applied");
    reader.rollback().await.unwrap();
    assert!(migrate().await.unwrap().is_current());
    pool.close().await;
    db.drop_it().await;
}

/// A deployment runs `init --skip-if-exists` and then `migrate` every time
/// it starts. The refusal beside the stored copies is for a ledger about to
/// be dropped or made, so it must not stop one that is already there.
#[tokio::test(flavor = "current_thread")]
async fn a_deployment_that_starts_with_init_still_reaches_migrate() {
    let Some(old) = common::v0_0_24() else {
        return;
    };
    let file = common::write_fixture("starts", TOTALS);
    let (db, pool) = with_a_cached_view(&old, "starts", &file).await;
    let started = db.new_run(&["init", "--skip-if-exists"]);
    assert!(started.status.success(), "{}", stderr(&started));
    let report: Value = serde_json::from_slice(&started.stdout).unwrap();
    assert_eq!(report["status"], "already-initialised");
    let posted = act(&old, &db.url, &file, "post", &entry("e2", "1"));
    assert_eq!(
        posted["status"], "committed",
        "it changed nothing: {posted}"
    );

    let checked = db.new_run(&["migrate", "--check"]);
    let report: Value = serde_json::from_slice(&checked.stdout).unwrap();
    let statements: Vec<String> = serde_json::from_value(report["drop_first"].clone()).unwrap();
    for statement in statements {
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .execute(&pool)
            .await
            .unwrap();
    }
    db.migrate();
    let again = db.new_run(&["init", "--skip-if-exists"]);
    assert!(again.status.success(), "{}", stderr(&again));
    pool.close().await;
    db.drop_it().await;
}
