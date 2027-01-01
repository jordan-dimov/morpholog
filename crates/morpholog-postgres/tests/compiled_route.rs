//! The compiled route beside the interpreter, on the production path.
//! Each fully compilable programme is proposed through both routes from
//! the same state. They must agree on outcome, reason, refusing rule and
//! version, witness variables, rejection-log fields, and persisted rows
//! (ignoring generated ids and times). Witness values may differ in
//! order, so they are not compared.
//!
//! A compiled check never falls back: a SQL error inside one is an
//! operational error, rolled back with nothing recorded.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use common::routes::{RouteObservation, count, observe};
use common::{reset_db, seed_claims, test_pool};
use morpholog_core::{
    ClaimInstance, EvalError, EvalValue, PreparedProgram, Program, Stmt, Subject, Transition,
};
use morpholog_examples::{clinical_trial_enrolment, double_entry_ledger};
use morpholog_postgres::{
    InvariantPlan, PgAtomicOutcome, PgError, PgPool, PgProgram, PgProposalOutcome, Proposal,
    list_rejection_rows, propose_against_pg, propose_all_against_pg,
};
use morpholog_surface::parse_program;
use morpholog_test_support::differential::{sample_args, sample_state};
use morpholog_test_support::narrowing::{Act, SPELLINGS, act, programme};
use morpholog_test_support::{claim_instance, date, dec, subj};

fn eligible_gallery() -> Vec<Program> {
    morpholog_examples::all_programs()
        .into_iter()
        .filter(|p| {
            let program = PgProgram::new(PreparedProgram::new(p.clone()).unwrap());
            matches!(program.plan(), InvariantPlan::Compiled)
        })
        .collect()
}

#[tokio::test]
async fn both_routes_reach_the_same_decision_over_the_gallery() {
    let pool = test_pool().await;
    let (mut cases, mut commits, mut refusals, mut errors, mut skipped) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    for program in eligible_gallery() {
        let compiled = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
        let interpreted = PgProgram::interpreted(PreparedProgram::new(program.clone()).unwrap());
        for t in &program.transformations {
            for salt in 0..2u64 {
                let Some(args) = sample_args(&program, t, salt) else {
                    skipped += 1;
                    continue;
                };
                let seeded: Vec<ClaimInstance> = sample_state(&program, 2, salt)
                    .claims()
                    .iter()
                    .cloned()
                    .collect();
                let transition = Transition {
                    transformation_name: t.name.clone(),
                    args,
                    actor: Subject::from("route_test"),
                    decided_at: None,
                };
                let spec = observe(&pool, &interpreted, &seeded, &transition).await;
                let real = observe(&pool, &compiled, &seeded, &transition).await;
                assert_eq!(
                    real, spec,
                    "programme `{}`, transformation `{}`, salt {salt}",
                    program.name, t.name
                );
                match &spec {
                    RouteObservation::Decided(o) if o.outcome.starts_with("committed") => {
                        commits += 1;
                    }
                    RouteObservation::Decided(_) => refusals += 1,
                    RouteObservation::Kernel(_) | RouteObservation::Operational(_) => errors += 1,
                }
                cases += 1;
            }
        }
    }
    assert!(
        cases >= 30,
        "generator collapse: only {cases} cases ran ({skipped} skipped)"
    );
    assert!(
        commits > 0 && refusals > 0,
        "both decisions must occur for the comparison to mean anything: \
         {commits} commits, {refusals} refusals, {errors} errors"
    );
}

/// The same comparison over generated rules, whose shapes the gallery need
/// not have.
#[tokio::test]
async fn both_routes_reach_the_same_decision_over_generated_rules() {
    const ACTS_A_RULE: usize = 6;
    let pool = test_pool().await;
    let (mut compiled_rules, mut commits, mut refusals) = (0, 0, 0);
    for seed in 0..60 {
        let acts: [Act; ACTS_A_RULE] =
            std::array::from_fn(|n| act(seed * ACTS_A_RULE as u64 + n as u64));
        let source = programme(seed, &SPELLINGS[1], &acts);
        let program = PreparedProgram::new(parse_program(&source).unwrap()).unwrap();
        let compiled = PgProgram::new(program.clone());
        let interpreted = PgProgram::interpreted(program);
        compiled_rules += usize::from(matches!(compiled.plan(), InvariantPlan::Compiled));
        for (n, act) in acts.iter().enumerate() {
            let transition = Transition {
                transformation_name: format!("act_{n}").as_str().into(),
                args: act.args.clone(),
                actor: Subject::from("route_test"),
                decided_at: None,
            };
            let spec = observe(&pool, &interpreted, &act.before, &transition).await;
            let real = observe(&pool, &compiled, &act.before, &transition).await;
            assert_eq!(real, spec, "rule {seed}:\n{source}\n{act:?}");
            if let RouteObservation::Decided(o) = &spec {
                let committed = o.outcome.starts_with("committed");
                commits += usize::from(committed);
                refusals += usize::from(!committed);
            }
        }
    }
    let seen = format!("{compiled_rules} compiled, {commits} commits, {refusals} refusals");
    println!("{seen}");
    assert!(
        compiled_rules > 20 && commits > 50 && refusals > 50,
        "{seen}"
    );
}

fn max() -> EvalValue {
    EvalValue::Decimal(rust_decimal::Decimal::MAX)
}

fn line(
    entry: &str,
    line_no: i64,
    account: &str,
    debit: EvalValue,
    credit: EvalValue,
) -> ClaimInstance {
    ClaimInstance {
        predicate: "JournalLine".into(),
        args: vec![subj(entry), dec(line_no), subj(account), debit, credit],
    }
}

fn entry(entry: &str) -> ClaimInstance {
    ClaimInstance {
        predicate: "JournalEntry".into(),
        args: vec![subj(entry), date("2026-05-17"), date("2026-05-01")],
    }
}

/// Both routes, from the same seeded ledger, on a balanced posting of
/// `amount` to `entry_id`.
async fn both_routes(
    pool: &PgPool,
    seeded: &[ClaimInstance],
    entry_id: &str,
    amount: i64,
) -> (RouteObservation, RouteObservation) {
    let transition = Transition {
        transformation_name: "post_simple_entry".into(),
        args: vec![
            subj(entry_id),
            date("2026-05-17"),
            subj("account_cash"),
            subj("account_revenue"),
            dec(amount),
        ],
        actor: Subject::from("route_test"),
        decided_at: None,
    };
    let interpreted = PgProgram::interpreted(PreparedProgram::new(ledger_program()).unwrap());
    let spec = observe(pool, &interpreted, seeded, &transition).await;
    let real = observe(pool, &ledger(), seeded, &transition).await;
    (spec, real)
}

/// One entry is unbalanced; another's lines mix a quantity into its
/// decimal amounts, so its total errors. On both routes a posting
/// elsewhere is admitted, a posting onto the mixed entry is a kernel error
/// with nothing recorded, and a posting onto the unbalanced entry is
/// refused for that entry, not the other's error.
#[tokio::test]
async fn admission_is_case_local_on_both_routes() {
    let pool = test_pool().await;
    let seeded = vec![
        entry("e0"),
        line("e0", 1, "account_cash", dec(5), dec(0)),
        entry("e1"),
        line(
            "e1",
            1,
            "account_cash",
            morpholog_test_support::qty("1", "USD"),
            dec(0),
        ),
        line("e1", 2, "account_other", dec(1), dec(0)),
        line("e1", 3, "account_revenue", dec(0), dec(1)),
        line("e1", 4, "account_revenue", dec(0), dec(1)),
    ];

    let (spec, real) = both_routes(&pool, &seeded, "fresh", 10).await;
    assert!(
        matches!(&spec, RouteObservation::Decided(o) if o.outcome.starts_with("committed")),
        "inherited dirt elsewhere does not block: {spec:?}"
    );
    assert_eq!(real, spec);

    let (spec, real) = both_routes(&pool, &seeded, "e1", 10).await;
    assert!(
        matches!(&spec, RouteObservation::Kernel(EvalError::TypeMismatch(m)) if m.contains("Sum cannot mix")),
        "{spec:?}"
    );
    assert_eq!(real, spec);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.audit").await,
        0
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.rejections").await,
        0
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.outbox").await,
        0
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.claims").await,
        seeded.len() as i64,
        "the posting's delta rolled back"
    );

    let (spec, real) = both_routes(&pool, &seeded, "e0", 10).await;
    assert!(
        matches!(&spec, RouteObservation::Decided(o)
            if o.outcome.contains("balanced_posted_entry") && o.outcome.contains("witness vars [\"entry\"]")),
        "touching the unbalanced entry refuses on it: {spec:?}"
    );
    assert_eq!(real, spec);
}

