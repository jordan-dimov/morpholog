//! A record the v0.0.22 release wrote, with claims it held twice: a figure
//! written `1` in one act and `1.0` in another (#995). Its own binary,
//! downloaded and held to its published digest, writes every row here and
//! commits a day its rules forbid. This binary migrates the database, says
//! what it merged, and goes on from there. What the release exported still
//! verifies.
//!
//! Attacker capability, in the last test only: an operator with DML on the
//! claims table, outside Morpholog.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use sqlx::PgPool;

const RELEASE: &str = "v0.0.22";

/// The release's assets, as published: architecture, OS, target triple
/// and the archive's sha256.
const ASSETS: &[(&str, &str, &str, &str)] = &[
    (
        "x86_64",
        "linux",
        "x86_64-unknown-linux-musl",
        "bba64834dc44ecf405bac4772abcea5d936622cad3ca702c8e37f957a9e41566",
    ),
    (
        "aarch64",
        "linux",
        "aarch64-unknown-linux-musl",
        "9baa5ca3e98358527c073c6999c5557ec4dcd531ae6aa1ab159db29ceacd6bd8",
    ),
    (
        "aarch64",
        "macos",
        "aarch64-apple-darwin",
        "ada09981b839f0aaf5b2fef4bcc6b1d1fae12fc16b14a22b3c8a3bf602aed7f6",
    ),
];

const DAYS: &str = "program days
predicate Day(day: Subject, slots: Decimal)
    unique by (day)
predicate Slot(day: Subject, slot: Decimal)
predicate Published(day: Subject)
predicate SlotCount(day: Subject, slots: Decimal)
invariant a_published_day_is_whole:
    (Published(day) and Day(day, slots)) implies sum(1 | Slot(day, _)) = slots
derived SlotCount(day):
    over Day(day, _)
    value slots = sum(1 | Slot(day, _))
transformation declare(day, slots: Decimal):
    admit Day(day, slots)
transformation add(day, slot: Decimal):
    admit Slot(day, slot)
transformation remove(day, slot: Decimal):
    retract Slot(day, slot)
transformation publish(day):
    require declared: Day(day, _)
    admit Published(day)
";

struct Record {
    admin: PgPool,
    name: String,
    url: String,
    old: PathBuf,
    days: common::Fixture,
}

impl Record {
    /// An empty v0.0.22 database. With the release out of reach, none.
    async fn new(label: &str) -> Option<Self> {
        let old = common::release_binary(RELEASE, ASSETS)?;
        let base = morpholog_postgres::with_connection_defaults(&common::database_url());
        let name = format!("morpholog_cli_v0022_{label}_{}", std::process::id());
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
        let record = Self {
            admin,
            name,
            url,
            old,
            days: common::write_fixture("days", DAYS),
        };
        let init = record.old(&["init"]);
        assert!(init.status.success(), "{init:?}");
        Some(record)
    }

    fn run(&self, binary: &Path, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(binary)
            .args(args)
            .env("DATABASE_URL", &self.url)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn morpholog");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn old(&self, args: &[&str]) -> Output {
        self.run(&self.old, args, "")
    }

    fn new_binary(&self, args: &[&str]) -> Output {
        self.run(Path::new(common::bin()), args, "")
    }

    fn days(&self) -> &str {
        self.days.to_str().unwrap()
    }

    /// One act, and its receipt.
    fn act(&self, binary: &Path, act: &str, args: &Value) -> Value {
        let args = args.to_string();
        json(&self.run(
            binary,
            &[
                "propose",
                self.days(),
                act,
                "--actor",
                "desk",
                "--args-named",
                &args,
            ],
            "",
        ))
    }

    /// Acts by the release, each committed on its own; their transitions.
    fn release_commits(&self, acts: &[(&str, Value)]) -> Vec<String> {
        acts.iter()
            .map(|(act, args)| {
                let receipt = self.act(&self.old, act, args);
                assert_eq!(receipt["status"], "committed", "{act} {args}: {receipt}");
                receipt["transition_id"].as_str().unwrap().to_string()
            })
            .collect()
    }

    fn act_now(&self, act: &str, args: &Value) -> Value {
        self.act(Path::new(common::bin()), act, args)
    }

    /// The verifier's replay answer, held to its exit code.
    fn verify(&self) -> Value {
        let output = self.new_binary(&["audit", "verify"]);
        let report = json(&output);
        assert_eq!(
            output.status.success(),
            report["passes"].as_bool().unwrap(),
            "{report}"
        );
        assert_eq!(report["tree"]["status"], "intact", "{report}");
        report["replay"].clone()
    }

