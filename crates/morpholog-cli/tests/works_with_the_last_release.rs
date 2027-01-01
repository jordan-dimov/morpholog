//! What the last release left behind, under this build, and the way back:
//! its generated client, its programmes, its database, and its own binary,
//! on its own database with this build's client and on one this build has
//! migrated.
//!
//! Before 0.1.0 a release may break one of these. The break is then
//! written into the test that found it, and into the release notes.
//!
//! Attacker capability: none.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlx::PgPool;

const RELEASE: &str = "v0.0.26";

/// The commit the release was made from. Git holds a commit to its id, so
/// its programmes are the ones that were shipped.
const COMMIT: &str = "63dbb2b7eb26afdbd554e0d82fdd92278c348919";

/// The ledger, in the release's `examples/`.
const LEDGER: &str = "03_double_entry_ledger/ledger.morph";

/// The release's assets, as published: architecture, OS, target triple
/// and the archive's sha256.
const ASSETS: &[(&str, &str, &str, &str)] = &[
    (
        "x86_64",
        "linux",
        "x86_64-unknown-linux-musl",
        "bdbff72e571d9101abbc387b67640af0e5cb92727f98b78040021faaf8e529ce",
    ),
    (
        "aarch64",
        "linux",
        "aarch64-unknown-linux-musl",
        "ff04e55d91784e79782ec332aa2790a0698a0740e32029623a74ffbcd9e3247c",
    ),
    (
        "aarch64",
        "macos",
        "aarch64-apple-darwin",
        "d8f96c8daa4f9fb917d23c6d6d19c85c6da4ae6415742f257c02f896a631e7d0",
    ),
];

/// The application's side, on a client one of the two generated: one call
/// at a time, through a session and through `serve`. Each way commits an
/// entry, is refused the same entry by a gate and an unbalanced one by a
/// rule, and reads the first back.
const APPLICATION: &str = r#"
import sys
from datetime import date
from decimal import Decimal

sys.path.insert(0, sys.argv[1])
from morpholog_client import connect_service, envelopes, models, open_client, open_session

file, url, binary, socket = sys.argv[2:]

def use(client, entry):
    request = models.PostSimpleEntryRequest(
        entry_id=entry,
        posting_date=date(2026, 5, 4),
        debit_account="cash",
        credit_account="sales",
        amount=Decimal("12.50"),
    )
    first = client.submit(request, "clerk")
    assert isinstance(first, envelopes.Committed), first
    again = client.submit(request, "clerk")
    assert isinstance(again, envelopes.Rejected), again
    assert again.rule == "entry_id_unused", again
    uneven = models.PostSplitEntryRequest(
        entry_id=entry + "_uneven",
        posting_date=date(2026, 5, 4),
        debit_account="cash",
        debit_amount=Decimal("90"),
        credit_a_account="sales",
        credit_a_amount=Decimal("80"),
        credit_b_account="tax",
        credit_b_amount=Decimal("20"),
    )
    broken = client.submit(uneven, "clerk")
    assert isinstance(broken, envelopes.Rejected), broken
    assert broken.rule == "balanced_posted_entry", broken
    assert broken.compared is not None, broken
    [row] = client.claims_named("JournalEntry", where={"entry_id": entry})
    assert models.JournalEntryClaim.from_named(row.args).period == date(2026, 5, 1), row

use(open_client(file, url, binary=binary), "one_call")
with open_session(file, url, binary=binary) as session:
    use(session, "session")
with connect_service(socket) as service:
    use(service, "service")
print("used three ways")
"#;

fn new() -> &'static Path {
    Path::new(common::bin())
}

/// The release's binary and its `examples/`, each fetched once. With the
/// release out of reach, none.
fn release() -> Option<(PathBuf, PathBuf)> {
    static EXAMPLES: OnceLock<Option<PathBuf>> = OnceLock::new();
    let binary = common::release_binary(RELEASE, ASSETS)?;
    let examples = EXAMPLES.get_or_init(fetch_examples).clone()?;
    Some((binary, examples))
}