/// A rule that calls a definition is admitted case by case too. One
/// participant was randomised with no consent on record, history the rule
/// forbids. On both routes a consent for another participant is admitted,
/// and a late consent for the first, which cures nothing, is refused.
#[tokio::test]
async fn a_rule_calling_a_definition_is_case_local_on_both_routes() {
    let pool = test_pool().await;
    let seeded = vec![
        ClaimInstance {
            predicate: "Trial".into(),
            args: vec![subj("t1")],
        },
        ClaimInstance {
            predicate: "ParticipantRandomised".into(),
            args: vec![
                subj("p1"),
                subj("t1"),
                subj("v1"),
                date("2026-03-01"),
                subj("investigator"),
            ],
        },
    ];
    let consent = |participant: &str, on: &str| Transition {
        transformation_name: "record_consent".into(),
        args: vec![
            subj(participant),
            subj("t1"),
            subj("cf1"),
            date(on),
            subj("investigator"),
        ],
        actor: Subject::from("route_test"),
        decided_at: None,
    };
    let compiled =
        PgProgram::new(PreparedProgram::new(clinical_trial_enrolment::program()).unwrap());
    let interpreted =
        PgProgram::interpreted(PreparedProgram::new(clinical_trial_enrolment::program()).unwrap());

    let elsewhere = consent("p2", "2026-02-01");
    let spec = observe(&pool, &interpreted, &seeded, &elsewhere).await;
    assert!(
        matches!(&spec, RouteObservation::Decided(o) if o.outcome.starts_with("committed")),
        "inherited dirt in another participant's case does not block: {spec:?}"
    );
    assert_eq!(observe(&pool, &compiled, &seeded, &elsewhere).await, spec);

    let late = consent("p1", "2026-04-01");
    let spec = observe(&pool, &interpreted, &seeded, &late).await;
    assert!(
        matches!(&spec, RouteObservation::Decided(o)
            if o.outcome.contains("consent_obtained_before_randomisation")),
        "touching the participant's own case refuses on it: {spec:?}"
    );
    assert_eq!(observe(&pool, &compiled, &seeded, &late).await, spec);
}

/// The same when a rule's cases stand one step inside: its whole left side
/// is a call, one condition inside another, or its `not` forbids an
/// `exists`. An order shipped
/// unpaid is history the rule forbids. On both routes another order ships,
/// and a refund that leaves a shipped order unpaid is refused.
#[tokio::test]
async fn a_rule_whose_cases_stand_one_step_inside_is_case_local_on_both_routes() {
    let pool = test_pool().await;
    for (rule, witness) in [
        (
            "gone_out(order) implies Paid(order)",
            "witness vars [\"order\"]",
        ),
        (
            "not (exists order: gone_out(order) and not Paid(order))",
            "witness vars []",
        ),
    ] {
        let program = || {
            morpholog_surface::parse_program(&format!(
                "
program case_one_step_inside

predicate Shipped(parcel: Subject, order: Subject)
predicate Paid(order: Subject)

define sent(o, p):
    Shipped(p, o)

define gone_out(placed):
    sent(placed, _)

invariant shipped_orders_are_paid:
    {rule}

transformation ship(parcel, order):
    admit Shipped(parcel, order)

transformation refund(order):
    retract Paid(order)
",
            ))
            .unwrap()
        };
        let claim = |predicate: &str, args: &[&str]| ClaimInstance {
            predicate: predicate.into(),
            args: args.iter().map(|a| subj(a)).collect(),
        };
        let seeded = vec![
            claim("Shipped", &["p1", "unpaid"]),
            claim("Paid", &["o2"]),
            claim("Shipped", &["p3", "o3"]),
            claim("Paid", &["o3"]),
        ];
        let act = |name: &str, args: &[&str]| Transition {
            transformation_name: name.into(),
            args: args.iter().map(|a| subj(a)).collect(),
            actor: Subject::from("route_test"),
            decided_at: None,
        };
        let compiled = PgProgram::new(PreparedProgram::new(program()).unwrap());
        let interpreted = PgProgram::interpreted(PreparedProgram::new(program()).unwrap());
        assert!(matches!(compiled.plan(), InvariantPlan::Compiled), "{rule}");

        let elsewhere = act("ship", &["p2", "o2"]);
        let spec = observe(&pool, &interpreted, &seeded, &elsewhere).await;
        assert!(
            matches!(&spec, RouteObservation::Decided(o) if o.outcome.starts_with("committed")),
            "inherited dirt at another order does not block: {spec:?}"
        );
        assert_eq!(observe(&pool, &compiled, &seeded, &elsewhere).await, spec);

        let refund = act("refund", &["o3"]);
        let spec = observe(&pool, &interpreted, &seeded, &refund).await;
        assert!(
            matches!(&spec, RouteObservation::Decided(o)
            if o.outcome.contains("shipped_orders_are_paid")
                && o.outcome.contains(witness)),
            "the refund is refused: {spec:?}"
        );
        assert_eq!(observe(&pool, &compiled, &seeded, &refund).await, spec);
    }
}

/// A rule nested in a rule is case-local as the two written as one are. The
/// history holds an order shipped with an unpriced line. On both routes
/// that order takes a priced line, a line that is not on it loses its price,
/// and a line of another shipped order may not lose its own.
#[tokio::test]
async fn a_nested_rule_is_case_local_on_both_routes() {
    let pool = test_pool().await;
    for rule in [
        "Shipped(order) and Line(order, line) implies Priced(line)",
        "Shipped(order) implies (Line(order, line) implies Priced(line))",
        "Shipped(order) implies (forall line in Line(order, line): Priced(line))",
    ] {
        let program = || {
            PreparedProgram::new(
                morpholog_surface::parse_program(&format!(
                    "
program priced_lines

predicate Shipped(order: Subject)
predicate Line(order: Subject, line: Subject)
predicate Priced(line: Subject)

invariant shipped_lines_are_priced:
    {rule}

transformation add_line(order, line):
    admit Line(order, line)

transformation withdraw_price(line):
    retract Priced(line)
"
                ))
                .unwrap(),
            )
            .unwrap()
        };
        let compiled = PgProgram::new(program());
        let interpreted = PgProgram::interpreted(program());
        assert!(matches!(compiled.plan(), InvariantPlan::Compiled), "{rule}");
        let seeded = vec![
            claim_instance("Shipped", &[subj("old")]),
            claim_instance("Line", &[subj("old"), subj("unpriced")]),
            claim_instance("Shipped", &[subj("new")]),
            claim_instance("Line", &[subj("new"), subj("priced")]),
            claim_instance("Priced", &[subj("priced")]),
            claim_instance("Priced", &[subj("spare")]),
        ];
        for (name, args, outcome) in [
            ("add_line", vec!["old", "priced"], "committed"),
            ("withdraw_price", vec!["spare"], "committed"),
            ("withdraw_price", vec!["priced"], "shipped_lines_are_priced"),
            (
                "add_line",
                vec!["new", "spare_part"],
                "shipped_lines_are_priced",
            ),
        ] {
            let act = Transition {
                transformation_name: name.into(),
                args: args.iter().map(|a| subj(a)).collect(),
                actor: Subject::from("route_test"),
                decided_at: None,
            };
            let spec = observe(&pool, &interpreted, &seeded, &act).await;
            assert!(
                matches!(&spec, RouteObservation::Decided(o) if o.outcome.contains(outcome)),
                "{rule}: {name}{args:?} {spec:?}"
            );
            assert_eq!(
                observe(&pool, &compiled, &seeded, &act).await,
                spec,
                "{rule}: {name}{args:?}"
            );
        }
    }
}

