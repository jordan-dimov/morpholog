//! The hint-grade lints. Gate-vs-invariant: a permanent record's rule
//! that requires a revocable pointer, so revoking it rewrites history.
//! Unsupplied antecedent: a rule that depends on a predicate no
//! transformation admits. Governing selection: picking "the version in
//! force" with nothing guaranteeing one exists. Case width: a rule
//! over one pattern that leaves its claim's key unconstrained. Every
//! worked example stays clean.

#![expect(
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::{ClaimInstance, EvalValue, Lint, Outcome, Remedy, State, Transition, lints};
use morpholog_surface::parse_program;

fn lints_of(source: &str) -> Vec<Lint> {
    let program = parse_program(source).expect("programme should parse");
    program.validate().expect("programme should validate");
    lints(&prepared(&program))
}

/// The predicate list of the single unsupplied-antecedent finding, or
/// empty if there is none.
fn unsupplied_missing(found: &[Lint]) -> Vec<&str> {
    found
        .iter()
        .find_map(|l| match l {
            Lint::UnsuppliedAntecedent { missing, .. } => {
                Some(missing.iter().map(String::as_str).collect())
            }
            Lint::GateVsInvariant { .. }
            | Lint::ChangeRechecksHistory { .. }
            | Lint::ClientName { .. }
            | Lint::GoverningSelectionWithoutTotality { .. }
            | Lint::EffectiveWithoutDeclaredTotality { .. }
            | Lint::SharedWriter { .. }
            | Lint::CaseWiderThanClaim { .. }
            | Lint::RequireRematch { .. }
            | Lint::NameUsedOnce { .. }
            | Lint::RowsChangeOneFigure { .. }
            | Lint::LargeGrid { .. }
            | Lint::WildcardedCallUnderSum { .. }
            | Lint::HiddenNameUnderSum { .. }
            | Lint::OverlappingOrUnderSum { .. }
            | Lint::NameNotShared { .. }
            | Lint::BindOnlyToRetract { .. } => None,
        })
        .unwrap_or_default()
}

/// The (invariant, predicates) of the single governing-selection
/// finding, or None.
fn governing_finding(found: &[Lint]) -> Option<(&str, Vec<&str>)> {
    found.iter().find_map(|l| match l {
        Lint::GoverningSelectionWithoutTotality {
            invariant,
            predicates,
        } => Some((
            invariant.as_str(),
            predicates.iter().map(String::as_str).collect(),
        )),
        Lint::GateVsInvariant { .. }
        | Lint::ChangeRechecksHistory { .. }
        | Lint::ClientName { .. }
        | Lint::UnsuppliedAntecedent { .. }
        | Lint::EffectiveWithoutDeclaredTotality { .. }
        | Lint::SharedWriter { .. }
        | Lint::CaseWiderThanClaim { .. }
        | Lint::RequireRematch { .. }
        | Lint::NameUsedOnce { .. }
        | Lint::RowsChangeOneFigure { .. }
        | Lint::LargeGrid { .. }
        | Lint::WildcardedCallUnderSum { .. }
        | Lint::HiddenNameUnderSum { .. }
        | Lint::OverlappingOrUnderSum { .. }
        | Lint::NameNotShared { .. }
        | Lint::BindOnlyToRetract { .. } => None,
    })
}

const TRIP: &str = r#"
program trip

predicate Decision(decision_id: Subject, doc: Subject)
    append only
predicate CurrentMandate(doc: Subject, mandate_id: Subject)
    current pointer by (doc)

transformation record(d, doc):
    admit Decision(d, doc)

invariant decisions_need_live_mandate:
    Decision(d, doc) implies CurrentMandate(doc, _)
"#;

/// Build the `PreparedProgram` the analysis entry points take.
fn prepared(p: &morpholog_core::Program) -> morpholog_core::PreparedProgram {
    morpholog_core::PreparedProgram::new(p.clone()).expect("fixture is valid")
}

#[test]
fn an_append_only_antecedent_requiring_a_pointer_fires_with_both_names() {
    let found = lints_of(TRIP);
    assert_eq!(found.len(), 1, "exactly one finding: {found:?}");
    let Lint::GateVsInvariant {
        invariant,
        append_only,
        pointer,
    } = &found[0]
    else {
        panic!("expected GateVsInvariant: {found:?}");
    };
    assert_eq!(invariant, "decisions_need_live_mandate");
    assert_eq!(append_only, "Decision");
    assert_eq!(pointer, "CurrentMandate");
}

// The reverse, "the pointer names a record that exists", is correct:
// retracting the pointer makes the rule vacuous, never violated.
#[test]
fn the_reverse_direction_is_correct_doctrine_and_stays_silent() {
    let found = lints_of(
        r#"
program reverse

predicate Decision(decision_id: Subject, doc: Subject)
    append only
predicate CurrentMandate(doc: Subject, decision_id: Subject)
    current pointer by (doc)

transformation point(doc, d):
    admit CurrentMandate(doc, d)

invariant mandate_points_at_a_decision:
    CurrentMandate(doc, d) implies Decision(d, doc)
"#,
    );
    assert!(found.is_empty(), "got {found:?}");
}

// A NEGATIVE pointer reference gets stronger when the pointer is
// retracted - the opposite of the bug - so polarity must silence it.
#[test]
fn a_negated_pointer_consequent_stays_silent() {
    let found = lints_of(
        r#"
program negated

predicate Decision(decision_id: Subject, doc: Subject)
    append only
predicate CurrentMandate(doc: Subject, mandate_id: Subject)
    current pointer by (doc)

transformation record(d, doc):
    admit Decision(d, doc)

invariant closed_decisions_have_no_mandate:
    Decision(d, doc) implies not CurrentMandate(doc, _)
"#,
    );
    assert!(found.is_empty(), "got {found:?}");
}

// A pointer requirement hidden behind a named condition still fires:
// the walker descends through the definition's body.
#[test]
fn a_pointer_behind_a_defined_call_still_fires() {
    let found = lints_of(
        r#"
program through_define

predicate Decision(decision_id: Subject, doc: Subject)
    append only
predicate CurrentMandate(doc: Subject, mandate_id: Subject)
    current pointer by (doc)

transformation record(d, doc):
    admit Decision(d, doc)

define mandated(doc):
    CurrentMandate(doc, _)

invariant decisions_need_live_mandate:
    Decision(d, doc) implies mandated(doc)
"#,
    );
    assert_eq!(found.len(), 1, "got {found:?}");
}

// 08's onboarding rule has the pointer-consequent shape on purpose; it
// stays clean because OnboardedCustomer is not append-only.
#[test]
fn every_worked_example_is_lint_clean() {
    for program in morpholog_examples::all_programs() {
        let found = lints(&prepared(&program));
        assert!(
            found.is_empty(),
            "{} should be lint-clean: {found:?}",
            program.name
        );
    }
}

// The implication itself may sit inside a `define`; it still fires.
#[test]
fn an_implication_inside_a_defined_call_still_fires() {
    let found = lints_of(
        r#"
program implication_through_define

predicate Registered(doc: Subject)
predicate Decision(decision_id: Subject, doc: Subject)
    append only
predicate CurrentMandate(doc: Subject, mandate_id: Subject)
    current pointer by (doc)

transformation record(d, doc):
    admit Decision(d, doc)

define decisions_mandated(doc):
    Registered(doc) and (Decision(_, doc) implies CurrentMandate(doc, _))

invariant registered_docs_decisions_mandated:
    decisions_mandated(doc)
"#,
    );
    assert_eq!(found.len(), 1, "got {found:?}");
    let Lint::GateVsInvariant {
        append_only,
        pointer,
        ..
    } = &found[0]
    else {
        panic!("expected GateVsInvariant: {found:?}");
    };
    assert_eq!(append_only, "Decision");
    assert_eq!(pointer, "CurrentMandate");
}

// `not (A implies B)` is `A and not B`: no implication to lint.
#[test]
fn a_negated_implication_is_not_linted() {
    let found = lints_of(
        r#"
program negated_implication

predicate Decision(decision_id: Subject, doc: Subject)
    append only
predicate CurrentMandate(doc: Subject, mandate_id: Subject)
    current pointer by (doc)

invariant never_all_three:
    not (Decision(d, doc) implies CurrentMandate(doc, _))
"#,
    );
    assert!(found.is_empty(), "got {found:?}");
}

// An antecedent referencing a predicate the programme declares no
// supplier for is flagged, and the hint names that predicate.
#[test]
fn an_antecedent_with_no_declared_supplier_is_flagged() {
    let found = lints_of(
        r#"
program unsupplied

predicate Trade(trade: Subject)
predicate Settled(trade: Subject)

transformation capture(t):
    admit Trade(t)

invariant settled_trades_are_captured:
    Settled(t) implies Trade(t)
"#,
    );
    assert_eq!(found.len(), 1, "got {found:?}");
    let Lint::UnsuppliedAntecedent { invariant, .. } = &found[0] else {
        panic!("expected UnsuppliedAntecedent: {found:?}");
    };
    assert_eq!(invariant, "settled_trades_are_captured");
    assert_eq!(unsupplied_missing(&found), ["Settled"]);
}

// Once a transformation can admit it, the same antecedent is live again.
#[test]
fn a_supplied_antecedent_stays_silent() {
    let found = lints_of(
        r#"
program supplied

predicate Trade(trade: Subject)
predicate Settled(trade: Subject)

transformation capture(t):
    admit Trade(t)

transformation settle(t):
    admit Settled(t)

invariant settled_trades_are_captured:
    Settled(t) implies Trade(t)
"#,
    );
    assert!(found.is_empty(), "got {found:?}");
}

// One unsupplied branch of an `or` does not block the antecedent if
// another branch has a supplier.
#[test]
fn an_unsupplied_or_branch_with_a_supplied_alternative_stays_silent() {
    let found = lints_of(
        r#"
program live_or

predicate Trade(trade: Subject)
predicate Settled(trade: Subject)

transformation capture(t):
    admit Trade(t)

invariant either_way_captured:
    (Settled(t) or Trade(t)) implies Trade(t)
"#,
    );
    assert!(found.is_empty(), "got {found:?}");
}

// An `or` whose every branch is unsupplied is blocked, and the hint
// names every branch.
#[test]
fn an_or_of_only_unsupplied_branches_names_them_all() {
    let found = lints_of(
        r#"
program dead_or

predicate Trade(trade: Subject)
predicate Settled(trade: Subject)
predicate Approved(trade: Subject)

transformation capture(t):
    admit Trade(t)

invariant settled_or_approved_are_captured:
    (Settled(t) or Approved(t)) implies Trade(t)
"#,
    );
    assert_eq!(found.len(), 1, "got {found:?}");
    assert_eq!(unsupplied_missing(&found), ["Approved", "Settled"]);
}

// A mandatory unsupplied conjunct blocks the antecedent; an unsupplied
// predicate in a parallel `or` that could bind otherwise is NOT named.
#[test]
fn only_the_mandatory_dead_conjunct_is_named() {
    let found = lints_of(
        r#"
program conjunct_and_optional

predicate Trade(trade: Subject)
predicate Settled(trade: Subject)
predicate Approved(trade: Subject)

transformation capture(t):
    admit Trade(t)

invariant captured_when_settled_and_maybe_approved:
    (Settled(t) and (Approved(t) or Trade(t))) implies Trade(t)
"#,
    );
    assert_eq!(found.len(), 1, "got {found:?}");
    assert_eq!(unsupplied_missing(&found), ["Settled"]);
}

// The unsupplied requirement can hide behind a `define`.
#[test]
fn an_unsupplied_antecedent_behind_a_define_fires() {
    let found = lints_of(
        r#"
program dead_define

predicate Trade(trade: Subject)
predicate Settled(trade: Subject)

transformation capture(t):
    admit Trade(t)

define settled(t):
    Settled(t)

invariant settled_trades_are_captured:
    settled(t) implies Trade(t)
"#,
    );
    assert_eq!(found.len(), 1, "got {found:?}");
    assert_eq!(unsupplied_missing(&found), ["Settled"]);
}

// An unsupplied requirement under `exists` blocks the same way.
#[test]
fn an_unsupplied_antecedent_under_exists_fires() {
    let found = lints_of(
        r#"
program dead_exists

predicate Trade(trade: Subject)
predicate Settled(settlement: Subject, trade: Subject)

transformation capture(t):
    admit Trade(t)

invariant a_settlement_needs_some_trade:
    (exists s: Settled(s, _)) implies Trade(_)
"#,
    );
    assert_eq!(found.len(), 1, "got {found:?}");
    assert_eq!(unsupplied_missing(&found), ["Settled"]);
}

// With one dead and one live implication in an invariant, the dead one
// is flagged; the live one still enforces.
#[test]
fn a_dead_implication_beside_a_live_one_flags_only_the_dead() {
    let found = lints_of(
        r#"
program mixed_implications

predicate Trade(trade: Subject)
predicate Confirmed(trade: Subject)
predicate Settled(trade: Subject)

transformation capture(t):
    admit Trade(t)

transformation confirm(t):
    admit Confirmed(t)

invariant captured_and_settled_are_traded:
    (Confirmed(t) implies Trade(t)) and (Settled(t) implies Trade(t))
"#,
    );
    assert_eq!(found.len(), 1, "got {found:?}");
    assert_eq!(unsupplied_missing(&found), ["Settled"]);
}

