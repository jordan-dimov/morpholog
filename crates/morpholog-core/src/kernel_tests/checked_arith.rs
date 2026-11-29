//! An out-of-range arithmetic result anywhere in the value grammar is the
//! named `ArithOutOfRange` refusal, never a panic. Plain rust_decimal
//! operators panic on overflow, even division by a tiny divisor. Each
//! refusal case is a well-typed input; the remainder case pins the one
//! operator with no reachable overflow.

use crate::ir_builder::{
    add, claim, dec, div, eq, modulo, mul, params, qty, require, sub, sum, term, transformation,
    var,
};
use crate::kernel_tests::support::{claim_instance, dec_str, propose_with_test_actor, subj};
use crate::{EvalError, Outcome, Prop, State};

const MAX: &str = "79228162514264337593543950335";
const TINY: &str = "0.0000000000000000000000000001";

fn refuses_out_of_range(prop: Prop) {
    let t = transformation("probe", params(&[]), vec![require(prop)]);
    let err = propose_with_test_actor(&t, vec![], &State::default(), &[], &[])
        .expect_err("expected the named out-of-range refusal");
    assert!(
        matches!(err, EvalError::ArithOutOfRange(_)),
        "expected ArithOutOfRange, got: {err:?}"
    );
}

#[test]
fn multiplication_overflow_is_refused_by_name() {
    refuses_out_of_range(eq(mul(term(dec(MAX)), term(dec("2"))), term(dec("0"))));
}

#[test]
fn division_overflow_is_refused_by_name() {
    // The non-obvious one: a tiny divisor overflows the quotient even
    // though neither operand is extreme.
    refuses_out_of_range(eq(div(term(dec("8")), term(dec(TINY))), term(dec("0"))));
}

#[test]
fn addition_and_subtraction_overflow_are_refused_by_name() {
    refuses_out_of_range(eq(add(term(dec(MAX)), term(dec("1"))), term(dec("0"))));
    refuses_out_of_range(eq(
        sub(sub(term(dec("0")), term(dec(MAX))), term(dec("1"))),
        term(dec("0")),
    ));
}

#[test]
fn quantity_arithmetic_overflow_is_refused_by_name() {
    // Same-unit addition past the range, and a bare-decimal scale-up.
    refuses_out_of_range(eq(
        add(term(qty(MAX, "USD")), term(qty(MAX, "USD"))),
        term(qty("0", "USD")),
    ));
    refuses_out_of_range(eq(
        mul(term(qty(MAX, "USD")), term(dec("2"))),
        term(qty("0", "USD")),
    ));
}

#[test]
fn sum_accumulation_overflow_is_refused_by_name() {
    // The realistic route: no single absurd literal, just admitted
    // amounts whose running total leaves the range.
    let state = State::from_claims(vec![
        claim_instance("Position", &[subj("a"), dec_str(MAX)]),
        claim_instance("Position", &[subj("b"), dec_str("1")]),
    ]);
    let t = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            sum(var("amt"), claim("Position", vec![var("s"), var("amt")])),
            term(dec("0")),
        ))],
    );
    let err = propose_with_test_actor(&t, vec![], &state, &[], &[])
        .expect_err("the running total must refuse, not panic");
    assert!(
        matches!(err, EvalError::ArithOutOfRange(_)),
        "expected ArithOutOfRange, got: {err:?}"
    );
}

#[test]
fn sum_is_order_independent_over_cancelling_extremes() {
    // [MAX, 1, -MAX] totals exactly 1 in every order. The accumulator is
    // wider than the value type so only the final total can refuse, not
    // an intermediate MAX + 1.
    const NEG_MAX: &str = "-79228162514264337593543950335";
    let values = [MAX, "1", NEG_MAX];
    let orders: &[[usize; 3]] = &[
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    for order in orders {
        let claims = order
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                claim_instance("Position", &[subj(&format!("s{i}")), dec_str(values[v])])
            })
            .collect();
        let t = transformation(
            "probe",
            params(&[]),
            vec![require(eq(
                sum(var("amt"), claim("Position", vec![var("s"), var("amt")])),
                term(dec("1")),
            ))],
        );
        let outcome = propose_with_test_actor(&t, vec![], &State::from_claims(claims), &[], &[])
            .unwrap_or_else(|e| panic!("order {order:?} must total exactly 1, got error: {e}"));
        assert!(
            matches!(outcome, Outcome::Accepted { .. }),
            "order {order:?}: expected the exact total to hold: {outcome:?}"
        );
    }
}

