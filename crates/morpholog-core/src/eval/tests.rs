use super::*;
use crate::ir::Subject;
use crate::ir_builder::{
    dec, div, max, min, modulo, mul, subj, term, value_of, value_of_with_default, wildcard,
};
use crate::state::{ClaimInstance, State};

/// The extremum picks from a set, so match order must not decide it,
/// and the answer must be the member itself rather than a position.
///
/// Runs both ends over both orderings of the same claims, so a max
/// that depended on iteration order fails one of them.
#[test]
fn an_extremum_picks_the_same_member_whatever_the_match_order() {
    use crate::ir::ExtremumOp;
    let rows = [("2025-01-01", 10), ("2026-01-01", 12), ("2024-06-01", 9)];
    let build = |order: &[usize]| {
        State::from_claims(
            order
                .iter()
                .map(|&i| ClaimInstance {
                    predicate: "Rate".into(),
                    args: vec![
                        EvalValue::Date(rows[i].0.parse().expect("date")),
                        EvalValue::Decimal(rust_decimal::Decimal::from(rows[i].1)),
                    ],
                })
                .collect(),
        )
    };
    let aggregate = |op| ValueExpr::Extremum {
        op,
        value: Box::new(ValueExpr::Term(Term::Var(Var::from("d")))),
        body: Box::new(crate::ir_builder::claim(
            "Rate",
            vec![Term::Var(Var::from("d")), Term::Wildcard],
        )),
    };
    for order in [[0usize, 1, 2], [2, 1, 0], [1, 0, 2]] {
        let state = build(&order);
        let bindings = Bindings::new();
        let ctx = EvalContext::new(
            &state,
            None,
            &bindings,
            None,
            crate::definitions::DefinitionTable::new(&[]),
        );
        assert_eq!(
            eval_value(&aggregate(ExtremumOp::Max), &ctx).expect("max"),
            EvalValue::Date("2026-01-01".parse().expect("date")),
            "max over {order:?}"
        );
        assert_eq!(
            eval_value(&aggregate(ExtremumOp::Min), &ctx).expect("min"),
            EvalValue::Date("2024-06-01".parse().expect("date")),
            "min over {order:?}"
        );
    }
}

/// Validity is a question of kind, never of how many claims happen
/// to match.
///
/// Every candidate is checked, singletons included. Otherwise one
/// unordered match would succeed and two would fail, and admitting a
/// second claim would break a working programme.
#[test]
fn an_unordered_candidate_is_refused_however_many_there_are() {
    use crate::ir::ExtremumOp;
    let unordered = [
        ("subject", EvalValue::Subject(Subject::from("a"))),
        ("bool", EvalValue::Bool(true)),
        (
            "collection",
            EvalValue::Collection(vec![EvalValue::Subject(Subject::from("x"))]),
        ),
    ];
    for (label, first) in unordered {
        for count in [1usize, 2] {
            let state = State::from_claims(
                (0..count)
                    .map(|i| ClaimInstance {
                        predicate: "Thing".into(),
                        args: vec![if i == 0 {
                            first.clone()
                        } else {
                            EvalValue::Subject(Subject::from("b"))
                        }],
                    })
                    .collect(),
            );
            let bindings = Bindings::new();
            let ctx = EvalContext::new(
                &state,
                None,
                &bindings,
                None,
                crate::definitions::DefinitionTable::new(&[]),
            );
            let expr = ValueExpr::Extremum {
                op: ExtremumOp::Max,
                value: Box::new(ValueExpr::Term(Term::Var(Var::from("v")))),
                body: Box::new(crate::ir_builder::claim(
                    "Thing",
                    vec![Term::Var(Var::from("v"))],
                )),
            };
            let err = eval_value(&expr, &ctx).expect_err(&format!("{label} x{count} has no order"));
            assert!(
                err.to_string().contains("ordered kind"),
                "{label} x{count}: {err}"
            );
        }
    }
}

