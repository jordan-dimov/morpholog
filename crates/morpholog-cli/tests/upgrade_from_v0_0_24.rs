//! A database the v0.0.24 release wrote, upgraded under sessions of that
//! release that keep running. Its rules read claims by position and it did
//! not look at field names, so a file with two fields exchanged paid a
//! request its director only asked for. After the migration the session on
//! the rules in force goes on; the one on the exchanged file commits
//! nothing more, and neither does this release with that file.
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
use std::path::Path;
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

#[tokio::test(flavor = "current_thread")]
async fn a_running_release_keeps_its_rules_and_cannot_commit_the_wrong_ones() {
    let Some(old) = common::release_binary(RELEASE, ASSETS) else {
        return;
    };
    let new = Path::new(common::bin());
    let base = morpholog_postgres::with_connection_defaults(&common::database_url());
    let name = format!("morpholog_cli_v0024_{}", std::process::id());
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
    let in_force = common::write_fixture("in_force", IN_FORCE);
    let exchanged = common::write_fixture("exchanged", EXCHANGED);
    let (file, wrong) = (in_force.to_str().unwrap(), exchanged.to_str().unwrap());
    let init = run(&old, &url, &["init"]);
    assert!(init.status.success(), "{}", stderr(&init));

    // Under the release alone: the director asked, the clerk approved, and
    // the exchanged file pays.
    let mut right = Session::open(&old, &url, &in_force);
    let mut swapped = Session::open(&old, &url, &exchanged);
    let asked = |request: &str| json!({"request": request, "requested_by": "director"});
    for request in ["r1", "r2"] {
        assert_eq!(right.act("approve", asked(request))["status"], "committed");
    }
    let pay = |request: &str| json!({ "request": request });
    assert_eq!(right.act("pay", pay("r1"))["status"], "rejected");
    assert_eq!(swapped.act("pay", pay("r1"))["status"], "committed");
    assert_eq!(right.act("approve", asked("r3"))["status"], "committed");

    let migrated = run(new, &url, &["migrate"]);
    assert!(migrated.status.success(), "{}", stderr(&migrated));

    // The release's own processes, still running.
    assert_eq!(right.act("approve", asked("r4"))["status"], "committed");
    let refused = swapped.act("pay", pay("r2"));
    let pool = PgPool::connect(&url).await.unwrap();
    let paid = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM morpholog.claims WHERE predicate_name = 'Paid'")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let paid_by_the_release = paid().await;

    // This release, before anyone says what the fields are: only the rules
    // in force may.
    let before_baseline = act(new, &url, &exchanged, "pay", &pay("r2"));
    let checked = run(new, &url, &["check", wrong, "--database-url", &url]);
    let baseline_wrong = run(new, &url, &["provision", "baseline", wrong]);
    let edited = common::write_fixture(
        "edited",
        &IN_FORCE.replace("approved_by_the_director:", "the_director_approved:"),
    );
    let baseline_unknown = run(
        new,
        &url,
        &["provision", "baseline", edited.to_str().unwrap()],
    );
    let baseline = run(new, &url, &["provision", "baseline", file]);
    // And after it.
    let after_baseline = act(new, &url, &exchanged, "pay", &pay("r2"));
    let declared_wrong = run(
        new,
        &url,
        &["provision", "baseline", wrong, "--declare", "we think so"],
    );
    let checked_after = run(new, &url, &["check", file, "--database-url", &url]);
    let edited_rules = act(new, &url, &edited, "approve", &asked("r5"));
    let verified = run(new, &url, &["audit", "verify"]);
    let still = swapped.act("pay", pay("r3"));
    let paid_at_the_end = paid().await;
    drop((right, swapped));
    pool.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
    )))
    .execute(&admin)
    .await
    .unwrap();

    for answer in [&refused, &still] {
        // Not `outcome_unknown`: the caller learns that nothing was written.
        assert_eq!(answer["code"], "not_committed", "{answer}");
        assert!(
            answer["error"]
                .as_str()
                .unwrap()
                .contains("has not been checked against the claims"),
            "{answer}"
        );
    }
    assert_eq!((paid_by_the_release, paid_at_the_end), (1, 1));
    assert_eq!(
        before_baseline["code"], "not_committed",
        "{before_baseline}"
    );
    assert!(
        before_baseline["error"]
            .as_str()
            .unwrap()
            .contains("provision baseline"),
        "{before_baseline}"
    );
    assert!(!checked.status.success() && stderr(&checked).contains("provision baseline"));
    assert!(
        !baseline_wrong.status.success()
            && stderr(&baseline_wrong).contains("the rules in force here before"),
        "{}",
        stderr(&baseline_wrong)
    );
    assert!(
        !baseline_unknown.status.success()
            && stderr(&baseline_unknown).contains("never committed here"),
        "{}",
        stderr(&baseline_unknown)
    );
    assert!(baseline.status.success(), "{}", stderr(&baseline));
    let said = String::from_utf8_lossy(&baseline.stdout).into_owned();
    assert!(
        said.contains("`Paid` also holds claims admitted under sha256:")
            && !said.contains("`Approval`"),
        "{said}"
    );
    for answer in [
        after_baseline["error"].as_str().unwrap(),
        &stderr(&declared_wrong),
    ] {
        assert!(
            answer.contains(
                "field `requested_by` of predicate `Approval` is declared at position 2, but the \
                 stored claims hold it at position 3"
            ),
            "{answer}"
        );
    }
    assert!(!declared_wrong.status.success());
    assert!(checked_after.status.success(), "{}", stderr(&checked_after));
    assert_eq!(edited_rules["status"], "committed", "{edited_rules}");
    assert!(verified.status.success(), "{}", stderr(&verified));
}