#[test]
fn sum_refuses_only_a_genuinely_unrepresentable_total_in_any_order() {
    // [MAX, MAX, -1] truly totals past the range: every ordering
    // refuses, none panics, none answers.
    let values = [MAX, MAX, "-1"];
    let orders: &[[usize; 3]] = &[[0, 1, 2], [0, 2, 1], [2, 0, 1]];
    for order in orders {
        let claims = order
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                claim_instance("Position", &[subj(&format!("s{i}")), dec_str(values[v])])
            })
            .collect();
        let t = transformation(
            "probe",
            params(&[]),
            vec![require(eq(
                sum(var("amt"), claim("Position", vec![var("s"), var("amt")])),
                term(dec("0")),
            ))],
        );
        let err = propose_with_test_actor(&t, vec![], &State::from_claims(claims), &[], &[])
            .expect_err("an unrepresentable total must refuse in every order");
        assert!(
            matches!(err, EvalError::ArithOutOfRange(_)),
            "order {order:?}: expected ArithOutOfRange, got: {err:?}"
        );
    }
}

#[test]
fn sum_totals_stay_exact_across_mixed_scales() {
    // The wide accumulator must not cost exactness: 1.50 + 0.50 + 1
    // is exactly 3 (trailing zeros stripped on the way back).
    let claims = vec![
        claim_instance("Position", &[subj("a"), dec_str("1.50")]),
        claim_instance("Position", &[subj("b"), dec_str("0.50")]),
        claim_instance("Position", &[subj("c"), dec_str("1")]),
    ];
    let t = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            sum(var("amt"), claim("Position", vec![var("s"), var("amt")])),
            term(dec("3")),
        ))],
    );
    let outcome = propose_with_test_actor(&t, vec![], &State::from_claims(claims), &[], &[])
        .expect("mixed scales total exactly");
    assert!(matches!(outcome, Outcome::Accepted { .. }));
}

#[test]
fn in_range_extremes_still_evaluate_exactly() {
    // The contract's other half: checked arithmetic refuses nothing
    // that fits. MAX - MAX, MAX + 0, MAX * 1 are all lawful.
    let t = transformation(
        "probe",
        params(&[]),
        vec![require(crate::ir_builder::and(vec![
            eq(sub(term(dec(MAX)), term(dec(MAX))), term(dec("0"))),
            eq(add(term(dec(MAX)), term(dec("0"))), term(dec(MAX))),
            eq(mul(term(dec(MAX)), term(dec("1"))), term(dec(MAX))),
        ]))],
    );
    let outcome = propose_with_test_actor(&t, vec![], &State::default(), &[], &[])
        .expect("in-range extremes evaluate cleanly");
    assert!(
        matches!(outcome, Outcome::Accepted { .. }),
        "expected acceptance: {outcome:?}"
    );
}

#[test]
fn remainder_has_no_reachable_overflow_and_stays_exact() {
    // rust_decimal's remainder never overflows (MAX % 0.3 does not panic
    // even unchecked), so there is no refusal to pin. Pin exactness instead.
    let t = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            modulo(term(dec(MAX)), term(dec("3.7"))),
            term(dec("1.6")),
        ))],
    );
    let outcome = propose_with_test_actor(&t, vec![], &State::default(), &[], &[])
        .expect("rem at the boundary evaluates cleanly");
    assert!(matches!(outcome, Outcome::Accepted { .. }));
}

