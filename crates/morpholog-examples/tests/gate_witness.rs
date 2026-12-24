//! A refused gate carries the bindings its failing part was judged under,
//! as an invariant refusal carries the bindings at the violation. One
//! descent names the failing part and the bindings, so the trace, the
//! refusal and a dry run (`explain`) say the same values.
//!
//! What a gate witness is: the parameters, what earlier statements bound,
//! and what the conjuncts before the failing one bound under the first
//! surviving context. It is the context the diagnosis was made in, not
//! every way the gate could have held. The actor is not among them.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;
use common::{dec, subj, subjects};
use morpholog_core::{
    EvalValue, Outcome, Prop, Rejection, RejectionReason, State, Stmt, TraceEntry, TracedProposal,
    Transition, Verdict, WitnessBinding,
};
use morpholog_surface::parse_program;
use morpholog_test_support::{claim_instance, explain, propose, propose_with_trace};

const DESK: &str = r#"
program desk
predicate Mandate(trader: Subject, instrument: Subject, max_qty: Decimal)
predicate Price(instrument: Subject, px: Decimal)
predicate Approved(instrument: Subject, max_qty: Decimal)
predicate Order(order: Subject, instrument: Subject, qty: Decimal)
define priced_within(instrument, qty):
    Price(instrument, px) and qty <= px
transformation place(instrument, qty):
    require within_mandate: Mandate(actor, instrument, max_qty) and qty <= max_qty
    let order = new Subject()
    admit Order(order, instrument, qty)
transformation quote(instrument, qty):
    require priced: priced_within(instrument, qty)
    let order = new Subject()
    admit Order(order, instrument, qty)
transformation reprice(instrument, qty):
    bind current: Price(instrument, px)
    let order = new Subject()
    admit Order(order, instrument, qty)
transformation place_all(instruments, qty):
    for instrument in instruments:
        bind current: Price(instrument, px)
        require priced: qty <= px
transformation place_books(books, qty):
    for book in books:
        for instrument in book:
            require priced: priced_within(instrument, qty)
transformation place_approved(instrument, qty):
    require approved: Mandate(actor, instrument, max_qty) and Approved(instrument, max_qty)
    let order = new Subject()
    admit Order(order, instrument, qty)
"#;

fn desk() -> morpholog_core::Program {
    let p = parse_program(DESK).expect("parses");
    p.validate().expect("validates");
    p
}

fn transition(name: &str, args: Vec<EvalValue>) -> Transition {
    Transition {
        transformation_name: name.into(),
        args,
        actor: "trader_t".into(),
        decided_at: None,
    }
}

fn refusal(state: &State, t: &Transition) -> RejectionReason {
    match propose(&desk(), t, state, &mut subjects(["o1"])).expect("no kernel error") {
        Outcome::Rejected { reason } => reason,
        Outcome::Accepted { .. } => panic!("expected a refusal"),
    }
}

fn vars(witness: &[WitnessBinding]) -> Vec<&str> {
    witness.iter().map(|w| w.var.as_str()).collect()
}

fn value<'a>(witness: &'a [WitnessBinding], var: &str) -> &'a EvalValue {
    &witness
        .iter()
        .find(|w| w.var.as_str() == var)
        .unwrap()
        .value
}

#[test]
fn a_failing_conjunct_carries_what_the_conjuncts_before_it_bound() {
    let state = State::from_claims(vec![claim_instance(
        "Mandate",
        &[subj("trader_t"), subj("power_q1"), dec(50)],
    )]);
    let reason = refusal(
        &state,
        &transition("place", vec![subj("power_q1"), dec(60)]),
    );
    let RejectionReason::Require { name, witness, .. } = &reason else {
        panic!("{reason:?}");
    };
    assert_eq!(name.as_ref().unwrap().as_str(), "within_mandate");
    assert_eq!(
        vars(witness),
        ["instrument", "max_qty", "qty"],
        "sorted, actor apart"
    );
    assert_eq!(value(witness, "max_qty"), &dec(50));
    assert_eq!(value(witness, "qty"), &dec(60));
}

#[test]
fn a_gate_failing_on_its_first_claim_carries_the_bindings_it_started_from() {
    let reason = refusal(
        &State::default(),
        &transition("place", vec![subj("power_q1"), dec(60)]),
    );
    let RejectionReason::Require { witness, .. } = &reason else {
        panic!("{reason:?}");
    };
    assert_eq!(vars(witness), ["instrument", "qty"]);
}

#[test]
fn inside_a_definition_the_witness_names_the_bodys_parameters() {
    let state = State::from_claims(vec![claim_instance("Price", &[subj("power_q1"), dec(40)])]);
    let reason = refusal(
        &state,
        &transition("quote", vec![subj("power_q1"), dec(60)]),
    );
    let RejectionReason::Require { witness, .. } = &reason else {
        panic!("{reason:?}");
    };
    assert_eq!(vars(witness), ["instrument", "px", "qty"]);
    assert_eq!(value(witness, "px"), &dec(40));
}