    /// The slots a day holds: each figure as stored, and its admitter.
    async fn slots(&self, day: &str) -> Vec<(String, String)> {
        let pool = PgPool::connect(&self.url).await.unwrap();
        let rows = sqlx::query_as(
            "SELECT arguments -> 1 ->> 'value', asserted_in::text FROM morpholog.claims
             WHERE predicate_name = 'Slot' AND arguments -> 0 ->> 'value' = $1
             ORDER BY asserted_in",
        )
        .bind(day)
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        rows
    }

    /// A digest of every row of `table`, its stored columns in full.
    async fn digest(&self, table: &str) -> String {
        let pool = PgPool::connect(&self.url).await.unwrap();
        let digest = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT md5(string_agg(t::text, '|' ORDER BY t::text)) FROM morpholog.{table} t"
        )))
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        digest
    }

    async fn drop(self) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        )))
        .execute(&self.admin)
        .await
        .unwrap();
    }
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "{e}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn slot(day: &str, slot: &str) -> Value {
    json!({"day": day, "slot": slot})
}

fn day(day: &str) -> Value {
    json!({"day": day})
}

/// A finding's two spellings and their admitters, its day first.
fn pairs(respelt: &Value) -> Vec<[String; 5]> {
    let mut found: Vec<[String; 5]> = respelt
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .map(|r| {
            let text = |v: &Value| v.as_str().unwrap().to_string();
            let (first, again) = (&r["first"], &r["again"]);
            [
                text(&first["args"][0]["value"]),
                text(&first["args"][1]["value"]),
                text(&first["asserted_in"]),
                text(&again["args"][1]["value"]),
                text(&again["asserted_in"]),
            ]
        })
        .collect();
    found.sort();
    found
}

fn pair(day: &str, first: (&str, &str), again: (&str, &str)) -> [String; 5] {
    [day, first.0, first.1, again.0, again.1].map(str::to_string)
}