/// Every kind the checker admits must actually evaluate, or the
/// allow-list and the runtime disagree about what is filterable.
#[test]
fn every_ordered_kind_yields_its_largest_member() {
    use crate::ir::ExtremumOp;
    let cases: Vec<(&str, Vec<EvalValue>, EvalValue)> = vec![
        (
            "decimal",
            vec![
                EvalValue::Decimal(rust_decimal::Decimal::from(1)),
                EvalValue::Decimal(rust_decimal::Decimal::from(9)),
            ],
            EvalValue::Decimal(rust_decimal::Decimal::from(9)),
        ),
        (
            "date",
            vec![
                EvalValue::Date("2025-01-01".parse().expect("date")),
                EvalValue::Date("2026-01-01".parse().expect("date")),
            ],
            EvalValue::Date("2026-01-01".parse().expect("date")),
        ),
        (
            "timestamp",
            vec![
                EvalValue::Timestamp("2025-01-01T00:00:00Z".parse().expect("ts")),
                EvalValue::Timestamp("2026-01-01T00:00:00Z".parse().expect("ts")),
            ],
            EvalValue::Timestamp("2026-01-01T00:00:00Z".parse().expect("ts")),
        ),
        (
            "duration",
            vec![
                EvalValue::Duration("PT1H".parse().expect("dur")),
                EvalValue::Duration("PT6H".parse().expect("dur")),
            ],
            EvalValue::Duration("PT6H".parse().expect("dur")),
        ),
        (
            "quantity",
            vec![
                EvalValue::Quantity {
                    amount: rust_decimal::Decimal::from(5),
                    unit: "USD".into(),
                },
                EvalValue::Quantity {
                    amount: rust_decimal::Decimal::from(7),
                    unit: "USD".into(),
                },
            ],
            EvalValue::Quantity {
                amount: rust_decimal::Decimal::from(7),
                unit: "USD".into(),
            },
        ),
    ];
    for (label, values, expected) in cases {
        let state = State::from_claims(
            values
                .into_iter()
                .map(|v| ClaimInstance {
                    predicate: "Thing".into(),
                    args: vec![v],
                })
                .collect(),
        );
        let bindings = Bindings::new();
        let ctx = EvalContext::new(
            &state,
            None,
            &bindings,
            None,
            crate::definitions::DefinitionTable::new(&[]),
        );
        let expr = ValueExpr::Extremum {
            op: ExtremumOp::Max,
            value: Box::new(ValueExpr::Term(Term::Var(Var::from("v")))),
            body: Box::new(crate::ir_builder::claim(
                "Thing",
                vec![Term::Var(Var::from("v"))],
            )),
        };
        assert_eq!(
            eval_value(&expr, &ctx).unwrap_or_else(|e| panic!("{label}: {e}")),
            expected,
            "{label}"
        );
    }
}

/// An empty sum has a typed zero to fall back on; an empty extremum
/// has no answer, and inventing one would let a rule price against a
/// version that does not exist. It names the body so the author can
/// see which selection came up empty.
#[test]
fn an_extremum_over_nothing_refuses_by_name() {
    use crate::ir::ExtremumOp;
    let state = State::from_claims(vec![]);
    let bindings = Bindings::new();
    let ctx = EvalContext::new(
        &state,
        None,
        &bindings,
        None,
        crate::definitions::DefinitionTable::new(&[]),
    );
    let expr = ValueExpr::Extremum {
        op: ExtremumOp::Max,
        value: Box::new(ValueExpr::Term(Term::Var(Var::from("d")))),
        body: Box::new(crate::ir_builder::claim(
            "Rate",
            vec![Term::Var(Var::from("d"))],
        )),
    };
    let err = eval_value(&expr, &ctx).expect_err("an empty max has no value");
    let text = err.to_string();
    assert!(text.contains("matched nothing"), "got: {text}");
    assert!(text.contains("Rate"), "must name the body: {text}");
    assert!(text.contains("require"), "must name the remedy: {text}");
}