#[test]
fn a_bind_matching_nothing_carries_the_bindings_it_started_from() {
    let reason = refusal(
        &State::default(),
        &transition("reprice", vec![subj("power_q1"), dec(1)]),
    );
    let RejectionReason::BindNone { name, witness, .. } = &reason else {
        panic!("{reason:?}");
    };
    assert_eq!(name.as_ref().unwrap().as_str(), "current");
    assert_eq!(vars(witness), ["instrument", "qty"]);
}

/// Two mandates survive the first conjunct and both fail the second: the
/// walk diagnoses under the first surviving context, and the witness,
/// the trace's failing part and the refusal agree on that one context.
#[test]
fn with_several_surviving_contexts_the_witness_and_the_trace_blame_the_same_one() {
    let state = State::from_claims(vec![
        claim_instance("Mandate", &[subj("trader_t"), subj("power_q1"), dec(50)]),
        claim_instance("Mandate", &[subj("trader_t"), subj("power_q1"), dec(70)]),
    ]);
    let t = transition("place", vec![subj("power_q1"), dec(80)]);
    let TracedProposal::Completed { outcome, trace } =
        propose_with_trace(&desk(), &t, &state, &mut subjects(["o1"]))
    else {
        panic!("kernel error");
    };
    let Outcome::Rejected {
        reason: RejectionReason::Require { witness, .. },
    } = &outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(
        witness
            .iter()
            .filter(|w| w.var.as_str() == "max_qty")
            .count(),
        1,
        "one context, not both: {witness:?}"
    );
    let blamed = value(witness, "max_qty");
    assert!([dec(50), dec(70)].contains(blamed), "{blamed:?}");
    let failing = trace.iter().find_map(|e| match e {
        TraceEntry::Require {
            outcome:
                morpholog_core::RequireOutcome::Rejected {
                    failing_sub_expression,
                    directly_missing_claims,
                    ..
                },
            ..
        } => Some((
            failing_sub_expression.clone(),
            directly_missing_claims.len(),
        )),
        _ => None,
    });
    assert_eq!(
        failing,
        Some((Some("qty <= max_qty".to_string()), 0)),
        "the comparison is blamed and no claim is missing"
    );
    // The same state and the same proposal blame the same context again.
    assert_eq!(
        refusal(&state, &t),
        outcome_reason(&outcome),
        "deterministic across runs"
    );
}

fn outcome_reason(outcome: &Outcome) -> RejectionReason {
    match outcome {
        Outcome::Rejected { reason } => reason.clone(),
        Outcome::Accepted { .. } => panic!("accepted"),
    }
}

/// A dry run says the values a refusal would, from the same pre-state
/// and the same subject sequence: no second walk, no second decision.
#[test]
fn explain_carries_the_witness_a_refusal_would() {
    let state = State::from_claims(vec![claim_instance(
        "Mandate",
        &[subj("trader_t"), subj("power_q1"), dec(50)],
    )]);
    let t = transition("place", vec![subj("power_q1"), dec(60)]);
    let explanation = explain(&desk(), &t, &state, &mut subjects(["o1"]));
    let Verdict::Rejected(Rejection::Gate(gate)) = &explanation.verdict else {
        panic!("{explanation:?}");
    };
    let RejectionReason::Require { witness, .. } = refusal(&state, &t) else {
        panic!("not a gate refusal");
    };
    assert_eq!(gate.witness, witness);
    assert_eq!(gate.rule.as_deref(), Some("within_mandate"));
}

/// Two mandates survive the first conjunct and a positive claim kills
/// both: the missing claim is resolved under the same context the witness
/// names.
#[test]
fn the_missing_claim_is_resolved_under_the_context_the_witness_names() {
    let state = State::from_claims(vec![
        claim_instance("Mandate", &[subj("trader_t"), subj("power_q1"), dec(50)]),
        claim_instance("Mandate", &[subj("trader_t"), subj("power_q1"), dec(70)]),
    ]);
    let t = transition("place_approved", vec![subj("power_q1"), dec(10)]);
    let TracedProposal::Completed { outcome, trace } =
        propose_with_trace(&desk(), &t, &state, &mut subjects(["o1"]))
    else {
        panic!("kernel error");
    };
    let Outcome::Rejected {
        reason: RejectionReason::Require { witness, .. },
    } = &outcome
    else {
        panic!("{outcome:?}");
    };
    let blamed = value(witness, "max_qty");
    let EvalValue::Decimal(blamed_qty) = blamed else {
        panic!("{blamed:?}");
    };
    let other = if *blamed_qty == 50.into() { "70" } else { "50" };
    let missing = trace
        .iter()
        .find_map(|e| match e {
            TraceEntry::Require {
                outcome:
                    morpholog_core::RequireOutcome::Rejected {
                        directly_missing_claims,
                        ..
                    },
                ..
            } => Some(directly_missing_claims.clone()),
            _ => None,
        })
        .expect("the refusing gate is in the trace");
    assert_eq!(missing.len(), 1, "{missing:?}");
    assert_eq!(missing[0].predicate.as_str(), "Approved");
    assert!(
        missing[0].rendered.contains(&blamed_qty.to_string())
            && !missing[0].rendered.contains(other),
        "the missing claim is resolved under the witness's context: {} vs {blamed_qty}",
        missing[0].rendered
    );
}

