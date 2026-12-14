//! Holds the checks narrowed by extremes to the kernel and to the same
//! checks without them.
//!
//! The law: where both sides of a key hold a value, and every value is of
//! the kind and unit the rule orders, `x < y` holds for every pair exactly
//! when the highest `x` is below the lowest `y`. A side with no value
//! makes no pair. Outside those premises the check must fall back on the
//! pairs, so these states break each of them: an empty side, equal
//! values, a value of another kind or unit, instants a nanosecond apart.
//! Rows go in behind the kernel's back, as an older programme could have
//! left them; then one act admits and retracts several, over several
//! keys, and every judge sees the one staged result.
//!
//! Both checks must give what they give without extremes, to the word:
//! verdict, error, witness and values. The case-bound one must also decide
//! as the kernel does. `DATABASE_URL`-gated.

use std::collections::BTreeSet;

use morpholog_core::{EvalValue, Outcome, PreparedProgram, RejectionReason};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::compiled::compile_invariants;
use crate::compiled_differential::{Answer, Judged, judge, test_pool};
use crate::history_reference::Dice;
use crate::{PgError, PgPool};

const STATES: u64 = 60;

/// A kind's values in no order, some of them equal, then values of
/// another kind or unit that an older declaration could have let in.
struct Values {
    declared: &'static str,
    own: fn() -> Vec<Value>,
    foreign: fn() -> Vec<Value>,
}

fn tagged(kind: &str, value: &str) -> Value {
    json!({"type": kind, "value": value})
}

fn amount(amount: &str, unit: &str) -> Value {
    json!({"type": "quantity", "value": {"amount": amount, "unit": unit}})
}

const DECIMAL: Values = Values {
    declared: "Decimal",
    own: || {
        [
            "2",
            "-1",
            "2.0",
            "10",
            "9",
            "0.0000000000000000000000000001",
        ]
        .map(|d| tagged("decimal", d))
        .to_vec()
    },
    foreign: || vec![tagged("subject", "2"), amount("2", "GBP"), amount("2", "")],
};

const QUANTITY: Values = Values {
    declared: "Decimal[GBP]",
    own: || ["2", "2.0", "10", "9"].map(|d| amount(d, "GBP")).to_vec(),
    foreign: || {
        vec![
            amount("5", "USD"),
            amount("5", ""),
            tagged("decimal", "5"),
            tagged("subject", "5"),
        ]
    },
};

const INSTANT: Values = Values {
    declared: "Timestamp",
    own: || {
        [
            "2026-01-01T00:00:00.000000002Z",
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00.000000001Z",
            "2025-12-31T23:59:59Z",
        ]
        .map(|t| tagged("timestamp", t))
        .to_vec()
    },
    foreign: || {
        vec![
            tagged("subject", "2026-01-01T00:00:00Z"),
            tagged("date", "2026-01-01"),
        ]
    },
};

const DATE: Values = Values {
    declared: "Date",
    own: || {
        ["2026-02-01", "2026-01-31", "2025-12-31", "2026-02-01"]
            .map(|d| tagged("date", d))
            .to_vec()
    },
    foreign: || {
        vec![
            tagged("subject", "2026-02-01"),
            tagged("timestamp", "2026-02-01T00:00:00Z"),
        ]
    },
};

fn rules() -> Vec<(&'static Values, &'static str)> {
    vec![
        (
            &DECIMAL,
            "Low(_, k, j, x) and High(_, k, _, y) implies x < y",
        ),
        (
            &DECIMAL,
            "Low(_, k, j, x) and High(_, k, _, y) implies y >= x",
        ),
        (
            &DECIMAL,
            "Low(_, k, j, x) and High(_, j, k, y) implies x <= y",
        ),
        (
            &DECIMAL,
            "Low(_, _, _, x) and High(_, _, _, y) implies x <= y",
        ),
        (
            &DECIMAL,
            "Low(_, k, #a, x) and Low(_, k, #b, y) implies x > y",
        ),
        (
            &QUANTITY,
            "Low(_, k, _, x) and High(_, k, _, y) implies x <= y",
        ),
        (
            &QUANTITY,
            "Low(_, k, #a, x) and Low(_, k, #b, y) implies x < y",
        ),
        (
            &INSTANT,
            "Low(_, k, _, x) and High(_, k, _, y) implies x strictly_before y",
        ),
        (
            &INSTANT,
            "Low(_, k, j, x) and High(_, j, k, y) implies x at_or_after y",
        ),
        (
            &DATE,
            "Low(_, k, _, x) and High(_, k, _, y) implies x on_or_before y",
        ),
        (
            &DATE,
            "Low(_, k, #a, x) and Low(_, k, #b, y) implies y after x",
        ),
    ]
}