/// `claim_matches` and `unify_args` must agree on every verdict, and
/// `unify_args` must extend the base with exactly the new bindings.
#[test]
fn claim_matches_agrees_with_unify_args_and_extends_base() {
    let s = |x: &str| EvalValue::Subject(Subject::from(x));
    let var = |x: &str| Term::Var(Var::from(x));
    let lit = |x: &str| Term::Literal(Value::Subject(x.into()));
    let at = |x: &str| EvalValue::Timestamp(x.parse().expect("timestamp"));
    let transition = Transition {
        transformation_name: "t".into(),
        args: vec![],
        actor: Subject::from("alice"),
        decided_at: Some("2026-11-06T12:00:00Z".parse().expect("timestamp")),
    };
    let mut base = Bindings::new();
    base.insert(Var::from("known"), s("k").into());

    let cases: Vec<(Vec<Term>, Vec<EvalValue>, bool)> = vec![
        (vec![var("x"), var("y")], vec![s("a"), s("b")], true), // fresh vars
        (vec![var("x"), var("x")], vec![s("a"), s("a")], true), // repeated var, consistent
        (vec![var("x"), var("x")], vec![s("a"), s("b")], false), // repeated var, conflict
        (vec![lit("a")], vec![s("a")], true),                   // literal match
        (vec![lit("a")], vec![s("b")], false),                  // literal mismatch
        (vec![Term::Wildcard], vec![s("z")], true),             // wildcard
        (vec![Term::Actor], vec![s("alice")], true),            // actor match
        (vec![Term::Actor], vec![s("bob")], false),             // actor mismatch
        (
            vec![Term::DecidedAt],
            vec![at("2026-11-06T12:00:00Z")],
            true,
        ), // the decision time
        (
            vec![Term::DecidedAt],
            vec![at("2026-11-06T12:00:01Z")],
            false,
        ), // another instant
        (vec![Term::DecidedAt], vec![s("alice")], false),       // another kind
        (vec![var("known")], vec![s("k")], true),               // agrees with base
        (vec![var("known")], vec![s("other")], false),          // conflicts with base
        (vec![var("x"), var("y")], vec![s("a")], false),        // arity mismatch never matches
    ];
    for (pats, vals, expect) in cases {
        let m = claim_matches(&pats, &vals, &base, Some(&transition));
        let u = unify_args(&pats, &vals, &base, Some(&transition));
        assert_eq!(m, u.is_some(), "verdicts disagree on {pats:?}");
        assert_eq!(m, expect, "wrong verdict on {pats:?}");
    }

    // A match extends the base with the new binding and keeps base entries.
    let u = unify_args(&[var("x")], &[s("a")], &base, Some(&transition)).unwrap();
    assert_eq!(u.get(&Var::from("x")).map(|v| &**v), Some(&s("a")));
    assert_eq!(u.get(&Var::from("known")).map(|v| &**v), Some(&s("k")));
}

// Evaluate a literal-only value expression against empty state/bindings.
fn eval_lit(e: &ValueExpr) -> Result<EvalValue, EvalError> {
    let state = State::default();
    let bindings = Bindings::new();
    let ctx = EvalContext::new(
        &state,
        None,
        &bindings,
        None,
        crate::definitions::DefinitionTable::new(&[]),
    );
    eval_value(e, &ctx)
}

#[test]
fn mul_multiplies_decimal_operands_exactly() {
    assert_eq!(
        eval_lit(&mul(term(dec("3")), term(dec("4")))).unwrap(),
        eval_lit(&term(dec("12"))).unwrap(),
    );
}

#[test]
fn div_divides_decimal_operands() {
    assert_eq!(
        eval_lit(&div(term(dec("12")), term(dec("4")))).unwrap(),
        eval_lit(&term(dec("3"))).unwrap(),
    );
}

#[test]
fn div_by_zero_surfaces_division_by_zero() {
    assert!(matches!(
        eval_lit(&div(term(dec("10")), term(dec("0")))),
        Err(EvalError::DivisionByZero)
    ));
}

#[test]
fn modulo_takes_the_decimal_remainder() {
    // 7 % 2 = 1 - the parity case the chess example relies on.
    assert_eq!(
        eval_lit(&modulo(term(dec("7")), term(dec("2")))).unwrap(),
        eval_lit(&term(dec("1"))).unwrap(),
    );
}

#[test]
fn modulo_by_zero_surfaces_division_by_zero() {
    assert!(matches!(
        eval_lit(&modulo(term(dec("10")), term(dec("0")))),
        Err(EvalError::DivisionByZero)
    ));
}

#[test]
fn modulo_rejects_non_decimal_operands() {
    assert!(matches!(
        eval_lit(&modulo(term(subj("x")), term(dec("2")))),
        Err(EvalError::TypeMismatch(_))
    ));
}

#[test]
fn mul_rejects_non_decimal_operands() {
    assert!(matches!(
        eval_lit(&mul(term(subj("x")), term(dec("2")))),
        Err(EvalError::TypeMismatch(_))
    ));
}

#[test]
fn min_takes_the_lesser_operand() {
    assert_eq!(
        eval_lit(&min(term(dec("3")), term(dec("4")))).unwrap(),
        eval_lit(&term(dec("3"))).unwrap(),
    );
}

#[test]
fn max_takes_the_greater_operand() {
    assert_eq!(
        eval_lit(&max(term(dec("3")), term(dec("4")))).unwrap(),
        eval_lit(&term(dec("4"))).unwrap(),
    );
}

#[test]
fn min_rejects_non_decimal_operands() {
    assert!(matches!(
        eval_lit(&min(term(subj("x")), term(dec("2")))),
        Err(EvalError::TypeMismatch(_))
    ));
}

// ValueOf: the candidate selection it shares with `find_claim_matches`.