// ============================================================
// The two values the failing comparison compared
// ============================================================

use morpholog_core::Compared;

fn compared_of(reason: &RejectionReason) -> Option<Compared> {
    reason.compared().0.cloned()
}

/// A gate failing at a comparison carries the two values it compared,
/// under the bindings the witness names, and the operator as the source
/// spells it.
#[test]
fn a_failing_comparison_carries_its_two_values() {
    let state = State::from_claims(vec![claim_instance(
        "Mandate",
        &[subj("trader_t"), subj("power_q1"), dec(50)],
    )]);
    let reason = refusal(
        &state,
        &transition("place", vec![subj("power_q1"), dec(60)]),
    );
    assert_eq!(
        compared_of(&reason),
        Some(Compared {
            op: "<=".to_string(),
            left: dec(60),
            right: dec(50),
        })
    );
}

/// The whole gate is the comparison: nothing more specific to blame, so
/// no failing sub-expression, and still the two values.
#[test]
fn a_top_level_comparison_carries_its_values_with_no_failing_sub_expression() {
    let source = DESK.replace(
        "transformation reprice(instrument, qty):\n    bind current: Price(instrument, px)",
        "transformation reprice(instrument, qty):\n    require small: qty <= 5",
    );
    let p = parse_program(&source).expect("parses");
    p.validate().expect("validates");
    let t = transition("reprice", vec![subj("power_q1"), dec(9)]);
    let TracedProposal::Completed { outcome, trace } =
        propose_with_trace(&p, &t, &State::default(), &mut subjects(["o1"]))
    else {
        panic!("kernel error");
    };
    let Outcome::Rejected { reason } = &outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(
        compared_of(reason),
        Some(Compared {
            op: "<=".to_string(),
            left: dec(9),
            right: dec(5),
        })
    );
    let failing = trace.iter().find_map(|e| match e {
        TraceEntry::Require {
            outcome:
                morpholog_core::RequireOutcome::Rejected {
                    failing_sub_expression,
                    ..
                },
            ..
        } => Some(failing_sub_expression.clone()),
        _ => None,
    });
    assert_eq!(failing, Some(None), "a leaf has nothing more specific");
}

/// Inside a definition the values are the body's, under its frame.
#[test]
fn a_comparison_inside_a_definition_carries_the_bodys_values() {
    let state = State::from_claims(vec![claim_instance("Price", &[subj("power_q1"), dec(40)])]);
    let reason = refusal(
        &state,
        &transition("quote", vec![subj("power_q1"), dec(60)]),
    );
    assert_eq!(
        compared_of(&reason),
        Some(Compared {
            op: "<=".to_string(),
            left: dec(60),
            right: dec(40),
        })
    );
}

/// A gate failing on a missing claim blames no comparison.
#[test]
fn a_missing_claim_carries_no_comparison() {
    let reason = refusal(
        &State::default(),
        &transition("place", vec![subj("power_q1"), dec(60)]),
    );
    assert_eq!(compared_of(&reason), None);
}

// ============================================================
// A failed `or` of comparisons: every branch's two values
// ============================================================

/// A book over its cap may trade only towards flat. Each way of
/// stating the rule refuses the same trade.
const SHRINK: &str = r#"
program shrink
predicate Limit(book: Subject, cap: Decimal)
predicate Frozen(book: Subject)
predicate Traded(book: Subject, after: Decimal)
define shrinks_towards(cap, before, after):
    before <= cap or after < before
transformation trade(book, before: Decimal, after: Decimal):
    require shrinks: (forall cap in Limit(book: book, cap: cap): before <= cap or after < before)
    admit Traded(book, after)
transformation trade_named(book, before: Decimal, after: Decimal):
    require shrinks: forall cap in Limit(book: book, cap: cap): shrinks_towards(cap, before, after)
    admit Traded(book, after)
transformation trade_unless_frozen(book, before: Decimal, after: Decimal):
    require shrinks: (forall cap in Limit(book: book, cap: cap): before <= cap or Frozen(book))
    admit Traded(book, after)
"#;

fn shrink_outcome(state: &State, t: &Transition) -> Outcome {
    let p = parse_program(SHRINK).expect("parses");
    p.validate().expect("validates");
    propose(&p, t, state, &mut subjects(["o1"])).expect("no kernel error")
}

fn branches_of(reason: &RejectionReason) -> (Option<Compared>, Vec<Compared>) {
    let (compared, branches) = reason.compared();
    (compared.cloned(), branches.to_vec())
}

fn cmp(op: &str, left: i64, right: i64) -> Compared {
    Compared {
        op: op.to_string(),
        left: dec(left),
        right: dec(right),
    }
}