// A prohibition has no antecedent to block, so it is left alone even
// with an unsupplied predicate.
#[test]
fn a_prohibition_invariant_is_not_flagged() {
    let found = lints_of(
        r#"
program prohibition

predicate Settled(settlement: Subject, trade: Subject)

invariant no_settlement_yet:
    not (exists s: Settled(s, t))
"#,
    );
    assert!(found.is_empty(), "got {found:?}");
}

// Both unsupplied conjuncts are named once, deduped across the
// invariant's implications.
#[test]
fn each_missing_predicate_is_named_once() {
    let found = lints_of(
        r#"
program multi_missing

predicate Trade(trade: Subject)
predicate Settled(trade: Subject)
predicate Approved(trade: Subject)

transformation capture(t):
    admit Trade(t)

invariant settled_and_approved_are_captured:
    (Settled(t) implies Trade(t)) and (Approved(t) implies Trade(t))
"#,
    );
    assert_eq!(found.len(), 1, "got {found:?}");
    assert_eq!(unsupplied_missing(&found), ["Approved", "Settled"]);
}

// Findings come back in invariant-declaration order: the unsupplied
// finding for the first-declared invariant precedes the gate finding for
// the second.
#[test]
fn findings_are_returned_in_invariant_declaration_order() {
    let found = lints_of(
        r#"
program order

predicate Settled(trade: Subject)
predicate Decision(decision_id: Subject, doc: Subject)
    append only
predicate CurrentMandate(doc: Subject, mandate_id: Subject)
    current pointer by (doc)

transformation record(d, doc):
    admit Decision(d, doc)

invariant aaa_unsupplied:
    Settled(t) implies Decision(t, t)

invariant zzz_gate:
    Decision(d, doc) implies CurrentMandate(doc, _)
"#,
    );
    assert_eq!(found.len(), 2, "got {found:?}");
    assert!(
        matches!(&found[0], Lint::UnsuppliedAntecedent { invariant, .. } if invariant == "aaa_unsupplied"),
        "got {found:?}"
    );
    assert!(
        matches!(&found[1], Lint::GateVsInvariant { invariant, .. } if invariant == "zzz_gate"),
        "got {found:?}"
    );
}

// ============================================================
// Governing selection without totality. "A dated claim on or before d,
// with no strictly later one" picks the version in force at d. It passes
// vacuously when no version exists, unless another invariant guarantees
// one does.
// ============================================================

const TARIFF_SELECTION: &str = r#"
program tariffs

predicate Reading(meter: Subject, day: Date, kwh: Decimal)
predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)

transformation record_reading(m, d, k):
    admit Reading(m, d, k)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

invariant reading_priced_by_governing_tariff:
    (Reading(m, d, _) and Tariff(m, rate, ef) and ef on_or_before d and not (exists later: Tariff(m, _, later) and later on_or_before d and later after ef)) implies rate <= 1000
"#;

const TOTALITY_COMPANION: &str = r#"
invariant every_reading_day_has_a_tariff:
    Reading(m, d, _) implies (exists e: Tariff(m, _, e) and e on_or_before d)
"#;

#[test]
fn a_governing_selection_without_a_companion_fires_naming_the_predicate() {
    let found = lints_of(TARIFF_SELECTION);
    assert_eq!(found.len(), 1, "exactly one finding: {found:?}");
    let (invariant, predicates) = governing_finding(&found).expect("the governing finding");
    assert_eq!(invariant, "reading_priced_by_governing_tariff");
    assert_eq!(predicates, ["Tariff"]);
}

#[test]
fn the_totality_companion_suppresses_the_finding() {
    let source = format!("{TARIFF_SELECTION}{TOTALITY_COMPANION}");
    assert_eq!(lints_of(&source), vec![], "the backstop closes the smell");
}

// A selection spelled inside a `define` still fires.
#[test]
fn a_selection_spelled_inside_a_define_still_fires() {
    let found = lints_of(
        r#"
program tariffs_defined

predicate Reading(meter: Subject, day: Date, kwh: Decimal)
predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)

transformation record_reading(m, d, k):
    admit Reading(m, d, k)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

define tariff_in_force_on(m, d, rate):
    Tariff(m, rate, ef) and ef on_or_before d and not (exists later: Tariff(m, _, later) and later on_or_before d and later after ef)

invariant reading_priced_by_governing_tariff:
    (Reading(m, d, _) and tariff_in_force_on(m, d, rate)) implies rate <= 1000
"#,
    );
    let (invariant, predicates) = governing_finding(&found).expect("fires through the define");
    assert_eq!(invariant, "reading_priced_by_governing_tariff");
    assert_eq!(predicates, ["Tariff"]);
}

#[test]
fn the_timestamp_domain_fires_like_the_date_domain() {
    let found = lints_of(
        r#"
program marks

predicate MarkStruck(book: Subject, at: Timestamp, level: Decimal)
predicate Curve(book: Subject, price: Decimal, published_at: Timestamp)

transformation strike(b, at, level):
    admit MarkStruck(b, at, level)

transformation publish(b, p, at):
    admit Curve(b, p, at)

invariant mark_uses_governing_curve:
    (MarkStruck(b, at, _) and Curve(b, price, pub) and pub at_or_before at and not (exists later: Curve(b, _, later) and later at_or_before at and later strictly_after pub)) implies price <= 100000
"#,
    );
    let (invariant, predicates) = governing_finding(&found).expect("timestamps fire too");
    assert_eq!(invariant, "mark_uses_governing_curve");
    assert_eq!(predicates, ["Curve"]);
}

// Near-misses that must stay clean: the lint accuses the pattern, not
// ordinary temporal logic.
#[test]
fn a_uniqueness_not_exists_with_no_date_compare_stays_clean() {
    assert_eq!(
        lints_of(
            r#"
program unique_shape

predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

invariant one_rate_per_meter:
    (Tariff(m, rate, ef) and not (exists other: Tariff(m, other, ef) and other != rate)) implies rate <= 1000
"#,
        ),
        vec![]
    );
}

#[test]
fn a_date_window_without_the_not_exists_tiebreak_stays_clean() {
    assert_eq!(
        lints_of(
            r#"
program window

predicate Reading(meter: Subject, day: Date, kwh: Decimal)
predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)

transformation record_reading(m, d, k):
    admit Reading(m, d, k)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

invariant priced_by_any_effective_tariff:
    (Reading(m, d, _) and Tariff(m, rate, ef) and ef on_or_before d) implies rate <= 1000
"#,
        ),
        vec![]
    );
}

#[test]
fn a_selection_in_the_consequent_stays_clean() {
    assert_eq!(
        lints_of(
            r#"
program consequent_side

predicate Reading(meter: Subject, day: Date, kwh: Decimal)
predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)

transformation record_reading(m, d, k):
    admit Reading(m, d, k)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

invariant every_reading_has_a_governing_tariff:
    Reading(m, d, _) implies (exists ef: Tariff(m, _, ef) and ef on_or_before d and not (exists later: Tariff(m, _, later) and later on_or_before d and later after ef))
"#,
        ),
        vec![]
    );
}

// Evidence never crosses `or` branches: a candidate claim in one
// branch and the excluder in another is a pattern no branch contains.
#[test]
fn evidence_does_not_combine_across_or_branches() {
    assert_eq!(
        lints_of(
            r#"
program split_branches

predicate Reading(meter: Subject, day: Date, kwh: Decimal)
predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)

transformation record_reading(m, d, k):
    admit Reading(m, d, k)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

invariant split:
    ((Reading(m, d, _) and Tariff(m, rate, ef) and ef on_or_before d and rate <= 1000) or (Reading(m2, d2, _) and not (exists later: Tariff(m2, _, later) and later on_or_before d2 and later before d2))) implies 1 <= 1
"#,
        ),
        vec![]
    );
}

// A temporal comparison inside the negated exists that does not relate
// the excluded version to the candidate is not a tiebreak.
#[test]
fn an_unrelated_temporal_compare_in_the_not_exists_stays_clean() {
    assert_eq!(
        lints_of(
            r#"
program unrelated_compare

predicate Invoice(invoice_id: Subject, issued: Date, due: Date)
predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)
predicate Reading(meter: Subject, day: Date, kwh: Decimal)

transformation record(inv, issued, due, m, d, k):
    admit Invoice(inv, issued, due)
    admit Reading(m, d, k)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

invariant odd_but_not_a_selection:
    (Reading(m, d, _) and Invoice(inv, issued, due) and Tariff(m, rate, ef) and ef on_or_before d and not (exists x: Tariff(m, _, x) and issued before due)) implies rate <= 1000
"#,
        ),
        vec![]
    );
}

// Companion shapes that must NOT suppress: a guarantee that is
// optional, conditional, or undated does not close the hole.
#[test]
fn a_disjunctive_companion_does_not_suppress() {
    let source = format!(
        "{TARIFF_SELECTION}
predicate Exceptional(meter: Subject)

transformation flag(m):
    admit Exceptional(m)

invariant weak_backstop:
    Reading(m, d, _) implies (Exceptional(m) or (exists e: Tariff(m, _, e) and e on_or_before d))
"
    );
    let found = lints_of(&source);
    assert!(
        governing_finding(&found).is_some(),
        "an or-branch witness is not a guarantee: {found:?}"
    );
}

#[test]
fn a_conditional_companion_does_not_suppress() {
    let source = format!(
        "{TARIFF_SELECTION}
predicate Flagged(meter: Subject)

transformation flag(m):
    admit Flagged(m)

invariant conditional_backstop:
    Reading(m, d, _) implies (Flagged(m) implies (exists e: Tariff(m, _, e) and e on_or_before d))
"
    );
    let found = lints_of(&source);
    assert!(
        governing_finding(&found).is_some(),
        "a conditional witness is not a guarantee: {found:?}"
    );
}

#[test]
fn an_undated_existence_companion_does_not_suppress() {
    let source = format!(
        "{TARIFF_SELECTION}
invariant undated_backstop:
    Reading(m, d, _) implies (exists e: Tariff(m, _, e))
"
    );
    let found = lints_of(&source);
    assert!(
        governing_finding(&found).is_some(),
        "some-P-somewhere is not an effective-by-coordinate witness: {found:?}"
    );
}

// An invariant cannot back itself: the companion is by definition a
// different rule.
#[test]
fn an_invariant_cannot_suppress_its_own_finding() {
    let found = lints_of(
        r#"
program self_backing

predicate Reading(meter: Subject, day: Date, kwh: Decimal)
predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)

transformation record_reading(m, d, k):
    admit Reading(m, d, k)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

invariant selects_and_promises:
    (Reading(m, d, _) and Tariff(m, rate, ef) and ef on_or_before d and not (exists later: Tariff(m, _, later) and later on_or_before d and later after ef)) implies (exists e2: Tariff(m, _, e2) and e2 on_or_before d)
"#,
    );
    assert!(
        governing_finding(&found).is_some(),
        "self-suppression must be impossible: {found:?}"
    );
}

// Partial backing pins the semantics of `predicates`: only UNBACKED
// selected predicates are named.
#[test]
fn partial_backing_names_only_the_unbacked_predicate() {
    let found = lints_of(
        r#"
program partial

predicate Reading(meter: Subject, day: Date, kwh: Decimal)
predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)
predicate VatRate(meter: Subject, rate: Decimal, effective_from: Date)

transformation record_reading(m, d, k):
    admit Reading(m, d, k)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

transformation set_vat(m, r, ef):
    admit VatRate(m, r, ef)

invariant priced_and_taxed_by_governing_versions:
    (Reading(m, d, _) and Tariff(m, t_rate, t_ef) and t_ef on_or_before d and not (exists t_later: Tariff(m, _, t_later) and t_later on_or_before d and t_later after t_ef) and VatRate(m, v_rate, v_ef) and v_ef on_or_before d and not (exists v_later: VatRate(m, _, v_later) and v_later on_or_before d and v_later after v_ef)) implies t_rate + v_rate <= 1000

invariant every_reading_day_has_a_tariff:
    Reading(m, d, _) implies (exists e: Tariff(m, _, e) and e on_or_before d)
"#,
    );
    let (invariant, predicates) = governing_finding(&found).expect("the unbacked half fires");
    assert_eq!(invariant, "priced_and_taxed_by_governing_versions");
    assert_eq!(predicates, ["VatRate"], "Tariff is backed, VatRate is not");
}

// A companion whose witness lives behind a define still suppresses.
#[test]
fn a_companion_spelled_through_a_define_suppresses() {
    let source = format!(
        "{TARIFF_SELECTION}
define has_effective_tariff(m, d):
    exists e: Tariff(m, _, e) and e on_or_before d

invariant every_reading_day_has_a_tariff:
    Reading(m, d, _) implies has_effective_tariff(m, d)
"
    );
    assert_eq!(lints_of(&source), vec![], "the define expands: {source}");
}