/// `Price(trade, amount)` claims for the given (trade, amount) rows.
fn price_state(rows: &[(&str, i64)]) -> State {
    State::from_claims(
        rows.iter()
            .map(|(t, amt)| ClaimInstance {
                predicate: "Price".into(),
                args: vec![
                    EvalValue::Subject(Subject::from(*t)),
                    EvalValue::Decimal(Decimal::new(*amt, 0)),
                ],
            })
            .collect(),
    )
}

fn eval_in(
    e: &ValueExpr,
    state: &State,
    transition: Option<&Transition>,
) -> Result<EvalValue, EvalError> {
    let bindings = Bindings::new();
    let ctx = EvalContext::new(
        state,
        None,
        &bindings,
        transition,
        crate::definitions::DefinitionTable::new(&[]),
    );
    eval_value(e, &ctx)
}

#[test]
fn value_of_single_match_returns_wildcard_value() {
    // Grounded arg 0 (`t1`) narrows via the argument-position index
    // (the `Indexed` candidate branch); the wildcard at arg 1 is the
    // value read back.
    let state = price_state(&[("t1", 100), ("t2", 200)]);
    assert_eq!(
        eval_in(
            &value_of("Price", vec![subj("t1"), wildcard()]),
            &state,
            None
        ),
        Ok(EvalValue::Decimal(Decimal::new(100, 0))),
    );
}

#[test]
fn value_of_full_scan_branch_single_match() {
    // No grounded arg, so `select_candidates` takes the `All` branch
    // (full predicate scan). A single claim resolves uniquely.
    let state = State::from_claims(vec![ClaimInstance {
        predicate: "Singleton".into(),
        args: vec![EvalValue::Decimal(Decimal::new(7, 0))],
    }]);
    assert_eq!(
        eval_in(&value_of("Singleton", vec![wildcard()]), &state, None),
        Ok(EvalValue::Decimal(Decimal::new(7, 0))),
    );
}

#[test]
fn value_of_zero_matches_uses_default() {
    let state = price_state(&[("t1", 100)]);
    assert_eq!(
        eval_in(
            &value_of_with_default("Price", vec![subj("absent"), wildcard()], term(dec("42")),),
            &state,
            None,
        ),
        Ok(EvalValue::Decimal(Decimal::new(42, 0))),
    );
}

#[test]
fn value_of_zero_matches_without_default_errors() {
    let state = price_state(&[("t1", 100)]);
    assert_eq!(
        eval_in(
            &value_of("Price", vec![subj("absent"), wildcard()]),
            &state,
            None
        ),
        Err(EvalError::ValueOfZeroMatches("Price".to_string())),
    );
}

#[test]
fn value_of_multiple_matches_errors() {
    // Two Price claims share arg 0 `t1`, so the wildcard at arg 1
    // matches both - the functional-lookup contract is violated.
    let state = price_state(&[("t1", 100), ("t1", 200)]);
    assert_eq!(
        eval_in(
            &value_of("Price", vec![subj("t1"), wildcard()]),
            &state,
            None
        ),
        Err(EvalError::ValueOfMultipleMatches("Price".to_string())),
    );
}

#[test]
fn value_of_unbound_actor_errors_position_independently() {
    // A ground arg before `actor` could short-circuit to "no matches";
    // an unbound actor must still surface as `UnboundActor`.
    let state = price_state(&[("t1", 100)]);
    let e = value_of("Triple", vec![subj("absent"), Term::Actor, wildcard()]);
    assert_eq!(eval_in(&e, &state, None), Err(EvalError::UnboundActor));
}

/// A body run with no decision time to give it, as by an offline tool,
/// refuses wherever `decided_at` sits, as `actor` does.
#[test]
fn value_of_unbound_decision_time_errors_position_independently() {
    let state = price_state(&[("t1", 100)]);
    let e = value_of("Triple", vec![subj("absent"), Term::DecidedAt, wildcard()]);
    assert_eq!(
        eval_in(&e, &state, None),
        Err(EvalError::UnboundDecisionTime)
    );
    let undated = Transition {
        transformation_name: "t".into(),
        args: vec![],
        actor: Subject::from("alice"),
        decided_at: None,
    };
    assert_eq!(
        eval_in(&e, &state, Some(&undated)),
        Err(EvalError::UnboundDecisionTime)
    );
}

// matching_claims: the retract path's claim lookup. Same indexed
// narrowing as find_claim_matches, returning the matched claims.

fn matched_for(state: &State, args: Vec<Term>) -> Vec<ClaimInstance> {
    let bindings = Bindings::new();
    let ctx = EvalContext::new(
        state,
        None,
        &bindings,
        None,
        crate::definitions::DefinitionTable::new(&[]),
    );
    matching_claims(&"Price".into(), &args, &ctx).expect("matching_claims")
}