fn caps(caps: &[i64]) -> State {
    State::from_claims(
        caps.iter()
            .map(|cap| claim_instance("Limit", &[subj("book_b"), dec(*cap)]))
            .collect(),
    )
}

/// The issue's case: over the cap and growing. Neither branch is to
/// blame alone, so `compared` is absent and each branch's figures come
/// in branch order, under the iteration that failed.
#[test]
fn a_failed_or_of_comparisons_carries_each_branch_in_order() {
    let t = transition("trade", vec![subj("book_b"), dec(20), dec(30)]);
    let Outcome::Rejected { reason } = shrink_outcome(&caps(&[10]), &t) else {
        panic!("over the cap and growing is refused");
    };
    assert_eq!(
        branches_of(&reason),
        (None, vec![cmp("<=", 20, 10), cmp("<", 30, 20)])
    );
}

/// The `or` inside a named condition, called under a `forall` with two
/// caps: the figures are the failing iteration's, in the body's frame.
/// Under the cap of 25 the first branch holds, so figures read under the
/// wrong iteration would come out empty.
#[test]
fn a_failed_or_inside_a_definition_carries_the_failing_iterations_figures() {
    let t = transition("trade_named", vec![subj("book_b"), dec(20), dec(30)]);
    let Outcome::Rejected { reason } = shrink_outcome(&caps(&[25, 10]), &t) else {
        panic!("over the cap of 10 and growing is refused");
    };
    assert_eq!(
        branches_of(&reason),
        (None, vec![cmp("<=", 20, 10), cmp("<", 30, 20)])
    );
}

/// The acceptance side: an `or` that holds admits, and an `or` with a
/// branch that is no comparison carries no figures at all, never a
/// partial list.
#[test]
fn an_or_that_holds_admits_and_one_with_a_claim_branch_carries_no_figures() {
    let shrinking = transition("trade", vec![subj("book_b"), dec(20), dec(15)]);
    assert!(matches!(
        shrink_outcome(&caps(&[10]), &shrinking),
        Outcome::Accepted { .. }
    ));
    let t = transition(
        "trade_unless_frozen",
        vec![subj("book_b"), dec(20), dec(30)],
    );
    let Outcome::Rejected { reason } = shrink_outcome(&caps(&[10]), &t) else {
        panic!("over the cap and not frozen is refused");
    };
    assert_eq!(branches_of(&reason), (None, Vec::new()));
}

/// `explain` carries the figures in its verdict and its prose, from the
/// same walk.
#[test]
fn explain_carries_each_branch_in_its_verdict_and_prose() {
    let p = parse_program(SHRINK).expect("parses");
    p.validate().expect("validates");
    let t = transition("trade", vec![subj("book_b"), dec(20), dec(30)]);
    let explanation = explain(&p, &t, &caps(&[10]), &mut subjects(["o1"]));
    let Verdict::Rejected(Rejection::Gate(gate)) = &explanation.verdict else {
        panic!("{:?}", explanation.verdict);
    };
    assert_eq!(gate.compared, None);
    assert_eq!(
        gate.compared_branches,
        vec![cmp("<=", 20, 10), cmp("<", 30, 20)]
    );
    let prose = explanation.render();
    assert!(
        prose.contains(
            "  compared, each branch:\n    20 <= 10 did not hold\n    30 < 20 did not hold"
        ),
        "{prose}"
    );
}

const LIMITS: &str = r#"
program limits
predicate Entry(entry: Subject, desk: Subject, risk: Decimal)
    unique by (entry)
    append only
predicate Limit(desk: Subject, cap: Decimal)
    unique by (desk)
predicate Booked(entry: Subject, on: Date)
    unique by (entry)
transformation record(e, d, r):
    admit Entry(e, d, r)
transformation book(e, on):
    admit Booked(e, on)
transformation cap(d, c):
    admit Limit(d, c)
invariant risk_within_limit:
    Entry(e, desk, risk) and Limit(desk, cap) implies risk <= cap
invariant booked_this_year:
    Booked(e, on) implies on on_or_before @2026-12-31
invariant desks_named_alike:
    Entry(e, desk, _) and Limit(d, _) implies desk = d
"#;

fn limits() -> morpholog_core::Program {
    let p = parse_program(LIMITS).expect("parses");
    p.validate().expect("validates");
    p
}

fn limits_refusal(state: &State, name: &str, args: Vec<EvalValue>) -> RejectionReason {
    let t = transition(name, args);
    match propose(&limits(), &t, state, &mut subjects(["x"])).expect("no kernel error") {
        Outcome::Rejected { reason } => reason,
        Outcome::Accepted { .. } => panic!("expected a refusal"),
    }
}

