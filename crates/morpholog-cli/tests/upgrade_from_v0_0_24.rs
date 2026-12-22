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

const RELEASE: &str = "v0.0.24";

/// The release's assets, as published: architecture, OS, target triple
/// and the archive's sha256.
const ASSETS: &[(&str, &str, &str, &str)] = &[
    (
        "x86_64",
        "linux",
        "x86_64-unknown-linux-musl",
        "385bb37ff10550830d7d859478ccd762961848e0fbed2df401e234d1db947568",
    ),
    (
        "aarch64",
        "linux",
        "aarch64-unknown-linux-musl",
        "50bfd37e6ef51fcea37e04b7661529e4b0d0c7d893106037b821a8d354ee492a",
    ),
    (
        "aarch64",
        "macos",
        "aarch64-apple-darwin",
        "9aabfdde620accffc36ac4cfe492d18acfe87d8dc02c7406cce01560772d469c",
    ),
];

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
        let init = run(old, &url, &["init"]);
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

const NOT_CHECKED: &str = "has not been checked against the claims";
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

    // The release's processes still run. Nobody has been checked yet.
    refused_for(&wrong_session.act("pay", pay("r2")), NOT_CHECKED);
    refused_for(&right_session.act("approve", asked("r4")), NOT_CHECKED);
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

    // The owner says which one is right, and it alone goes on, the process
    // of the old release included.
    let reason = ["--declare", "the exchanged file was a mistake"];
    let declared = db.new_run(&[&["provision", "baseline", right_file], &reason[..]].concat());
    assert!(declared.status.success(), "{}", stderr(&declared));
    assert!(
        stderr(&declared).contains("warning: taken on your word"),
        "the other file admitted claims too, and it was not shown: {}",
        stderr(&declared)
    );
    refused_for(&right_session.act("approve", asked("r4")), NOT_CHECKED);
    let approved = db.new_act(&right, "approve", &asked("r4"));
    assert_eq!(approved["status"], "committed", "{approved}");
    let approved = right_session.act("approve", asked("r5"));
    assert_eq!(approved["status"], "committed", "{approved}");
    refused_for(&wrong_session.act("pay", pay("r2")), NOT_CHECKED);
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
    let Some(old) = common::release_binary(RELEASE, ASSETS) else {
        return;
    };
    the_exchanged_file_pays_nothing_more(&old, true).await;
    the_exchanged_file_pays_nothing_more(&old, false).await;
}

/// A database that only ever had one programme needs nothing: its own
/// record proves what the fields are.
#[tokio::test(flavor = "current_thread")]
async fn a_database_with_one_programme_upgrades_without_a_word() {
    let Some(old) = common::release_binary(RELEASE, ASSETS) else {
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
    let approved = session.act("approve", asked("r4"));
    assert_eq!(approved["status"], "committed", "{approved}");
    drop(session);
    db.drop_it().await;
}