/// One act breaks a rule at two places: `b`, left and never entered, and
/// `a`, now sealed. The refusal names `b`, whose claim the rule asks for
/// first, whether the left side is written out or named, on both routes.
#[tokio::test]
async fn naming_a_left_side_does_not_change_the_case_a_refusal_names() {
    let pool = test_pool().await;
    for left in ["Moved(place, _)", "departed(place)"] {
        let program = || {
            PreparedProgram::new(
                morpholog_surface::parse_program(&format!(
                    "
program which_case

predicate Moved(from: Subject, to: Subject)
predicate Sealed(place: Subject)

define departed(p):
    Moved(p, _)

invariant departures_are_from_open_places:
    {left} implies (Moved(_, place) and not Sealed(place))

transformation move_and_seal(from, to):
    admit Moved(from, to)
    admit Sealed(to)
"
                ))
                .unwrap(),
            )
            .unwrap()
        };
        let transition = Transition {
            transformation_name: "move_and_seal".into(),
            args: vec![subj("b"), subj("a")],
            actor: Subject::from("route_test"),
            decided_at: None,
        };
        for pg in [PgProgram::new(program()), PgProgram::interpreted(program())] {
            reset_db(&pool).await;
            seed_claims(&pool, &[claim_instance("Moved", &[subj("a"), subj("a")])]).await;
            let outcome = propose_against_pg(&pool, &pg, &Proposal::gateway(&transition))
                .await
                .unwrap();
            let PgProposalOutcome::Rejected { witness, .. } = outcome else {
                panic!("{left}: {outcome:?}");
            };
            let named: Vec<_> = witness.iter().map(|w| (w.var.as_str(), &w.value)).collect();
            assert_eq!(named, [("place", &subj("b"))], "{left} on {:?}", pg.plan());
        }
    }
}

/// The record holds a zero rate at `other`, where the rule's condition
/// divides by it. An act at `one` meets no error, and one at `other` does,
/// on both routes, with the condition named or written out.
#[tokio::test]
async fn a_condition_that_fails_at_another_case_stops_no_act() {
    let pool = test_pool().await;
    for left in ["Rate(site, r) and 1 / r <= 1", "usable(site)"] {
        let program = || {
            PreparedProgram::new(
                morpholog_surface::parse_program(&format!(
                    "
program rates

predicate Rate(site: Subject, rate: Decimal)
predicate Approved(site: Subject)

define usable(s):
    Rate(s, r) and 1 / r <= 1

invariant usable_rates_are_approved:
    {left} implies Approved(site)

transformation approve(site):
    admit Approved(site)
    admit Rate(site, 1)
"
                ))
                .unwrap(),
            )
            .unwrap()
        };
        let compiled = PgProgram::new(program());
        assert!(matches!(compiled.plan(), InvariantPlan::Compiled), "{left}");
        for pg in [compiled, PgProgram::interpreted(program())] {
            for (site, fails) in [("one", false), ("other", true)] {
                reset_db(&pool).await;
                seed_claims(&pool, &[claim_instance("Rate", &[subj("other"), dec(0)])]).await;
                let act = Transition {
                    transformation_name: "approve".into(),
                    args: vec![subj(site)],
                    actor: Subject::from("route_test"),
                    decided_at: None,
                };
                let outcome = propose_against_pg(&pool, &pg, &Proposal::gateway(&act)).await;
                let as_expected = match &outcome {
                    Ok(PgProposalOutcome::Committed { .. }) => !fails,
                    Err(PgError::Kernel(EvalError::DivisionByZero)) => fails,
                    _ => false,
                };
                assert!(as_expected, "{left} at {site}: {outcome:?}");
            }
        }
    }
}

/// One flag's two loads each hold a value in another unit, one in the
/// condition's first test and one in its second. The kernel finishes the
/// condition for one load before the next, and both routes name the value
/// it meets first, whichever load comes first.
#[tokio::test]
async fn a_condition_with_two_ways_to_fail_names_the_kernels_first() {
    let program = || {
        PreparedProgram::new(
            morpholog_surface::parse_program(
                "program two_ways
predicate Enabled(flag: Subject)
predicate Load(flag: Subject, load: Subject)
predicate Size(load: Subject, power: Decimal[MW], energy: Decimal[MWh])
predicate Good(load: Subject)
define sized(l):
    Size(l, p, e) and p > 0 MW and e > 0 MWh
invariant enabled_loads_are_good:
    Enabled(f) and Load(f, l) and sized(l) implies Good(l)
transformation enable(flag):
    admit Enabled(flag)
",
            )
            .unwrap(),
        )
        .unwrap()
    };
    let pool = test_pool().await;
    let [compiled, interpreted] = [PgProgram::new(program()), PgProgram::interpreted(program())];
    assert!(matches!(compiled.plan(), InvariantPlan::Compiled));
    let size = |load: &str, power: (i64, &str), energy: (i64, &str)| {
        let of = |(n, unit): (i64, &str)| EvalValue::Quantity {
            amount: n.into(),
            unit: unit.into(),
        };
        claim_instance("Size", &[subj(load), of(power), of(energy)])
    };
    for [first, second] in [["a", "b"], ["b", "a"]] {
        let seeded = vec![
            claim_instance("Load", &[subj("f"), subj("a")]),
            claim_instance("Load", &[subj("f"), subj("b")]),
            size(first, (7, "MWh"), (1, "MWh")),
            size(second, (1, "MW"), (8, "MW")),
        ];
        let act = Transition {
            transformation_name: "enable".into(),
            args: vec![subj("f")],
            actor: Subject::from("route_test"),
            decided_at: None,
        };
        let spec = observe(&pool, &interpreted, &seeded, &act).await;
        assert!(!matches!(spec, RouteObservation::Decided(_)), "{spec:?}");
        assert_eq!(observe(&pool, &compiled, &seeded, &act).await, spec);
    }
}

/// One flag's two loads each fail, one in the nested rule's left side and
/// one in its right side. The kernel finishes the nested rule for one load
/// before the next, and both routes name the error it meets first,
/// whichever load comes first.
#[tokio::test]
async fn a_nested_rule_with_two_ways_to_fail_names_the_kernels_first() {
    let pool = test_pool().await;
    for nested in [
        "((1 / p > 0) implies round(1, e) > 0)",
        "(forall x in (Size(f, x) and 1 / p > 0): round(x, e) > 0)",
        "(Size(f, x) implies ((1 / p > 0) implies round(x, e) > 0))",
    ] {
        let program = |order: [&str; 2]| {
            PreparedProgram::new(
                morpholog_surface::parse_program(&format!(
                    "program two_errors
predicate Enabled(flag: Subject)
predicate Load(flag: Subject, p: Decimal, e: Decimal)
predicate Size(flag: Subject, x: Decimal)
invariant r:
    Enabled(f) and Load(f, p, e) implies {nested}
transformation enable(f):
    admit Size(f, 1)
    admit Enabled(f)
    admit Load(f, {})
    admit Load(f, {})
",
                    order[0], order[1]
                ))
                .unwrap(),
            )
            .unwrap()
        };
        let mut seen = vec![];
        for order in [["1, 0", "0, 1"], ["0, 1", "1, 0"]] {
            let compiled = PgProgram::new(program(order));
            assert!(
                matches!(compiled.plan(), InvariantPlan::Compiled),
                "{nested}"
            );
            let act = Transition {
                transformation_name: "enable".into(),
                args: vec![subj("f")],
                actor: Subject::from("route_test"),
                decided_at: None,
            };
            let spec = observe(&pool, &PgProgram::interpreted(program(order)), &[], &act).await;
            assert_eq!(
                observe(&pool, &compiled, &[], &act).await,
                spec,
                "{nested} {order:?}"
            );
            seen.push(format!("{spec:?}"));
        }
        // The first load to be read decides: one divides by zero, the other
        // rounds to a multiple of zero.
        assert!(seen[0].contains("RoundQuantumNotPositive"), "{seen:?}");
        assert!(seen[1].contains("DivisionByZero"), "{seen:?}");
    }
}

/// The kernel sums wider than a decimal and checks only the final
/// total, so an overflow that cancels is no error. The compiled check
/// must agree and admit.
#[tokio::test]
async fn an_excess_that_cancels_is_representable_on_both_routes() {
    let pool = test_pool().await;
    let seeded = vec![
        entry("e1"),
        line("e1", 1, "account_cash", max(), dec(0)),
        line("e1", 2, "account_cash", dec(1), dec(0)),
        line("e1", 3, "account_cash", dec(-1), dec(0)),
        line("e1", 4, "account_revenue", dec(0), max()),
        line("e1", 5, "account_revenue", dec(0), dec(1)),
        line("e1", 6, "account_revenue", dec(0), dec(-1)),
    ];
    // A zero posting onto the entry forces its check: the totals stay
    // at the maximum, and both routes admit.
    let (spec, real) = both_routes(&pool, &seeded, "e1", 0).await;
    assert!(
        matches!(&spec, RouteObservation::Decided(o) if o.outcome.starts_with("committed")),
        "{spec:?}"
    );
    assert_eq!(real, spec);
}