/// An invariant refusal carries the comparison beside its witness, from
/// the one failing case the witness names: with a pre-existing breach
/// on another desk, admission's bounded check never reports it.
#[test]
fn an_invariant_refusal_carries_the_touched_cases_comparison() {
    let state = State::from_claims(vec![
        claim_instance("Limit", &[subj("desk_a"), dec(10)]),
        claim_instance("Limit", &[subj("desk_b"), dec(20)]),
        // desk_a already breaches: history admission does not reach.
        claim_instance("Entry", &[subj("old"), subj("desk_a"), dec(99)]),
    ]);
    let reason = limits_refusal(&state, "record", vec![subj("new"), subj("desk_b"), dec(25)]);
    let RejectionReason::Invariant {
        name,
        witness,
        compared,
        ..
    } = &reason
    else {
        panic!("{reason:?}");
    };
    assert_eq!(name.as_str(), "risk_within_limit");
    assert_eq!(value(witness, "e"), &subj("new"));
    assert_eq!(
        value(witness, "cap"),
        &dec(20),
        "desk_b's cap, not desk_a's"
    );
    assert_eq!(
        *compared,
        Some(Compared {
            op: "<=".to_string(),
            left: dec(25),
            right: dec(20),
        })
    );
}

/// A date comparison carries the operator the source spells and two
/// dates; an equality carries `=` and two subjects.
#[test]
fn a_date_comparison_and_an_equality_carry_their_own_operators() {
    use morpholog_test_support::date;
    let reason = limits_refusal(
        &State::default(),
        "book",
        vec![subj("e1"), date("2027-01-05")],
    );
    assert_eq!(
        compared_of(&reason),
        Some(Compared {
            op: "on_or_before".to_string(),
            left: date("2027-01-05"),
            right: date("2026-12-31"),
        })
    );
    let state = State::from_claims(vec![claim_instance("Limit", &[subj("desk_b"), dec(20)])]);
    let reason = limits_refusal(&state, "record", vec![subj("e1"), subj("desk_a"), dec(1)]);
    let RejectionReason::Invariant { name, compared, .. } = &reason else {
        panic!("{reason:?}");
    };
    assert_eq!(name.as_str(), "desks_named_alike");
    assert_eq!(
        *compared,
        Some(Compared {
            op: "=".to_string(),
            left: subj("desk_a"),
            right: subj("desk_b"),
        })
    );
}

/// A dry run says the values a refusal would, for a gate and for a rule.
#[test]
fn explain_carries_the_comparison_a_refusal_would() {
    let state = State::from_claims(vec![claim_instance(
        "Mandate",
        &[subj("trader_t"), subj("power_q1"), dec(50)],
    )]);
    let t = transition("place", vec![subj("power_q1"), dec(60)]);
    let explanation = explain(&desk(), &t, &state, &mut subjects(["o1"]));
    let Verdict::Rejected(Rejection::Gate(gate)) = &explanation.verdict else {
        panic!("{explanation:?}");
    };
    assert_eq!(gate.compared, compared_of(&refusal(&state, &t)));
    assert!(
        explanation
            .render()
            .contains("compared: 60 <= 50 did not hold")
    );

    let state = State::from_claims(vec![claim_instance("Limit", &[subj("desk_b"), dec(20)])]);
    let t = transition("record", vec![subj("new"), subj("desk_b"), dec(25)]);
    let explanation = explain(&limits(), &t, &state, &mut subjects(["x"]));
    let Verdict::Rejected(Rejection::Invariant(inv)) = &explanation.verdict else {
        panic!("{explanation:?}");
    };
    assert_eq!(
        inv.compared,
        compared_of(&limits_refusal(
            &state,
            "record",
            vec![subj("new"), subj("desk_b"), dec(25)]
        ))
    );
    assert!(inv.compared.is_some());
}

const TYPED: &str = r#"
program typed
predicate Hold(vessel: Subject, capacity: Decimal[t])
    unique by (vessel)
predicate Cargo(parcel: Subject, vessel: Subject, weight: Decimal[t])
    unique by (parcel)
predicate Window(voyage: Subject, closes_at: Timestamp)
    unique by (voyage)
predicate Note(voyage: Subject, at: Timestamp)
    unique by (voyage)
predicate Owner(asset: Subject, holder: Subject)
    unique by (asset)
transformation load(p, v, w):
    require fits: Hold(v, capacity) and w <= capacity
    admit Cargo(p, v, w)
transformation note(v, at):
    require in_window: Window(v, closes_at) and at at_or_before closes_at
    admit Note(v, at)
transformation transfer(a, to):
    require changes_hands: Owner(a, holder) and holder != to
    admit Owner(a, to)
"#;

fn typed_refusal(state: &State, name: &str, args: Vec<EvalValue>) -> RejectionReason {
    let p = parse_program(TYPED).expect("parses");
    p.validate().expect("validates");
    let t = transition(name, args);
    match propose(&p, &t, state, &mut subjects(["x"])).expect("no kernel error") {
        Outcome::Rejected { reason } => reason,
        Outcome::Accepted { .. } => panic!("expected a refusal"),
    }
}