// Generated discipline invariants are machinery, never flagged; the
// authored selection still is.
#[test]
fn discipline_invariants_are_never_flagged() {
    let found = lints_of(
        r#"
program disciplined

predicate Reading(meter: Subject, day: Date, kwh: Decimal)
predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)
    unique by (meter, effective_from)

transformation record_reading(m, d, k):
    admit Reading(m, d, k)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

invariant reading_priced_by_governing_tariff:
    (Reading(m, d, _) and Tariff(m, rate, ef) and ef on_or_before d and not (exists later: Tariff(m, _, later) and later on_or_before d and later after ef)) implies rate <= 1000
"#,
    );
    assert_eq!(found.len(), 1, "only the authored invariant: {found:?}");
    let (invariant, _) = governing_finding(&found).expect("the authored finding");
    assert_eq!(invariant, "reading_priced_by_governing_tariff");
}

// Excluding a strictly EARLIER version selects the earliest one, which
// is just as vacuous over an empty set.
#[test]
fn an_earliest_version_selection_fires_too() {
    let found = lints_of(
        r#"
program earliest

predicate Reading(meter: Subject, day: Date, kwh: Decimal)
predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)

transformation record_reading(m, d, k):
    admit Reading(m, d, k)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

invariant reading_priced_by_first_tariff:
    (Reading(m, d, _) and Tariff(m, rate, ef) and ef on_or_before d and not (exists earlier: Tariff(m, _, earlier) and earlier on_or_before d and earlier before ef)) implies rate <= 1000
"#,
    );
    let (invariant, predicates) = governing_finding(&found).expect("the earliest twin fires");
    assert_eq!(invariant, "reading_priced_by_first_tariff");
    assert_eq!(predicates, ["Tariff"]);
}

// A candidate bounded on-or-AFTER the coordinate is a forward window,
// not "the version in force", so it stays clean.
#[test]
fn a_forward_window_does_not_fire() {
    assert_eq!(
        lints_of(
            r#"
program forward_window

predicate Reading(meter: Subject, day: Date, kwh: Decimal)
predicate Tariff(meter: Subject, rate: Decimal, effective_from: Date)

transformation record_reading(m, d, k):
    admit Reading(m, d, k)

transformation set_tariff(m, r, ef):
    admit Tariff(m, r, ef)

invariant next_tariff_capped:
    (Reading(m, d, _) and Tariff(m, rate, ef) and ef on_or_after d and not (exists later: Tariff(m, _, later) and later after ef)) implies rate <= 1000
"#,
        ),
        vec![]
    );
}

// A witness only after the coordinate closes no on-or-before hole, so
// it must not suppress.
#[test]
fn a_future_only_companion_does_not_suppress() {
    let source = format!(
        "{TARIFF_SELECTION}
invariant future_backstop:
    Reading(m, d, _) implies (exists e: Tariff(m, _, e) and e after d)
"
    );
    let found = lints_of(&source);
    assert!(
        governing_finding(&found).is_some(),
        "a future-only witness is not a backstop: {found:?}"
    );
}

/// A current pointer read only as an `if` condition still decides what a
/// permanent record's rule expects, so retracting it rewrites history.
/// The condition counts whatever its polarity.
const COND_POINTER: &str = r#"
program cond_pointer

predicate Charge(charge_id: Subject, amount: Decimal)
    append only
predicate CurrentDiscount(charge_id: Subject, rate_id: Subject)
    current pointer by (charge_id)

transformation record(c, amount):
    admit Charge(c, amount)

transformation point(c, r):
    admit CurrentDiscount(c, r)

invariant amount_follows_the_discount:
    Charge(c, amount) implies amount = if(CurrentDiscount(c, _), 90, 100)
"#;

#[test]
fn a_pointer_read_only_as_a_condition_triggers_gate_vs_invariant() {
    let found = lints_of(COND_POINTER);
    assert!(
        found.iter().any(|l| matches!(
            l,
            Lint::GateVsInvariant { pointer, .. } if pointer == "CurrentDiscount"
        )),
        "the condition selects the expected value, so the pointer is a \
         dependency of the rule's meaning: {found:?}"
    );
}

#[test]
fn a_pointer_read_only_in_an_extremum_target_triggers_it() {
    let figure = "if(CurrentDiscount(c, _), 90, 100)";
    let found = lints_of(&COND_POINTER.replace(figure, &format!("max({figure} | Charge(c, _))")));
    assert!(
        found.iter().any(|l| matches!(
            l,
            Lint::GateVsInvariant { pointer, .. } if pointer == "CurrentDiscount"
        )),
        "the target is part of the expected value: {found:?}"
    );
}

#[test]
fn a_pointer_under_not_in_the_condition_also_triggers_it() {
    let source = COND_POINTER.replace(
        "if(CurrentDiscount(c, _), 90, 100)",
        "if(not CurrentDiscount(c, _), 100, 90)",
    );
    let found = lints_of(&source);
    assert!(
        found.iter().any(|l| matches!(
            l,
            Lint::GateVsInvariant { pointer, .. } if pointer == "CurrentDiscount"
        )),
        "absence flips the branch just as presence does: {found:?}"
    );
}

#[test]
fn a_conditional_claim_is_not_a_governing_selection_false_positive() {
    // A plain claim in a condition needs no totality companion:
    // absence lawfully selects the other branch.
    let found = lints_of(COND_POINTER);
    assert!(
        governing_finding(&found).is_none(),
        "a condition is not an effective-time selection: {found:?}"
    );
}

#[test]
fn a_conditional_under_an_outer_negation_still_triggers_it() {
    // Negating the whole equality flips polarity around the conditional,
    // yet the hazard remains. Charge(c, 100) passes while the pointer
    // selects 90; retracting it selects 100 and the charge breaks the rule.
    let source = COND_POINTER.replace(
        "implies amount = if(CurrentDiscount(c, _), 90, 100)",
        "implies not (amount = if(CurrentDiscount(c, _), 90, 100))",
    );
    let found = lints_of(&source);
    assert!(
        found.iter().any(|l| matches!(
            l,
            Lint::GateVsInvariant { pointer, .. } if pointer == "CurrentDiscount"
        )),
        "outer polarity must not hide the selection dependency: {found:?}"
    );
}

/// The case-width findings alone, as (invariant, key, unnamed).
fn case_width(source: &str) -> Vec<(String, Vec<String>, Vec<String>)> {
    lints_of(source)
        .into_iter()
        .filter_map(|l| match l {
            Lint::CaseWiderThanClaim {
                invariant,
                key,
                unnamed,
                ..
            } => Some((invariant, key, unnamed)),
            _ => None,
        })
        .collect()
}

/// A run's dates must run forwards; `run` identifies a run.
const RUNS: &str = r#"
program runs
predicate Run(run: Subject, starts_on: Date, ends_on: Date, label: Subject)
    unique by (run)
transformation record(r, s, e, l):
    admit Run(r, s, e, l)
invariant runs_run_forwards:
    PATTERN implies starts_on on_or_before ends_on
"#;

fn runs(pattern: &str) -> String {
    RUNS.replace("PATTERN", pattern)
}

#[test]
fn a_pattern_that_leaves_the_declared_key_unconstrained_fires_and_names_it() {
    let found = lints_of(&runs("Run(_, starts_on, ends_on, _)"));
    let [lint] = found.as_slice() else {
        panic!("one finding: {found:?}");
    };
    assert_eq!(
        lint.to_string(),
        "invariant `runs_run_forwards` checks every `Run` sharing `starts_on` and `ends_on`, \
         because its pattern leaves declared-key field `run` unconstrained; constraining `run` \
         completes a uniqueness key and narrows the case to the one `Run` a proposal identifies. \
         Binding `run` to a fresh variable keeps the rule's meaning and moves the programme's \
         hash; a variable the rule already uses, or a literal, narrows the rule"
    );
}

#[test]
fn naming_or_fixing_the_key_silences_it() {
    assert!(case_width(&runs("Run(run, starts_on, ends_on, _)")).is_empty());
    assert!(case_width(&runs("Run(#the_run, starts_on, ends_on, _)")).is_empty());
}

#[test]
fn without_a_declared_key_the_advice_is_conditional() {
    let found =
        lints_of(&runs("Run(_, starts_on, ends_on, _)").replace("    unique by (run)\n", ""));
    let [lint] = found.as_slice() else {
        panic!("one finding: {found:?}");
    };
    let message = lint.to_string();
    assert!(
        message.contains("leaves `run` and `label` unnamed"),
        "{message}"
    );
    assert!(
        message.contains("has no declared uniqueness key"),
        "{message}"
    );
}

/// A disjunction in the antecedent makes admission check the whole
/// invariant, so naming a field would narrow nothing. Arithmetic and a
/// builtin over the pattern's own terms do not, and nor does a
/// disjunction in the consequent: a rule using them is bounded and
/// hinted.
#[test]
fn a_rule_admission_checks_whole_gets_no_case_hint() {
    let whole = RUNS.replace(
        "PATTERN implies starts_on on_or_before ends_on",
        "(Run(_, starts_on, ends_on, _) or Run(_, ends_on, starts_on, _)) implies starts_on on_or_before ends_on",
    );
    let consequent_or = RUNS.replace(
        "PATTERN implies starts_on on_or_before ends_on",
        "Run(_, starts_on, ends_on, _) implies (starts_on on_or_before ends_on or ends_on on_or_before starts_on)",
    );
    assert_eq!(
        case_width(&consequent_or).len(),
        1,
        "{:?}",
        lints_of(&consequent_or)
    );
    let bounded = RUNS.replace(
        "PATTERN implies starts_on on_or_before ends_on",
        "Run(_, starts_on, ends_on, _) implies (starts_on - ends_on) <= abs(ends_on - starts_on)",
    );
    assert_eq!(case_width(&bounded).len(), 1, "{:?}", lints_of(&bounded));
    assert!(case_width(&whole).is_empty(), "{:?}", lints_of(&whole));
}

/// A second claim pattern: the case spans two predicates.
#[test]
fn a_rule_reading_a_second_claim_gets_no_case_hint() {
    let two = RUNS.replace(
        "invariant runs_run_forwards:\n    PATTERN implies starts_on on_or_before ends_on",
        "predicate Label(label: Subject)\ninvariant labelled:\n    Run(_, _, _, label) implies Label(label)",
    );
    assert!(case_width(&two).is_empty(), "{:?}", lints_of(&two));
}

/// A defined call: the pattern to fix might live in the definition, so
/// advice placed on the invariant could point at the wrong source.
#[test]
fn a_rule_calling_a_definition_gets_no_case_hint() {
    let defined = RUNS.replace(
        "invariant runs_run_forwards:\n    PATTERN implies starts_on on_or_before ends_on",
        "define forwards(s, e): s on_or_before e\ninvariant runs_run_forwards:\n    Run(_, starts_on, ends_on, _) implies forwards(starts_on, ends_on)",
    );
    assert!(case_width(&defined).is_empty(), "{:?}", lints_of(&defined));
}

/// Identity comes from every discipline, not only `unique by`: an
/// `effective by (charge) on (from)` key is (charge, from), and the
/// key closest to constrained is the one named.
#[test]
fn every_enforced_key_counts_and_the_closest_is_named() {
    let source = r#"
program rates
predicate Rate(charge: Subject, from: Date, amount: Decimal, note: Subject)
    effective by (charge) on (from) partial
transformation set(c, f, a, n):
    admit Rate(c, f, a, n)
invariant rates_are_non_negative:
    PATTERN implies 0 <= amount
"#;
    let full = case_width(&source.replace("PATTERN", "Rate(charge, from, amount, _)"));
    assert!(
        full.is_empty(),
        "the effective-by key is constrained: {full:?}"
    );
    let partial = case_width(&source.replace("PATTERN", "Rate(charge, _, amount, _)"));
    assert_eq!(
        partial,
        vec![(
            "rates_are_non_negative".to_string(),
            vec!["from".to_string()],
            vec!["from".to_string(), "note".to_string()],
        )]
    );
}

/// Two keys equally far from constrained: the first declared is named,
/// so the advice is stable however often `check` runs.
#[test]
fn equally_close_keys_name_the_first_declared() {
    let source = r#"
program ties
predicate Slot(by_site: Subject, by_code: Subject, size: Decimal)
    unique by (by_site)
    unique by (by_code)
transformation add(s, c, n):
    admit Slot(s, c, n)
invariant sizes_are_positive:
    Slot(_, _, size) implies 0 < size
"#;
    assert_eq!(
        case_width(source),
        vec![(
            "sizes_are_positive".to_string(),
            vec!["by_site".to_string()],
            vec!["by_site".to_string(), "by_code".to_string()],
        )]
    );
}

/// The closest key wins over declaration order: the first key declared
/// lacks two fields, a later one from another discipline lacks one.
#[test]
fn the_closest_key_is_named_even_when_declared_later() {
    let source = r#"
program bays
predicate Bay(site: Subject, bay: Subject, code: Subject, size: Decimal)
    unique by (site, bay)
    current pointer by (code)
transformation add(s, b, c, n):
    admit Bay(s, b, c, n)
invariant sizes_are_positive:
    Bay(_, _, _, size) implies 0 < size
"#;
    let found = case_width(source);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].1, vec!["code".to_string()]);
}