/// The ledger without its entry-id and restatement guards, so a posting
/// can reach an entry already on the record and a batch can restate one
/// entry twice: these tests are about how each route checks the rules,
/// not about the guards.
fn ledger_program() -> Program {
    let mut program = double_entry_ledger::program();
    for t in &mut program.transformations {
        t.body.retain(|s| {
            !matches!(s, Stmt::Require { name: Some(n), .. }
                if ["entry_id_unused", "prior_entry_not_yet_superseded"].contains(&n.as_str()))
        });
    }
    program
}

/// The ledger on the compiled route. Checked here so no test that
/// compares the two routes can silently compare the interpreter with
/// itself.
fn ledger() -> PgProgram {
    let program = PgProgram::new(PreparedProgram::new(ledger_program()).unwrap());
    assert!(matches!(program.plan(), InvariantPlan::Compiled));
    program
}

/// One balanced simple entry.
fn posting(entry: &str, amount: i64) -> Proposal {
    Proposal::gateway(&Transition {
        transformation_name: "post_simple_entry".into(),
        args: vec![
            subj(entry),
            date("2026-05-17"),
            subj("account_cash"),
            subj("account_revenue"),
            dec(amount),
        ],
        actor: Subject::from("route_test"),
        decided_at: None,
    })
}

/// One debit against two credits; balanced only when they sum to it.
fn restatement(new_entry: &str, prior_entry: &str) -> Proposal {
    Proposal::gateway(&Transition {
        transformation_name: "restate_entry".into(),
        args: vec![
            subj(new_entry),
            subj(prior_entry),
            date("2026-05-18"),
            subj("account_cash"),
            subj("account_revenue"),
            dec(100),
        ],
        actor: Subject::from("route_test"),
        decided_at: None,
    })
}

fn split_posting(entry: &str, debit: i64, credit_a: i64, credit_b: i64) -> Proposal {
    Proposal::gateway(&Transition {
        transformation_name: "post_split_entry".into(),
        args: vec![
            subj(entry),
            date("2026-05-17"),
            subj("account_cash"),
            dec(debit),
            subj("account_revenue"),
            dec(credit_a),
            subj("account_other"),
            dec(credit_b),
        ],
        actor: Subject::from("route_test"),
        decided_at: None,
    })
}

#[tokio::test]
async fn a_failing_compiled_check_is_an_operational_error_never_a_decision() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let program = ledger();
    let first = propose_against_pg(&pool, &program, &posting("e1", 100))
        .await
        .unwrap();
    assert!(matches!(first, PgProposalOutcome::Committed { .. }));

    // A line whose amount is not a number: a corrupt row is the only way
    // to make a correct query fail. Only a posting onto that entry reads
    // it. The claim's own key would refuse it, so that row alone has another.
    sqlx::raw_sql(
        r#"ALTER TABLE morpholog.claims ALTER COLUMN arguments_hash SET EXPRESSION AS (
               CASE WHEN arguments @> '[{"value": "abc"}]' THEN morpholog.claim_digest(arguments)
                    ELSE morpholog.claim_key_v1(arguments) END)"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    let corrupted = sqlx::query(
        "UPDATE morpholog.claims
            SET arguments = jsonb_set(arguments, '{3,value}', '\"abc\"')
          WHERE predicate_name = 'JournalLine'
            AND arguments -> 2 ->> 'value' = 'account_cash'",
    )
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(corrupted, 1);
    let audit_before = count(&pool, "SELECT count(*) FROM morpholog.audit").await;
    let claims_before = count(&pool, "SELECT count(*) FROM morpholog.claims").await;

    // A posting onto the corrupt entry: its obligation reads the row.
    let second = propose_against_pg(&pool, &program, &split_posting("e1", 10, 6, 4)).await;
    assert!(
        matches!(second, Err(PgError::Database(_))),
        "a check that cannot run is an error, got {second:?}"
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.audit").await,
        audit_before,
        "nothing recorded"
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.claims").await,
        claims_before,
        "the written delta rolled back"
    );
    assert!(
        list_rejection_rows(&pool, 10, None)
            .await
            .unwrap()
            .is_empty(),
        "an error is not a refusal"
    );
}

#[tokio::test]
async fn a_compiled_batch_checks_each_act_against_the_acts_before_it() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let program = ledger();

    // Two postings admitted as one decision.
    let outcome = propose_all_against_pg(&pool, &program, &[posting("e1", 100), posting("e2", 40)])
        .await
        .unwrap();
    let PgAtomicOutcome::Committed { acts } = outcome else {
        panic!("both admitted, got {outcome:?}");
    };
    assert_eq!(acts.len(), 2);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.audit").await,
        2
    );

    // A split that balances on its own, admitted alone.
    let outcome = propose_all_against_pg(&pool, &program, &[split_posting("e3", 10, 6, 4)])
        .await
        .unwrap();
    assert!(
        matches!(outcome, PgAtomicOutcome::Committed { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.audit").await,
        3
    );

    // Two restatements of one entry in one batch: each is lawful alone,
    // and together the entry is superseded twice. Only a check that sees
    // the first act's delta can refuse the second.
    let outcome = propose_all_against_pg(
        &pool,
        &program,
        &[restatement("e4a", "e1"), restatement("e4b", "e1")],
    )
    .await
    .unwrap();
    let PgAtomicOutcome::Rejected { act, rule, .. } = outcome else {
        panic!("the second restatement refuses, got {outcome:?}");
    };
    assert_eq!(act, 2);
    assert_eq!(rule.as_deref(), Some("supersedes_unique_by_prior_entry_id"));
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.audit").await,
        3,
        "the refused batch wrote nothing"
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.rejections").await,
        1
    );

    // An unbalanced later act rolls the balanced earlier one back.
    let outcome = propose_all_against_pg(
        &pool,
        &program,
        &[posting("e5", 10), split_posting("e6", 10, 6, 1)],
    )
    .await
    .unwrap();
    let PgAtomicOutcome::Rejected { act, rule, .. } = outcome else {
        panic!("the unbalanced act refuses, got {outcome:?}");
    };
    assert_eq!(act, 2);
    assert_eq!(rule.as_deref(), Some("balanced_posted_entry"));
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.audit").await,
        3
    );
}

/// A ledger whose one act retracts a line and admits it again, on the
/// compiled route and on the interpreter.
fn churn_ledger() -> (PgProgram, PgProgram) {
    let source = "program churn_ledger
predicate Entry(e: Subject)
predicate Line(e: Subject, side: Subject, dr: Decimal, cr: Decimal)
invariant balanced:
    Entry(e) implies sum(d | Line(e, _, d, _)) = sum(c | Line(e, _, _, c))
transformation churn(e, side, dr, cr):
    retract Line(e, side, dr, cr)
    admit Line(e, side, dr, cr)
";
    let program = morpholog_surface::parse_program(source).expect("parses");
    let compiled = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    assert!(matches!(compiled.plan(), InvariantPlan::Compiled));
    let interpreted = PgProgram::interpreted(PreparedProgram::new(program).unwrap());
    (compiled, interpreted)
}

/// One unbalanced entry; churning its line repairs nothing and changes
/// nothing.
fn dirty_entry() -> Vec<ClaimInstance> {
    vec![
        ClaimInstance {
            predicate: "Entry".into(),
            args: vec![subj("legacy")],
        },
        ClaimInstance {
            predicate: "Line".into(),
            args: vec![subj("legacy"), subj("cash"), dec(100), dec(0)],
        },
    ]
}

fn churn() -> Transition {
    Transition {
        transformation_name: "churn".into(),
        args: vec![subj("legacy"), subj("cash"), dec(100), dec(0)],
        actor: Subject::from("route_test"),
        decided_at: None,
    }
}

/// Retracting and re-admitting a claim in one delta changes nothing, on
/// both routes. The compiled route sees a deletion and an insertion and
/// must net them, or it would recheck a dirty case the kernel leaves
/// alone.
#[tokio::test]
async fn a_retract_and_readmit_touches_nothing_on_both_routes() {
    let (compiled, interpreted) = churn_ledger();
    let (seeded, transition) = (dirty_entry(), churn());
    let pool = test_pool().await;
    let spec = observe(&pool, &interpreted, &seeded, &transition).await;
    assert!(
        matches!(&spec, RouteObservation::Decided(o) if o.outcome.starts_with("committed")),
        "{spec:?}"
    );
    let real = observe(&pool, &compiled, &seeded, &transition).await;
    assert_eq!(real, spec);
}

