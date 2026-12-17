//! The bytes `digest` and `digest_set` hash, pinned: one case per stored
//! kind and the edges of each, lists and sets of them, in a golden the Python client's test reads too, so the
//! two encoders are held to one file, and the adapter's differential
//! holds the same cases to `morpholog.value_key_v1`. `UPDATE_GOLDENS=1`
//! rewrites the golden; a change to an existing case's bytes is a change
//! to every outstanding commitment and is never re-pinned quietly.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::EvalValue;
use morpholog_core::digest::{digest, digest_set, preimage, set_preimage};
use morpholog_test_support::{bool_, cal_span, coll, date, dec_str, dur, qty, subj, ts};
use serde_json::{Value, json};

const GOLDEN: &str = include_str!("../../morpholog-core/tests/golden/digest_v1.json");
const GOLDEN_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../morpholog-core/tests/golden/digest_v1.json"
);

fn corpus() -> Vec<(&'static str, Vec<EvalValue>)> {
    vec![
        ("subject", vec![subj("r1")]),
        ("decimal", vec![dec_str("30")]),
        ("bool", vec![bool_(true)]),
        ("date", vec![date("2026-06-01")]),
        ("timestamp", vec![ts("2026-06-01T12:00:00Z")]),
        (
            "timestamp_with_a_fraction",
            vec![ts("2026-06-01T12:00:00.000000001Z")],
        ),
        (
            "timestamp_with_a_short_fraction",
            vec![ts("2026-06-01T12:00:00.1Z")],
        ),
        ("duration", vec![dur("PT6H")]),
        ("quantity", vec![qty("25000.00", "USD")]),
        ("trailing_zeros", vec![dec_str("30.00")]),
        ("negative_zero", vec![dec_str("-0.0")]),
        ("negative", vec![dec_str("-1.50")]),
        ("smallest", vec![dec_str("0.0000000000000000000000000001")]),
        ("largest", vec![dec_str("79228162514264337593543950335")]),
        ("unicode_subject", vec![subj("caf\u{e9} \u{2615}")]),
        ("escaped_subject", vec![subj("a\"b\\c\nd\te\u{1}f/g")]),
        (
            "several",
            vec![
                subj("sealed_bid_v1"),
                subj("lot"),
                subj("alice"),
                dec_str("100"),
                subj("s1"),
            ],
        ),
        ("order_a_b", vec![subj("a"), subj("b")]),
        ("order_b_a", vec![subj("b"), subj("a")]),
        ("bool_true", vec![bool_(true)]),
        ("decimal_one", vec![dec_str("1")]),
        ("subject_true", vec![subj("true")]),
        ("subject_one", vec![subj("1")]),
        ("list", vec![coll(vec![subj("a"), subj("b")])]),
        ("list_reversed", vec![coll(vec![subj("b"), subj("a")])]),
        ("list_empty", vec![coll(vec![])]),
        (
            "list_nested",
            vec![coll(vec![subj("a"), coll(vec![subj("b"), subj("c")])])],
        ),
        (
            "rows",
            vec![subj("delivery_v1"), subj("org"), subj("de"), windows()],
        ),
        ("quantity_trimmed", vec![qty("25000", "USD")]),
        ("quantity_other_unit", vec![qty("25000", "EUR")]),
        (
            "quantity_in_a_row",
            vec![coll(vec![subj("de"), qty("1.50", "MWh"), qty("-2", "EUR")])],
        ),
    ]
}

