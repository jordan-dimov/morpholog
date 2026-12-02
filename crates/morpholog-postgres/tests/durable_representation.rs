//! The bytes a value is stored as, under semantics version 9. Equality
//! ignores scale (`10.00` is `10`), so neither a rehearsal nor a value
//! key notices when a stored figure changes its digits; this pins them
//! where they last: the claims table, the outbox, the audit row, a
//! digest, and the kernel's replay of the audit row.
//!
//! A value as supplied keeps its digits, and so does an operation on two
//! decimals wherever ordinary decimal arithmetic gives the exact value:
//! the digits are rust_decimal's, as before. A result that passes
//! through an exact fraction is the decimal with the fewest digits that
//! holds it, and so is a sum of decimals, as before.

mod common;

use common::{
    dec_str, expect_committed, pg_program, propose_pg_with_test_actor, reset_db, test_pool,
};
use morpholog_core::{EvalValue, Outcome, PreparedProgram, State, Subject, Transition};
use morpholog_postgres::list_audit_rows;

const PROGRAM: &str = "program durable_figures
predicate Figure(label: Decimal, v: Decimal)
predicate Total(v: Decimal)
predicate Digested(d: Subject)
intent Reported(label: Decimal, v: Decimal)

transformation figures(given: Decimal, big: Decimal):
    let added = given + 0.205
    let scaled = given * 1.5
    let quarter = given / 4
    let rest = given % 3
    let back = (big + 1) - 1
    let whole = (given / 3) * 3
    let third = round(given / 3, 0.01)
    let tiny = 0.00000000000000001 * 1.000000000000
    let sealed = digest(#durable_v1, given)
    admit Figure(1, given)
    admit Figure(2, added)
    admit Figure(3, scaled)
    admit Figure(4, quarter)
    admit Figure(5, rest)
    admit Figure(6, back)
    admit Figure(7, whole)
    admit Figure(8, third)
    admit Figure(9, tiny)
    admit Digested(sealed)
    emit Reported(1, given)
    emit Reported(7, whole)

transformation total():
    let t = sum(v | Figure(l, v) and l < 6)
    admit Total(t)
";

/// Each label's figure, as stored.
const FIGURES: [(&str, &str); 9] = [
    ("1", "10.00"),
    ("2", "10.205"),
    ("3", "15.000"),
    ("4", "2.50"),
    ("5", "1.00"),
    ("6", "79228162514264337593543950335"),
    ("7", "10"),
    ("8", "3.33"),
    ("9", "0.0000000000000000100000000000"),
];

#[tokio::test]
async fn stored_figures_keep_their_digits_in_every_record_and_on_replay() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let program = morpholog_surface::parse_program(PROGRAM).unwrap();
    let prepared = PreparedProgram::new(program.clone()).unwrap();
    let pg = pg_program(program.clone());
    let figures = program.transformation("figures").unwrap();
    let total = program.transformation("total").unwrap();
    expect_committed(
        propose_pg_with_test_actor(
            &pool,
            &pg,
            figures,
            vec![dec_str("10.00"), dec_str("79228162514264337593543950335")],
        )
        .await
        .unwrap(),
    );
    expect_committed(
        propose_pg_with_test_actor(&pool, &pg, total, vec![])
            .await
            .unwrap(),
    );

    let want: Vec<(String, String)> = FIGURES
        .iter()
        .map(|(l, v)| ((*l).to_string(), (*v).to_string()))
        .collect();
    let claims: Vec<(String, String)> = sqlx::query_as(
        "SELECT arguments->0->>'value', arguments->1->>'value' FROM morpholog.claims
         WHERE predicate_name = 'Figure' ORDER BY (arguments->0->>'value')::numeric",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(claims, want, "the claims table");

    let stored_total: String = sqlx::query_scalar(
        "SELECT arguments->0->>'value' FROM morpholog.claims WHERE predicate_name = 'Total'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored_total, "38.705", "a sum of decimals");

    let digested: String = sqlx::query_scalar(
        "SELECT arguments->0->>'value' FROM morpholog.claims WHERE predicate_name = 'Digested'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        digested, "sha256:ed9d24d7ff2c63524a4aff66eda6d7e431753b1ea6f065dd940b822d84570969",
        "a digest of a decimal"
    );

    let outbox: Vec<(String, String)> = sqlx::query_as(
        "SELECT arguments->0->>'value', arguments->1->>'value' FROM morpholog.outbox
         WHERE intent_type = 'Reported' ORDER BY (arguments->0->>'value')::numeric",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        outbox,
        vec![
            ("1".to_string(), "10.00".to_string()),
            ("7".to_string(), "10".to_string())
        ],
        "the outbox"
    );

    // The audit rows hold the same digits, and replaying each through the
    // kernel on the state before it gives the same bytes.
    let rows = list_audit_rows(&pool).await.unwrap();
    assert_eq!(rows.len(), 2);
    let audited: Vec<(String, String)> = rows[0]
        .asserted_claims
        .iter()
        .filter(|c| c.predicate.as_str() == "Figure")
        .map(|c| (figure(&c.args[0]), figure(&c.args[1])))
        .collect();
    let mut audited = audited;
    audited.sort_by_key(|(l, _)| l.parse::<u32>().unwrap());
    assert_eq!(audited, want, "the audit row");

    let mut state = State::default();
    for row in &rows {
        let transition = Transition {
            transformation_name: row.transformation_name.clone(),
            args: row.arguments.clone(),
            actor: row.actor.clone(),
            decided_at: Some(row.committed_at),
        };
        let outcome = prepared
            .propose(&transition, &state, &mut std::iter::empty::<Subject>())
            .unwrap()
            .unwrap();
        let Outcome::Accepted {
            asserted_claims,
            emitted_intents,
            candidate_state,
            ..
        } = outcome
        else {
            panic!("the replay of {} is refused", row.transformation_name);
        };
        assert_eq!(
            serde_json::to_string(&asserted_claims).unwrap(),
            serde_json::to_string(&row.asserted_claims).unwrap(),
            "the replay of {}",
            row.transformation_name
        );
        assert_eq!(
            serde_json::to_string(&emitted_intents).unwrap(),
            serde_json::to_string(&row.emitted_intents).unwrap(),
            "the replay's intents of {}",
            row.transformation_name
        );
        state = candidate_state;
    }
}

fn figure(v: &EvalValue) -> String {
    match v {
        EvalValue::Decimal(d) => d.to_string(),
        other => panic!("a figure is a decimal, got {other:?}"),
    }
}
