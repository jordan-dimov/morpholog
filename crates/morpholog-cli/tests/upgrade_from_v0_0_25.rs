//! A deployment the v0.0.25 release provisioned, upgraded in stages. That
//! release sought a unique key of several fields a field at a time, and
//! this one seeks it whole, through an index the release does not know.
//! The new indexes are built while the release still serves, both serve on
//! what each needs, and the old ones go once the release has. Two
//! programmes share the database; the one a run leaves out keeps the
//! indexes and statistics the release recorded for it.
//!
//! Attacker capability: none.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use sqlx::PgPool;

const RELEASE: &str = "v0.0.25";

/// The release's assets, as published: architecture, OS, target triple
/// and the archive's sha256.
const ASSETS: &[(&str, &str, &str, &str)] = &[
    (
        "x86_64",
        "linux",
        "x86_64-unknown-linux-musl",
        "0056520f74c0773681aabd460b9e151725da989fbaf33cb87f9dca9b4f5216da",
    ),
    (
        "aarch64",
        "linux",
        "aarch64-unknown-linux-musl",
        "fafe4b3d392a9b63c0326269df9aeab0e58d7f9e6d3be3ab6f3d951f30c60e1f",
    ),
    (
        "aarch64",
        "macos",
        "aarch64-apple-darwin",
        "62f99f04c21318569fcfc7a1368faaad9316f8fbcb1e921ecb1159f3e6ab8249",
    ),
];

const DELIVERIES: &str = "program deliveries
predicate Delivery(contract: Subject, day: Date, quantity: Decimal)
    unique by (contract, day)
transformation deliver(contract, day: Date, quantity: Decimal):
    require new_day: not Delivery(contract, day, _)
    admit Delivery(contract, day, quantity)
transformation deliver_again(contract, day: Date, quantity: Decimal):
    admit Delivery(contract, day, quantity)
";

/// The other programme, with a key of two fields of its own.
const PRICES: &str = "program prices
predicate Price(product: Subject, day: Date, price: Decimal)
    unique by (product, day)
transformation set_price(product, day: Date, price: Decimal):
    require new_price: not Price(product, day, _)
    admit Price(product, day, price)
";

/// A database of its own, made and provisioned by the release for both
/// programmes, with a delivery on record.
struct Deployment {
    old: PathBuf,
    admin: PgPool,
    name: String,
    url: String,
    deliveries: common::Fixture,
    prices: common::Fixture,
    /// What the release built, by name.
    built: BTreeMap<String, u32>,
}

impl Deployment {
    /// With the release out of reach, none.
    async fn new(label: &str) -> Option<Self> {
        let old = common::release_binary(RELEASE, ASSETS)?;
        let base = morpholog_postgres::with_connection_defaults(&common::database_url());
        let name = format!("morpholog_cli_v0025_{label}_{}", std::process::id());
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
        let mut deployment = Self {
            old: old.clone(),
            admin,
            url: common::with_database(&base, &name),
            name,
            deliveries: common::write_fixture("deliveries", DELIVERIES),
            prices: common::write_fixture("prices", PRICES),
            built: BTreeMap::new(),
        };
        let init = deployment.run(&old, &["init"]);
        assert!(init.status.success(), "{init:?}");
        let provisioned = json_of(&deployment.provision_with(&old, &[], &deployment.both()));
        assert_eq!(provisioned["applied"], true, "{provisioned}");
        assert_eq!(deployment.deliver(&old, "c1", "2026-04-01"), "committed");
        deployment.built = deployment.objects().await;
        Some(deployment)
    }

    fn run(&self, binary: &Path, args: &[&str]) -> Output {
        Command::new(binary)
            .args(args)
            .env("DATABASE_URL", &self.url)
            .output()
            .expect("spawn morpholog")
    }

    fn provision_with(&self, binary: &Path, flags: &[&str], files: &[&Path]) -> Output {
        let mut args = vec!["provision", "indexes", "--json"];
        args.extend_from_slice(flags);
        args.extend(files.iter().map(|f| f.to_str().unwrap()));
        self.run(binary, &args)
    }

    fn provision(&self, flags: &[&str], files: &[&Path]) -> Output {
        self.provision_with(new(), flags, files)
    }

    fn both(&self) -> [&Path; 2] {
        [&self.deliveries, &self.prices]
    }

    fn deliver_by(&self, binary: &Path, act: &str, contract: &str, day: &str) -> Value {
        json_of(&self.run(
            binary,
            &[
                "propose",
                self.deliveries.to_str().unwrap(),
                act,
                "--actor",
                "clerk",
                "--args-named",
                &json!({"contract": contract, "day": day, "quantity": "5"}).to_string(),
            ],
        ))
    }

