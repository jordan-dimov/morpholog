//! Declared rows at the binary: `--args-named` takes a list of objects.
//! The caller modelled sends a document of rows over JSON and has got one
//! of them wrong. It is told which row and which field, before any
//! database work, and what it sends right is what the tagged codec sends.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use common::{database_url, repo_root, reset_db};
use serde_json::{Value, json};
use std::process::Command;

const DAY: &str = "2026-10-25";

fn run(transformation: &str, args: &[&str]) -> (i32, Value) {
    let file = repo_root().join("examples/28_published_prices/published_prices.morph");
    let output = Command::new(common::bin())
        .args(["propose", "--database-url", &database_url()])
        .args(["--actor", "press"])
        .arg(file)
        .arg(transformation)
        .args(args)
        .output()
        .unwrap();
    (
        output.status.code().unwrap_or(-1),
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!("{e}: {}", String::from_utf8_lossy(&output.stderr));
        }),
    )
}

fn named(transformation: &str, args: &Value) -> (i32, Value) {
    run(transformation, &["--args-named", &args.to_string()])
}

fn publish(prices: &Value) -> (i32, Value) {
    named(
        "publish",
        &json!({ "document": "first", "day": DAY, "prices": prices }),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn a_list_of_objects_is_one_act() {
    reset_db().await;
    assert_eq!(named("appoint", &json!({ "publisher": "press" })).0, 0);
    assert_eq!(
        named("declare_day", &json!({ "day": DAY, "slots": "2" })).0,
        0
    );

    // A row's fields may come in any order; the rows keep theirs.
    let (code, done) =
        publish(&json!([{ "price": "60", "slot": "1" }, { "slot": "2", "price": "-5.10" }]));
    assert_eq!(code, 0, "{done}");
    assert_eq!(done["new_claims"], 8, "{done}");

    // The tagged codec holds a row as a list in declared order.
    let row = |slot: &str, price: &str| {
        json!({ "type": "collection", "value": [
            { "type": "decimal", "value": slot },
            { "type": "quantity", "value": { "amount": price, "unit": "GBP" } },
        ]})
    };
    let tagged = json!([
        { "type": "subject", "value": "again" },
        { "type": "date", "value": DAY },
        { "type": "collection", "value": [row("1", "60"), row("2", "-5.10")] },
    ]);
    let (code, unchanged) = run("correct", &["--args", &tagged.to_string()]);
    assert_eq!(code, 0, "{unchanged}");
    // The document and what it said of two slots; no price moved.
    assert_eq!(unchanged["new_claims"], 3, "the same rows: {unchanged}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_row_of_another_shape_is_named_by_its_place_and_field() {
    reset_db().await;
    let good = json!({ "slot": "1", "price": "60" });
    let cases = [
        (json!({ "slot": "2" }), "missing field `price`"),
        (
            json!({ "slot": "2", "price": "1", "note": "x" }),
            "unknown field(s) `note`",
        ),
        (json!({ "slot": 2, "price": "1" }), "`slot`"),
        (json!({ "slot": "2", "price": null }), "`price`"),
        (json!(["2", "1"]), "expected an object"),
    ];
    for (bad, said) in cases {
        for at in [0, 1, 2] {
            let mut rows = vec![good.clone(), good.clone()];
            rows.insert(at, bad.clone());
            let (code, refused) = publish(&Value::Array(rows));
            assert_ne!(code, 0);
            assert_eq!(refused["code"], "invalid_arguments", "{refused}");
            assert_eq!(refused["parameter"], "prices", "{refused}");
            let text = refused["error"].as_str().unwrap();
            assert!(text.contains(&format!("row {at}")), "{text}");
            assert!(text.contains(said), "{text}");
        }
    }
    let (_, refused) = publish(&good);
    assert_eq!(refused["parameter"], "prices", "{refused}");
}

/// The tagged codec is decoded as written, so the kernel holds the rows
/// to their declaration, under a kind of its own.
#[tokio::test(flavor = "current_thread")]
async fn a_tagged_row_of_another_shape_is_the_kernel_s_error() {
    reset_db().await;
    let tagged = json!([
        { "type": "subject", "value": "first" },
        { "type": "date", "value": DAY },
        { "type": "collection", "value": [
            { "type": "collection", "value": [{ "type": "decimal", "value": "1" }] },
        ]},
    ]);
    let (code, refused) = run("publish", &["--args", &tagged.to_string()]);
    assert_ne!(code, 0);
    assert_eq!(refused["code"], "kernel_error", "{refused}");
    assert_eq!(refused["kind"], "argument_row_mismatch", "{refused}");
}