/// A quantity carries its unit on both sides, a timestamp its own
/// operator spelling, and an inequality `!=` with the two subjects.
#[test]
fn quantities_timestamps_and_inequalities_carry_their_own_values() {
    use morpholog_test_support::{qty, ts};
    let state = State::from_claims(vec![claim_instance("Hold", &[subj("v"), qty("50", "t")])]);
    let reason = typed_refusal(&state, "load", vec![subj("p"), subj("v"), qty("60", "t")]);
    assert_eq!(
        compared_of(&reason),
        Some(Compared {
            op: "<=".to_string(),
            left: qty("60", "t"),
            right: qty("50", "t"),
        })
    );

    let state = State::from_claims(vec![claim_instance(
        "Window",
        &[subj("voy"), ts("2026-10-10T12:00:00Z")],
    )]);
    let reason = typed_refusal(
        &state,
        "note",
        vec![subj("voy"), ts("2026-10-10T18:30:00Z")],
    );
    assert_eq!(
        compared_of(&reason),
        Some(Compared {
            op: "at_or_before".to_string(),
            left: ts("2026-10-10T18:30:00Z"),
            right: ts("2026-10-10T12:00:00Z"),
        })
    );

    let state = State::from_claims(vec![claim_instance(
        "Owner",
        &[subj("asset"), subj("alice")],
    )]);
    let reason = typed_refusal(&state, "transfer", vec![subj("asset"), subj("alice")]);
    assert_eq!(
        compared_of(&reason),
        Some(Compared {
            op: "!=".to_string(),
            left: subj("alice"),
            right: subj("alice"),
        })
    );
}

/// An inner loop may take the outer loop's name. The refusal is about the
/// inner item, so that is the value and the place it gives.
#[test]
fn a_name_an_inner_loop_gives_again_keeps_the_item_that_failed() {
    let program = parse_program(
        "program shadowed\n\
         predicate Known(x: Subject)\n\
         transformation lists(xs, ys):\n    \
             for x in xs:\n        for x in ys:\n            require known: Known(x)\n\
         transformation rows(xs: Collection(x: Subject, n: Decimal), ys):\n    \
             for (x, n) in xs:\n        for x in ys:\n            \
             require known: Known(x) and n > 0\n",
    )
    .expect("parses");
    program.validate().expect("validates");
    let state = State::from_claims(vec![claim_instance("Known", &[subj("good")])]);
    let inner = EvalValue::Collection(vec![subj("good"), subj("bad")]);
    let outer = |item| EvalValue::Collection(vec![item]);
    let row = EvalValue::Collection(vec![subj("outer"), dec(1)]);
    for (act, item) in [("lists", subj("outer")), ("rows", row)] {
        let proposed = transition(act, vec![outer(item), inner.clone()]);
        let outcome = propose(&program, &proposed, &state, &mut subjects([])).unwrap();
        let Outcome::Rejected { reason } = outcome else {
            panic!("{act}: `bad` is not known");
        };
        let x = reason.witness().iter().find(|w| w.var == "x").unwrap();
        assert_eq!((&x.value, x.index), (&subj("bad"), Some(1)), "{act}");
    }
}

/// The item is what a reader needs. The whole list is in the proposal's
/// arguments, and a long one would bury it.
#[test]
fn a_gate_in_a_loop_names_the_item_and_its_place_and_not_the_list() {
    let priced = |instrument: &str| claim_instance("Price", &[subj(instrument), dec(50)]);
    let list = |items: &[&str]| EvalValue::Collection(items.iter().map(|i| subj(i)).collect());
    let indexes = |reason: &RejectionReason| -> Vec<(String, Option<usize>)> {
        let (RejectionReason::Require { witness, .. } | RejectionReason::BindNone { witness, .. }) =
            reason
        else {
            panic!("{reason:?}");
        };
        witness
            .iter()
            .map(|w| (w.var.to_string(), w.index))
            .collect()
    };
    let state = State::from_claims(vec![priced("q1"), priced("q2")]);

    let missing = transition("place_all", vec![list(&["q1", "q2", "q3"]), dec(40)]);
    let reason = refusal(&state, &missing);
    assert!(matches!(reason, RejectionReason::BindNone { .. }));
    assert_eq!(
        indexes(&reason),
        [("instrument".to_owned(), Some(2)), ("qty".to_owned(), None)]
    );

    let dear = transition("place_all", vec![list(&["q1"]), dec(60)]);
    assert_eq!(
        indexes(&refusal(&state, &dear)),
        [
            ("instrument".to_owned(), Some(0)),
            ("px".to_owned(), None),
            ("qty".to_owned(), None)
        ]
    );

    // A list of lists: each loop's item keeps its own place, though the
    // outer one is the list the inner loop ranges over.
    let books = EvalValue::Collection(vec![list(&["q1"]), list(&["q2", "q3"])]);
    let nested = transition("place_books", vec![books, dec(40)]);
    let reason = refusal(&state, &nested);
    assert_eq!(
        indexes(&reason),
        [
            ("book".to_owned(), Some(1)),
            ("instrument".to_owned(), Some(1)),
            ("qty".to_owned(), None)
        ]
    );
    let TracedProposal::Completed { outcome, .. } =
        propose_with_trace(&desk(), &nested, &state, &mut subjects(["o1"]))
    else {
        panic!("kernel error");
    };
    let Outcome::Rejected { reason: traced } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(traced, reason, "a traced run says the same");
}