/// The same churn as one act of an atomic batch: the batch route nets
/// its row effects too.
#[tokio::test]
async fn a_retract_and_readmit_touches_nothing_in_a_batch_on_both_routes() {
    let (compiled, interpreted) = churn_ledger();
    let (seeded, act) = (dirty_entry(), Proposal::gateway(&churn()));
    let pool = test_pool().await;
    for program in [&interpreted, &compiled] {
        reset_db(&pool).await;
        seed_claims(&pool, &seeded).await;
        let outcome = propose_all_against_pg(&pool, program, std::slice::from_ref(&act))
            .await
            .unwrap();
        assert!(
            matches!(outcome, PgAtomicOutcome::Committed { .. }),
            "{outcome:?}"
        );
    }
}

/// Two foreign units already in history, and a batch whose first act
/// admits a row of the declared unit; the second act's admission makes
/// the rule check every row. Both routes raise, and both must name the
/// pair the kernel meets first, in history's loaded order. A batch can no
/// longer bring a foreign unit of its own: admission refuses it before
/// any rule runs. Attacker capability modelled: none; the fixture rows
/// stand in for history admitted under an older declaration.
#[tokio::test]
async fn a_compiled_batch_names_the_kernels_first_pair_across_acts() {
    let program = morpholog_surface::parse_program(
        "program foreign_units
predicate Enabled(flag: Subject)
predicate Terms(x: Subject, q: Decimal[MW])
invariant quantity_is_positive:
    Enabled(_) and Terms(_, q) implies q > 0 MW
transformation enable(flag):
    admit Enabled(flag)
transformation hold(x, q):
    admit Terms(x, q)
",
    )
    .unwrap();
    let interpreted = PgProgram::interpreted(PreparedProgram::new(program.clone()).unwrap());
    let compiled = PgProgram::new(PreparedProgram::new(program).unwrap());
    assert!(matches!(compiled.plan(), InvariantPlan::Compiled { .. }));
    let history = [
        ClaimInstance {
            predicate: "Terms".into(),
            args: vec![subj("a"), morpholog_test_support::qty("5", "EUR")],
        },
        ClaimInstance {
            predicate: "Terms".into(),
            args: vec![subj("b"), morpholog_test_support::qty("7", "GBP")],
        },
    ];
    let acts = [
        Proposal::gateway(&Transition {
            transformation_name: "hold".into(),
            args: vec![subj("c"), morpholog_test_support::qty("9", "MW")],
            actor: Subject::from("route_test"),
            decided_at: None,
        }),
        Proposal::gateway(&Transition {
            transformation_name: "enable".into(),
            args: vec![subj("f")],
            actor: Subject::from("route_test"),
            decided_at: None,
        }),
    ];
    let pool = test_pool().await;
    let mut errors = Vec::new();
    for route in [&interpreted, &compiled] {
        reset_db(&pool).await;
        seed_claims(&pool, &history).await;
        match propose_all_against_pg(&pool, route, &acts).await {
            Err(PgError::Kernel(e)) => errors.push(e),
            other => panic!("the batch must raise on both routes, got {other:?}"),
        }
    }
    assert_eq!(errors[0], errors[1], "interpreted vs compiled");
    let named = errors[0].to_string();
    assert!(
        named.contains("EUR") != named.contains("GBP"),
        "one of history's foreign units is named: {named}"
    );
}

// ============================================================
// The comparison a refusal blames, on both routes
// ============================================================

/// The two forms that make the compiled diagnosis do real work: a sum as
/// an operand, computed once more under the chosen rows, and a comparison
/// of two literals, with no claim row of its own to pin. Both routes name
/// the same comparison with the same values, beside the same witness.
#[tokio::test]
async fn both_routes_blame_the_same_comparison_with_the_same_values() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(
        "program parcels\n\
         predicate Cap(vessel: Subject, cap: Decimal)\n\
             unique by (vessel)\n\
         predicate Parcel(parcel: Subject, vessel: Subject, qty: Decimal)\n\
             unique by (parcel)\n\
         predicate Flag(flag: Subject)\n\
         predicate Draft(vessel: Subject, before: Decimal, after: Decimal)\n\
         predicate Trim(vessel: Subject, before: Decimal, after: Decimal)\n\
         define settles(cap, before, after):\n    before <= cap or after < before\n\
         transformation set_cap(v, c):\n    admit Cap(v, c)\n\
         transformation load(p, v, q):\n    admit Parcel(p, v, q)\n\
         transformation raise(f):\n    admit Flag(f)\n\
         transformation draft(v, b, a):\n    admit Draft(v, b, a)\n\
         transformation trim(v, b, a):\n    admit Trim(v, b, a)\n\
         invariant draft_settles:\n\
         \x20   Cap(v, cap) and Draft(v, before, after) implies before <= cap or after < before\n\
         invariant trim_settles:\n\
         \x20   Cap(v, cap) and Trim(v, before, after) implies settles(cap, before, after)\n\
         invariant within_capacity:\n\
         \x20   Cap(v, cap) implies sum(q | Parcel(_, v, q)) <= cap\n\
         invariant never_raised:\n\
         \x20   Flag(f) implies 1 <= 0\n\
         invariant fleet_total:\n\
         \x20   sum(q | Parcel(_, _, q)) <= 100\n",
    )
    .unwrap();
    let compiled = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    assert!(
        matches!(compiled.plan(), InvariantPlan::Compiled),
        "{:?}",
        compiled.plan()
    );
    let interpreted = PgProgram::interpreted(PreparedProgram::new(program.clone()).unwrap());
    let act = |name: &str| {
        compiled
            .prepared()
            .transformation(&name.into())
            .unwrap()
            .clone()
    };
    let seeded = vec![
        ClaimInstance {
            predicate: "Cap".into(),
            args: vec![subj("v1"), dec(10)],
        },
        ClaimInstance {
            predicate: "Cap".into(),
            args: vec![subj("v2"), dec(200)],
        },
        ClaimInstance {
            predicate: "Parcel".into(),
            args: vec![subj("p1"), subj("v1"), dec(6)],
        },
    ];
    let refusals = |t: Transition| {
        let compiled = &compiled;
        let interpreted = &interpreted;
        let seeded = &seeded;
        let pool = &pool;
        async move {
            let mut out = Vec::new();
            for route in [interpreted, compiled] {
                reset_db(pool).await;
                seed_claims(pool, seeded).await;
                let outcome = propose_against_pg(pool, route, &Proposal::gateway(&t))
                    .await
                    .unwrap();
                let PgProposalOutcome::Rejected {
                    rule,
                    witness,
                    compared,
                    compared_branches,
                    ..
                } = outcome
                else {
                    panic!("expected a refusal, got {outcome:?}");
                };
                out.push((rule, witness, compared, compared_branches));
            }
            out
        }
    };

    // A sum as an operand: 6 + 7 against a cap of 10.
    let t = Transition {
        transformation_name: "load".into(),
        args: vec![subj("p2"), subj("v1"), dec(7)],
        actor: Subject::from("route_test"),
        decided_at: None,
    };
    let both = refusals(t).await;
    assert_eq!(both[0], both[1], "interpreted vs compiled");
    let (rule, _, compared, _) = &both[1];
    assert_eq!(rule.as_deref(), Some("within_capacity"));
    let compared = compared.clone().expect("the comparison is blamed");
    assert_eq!(compared.op, "<=");
    assert_eq!(compared.left, dec(13));
    assert_eq!(compared.right, dec(10));
    assert_eq!(compared.holds(), Some(false));

    // Two literals: no claim row of the comparison's own to pin.
    let t = Transition {
        transformation_name: "raise".into(),
        args: vec![subj("f1")],
        actor: Subject::from("route_test"),
        decided_at: None,
    };
    let both = refusals(t).await;
    assert_eq!(both[0], both[1], "interpreted vs compiled");
    let (rule, _, compared, _) = &both[1];
    assert_eq!(rule.as_deref(), Some("never_raised"));
    assert_eq!(
        compared.clone().expect("the comparison is blamed"),
        morpholog_core::Compared {
            op: "<=".to_string(),
            left: dec(1),
            right: dec(0),
        }
    );
    // A comparison that is the whole rule, with nothing to descend
    // into: 6 + 95 across the fleet against 100, the vessel's own cap
    // untouched.
    let t = Transition {
        transformation_name: "load".into(),
        args: vec![subj("p3"), subj("v2"), dec(95)],
        actor: Subject::from("route_test"),
        decided_at: None,
    };
    let both = refusals(t).await;
    assert_eq!(both[0], both[1], "interpreted vs compiled");
    let (rule, witness, compared, _) = &both[1];
    assert_eq!(rule.as_deref(), Some("fleet_total"));
    assert!(
        witness.is_empty(),
        "nothing bound at a top-level comparison"
    );
    assert_eq!(
        compared.clone().expect("the comparison is blamed"),
        morpholog_core::Compared {
            op: "<=".to_string(),
            left: dec(101),
            right: dec(100),
        }
    );
    // A failed `or` of comparisons, written out and inside a named
    // condition: each branch's values, in order, and no single blame.
    let cmp = |op: &str, left: i64, right: i64| morpholog_core::Compared {
        op: op.to_string(),
        left: dec(left),
        right: dec(right),
    };
    for (act_name, invariant) in [("draft", "draft_settles"), ("trim", "trim_settles")] {
        let t = Transition {
            transformation_name: act_name.into(),
            args: vec![subj("v1"), dec(20), dec(30)],
            actor: Subject::from("route_test"),
            decided_at: None,
        };
        let both = refusals(t).await;
        assert_eq!(both[0], both[1], "interpreted vs compiled, {invariant}");
        let (rule, _, compared, branches) = &both[1];
        assert_eq!(rule.as_deref(), Some(invariant));
        assert_eq!(compared, &None);
        assert_eq!(branches, &vec![cmp("<=", 20, 10), cmp("<", 30, 20)]);
    }
    let _ = act("set_cap");
}