/// The cases of `digest_set`, each one list.
fn set_corpus() -> Vec<(&'static str, Vec<EvalValue>)> {
    let row = |starts: &str, ends: &str| coll(vec![ts(starts), ts(ends)]);
    let EvalValue::Collection(rows) = windows() else {
        unreachable!("windows are a list")
    };
    let reversed: Vec<EvalValue> = rows.iter().rev().cloned().collect();
    vec![
        ("set_empty", vec![]),
        ("set_one", vec![subj("a")]),
        ("set_a_b", vec![subj("a"), subj("b")]),
        ("set_b_a", vec![subj("b"), subj("a")]),
        ("set_a_a_b", vec![subj("a"), subj("a"), subj("b")]),
        ("set_rows", rows.clone()),
        ("set_rows_reversed", reversed),
        ("set_rows_repeated", [rows.clone(), rows].concat()),
        (
            "set_row_fields_swapped",
            vec![row("2027-03-01T19:00:00Z", "2027-03-01T07:00:00Z")],
        ),
        (
            "set_rows_at_two_offsets",
            vec![
                row("2027-03-01T08:00:00+01:00", "2027-03-01T20:00:00+01:00"),
                row("2027-03-01T07:00:00Z", "2027-03-01T19:00:00Z"),
            ],
        ),
        ("set_spellings", vec![dec_str("30.0"), dec_str("30")]),
        (
            "set_mixed",
            vec![
                subj("1"),
                dec_str("1"),
                bool_(true),
                date("2027-03-01"),
                dur("PT1H"),
                coll(vec![subj("x")]),
                coll(vec![subj("x"), dec_str("2")]),
            ],
        ),
        (
            "set_nested_lists_keep_order",
            vec![
                coll(vec![subj("a"), coll(vec![subj("b"), subj("c")])]),
                coll(vec![subj("a"), coll(vec![subj("c"), subj("b")])]),
            ],
        ),
        (
            "set_quantities",
            vec![
                qty("1.5", "MWh"),
                qty("1.50", "MWh"),
                qty("1.5", "EUR"),
                coll(vec![subj("de"), qty("1.5", "MWh")]),
                coll(vec![subj("de"), qty("1.500", "MWh")]),
            ],
        ),
        (
            "set_text",
            vec![
                subj("caf\u{e9}"),
                subj("Z"),
                subj("a\"b"),
                subj("tab\there"),
                subj("\u{1}"),
                subj("\u{2615}"),
            ],
        ),
    ]
}

/// Two windows of a delivery, each a row of its start and end.
fn windows() -> EvalValue {
    let row = |starts: &str, ends: &str| coll(vec![ts(starts), ts(ends)]);
    coll(vec![
        row("2027-03-01T07:00:00Z", "2027-03-01T19:00:00Z"),
        row("2027-03-02T07:00:00Z", "2027-03-02T19:00:00Z"),
    ])
}

fn computed() -> Value {
    Value::Array(
        corpus()
            .into_iter()
            .map(|(name, args)| {
                json!({
                    "name": name,
                    "args": args,
                    "preimage": preimage(&args).unwrap(),
                    "digest": digest(&args).unwrap(),
                })
            })
            .chain(set_corpus().into_iter().map(|(name, members)| {
                json!({
                    "name": name,
                    "builtin": "digest_set",
                    "args": [coll(members.clone())],
                    "preimage": set_preimage(&members).unwrap(),
                    "digest": digest_set(&members).unwrap(),
                })
            }))
            .collect(),
    )
}

#[test]
fn the_preimage_bytes_are_pinned() {
    let cases = computed();
    if std::env::var_os("UPDATE_GOLDENS").is_some() {
        let text = serde_json::to_string_pretty(&cases).unwrap();
        std::fs::write(GOLDEN_PATH, format!("{text}\n")).unwrap();
        return;
    }
    let pinned: Value = serde_json::from_str(GOLDEN).unwrap();
    assert_eq!(cases, pinned, "the digest's bytes moved; see {GOLDEN_PATH}");
}

// The public functions refuse a calendar span at any depth, as the
// builtins do, so no caller commits to a value the record cannot hash.
#[test]
fn a_calendar_span_is_refused_at_any_depth() {
    for values in [
        vec![cal_span("P1M")],
        vec![subj("a"), coll(vec![subj("b"), cal_span("P1M")])],
    ] {
        for error in [
            digest_set(&values).unwrap_err(),
            set_preimage(&values).unwrap_err(),
            digest(&values).unwrap_err(),
            preimage(&values).unwrap_err(),
        ] {
            assert!(error.contains("calendar span"), "{error}");
        }
    }
}