/// One act sends a notification once. A body that asks twice is refused
/// at the second, in a loop as outside one, and in a dry run too. The
/// same claim twice is not refused: a claim is held or it is not.
#[test]
fn an_intent_repeated_in_one_act_is_refused_at_the_second() {
    const NOTIFY: &str = r"
program notify
predicate Seen(doc: Subject)
intent Told(doc: Subject)
transformation tell_all(docs):
    for doc in docs:
        admit Seen(doc)
        emit Told(doc)
";
    let p = parse_program(NOTIFY).expect("parses");
    p.validate().expect("validates");
    let tell = |docs: &[&str]| {
        let docs = docs.iter().map(|d| subj(d)).collect();
        transition("tell_all", vec![EvalValue::Collection(docs)])
    };
    let decide = |t: &Transition| propose(&p, t, &State::default(), &mut subjects([])).unwrap();

    let Outcome::Accepted {
        emitted_intents, ..
    } = decide(&tell(&["a", "b", "c"]))
    else {
        panic!("three documents, told once each");
    };
    assert_eq!(emitted_intents.len(), 3);

    let twice = tell(&["a", "b", "c", "b"]);
    let Outcome::Rejected { reason } = decide(&twice) else {
        panic!("b is told twice");
    };
    assert_eq!(
        reason.to_string(),
        "emit failed: Told(doc) repeats an intent this act already emits"
    );
    let mut doc = WitnessBinding::new("doc".into(), subj("b"));
    doc.index = Some(3);
    assert_eq!(reason.witness(), [doc]);

    let dry = explain(&p, &twice, &State::default(), &mut subjects([]));
    let Verdict::Rejected(Rejection::Gate(gate)) = &dry.verdict else {
        panic!("{dry:?}");
    };
    assert_eq!(gate.gate, "Told(doc)");
    assert_eq!(gate.statement_kind, morpholog_core::GateKind::Emit);
    assert_eq!(gate.witness, reason.witness());
}

// ============================================================
// The failing part and the missing claim, from one descent
// ============================================================

const BOTH: &str = r#"
program both_products
predicate A(x: Subject)
predicate B(x: Subject)
predicate N(x: Subject, n: Decimal)
predicate Link(a: Subject, b: Subject)
define both(x): A(x) and B(x)
define nested(x): A(x) and both(x)
define either(x): A(x) or B(x)
define linked(a, b): Link(a, b)
define reached(a, b): Link(a, b) and A(a)
define loops(x): linked(y, y) and A(x)
transformation claim(x):
    require g: A(x)
transformation chain(x):
    require g: A(y) and B(y)
transformation called(x):
    require g: both(x)
transformation called_twice(x):
    require g: nested(x)
transformation call_after_a_bind(x):
    require g: A(y) and both(y)
transformation call_of_or(x):
    require g: either(x)
transformation consequent(x):
    require g: A(x) implies B(x)
transformation consequent_in_a_chain(x):
    require g: A(x) and (A(x) implies B(x))
transformation every(x):
    require g: forall a in A(y): B(y)
transformation every_in_a_chain(x):
    require g: A(x) and (forall a in A(y): B(y))
transformation call_in_a_consequent(x):
    require g: A(x) implies both(x)
transformation disjunction(x):
    require g: B(x) or N(x, _)
transformation negation(x):
    require g: not A(x)
transformation existence(x):
    require g: exists y: B(y)
transformation comparison(x):
    require g: N(x, n) and n > 10
transformation bound(x):
    bind g: B(x)
transformation bound_call(x):
    bind g: both(x)
transformation call_repeats_a_name(x):
    require g: linked(y, y)
transformation call_repeats_a_name_in_a_chain(x):
    require g: A(x) and reached(y, y)
transformation call_repeats_a_name_inside(x):
    require g: loops(x)
transformation call_repeats_a_bound_name(x):
    require g: linked(x, x)
transformation raises(x):
    require g: N(x, n) and round(n, n - 5) > 0 and B(x)
"#;