/// The one query run only to explain a refusal: a statement error in it
/// answers nothing and leaves the transaction usable, never aborted, so
/// the refusal already decided is what the caller gets.
#[tokio::test]
async fn a_failing_diagnostic_query_answers_nothing_and_keeps_the_transaction() {
    let pool = test_pool().await;
    let mut tx = pool.begin().await.unwrap();
    let answer = morpholog_postgres::fetch_diagnostic(&mut tx, "SELECT 1/0 AS \"t\"".to_string())
        .await
        .expect("a statement error is not an operational error here");
    assert!(answer.is_none());
    let one: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&mut *tx)
        .await
        .expect("the transaction is not aborted");
    assert_eq!(one, 1);
    let answered = morpholog_postgres::fetch_diagnostic(&mut tx, "SELECT '7' AS \"t\"".to_string())
        .await
        .unwrap();
    assert!(answered.is_some(), "a sound query still answers");
    tx.rollback().await.unwrap();
}

/// A consequent `or` on both routes: either branch admits, neither
/// refuses with the entry witness and no comparison blamed, and the
/// kernel's non-short-circuit error rule holds: a later branch that
/// raises raises whether or not an earlier one held, and the first
/// raising branch names the error. The raising is kind drift, a stored
/// subject where the rule compares a decimal.
#[tokio::test]
async fn a_consequent_or_decides_and_raises_as_the_kernel_does_on_both_routes() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(
        "program either\n\
         predicate A(x: Subject, v: Decimal, w: Date)\n\
         predicate B(x: Subject)\n\
         predicate C(x: Subject)\n\
         predicate Link(x: Subject, y: Subject)\n\
         predicate Seen(y: Subject)\n\
         transformation note(x, v, w):\n    admit A(x, v, w)\n\
         transformation mark_b(x):\n    admit B(x)\n\
         transformation link(x, y):\n    admit Link(x, y)\n\
         invariant either_record:\n\
         \x20   A(x, _, _) implies (B(x) or C(x))\n\
         invariant either_evidence:\n\
         \x20   Link(x, y) implies (A(x, _, _) and (Seen(y) or C(x)))\n\
         invariant marked_or_small:\n\
         \x20   A(x, v, w) implies (B(x) or v <= 10 or w on_or_before @2026-12-31)\n",
    )
    .unwrap();
    let compiled = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    assert!(
        matches!(compiled.plan(), InvariantPlan::Compiled),
        "{:?}",
        compiled.plan()
    );
    let interpreted = PgProgram::interpreted(PreparedProgram::new(program.clone()).unwrap());
    let run = |seeded: Vec<ClaimInstance>, t: Transition| {
        let compiled = &compiled;
        let interpreted = &interpreted;
        let pool = &pool;
        async move {
            let mut out = Vec::new();
            for route in [interpreted, compiled] {
                reset_db(pool).await;
                seed_claims(pool, &seeded).await;
                out.push(
                    propose_against_pg(pool, route, &Proposal::gateway(&t))
                        .await
                        .map(|o| match o {
                            PgProposalOutcome::Committed { .. } => "committed".to_string(),
                            PgProposalOutcome::Rejected {
                                rule,
                                witness,
                                compared,
                                ..
                            } => format!("rejected {rule:?} {witness:?} {compared:?}"),
                        })
                        .map_err(|e| e.to_string()),
                );
            }
            assert_eq!(out[0], out[1], "interpreted vs compiled");
            out.remove(1)
        }
    };
    let note = |x: &str, v: i64, w: &str| Transition {
        transformation_name: "note".into(),
        args: vec![subj(x), dec(v), morpholog_test_support::date(w)],
        actor: Subject::from("route_test"),
        decided_at: None,
    };
    let claim = |p: &str, args: Vec<EvalValue>| ClaimInstance {
        predicate: p.into(),
        args,
    };

    // Either branch admits; both admit; neither refuses with the entry
    // witness and nothing compared, though a branch is a comparison.
    assert_eq!(
        run(
            vec![claim("B", vec![subj("x1")])],
            note("x1", 1, "2026-01-01")
        )
        .await,
        Ok("committed".into())
    );
    assert_eq!(
        run(
            vec![claim("C", vec![subj("x1")])],
            note("x1", 1, "2026-01-01")
        )
        .await,
        Ok("committed".into())
    );
    assert_eq!(
        run(
            vec![claim("B", vec![subj("x1")]), claim("C", vec![subj("x1")])],
            note("x1", 1, "2026-01-01")
        )
        .await,
        Ok("committed".into())
    );
    let refused = run(vec![], note("x1", 1, "2026-01-01")).await.unwrap();
    assert!(
        refused.starts_with("rejected Some(\"either_record\")"),
        "{refused}"
    );
    assert!(
        refused.contains("Var(\"x\")") && refused.ends_with("None"),
        "{refused}"
    );

    // An `or` after a conjunct that bound a variable: the refusal names
    // what the conjunct bound, as the kernel's walk does.
    let link = |x: &str, y: &str| Transition {
        transformation_name: "link".into(),
        args: vec![subj(x), subj(y)],
        actor: Subject::from("route_test"),
        decided_at: None,
    };
    let a_row = |x: &str| {
        claim(
            "A",
            vec![subj(x), dec(1), morpholog_test_support::date("2026-01-01")],
        )
    };
    assert_eq!(
        run(
            vec![
                a_row("x4"),
                claim("B", vec![subj("x4")]),
                claim("Seen", vec![subj("y4")])
            ],
            link("x4", "y4")
        )
        .await,
        Ok("committed".into())
    );
    let refused = run(
        vec![a_row("x4"), claim("B", vec![subj("x4")])],
        link("x4", "y4"),
    )
    .await
    .unwrap();
    assert!(
        refused.starts_with("rejected Some(\"either_evidence\")")
            && refused.contains("Var(\"x\")")
            && refused.contains("Var(\"y\")")
            && refused.ends_with("None"),
        "{refused}"
    );

    // Marking x2 touches the case of a stored row that holds a subject
    // where the rule compares a decimal: every antecedent variable is
    // part of a case, so only a change through `B(x)` reaches that row.
    // B holds for it, the later branch raises, and the kernel's error
    // wins over the branch that held.
    let mark_b = |x: &str| Transition {
        transformation_name: "mark_b".into(),
        args: vec![subj(x)],
        actor: Subject::from("route_test"),
        decided_at: None,
    };
    let drifted = |x: &str, v: EvalValue, w: EvalValue| vec![claim("A", vec![subj(x), v, w])];
    let one = run(
        drifted(
            "x2",
            subj("first"),
            morpholog_test_support::date("2026-01-01"),
        ),
        mark_b("x2"),
    )
    .await;
    let one = one.expect_err("a raising branch raises whatever held");
    // Two raising branches: the first names the error, so the message
    // is the one-drift message exactly.
    let two = run(drifted("x2", subj("first"), subj("second")), mark_b("x2")).await;
    assert_eq!(two.expect_err("both raise"), one);
    let second_only = run(drifted("x2", dec(1), subj("second")), mark_b("x2")).await;
    assert_ne!(
        second_only.expect_err("the later branch raises on its own"),
        one,
        "the two drifts are in different domains and word differently"
    );
}