#[test]
fn zero_divisors_keep_their_own_name() {
    // The refusal vocabulary stays precise: division by zero is not
    // an out-of-range condition.
    let t = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            div(term(dec("1")), term(dec("0"))),
            term(dec("0")),
        ))],
    );
    let err = propose_with_test_actor(&t, vec![], &State::default(), &[], &[])
        .expect_err("zero divisor still errors");
    assert!(
        matches!(err, EvalError::DivisionByZero),
        "expected DivisionByZero, got: {err:?}"
    );
}

#[test]
fn remainder_is_exact_for_a_wide_divisor_at_a_larger_scale() {
    // rust_decimal 1.43 gives 0.764... and 0.923... here; both are 0.
    for (a, b) in [
        (MAX, "1.00000000000000000000"),
        ("4294967295", "1.0000000000000000000000000000"),
    ] {
        let t = transformation(
            "probe",
            params(&[]),
            vec![require(eq(
                modulo(term(dec(a)), term(dec(b))),
                term(dec("0")),
            ))],
        );
        let outcome = propose_with_test_actor(&t, vec![], &State::default(), &[], &[])
            .expect("the remainder evaluates");
        assert!(
            matches!(outcome, Outcome::Accepted { .. }),
            "{a} % {b}: {outcome:?}"
        );
    }
}

/// A case-bounded check seeds the case from the change, so the remainder
/// it computes uses the change's scale, where the whole check binds the
/// value the state held. With an inexact `%` the two disagreed and a
/// lawful act was refused; exact, they agree.
#[test]
fn a_bounded_check_and_the_whole_check_agree_on_a_remainder() {
    use crate::ir_builder::{and, assert_, implies, invariant, predicate, program};
    let p = program("scales")
        .predicates(vec![
            predicate("A").decimal("k").build(),
            predicate("B").decimal("k").build(),
        ])
        .invariants(vec![invariant(
            "whole_units",
            implies(
                and(vec![claim("A", vec![var("k")]), claim("B", vec![var("k")])]),
                eq(
                    modulo(term(dec("4294967295")), term(var("k"))),
                    term(dec("0")),
                ),
            ),
        )])
        .transformations(vec![transformation(
            "mark",
            params(&["k"]),
            vec![assert_("B", vec![var("k")])],
        )])
        .build();
    let prepared = crate::PreparedProgram::new(p).expect("validates");
    let pre = State::from_claims(vec![claim_instance("A", &[dec_str("1")])]);
    let wide = dec_str("1.0000000000000000000000000000");
    let t = crate::Transition {
        transformation_name: "mark".into(),
        args: vec![wide.clone()],
        actor: crate::kernel_tests::support::test_actor(),
        decided_at: None,
    };
    let decided = prepared
        .decide(&t, &pre, &mut crate::kernel_tests::support::fresh())
        .expect("decides")
        .expect("the act exists");
    let after = pre.with_delta(&[claim_instance("B", &[wide])], &[]);
    let whole =
        crate::derive::eval_invariant(&prepared.program().invariants[0], &after, Some(&pre), &[])
            .expect("evaluates");
    assert!(whole, "the candidate keeps the rule");
    assert!(
        matches!(decided, crate::propose::Decided::Accepted { .. }),
        "{decided:?}"
    );
}

#[test]
fn a_remainder_by_a_computed_divisor_is_exact() {
    // `1 / 3` comes out at 28 digits; rust_decimal 1.43 then gives
    // 0.3219... for this remainder, where it is 0.0000000018446744073709551615.
    let t = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            modulo(
                term(dec("18446744073709551615")),
                div(term(dec("1")), term(dec("3"))),
            ),
            term(dec("0.0000000018446744073709551615")),
        ))],
    );
    let outcome = propose_with_test_actor(&t, vec![], &State::default(), &[], &[])
        .expect("the remainder evaluates");
    assert!(matches!(outcome, Outcome::Accepted { .. }), "{outcome:?}");
}