#[test]
fn matching_claims_narrows_by_ground_arg() {
    // Ground arg 0 selects only that subject's claims (the Indexed
    // branch); the wildcard at arg 1 does not constrain.
    let state = price_state(&[("t1", 100), ("t1", 150), ("t2", 200)]);
    let matched = matched_for(&state, vec![subj("t1"), wildcard()]);
    assert_eq!(matched.len(), 2);
    assert!(
        matched
            .iter()
            .all(|c| c.args[0] == EvalValue::Subject(Subject::from("t1")))
    );
}

#[test]
fn matching_claims_full_scan_all_wildcards() {
    // No ground arg: the All branch returns every claim of the
    // predicate.
    let state = price_state(&[("t1", 100), ("t2", 200)]);
    assert_eq!(matched_for(&state, vec![wildcard(), wildcard()]).len(), 2);
}

#[test]
fn matching_claims_no_match_is_empty() {
    let state = price_state(&[("t1", 100)]);
    assert!(matched_for(&state, vec![subj("absent"), wildcard()]).is_empty());
}

#[test]
fn matching_claims_unbound_actor_errors() {
    // On the retract path too, an unbound `Term::Actor` arg is an
    // error, not a silent no-match.
    let state = price_state(&[("t1", 100)]);
    let bindings = Bindings::new();
    let ctx = EvalContext::new(
        &state,
        None,
        &bindings,
        None,
        crate::definitions::DefinitionTable::new(&[]),
    );
    assert_eq!(
        matching_claims(&"Price".into(), &[Term::Actor, wildcard()], &ctx),
        Err(EvalError::UnboundActor),
    );
}

mod eval_value_over {
    use crate::eval::{EvalError, eval_value_over};
    use crate::ir::ValueExpr;
    use crate::ir_builder::{add, claim, dec, div, sum, term, var};
    use crate::state::EvalValue;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn decimal(s: &str) -> EvalValue {
        EvalValue::Decimal(Decimal::from_str(s).unwrap())
    }

    fn total() -> ValueExpr {
        sum(var("p"), claim("Price", vec![var("p")]))
    }

    fn range() -> EvalError {
        EvalError::ArithOutOfRange("a sum's own error".to_string())
    }

    /// The kernel evaluates the left side first and stops, so a division
    /// by zero there wins over a sum on the right that cannot be added.
    #[test]
    fn the_left_error_wins_over_a_failing_sum_on_the_right() {
        let expr = add(div(term(dec("1")), term(dec("0"))), total());
        assert_eq!(
            eval_value_over(&expr, &std::collections::HashMap::new(), &[Err(range())]),
            Some(Err(EvalError::DivisionByZero))
        );
        let expr = add(total(), div(term(dec("1")), term(dec("0"))));
        assert_eq!(
            eval_value_over(&expr, &std::collections::HashMap::new(), &[Err(range())]),
            Some(Err(range()))
        );
    }

    /// Two sums that read alike are two nodes, each given its own result.
    #[test]
    fn each_sum_takes_the_result_given_for_it() {
        let expr = div(total(), total());
        let got = |a: &str, b: &str| {
            eval_value_over(
                &expr,
                &std::collections::HashMap::new(),
                &[Ok(decimal(a)), Ok(decimal(b))],
            )
        };
        assert_eq!(got("6", "3"), Some(Ok(decimal("2"))));
        assert_eq!(got("3", "6"), Some(Ok(decimal("0.5"))));
    }

    #[test]
    fn bindings_and_literals_evaluate_as_the_kernel_does() {
        let bindings: std::collections::HashMap<_, _> =
            [(crate::ir::Var::from("x"), decimal("1.5"))]
                .into_iter()
                .collect();
        let expr = crate::ir_builder::mul(term(var("x")), term(dec("0.5")));
        assert_eq!(
            eval_value_over(&expr, &bindings, &[]),
            Some(Ok(decimal("0.75")))
        );
        let bindings: std::collections::HashMap<_, _> = [(
            crate::ir::Var::from("x"),
            decimal("0.0000000000000000000000000001"),
        )]
        .into_iter()
        .collect();
        // Past 28 places the product is exact, not refused.
        let Some(Ok(EvalValue::Fraction(n))) = eval_value_over(&expr, &bindings, &[]) else {
            panic!("an exact product");
        };
        assert_eq!(n.value().to_string(), "1/20000000000000000000000000000");
    }