fn fetch_examples() -> Option<PathBuf> {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let kept = tmp.join(format!("examples-{COMMIT}"));
    // A file, not the folder: the cache CI restores has folders emptied.
    if !kept.join(LEDGER).exists() {
        let own = tempfile::TempDir::new_in(tmp).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(own.path())
                .args(args)
                .status()
                .expect("spawn git")
                .success()
        };
        assert!(git(&["init", "-q"]));
        let url = "https://github.com/jordan-dimov/morpholog";
        if !git(&["fetch", "-q", "--depth", "1", url, COMMIT]) {
            assert!(std::env::var_os("CI").is_none(), "fetch {COMMIT}");
            eprintln!("skipped: could not fetch {COMMIT}");
            return None;
        }
        assert!(git(&["checkout", "-q", COMMIT, "--", "examples"]));
        if kept.exists() {
            std::fs::remove_dir_all(&kept).unwrap();
        }
        std::fs::rename(own.path().join("examples"), &kept).unwrap();
    }
    Some(kept)
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)))
}

/// Standard output of a command that must succeed.
fn text_of(output: &Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// A database of its own that the release made and provisioned for the
/// ledger, with its views in place.
struct Deployment {
    old: PathBuf,
    ledger: PathBuf,
    admin: PgPool,
    name: String,
    url: String,
}

impl Deployment {
    /// With the release out of reach, none.
    async fn new(label: &str) -> Option<Self> {
        let (old, examples) = release()?;
        let base = common::database_url();
        let name = format!("morpholog_cli_last_{label}_{}", std::process::id());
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
        let deployment = Self {
            old: old.clone(),
            ledger: examples.join(LEDGER),
            admin,
            name,
            url,
        };
        text_of(&deployment.run(&old, &["init"]));
        text_of(&deployment.on_ledger(&old, &["provision", "indexes"]));
        let views = text_of(&deployment.on_ledger(&old, &["generate", "views"]));
        let pool = PgPool::connect(&deployment.url).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(views))
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        Some(deployment)
    }

    fn run(&self, binary: &Path, args: &[&str]) -> Output {
        Command::new(binary)
            .args(args)
            .env("DATABASE_URL", &self.url)
            .output()
            .expect("spawn morpholog")
    }

    fn on_ledger(&self, binary: &Path, args: &[&str]) -> Output {
        let mut args = args.to_vec();
        args.push(self.ledger.to_str().unwrap());
        self.run(binary, &args)
    }

    fn act(&self, binary: &Path, name: &str, args: &Value) -> Value {
        json_of(&self.run(
            binary,
            &[
                "propose",
                self.ledger.to_str().unwrap(),
                name,
                "--actor",
                "clerk",
                "--args-named",
                &args.to_string(),
            ],
        ))
    }

    fn commits(&self, binary: &Path, name: &str, args: &Value) {
        let answer = self.act(binary, name, args);
        assert_eq!(answer["status"], "committed", "{name}: {answer}");
    }

    fn migrates(&self) {
        text_of(&self.run(new(), &["migrate"]));
    }

    /// Every claim of the ledger's predicates, as this binary lists them.
    fn claims(&self, binary: &Path) -> Vec<String> {
        ["JournalEntry", "JournalLine", "PeriodClosed"]
            .iter()
            .map(|predicate| {
                text_of(&self.run(binary, &["inspect", "claims", "--predicate", predicate]))
            })
            .collect()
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

fn entry(id: &str, day: &str) -> Value {
    json!({
        "entry_id": id, "posting_date": day,
        "debit_account": "cash", "credit_account": "sales", "amount": "100",
    })
}

/// An entry in three lines, whose credits come to 100.
fn split(id: &str, debit: &str) -> Value {
    json!({
        "entry_id": id, "posting_date": "2026-05-06",
        "debit_account": "cash", "debit_amount": debit,
        "credit_a_account": "sales", "credit_a_amount": "80",
        "credit_b_account": "tax", "credit_b_amount": "20",
    })
}

/// A service of this build, killed when dropped.
struct Served(std::process::Child);

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn serve(binary: &Path, ledger: &Path, url: &str, socket: &Path) -> Served {
    let hash = json_of(
        &Command::new(binary)
            .arg("hash")
            .arg(ledger)
            .output()
            .unwrap(),
    );
    let uid = std::fs::metadata(socket.parent().unwrap()).unwrap().uid();
    let login = common::session_user(url).await;
    let mut served = Served(
        Command::new(binary)
            .arg("serve")
            .arg(ledger)
            .args(["--expect-hash", hash["hash"].as_str().unwrap()])
            .arg("--socket")
            .arg(socket)
            .args(["--presenter", &format!("{uid}={login}")])
            .args(["--grant", &format!("{uid}=claims")])
            .args(["--database-url", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !socket.exists() {
        assert_eq!(served.0.try_wait().unwrap(), None, "serve stopped");
        assert!(Instant::now() < deadline, "serve did not listen in time");
        std::thread::sleep(Duration::from_millis(20));
    }
    served
}

/// Whether a client `made_by` one version is to accept the binary of
/// another: from 0.1.0, any patch of its minor release.
fn accepts(made_by: &str, binary: &str) -> bool {
    let series = |version: &str| version.rsplit_once('.').map(|(s, _)| s.to_string());
    made_by == binary || (series(made_by) == series(binary) && !made_by.starts_with("0.0."))
}

/// An application on the client `maker` generates, and `binary` under it,
/// each with its version. Where the client is to refuse the version, it must
/// say so, and the rest is tried with that one line changed.
async fn an_application_runs(d: &Deployment, maker: (&Path, &str), binary: (&Path, &str)) {
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let out = dir.path().to_str().unwrap();
    text_of(&d.on_ledger(maker.0, &["generate", "python-client", "--out", out]));
    let socket = dir.path().join("serve.sock");
    let _served = serve(binary.0, &d.ledger, &d.url, &socket).await;
    let application = || {
        Command::new("python3")
            .args(["-I", "-B", "-c", APPLICATION, out])
            .arg(&d.ledger)
            .arg(&d.url)
            .arg(binary.0)
            .arg(&socket)
            .output()
            .expect("python3 runs the application")
    };

    let (made_by, used) = (maker.1, binary.1);
    if !accepts(made_by, used) {
        let refused = application();
        let why = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(
            !refused.status.success() && why.contains(made_by) && why.contains(used),
            "{why}"
        );
        let package = dir.path().join("morpholog_client/__init__.py");
        let source = std::fs::read_to_string(&package).unwrap();
        let (stamp, moved) = (
            format!("MORPHOLOG_VERSION = \"{made_by}\""),
            format!("MORPHOLOG_VERSION = \"{used}\""),
        );
        assert_eq!(source.matches(&stamp).count(), 1);
        std::fs::write(&package, source.replace(&stamp, &moved)).unwrap();
    }
    assert_eq!(text_of(&application()).trim(), "used three ways");
}

const THIS: &str = env!("CARGO_PKG_VERSION");

#[tokio::test(flavor = "current_thread")]
async fn an_application_keeps_the_client_the_release_generated() {
    let Some(d) = Deployment::new("client").await else {
        return;
    };
    d.migrates();
    an_application_runs(&d, (&d.old, &RELEASE[1..]), (new(), THIS)).await;
    d.drop_it().await;
}

/// Going back: the application has this build's client, and the release's
/// binary is put under it again.
#[tokio::test(flavor = "current_thread")]
async fn an_application_keeps_this_builds_client_when_the_binary_goes_back() {
    let Some(d) = Deployment::new("goes_back").await else {
        return;
    };
    an_application_runs(&d, (new(), THIS), (&d.old, &RELEASE[1..])).await;
    d.drop_it().await;
}

#[test]
fn the_releases_programmes_are_accepted_with_the_same_hashes() {
    let Some((old, examples)) = release() else {
        return;
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(examples)
        .unwrap()
        .filter_map(|entry| std::fs::read_dir(entry.unwrap().path()).ok())
        .flatten()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "morph"))
        .collect();
    files.sort();
    assert!(!files.is_empty());
    for file in &files {
        let shown = file.display();
        let told = |binary: &Path, args: &[&str]| {
            Command::new(binary).args(args).arg(file).output().unwrap()
        };
        text_of(&told(&old, &["check"]));
        text_of(&told(new(), &["check"]));
        let strict = [old.as_path(), new()].map(|b| told(b, &["check", "--strict"]));
        assert_eq!(
            strict[0].status.success(),
            strict[1].status.success(),
            "{shown}: {}",
            String::from_utf8_lossy(&strict[1].stderr)
        );
        let [was, is] = [old.as_path(), new()].map(|b| json_of(&told(b, &["hash"])));
        assert_eq!(was["hash"], is["hash"], "{shown}");
    }
}

/// The fields of the release's answer that this build gives otherwise, or
/// not at all. A new field is no difference. Left out: the transition's
/// fresh id, and `reason`, whose wording may change.
fn changed(was: &Value, is: &Value) -> Vec<String> {
    let was = was.as_object().expect("an answer is an object");
    was.iter()
        .filter(|(field, _)| !["transition_id", "reason"].contains(&field.as_str()))
        .filter(|(field, value)| is.get(field.as_str()) != Some(value))
        .map(|(field, _)| field.clone())
        .collect()
}

#[test]
fn a_changed_effect_is_noticed() {
    let was = json!({
        "status": "committed", "transition_id": "1",
        "asserted_claims": [{"predicate": "P", "args": [1]}],
        "retracted_claims": [{"predicate": "P", "args": [0]}],
        "emitted_intents": [{"name": "I", "args": [1]}],
    });
    let with = |field: &str, value: Value| {
        let mut is = was.clone();
        is[field] = value;
        changed(&was, &is)
    };
    assert!(with("transition_id", json!("2")).is_empty());
    assert!(with("a_new_field", json!(1)).is_empty());
    let claim = json!([{"predicate": "P", "args": [2]}]);
    assert_eq!(with("asserted_claims", claim), ["asserted_claims"]);
    for field in ["retracted_claims", "emitted_intents"] {
        assert_eq!(with(field, json!([])), [field]);
        let mut is = was.clone();
        is.as_object_mut().unwrap().remove(field);
        assert_eq!(changed(&was, &is), [field], "left out");
    }
}

/// The same acts on two databases, one binary each.
#[tokio::test(flavor = "current_thread")]
async fn the_same_acts_are_decided_alike() {
    let (Some(was), Some(is)) = (Deployment::new("was").await, Deployment::new("is").await) else {
        return;
    };
    is.migrates();
    let restated = json!({
        "new_entry_id": "e4", "prior_entry_id": "e1", "posting_date": "2026-06-02",
        "debit_account": "cash", "credit_account": "sales", "amount": "90",
    });
    let mut decided = Vec::new();
    for (name, args) in [
        ("post_simple_entry", entry("e1", "2026-05-04")),
        ("post_simple_entry", entry("e1", "2026-05-04")),
        ("post_split_entry", split("e2", "100")),
        ("post_split_entry", split("e3", "90")),
        ("close_period", json!({"period": "2026-05-01"})),
        ("post_simple_entry", entry("e5", "2026-05-07")),
        ("restate_entry", restated.clone()),
        ("restate_entry", restated),
    ] {
        let (was, is) = (was.act(&was.old, name, &args), is.act(new(), name, &args));
        let differs = changed(&was, &is);
        assert!(
            differs.is_empty(),
            "{name} {args}: {differs:?}\n{was}\n{is}"
        );
        let what = is["rule"].as_str().unwrap_or("committed");
        decided.push(what.to_string());
    }
    assert_eq!(
        decided,
        [
            "committed",
            "entry_id_unused",
            "committed",
            "balanced_posted_entry",
            "committed",
            "period_is_open",
            "committed",
            "new_entry_id_unused",
        ]
    );
    was.drop_it().await;
    is.drop_it().await;
}

/// A break: the release's database needs `migrate`, which puts the claims
/// table in parts. Its indexes and its views need nothing more.
#[tokio::test(flavor = "current_thread")]
async fn the_releases_database_needs_one_step() {
    let Some(d) = Deployment::new("database").await else {
        return;
    };
    d.commits(&d.old, "post_simple_entry", &entry("theirs", "2026-05-04"));
    let schema = json_of(&d.run(new(), &["migrate", "--check"]));
    assert_eq!(
        schema["pending"],
        json!([{"version": 46, "name": "claims_in_parts"}]),
        "{schema}"
    );
    d.migrates();
    text_of(&d.on_ledger(new(), &["provision", "indexes", "--check"]));

    d.commits(new(), "post_simple_entry", &entry("ours", "2026-05-05"));
    let pool = PgPool::connect(&d.url).await.unwrap();
    let seen: Vec<String> =
        sqlx::query_scalar("SELECT entry_id::text FROM morpholog_views.journal_entry ORDER BY 1")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    assert_eq!(seen, ["ours", "theirs"], "through the release's own view");
    d.drop_it().await;
}

/// A break: once this build has migrated the database, the release no
/// longer opens it, so the way back is the backup. It says so, and writes
/// nothing.
#[tokio::test(flavor = "current_thread")]
async fn the_release_refuses_a_database_this_build_has_migrated() {
    let Some(d) = Deployment::new("back").await else {
        return;
    };
    let old = d.old.clone();
    d.commits(&old, "post_simple_entry", &entry("theirs", "2026-05-04"));
    d.migrates();
    let held = d.claims(new());
    let refused = d.act(&old, "post_simple_entry", &entry("after", "2026-05-06"));
    assert_eq!(refused["status"], "error", "{refused}");
    assert!(
        refused["error"].as_str().unwrap().contains("46"),
        "{refused}"
    );
    assert!(!d.run(&old, &["audit", "verify"]).status.success());
    assert_eq!(d.claims(new()), held);
    d.drop_it().await;
}

const NOTES: &str = "program notes
predicate Note(n: Subject)
transformation note(n):
    admit Note(n)
transformation strike(n):
    bind held: Note(n)
    retract Note(n)
transformation tell(n):
    require held: Note(n)
    emit Told(n)
intent Told(n: Subject)
";

/// A process of the release that nobody stopped. It can save no claim, and
/// the attempt leaves nothing behind. It can still take a claim away and
/// ask for a delivery, so an upgrade has to stop it.
#[tokio::test]
async fn a_process_of_the_release_left_running_saves_no_claim() {
    let Some(d) = Deployment::new("running").await else {
        return;
    };
    let file = common::write_fixture("notes", NOTES);
    let mut left = common::Session::open(&d.old, &d.url, &file);
    for n in ["a", "b"] {
        assert_eq!(left.act("note", json!({"n": n}))["status"], "committed");
    }
    d.migrates();
    let pool = PgPool::connect(&d.url).await.unwrap();
    let recorded = async || {
        sqlx::query_scalar::<_, String>(
            "SELECT concat_ws(' ', (SELECT count(*) FROM morpholog.claims),
                                   (SELECT count(*) FROM morpholog.audit),
                                   (SELECT count(*) FROM morpholog.outbox))",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let before = recorded().await;
    let refused = left.act("note", json!({"n": "c"}));
    assert!(refused.to_string().contains("ON CONFLICT"), "{refused}");
    assert_eq!(recorded().await, before);
    for act in ["tell", "strike"] {
        let done = left.act(act, json!({"n": "a"}));
        assert_eq!(done["status"], "committed", "{act}: {done}");
    }
    drop(left);
    pool.close().await;
    d.drop_it().await;
}