/// A literal constrains a key only where admission compares it: Subject
/// and Decimal literals narrow the impact plan, a Date literal matches
/// every delta, so a key fixed by one is still unconstrained.
#[test]
fn a_literal_the_planner_does_not_compare_leaves_the_key_open() {
    let source = r#"
program days
predicate Day(day: Date, amount: Decimal)
    unique by (day)
transformation set(d, a):
    admit Day(d, a)
invariant new_year_is_positive:
    Day(@2026-01-01, amount) implies amount > 0
"#;
    let found = case_width(source);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].1, vec!["day".to_string()]);
}

/// A composite key with one field already constrained: the message names
/// only the missing field, and says it completes the key.
#[test]
fn a_partly_constrained_key_names_only_its_missing_field() {
    let source = r#"
program rates
predicate Rate(charge: Subject, from: Date, amount: Decimal)
    effective by (charge) on (from) partial
transformation set(c, f, a):
    admit Rate(c, f, a)
invariant rates_are_non_negative:
    Rate(charge, _, amount) implies 0 <= amount
"#;
    let found = lints_of(source);
    let message = found
        .iter()
        .find(|l| matches!(l, Lint::CaseWiderThanClaim { .. }))
        .expect("a case-width finding")
        .to_string();
    assert!(
        message.contains("leaves declared-key field `from` unconstrained; constraining `from` completes a uniqueness key"),
        "{message}"
    );
}

/// The re-match findings among `found`, as (transformation, variable,
/// first, again).
fn rematches(found: &[Lint]) -> Vec<(&str, &str, usize, usize)> {
    found
        .iter()
        .filter_map(|l| match l {
            Lint::RequireRematch {
                transformation,
                variable,
                first,
                again,
            } => Some((transformation.as_str(), variable.as_str(), *first, *again)),
            _ => None,
        })
        .collect()
}

const ENTRY_HEAD: &str = "
program contest

predicate RoundOpen(contest: Subject, round_id: Subject)
predicate Enrolled(contest: Subject, participant: Subject)
predicate Entry(round_id: Subject, participant: Subject)

transformation enter(round_id):
";

fn entry(body: &str) -> Vec<Lint> {
    lints_of(&format!("{ENTRY_HEAD}{body}"))
}

/// The shape a contest author first wrote: "enrolled in this round's
/// contest" read as "enrolled in any contest", because each `require`
/// matches `contest` on its own.
#[test]
fn a_variable_matched_by_a_require_and_named_again_is_a_hint() {
    let found = entry(
        "    require RoundOpen(contest, round_id)
    require Enrolled(contest, actor)
    admit Entry(round_id, actor)
",
    );
    assert_eq!(rematches(&found), vec![("enter", "contest", 0, 1)]);
    let message = found
        .iter()
        .find(|l| matches!(l, Lint::RequireRematch { .. }))
        .unwrap()
        .to_string();
    assert!(
        message.contains("statement 1") && message.contains("statement 2"),
        "{message}"
    );
    assert!(message.contains("`bind`"), "{message}");
}

/// A `forall` keeps only its own variable local: an outer name inside it
/// is still matched afresh.
#[test]
fn an_outer_variable_inside_a_forall_is_still_a_hint() {
    let found = entry(
        "    require RoundOpen(contest, round_id)
    require (forall p in Enrolled(contest, p): Entry(round_id, p))
    admit Entry(round_id, actor)
",
    );
    assert_eq!(rematches(&found), vec![("enter", "contest", 0, 1)]);
}

/// Two `require`s side by side in one loop body match independently too.
#[test]
fn a_rematch_inside_one_loop_body_is_a_hint() {
    let found = lints_of(
        "
program rounds

predicate RoundOpen(contest: Subject, round_id: Subject)
predicate Enrolled(contest: Subject, participant: Subject)
predicate Entry(round_id: Subject, participant: Subject)

transformation enter_all(round_ids):
    for round_id in round_ids:
        require RoundOpen(contest, round_id)
        require Enrolled(contest, actor)
        admit Entry(round_id, actor)
",
    );
    assert_eq!(rematches(&found), vec![("enter_all", "contest", 0, 0)]);
    let message = found
        .iter()
        .find(|l| matches!(l, Lint::RequireRematch { .. }))
        .unwrap()
        .to_string();
    assert!(message.contains("inside statement 1"), "{message}");
}

/// No hint where the variable is matched once and kept, renamed apart,
/// local to an aggregate, matched within one `require`, or bound by a
/// quantifier.
#[test]
fn a_single_or_intended_match_is_not_a_hint() {
    for body in [
        // Kept by `bind`, so every later use is the same value.
        "    bind RoundOpen(contest, round_id)
    require Enrolled(contest, actor)
    require RoundOpen(contest, _)
    admit Entry(round_id, actor)
",
        // Renamed: two independent matches, said so.
        "    require RoundOpen(contest, round_id)
    require Enrolled(other, actor)
    admit Entry(round_id, actor)
",
        // Both uses inside one `require`, where matches flow.
        "    require RoundOpen(contest, round_id) and Enrolled(contest, actor)
    admit Entry(round_id, actor)
",
        // A quantifier's own variable.
        "    require exists contest: RoundOpen(contest, round_id)
    require Enrolled(contest, actor)
    admit Entry(round_id, actor)
",
        // A `forall`'s own variable, in its source as in its body.
        "    require RoundOpen(contest, round_id)
    require (forall contest in Enrolled(contest, actor): RoundOpen(contest, round_id))
    admit Entry(round_id, actor)
",
    ] {
        assert_eq!(rematches(&entry(body)), vec![], "{body}");
    }
    // An aggregate's variable is its own, even under the same name.
    let found = lints_of(
        "
program fees

predicate Fee(account: Subject, amount: Decimal)
predicate Total(account: Subject, amount: Decimal)

transformation total(account):
    require Fee(account, amount)
    let sum_of = sum(amount | Fee(account, amount))
    admit Total(account, sum_of)
",
    );
    assert_eq!(rematches(&found), vec![]);
}

// ============================================================
// Change re-checks history: a retractable figure joined to history
// ============================================================

const DESK: &str = r#"
program desk
predicate Entry(entry: Subject, risk: Decimal)
    unique by (entry)
    append only
predicate Limit(desk: Subject, cap: Decimal)
    unique by (desk)
predicate Open(desk: Subject)
transformation record(e, r):
    admit Entry(e, r)
invariant RULE
"#;

fn desk(rule: &str) -> String {
    DESK.replace("RULE", rule)
}

fn rechecks(found: &[Lint]) -> Vec<(&str, &str)> {
    found
        .iter()
        .filter_map(|l| match l {
            Lint::ChangeRechecksHistory {
                append_only,
                retractable,
                ..
            } => Some((append_only.as_str(), retractable.as_str())),
            _ => None,
        })
        .collect()
}

/// The options desk's rule: a retractable limit compared against every
/// entry ever admitted, so tightening it is refused by old entries.
#[test]
fn a_retractable_figure_compared_against_history_is_hinted() {
    let found = lints_of(&desk(
        "risk_within_limit: Entry(e, risk) and Limit(_, cap) implies risk <= cap",
    ));
    assert_eq!(rechecks(&found), [("Entry", "Limit")]);
    let message = found[0].to_string();
    assert!(
        message.contains("joins retractable `Limit` with append-only `Entry`")
            && message.contains("a gate on the act that admits `Entry`"),
        "{message}"
    );
}

/// Presence alone is not the shape: retracting the claim makes the rule
/// vacuous for those records, and nothing is compared against them.
#[test]
fn a_retractable_claim_read_for_presence_only_is_not_hinted() {
    let found = lints_of(&desk(
        "entries_need_an_open_desk: Entry(e, _) and Open(d) implies Entry(e, _)",
    ));
    assert!(rechecks(&found).is_empty(), "{found:?}");
}

/// Two append-only records joined are history against history: nothing
/// changes under them.
#[test]
fn two_append_only_records_are_not_hinted() {
    let found = lints_of(
        &desk("entries_agree: Entry(e, risk) and Entry(f, other) implies risk <= other").replace(
            "predicate Limit(desk: Subject, cap: Decimal)\n    unique by (desk)\n",
            "predicate Limit(desk: Subject, cap: Decimal)\n    unique by (desk)\n    append only\n",
        ),
    );
    assert!(rechecks(&found).is_empty(), "{found:?}");
    let found = lints_of(
        &desk("risk_within_limit: Entry(e, risk) and Limit(_, cap) implies risk <= cap").replace(
            "predicate Limit(desk: Subject, cap: Decimal)\n    unique by (desk)\n",
            "predicate Limit(desk: Subject, cap: Decimal)\n    unique by (desk)\n    append only\n",
        ),
    );
    assert!(
        rechecks(&found).is_empty(),
        "declaring the limit append only is one honest answer: {found:?}"
    );
}

// ============================================================
// Names the generated client refuses
// ============================================================

fn client_names(found: &[Lint]) -> Vec<(&str, &str)> {
    found
        .iter()
        .filter_map(|l| match l {
            Lint::ClientName { owner, name } => Some((owner.as_str(), name.as_str())),
            _ => None,
        })
        .collect()
}

/// A Python keyword as a field or parameter is hinted at `check`, where
/// `generate python-client` would refuse the whole programme later.
#[test]
fn a_python_keyword_as_a_declared_name_is_hinted_at_check() {
    let found = lints_of(
        r#"
program names
predicate Interval(id: Subject, from: Timestamp)
intent Raised(id: Subject, class: Decimal)
transformation record(id, from):
    admit Interval(id, from)
    emit Raised(id, 1)
"#,
    );
    assert_eq!(
        client_names(&found),
        [
            ("a field of predicate `Interval`", "from"),
            ("a field of intent `Raised`", "class"),
            ("a parameter of transformation `record`", "from"),
        ]
    );
    assert!(
        found[0]
            .to_string()
            .contains("`generate python-client` refuses"),
        "{}",
        found[0]
    );
    let clean = lints_of(
        r#"
program names
predicate Interval(id: Subject, starts_at: Timestamp)
transformation record(id, starts_at):
    admit Interval(id, starts_at)
"#,
    );
    assert!(client_names(&clean).is_empty(), "{clean:?}");
}

/// A variable the append-only record already binds is a join key, not a
/// figure the retractable claim supplies: the consequent reading it does
/// not make the rule re-check history when the claim changes.
#[test]
fn a_join_key_read_in_the_consequent_is_not_a_compared_figure() {
    let joined = DESK
        .replace(
            "predicate Entry(entry: Subject, risk: Decimal)",
            "predicate Entry(entry: Subject, desk: Subject, risk: Decimal)",
        )
        .replace("    admit Entry(e, r)", "    admit Entry(e, #desk, r)")
        .replace(
            "transformation record(e, r):",
            "transformation record(e, r):\n    require Open(#desk)",
        );
    let silent = lints_of(&joined.replace(
        "RULE",
        "approved_entries: Entry(e, desk, _) and Limit(desk, cap) implies Open(desk)",
    ));
    assert!(rechecks(&silent).is_empty(), "{silent:?}");
    let fires = lints_of(&joined.replace(
        "RULE",
        "risk_within_limit: Entry(e, desk, risk) and Limit(desk, cap) implies risk <= cap",
    ));
    assert_eq!(rechecks(&fires), [("Entry", "Limit")]);
}

/// Two patterns of one retractable predicate: the first supplies nothing
/// the consequent compares, the second does, and the hint names it once.
#[test]
fn a_later_pattern_of_the_same_predicate_still_fires_once() {
    let found = lints_of(&desk(
        "risk_within_limit: Entry(e, risk) and Limit(d, _) and Limit(_, cap) implies risk <= cap",
    ));
    assert_eq!(rechecks(&found), [("Entry", "Limit")]);
}

const WIDE_ROW: &str = r#"
program wide

predicate Row(row: Subject, a: Decimal, b: Decimal, c: Decimal, d: Decimal)
    unique by (row)
predicate Importing(register: Subject)
intent Dropped(row: Subject, a: Decimal)