    /// How a new day's delivery ends, by its status or the rule refusing it.
    fn deliver(&self, binary: &Path, contract: &str, day: &str) -> String {
        let answer = self.deliver_by(binary, "deliver", contract, day);
        let shown = answer.get("rule").unwrap_or(&answer["status"]);
        shown.as_str().unwrap().to_string()
    }

    /// Morpholog's indexes and statistics on the claims table, by name,
    /// with OIDs: one dropped and rebuilt keeps its name and not its OID.
    async fn objects(&self) -> BTreeMap<String, u32> {
        let pool = PgPool::connect(&self.url).await.unwrap();
        let rows: Vec<(String, sqlx::postgres::types::Oid)> = sqlx::query_as(
            "SELECT c.relname::text, c.oid FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
             WHERE i.indrelid = 'morpholog.claims'::regclass AND c.relname LIKE 'morpholog\\_ci\\_%'
             UNION ALL
             SELECT stxname::text, oid FROM pg_statistic_ext WHERE stxname LIKE 'morpholog\\_cs\\_%'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        rows.into_iter().map(|(name, oid)| (name, oid.0)).collect()
    }

    /// Whether a service started by this binary passes the start check
    /// docs/operating.md gives, run as it is written there: in a plain
    /// shell, and in one where any command of a pipe can fail it.
    fn starts(&self, binary: &Path) -> bool {
        const GUIDE: &str = include_str!("../../../docs/operating.md");
        let (_, after) = GUIDE
            .split_once("### Checking indexes when a service starts")
            .unwrap();
        let (_, after) = after.split_once("```sh\n").unwrap();
        let (command, _) = after.split_once("```").unwrap();
        let command = command
            .replace("morpholog provision", "\"$MORPHOLOG\" provision")
            .replace("a.morph b.morph", "\"$A\" \"$B\"");
        let [plain, pipefail] = [
            ["sh", "-c", &command].as_slice(),
            &["bash", "-o", "pipefail", "-c", &command],
        ]
        .map(|shell| {
            let done = Command::new(shell[0])
                .args(&shell[1..])
                .env("MORPHOLOG", binary)
                .env("A", &*self.deliveries)
                .env("B", &*self.prices)
                .env("DATABASE_URL", &self.url)
                .output()
                .expect("spawn a shell");
            let verdict = String::from_utf8_lossy(&done.stdout);
            assert_eq!(
                verdict.trim(),
                done.status.success().to_string(),
                "{shell:?}: {done:?}"
            );
            done.status.success()
        });
        assert_eq!(plain, pipefail);
        plain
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

fn new() -> &'static Path {
    Path::new(common::bin())
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!("{e}: {}", String::from_utf8_lossy(&output.stderr));
    })
}

/// The names of the entries a report gives this action, indexes and
/// statistics together.
fn named(report: &Value, action: &str) -> BTreeSet<String> {
    ["indexes", "statistics"]
        .iter()
        .flat_map(|field| report[*field].as_array().unwrap())
        .filter(|entry| entry["action"] == action)
        .map(|entry| entry["name"].as_str().unwrap().to_string())
        .collect()
}