    /// No result for a sum, or a node that reads state another way, is
    /// not evaluated against an empty state.
    #[test]
    fn an_expression_it_cannot_evaluate_alone_is_refused() {
        assert_eq!(
            eval_value_over(&total(), &std::collections::HashMap::new(), &[]),
            None
        );
        let lookup = ValueExpr::ValueOf {
            predicate: "Price".into(),
            args: vec![var("p")],
            extract: 0,
            default: None,
        };
        assert_eq!(
            eval_value_over(&lookup, &std::collections::HashMap::new(), &[]),
            None
        );
    }
}

/// `+`, `-` and `*` give the exact result or refuse; they never round. A
/// result that fits keeps the digits rust_decimal gives it, so nothing a
/// rule decides today on ordinary figures changes.
mod exact_arithmetic {
    use super::*;
    use crate::ir_builder::{add, round, sub};
    use rust_decimal::Decimal;

    fn lit(s: &str) -> ValueExpr {
        term(dec(s))
    }

    fn eval(expr: &ValueExpr) -> Result<EvalValue, EvalError> {
        eval_value_over(expr, &std::collections::HashMap::new(), &[])
            .expect("a closed expression evaluates")
    }

    fn ok(expr: &ValueExpr) -> Decimal {
        match eval(expr) {
            Ok(EvalValue::Decimal(d)) => d,
            other => panic!("expected a decimal: {other:?}"),
        }
    }

    /// The exact value no decimal holds, as `numerator/denominator`.
    fn fraction(expr: &ValueExpr) -> String {
        match eval(expr) {
            Ok(EvalValue::Fraction(n)) => n.value().to_string(),
            other => panic!("expected an exact fraction: {other:?}"),
        }
    }

    const MAX: &str = "79228162514264337593543950335";

    /// A result no decimal holds is exact, never rounded.
    #[test]
    fn a_result_no_decimal_holds_is_exact_not_rounded() {
        assert_eq!(
            fraction(&mul(lit("0.0000000000000000000000000001"), lit("0.5"))),
            "1/20000000000000000000000000000"
        );
        assert_eq!(
            fraction(&add(lit(MAX), lit("0.4"))),
            "396140812571321687967719751677/5"
        );
        assert_eq!(
            fraction(&sub(lit(MAX), lit("-0.4"))),
            "396140812571321687967719751677/5"
        );
        // Ten decimals times ten decimals with ten integer digits: the
        // exact product needs thirty significant digits.
        assert_eq!(
            fraction(&mul(lit("0.9876543219"), lit("9876543210.9876543219"))),
            "975461058776406035856774881961/100000000000000000000"
        );
    }

    /// The product of the two mantissas is the most negative i128, whose
    /// magnitude no i128 holds: the fast path must hand it on, not panic
    /// or wave a rounded figure through.
    #[test]
    fn a_product_at_the_most_negative_i128_is_exact() {
        assert_eq!(
            fraction(&mul(
                lit("-922337203.6854775808"),
                lit("1844674407.3709551616"),
            )),
            "-162259276829213363391578010288128/95367431640625"
        );
    }

    #[test]
    fn an_exact_result_keeps_its_digits() {
        assert_eq!(ok(&add(lit("1.10"), lit("0.00"))).to_string(), "1.10");
        assert_eq!(ok(&mul(lit("1.5"), lit("2"))).to_string(), "3.0");
        assert_eq!(ok(&sub(lit("10"), lit("0.25"))).to_string(), "9.75");
        assert_eq!(
            ok(&mul(lit("0.1234"), lit("12345.678"))).to_string(),
            "1523.4566652"
        );
    }

    /// A product whose raw scale is past 28 but whose value is exact once
    /// trailing zeros go: two values written at scale 19 that multiply to 2.
    #[test]
    fn a_result_exact_after_dropping_trailing_zeros_is_accepted() {
        let two = ok(&mul(
            lit("2.0000000000000000000"),
            lit("1.0000000000000000000"),
        ));
        assert_eq!(two, Decimal::from(2));
        assert_eq!(
            ok(&mul(lit(MAX), lit("1.0000000000000000000"))),
            Decimal::from_str_exact(MAX).unwrap()
        );
    }

    /// Past 28 places ordinary decimal arithmetic rounds. Where that
    /// rounding drops only zeros its digits are kept, as before; where it
    /// drops a digit the result is the exact fraction.
    #[test]
    fn past_28_places_ordinary_digits_are_kept_only_when_exact() {
        assert_eq!(
            ok(&mul(lit("0.00000000000000001"), lit("1.000000000000"))).to_string(),
            "0.0000000000000000100000000000"
        );
        assert_eq!(
            fraction(&mul(lit("0.00000000000000003"), lit("0.000000000007"))),
            "21/100000000000000000000000000000"
        );
    }