/// The whole upgrade of a record with the fault in each of its forms.
#[tokio::test(flavor = "current_thread")]
async fn a_claim_the_release_held_twice_is_merged_named_and_judged() {
    let Some(db) = Record::new("respelt").await else {
        return;
    };
    // `broken` holds one slot of its two and is published whole.
    let broken = db.release_commits(&[
        ("declare", json!({"day": "broken", "slots": "2"})),
        ("add", slot("broken", "1")),
        ("add", slot("broken", "1.0")),
        ("publish", day("broken")),
    ]);
    // `kept`: held twice, dropped, and held twice again.
    let kept = db.release_commits(&[
        ("add", slot("kept", "1.00")),
        ("add", slot("kept", "1.0")),
        ("remove", slot("kept", "1")),
        ("add", slot("kept", "1.000")),
        ("add", slot("kept", "1")),
    ]);
    // `gone`: held twice, and dropped for good.
    let gone = db.release_commits(&[
        ("add", slot("gone", "2")),
        ("add", slot("gone", "2.0")),
        ("remove", slot("gone", "2")),
    ]);
    // `left`: in one batch the drop takes one spelling and leaves the other.
    let batch = [("add", "1"), ("add", "1.0"), ("remove", "1")]
        .map(|(act, figure)| {
            json!({"transformation": act, "actor": "desk", "args_named": slot("left", figure)})
                .to_string()
        })
        .join("\n");
    let left = json(&db.run(
        &db.old,
        &["transact", db.days(), "--acts", "-"],
        &format!("{batch}\n"),
    ));
    assert_eq!(left["status"], "committed", "{left}");
    let left: Vec<String> = left["acts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|act| act["transition_id"].as_str().unwrap().to_string())
        .collect();
    // `refused`: a whole day of one slot, which the release counts as two.
    let refused = db.release_commits(&[
        ("declare", json!({"day": "refused", "slots": "1"})),
        ("add", slot("refused", "3")),
        ("add", slot("refused", "3.0")),
    ]);
    let count = db.act(&db.old, "publish", &day("refused"));
    assert_eq!(count["rule"], "a_published_day_is_whole", "{count}");

    // What the release keeps and hands out: snapshots, a checkpoint and a
    // pack, with a receipt over it.
    let snapshots = db.old(&["refresh", "snapshots", "--every", "1"]);
    assert!(snapshots.status.success(), "{snapshots:?}");
    let checkpoint = db.old(&["audit", "checkpoint"]);
    assert!(checkpoint.status.success(), "{checkpoint:?}");
    let pack = common::write_fixture("pack", "");
    let exported = db.old(&["audit", "export"]);
    assert!(exported.status.success(), "{exported:?}");
    std::fs::write(&*pack, &exported.stdout).unwrap();
    let pack = pack.to_str().unwrap();
    let receipt = common::write_fixture("receipt", "");
    let stated = db.old(&[
        "audit",
        "receipt",
        "--pack",
        pack,
        "--derived",
        "SlotCount",
        db.days(),
    ]);
    assert!(stated.status.success(), "{stated:?}");
    std::fs::write(&*receipt, &stated.stdout).unwrap();
    let audit = db.digest("audit").await;

    // The check says what the migration will do, and does nothing.
    let merged = vec![
        pair("broken", ("1", &broken[1]), ("1.0", &broken[2])),
        pair("kept", ("1.000", &kept[3]), ("1", &kept[4])),
        pair("refused", ("3", &refused[1]), ("3.0", &refused[2])),
    ];
    let claims = db.digest("claims").await;
    let check = json(&db.new_binary(&["migrate", "--check"]));
    assert_eq!(pairs(&check["respelt"]), merged, "{check}");
    assert_eq!(db.digest("claims").await, claims, "a check changes nothing");

    let migrate = db.new_binary(&["migrate"]);
    assert!(migrate.status.success(), "{migrate:?}");
    assert_eq!(pairs(&json(&migrate)["respelt"]), merged);
    let said = String::from_utf8_lossy(&migrate.stderr);
    assert!(said.contains("morpholog rehearse"), "{said}");
    assert_eq!(db.digest("audit").await, audit, "the log is as it was");
    let held = |figure: &str, by: &str| vec![(figure.to_string(), by.to_string())];
    assert_eq!(db.slots("broken").await, held("1", &broken[1]));
    assert_eq!(db.slots("kept").await, held("1.000", &kept[3]));
    assert_eq!(db.slots("left").await, held("1.0", &left[1]));
    assert_eq!(db.slots("gone").await, []);

    // With no new act, the log and the table agree, and every claim once
    // held twice is named, the dropped ones too.
    let named = vec![
        merged[0].clone(),
        pair("gone", ("2", &gone[0]), ("2.0", &gone[1])),
        pair("kept", ("1.00", &kept[0]), ("1.0", &kept[1])),
        merged[1].clone(),
        pair("left", ("1", &left[0]), ("1.0", &left[1])),
        merged[2].clone(),
    ];
    let replay = db.verify();
    assert_eq!(replay["status"], "respelt", "{replay}");
    assert_eq!(pairs(&replay["respelt"]), named);

    // The release cannot write here any more.
    let late = db.old(&[
        "propose",
        db.days(),
        "add",
        "--actor",
        "desk",
        "--args-named",
        &slot("late", "1").to_string(),
    ]);
    assert!(!late.status.success(), "{late:?}");
    assert_eq!(db.digest("audit").await, audit, "it wrote nothing");

    // A past moment is read as it was, not from the release's snapshot,
    // which says the claim `left` holds is gone.
    let past = json(&db.new_binary(&["inspect", "claims", "--as-of", &left[2]]));
    let left_then: Vec<&Value> = past
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["predicate"] == "Slot" && c["args"][0]["value"] == "left")
        .collect();
    assert_eq!(left_then.len(), 1, "{past}");
    assert_eq!(left_then[0]["args"][1]["value"], "1.0");
    assert_eq!(left_then[0]["asserted_in"], left[1].as_str());

    // `rehearse` names the act the rules would refuse now and the rule the
    // record breaks, from the database and from the release's pack.
    for from in [&[] as &[&str], &["--pack", pack]] {
        let args = [&["rehearse", db.days()], from].concat();
        let report = json(&db.new_binary(&args));
        assert_eq!(report["totals"]["would_reject"], 1, "{report}");
        assert_eq!(
            report["differences"][0]["transition_id"],
            broken[3].as_str()
        );
        let rules = report["final_record"]["broken"].as_array().unwrap();
        assert_eq!(rules.len(), 1, "{report}");
        assert_eq!(rules[0]["rule"], "a_published_day_is_whole");
        assert_eq!(rules[0]["witness"][0]["value"]["value"], "broken");
        assert_eq!(rules[0]["compared"]["left"]["value"], "1");
    }

    // The first act drops a claim by the spelling that was merged away.
    let drop = db.act_now("remove", &slot("kept", "1"));
    assert_eq!(drop["status"], "committed", "{drop}");
    assert_eq!(db.slots("kept").await, []);
    // A day the double count refused is whole. The broken one takes no act
    // that leaves it broken, and the one that mends it.
    let whole = db.act_now("publish", &day("refused"));
    assert_eq!(whole["status"], "committed", "{whole}");
    let worse = db.act_now("remove", &slot("broken", "1.0"));
    assert_eq!(worse["rule"], "a_published_day_is_whole", "{worse}");
    let mended = db.act_now("add", &slot("broken", "2"));
    assert_eq!(mended["status"], "committed", "{mended}");
    let again = db.act_now("add", &slot("broken", "2.0"));
    assert_eq!(again["status"], "committed", "{again}");
    assert_eq!(again["new_claims"], 0, "one claim already held: {again}");
    let replay = db.verify();
    assert_eq!(replay["status"], "respelt", "{replay}");
    assert_eq!(pairs(&replay["respelt"]), named, "nothing new to name");
    let report = json(&db.new_binary(&["rehearse", db.days()]));
    assert_eq!(report["final_record"]["broken"], json!([]), "{report}");

    // What the release handed out verifies as it did.
    let verified = db.new_binary(&["audit", "verify-pack", pack]);
    assert!(verified.status.success(), "{verified:?}");
    let receipt = receipt.to_str().unwrap();
    let checked = json(&db.new_binary(&[
        "audit",
        "verify-receipt",
        "--receipt",
        receipt,
        "--pack",
        pack,
        db.days(),
    ]));
    assert_eq!(
        checked["evaluation"]["status"], "not_re_evaluated",
        "{checked}"
    );

    // An edit outside Morpholog is still evidence of one, beside the claims
    // once held twice.
    let pool = PgPool::connect(&db.url).await.unwrap();
    sqlx::query(
        "UPDATE morpholog.claims SET arguments = jsonb_set(arguments, '{1,value}', '\"9\"')
         WHERE predicate_name = 'Slot' AND arguments -> 0 ->> 'value' = 'left'",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let replay = db.verify();
    assert_eq!(replay["status"], "divergent", "{replay}");
    assert_eq!(replay["only_in_claims_table"][0]["args"][1]["value"], "9");
    assert_eq!(replay["only_in_replay"][0]["args"][1]["value"], "1.0");
    assert_eq!(pairs(&replay["respelt"]), named);
    db.drop().await;
}

/// A table that differs from the log in any other way is refused, and left
/// as it was: merging it would hide that.
#[tokio::test(flavor = "current_thread")]
async fn a_table_the_log_does_not_explain_is_refused_and_left_alone() {
    let Some(db) = Record::new("unexplained").await else {
        return;
    };
    db.release_commits(&[
        ("add", slot("twice", "1")),
        ("add", slot("twice", "1.0")),
        ("add", slot("other", "7")),
    ]);
    let pool = PgPool::connect(&db.url).await.unwrap();
    sqlx::query(
        "UPDATE morpholog.claims SET arguments = jsonb_set(arguments, '{1,value}', '\"8\"')
         WHERE arguments -> 0 ->> 'value' = 'other'",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let (claims, audit) = (db.digest("claims").await, db.digest("audit").await);

    for args in [&["migrate", "--check"] as &[&str], &["migrate"]] {
        let refused = db.new_binary(args);
        assert!(!refused.status.success(), "{refused:?}");
        let why = String::from_utf8_lossy(&refused.stderr);
        assert!(
            why.contains("only the table holds Slot") && why.contains("Nothing was changed"),
            "{why}"
        );
        assert_eq!(db.digest("claims").await, claims, "every row as before");
        assert_eq!(db.digest("audit").await, audit);
    }
    db.drop().await;
}

/// The merge and the new key are one transaction: stopped between them,
/// the claim is still held twice, and the next run starts again.
#[tokio::test(flavor = "current_thread")]
async fn a_migration_stopped_after_the_merge_undoes_it() {
    let Some(db) = Record::new("stopped").await else {
        return;
    };
    db.release_commits(&[("add", slot("twice", "1")), ("add", slot("twice", "1.0"))]);
    let claims = db.digest("claims").await;
    let sql = async |text: &'static str| {
        let pool = PgPool::connect(&db.url).await.unwrap();
        sqlx::raw_sql(text).execute(&pool).await.unwrap();
        pool.close().await;
    };
    // The migration's own function is in its way, which it meets after
    // the merge.
    sql(
        "CREATE FUNCTION morpholog.claim_key_v1(args jsonb) RETURNS bytea
         LANGUAGE sql IMMUTABLE RETURN morpholog.claim_digest(args)",
    )
    .await;
    let stopped = db.new_binary(&["migrate"]);
    assert!(!stopped.status.success(), "{stopped:?}");
    let why = String::from_utf8_lossy(&stopped.stderr);
    assert!(why.contains("claim_key_v1"), "{why}");
    assert_eq!(db.digest("claims").await, claims, "held twice, as before");

    sql("DROP FUNCTION morpholog.claim_key_v1(jsonb)").await;
    let migrated = json(&db.new_binary(&["migrate"]));
    assert_eq!(pairs(&migrated["respelt"]).len(), 1, "{migrated}");
    assert_eq!(db.slots("twice").await.len(), 1);
    db.drop().await;
}
