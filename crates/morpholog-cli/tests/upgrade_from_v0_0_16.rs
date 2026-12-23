//! A database the v0.0.16 release wrote, brought here in two steps. This
//! binary starts from the schema v0.0.17 made, so it refuses the database
//! and names v0.0.24, whose `migrate` gives the audit log its one order.
//! Every binary is the published one, held to its digest, so the history
//! checked at the end crossed that migration for real: the old release's
//! checkpoint and pack still verify, and its rows are as it wrote them.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use sqlx::PgPool;

/// The release's assets, as published: architecture, OS, target triple
/// and the archive's sha256.
const ASSETS: &[(&str, &str, &str, &str)] = &[
    (
        "x86_64",
        "linux",
        "x86_64-unknown-linux-musl",
        "3de51232a96398b9bdf006cc1a8abbe4d95737c49dfee752945f84290a9d9e71",
    ),
    (
        "aarch64",
        "linux",
        "aarch64-unknown-linux-musl",
        "8b061e999a0a32792ffcfd7ef9e81edb1ebe2ce993bc3e1b52344b2b571d56d7",
    ),
    (
        "aarch64",
        "macos",
        "aarch64-apple-darwin",
        "96ed2f2dcd0c8f40ee7709039d70c264bde96cfb078b35d76e6395d8f9737767",
    ),
];

fn releases() -> Option<(PathBuf, PathBuf)> {
    Some((
        common::release_binary("v0.0.16", ASSETS)?,
        common::v0_0_24()?,
    ))
}

const PROGRAMME: &str = "program upgrade
predicate X(k: Subject)
transformation admit_x(k):
    admit X(k)
transformation retract_x(k):
    require X(k)
    retract X(k)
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

fn json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn lines(ndjson: &[u8]) -> Vec<Value> {
    ndjson
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

fn propose(binary: &Path, url: &str, file: &Path, act: &str, k: &str) -> Output {
    let args = format!(r#"[{{"type":"subject","value":"{k}"}}]"#);
    run(
        binary,
        url,
        &[
            "propose",
            file.to_str().unwrap(),
            act,
            "--actor",
            "w",
            "--args",
            &args,
        ],
    )
}

/// A database of this test's own. The roles named are dropped with it.
struct Scratch {
    admin: PgPool,
    name: String,
    url: String,
    roles: Vec<String>,
}

impl Scratch {
    async fn new(label: &str, roles: Vec<String>) -> Self {
        let base = morpholog_postgres::with_connection_defaults(&common::database_url());
        let name = format!("morpholog_cli_v0016_{label}_{}", std::process::id());
        let admin = PgPool::connect(&common::with_database(&base, "postgres"))
            .await
            .unwrap();
        let url = common::with_database(&base, &name);
        let made = Self {
            admin,
            name,
            url,
            roles,
        };
        made.drop_objects().await;
        made.sql(format!("CREATE DATABASE {}", made.name)).await;
        made
    }

    async fn sql(&self, sql: String) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&self.admin)
            .await
            .unwrap();
    }

    async fn drop_objects(&self) {
        self.sql(format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ))
        .await;
        for role in &self.roles {
            self.sql(format!("DROP ROLE IF EXISTS {role}")).await;
        }
    }
}

fn new() -> &'static Path {
    Path::new(common::bin())
}

