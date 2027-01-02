//! An `or` on a rule's left side, written there and written in a condition
//! the rule calls. Both allow the same records. On a record that breaks the
//! rule already they do not allow the same acts: the first is checked for
//! the cases an act touches, the second whole. Attacker capability: none.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::{
    Bounding, EvalValue, Explanation, PreparedProgram, Rejection, State, Subject, Transition,
    Verdict, Widening, WitnessBinding,
};
use morpholog_postgres::{
    PgProgram, PgProposalOutcome, Proposal, explain_against_pg, propose_against_pg,
};
use morpholog_surface::parse_program;
use morpholog_test_support::{claim_instance, fresh, subj};

mod common;
use common::{reset_db, seed_claims, test_pool};

const DIRECT: &str = "(Shipped(order) or Collected(order))";
const NAMED: &str = "gone_out(order)";

fn programme(left: &str) -> PreparedProgram {
    let source = format!(
        "program orders
predicate Shipped(order: Subject)
predicate Collected(order: Subject)
predicate Paid(order: Subject)
define gone_out(o): Shipped(o) or Collected(o)
invariant gone_out_is_paid: {left} implies Paid(order)
transformation ship(order):
    admit Shipped(order)
transformation ship_paid(order):
    admit Shipped(order)
    admit Paid(order)
transformation ship_paid_and_settle(order, old):
    admit Paid(old)
    admit Shipped(order)
    admit Paid(order)
"
    );
    PreparedProgram::new(parse_program(&source).unwrap_or_else(|e| panic!("{e:?}\n{source}")))
        .unwrap()
}

/// The order a refusal blames.
fn blamed(witness: &[WitnessBinding]) -> String {
    let order = witness.iter().find(|w| w.var.as_str() == "order").unwrap();
    match &order.value {
        EvalValue::Subject(s) => s.to_string(),
        other => panic!("{other:?}"),
    }
}

fn explained(explanation: &Explanation) -> Option<String> {
    match &explanation.verdict {
        Verdict::Admissible => None,
        Verdict::Rejected(Rejection::Invariant(rule)) => Some(blamed(&rule.witness)),
        other @ Verdict::Rejected(_) => panic!("{other:?}"),
    }
}

/// An act on a record, and the order each spelling refuses it for.
struct Case {
    what: &'static str,
    /// Whether an order collected and never paid is on record before it.
    old_breach: bool,
    act: (&'static str, &'static [&'static str]),
    direct: Option<&'static str>,
    named: Option<&'static str>,
}

const CASES: [Case; 6] = [
    Case {
        what: "lawful record, lawful new case",
        old_breach: false,
        act: ("ship_paid", &["new"]),
        direct: None,
        named: None,
    },
    Case {
        what: "lawful record, broken new case",
        old_breach: false,
        act: ("ship", &["new"]),
        direct: Some("new"),
        named: Some("new"),
    },
    // The one act that one spelling accepts and the other refuses.
    Case {
        what: "old breach, lawful new case",
        old_breach: true,
        act: ("ship_paid", &["new"]),
        direct: None,
        named: Some("old"),
    },
    Case {
        what: "old breach, touched and left",
        old_breach: true,
        act: ("ship", &["old"]),
        direct: Some("old"),
        named: Some("old"),
    },
    Case {
        what: "old breach, mended",
        old_breach: true,
        act: ("ship_paid_and_settle", &["new", "old"]),
        direct: None,
        named: None,
    },
    Case {
        what: "old breach, broken new case",
        old_breach: true,
        act: ("ship", &["new"]),
        direct: Some("new"),
        named: Some("new"),
    },
];

/// The kernel, `explain` and a commit say the same of each, whichever of
/// SQL and the kernel checks the rule.
#[tokio::test]
async fn a_named_or_answers_for_the_whole_record_and_a_direct_one_for_the_act() {
    let pool = test_pool().await;
    for (left, bounding) in [
        (DIRECT, Bounding::Bound),
        (NAMED, Bounding::Whole(Widening::Or)),
    ] {
        assert_eq!(programme(left).impact_plans()[0].bounding(), bounding);
        for case in &CASES {
            let what = format!("{left}: {}", case.what);
            let expected = if left == DIRECT {
                case.direct
            } else {
                case.named
            };
            let expected = expected.map(str::to_string);
            let (name, args) = case.act;
            let act = Transition {
                transformation_name: name.into(),
                args: args.iter().map(|a| subj(a)).collect(),
                actor: Subject::from("alex"),
                decided_at: None,
            };
            let old = claim_instance("Collected", &[subj("old")]);
            let held = if case.old_breach {
                vec![old]
            } else {
                Vec::new()
            };
            let record = State::from_claims(held.clone());
            let kernel =
                programme(left).explain_acts(std::slice::from_ref(&act), &record, &mut fresh());
            assert_eq!(explained(&kernel[0]), expected, "kernel, {what}");
            for pg in [
                PgProgram::new(programme(left)),
                PgProgram::interpreted(programme(left)),
            ] {
                reset_db(&pool).await;
                seed_claims(&pool, &held).await;
                let act = Proposal::gateway(&act);
                let asked = explain_against_pg(&pool, &pg, &act).await.unwrap();
                assert_eq!(explained(&asked), expected, "explain, {what}");
                let found = match propose_against_pg(&pool, &pg, &act).await.unwrap() {
                    PgProposalOutcome::Committed { .. } => None,
                    PgProposalOutcome::Rejected { rule, witness, .. } => {
                        assert_eq!(rule.as_deref(), Some("gone_out_is_paid"));
                        Some(blamed(&witness))
                    }
                };
                assert_eq!(found, expected, "propose, {what}");
            }
        }
    }
}