// ============================================================
// A bounded obligation evaluates nothing outside its cases, on both routes
// ============================================================

/// The kernel seeds each touched case before matching the antecedent, so
/// a case the change did not reach is never evaluated and can raise no
/// error; the compiled route filters its rows to the cases. Both admit a
/// change beside a row that would error, and when several cases fail at
/// once both name the earliest case in the plan's order, which is the
/// delta's order, whatever order the state holds them in.
#[tokio::test]
async fn both_routes_bound_the_antecedent_to_the_touched_cases() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(
        "program bounded\n\
         predicate Row(k: Subject, v: Decimal)\n\
             unique by (k)\n\
         predicate Ok(k: Subject)\n\
         predicate Cap(vessel: Subject, cap: Decimal)\n\
             unique by (vessel)\n\
         predicate Parcel(parcel: Subject, vessel: Subject, qty: Decimal)\n\
             unique by (parcel)\n\
         predicate A(x: Subject, y: Subject)\n\
         predicate B(y: Subject, z: Subject)\n\
         predicate C(x: Subject, z: Subject)\n\
         invariant rows_are_ok:\n\
         \x20   Row(k, v) and (1 / v) > 0 implies Ok(k)\n\
         invariant within_capacity:\n\
         \x20   Cap(v, cap) implies sum(q | Parcel(_, v, q)) <= cap\n\
         invariant chained:\n\
         \x20   A(x, y) and B(y, z) implies C(x, z)\n\
         transformation approve(k):\n    admit Ok(k)\n\
         transformation note(k, v):\n    admit Row(k, v)\n\
         transformation load_two(p1, v1, q1, p2, v2, q2):\n\
         \x20   admit Parcel(p1, v1, q1)\n\
         \x20   admit Parcel(p2, v2, q2)\n\
         transformation link(x, y, z):\n    admit A(x, y)\n    admit B(y, z)\n",
    )
    .unwrap();
    let compiled = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
    assert!(
        matches!(compiled.plan(), InvariantPlan::Compiled),
        "{:?}",
        compiled.plan()
    );
    let interpreted = PgProgram::interpreted(PreparedProgram::new(program.clone()).unwrap());
    let seeded = vec![
        // A row the antecedent divides by zero on: untouched by every
        // proposal below, so never evaluated.
        ClaimInstance {
            predicate: "Row".into(),
            args: vec![subj("zero"), dec(0)],
        },
        ClaimInstance {
            predicate: "Row".into(),
            args: vec![subj("good"), dec(1)],
        },
        ClaimInstance {
            predicate: "Ok".into(),
            args: vec![subj("good")],
        },
        ClaimInstance {
            predicate: "Cap".into(),
            args: vec![subj("v1"), dec(10)],
        },
        ClaimInstance {
            predicate: "Cap".into(),
            args: vec![subj("v2"), dec(10)],
        },
    ];
    let both = |t: Transition| {
        let compiled = &compiled;
        let interpreted = &interpreted;
        let seeded = &seeded;
        let pool = &pool;
        async move {
            let mut out = Vec::new();
            for route in [interpreted, compiled] {
                reset_db(pool).await;
                seed_claims(pool, seeded).await;
                let outcome = propose_against_pg(pool, route, &Proposal::gateway(&t))
                    .await
                    .unwrap();
                out.push(match outcome {
                    PgProposalOutcome::Committed { .. } => "committed".to_string(),
                    PgProposalOutcome::Rejected {
                        rule,
                        witness,
                        compared,
                        ..
                    } => format!("rejected {rule:?} {witness:?} {compared:?}"),
                });
            }
            out
        }
    };
    let t = |name: &str, args: Vec<EvalValue>| Transition {
        transformation_name: name.into(),
        args,
        actor: Subject::from("route_test"),
        decided_at: None,
    };

    // A change to a case beside the erroring row is admitted on both.
    let outcomes = both(t("approve", vec![subj("good")])).await;
    assert_eq!(
        outcomes,
        ["committed", "committed"],
        "interpreted vs compiled"
    );

    // The erroring case itself, touched, errors on both.
    for route in [&interpreted, &compiled] {
        reset_db(&pool).await;
        seed_claims(&pool, &seeded).await;
        let err = propose_against_pg(
            &pool,
            route,
            &Proposal::gateway(&t("note", vec![subj("another"), dec(0)])),
        )
        .await
        .expect_err("dividing by the touched row's zero errors");
        assert!(
            matches!(err, PgError::Kernel(EvalError::DivisionByZero)),
            "{err:?}"
        );
    }

    // A case that fails the rule is refused, not lost behind the error.
    let outcomes = both(t("note", vec![subj("new"), dec(2)])).await;
    assert_eq!(outcomes[0], outcomes[1], "interpreted vs compiled");
    assert!(
        outcomes[0].starts_with("rejected Some(\"rows_are_ok\")"),
        "{outcomes:?}"
    );

    // Two cases fail in one act: the witness names the first statement's
    // vessel, whichever the state orders first, on both routes.
    for (first, second) in [("v1", "v2"), ("v2", "v1")] {
        let outcomes = both(t(
            "load_two",
            vec![
                subj("pa"),
                subj(first),
                dec(20),
                subj("pb"),
                subj(second),
                dec(20),
            ],
        ))
        .await;
        assert_eq!(
            outcomes[0], outcomes[1],
            "interpreted vs compiled, {first} first"
        );
        assert!(
            outcomes[0].contains(&format!(
                "var: Var(\"v\"), index: None, value: Subject(Subject(\"{first}\"))"
            )),
            "the earliest case is the witness: {outcomes:?}"
        );
    }

    // Overlapping partial cases: one match in both, judged once, both
    // routes naming the same bindings.
    let outcomes = both(t("link", vec![subj("x1"), subj("y1"), subj("z1")])).await;
    assert_eq!(outcomes[0], outcomes[1], "interpreted vs compiled");
    assert!(
        outcomes[0].starts_with("rejected Some(\"chained\")"),
        "{outcomes:?}"
    );
    for var in ["x", "y", "z"] {
        assert!(
            outcomes[0].contains(&format!("var: Var(\"{var}\")")),
            "{outcomes:?}"
        );
    }
}

/// A closed scope that reads a case name before the rule binds it is a
/// fresh binding, so the plan checks the rule whole on both routes: one
/// tag anywhere makes an untagged row without its Ok a violation, and a
/// plan bounded to the tagged row would have admitted it.
#[tokio::test]
async fn both_routes_check_a_scope_read_before_its_binding_whole() {
    let pool = test_pool().await;
    for antecedent in ["(exists y: Tag(x, y)) and Row(x)", "tagged(x) and Row(x)"] {
        let program = morpholog_surface::parse_program(&format!(
            "program scoped\n\
         predicate Tag(x: Subject, t: Subject)\n\
         predicate Row(x: Subject)\n\
         predicate Ok(x: Subject)\n\
         define tagged(p):\n    (exists y: Tag(p, y)) and Row(p)\n\
         invariant rows_ok_once_tagged:\n\
         \x20   {antecedent} implies Ok(x)\n\
         transformation tag(x, t):\n    admit Tag(x, t)\n"
        ))
        .unwrap();
        let compiled = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
        let interpreted = PgProgram::interpreted(PreparedProgram::new(program.clone()).unwrap());
        let seeded = [ClaimInstance {
            predicate: "Row".into(),
            args: vec![subj("new")],
        }];
        let t = Transition {
            transformation_name: "tag".into(),
            args: vec![subj("old"), subj("t")],
            actor: Subject::from("route_test"),
            decided_at: None,
        };
        let mut outcomes = Vec::new();
        for route in [&interpreted, &compiled] {
            reset_db(&pool).await;
            seed_claims(&pool, &seeded).await;
            let outcome = propose_against_pg(&pool, route, &Proposal::gateway(&t))
                .await
                .unwrap();
            let PgProposalOutcome::Rejected { rule, witness, .. } = outcome else {
                panic!("the untagged row's obligation is now live: {outcome:?}");
            };
            outcomes.push((rule, witness));
        }
        assert_eq!(outcomes[0], outcomes[1], "interpreted vs compiled");
        assert_eq!(outcomes[0].0.as_deref(), Some("rows_ok_once_tagged"));
        assert_eq!(outcomes[0].1[0].value, subj("new"));
    }
}