transformation drop_row(row):
    require importing: Importing(#tec)
    bind the_row: Row(row, a, b, c, d)
    retract Row(row, a, b, c, d)

transformation drop_row_and_tell(row):
    bind the_row: Row(row, a, b, c, d)
    retract Row(row, a, b, c, d)
    emit Dropped(row, a)

transformation drop_a_known_row(row, a, b, c, d):
    bind the_row: Row(row, a, b, c, d)
    retract Row(row, a, b, c, d)
"#;

/// The findings of the bind-only-to-retract hint, as (transformation,
/// bind, retract, pattern).
fn bind_only_to_retract(found: &[Lint]) -> Vec<(&str, usize, usize, &str)> {
    found
        .iter()
        .filter_map(|l| match l {
            Lint::BindOnlyToRetract {
                transformation,
                bind,
                retract,
                pattern,
                ..
            } => Some((transformation.as_str(), *bind, *retract, pattern.as_str())),
            _ => None,
        })
        .collect()
}

/// A bind whose every field serves only the retract that follows is
/// the hint's shape; the suggested pattern names the key and elides the
/// rest. A field read elsewhere, or no field bound at all, keeps it quiet.
#[test]
fn a_bind_that_only_feeds_a_retract_is_hinted_with_the_pattern_form() {
    let found = lints_of(WIDE_ROW);
    assert_eq!(
        bind_only_to_retract(&found),
        vec![("drop_row", 1, 2, "Row(row: row, ..)")],
        "{found:?}"
    );
}

const NESTED_USE: &str = r#"
program nested_use

predicate Row(row: Subject, a: Decimal)
    unique by (row)
predicate Flag(row: Subject)
intent Dropped(row: Subject, a: Decimal)

transformation in_a_branch(row, loud: Bool):
    bind the_row: Row(row, a)
    retract Row(row, a)
    if loud = true:
        emit Dropped(row, a)

transformation in_an_else(row, quiet: Bool):
    bind the_row: Row(row, a)
    retract Row(row, a)
    if quiet = true:
        emit Dropped(row, 0)
    else:
        emit Dropped(row, a)

transformation in_a_loop(row):
    bind the_row: Row(row, a)
    retract Row(row, a)
    for Flag(row):
        emit Dropped(row, a)
"#;

/// A field read anywhere later keeps the hint quiet, however deep: in an
/// `if` branch, an `else` branch or a `for` body. Dropping the bind there
/// would leave the field unbound where it is read.
#[test]
fn a_field_read_in_a_nested_body_keeps_the_hint_quiet() {
    let found = lints_of(NESTED_USE);
    assert_eq!(bind_only_to_retract(&found), vec![], "{found:?}");
}

const KEYS: &str = r#"
program keys

predicate Loose(batch: Subject, amount: Decimal)
predicate Keyed(id: Subject, amount: Decimal)
    unique by (id)
predicate Pair(left: Subject, right: Subject, amount: Decimal)
    unique by (left, right)

transformation drop_loose(batch):
    bind row: Loose(batch, amount)
    retract Loose(batch, amount)

transformation drop_some_keyed():
    bind row: Keyed(id, amount)
    retract Keyed(id, amount)

transformation drop_half_pair(left):
    bind row: Pair(left, right, amount)
    retract Pair(left, right, amount)

transformation drop_pair(left, right):
    bind row: Pair(left, right, amount)
    retract Pair(left, right, amount)
"#;

/// The hint is safe only where the kept fields pin one claim: it stays
/// silent for a predicate with no uniqueness key, for a key the bind
/// itself introduces, and for a composite key only half grounded; it
/// fires once every key field is grounded before the bind.
#[test]
fn the_hint_needs_a_grounded_uniqueness_key() {
    let found = lints_of(KEYS);
    assert_eq!(
        bind_only_to_retract(&found),
        vec![("drop_pair", 0, 1, "Pair(left: left, right: right, ..)")],
        "{found:?}"
    );
}

/// Why the hint is conservative: over two matching claims a `bind`
/// errors, where a pattern retract removes both.
#[test]
fn a_bind_over_two_matches_errors_where_a_pattern_retract_removes_both() {
    use morpholog_core::{EvalError, Outcome, State};
    use morpholog_test_support::{Example, claim_instance, dec_str, subj};
    let program = parse_program(
        "program two

predicate Loose(batch: Subject, amount: Decimal)

transformation drop_bound(batch):
    bind row: Loose(batch, amount)
    retract Loose(batch, amount)

transformation drop_pattern(batch):
    retract Loose(batch: batch, ..)
",
    )
    .expect("parses");
    let ex = Example::new(&program);
    let two = State::from_claims(vec![
        claim_instance("Loose", &[subj("a"), dec_str("10")]),
        claim_instance("Loose", &[subj("a"), dec_str("20")]),
    ]);
    let bound = program
        .transformations
        .iter()
        .find(|t| t.name.as_str() == "drop_bound")
        .unwrap();
    let pattern = program
        .transformations
        .iter()
        .find(|t| t.name.as_str() == "drop_pattern")
        .unwrap();
    assert!(
        matches!(
            ex.propose(bound, vec![subj("a")], &two),
            Err(EvalError::TypeMismatch(_))
        ),
        "a bind over two matches is an error"
    );
    match ex.propose(pattern, vec![subj("a")], &two) {
        Ok(Outcome::Accepted {
            retracted_claims, ..
        }) => assert_eq!(retracted_claims.len(), 2, "a pattern retract removes both"),
        other => panic!("{other:?}"),
    }
}

const SUM_OVER_CALL: &str = "program sum_over_call
predicate Alloc(allocation: Subject, item: Subject, q: Decimal)
predicate Stock(item: Subject, on_hand: Decimal)
predicate Allocated(item: Subject, q: Decimal)
define alloc(allocation, item, q):
    Alloc(allocation, item, q)
derived Allocated(item):
    over Stock(item: item, ..)
    value q = sum(q | alloc(_, item, q))
transformation allocate(allocation, item, q):
    require within: sum(x | alloc(_, item, x)) + q <= value Stock(item, _)
    admit Alloc(allocation, item, q)
transformation receive(item, on_hand):
    admit Stock(item, on_hand)
";

/// A sum over a definition called with `_` collapses claims that differ
/// only there, and the hint names the rule, the definition and the
/// parameter, once per call.
#[test]
fn a_wildcarded_call_under_a_sum_is_hinted_in_every_rule_that_holds_one() {
    let found: Vec<(String, String, Vec<String>)> = lints_of(SUM_OVER_CALL)
        .into_iter()
        .filter_map(|l| match l {
            Lint::WildcardedCallUnderSum {
                owner,
                definition,
                parameters,
            } => Some((owner, definition, parameters)),
            _ => None,
        })
        .collect();
    assert_eq!(
        found,
        vec![
            (
                "transformation `allocate`".to_string(),
                "alloc".to_string(),
                vec!["allocation".to_string()]
            ),
            (
                "derived `Allocated`".to_string(),
                "alloc".to_string(),
                vec!["allocation".to_string()]
            ),
        ],
        "transformations first, then derived claims, as the walk goes"
    );
    let shown = lints_of(SUM_OVER_CALL)[0].to_string();
    assert!(
        shown.contains("called with `_` for `allocation`") && shown.contains("count as one"),
        "{shown}"
    );
}

/// Naming the argument counts each claim; a wildcard in a claim pattern
/// under a sum collapses nothing; a wildcarded call outside a sum is a
/// truth test. None of these is hinted.
#[test]
fn the_wildcarded_call_hint_stays_silent_where_nothing_collapses() {
    let named = SUM_OVER_CALL
        .replace("sum(q | alloc(_, item, q))", "sum(q | alloc(a, item, q))")
        .replace("sum(x | alloc(_, item, x))", "sum(x | alloc(a, item, x))");
    assert!(
        !lints_of(&named)
            .iter()
            .any(|l| matches!(l, Lint::WildcardedCallUnderSum { .. })),
        "a named argument counts each claim"
    );
    let pattern = SUM_OVER_CALL
        .replace("sum(q | alloc(_, item, q))", "sum(q | Alloc(_, item, q))")
        .replace("sum(x | alloc(_, item, x))", "sum(x | Alloc(_, item, x))");
    assert!(
        !lints_of(&pattern)
            .iter()
            .any(|l| matches!(l, Lint::WildcardedCallUnderSum { .. })),
        "a wildcard in a claim pattern collapses nothing"
    );
    let truth = "program truth
predicate Alloc(allocation: Subject, item: Subject, q: Decimal)
predicate Out(item: Subject)
define alloc(allocation, item, q):
    Alloc(allocation, item, q)
transformation mark(item):
    require alloc(_, item, _)
    admit Out(item)
";
    assert!(
        !lints_of(truth)
            .iter()
            .any(|l| matches!(l, Lint::WildcardedCallUnderSum { .. })),
        "a call outside a sum is a truth test"
    );
}

/// An invoice's total through the condition `charge`, with `key` declared
/// on its lines.
fn invoice_total(key: &str, declarations: &str, condition: &str, sum: &str) -> String {
    format!(
        "program invoice_total
predicate Line(line: Subject, invoice: Subject, version: Decimal, amount: Decimal)
    unique by ({key})
predicate Total(invoice: Subject, amount: Decimal)
{declarations}define charge({condition}
transformation close(invoice):
    let total = {sum}
    admit Total(invoice, total)
"
    )
}

/// What the hint says the condition under a sum leaves out, as
/// `Pattern.field`.
fn left_out(programme: &str) -> Vec<String> {
    lints_of(programme)
        .into_iter()
        .filter_map(|l| match l {
            Lint::HiddenNameUnderSum {
                pattern, fields, ..
            } => Some(format!("{pattern}.{}", fields.join("+"))),
            _ => None,
        })
        .collect()
}

const HIDES_THE_LINE: &str = "invoice, amount): Line(line, invoice, _, amount)";
const SUM_OF_CHARGES: &str = "sum(a | charge(invoice, a))";

/// A condition that leaves out the name telling two claims apart makes a
/// sum through it too small, and the hint names what it leaves out.
#[test]
fn a_name_hidden_in_a_condition_under_a_sum_is_hinted() {
    use morpholog_test_support::{Example, claim_instance, dec, subj};
    let two_lines = State::from_claims(vec![
        claim_instance("Line", &[subj("l1"), subj("i"), dec(1), dec(10)]),
        claim_instance("Line", &[subj("l2"), subj("i"), dec(1), dec(10)]),
    ]);
    let total = |programme: &str| {
        let program = parse_program(programme).unwrap();
        let ex = Example::new(&program);
        match ex
            .propose(&program.transformations[0], vec![subj("i")], &two_lines)
            .unwrap()
        {
            Outcome::Accepted {
                asserted_claims, ..
            } => asserted_claims[0].args[1].clone(),
            Outcome::Rejected { reason } => panic!("{reason:?}"),
        }
    };

    let hidden = invoice_total("line", "", HIDES_THE_LINE, SUM_OF_CHARGES);
    assert_eq!(left_out(&hidden), ["Line.line"]);
    assert_eq!(total(&hidden), dec(10), "two lines of 10, counted once");
    let shown = lints_of(&hidden)[0].to_string();
    assert!(
        shown.contains("sums over `charge`, which leaves out `line` of `Line`"),
        "{shown}"
    );

    let passed_on = invoice_total(
        "line",
        "",
        "line, invoice, amount): Line(line, invoice, _, amount)",
        "sum(a | charge(l, invoice, a))",
    );
    assert_eq!(left_out(&passed_on), [""; 0]);
    assert_eq!(total(&passed_on), dec(20));
}

const THE_LAST_VERSION: &str = "invoice, amount): Line(_, invoice, v, amount) and not (exists later: Line(_, invoice, later, _) and later > v)";
const ONE_LINE_EACH: &str =
    "predicate Only(invoice: Subject, line: Subject)\n    unique by (invoice)\n";
const THE_ONLY_LINE: &str =
    "invoice, amount): Only(invoice, line) and Line(line, invoice, _, amount)";

/// Where the rules leave one match for each answer, or the sum does not
/// take its figure from the call, nothing is lost and nothing is said.
#[test]
fn the_hidden_name_hint_is_silent_where_nothing_collapses() {
    for (why, key, declarations, condition, sum) in [
        (
            "the call names the key",
            "invoice",
            "",
            HIDES_THE_LINE,
            SUM_OF_CHARGES,
        ),
        (
            "one line for each version, and only the last",
            "invoice, version",
            "",
            THE_LAST_VERSION,
            SUM_OF_CHARGES,
        ),
        (
            "another claim gives the one line",
            "line",
            ONE_LINE_EACH,
            THE_ONLY_LINE,
            SUM_OF_CHARGES,
        ),
        (
            "the call tests a line the sum already has",
            "line",
            "",
            HIDES_THE_LINE,
            "sum(a | Line(_, invoice, _, a) and charge(invoice, a))",
        ),
        (
            "different amounts are what is counted",
            "line",
            "",
            HIDES_THE_LINE,
            "sum(1 | charge(invoice, a))",
        ),
        (
            "each branch gives one line",
            "line",
            "predicate Only(invoice: Subject, line: Subject)\n    unique by (invoice)
predicate Spare(invoice: Subject, line: Subject)\n    unique by (invoice)
define either(invoice, line): Only(invoice, line) or Spare(invoice, line)\n",
            "invoice, amount): either(invoice, line) and Line(line, invoice, _, amount)",
            SUM_OF_CHARGES,
        ),
        (
            "two branches say the same",
            "invoice",
            ONE_LINE_EACH,
            "invoice, amount): Line(_, invoice, _, amount) or (Only(invoice, _) and Line(_, invoice, amount, _))",
            SUM_OF_CHARGES,
        ),
    ] {
        let programme = invoice_total(key, declarations, condition, sum);
        assert_eq!(left_out(&programme), [""; 0], "{why}\n{programme}");
    }
}

/// Each silent case above speaks once the thing that settled it is gone.
#[test]
fn the_hidden_name_hint_speaks_when_the_rules_leave_two_matches() {
    let many_lines = ONE_LINE_EACH.replace("    unique by (invoice)\n", "");
    let inner = "define of_invoice(invoice, amount): Line(line, invoice, _, amount)\n";
    for (why, key, declarations, condition, expected) in [
        (
            "two lines can share the last version",
            "line",
            "",
            THE_LAST_VERSION,
            "Line.line",
        ),
        (
            "the last version of some other invoice",
            "invoice, version",
            "",
            "invoice, amount): Line(_, invoice, v, amount) and not (exists later: Line(_, #other, later, _) and later > v)",
            "Line.version",
        ),
        (
            "later versions past a point still stand",
            "invoice, version",
            "",
            "invoice, amount): Line(_, invoice, v, amount) and not (exists later: Line(_, invoice, later, _) and later > v and later < 9)",
            "Line.version",
        ),
        (
            "the other claim can give several lines",
            "line",
            &many_lines,
            THE_ONLY_LINE,
            "Only.line",
        ),
        (
            "one branch leaves the line out",
            "line",
            "",
            "invoice, amount): Line(line, invoice, _, amount) or Total(invoice, amount)",
            "Line.line",
        ),
        (
            "hidden one condition further in",
            "line",
            inner,
            "invoice, amount): of_invoice(invoice, amount)",
            "Line.line",
        ),
    ] {
        let programme = invoice_total(key, declarations, condition, SUM_OF_CHARGES);
        assert_eq!(left_out(&programme), [expected], "{why}\n{programme}");
    }
}

/// Past sixty-four ways to hold, a condition is not judged, whether they
/// come from one `or` or from several joined by `and`.
#[test]
fn a_condition_with_too_many_ways_to_hold_is_not_judged() {
    let or = |ways: usize| {
        let branch = |way| format!("Line(line, invoice, {way}, amount)");
        (0..ways).map(branch).collect::<Vec<_>>().join(" or ")
    };
    for (body, expected) in [
        (or(64), &["Line.line"][..]),
        (or(65), &[]),
        (format!("({}) and ({})", or(8), or(8)), &["Line.line"]),
        (format!("({}) and ({})", or(8), or(9)), &[]),
    ] {
        let condition = format!("invoice, amount): {body}");
        let programme = invoice_total("line", "", &condition, SUM_OF_CHARGES);
        assert_eq!(left_out(&programme), *expected, "{body}");
    }
}

/// `current_quantity` leaves out the version and the date it reads, and
/// is right to: it keeps the last, and there is one for each date.
#[test]
fn the_trade_lifecycles_position_limit_is_not_hinted() {
    let source = include_str!("../../../examples/10_trade_lifecycle/trade_lifecycle.morph");
    assert_eq!(left_out(source), [""; 0]);
}

const LIBRARY: &str = "program library
predicate Loan(loan: Subject, member: Subject)
    unique by (loan)
predicate Happened(about: Subject, event: Subject, by: Subject)
    unique by (about, event)
invariant nobody_suspended_borrows:
    Loan(l, m) and not Happened(l, #returned, _) implies not Happened(m, #suspended, _)
invariant events_are_known:
    Happened(about, event, _) implies event = #returned or event = #suspended
transformation lend(loan, member):
    admit Loan(loan, member)
transformation suspend(member):
    admit Happened(member, #suspended, actor)
transformation give_back(loan):
    admit Happened(loan, #returned, actor)
";

/// What `check` does not see: a symbol misspelt in a rule. The rule then
/// asks about a value nothing records, and a suspended member borrows. A
/// misspelt claim is refused. A hint that tells the two apart changes
/// this test.
#[test]
fn a_symbol_misspelt_in_a_rule_passes_check_and_the_rule_stops_holding() {
    use morpholog_test_support::{Example, claim_instance, subj};
    let lends = |programme: &str| {
        let program = parse_program(programme).unwrap();
        let suspended = State::from_claims(vec![claim_instance(
            "Happened",
            &[subj("bob"), subj("suspended"), subj("desk")],
        )]);
        let lend = &program.transformations[0];
        let outcome = Example::new(&program)
            .propose(lend, vec![subj("loan"), subj("bob")], &suspended)
            .unwrap();
        matches!(outcome, Outcome::Accepted { .. })
    };
    assert_eq!(lints_of(LIBRARY), []);
    assert!(!lends(LIBRARY), "the rule holds as written");

    let slip = LIBRARY.replace(
        "not Happened(m, #suspended, _)",
        "not Happened(m, #suspnded, _)",
    );
    assert_ne!(slip, LIBRARY);
    assert_eq!(lints_of(&slip), []);
    assert!(lends(&slip), "one letter, and the rule stops nobody");

    let own_claim = LIBRARY
        .replace("not Happened(m, #suspended, _)", "not Suspnded(m)")
        .replace(
            "invariant nobody",
            "predicate Suspended(member: Subject)\ninvariant nobody",
        );
    let refused = morpholog_core::PreparedProgram::new(parse_program(&own_claim).unwrap());
    assert!(refused.is_err(), "a misspelt claim is an error");
}

const CALLS_IN_SUMS: &str = "program calls_in_sums
predicate Alloc(allocation: Subject, item: Subject, q: Decimal)
predicate Perm(grant: Subject, item: Subject, who: Subject)
predicate Stock(item: Subject, on_hand: Decimal)
define alloc(allocation, item, q):
    Alloc(allocation, item, q)
define permitted(grant, item, who):
    Perm(grant, item, who)
transformation filter_after(allocation, item, q):
    require within: sum(x | Alloc(a, other, x) and permitted(_, other, _)) + q <= value Stock(item, _)
    admit Alloc(allocation, item, q)
transformation filter_before(allocation, item, q):
    require within: sum(x | permitted(_, other, _) and Alloc(a, other, x)) + q <= value Stock(item, _)
    admit Alloc(allocation, item, q)
transformation filter_on_a_parameter(allocation, item, q, who):
    require within: sum(x | Alloc(a, other, x) and permitted(_, other, who)) + q <= value Stock(item, _)
    admit Alloc(allocation, item, q)
transformation under_exists(allocation, item, q):
    require within: sum(x | Alloc(a, item, x) and (exists who: permitted(_, item, who))) + q <= value Stock(item, _)
    admit Alloc(allocation, item, q)
transformation source_beside_a_claim(allocation, item, q):
    require within: sum(x | Stock(item, _) and alloc(_, item, x)) + q <= value Stock(item, _)
    admit Alloc(allocation, item, q)
transformation source_beside_a_sibling_sum(allocation, item, q):
    require within: sum(x | alloc(_, item, x)) + sum(x | Alloc(_, item, x)) + q <= value Stock(item, _)
    admit Alloc(allocation, item, q)
transformation two_sources(allocation, item, q):
    require within: sum(x | alloc(_, other, x) and permitted(_, other, _)) + q <= value Stock(item, _)
    admit Alloc(allocation, item, q)
";

/// A wildcarded call is hinted only where it brings a variable into the
/// sum itself. One whose named arguments are all bound without it - by a
/// claim pattern beside it, on either side, or by the rule around the
/// sum - is a yes-or-no test on rows the rest supplies, and so is one
/// under `exists`.
#[test]
fn the_wildcarded_call_hint_follows_what_the_call_binds() {
    let hinted: Vec<(String, String)> = lints_of(CALLS_IN_SUMS)
        .into_iter()
        .filter_map(|l| match l {
            Lint::WildcardedCallUnderSum {
                owner, definition, ..
            } => Some((owner, definition)),
            _ => None,
        })
        .collect();
    let expected: Vec<(String, String)> = [
        ("source_beside_a_claim", "alloc"),
        ("source_beside_a_sibling_sum", "alloc"),
        ("two_sources", "alloc"),
        ("two_sources", "permitted"),
    ]
    .into_iter()
    .map(|(t, d)| (format!("transformation `{t}`"), d.to_string()))
    .collect();
    assert_eq!(hinted, expected);
}

/// Why the hint follows what the call binds: over two allocations of 6
/// and two permissions on one item, the call that brings the quantity in
/// counts the pair once, and the call that only tests the item leaves
/// both rows standing.
#[test]
fn a_wildcarded_call_collapses_rows_only_where_it_supplies_them() {
    use morpholog_core::State;
    use morpholog_test_support::{claim_instance, dec, enumerate_derived, subj};
    let program = parse_program(
        "program rows

predicate Alloc(allocation: Subject, item: Subject, q: Decimal)
predicate Perm(grant: Subject, item: Subject, who: Subject)
predicate Stock(item: Subject, on_hand: Decimal)
predicate Source(item: Subject, q: Decimal)
predicate FilterAfter(item: Subject, q: Decimal)
predicate FilterBefore(item: Subject, q: Decimal)
predicate UnderExists(item: Subject, q: Decimal)

define alloc(allocation, item, q):
    Alloc(allocation, item, q)
define permitted(grant, item, who):
    Perm(grant, item, who)

derived Source(item):
    over Stock(item: item, ..)
    value q = sum(q | alloc(_, item, q))
derived FilterAfter(item):
    over Stock(item: item, ..)
    value q = sum(q | Alloc(a, item, q) and permitted(_, item, _))
derived FilterBefore(item):
    over Stock(item: item, ..)
    value q = sum(q | permitted(_, item, _) and Alloc(a, item, q))
derived UnderExists(item):
    over Stock(item: item, ..)
    value q = sum(q | Alloc(a, item, q) and (exists who: permitted(_, item, who)))

transformation receive(item, on_hand):
    admit Stock(item, on_hand)
",
    )
    .expect("parses");
    let state = State::from_claims(vec![
        claim_instance("Stock", &[subj("i"), dec(100)]),
        claim_instance("Alloc", &[subj("a1"), subj("i"), dec(6)]),
        claim_instance("Alloc", &[subj("a2"), subj("i"), dec(6)]),
        claim_instance("Perm", &[subj("g1"), subj("i"), subj("w1")]),
        claim_instance("Perm", &[subj("g2"), subj("i"), subj("w2")]),
    ]);
    let figure = |name: &str| {
        let derived = program
            .derived_claims
            .iter()
            .find(|d| d.predicate.as_str() == name)
            .unwrap();
        enumerate_derived(&program, derived, &state).unwrap()
    };
    assert_eq!(
        figure("Source"),
        vec![claim_instance("Source", &[subj("i"), dec(6)])],
        "the call supplies the rows, and the pair counts once"
    );
    for name in ["FilterAfter", "FilterBefore", "UnderExists"] {
        assert_eq!(
            figure(name),
            vec![claim_instance(name, &[subj("i"), dec(12)])],
            "{name}: the call only tests, and both allocations count"
        );
    }
}

const ORS_IN_SUMS: &str = "program ors_in_sums
predicate Amount(x: Subject, q: Decimal)
predicate Alloc(allocation: Subject, item: Subject, q: Decimal)
predicate Build(allocation: Subject, item: Subject, q: Decimal)
predicate Status(item: Subject, s: Subject)
predicate Stock(item: Subject, on_hand: Decimal)
predicate Load(item: Subject, w: Decimal[kg])
define counted(allocation, item, q):
    Alloc(allocation, item, q) or Build(allocation, item, q)
transformation overlapping_tests(item, q):
    require within: sum(x | Amount(item, x) and (x > 0 or x < 10)) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation two_families(item, q):
    require within: sum(x | Alloc(_, item, x) or Build(_, item, x)) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation nested(item, q):
    require within: sum(x | Amount(item, x) and (x > 0 or (x < 10 or x > 100))) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation one_of(item, q):
    require within: sum(x | Alloc(_, i, x) and Status(i, s) and s in (#open, #held)) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation one_of_each_branch(item, q):
    require within: sum(x | Status(i, s) and ((s = #open and Alloc(_, i, x)) or (s = #held and Build(_, i, x)))) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation same_literal(item, q):
    require within: sum(x | Alloc(_, i, x) and Status(i, s) and (s = #open or s = #open)) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation two_variables(item, q):
    require within: sum(x | Alloc(_, i, x) and Status(i, s) and Status(item, t) and (s = #open or t = #held)) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation same_number(item, q):
    require within: sum(x | Amount(item, x) and (x = 5.0 or x = 5.00)) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation same_quantity(item, q):
    require few: sum(1 | Load(item, w) and (w = 5.0 kg or w = 5.00 kg)) <= 10
    admit Amount(item, q)
transformation distinct_numbers(item, q):
    require within: sum(x | Amount(item, x) and (x = 5.0 or x = 6)) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation under_exists(item, q):
    require within: sum(x | Amount(item, x) and (exists s: Status(item, s) and (s = #open or x > 0))) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation under_not(item, q):
    require within: sum(x | Amount(item, x) and not (x > 0 or x < 10)) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation through_a_call(item, q):
    require within: sum(x | counted(a, item, x)) + q <= value Stock(item, _)
    admit Amount(item, q)
transformation outside_a_sum(item, q):
    require open: Status(item, s) and (s = #open or q > 0)
    admit Amount(item, q)
";

/// An `or` under a sum is hinted where its branches can hold together,
/// nested ones included, and named as written; two equalities hold
/// together when they test one literal twice, two variables, or two
/// spellings of one number, which the evaluator compares equal. It is silent where the
/// branches are equalities of one variable against distinct literals,
/// alone or each inside its branch, where the `or` only answers yes or
/// no, where it sits inside a definition the sum calls, and outside a
/// sum.
#[test]
fn an_or_under_a_sum_is_hinted_where_its_branches_can_hold_together() {
    let hinted: Vec<(String, String)> = lints_of(ORS_IN_SUMS)
        .into_iter()
        .filter_map(|l| match l {
            Lint::OverlappingOrUnderSum { owner, disjunction } => Some((owner, disjunction)),
            _ => None,
        })
        .collect();
    let expected: Vec<(String, String)> = [
        ("overlapping_tests", "(x > 0) or (x < 10)"),
        ("two_families", "Alloc(_, item, x) or Build(_, item, x)"),
        ("nested", "(x > 0) or ((x < 10) or (x > 100))"),
        ("nested", "(x < 10) or (x > 100)"),
        ("same_literal", "(s = #open) or (s = #open)"),
        ("two_variables", "(s = #open) or (t = #held)"),
        ("same_number", "(x = 5.0) or (x = 5.00)"),
        ("same_quantity", "(w = 5.0 kg) or (w = 5.00 kg)"),
    ]
    .into_iter()
    .map(|(t, d)| (format!("transformation `{t}`"), d.to_string()))
    .collect();
    assert_eq!(hinted, expected);
    let shown = hinted_text(ORS_IN_SUMS);
    assert!(
        shown.contains("sums over `(x > 0) or (x < 10)`") && shown.contains("counts twice"),
        "{shown}"
    );
}

fn hinted_text(source: &str) -> String {
    lints_of(source)
        .iter()
        .find(|l| matches!(l, Lint::OverlappingOrUnderSum { .. }))
        .map(ToString::to_string)
        .unwrap_or_default()
}

/// Why the hint exists, and why the exclusive form is silent: one amount
/// of 5 under a disjunction both of whose tests it passes sums to 10,
/// as it does under two spellings of its own value; under equalities
/// against distinct literals it sums to 5.
#[test]
fn an_overlapping_or_counts_a_witness_once_per_holding_branch() {
    use morpholog_core::State;
    use morpholog_test_support::{claim_instance, dec, enumerate_derived, subj};
    let program = parse_program(
        "program rows

predicate Amount(x: Subject, q: Decimal)
predicate Status(x: Subject, s: Subject)
predicate Overlapping(x: Subject, total: Decimal)
predicate Exclusive(x: Subject, total: Decimal)
predicate SameNumber(x: Subject, total: Decimal)

derived Overlapping(x):
    over Amount(x: x, ..)
    value total = sum(q | Amount(x, q) and (q > 0 or q < 10))
derived Exclusive(x):
    over Amount(x: x, ..)
    value total = sum(q | Amount(x, q) and Status(x, s) and (s = #open or s = #held))
derived SameNumber(x):
    over Amount(x: x, ..)
    value total = sum(q | Amount(x, q) and (q = 5.0 or q = 5.00))

transformation note(x, q):
    admit Amount(x, q)
",
    )
    .expect("parses");
    let state = State::from_claims(vec![
        claim_instance("Amount", &[subj("a"), dec(5)]),
        claim_instance("Status", &[subj("a"), subj("open")]),
    ]);
    let figure = |name: &str| {
        let derived = program
            .derived_claims
            .iter()
            .find(|d| d.predicate.as_str() == name)
            .unwrap();
        enumerate_derived(&program, derived, &state).unwrap()
    };
    assert_eq!(
        figure("Overlapping"),
        vec![claim_instance("Overlapping", &[subj("a"), dec(10)])],
        "5 passes both tests and counts twice"
    );
    assert_eq!(
        figure("Exclusive"),
        vec![claim_instance("Exclusive", &[subj("a"), dec(5)])],
        "one status holds, and 5 counts once"
    );
    assert_eq!(
        figure("SameNumber"),
        vec![claim_instance("SameNumber", &[subj("a"), dec(10)])],
        "5.0 and 5.00 are one number at runtime, and 5 counts twice"
    );
}

fn used_once(body: &str) -> Vec<(usize, String)> {
    let source = format!(
        "program expenses

predicate Expense(expense: Subject, owner: Subject, amount: Decimal)
predicate Approved(expense: Subject, by: Subject)

define owned(expense, owner): Expense(expense, owner, _)

transformation act(expense, others):
{body}
"
    );
    lints_of(&source)
        .into_iter()
        .filter_map(|l| match l {
            Lint::NameUsedOnce {
                statement,
                variable,
                ..
            } => Some((statement, variable)),
            _ => None,
        })
        .collect()
}

/// A name one pattern has to itself matches anything, wherever the
/// transformation matches: a gate then asks for any claim at all.
#[test]
fn a_name_used_once_in_a_transformation_is_a_hint() {
    for pattern in [
        "    require Expense(expense: expnse, ..)",
        "    require not Approved(expnse, _)",
        "    require owned(expnse, actor)",
        "    require expnse in others",
        "    require expense in others or (exists o: Expense(expnse, o, _) and o = actor)",
        "    require sum(q | Expense(expnse, actor, q)) <= 10",
        "    bind Expense(expense: expnse, ..)",
        "    let total = sum(q | Expense(expnse, actor, q))\n    require total <= 10",
        "    if Expense(expense: expnse, ..):\n        admit Approved(expense, actor)",
        "    for Expense(expnse, _, _):\n        admit Approved(expense, actor)",
    ] {
        let found = used_once(&format!("    require expense = expense\n{pattern}"));
        assert_eq!(found, [(1, "expnse".to_string())], "{pattern}");
    }
}

/// A hint's figure, and the names two rows agree on to lose a change.
type LostChange = (String, Vec<String>);

/// What `split` with `body` is told of its list, and what two rows do
/// that take 4 each from an item of 15, on lines of their own.
fn split_twice(body: &str) -> (Option<LostChange>, Option<Vec<EvalValue>>) {
    let source = format!(
        "program stock
predicate Item(item: Subject, held: Decimal)
    unique by (item)
predicate Moves(item: Subject, times: Decimal)
    unique by (item)
intent Moved(item: Subject)
intent Took(item: Subject, taken: Decimal)
intent Left(item: Subject, left: Decimal)
intent Line(item: Subject, line: Subject)
define less(x, y) = (0 + x - y)
transformation split(
    shop, rows: Collection(item: Subject, taken: Decimal, line: Subject)
):
    for (item, taken, line) in rows:
{body}
"
    );
    let hint = lints_of(&source).into_iter().find_map(|l| match l {
        Lint::RowsChangeOneFigure {
            variable, alike, ..
        } => Some((variable, alike)),
        _ => None,
    });
    let ex = prepared(&parse_program(&source).expect("parses"));
    let number = |n: i64| EvalValue::Decimal(n.into());
    let item = || EvalValue::Subject("shelf".into());
    let held = State::from_claims(vec![
        ClaimInstance {
            predicate: "Item".into(),
            args: vec![item(), number(15)],
        },
        ClaimInstance {
            predicate: "Moves".into(),
            args: vec![item(), number(0)],
        },
    ]);
    let rows = ["first", "second"]
        .map(|line| EvalValue::Collection(vec![item(), number(4), EvalValue::Subject(line.into())]))
        .to_vec();
    let transition = Transition {
        transformation_name: "split".into(),
        args: vec![
            EvalValue::Subject("shop".into()),
            EvalValue::Collection(rows),
        ],
        actor: "clerk".into(),
        decided_at: None,
    };
    let mut fresh = (0..).map(|n| format!("fresh_{n}").into());
    let outcome = ex
        .propose(&transition, &held, &mut fresh)
        .expect("evaluates")
        .expect("declared");
    let after = match outcome {
        Outcome::Accepted {
            candidate_state, ..
        } => Some(
            candidate_state
                .claims()
                .into_iter()
                .filter(|c| c.predicate.as_str() == "Item" && c.args[0] == item())
                .map(|c| c.args[1].clone())
                .collect(),
        ),
        Outcome::Rejected { .. } => None,
    };
    (hint, after)
}

/// No row sees another's change. Wherever the hint is given, two rows
/// alike in the names it lists are admitted and leave 11 of 15: one
/// change, not two (#1007).
#[test]
fn a_hint_of_a_lost_change_is_a_change_the_kernel_loses() {
    for (body, alike) in [
        (
            "        bind Item(item, held)
        let left = held - taken
        retract Item(item, held)
        admit Item(item, left)
        admit Item(new Subject(), taken)",
            "item taken",
        ),
        (
            "        bind Item(item, held)
        let same = held + 0
        let left = less(same, taken)
        retract Item(item, _)
        admit Item(item, left)",
            "item taken",
        ),
        (
            "        let left = value Item(item, _) - taken
        retract Item(item, _)
        admit Item(item, left)",
            "item taken",
        ),
        // Intents that do not refuse the second row: each names its line,
        // a fresh subject, or is not reached.
        (
            "        bind Item(item, held)
        let left = held - taken
        retract Item(item, held)
        admit Item(item, left)
        emit Line(item, line)",
            "item taken",
        ),
        (
            "        let part = new Subject()
        bind Item(item, held)
        let left = held - taken
        retract Item(item, held)
        admit Item(item, left)
        emit Line(item, part)",
            "item taken",
        ),
        (
            "        bind Item(item, held)
        let left = held - taken
        retract Item(item, held)
        admit Item(item, left)
        if taken > 10:
            emit Moved(item)",
            "item taken",
        ),
    ] {
        let (hint, after) = split_twice(body);
        let alike = alike.split(' ').map(String::from).collect();
        assert_eq!(hint, Some(("left".to_string(), alike)), "{body}");
        assert_eq!(after, Some(vec![EvalValue::Decimal(11.into())]), "{body}");
    }
}

/// Silent where the act's own intent refuses the second row: one that
/// names the claim alone, the figure too, or what the figure leaves, in
/// the block that admits or around it.
#[test]
fn rows_an_intent_keeps_apart_are_no_hint() {
    for emitted in ["Moved(item)", "Took(item, taken)", "Left(item, left)"] {
        for body in [
            format!(
                "        bind Item(item, held)
        let left = held - taken
        retract Item(item, held)
        admit Item(item, left)
        emit {emitted}"
            ),
            format!(
                "        bind Item(item, held)
        let left = held - taken
        if taken > 0:
            retract Item(item, held)
            admit Item(item, left)
            emit {emitted}"
            ),
            format!(
                "        bind Item(item, held)
        let left = held - taken
        emit {emitted}
        if taken > 0:
            retract Item(item, held)
            admit Item(item, left)"
            ),
        ] {
            assert_eq!(split_twice(&body), (None, None), "{body}");
        }
    }
}

/// Silent where two rows for one claim say the same thing: the new figure
/// is the row's own, or rests on the stored one alone. And where the claim
/// admitted is another than the one found, or the old one stays.
#[test]
fn rows_that_rest_on_no_stored_figure_are_no_hint() {
    for body in [
        "        bind Item(item, held)
        retract Item(item, held)
        admit Item(item, taken)",
        "        bind Moves(item, times)
        let next = times + 1
        retract Moves(item, times)
        admit Moves(item, next)",
        "        let other = new Subject()
        bind Item(item, held)
        let left = held - taken
        retract Item(item, held)
        admit Item(other, left)",
        "        bind Item(item, held)
        let left = held - taken
        admit Item(item, left)",
    ] {
        assert_eq!(split_twice(body).0, None, "{body}");
    }
}

/// One claim for the whole list, found by the act's own parameter: every
/// two rows that take alike meet on it.
#[test]
fn a_figure_every_row_changes_is_a_hint_with_no_key() {
    let (hint, _) = split_twice(
        "        bind Item(shop, held)
        let left = held - taken
        retract Item(shop, held)
        admit Item(shop, left)",
    );
    assert_eq!(hint, Some(("left".to_string(), vec!["taken".to_string()])));
}

/// Silent where the name is used again, where the author wrote `_`, where
/// a sum's count can depend on the name, and in a rule, whose names say
/// what its case is.
#[test]
fn a_name_used_twice_or_for_a_reason_is_not_a_hint() {
    for pattern in [
        "    require Expense(expense, owner, q) and q > 0 and not (owner = actor)",
        "    require Expense(expense: expense, ..)",
        "    require Expense(_, actor, _)",
        "    bind Expense(expense, owner, _)\n    admit Approved(expense, owner)",
        "    require sum(1 | owned(e, actor)) <= 3",
        "    require sum(1 | o in others) <= 3",
        "    for other in others:\n        admit Approved(expense, actor)",
        "    require forall o in others: Approved(o, _)",
    ] {
        assert_eq!(used_once(pattern), [], "{pattern}");
    }
    let rule = lints_of(
        "program p\npredicate Paid(invoice: Subject, amount: Decimal)\n\
         invariant amounts_are_positive: Paid(invoice, amount) implies amount > 0\n\
         transformation pay(invoice, amount):\n    admit Paid(invoice, amount)\n",
    );
    assert!(!rule.iter().any(|l| matches!(l, Lint::NameUsedOnce { .. })));
}

const ORDERS: &str = "program p

predicate Order(order: Subject)
predicate Paid(order: Subject)
predicate Shipped(order: Subject)
predicate Line(line: Subject, order: Subject, amount: Decimal)
predicate Billed(order: Subject, amount: Decimal)

transformation place(o, line, amount: Decimal):
    admit Order(o)
    admit Line(line, o, amount)
    admit Billed(o, amount)

transformation settle(o):
    admit Paid(o)

transformation ship(o):
    admit Shipped(o)
";

/// Each split name in `rest`, added to [`ORDERS`]: the rule it is in, the
/// name, and the suggested spelling.
fn split_names(rest: &str) -> Vec<(String, String, Option<String>)> {
    lints_of(&format!("{ORDERS}\n{rest}\n"))
        .into_iter()
        .filter_map(|l| match l {
            Lint::NameNotShared {
                owner,
                name,
                remedy,
                ..
            } => Some((
                owner,
                name,
                match remedy {
                    Remedy::Write(instead) => Some(instead),
                    Remedy::BindFirst | Remedy::Rename(_) => None,
                },
            )),
            _ => None,
        })
        .collect()
}

fn rule(body: &str) -> String {
    format!("invariant rule:\n    {body}")
}

/// Three ways to write "a shipped order is paid for" that say something
/// else: with one order paid for, another ships unpaid. Each is hinted,
/// and the spelling the hint offers refuses that record.
#[test]
fn a_name_two_parts_only_seem_to_share_is_hinted_with_a_spelling_that_ties_it() {
    let claim = |predicate, order| {
        morpholog_test_support::claim_instance(predicate, &[morpholog_test_support::subj(order)])
    };
    let one_paid_two_shipped = State::from_claims(vec![
        claim("Paid", "o1"),
        claim("Shipped", "o1"),
        claim("Shipped", "o2"),
    ]);
    let holds = |body: &str| {
        let program = parse_program(&format!("{ORDERS}\n{}\n", rule(body))).unwrap();
        morpholog_test_support::eval_invariant(
            &program,
            program.invariant("rule").unwrap(),
            &one_paid_two_shipped,
            None,
        )
        .unwrap()
    };
    for (written, part, says) in [
        (
            "not (not Paid(o) and Shipped(o))",
            "not Paid(o) and Shipped(o)",
            "As soon as one `o` satisfies `Paid(o)`, the whole `and` is false, whatever `o` \
             satisfies `Shipped(o)`",
        ),
        (
            "not Paid(o) implies not Shipped(o)",
            "not Paid(o) implies not Shipped(o)",
            "As soon as one `o` satisfies `Paid(o)`, the implication asks nothing of any other",
        ),
        (
            "not Shipped(o) or Paid(o)",
            "not Shipped(o) or Paid(o)",
            "As soon as one `o` satisfies `Paid(o)`, the whole holds for every other",
        ),
    ] {
        let found = split_names(&rule(written));
        let [(owner, name, Some(instead))] = found.as_slice() else {
            panic!("one hint with a spelling for `{written}`: {found:?}");
        };
        assert_eq!((owner.as_str(), name.as_str()), ("invariant `rule`", "o"));
        let shown: Vec<String> = lints_of(&format!("{ORDERS}\n{}\n", rule(written)))
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(
            shown.iter().any(|s| s.contains(says)),
            "{written}: {shown:?}"
        );
        assert!(holds(written), "`{written}` lets the unpaid order ship");
        let tied = written.replace(part, instead);
        assert!(!holds(&tied), "`{tied}` refuses it");
        assert_eq!(split_names(&rule(&tied)), [], "{tied}");
    }
}

/// The name is split whatever closes it off: an `exists`, a figure, an
/// implication, a part of a larger condition, or a definition's own body
/// where its call leaves the parameter unbound.
#[test]
fn a_split_name_is_hinted_whatever_part_keeps_it() {
    for body in [
        "(exists l: Line(l, o, _)) implies Paid(o)",
        "sum(q | Line(_, o, q)) > 5 implies Paid(o)",
        "not (sum(q | Line(_, o, q)) > 5 and Order(o))",
        "not Paid(o) implies Shipped(o)",
        "not Paid(o) or not Shipped(o)",
        "(Order(o) implies Paid(o)) or Shipped(o)",
        "Order(p) implies (not Shipped(o) or Paid(o))",
    ] {
        let found = split_names(&rule(body));
        assert!(
            matches!(found.as_slice(), [(_, name, _)] if name == "o"),
            "{body}: {found:?}"
        );
    }
    let gate = "transformation close(p):
    require settled: not Paid(o) and Shipped(o) and Order(p)";
    assert_eq!(split_names(gate).len(), 1);
    let odd = "define unpaid_order(o):
    not Paid(o) and Order(o)
";
    let owners = |rest: &str| -> Vec<String> {
        split_names(&format!("{odd}{rest}"))
            .into_iter()
            .map(|f| f.0)
            .collect()
    };
    assert_eq!(
        owners(&rule("unpaid_order(o) implies not Shipped(o)")),
        ["definition `unpaid_order`"],
        "the call leaves `o` for the body to bind"
    );
    assert_eq!(
        owners(&rule("Order(o) implies not unpaid_order(o)")),
        [""; 0],
        "every call hands it a bound `o`"
    );
}

/// No spelling is offered where it would tie something else: another name
/// both parts use, or a sum's or a quantifier's own `o`. Nor where the name
/// is split again further out. The hint then says to bind the name first.
#[test]
fn a_split_name_hint_offers_no_spelling_that_ties_something_else() {
    for (body, own) in [
        ("not (sum(q | Line(_, o, q)) > 5 and Billed(o, q))", false),
        (
            "not (exists q: Line(_, o, q)) implies not Billed(o, q)",
            false,
        ),
        ("not Line(l, o, _) implies not Line(l, o, _)", false),
        ("(not Paid(o) implies not Shipped(o)) or Order(o)", false),
        (
            "not (Paid(o) or (exists o: Order(o))) implies not Shipped(o)",
            true,
        ),
        (
            "not (max(q | Line(_, _, q)) > 5 and Billed(_, q)) implies not Billed(_, q)",
            true,
        ),
    ] {
        let source = format!("{ORDERS}\n{}\n", rule(body));
        let found: Vec<Lint> = lints_of(&source)
            .into_iter()
            .filter(|l| matches!(l, Lint::NameNotShared { .. }))
            .collect();
        assert!(!found.is_empty(), "{body}");
        for lint in found {
            let shown = lint.to_string();
            assert!(!shown.contains(", write `"), "{shown}");
            assert!(shown.contains("bind it before any part uses it"), "{shown}");
            assert_eq!(shown.contains("rename that one first"), own, "{shown}");
        }
    }
}

/// Where the uses are of different kinds or units, no one name can be
/// meant: the spelling would not validate, nor would binding it first.
#[test]
fn a_split_name_of_two_kinds_is_told_to_be_two_names() {
    let source = |kind: &str, body: &str| {
        format!(
            "program p\npredicate Paid(order: Subject)\npredicate Fee(fee: Subject, amount: \
             Decimal[EUR])\npredicate All(it: Subject)\npredicate Line(order: Subject, amount: \
             {kind})\ndefine either(it):\n    Paid(it) or Fee(_, it)\ninvariant r:\n    {body}\n"
        )
    };
    for kind in ["Decimal", "Decimal[EUR]", "Decimal[MW]", "Date"] {
        for body in [
            "not Paid(x) implies not Line(_, x)",
            "not Line(_, x) or Paid(x)",
            "not (not Paid(x) and Line(_, x))",
            "not Paid(x) implies Line(_, x)",
            "not Paid(x) implies not (Line(_, x) or Paid(x))",
            "(not Paid(x) implies not Paid(x)) or Line(_, x)",
        ] {
            let shown: Vec<String> = lints_of(&source(kind, body))
                .iter()
                .filter(|l| matches!(l, Lint::NameNotShared { .. }))
                .map(ToString::to_string)
                .collect();
            let [shown] = shown.as_slice() else {
                panic!("one hint for `{body}`: {shown:?}");
            };
            assert!(
                !shown.contains("write `") && !shown.contains("bind it"),
                "{shown}"
            );
            assert!(shown.contains("give each its own name"), "{shown}");
            assert!(
                shown.contains("`Subject`") && shown.contains(&format!("`{kind}`")),
                "{shown}"
            );
        }
    }
    let units = "not Fee(_, x) implies not Line(_, x)";
    let shown = lints_of(&source("Decimal[MW]", units))[0].to_string();
    assert!(shown.contains("(`Decimal[EUR]`, `Decimal[MW]`)"), "{shown}");
    // A condition that takes either kind takes the one the other part has.
    let either = lints_of(&source("Decimal", "not either(x) implies not Paid(x)"));
    assert!(
        either
            .iter()
            .any(|l| l.to_string().contains("write `Paid(x) implies either(x)`")),
        "{either:?}"
    );
}

/// Why the first of those gets no spelling. Lines of 4 and 6, billed at 4:
/// with `Billed` first the sum adds one line, and the order passes.
#[test]
fn binding_only_the_split_name_keeps_the_figure_whole() {
    use morpholog_test_support::{claim_instance, dec, eval_invariant, subj};
    let state = State::from_claims(vec![
        claim_instance("Order", &[subj("o1")]),
        claim_instance("Line", &[subj("l1"), subj("o1"), dec(4)]),
        claim_instance("Line", &[subj("l2"), subj("o1"), dec(6)]),
        claim_instance("Billed", &[subj("o1"), dec(4)]),
    ]);
    for (body, holds) in [
        ("not (Billed(o, q) and sum(q | Line(_, o, q)) > 5)", true),
        (
            "not (Order(o) and sum(q | Line(_, o, q)) > 5 and Billed(o, q))",
            false,
        ),
    ] {
        let program = parse_program(&format!("{ORDERS}\n{}\n", rule(body))).unwrap();
        let rule = program.invariant("rule").unwrap();
        assert_eq!(
            eval_invariant(&program, rule, &state, None),
            Ok(holds),
            "{body}"
        );
        assert_eq!(
            split_names(&format!("invariant rule:\n    {body}")),
            [],
            "{body}"
        );
    }
}

/// A spelling is source: a lookup still reads the field it read.
#[test]
fn a_split_name_hint_prints_its_spelling_as_source() {
    let lookup = "value Line(order: p, amount: _, ..) default 0";
    let written = format!("not (Paid(o) and {lookup} > 5) implies not Shipped(o)");
    let found = split_names(&rule(&format!("Order(p) implies ({written})")));
    let [(_, _, Some(instead))] = found.as_slice() else {
        panic!("one spelling: {found:?}");
    };
    let body = |text: &str| {
        let source = format!(
            "{ORDERS}\n{}\n",
            rule(&format!("Order(p) implies ({text})"))
        );
        parse_program(&source)
            .unwrap()
            .invariant("rule")
            .unwrap()
            .body
            .clone()
    };
    assert_eq!(
        body(instead),
        body(&format!("Shipped(o) implies (Paid(o) and {lookup} > 5)"))
    );
}

/// The hint says one match settles the whole only where it does: here
/// `Order(p)` still has a say, or it settles it for one line alone.
#[test]
fn a_split_name_hint_does_not_overstate_what_one_match_settles() {
    for body in [
        "not Shipped(o) or (Paid(o) and Order(p))",
        "(not Paid(o) or Order(p)) implies not Shipped(o)",
        "not ((not Paid(o) or Order(p)) and Shipped(o))",
        "(Line(l, p, _) and not Line(l, o, _)) implies not Shipped(o)",
    ] {
        let shown: Vec<String> = lints_of(&format!("{ORDERS}\n{}\n", rule(body)))
            .iter()
            .filter(|l| matches!(l, Lint::NameNotShared { .. }))
            .map(ToString::to_string)
            .collect();
        assert!(
            shown.len() == 1 && !shown[0].contains("As soon as one"),
            "{body}: {shown:?}"
        );
    }
}

/// Silent where the name is bound first, where the two parts say the same
/// tied or not, where a scope names its own, and over a list.
#[test]
fn a_name_that_is_shared_or_meant_to_be_separate_is_no_hint() {
    for body in [
        "Shipped(o) implies Paid(o)",
        "not (Shipped(o) and not Paid(o))",
        "Order(o) implies (not Shipped(o) or Paid(o))",
        "not (Order(o) and not Paid(o) and Shipped(o))",
        "not Paid(o) and not Shipped(o)",
        "Paid(o) or Shipped(o)",
        "(exists x: Paid(x)) implies (exists x: Shipped(x))",
        "sum(q | Line(_, _, q)) > 5 implies sum(q | Line(_, _, q)) < 9",
        "sum(q | Line(_, o, q)) = sum(1 | Line(_, o, _))",
        "not Paid(o) implies not Shipped(p)",
    ] {
        assert_eq!(split_names(&rule(body)), [], "{body}");
    }
    let list = "transformation ship_lines(o, lines: Collection):
    require few: sum(q | l in lines and Line(l, o, q)) <= 100
    require unpaid: not Paid(o) and Order(o)
    admit Shipped(o)";
    assert_eq!(split_names(list), []);
}
