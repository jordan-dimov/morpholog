//! A sum of exact terms is held to a budget on the common denominator of
//! its terms, which is the same in every order. The attacker modelled is
//! a proposer who chooses the values and the order the claims arrive in,
//! to make admission expensive or to make it depend on that order.

use crate::ir_builder::{claim, div, eq, params, require, sum, term, transformation, var};
use crate::kernel_tests::support::{claim_instance, dec, propose_with_test_actor, qty, subj};
use crate::{ClaimInstance, EvalError, EvalValue, Outcome, State};

fn primes(below: i64) -> Vec<i64> {
    (2..below)
        .filter(|n| (2..).take_while(|f| f * f <= *n).all(|f| n % f != 0))
        .collect()
}

/// `Term(s, n, d)` claims for each `(n, d)`, with subjects numbered in
/// the order given, so the order given is the order they sort in.
fn terms(values: &[(EvalValue, EvalValue)]) -> Vec<ClaimInstance> {
    values
        .iter()
        .enumerate()
        .map(|(i, (n, d))| {
            claim_instance("Term", &[subj(&format!("s{i:05}")), n.clone(), d.clone()])
        })
        .collect()
}

/// Whether `sum(n / d | Term(s, n, d)) = 0` holds.
fn total_is_zero(claims: Vec<ClaimInstance>) -> Result<Outcome, EvalError> {
    let t = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            sum(
                div(term(var("n")), term(var("d"))),
                claim("Term", vec![var("s"), var("n"), var("d")]),
            ),
            term(crate::ir_builder::dec("0")),
        ))],
    );
    propose_with_test_actor(&t, vec![], &State::from_claims(claims), &[], &[])
}

/// +1/p and -1/p for every prime below 4000, whose product passes 4096
/// bits: in the grouped order every positive comes first, in the paired
/// order each +1/p is followed by its -1/p.
fn cancelling(grouped: bool) -> Vec<(EvalValue, EvalValue)> {
    let ps = primes(4000);
    if grouped {
        ps.iter()
            .map(|&p| (dec(1), dec(p)))
            .chain(ps.iter().map(|&p| (dec(-1), dec(p))))
            .collect()
    } else {
        ps.iter()
            .flat_map(|&p| [(dec(1), dec(p)), (dec(-1), dec(p))])
            .collect()
    }
}

fn is_sum_budget(e: &EvalError) -> bool {
    matches!(e, EvalError::ArithOutOfRange(m) if m.contains("common denominator"))
}

#[test]
fn a_sum_past_the_denominator_budget_errs_in_every_order_though_it_totals_zero() {
    let grouped = cancelling(true);
    let mut reversed = grouped.clone();
    reversed.reverse();
    for (name, values) in [
        ("grouped", grouped),
        ("reversed", reversed),
        ("paired", cancelling(false)),
    ] {
        let err = total_is_zero(terms(&values)).expect_err(name);
        assert!(is_sum_budget(&err), "{name}: {err:?}");
    }
}

#[test]
fn a_terms_own_error_outranks_the_denominator_budget() {
    // The budget is passed early; a later term divides by zero, or is a
    // quantity among decimals. That term's error is the one reported, in
    // whichever place it sorts.
    let base = cancelling(true);
    for bad in [(dec(1), dec(0)), (qty("1", "USD"), dec(1))] {
        for at in [0, base.len() / 2, base.len()] {
            let mut values = base.clone();
            values.insert(at, bad.clone());
            let err = total_is_zero(terms(&values)).expect_err("an error");
            assert!(
                !is_sum_budget(&err),
                "the term at {at} must name its own error, got {err:?}"
            );
            assert!(
                matches!(err, EvalError::DivisionByZero | EvalError::TypeMismatch(_)),
                "{err:?}"
            );
        }
    }
}

#[test]
fn a_sum_within_the_budget_is_exact_whatever_its_partial_totals() {
    // 1/p and -1/p over primes below 300: the grouped partial totals
    // reach 2,766 bits of denominator, the paired ones a few. Both are
    // within the budget and total exactly zero.
    for grouped in [true, false] {
        let ps = primes(300);
        let values: Vec<_> = if grouped {
            ps.iter()
                .map(|&p| (dec(1), dec(p)))
                .chain(ps.iter().map(|&p| (dec(-1), dec(p))))
                .collect()
        } else {
            ps.iter()
                .flat_map(|&p| [(dec(1), dec(p)), (dec(-1), dec(p))])
                .collect()
        };
        let outcome = total_is_zero(terms(&values)).expect("within the budget");
        assert!(matches!(outcome, Outcome::Accepted { .. }), "{outcome:?}");
    }
}