    /// Division is exact too: a quotient that does not terminate is a
    /// fraction, and one that does is a decimal.
    #[test]
    fn division_is_exact() {
        assert_eq!(fraction(&div(lit("1"), lit("3"))), "1/3");
        assert_eq!(ok(&div(lit("1"), lit("8"))).to_string(), "0.125");
    }

    /// `round` is the nearest multiple, exactly, whether or not a decimal
    /// holds it: only keeping it asks for a decimal.
    #[test]
    fn round_is_the_exact_nearest_multiple() {
        assert_eq!(
            ok(&round(lit("60000000000000000000000000000"), lit(MAX))),
            Decimal::from_str_exact(MAX).unwrap()
        );
        assert_eq!(
            ok(&round(
                lit("50000000000000000000000000000"),
                lit("40000000000000000000000000000")
            ))
            .to_string(),
            "40000000000000000000000000000"
        );
        assert_eq!(ok(&round(lit("2.345"), lit("0.01"))).to_string(), "2.35");
        assert_eq!(ok(&round(lit("-2.345"), lit("0.01"))).to_string(), "-2.35");
        assert_eq!(
            ok(&round(lit("8"), lit("0.0000000000000000000000000001"))).to_string(),
            "8"
        );
        // The nearest multiple of 0.3 here has a tenth and 29 digits.
        assert_eq!(
            fraction(&round(lit("79228162514264337593543950334"), lit("0.3"))),
            "792281625142643375935439503341/10"
        );
        // The selected multiple is the most negative i128 in units.
        assert_eq!(
            fraction(&round(
                lit("-17014118346046923173168730371"),
                lit("3961408125713216879.6771975168"),
            )),
            "-166153499473114484112975882535043072/9765625"
        );
        // A quantum no decimal holds gives its own multiples.
        assert_eq!(fraction(&round(lit("0.5"), div(lit("1"), lit("3")))), "2/3");
    }
}

/// `KINDS` is exactly the names `kind` returns: one of each error, every
/// name once, nothing listed that no error has.
#[test]
fn every_kernel_error_has_one_published_kind() {
    use crate::ir::PredicateArgKind;
    let every = [
        EvalError::UnboundVariable(String::new()),
        EvalError::TypeMismatch(String::new()),
        EvalError::ValueOfZeroMatches(String::new()),
        EvalError::ValueOfMultipleMatches(String::new()),
        EvalError::UnboundActor,
        EvalError::UnboundDecisionTime,
        EvalError::PreStateUnavailable,
        EvalError::SubjectSourceExhausted,
        EvalError::DivisionByZero,
        EvalError::RoundQuantumNotPositive(String::new()),
        EvalError::PeriodSpanNotPositive {
            builtin: "periods",
            span: String::new(),
        },
        EvalError::PeriodIndexNotWhole(String::new()),
        EvalError::ArithOutOfRange(String::new()),
        EvalError::EmptyExtremum {
            op: "max",
            body: String::new(),
        },
        EvalError::UnknownDefinition(String::new()),
        EvalError::ClaimKindMismatch {
            predicate: String::new(),
            field: String::new(),
            declared: PredicateArgKind::Date,
            found: PredicateArgKind::Subject,
        },
        EvalError::ArgumentKindMismatch {
            transformation: String::new(),
            parameter: String::new(),
            declared: PredicateArgKind::Bool,
            found: PredicateArgKind::Decimal,
        },
        EvalError::ArgumentRowMismatch {
            transformation: String::new(),
            parameter: String::new(),
            row: 0,
            problem: String::new(),
        },
        EvalError::IntentKindMismatch {
            intent: String::new(),
            field: String::new(),
            declared: PredicateArgKind::Date,
            found: PredicateArgKind::Subject,
        },
    ];
    let named: Vec<&str> = every.iter().map(EvalError::kind).collect();
    assert_eq!(named, EvalError::KINDS);
}