/// The sequence docs/operating.md gives, step by step.
#[tokio::test(flavor = "current_thread")]
async fn the_new_indexes_are_built_beside_the_old_and_the_old_go_last() {
    let Some(d) = Deployment::new("staged").await else {
        return;
    };
    let old = d.old.clone();
    assert!(
        !d.provision(&["--check"], &d.both()).status.success(),
        "the new binary needs indexes the release did not build"
    );
    assert!(d.starts(&old) && !d.starts(new()), "before the new indexes");

    // 1. The new binary provisions every programme, without `--prune`,
    // while the release serves.
    let first = d.provision(&[], &d.both());
    assert!(first.status.success(), "{first:?}");
    let first = json_of(&first);
    // 2. Applied, without a conflict. What only the release needs is stale.
    assert_eq!(first["applied"], true, "{first}");
    assert!(named(&first, "conflict").is_empty(), "{first}");
    let (created, stale) = (named(&first, "create"), named(&first, "stale"));
    assert_eq!(
        created.len(),
        3,
        "a key index each, and the statistics they share: {first}"
    );
    assert_eq!(stale, d.built.keys().cloned().collect(), "{first}");
    let between = d.objects().await;
    for (name, oid) in &d.built {
        assert_eq!(between.get(name), Some(oid), "{name} is kept as it was");
    }
    let check = d.provision(&["--check"], &d.both());
    assert!(!check.status.success(), "stale entries fail the check");
    let check = json_of(&check);
    assert_eq!(named(&check, "stale"), stale, "{check}");
    for action in ["create", "repair_invalid", "conflict"] {
        assert!(named(&check, action).is_empty(), "{action}: {check}");
    }
    let by_release = d.provision_with(&old, &["--check"], &d.both());
    assert!(
        !by_release.status.success(),
        "the new indexes are stale to it"
    );
    let by_release = json_of(&by_release);
    for action in ["create", "repair_invalid", "conflict"] {
        assert!(
            named(&by_release, action).is_empty(),
            "{action}: {by_release}"
        );
    }

    assert!(d.starts(&old) && d.starts(new()), "either binary may start");
    // The old index over a key and the new one differ by name alone.
    let over_the_key: Vec<&Value> = check["indexes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|ix| ix["predicate"] == "Price" && ix["positions"] == json!([0, 1]))
        .collect();
    assert_eq!(over_the_key.len(), 2, "{check}");
    assert_ne!(over_the_key[0]["name"], over_the_key[1]["name"]);

    // 3. Both binaries decide alike on the one record, and the release's
    // own acts are what the new one reads.
    assert_eq!(d.deliver(&old, "c1", "2026-04-02"), "committed");
    assert_eq!(d.deliver(new(), "c1", "2026-04-03"), "committed");
    for day in ["2026-04-01", "2026-04-02", "2026-04-03"] {
        for binary in [old.as_path(), new()] {
            assert_eq!(d.deliver(binary, "c1", day), "new_day", "{day}");
        }
    }

    // 4. The release is gone: prune.
    let pruned = d.provision(&["--prune"], &d.both());
    assert!(pruned.status.success(), "{pruned:?}");
    assert_eq!(named(&json_of(&pruned), "stale"), stale);
    let after = d.objects().await;
    assert_eq!(after.keys().cloned().collect::<BTreeSet<_>>(), created);

    // 5. The check is clean, and the record is decided as before, by the
    // release too: indexes decide nothing.
    let check = d.provision(&["--check"], &d.both());
    assert!(check.status.success(), "{check:?}");
    assert!(d.starts(new()) && !d.starts(&old), "its indexes are gone");
    assert_eq!(d.deliver(new(), "c1", "2026-04-02"), "new_day");
    assert_eq!(d.deliver(&old, "c1", "2026-04-02"), "new_day");
    assert_eq!(d.deliver(new(), "c2", "2026-04-02"), "committed");
    let twice = json_of(&d.run(
        new(),
        &[
            "propose",
            d.deliveries.to_str().unwrap(),
            "deliver_again",
            "--actor",
            "clerk",
            "--args-named",
            &json!({"contract": "c2", "day": "2026-04-02", "quantity": "7"}).to_string(),
        ],
    ));
    assert_eq!(twice["rule"], "delivery_unique_by_contract_day", "{twice}");
    d.drop().await;
}

/// A run that names one programme of the two. The index the release
/// recorded for the other stays through the prune, and goes only when the
/// new binary provisions that programme too.
#[tokio::test(flavor = "current_thread")]
async fn a_programme_left_out_keeps_the_index_the_release_recorded_for_it() {
    let Some(d) = Deployment::new("shared").await else {
        return;
    };
    let deliveries: &Path = &d.deliveries;
    let pruned = json_of(&d.provision(&["--prune"], &[deliveries]));
    assert_eq!(pruned["applied"], true, "{pruned}");
    let after = d.objects().await;
    let theirs: BTreeSet<&String> = d
        .built
        .keys()
        .filter(|name| name.contains("_price_"))
        .collect();
    assert!(!theirs.is_empty());
    for name in &theirs {
        assert_eq!(after.get(*name), d.built.get(*name), "{name}");
    }
    let stale = named(&pruned, "stale");
    assert!(
        stale
            .iter()
            .any(|name| name.starts_with("morpholog_ci_delivery_")),
        "{stale:?}"
    );

    // The release prunes for its own programme: the new binary's indexes
    // are recorded as needed, and it does not know the statistics as its.
    let prices: &Path = &d.prices;
    let by_release = d.provision_with(&d.old, &["--prune"], &[prices]);
    assert!(by_release.status.success(), "{by_release:?}");
    let kept = d.objects().await;
    for name in named(&pruned, "create") {
        assert_eq!(kept.get(&name), after.get(&name), "{name}");
    }

    let both = json_of(&d.provision(&["--prune"], &d.both()));
    let last = d.objects().await;
    assert!(
        theirs.iter().all(|name| !last.contains_key(*name)),
        "{both}: {last:?}"
    );
    assert!(d.provision(&["--check"], &d.both()).status.success());
    d.drop().await;
}
