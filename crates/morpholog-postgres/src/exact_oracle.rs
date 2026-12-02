//! The three-way oracle for exact arithmetic: Python's
//! `Fraction` (`tests/exact_oracle.py`, the independent reference), the
//! kernel, and the SQL fraction primitives a live view computes with,
//! over one case set the reference generates at test time from a fixed
//! seed. Values and errors agree three ways; why a case errs (undefined,
//! the budget, not a decimal) agrees two ways, since SQL says only NULL.

use std::collections::BTreeMap;

use morpholog_core::numeric::Fraction;
use morpholog_core::{EvalError, EvalValue, Outcome, PreparedProgram, RejectionReason, State};
use morpholog_test_support::{subjects, test_transition};
use sqlx::Row;

use crate::compiled_differential::test_pool;

const SEED: u32 = 956;

/// What one route gave for a case: the value (or `ERROR`) and why.
#[derive(Debug, PartialEq)]
struct Got {
    want: String,
    reason: String,
}

fn ratio(value: &EvalValue) -> String {
    match value {
        EvalValue::Decimal(d) => {
            let f = Fraction::from_decimal(*d);
            format!("{}/{}", f.numerator(), f.denominator())
        }
        EvalValue::Fraction(n) => format!("{}/{}", n.value().numerator(), n.value().denominator()),
        other => format!("OTHER {other:?}"),
    }
}

fn kernel(outcome: Result<Option<Outcome>, EvalError>) -> Got {
    let error = |reason: &str| Got {
        want: "ERROR".to_string(),
        reason: reason.to_string(),
    };
    match outcome {
        Err(EvalError::DivisionByZero) => error("undefined"),
        Err(EvalError::ArithOutOfRange(m)) if m.contains("is not a decimal") => {
            error("not_decimal")
        }
        Err(EvalError::ArithOutOfRange(_)) => error("budget"),
        Err(other) => error(&format!("other: {other}")),
        Ok(Some(Outcome::Rejected {
            reason: RejectionReason::Require {
                compared: Some(c), ..
            },
        })) => Got {
            want: ratio(&c.left),
            reason: "value".to_string(),
        },
        Ok(Some(Outcome::Accepted {
            asserted_claims, ..
        })) => Got {
            want: match asserted_claims.first().map(|c| &c.args[0]) {
                Some(EvalValue::Decimal(d)) => d.normalize().to_string(),
                other => format!("ACCEPTED {other:?}"),
            },
            reason: "value".to_string(),
        },
        Ok(other) => error(&format!("unexpected: {other:?}")),
    }
}

#[tokio::test]
async fn python_the_kernel_and_sql_agree_on_exact_arithmetic() {
    let count: usize =
        std::env::var("MORPHOLOG_ORACLE_CASES").map_or(5000, |n| n.parse().expect("a case count"));
    let dir = std::env::temp_dir().join(format!("morpholog-exact-oracle-{}", std::process::id()));
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/exact_oracle.py");
    let status = std::process::Command::new("python3")
        .args(["-I", script, &SEED.to_string(), &count.to_string()])
        .arg(&dir)
        .status()
        .expect("python3 runs");
    assert!(status.success(), "the reference generator failed");
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    let mut python: BTreeMap<usize, (String, Got)> = BTreeMap::new();
    for line in read("expected.tsv").lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let got = Got {
            want: f[2].to_string(),
            reason: f[3].to_string(),
        };
        python.insert(f[0].parse().unwrap(), (f[1].to_string(), got));
    }

    let program = morpholog_surface::parse_program(&read("cases.morph")).unwrap();
    let prepared = PreparedProgram::new(program.clone()).expect("the cases validate");
    let mut by_kernel: BTreeMap<usize, Got> = BTreeMap::new();
    for t in &program.transformations {
        let id = t.name.as_str().trim_start_matches('c').parse().unwrap();
        let outcome = prepared.propose(
            &test_transition(t, vec![]),
            &State::default(),
            &mut subjects(["s"]),
        );
        by_kernel.insert(id, kernel(outcome));
    }

    let pool = test_pool().await;
    let rows = sqlx::raw_sql(sqlx::AssertSqlSafe(read("cases.sql")))
        .fetch_all(&pool)
        .await
        .unwrap();
    let by_sql: BTreeMap<usize, String> = rows
        .iter()
        .map(|r| {
            let id: i32 = r.get(0);
            (usize::try_from(id).unwrap(), r.get::<String, _>(1))
        })
        .collect();
    std::fs::remove_dir_all(&dir).unwrap();

    let (mut three_way, mut two_way) = (0, 0);
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    let mut wrong = Vec::new();
    for (id, (kind, want)) in &python {
        *reasons
            .entry(format!("{kind} {}", want.reason))
            .or_default() += 1;
        let k = &by_kernel[id];
        let s = &by_sql[id];
        if k.want == want.want && *s == want.want {
            three_way += 1;
        } else {
            wrong.push(format!(
                "{id} ({kind}): python {want:?}, kernel {k:?}, sql {s}"
            ));
        }
        if k.reason == want.reason {
            two_way += 1;
        } else {
            wrong.push(format!(
                "{id} ({kind}): python says {}, kernel {}",
                want.reason, k.reason
            ));
        }
    }
    eprintln!(
        "exact oracle: {} cases; value or error, three ways: {three_way}; \
         the reason for an error, python and kernel: {two_way}; by kind and reason: {reasons:?}",
        python.len()
    );
    assert_eq!(by_kernel.len(), python.len());
    assert_eq!(by_sql.len(), python.len());
    assert!(
        wrong.is_empty(),
        "{}",
        wrong[..wrong.len().min(20)].join("\n")
    );
}