/// `%` against integer arithmetic: each pair counted in units at the
/// larger scale, the integer remainder taken with the dividend's sign.
/// Mantissas at the edges of 64 and 96 bits, every scale, both signs. The
/// result equals the reference, fits, and where rust_decimal's own
/// remainder is right it is kept as written.
#[test]
fn remainder_matches_integer_arithmetic() {
    use num_bigint::BigInt;
    let mantissas: [i128; 9] = [
        1,
        7,
        (1 << 64) - 1,
        1 << 64,
        4_294_967_295,
        10i128.pow(20),
        (1 << 95) + 12345,
        (1 << 96) - 1,
        999_999_999_999_999_999_999_999_999,
    ];
    let mut values = Vec::new();
    for m in mantissas {
        for scale in [0u32, 1, 9, 18, 19, 20, 27, 28] {
            for m in [m, -m] {
                values.push(Decimal::from_i128_with_scale(m, scale));
            }
        }
    }
    let (mut checked, mut corrected) = (0, 0);
    for &a in &values {
        for &b in &values {
            let scale = a.scale().max(b.scale());
            let at =
                |d: Decimal| BigInt::from(d.mantissa()) * BigInt::from(10).pow(scale - d.scale());
            let reference = at(a) % at(b);
            let got =
                match numeric_arith(ArithOp::Mod, &EvalValue::Decimal(a), &EvalValue::Decimal(b)) {
                    Ok(EvalValue::Decimal(got)) => got,
                    other => panic!("{a} % {b}: a remainder is always a decimal, got {other:?}"),
                };
            assert_eq!(at(got), reference, "{a} % {b} gave {got}");
            // Where the units fit an i128, the remainder keeps the digits
            // ordinary decimal arithmetic gives.
            let fits = i128::try_from(at(a)).is_ok() && i128::try_from(at(b)).is_ok();
            match a.checked_rem(b) {
                Some(r) if at(r) == reference && fits => {
                    assert_eq!(got.serialize(), r.serialize(), "{a} % {b} kept its digits");
                }
                _ => corrected += 1,
            }
            checked += 1;
        }
    }
    assert!(
        corrected > 0,
        "the pairs reach rust_decimal's wrong remainders"
    );
    assert!(checked > 20_000, "pairs checked: {checked}");
}

#[test]
fn remainder_by_zero_keeps_its_name() {
    for a in [
        Decimal::ZERO,
        Decimal::MAX,
        Decimal::from_i128_with_scale(-5, 28),
    ] {
        for zero in [Decimal::ZERO, Decimal::from_i128_with_scale(0, 28)] {
            assert_eq!(
                numeric_arith(
                    ArithOp::Mod,
                    &EvalValue::Decimal(a),
                    &EvalValue::Decimal(zero)
                ),
                Err(EvalError::DivisionByZero)
            );
        }
    }
}

/// Every row lands in one bucket, so only the comparison tells them apart.
#[derive(Clone, Default)]
struct AllCollide;

impl std::hash::BuildHasher for AllCollide {
    type Hasher = Self;
    fn build_hasher(&self) -> Self {
        Self
    }
}

impl std::hash::Hasher for AllCollide {
    fn finish(&self) -> u64 {
        0
    }
    fn write(&mut self, _: &[u8]) {}
}

/// A call's matches are kept once each, in the order they came and as
/// first written, below the size that is looked up by hash and above it.
#[test]
fn equal_matches_are_kept_once_as_first_written() {
    fn kept<S: std::hash::BuildHasher + Clone + Default>(
        args: &[Term],
        rows: &[Bindings],
    ) -> Vec<String> {
        let caller = Bindings::new();
        let mut distinct = super::Distinct::<S>::over(args, &caller);
        for row in rows {
            distinct.add(row.clone());
        }
        let shown = |row: &Bindings| {
            let EvalValue::Decimal(d) = &*row[&Var::from("q")] else {
                panic!("a decimal: {row:?}");
            };
            format!("{:?} {d}", *row[&Var::from("s")])
        };
        distinct.rows.iter().map(shown).collect()
    }
    let args = [Term::Var(Var::from("s")), Term::Var(Var::from("q"))];
    for size in [1, 2, 7, 8, 9, 10, 40] {
        // Each figure twice, as `n` and `n.0`, for each of two subjects.
        let rows: Vec<Bindings> = (0..size)
            .flat_map(|n| [format!("{n}"), format!("{n}.0")])
            .flat_map(|q| ["a", "b"].map(|s| (s, q.clone())))
            .map(|(s, q)| {
                let q = EvalValue::Decimal(q.parse().expect("a decimal"));
                Bindings::from([
                    (Var::from("s"), EvalValue::Subject(Subject::from(s)).into()),
                    (Var::from("q"), q.into()),
                ])
            })
            .collect();
        let expected: Vec<String> = (0..size)
            .flat_map(|n| ["a", "b"].map(|s| format!("{:?} {n}", EvalValue::Subject(s.into()))))
            .collect();
        assert_eq!(kept::<super::ArgHasher>(&args, &rows), expected, "{size}");
        assert_eq!(
            kept::<AllCollide>(&args, &rows),
            expected,
            "{size}, colliding"
        );
    }
}