fn programme(kind: &str, rule: &str) -> String {
    let rows = format!("Collection(id: Subject, k: Subject, j: Subject, v: {kind})");
    format!(
        "program extremes
predicate Low(id: Subject, k: Subject, j: Subject, v: {kind})
predicate High(id: Subject, k: Subject, j: Subject, v: {kind})
invariant ordered:
    {rule}
transformation change(
    low: {rows},
    high: {rows},
    gone: {rows}
):
    for (id, k, j, v) in low:
        admit Low(id, k, j, v)
    for (id, k, j, v) in high:
        admit High(id, k, j, v)
    for (id, k, j, v) in gone:
        retract Low(id, k, j, v)
"
    )
}

impl Dice {
    fn of<T: Clone>(&mut self, these: &[T]) -> T {
        these[self.roll(these.len())].clone()
    }

    fn row(&mut self, id: &str, values: &[Value]) -> Value {
        json!([
            tagged("subject", id),
            tagged("subject", self.of(&["a", "b", "c"])),
            tagged("subject", self.of(&["a", "b"])),
            self.of(values)
        ])
    }
}

async fn insert(pool: &PgPool, predicate: &str, row: &Value) {
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in) VALUES ($1, $2, $3)",
    )
    .bind(predicate)
    .bind(row)
    .bind(Uuid::nil())
    .execute(pool)
    .await
    .expect("fixture insert");
}

fn list(rows: &[Value]) -> EvalValue {
    let items: Vec<Value> = rows
        .iter()
        .map(|row| json!({"type": "collection", "value": row}))
        .collect();
    serde_json::from_value(json!({"type": "collection", "value": items})).expect("a list of rows")
}

/// A few stored rows, seldom of another kind, and one act over them.
async fn state_and_act(pool: &PgPool, dice: &mut Dice, values: &Values) -> Vec<EvalValue> {
    crate::testing::reset_database(pool)
        .await
        .expect("truncate");
    let own = (values.own)();
    let foreign = (values.foreign)();
    let mut lows = Vec::new();
    for (predicate, label) in [("Low", "l"), ("High", "h")] {
        for i in 0..dice.roll(5) {
            let strange = dice.roll(8) == 0;
            let row = dice.row(
                &format!("{label}{i}"),
                if strange { &foreign } else { &own },
            );
            insert(pool, predicate, &row).await;
            if predicate == "Low" && !strange {
                lows.push(row);
            }
        }
    }
    let mut fresh = |label: &str| -> Vec<Value> {
        (0..dice.roll(4))
            .map(|i| dice.row(&format!("{label}{i}"), &own))
            .collect()
    };
    let (low, high) = (fresh("m"), fresh("i"));
    lows.truncate(dice.roll(3));
    vec![list(&low), list(&high), list(&lows)]
}

fn said(answer: &Answer) -> String {
    match answer {
        Ok(None) => "holds".to_string(),
        Ok(Some(v)) => format!("{:?}", RejectionReason::from(v.clone())),
        Err(PgError::Kernel(e)) => format!("raises {e:?}"),
        Err(e) => panic!("no check should fail otherwise: {e}"),
    }
}

/// `holds`, `raises` or `Invariant`.
fn decided(answer: &str) -> &str {
    answer.split(' ').next().unwrap_or_default()
}