/// What `migrate --check` of this binary reports. It exits non-zero unless
/// the database is current.
fn check(url: &str) -> (bool, Value) {
    let output = run(new(), url, &["migrate", "--check"]);
    (
        output.status.success(),
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", stderr(&output))),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn a_database_v0_0_16_wrote_upgrades_through_v0_0_24_and_verifies() {
    let Some((old, middle)) = releases() else {
        return;
    };
    let db = Scratch::new("steps", Vec::new()).await;
    let url = db.url.as_str();
    let file = common::write_fixture("upgrade", PROGRAMME);
    let pack = common::write_fixture("pack.ndjson", "");
    let pack_after = common::write_fixture("pack_after.ndjson", "");

    json(&run(&old, url, &["init"]));
    for (act, k) in [("admit_x", "a"), ("admit_x", "b"), ("retract_x", "a")] {
        assert_eq!(
            json(&propose(&old, url, &file, act, k))["status"],
            "committed"
        );
    }
    json(&run(&old, url, &["audit", "checkpoint"]));
    let exported = run(&old, url, &["audit", "export"]);
    assert!(exported.status.success());
    std::fs::write(&*pack, &exported.stdout).unwrap();
    // A view this binary makes them drop, which it can only see once the
    // first step is done.
    let pool = PgPool::connect(url).await.unwrap();
    sqlx::raw_sql("CREATE VIEW public.mine AS SELECT * FROM morpholog_read.derived_claims")
        .execute(&pool)
        .await
        .unwrap();

    // This binary changes nothing and names the release to use.
    let refused = run(new(), url, &["migrate"]);
    let (_, below) = check(url);
    // The old release still works on it: nothing was applied.
    let still_theirs = propose(&old, url, &file, "admit_x", "c");
    let first_step = json(&run(&middle, url, &["migrate"]));
    let (ready_between, between) = check(url);
    let too_soon = run(new(), url, &["migrate"]);
    sqlx::raw_sql("DROP VIEW public.mine;")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let second_step = json(&run(new(), url, &["migrate"]));
    let (ready, _) = check(url);

    let verified = json(&run(new(), url, &["audit", "verify"]));
    let offline = json(&run(
        new(),
        url,
        &["audit", "verify-pack", pack.to_str().unwrap()],
    ));
    let written = json(&propose(new(), url, &file, "admit_x", "d"));
    json(&run(new(), url, &["audit", "checkpoint"]));
    let exported_after = run(new(), url, &["audit", "export"]);
    std::fs::write(&*pack_after, &exported_after.stdout).unwrap();
    let offline_after = json(&run(
        new(),
        url,
        &["audit", "verify-pack", pack_after.to_str().unwrap()],
    ));
    let old_refused = propose(&old, url, &file, "admit_x", "e");
    db.drop_objects().await;

    let said = stderr(&refused);
    assert!(
        !refused.status.success() && said.contains("a v0.0.24 binary"),
        "{said}"
    );
    assert_eq!(below["below_baseline"]["recorded"], 25, "{below}");
    assert_eq!(below["below_baseline"]["upgrade_with"], "0.0.24", "{below}");
    assert!(below["drop_first"].is_null(), "{below}");
    assert_eq!(
        between["drop_first"],
        serde_json::json!(["DROP VIEW public.mine;"]),
        "{between}"
    );
    assert!(!too_soon.status.success(), "the view is still there");
    assert_eq!(json(&still_theirs)["status"], "committed");
    assert_eq!(first_step["recorded_version_after"], 41, "{first_step}");
    assert!(!ready_between, "{between}");
    assert_eq!(between["recorded_version_before"], 41, "{between}");
    assert_eq!(
        second_step["recorded_version_after"],
        morpholog_postgres::head_version(),
        "{second_step}"
    );
    assert!(ready);

    assert_eq!(verified["passes"], true, "{verified}");
    assert_eq!(verified["replay"]["status"], "consistent", "{verified}");
    assert_eq!(verified["replay"]["transitions"], 4, "{verified}");
    assert_eq!(
        verified["tree"]["tree_size"], 3,
        "the old release's checkpoint: {verified}"
    );
    let old_pack = lines(&exported.stdout);
    assert_eq!(
        old_pack[0]["pack_format_version"],
        morpholog_postgres::LEGACY_PACK_FORMAT
    );
    assert_eq!(offline["passes"], true, "the old pack verifies: {offline}");
    assert_eq!(written["status"], "committed");

    // The whole history now: the old rows as they were, then the claims
    // held at the crossing and its record as order 1, then the new write.
    let new_pack = lines(&exported_after.stdout);
    assert_eq!(new_pack[1], old_pack[1], "the old checkpoint is unchanged");
    let rows = &new_pack[3..];
    assert_eq!(&rows[..3], &old_pack[2..], "the old rows are unchanged");
    let placed: Vec<(&str, Option<u64>)> = rows
        .iter()
        .map(|r| {
            (
                r["transformation_name"].as_str().unwrap(),
                r["audit_order"].as_u64(),
            )
        })
        .collect();
    assert_eq!(
        placed,
        [
            ("admit_x", None),
            ("admit_x", None),
            ("retract_x", None),
            ("admit_x", None),
            ("morpholog.baseline", Some(1)),
            ("morpholog.activate", Some(1)),
            ("admit_x", Some(2)),
        ]
    );
    assert_eq!(offline_after["passes"], true, "{offline_after}");
    assert_eq!(offline_after["verdict"]["tree_size"], 7, "{offline_after}");
    let said = stderr(&old_refused);
    assert!(
        !old_refused.status.success() && said.contains("older than the database"),
        "{said}"
    );
}

/// A database `migrate --prepare` left at migration 26 opens under no
/// released binary, so no checkpoint of it can be taken. The one from
/// before is what the finished upgrade is verified against.
#[tokio::test(flavor = "current_thread")]
async fn a_prepared_database_is_finished_by_v0_0_24_and_verifies_against_the_old_checkpoint() {
    let Some((old, middle)) = releases() else {
        return;
    };
    let db = Scratch::new("prepared", Vec::new()).await;
    let url = db.url.as_str();
    let file = common::write_fixture("upgrade", PROGRAMME);
    json(&run(&old, url, &["init"]));
    json(&propose(&old, url, &file, "admit_x", "a"));
    let checkpoint = run(&old, url, &["audit", "checkpoint"]);
    json(&checkpoint);
    let anchor = common::write_fixture("before.json", "");
    std::fs::write(&*anchor, &checkpoint.stdout).unwrap();
    let anchored = ["audit", "verify", "--anchor-file", anchor.to_str().unwrap()];

    json(&run(&middle, url, &["migrate", "--prepare"]));
    let (_, prepared) = check(url);
    let refused: Vec<(bool, String)> = [old.as_path(), &middle, new()]
        .into_iter()
        .flat_map(|binary| {
            [&["audit", "checkpoint"][..], &anchored]
                .map(|args| run(binary, url, args))
                .map(|output| (output.status.success(), stderr(&output)))
        })
        .collect();
    let first_step = json(&run(&middle, url, &["migrate"]));
    let second_step = json(&run(new(), url, &["migrate"]));
    let verified = json(&run(new(), url, &anchored));
    db.drop_objects().await;

    assert_eq!(prepared["below_baseline"]["recorded"], 26, "{prepared}");
    assert_eq!(
        prepared["below_baseline"]["upgrade_with"], "0.0.24",
        "{prepared}"
    );
    assert!(refused.iter().all(|(opened, _)| !opened), "{refused:?}");
    assert_eq!(first_step["recorded_version_after"], 41, "{first_step}");
    assert_eq!(
        second_step["recorded_version_after"],
        morpholog_postgres::head_version(),
        "{second_step}"
    );
    assert_eq!(verified["passes"], true, "{verified}");
}

/// v0.0.16's guide let a deployment that read no cached figures drop the
/// `morpholog_read` schema. With roles of its own, v0.0.24 then fails on
/// its last step, granting on that schema, after saving every migration.
/// This binary's `migrate --check` says how far it got, and its `migrate`
/// does the rest, the grants included.
#[tokio::test(flavor = "current_thread")]
async fn the_first_step_may_fail_on_grants_and_the_second_repairs_them() {
    let Some((old, middle)) = releases() else {
        return;
    };
    let prefix = format!("v16_{}_", std::process::id());
    let roles = vec![format!("{prefix}writer"), format!("{prefix}reader")];
    let db = Scratch::new("grants", roles).await;
    let url = db.url.as_str();
    let file = common::write_fixture("upgrade", PROGRAMME);
    json(&run(
        &old,
        url,
        &["init", "--least-privilege", "--role-prefix", &prefix],
    ));
    json(&propose(&old, url, &file, "admit_x", "a"));
    json(&run(&old, url, &["audit", "checkpoint"]));
    let pool = PgPool::connect(url).await.unwrap();
    sqlx::raw_sql("DROP SCHEMA morpholog_read CASCADE")
        .execute(&pool)
        .await
        .unwrap();

    let first_step = run(&middle, url, &["migrate"]);
    let (ready_between, between) = check(url);
    let second_step = json(&run(new(), url, &["migrate"]));
    let (ready, _) = check(url);
    let verified = json(&run(new(), url, &["audit", "verify"]));
    // A table only this release's step makes, read by both roles.
    let granted: Vec<bool> = sqlx::query_scalar(
        "SELECT has_table_privilege(role, 'morpholog.program_fit', 'SELECT')
           FROM unnest($1) role",
    )
    .bind(&db.roles)
    .fetch_all(&pool)
    .await
    .unwrap();
    let writes: bool =
        sqlx::query_scalar("SELECT has_table_privilege($1, 'morpholog.claims', 'INSERT')")
            .bind(&db.roles[0])
            .fetch_one(&pool)
            .await
            .unwrap();
    pool.close().await;
    db.drop_objects().await;

    let said = stderr(&first_step);
    assert!(
        !first_step.status.success() && said.contains(r#"schema "morpholog_read" does not exist"#),
        "{said}"
    );
    assert!(!ready_between, "{between}");
    assert_eq!(
        between["recorded_version_before"], 41,
        "every migration of v0.0.24 is saved: {between}"
    );
    assert_eq!(
        second_step["recorded_version_after"],
        morpholog_postgres::head_version(),
        "{second_step}"
    );
    assert!(ready);
    assert_eq!(verified["passes"], true, "{verified}");
    assert!(writes);
    assert_eq!(granted, [true, true], "{granted:?}");
}