/// What a refused gate says about itself: its failing part, and the
/// claims it is directly missing. A refusal names a missing claim where
/// one absent claim explains it, reached through `and` and named
/// conditions only.
#[test]
fn a_refused_gate_names_its_failing_part_and_its_missing_claim_together() {
    let program = parse_program(BOTH).expect("parses");
    program.validate().expect("validates");
    // `a1` has no `B`; `b1` has no `A`, so no one subject has both.
    let state = State::from_claims(vec![
        claim_instance("A", &[subj("a1")]),
        claim_instance("B", &[subj("b1")]),
        claim_instance("N", &[subj("a1"), dec(5)]),
        claim_instance("Link", &[subj("a1"), subj("b1")]),
    ]);
    let cases: &[(&str, &str, Option<&str>, &[&str])] = &[
        ("claim", "b1", None, &["A(b1)"]),
        ("chain", "a1", Some("B(y)"), &["B(a1)"]),
        ("called", "a1", Some("inside both(x): B(x)"), &["B(a1)"]),
        ("called", "b1", Some("inside both(x): A(x)"), &["A(b1)"]),
        (
            "called_twice",
            "a1",
            Some("inside nested(x): inside both(x): B(x)"),
            &["B(a1)"],
        ),
        (
            "call_after_a_bind",
            "z",
            Some("inside both(y): B(x)"),
            &["B(a1)"],
        ),
        (
            "call_of_or",
            "z",
            Some("inside either(x): A(x) or B(x)"),
            &[],
        ),
        ("consequent", "a1", Some("B(x)"), &[]),
        ("consequent_in_a_chain", "a1", Some("B(x)"), &[]),
        ("every", "a1", Some("B(y)"), &[]),
        ("every_in_a_chain", "a1", Some("B(y)"), &[]),
        (
            "call_in_a_consequent",
            "a1",
            Some("inside both(x): B(x)"),
            &[],
        ),
        ("disjunction", "z", None, &[]),
        ("negation", "a1", None, &[]),
        ("comparison", "a1", Some("n > 10"), &[]),
        ("bound", "a1", None, &["B(a1)"]),
        ("bound_call", "a1", Some("inside both(x): B(x)"), &["B(a1)"]),
        // The body matches `Link(a1, b1)`; the repeated name does not.
        ("call_repeats_a_name", "z", None, &[]),
        (
            "call_repeats_a_name_in_a_chain",
            "a1",
            Some("reached(y, y)"),
            &[],
        ),
        (
            "call_repeats_a_name_inside",
            "a1",
            Some("inside loops(x): linked(y, y)"),
            &[],
        ),
        // Bound, so the body is asked for the very claim, and it is absent.
        (
            "call_repeats_a_bound_name",
            "a1",
            Some("inside linked(x, x): Link(a, b)"),
            &["Link(a1, a1)"],
        ),
    ];
    for (name, x, failing, missing) in cases {
        let t = transition(name, vec![subj(x)]);
        let TracedProposal::Completed { trace, .. } =
            propose_with_trace(&program, &t, &state, &mut subjects([]))
        else {
            panic!("{name}: a kernel error");
        };
        assert_eq!(
            products(&trace),
            Some((
                failing.map(str::to_string),
                missing.to_vec().iter().map(ToString::to_string).collect()
            )),
            "{name}({x})"
        );
    }

    // An `and` directly inside another, which only a programme built by
    // hand can hold, names what the flat form names.
    let mut by_hand = program.clone();
    let chain = by_hand
        .transformations
        .iter_mut()
        .find(|t| t.name.as_str() == "chain")
        .unwrap();
    let Stmt::Require { prop, .. } = &mut chain.body[0] else {
        panic!("a require");
    };
    *prop = Prop::And(vec![prop.clone()]);
    let t = transition("chain", vec![subj("a1")]);
    let TracedProposal::Completed { trace, .. } =
        propose_with_trace(&by_hand, &t, &state, &mut subjects([]))
    else {
        panic!("a kernel error");
    };
    assert_eq!(
        products(&trace),
        Some((Some("B(y)".to_string()), vec!["B(a1)".to_string()]))
    );

    // No `B` at all, so the existential fails; it names no claim.
    let without_b = State::from_claims(vec![claim_instance("A", &[subj("a1")])]);
    let t = transition("existence", vec![subj("a1")]);
    let TracedProposal::Completed { trace, .. } =
        propose_with_trace(&program, &t, &without_b, &mut subjects([]))
    else {
        panic!("a kernel error");
    };
    assert_eq!(products(&trace), Some((None, vec![])));

    // A conjunct that raises is an error, never a claim that is missing,
    // though the claim after it is absent.
    let t = transition("raises", vec![subj("a1")]);
    let raised = propose_with_trace(&program, &t, &state, &mut subjects([]));
    let TracedProposal::Errored { trace, .. } = &raised else {
        panic!("{raised:?}");
    };
    assert_eq!(products(trace), None);
}

/// The failing part and the rendered missing claims of the refused gate.
fn products(trace: &[TraceEntry]) -> Option<(Option<String>, Vec<String>)> {
    use morpholog_core::{BindOneOutcome, RequireOutcome};
    trace.iter().find_map(|entry| match entry {
        TraceEntry::Require {
            outcome:
                RequireOutcome::Rejected {
                    failing_sub_expression,
                    directly_missing_claims,
                    ..
                },
            ..
        }
        | TraceEntry::BindOne {
            outcome:
                BindOneOutcome::NoMatch {
                    failing_sub_expression,
                    directly_missing_claims,
                },
            ..
        } => Some((
            failing_sub_expression.clone(),
            directly_missing_claims
                .iter()
                .map(|claim| claim.rendered.clone())
                .collect(),
        )),
        _ => None,
    })
}