/// Two sums in one rule, each through a definition that tests a status
/// against a list (#821). The compiled check once placed the first sum's
/// subquery inside the second sum's status test, where the rule's own
/// comparison could not see it, and PostgreSQL refused the SQL. Every
/// form here compiles, and both routes decide alike over statuses on
/// each side of both lists.
fn two_sums_program(rule: &str, allocated: &str) -> Program {
    morpholog_surface::parse_program(&format!(
        "program two_sums
predicate StockItem(item: Subject, quantity: Decimal)
    unique by (item)
predicate OrderStatus(order: Subject, status: Subject)
    unique by (order)
predicate SalesLine(line: Subject, order: Subject)
    unique by (line)
predicate SalesAllocation(allocation: Subject, line: Subject, item: Subject, quantity: Decimal)
    unique by (allocation)
predicate TransferStatus(order: Subject, status: Subject)
    unique by (order)
predicate TransferAllocation(allocation: Subject, order: Subject, item: Subject, quantity: Decimal)
    unique by (allocation)
define order_open(order):
    OrderStatus(order, s) and s in (#pending, #in_progress)
define sales_counts(line):
    SalesLine(line, order) and order_open(order)
define sales_allocated(item) = (sum(q | SalesAllocation(_, l, item, q) and sales_counts(l)))
define transfer_open(order):
    TransferStatus(order, s) and s in (#pending, #issued, #on_hold)
define transfer_allocated(item) = (sum(q | TransferAllocation(_, o, item, q) and transfer_open(o)))
define allocated(item) = ({allocated})
invariant allocations_within_stock:
    {rule}
transformation allocate(allocation, line, item, quantity):
    admit SalesAllocation(allocation, line, item, quantity)
"
    ))
    .unwrap()
}

/// Item `i` holds 10. A sales allocation of 4 on an order with status
/// `sales_status`, and a transfer allocation of 2 on one with status
/// `transfer_status`.
fn two_sums_state(sales_status: &str, transfer_status: &str) -> Vec<ClaimInstance> {
    use morpholog_test_support::claim_instance;
    vec![
        claim_instance("StockItem", &[subj("i"), dec(10)]),
        claim_instance("OrderStatus", &[subj("so"), subj(sales_status)]),
        claim_instance("SalesLine", &[subj("l1"), subj("so")]),
        claim_instance("SalesLine", &[subj("l2"), subj("so")]),
        claim_instance(
            "SalesAllocation",
            &[subj("a1"), subj("l1"), subj("i"), dec(4)],
        ),
        claim_instance("TransferStatus", &[subj("to"), subj(transfer_status)]),
        claim_instance(
            "TransferAllocation",
            &[subj("t1"), subj("to"), subj("i"), dec(2)],
        ),
    ]
}

#[tokio::test]
async fn two_sums_through_status_tests_compile_and_decide_as_the_kernel_does() {
    let pool = test_pool().await;
    let forms = [
        (
            "StockItem(i, q) implies allocated(i) <= q",
            "sales_allocated(item) + transfer_allocated(item)",
        ),
        (
            "StockItem(i, q) implies allocated(i) <= q",
            "transfer_allocated(item) + sales_allocated(item)",
        ),
        (
            "StockItem(i, q) implies sales_allocated(i) <= q - transfer_allocated(i)",
            "sales_allocated(item)",
        ),
    ];
    // (sales status, transfer status, quantity allocated, admitted?): 4
    // and 2 count while their orders are open, so an allocation of 4
    // fits and 5 does not. A closed order's allocations do not count,
    // the new one included, since it is on the same sales order.
    let cases = [
        ("pending", "on_hold", 4, true),
        ("in_progress", "issued", 5, false),
        ("pending", "complete", 5, true),
        ("complete", "pending", 8, true),
        ("complete", "complete", 11, true),
        ("pending", "pending", 5, false),
    ];
    for (rule, allocated) in forms {
        let program = two_sums_program(rule, allocated);
        let compiled = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
        assert!(
            matches!(compiled.plan(), InvariantPlan::Compiled),
            "{rule} with {allocated}: {:?}",
            compiled.plan()
        );
        let interpreted = PgProgram::interpreted(PreparedProgram::new(program).unwrap());
        for (sales, transfer, quantity, admitted) in cases {
            let seeded = two_sums_state(sales, transfer);
            let transition = Transition {
                transformation_name: "allocate".into(),
                args: vec![subj("a2"), subj("l2"), subj("i"), dec(quantity)],
                actor: Subject::from("route_test"),
                decided_at: None,
            };
            let spec = observe(&pool, &interpreted, &seeded, &transition).await;
            let real = observe(&pool, &compiled, &seeded, &transition).await;
            assert_eq!(
                spec, real,
                "{rule} with {allocated}, case {sales}/{transfer}/{quantity}"
            );
            let RouteObservation::Decided(decided) = real else {
                panic!("{rule}: not a decision: {real:?}");
            };
            assert_eq!(
                decided.outcome.starts_with("committed"),
                admitted,
                "{rule} with {allocated}, case {sales}/{transfer}/{quantity}: {}",
                decided.outcome
            );
        }
    }
}

/// An implication inside an implication's consequent: every hold on an
/// order must be active. Both routes admit an active hold and refuse an
/// inactive one, so the inner antecedent matching is not itself a
/// violation.
#[tokio::test]
async fn a_nested_implication_is_violated_only_where_its_consequent_fails() {
    let pool = test_pool().await;
    let program = || {
        morpholog_surface::parse_program(
            "program nested_implication
predicate Order(order: Subject)
predicate Hold(order: Subject, hold: Subject)
predicate Active(hold: Subject)
invariant holds_are_active:
    Order(o) implies (Hold(o, h) implies Active(h))
transformation place_hold(order, hold):
    admit Hold(order, hold)
",
        )
        .unwrap()
    };
    let seeded = vec![
        ClaimInstance {
            predicate: "Order".into(),
            args: vec![subj("o1")],
        },
        ClaimInstance {
            predicate: "Active".into(),
            args: vec![subj("h1")],
        },
    ];
    let hold = |h: &str| Transition {
        transformation_name: "place_hold".into(),
        args: vec![subj("o1"), subj(h)],
        actor: Subject::from("route_test"),
        decided_at: None,
    };
    let compiled = PgProgram::new(PreparedProgram::new(program()).unwrap());
    assert!(matches!(compiled.plan(), InvariantPlan::Compiled));
    let interpreted = PgProgram::interpreted(PreparedProgram::new(program()).unwrap());
    for (h, admitted) in [("h1", true), ("h2", false)] {
        let spec = observe(&pool, &interpreted, &seeded, &hold(h)).await;
        assert!(
            matches!(&spec, RouteObservation::Decided(o)
                if o.outcome.starts_with("committed") == admitted),
            "{h}: {spec:?}"
        );
        assert_eq!(
            observe(&pool, &compiled, &seeded, &hold(h)).await,
            spec,
            "{h}"
        );
    }
}

/// A stored date held to a date literal. The compiled check compares the
/// two as ordinals; both routes admit a date on the boundary and refuse
/// the day before it.
#[tokio::test]
async fn a_date_compared_with_a_literal_is_decided_alike_on_both_routes() {
    let pool = test_pool().await;
    let program = || {
        morpholog_surface::parse_program(
            "program date_literal
predicate Opened(account: Subject, on: Date)
invariant opened_since_launch:
    Opened(a, on) implies on on_or_after @2000-01-01
transformation open(account, on):
    admit Opened(account, on)
",
        )
        .unwrap()
    };
    let open = |on: &str| Transition {
        transformation_name: "open".into(),
        args: vec![subj("a1"), date(on)],
        actor: Subject::from("route_test"),
        decided_at: None,
    };
    let compiled = PgProgram::new(PreparedProgram::new(program()).unwrap());
    assert!(matches!(compiled.plan(), InvariantPlan::Compiled));
    let interpreted = PgProgram::interpreted(PreparedProgram::new(program()).unwrap());
    for (on, admitted) in [("2000-01-01", true), ("1999-12-31", false)] {
        let spec = observe(&pool, &interpreted, &[], &open(on)).await;
        assert!(
            matches!(&spec, RouteObservation::Decided(o)
                if o.outcome.starts_with("committed") == admitted),
            "{on}: {spec:?}"
        );
        assert_eq!(
            observe(&pool, &compiled, &[], &open(on)).await,
            spec,
            "{on}"
        );
    }
}
