//! A prepared programme numbers its aggregates by where its nodes live.
//! Moving it, cloning it and dropping the original must leave every copy
//! deciding as a freshly prepared programme does, and two programmes
//! decided in turn must never answer with each other's figures.

use crate::ir_builder::{
    assert_, claim, implies, invariant, le, params, predicate, program, sum, term, transformation,
    var,
};
use crate::kernel_tests::support::{claim_instance, dec, fresh, subj, test_actor};
use crate::{PreparedProgram, Program, State, Transition};

/// An account's entries may total at most `limit`.
fn capped(limit: &str) -> Program {
    program("capped")
        .predicates(vec![
            predicate("Account").subject("account").build(),
            predicate("Entry")
                .subject("account")
                .decimal("amount")
                .build(),
        ])
        .invariants(vec![invariant(
            "entries_within_limit",
            implies(
                claim("Account", vec![var("a")]),
                le(
                    sum(var("q"), claim("Entry", vec![var("a"), var("q")])),
                    term(crate::ir_builder::dec(limit)),
                ),
            ),
        )])
        .transformations(vec![transformation(
            "enter",
            params(&["a", "q"]),
            vec![assert_("Entry", vec![var("a"), var("q")])],
        )])
        .build()
}

fn enter(amount: i64) -> Transition {
    Transition {
        transformation_name: "enter".into(),
        args: vec![subj("a1"), dec(amount)],
        actor: test_actor(),
        decided_at: None,
    }
}

fn state() -> State {
    State::from_claims(vec![
        claim_instance("Account", &[subj("a1")]),
        claim_instance("Entry", &[subj("a1"), dec(3)]),
    ])
}

fn admitted(prepared: &PreparedProgram, amount: i64) -> bool {
    let decided = prepared
        .decide(&enter(amount), &state(), &mut fresh())
        .expect("decides")
        .expect("a transformation of that name");
    matches!(decided, crate::propose::Decided::Accepted { .. })
}

#[test]
fn a_moved_and_cloned_programme_decides_as_a_fresh_one() {
    let prepared = PreparedProgram::new(capped("10")).expect("validates");
    let moved = Box::new(prepared);
    let clone = (*moved).clone();
    drop(moved);
    // Memory the original held is reused before the clone decides.
    let _other = PreparedProgram::new(capped("4")).expect("validates");
    let mut aggregates = 0;
    for inv in &clone.program().invariants {
        crate::fold::walk_prop(&inv.body, &mut |n| {
            if let crate::fold::Node::Value(node @ crate::ir::ValueExpr::Sum { .. }) = n {
                aggregates += 1;
                assert!(
                    clone.numbering().number(node).is_some(),
                    "the clone's own nodes are numbered"
                );
            }
        });
    }
    assert_eq!(aggregates, 1);
    let fresh_one = PreparedProgram::new(capped("10")).expect("validates");
    for amount in [2, 7, 8] {
        assert_eq!(
            admitted(&clone, amount),
            admitted(&fresh_one, amount),
            "amount {amount}"
        );
        assert_eq!(
            clone.propose_with_trace(&enter(amount), &state(), &mut fresh()),
            fresh_one.propose_with_trace(&enter(amount), &state(), &mut fresh()),
            "trace for amount {amount}"
        );
    }
    let acts = [enter(2), enter(4), enter(8), enter(1)];
    let explanations = clone.explain_acts(&acts, &state(), &mut fresh());
    assert_eq!(
        explanations,
        fresh_one.explain_acts(&acts, &state(), &mut fresh())
    );
    assert_eq!(explanations.len(), 3, "stop at the first refused act");
    assert!(matches!(
        explanations[0].verdict,
        crate::Verdict::Admissible
    ));
    assert!(matches!(
        explanations[1].verdict,
        crate::Verdict::Admissible
    ));
    let crate::Verdict::Rejected(crate::Rejection::Invariant(rejected)) = &explanations[2].verdict
    else {
        panic!("the third act exceeds the limit");
    };
    assert_eq!(
        rejected.compared.as_ref().expect("sum compared").left,
        dec(17)
    );
    assert!(admitted(&clone, 7));
    assert!(!admitted(&clone, 8));
}

#[test]
fn two_programmes_decided_in_turn_keep_their_own_figures() {
    let loose = PreparedProgram::new(capped("10")).expect("validates");
    let tight = PreparedProgram::new(capped("4")).expect("validates");
    let mut seen = Vec::new();
    for amount in [1, 2, 7, 1, 8] {
        seen.push((admitted(&loose, amount), admitted(&tight, amount)));
    }
    assert_eq!(
        seen,
        [
            (true, true),
            (true, false),
            (true, false),
            (true, true),
            (false, false)
        ]
    );
}