#[tokio::test]
async fn a_check_narrowed_by_extremes_gives_the_answers_of_the_pairs() {
    let pool = test_pool().await;
    for (values, rule) in rules() {
        let source = programme(values.declared, rule);
        let program = morpholog_surface::parse_program(&source).expect("parses");
        let validated = program.validated().expect("validates");
        let narrowed = compile_invariants(&validated).expect("compiles");
        let (pairs, had) = compile_invariants(&validated)
            .expect("compiles")
            .without_extremes();
        assert_eq!(had, 1, "`{rule}` is checked by its extremes");
        let prepared = PreparedProgram::new(program).expect("valid");

        let mut met = BTreeSet::new();
        for seed in 0..STATES {
            let mut dice = Dice(seed);
            let args = state_and_act(&pool, &mut dice, values).await;
            let place = format!("`{rule}`, state {seed}");
            let Judged { kernel, sets } =
                judge(&pool, &prepared, &[&narrowed, &pairs], "change", args)
                    .await
                    .unwrap_or_else(|e| panic!("{place}: {e:?}"))
                    .unwrap_or_else(|| panic!("{place}: the body refused"));
            let spec = match &kernel {
                Ok(Outcome::Accepted { .. }) => "holds".to_string(),
                Ok(Outcome::Rejected { reason }) => format!("{reason:?}"),
                Err(e) => format!("raises {e:?}"),
            };
            let [(full, case_bound), (full_by_pairs, case_bound_by_pairs)] = &sets[..] else {
                unreachable!("two sets were judged")
            };
            let (by_extremes, by_pairs) = (said(case_bound), said(case_bound_by_pairs));
            assert_eq!(by_extremes, by_pairs, "{place}: the cases");
            assert_eq!(said(full), said(full_by_pairs), "{place}: the whole state");
            // Where several rows fail at once, the pairs can name another
            // than the kernel does, or another spelling of its value; what
            // they decide is the kernel's.
            assert_eq!(decided(&by_extremes), decided(&spec), "{place}: the kernel");
            met.insert(
                spec.split([' ', '{'])
                    .next()
                    .unwrap_or_default()
                    .to_string(),
            );
        }
        assert_eq!(
            met,
            BTreeSet::from(["Invariant", "holds", "raises"].map(String::from)),
            "`{rule}` is held, broken and unanswerable somewhere"
        );
    }
}

/// Nothing forbids a unit with no letters, and the kernel orders such an
/// amount with no plain number. The act's plain number meets the stored
/// amount from each side.
#[tokio::test]
async fn an_amount_whose_unit_is_empty_is_not_a_plain_number() {
    let pool = test_pool().await;
    let source = programme(
        "Decimal",
        "Low(_, k, _, x) and High(_, k, _, y) implies x < y",
    );
    let program = morpholog_surface::parse_program(&source).expect("parses");
    let validated = program.validated().expect("validates");
    let narrowed = compile_invariants(&validated).expect("compiles");
    let (pairs, _) = compile_invariants(&validated)
        .expect("compiles")
        .without_extremes();
    let prepared = PreparedProgram::new(program).expect("valid");
    let row = |v: Value| {
        json!([
            tagged("subject", "r"),
            tagged("subject", "a"),
            tagged("subject", "b"),
            v
        ])
    };
    let none = || list(&[]);
    let (one, two) = (tagged("decimal", "1"), tagged("decimal", "2"));
    for (predicate, stored, act) in [
        ("High", amount("2", ""), [list(&[row(one)]), none(), none()]),
        ("Low", amount("1", ""), [none(), list(&[row(two)]), none()]),
    ] {
        crate::testing::reset_database(&pool)
            .await
            .expect("truncate");
        insert(&pool, predicate, &row(stored)).await;
        let Judged { kernel, sets } = judge(
            &pool,
            &prepared,
            &[&narrowed, &pairs],
            "change",
            act.to_vec(),
        )
        .await
        .expect("judged")
        .expect("the body admits");
        assert!(kernel.is_err(), "the kernel cannot order them: {kernel:?}");
        let [(full, case_bound), (full_by_pairs, case_bound_by_pairs)] = &sets[..] else {
            unreachable!("two sets were judged")
        };
        assert_eq!(decided(&said(case_bound_by_pairs)), "raises");
        assert_eq!(said(case_bound), said(case_bound_by_pairs), "the cases");
        assert_eq!(said(full), said(full_by_pairs), "the whole state");
    }
}
