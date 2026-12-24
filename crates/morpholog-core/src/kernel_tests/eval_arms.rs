//! Evaluation arms that need their own witness: exact unit and time
//! arithmetic, literal matching for the time kinds, the multiple-match
//! refusal on both candidate paths, definition-projection dedup, and the
//! missing-claim diagnosis through a defined call. Each test is the
//! smallest behaviour that makes its arm observable, so a mutant that
//! flips the arm fails a named test.

use crate::ir_builder::{
    add, assert_, claim, defined, div, duration, eq, mul, params, predicate, program, qty, require,
    sum, term, timestamp, transformation, var,
};
use crate::kernel_tests::support::{holds, propose_with_test_actor, test_transition};
use crate::propose::propose as kernel_propose;
use crate::{Definition, EvalError, Outcome, Prop, State, Term, Var};

/// Evaluate one requirement expecting a kernel error whose message
/// carries every fragment.
fn errs(prop: Prop, fragments: &[&str]) {
    let t = transformation("probe", params(&[]), vec![require(prop)]);
    let err = propose_with_test_actor(&t, vec![], &State::default(), &[], &[])
        .expect_err("expected a kernel error");
    let rendered = format!("{err:?}");
    for fragment in fragments {
        assert!(
            rendered.contains(fragment),
            "error should mention `{fragment}`: {rendered}"
        );
    }
}

#[test]
fn quantity_arithmetic_is_exact_in_every_arm() {
    // Addition adds, never subtracts or multiplies.
    holds(eq(
        add(term(qty("2.5", "t")), term(qty("0.5", "t"))),
        term(qty("3", "t")),
    ));
    // A same-unit ratio is a bare decimal, exact.
    holds(eq(
        div(term(qty("7", "t")), term(qty("2", "t"))),
        term(crate::ir_builder::dec("3.5")),
    ));
    // Scaling multiplies, never adds or divides.
    holds(eq(
        mul(term(qty("2.5", "t")), term(crate::ir_builder::dec("4"))),
        term(qty("10", "t")),
    ));
    // A zero divisor is refused by name, not computed around.
    errs(
        eq(
            div(term(qty("7", "t")), term(qty("0", "t"))),
            term(crate::ir_builder::dec("0")),
        ),
        &["DivisionByZero"],
    );
    // The mirrored orders are their own arms: a scalar on the left
    // scales too, and dividing a quantity BY a scalar divides exactly
    // - with its own zero refusal.
    holds(eq(
        mul(term(crate::ir_builder::dec("4")), term(qty("2.5", "t"))),
        term(qty("10", "t")),
    ));
    holds(eq(
        div(term(qty("10", "t")), term(crate::ir_builder::dec("4"))),
        term(qty("2.5", "t")),
    ));
    errs(
        eq(
            div(term(qty("10", "t")), term(crate::ir_builder::dec("0"))),
            term(qty("0", "t")),
        ),
        &["DivisionByZero"],
    );
}

#[test]
fn duration_arithmetic_is_exact_including_subsecond_parts() {
    // Duration addition adds.
    holds(eq(
        add(term(duration("PT1H")), term(duration("PT30M"))),
        term(duration("PT1H30M")),
    ));
    // The duration ratio is exact through the nanosecond part: the
    // subsecond component is ADDED to the whole-second count.
    holds(eq(
        div(term(duration("PT1.5S")), term(duration("PT0.5S"))),
        term(crate::ir_builder::dec("3")),
    ));
}

/// A malformed literal cannot be built: the text is read once, at
/// construction, and refused there by name. Nothing downstream parses.
#[test]
fn a_malformed_literal_is_refused_at_construction() {
    for (text, parse) in [
        (
            "not-a-timestamp",
            crate::ir::Value::timestamp as fn(&str) -> Result<crate::ir::Value, String>,
        ),
        ("2026-02-30", crate::ir::Value::date),
        ("1e5", crate::ir::Value::decimal),
        (
            "1.000000000000000000000000000001",
            crate::ir::Value::decimal,
        ),
        ("P3M", crate::ir::Value::duration),
        ("PT6H", crate::ir::Value::span),
    ] {
        let err = parse(text).expect_err(text);
        assert!(err.contains(text), "{err}");
    }
}

/// Admit one claim carrying every time kind, then match it - and fail
/// to match it - with literal argument patterns.
#[test]
fn literal_time_arguments_match_exactly() {
    let p = program("literal_match")
        .predicates(vec![
            predicate("Stamp")
                .date("on")
                .timestamp("at")
                .duration("took")
                .build(),
        ])
        .transformations(vec![transformation(
            "record",
            params(&[]),
            vec![assert_(
                "Stamp",
                vec![
                    crate::ir_builder::date("2026-07-01"),
                    timestamp("2026-07-01T12:00:00Z"),
                    duration("PT1H"),
                ],
            )],
        )])
        .build();
    let t = &p.transformations[0];
    let outcome = propose_with_test_actor(t, vec![], &State::default(), &[], &[]).unwrap();
    let Outcome::Accepted {
        candidate_state, ..
    } = outcome
    else {
        panic!("record commits");
    };

    let matches_exact = transformation(
        "probe",
        params(&[]),
        vec![require(claim(
            "Stamp",
            vec![
                crate::ir_builder::date("2026-07-01"),
                timestamp("2026-07-01T12:00:00Z"),
                duration("PT1H"),
            ],
        ))],
    );
    let outcome =
        propose_with_test_actor(&matches_exact, vec![], &candidate_state, &[], &[]).unwrap();
    assert!(matches!(outcome, Outcome::Accepted { .. }));

    for (i, wrong) in [
        crate::ir_builder::date("2026-07-02"),
        timestamp("2026-07-01T12:00:01Z"),
        duration("PT2H"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut args = vec![
            crate::ir_builder::date("2026-07-01"),
            timestamp("2026-07-01T12:00:00Z"),
            duration("PT1H"),
        ];
        args[i] = wrong;
        let probe = transformation("probe", params(&[]), vec![require(claim("Stamp", args))]);
        let outcome = propose_with_test_actor(&probe, vec![], &candidate_state, &[], &[]).unwrap();
        assert!(
            matches!(outcome, Outcome::Rejected { .. }),
            "a mismatched literal in position {i} must not match"
        );
    }
}

#[test]
fn a_value_lookup_with_two_matches_is_refused_on_both_candidate_paths() {
    let p = program("multi")
        .predicates(vec![
            predicate("Reading")
                .subject("sensor")
                .decimal("level")
                .build(),
        ])
        .transformations(vec![transformation(
            "seed",
            params(&[]),
            vec![
                assert_(
                    "Reading",
                    vec![crate::ir_builder::subj("s1"), crate::ir_builder::dec("1")],
                ),
                assert_(
                    "Reading",
                    vec![crate::ir_builder::subj("s1"), crate::ir_builder::dec("2")],
                ),
            ],
        )])
        .build();
    let t = &p.transformations[0];
    let Outcome::Accepted {
        candidate_state, ..
    } = propose_with_test_actor(t, vec![], &State::default(), &[], &[]).unwrap()
    else {
        panic!("seed commits");
    };

    // Indexed path: the subject narrows the candidates.
    let by_subject = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            crate::ir_builder::value_of(
                "Reading",
                vec![crate::ir_builder::subj("s1"), Term::Wildcard],
            ),
            term(crate::ir_builder::dec("1")),
        ))],
    );
    let err = propose_with_test_actor(&by_subject, vec![], &candidate_state, &[], &[]).unwrap_err();
    assert!(matches!(err, EvalError::ValueOfMultipleMatches(_)));

    // Unindexed path: wildcards only.
    let all_wild = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            crate::ir_builder::value_of("Reading", vec![Term::Wildcard, Term::Wildcard]),
            term(crate::ir_builder::dec("1")),
        ))],
    );
    let err = propose_with_test_actor(&all_wild, vec![], &candidate_state, &[], &[]).unwrap_err();
    assert!(matches!(err, EvalError::ValueOfMultipleMatches(_)));
}

#[test]
fn a_defined_call_projects_each_witness_once() {
    // Two claims share the projected binding: the call yields the
    // distinct projection once, so counting the call counts
    // projections, never internal multiplicity.
    let definition = Definition {
        origin: crate::DefinitionOrigin::Authored,
        name: "sensed".into(),
        parameters: vec![Var::from("s")],
        body: crate::ir::DefinitionBody::Prop(claim("Reading", vec![var("s"), Term::Wildcard])),
    };
    let p = program("dedup")
        .predicates(vec![
            predicate("Reading")
                .subject("sensor")
                .decimal("level")
                .build(),
        ])
        .transformations(vec![
            transformation(
                "seed",
                params(&[]),
                vec![
                    assert_(
                        "Reading",
                        vec![crate::ir_builder::subj("s1"), crate::ir_builder::dec("1")],
                    ),
                    assert_(
                        "Reading",
                        vec![crate::ir_builder::subj("s1"), crate::ir_builder::dec("2")],
                    ),
                ],
            ),
            transformation(
                "count",
                params(&[]),
                vec![require(eq(
                    sum(
                        crate::ir_builder::dec("1"),
                        defined("sensed", vec![Term::Wildcard]),
                    ),
                    term(crate::ir_builder::dec("1")),
                ))],
            ),
        ])
        .build();
    let Outcome::Accepted {
        candidate_state, ..
    } = propose_with_test_actor(
        &p.transformations[0],
        vec![],
        &State::default(),
        &[],
        &p.definitions,
    )
    .unwrap()
    else {
        panic!("seed commits");
    };
    let definitions = vec![definition];
    let outcome = propose_with_test_actor(
        &p.transformations[1],
        vec![],
        &candidate_state,
        &[],
        &definitions,
    )
    .unwrap();
    assert!(
        matches!(outcome, Outcome::Accepted { .. }),
        "one distinct projection, counted once: {outcome:?}"
    );

    // And two DISTINCT projections both count: dedup removes internal
    // multiplicity, never distinct witnesses.
    let extra = transformation(
        "seed_more",
        params(&[]),
        vec![assert_(
            "Reading",
            vec![crate::ir_builder::subj("s2"), crate::ir_builder::dec("3")],
        )],
    );
    let Outcome::Accepted {
        candidate_state: wider,
        ..
    } = propose_with_test_actor(&extra, vec![], &candidate_state, &[], &definitions).unwrap()
    else {
        panic!("seed_more commits");
    };
    let count_two = transformation(
        "count_two",
        params(&[]),
        vec![require(eq(
            sum(
                crate::ir_builder::dec("1"),
                defined("sensed", vec![var("s")]),
            ),
            term(crate::ir_builder::dec("2")),
        ))],
    );
    let outcome = propose_with_test_actor(&count_two, vec![], &wider, &[], &definitions).unwrap();
    assert!(
        matches!(outcome, Outcome::Accepted { .. }),
        "two distinct projections both count: {outcome:?}"
    );
}

/// A wrapper around a failed condition must not evaluate its body again.
/// Count the matcher's binding copies, independently of machine speed.
#[test]
fn a_failed_call_diagnoses_its_body_once() {
    use crate::definitions::DefinitionTable;
    use crate::eval::{EvalContext, find_failure, find_matches};
    use crate::kernel_tests::support::subj;
    use crate::state::{Bindings, tally};

    let body = Prop::And(vec![
        claim("Member", vec![var("m")]),
        claim("Sponsor", vec![var("m")]),
    ]);
    let call = |name: &str| defined(name, vec![]);
    let condition = |name: &str, prop| Definition {
        origin: crate::DefinitionOrigin::Authored,
        name: name.into(),
        parameters: vec![],
        body: crate::ir::DefinitionBody::Prop(prop),
    };
    let defs = [
        condition("sponsored", body.clone()),
        condition("ready", call("sponsored")),
    ];
    let state = State::from_claims(vec![crate::ClaimInstance {
        predicate: "Member".into(),
        args: vec![subj("ann")],
    }]);
    let bindings = Bindings::new();
    let table = DefinitionTable::new(&defs);
    let ctx = EvalContext::new(&state, None, &bindings, None, table);
    let gate = call("ready");
    assert!(find_matches(&gate, &ctx).unwrap().is_empty());
    for trace in [false, true] {
        let before = tally::bindings()[0];
        let direct = find_failure(&body, &ctx, trace);
        let between = tally::bindings()[0];
        let nested = find_failure(&gate, &ctx, trace);
        let after = tally::bindings()[0];
        assert!(between > before);
        assert_eq!(after - between, between - before);
        assert_eq!(nested.rendered.is_some(), trace);
        assert_eq!(nested.missing.is_some(), trace);
        assert_eq!(nested.missing, direct.missing);
    }
}

#[test]
fn the_missing_claim_diagnosis_descends_a_defined_gate() {
    // A gate that is a defined call over an absent predicate: the
    // explanation names the predicate inside the definition body and
    // the transformation that could supply it.
    let p = program("explain_defined")
        .predicates(vec![predicate("Approved").subject("item").build()])
        .transformations(vec![
            transformation(
                "approve",
                params(&["item"]),
                vec![assert_("Approved", vec![var("item")])],
            ),
            transformation(
                "ship",
                params(&["item"]),
                vec![require(defined("is_approved", vec![var("item")]))],
            ),
        ])
        .build();
    let mut p = p;
    p.definitions = vec![Definition {
        origin: crate::DefinitionOrigin::Authored,
        name: "is_approved".into(),
        parameters: vec![Var::from("i")],
        body: crate::ir::DefinitionBody::Prop(claim("Approved", vec![var("i")])),
    }];

    let ship = p.transformations[1].clone();
    let transition = test_transition(&ship, vec![crate::kernel_tests::support::subj("box_1")]);
    // The kernel refuses first (the gate fails), then the explanation
    // diagnoses the same snapshot.
    let outcome = kernel_propose(
        &ship,
        &transition,
        &State::default(),
        &[],
        &p.definitions,
        &mut crate::kernel_tests::support::fresh(),
    )
    .unwrap();
    assert!(matches!(outcome, Outcome::Rejected { .. }));
    let explanation = crate::explain::explain(
        crate::propose::Vocabulary::undeclared(),
        &p,
        &transition,
        &State::default(),
        &mut crate::kernel_tests::support::fresh(),
    );
    let rendered = serde_json::to_string(&explanation).unwrap();
    assert!(
        rendered.contains("Approved") && rendered.contains("approve"),
        "the diagnosis reaches through the defined call: {rendered}"
    );
}

#[test]
fn literal_time_patterns_govern_retraction_too() {
    // Pattern-based retraction matches stored values against literal
    // arguments through the same parsed comparisons as reads: the
    // exact literal removes the claim, a near-miss in any position
    // fails the retraction of that specific claim.
    use crate::ir_builder::retract;
    let stamp_args = || {
        vec![
            crate::ir_builder::date("2026-07-01"),
            timestamp("2026-07-01T12:00:00Z"),
            duration("PT1H"),
        ]
    };
    let p = program("retract_literals")
        .predicates(vec![
            predicate("Stamp")
                .date("on")
                .timestamp("at")
                .duration("took")
                .build(),
        ])
        .transformations(vec![transformation(
            "record",
            params(&[]),
            vec![assert_("Stamp", stamp_args())],
        )])
        .build();
    let Outcome::Accepted {
        candidate_state, ..
    } = propose_with_test_actor(&p.transformations[0], vec![], &State::default(), &[], &[])
        .unwrap()
    else {
        panic!("record commits");
    };

    for (i, wrong) in [
        crate::ir_builder::date("2026-07-02"),
        timestamp("2026-07-01T12:00:01Z"),
        duration("PT2H"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut args = stamp_args();
        args[i] = wrong;
        let near_miss = transformation("undo", params(&[]), vec![retract("Stamp", args)]);
        let outcome =
            propose_with_test_actor(&near_miss, vec![], &candidate_state, &[], &[]).unwrap();
        let Outcome::Accepted {
            candidate_state: after,
            ..
        } = outcome
        else {
            panic!("zero-match retraction is an idempotent no-op");
        };
        assert_eq!(
            after.claims().len(),
            1,
            "a near-miss literal in position {i} must not remove the claim"
        );
    }

    let exact = transformation("undo", params(&[]), vec![retract("Stamp", stamp_args())]);
    let outcome = propose_with_test_actor(&exact, vec![], &candidate_state, &[], &[]).unwrap();
    let Outcome::Accepted {
        candidate_state: after,
        ..
    } = outcome
    else {
        panic!("the exact literal retracts");
    };
    assert!(after.claims().is_empty(), "the stamp is gone");
}

#[test]
fn a_value_lookup_matching_one_of_two_claims_reads_it() {
    // Two claims under the predicate, ONE matching the pattern: the
    // lookup succeeds with that claim's value - a matcher that treated
    // any same-shape claim as a match would refuse with multiple
    // matches instead.
    let p = program("single_of_two")
        .predicates(vec![
            predicate("Reading")
                .subject("sensor")
                .decimal("level")
                .build(),
        ])
        .transformations(vec![transformation(
            "seed",
            params(&[]),
            vec![
                assert_(
                    "Reading",
                    vec![crate::ir_builder::subj("s1"), crate::ir_builder::dec("1")],
                ),
                assert_(
                    "Reading",
                    vec![crate::ir_builder::subj("s2"), crate::ir_builder::dec("2")],
                ),
            ],
        )])
        .build();
    let Outcome::Accepted {
        candidate_state, ..
    } = propose_with_test_actor(&p.transformations[0], vec![], &State::default(), &[], &[])
        .unwrap()
    else {
        panic!("seed commits");
    };
    let probe = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            crate::ir_builder::value_of(
                "Reading",
                vec![crate::ir_builder::subj("s1"), Term::Wildcard],
            ),
            term(crate::ir_builder::dec("1")),
        ))],
    );
    let outcome = propose_with_test_actor(&probe, vec![], &candidate_state, &[], &[]).unwrap();
    assert!(
        matches!(outcome, Outcome::Accepted { .. }),
        "exactly one claim matches, and its value reads: {outcome:?}"
    );
}

#[test]
fn a_repeated_call_variable_must_project_consistently() {
    // `pair(z, z)`: a witness whose two projected arguments differ is
    // discarded - the repeated variable is one binding, not two.
    let definition = Definition {
        origin: crate::DefinitionOrigin::Authored,
        name: "pair".into(),
        parameters: vec![Var::from("p"), Var::from("q")],
        body: crate::ir::DefinitionBody::Prop(claim("Link", vec![var("p"), var("q")])),
    };
    let p = program("consistency")
        .predicates(vec![predicate("Link").subject("a").subject("b").build()])
        .transformations(vec![
            transformation(
                "seed",
                params(&[]),
                vec![
                    assert_(
                        "Link",
                        vec![crate::ir_builder::subj("x1"), crate::ir_builder::subj("x2")],
                    ),
                    assert_(
                        "Link",
                        vec![crate::ir_builder::subj("x3"), crate::ir_builder::subj("x3")],
                    ),
                ],
            ),
            transformation(
                "count_selfpairs",
                params(&[]),
                vec![require(eq(
                    sum(
                        crate::ir_builder::dec("1"),
                        defined("pair", vec![var("z"), var("z")]),
                    ),
                    term(crate::ir_builder::dec("1")),
                ))],
            ),
        ])
        .build();
    let definitions = vec![definition];
    let Outcome::Accepted {
        candidate_state, ..
    } = propose_with_test_actor(
        &p.transformations[0],
        vec![],
        &State::default(),
        &[],
        &definitions,
    )
    .unwrap()
    else {
        panic!("seed commits");
    };
    let outcome = propose_with_test_actor(
        &p.transformations[1],
        vec![],
        &candidate_state,
        &[],
        &definitions,
    )
    .unwrap();
    assert!(
        matches!(outcome, Outcome::Accepted { .. }),
        "only the self-pair projects: {outcome:?}"
    );
}

#[test]
fn a_lookup_excludes_a_bucket_mate_the_pattern_rules_out() {
    // Two claims share the indexed subject; the pattern's second
    // subject rules one out. The lookup must read the survivor - a
    // matcher that admitted any same-shape candidate would refuse
    // with multiple matches.
    let p = program("bucket_mate")
        .predicates(vec![
            predicate("Reading")
                .subject("sensor")
                .subject("channel")
                .decimal("level")
                .build(),
        ])
        .transformations(vec![transformation(
            "seed",
            params(&[]),
            vec![
                assert_(
                    "Reading",
                    vec![
                        crate::ir_builder::subj("s1"),
                        crate::ir_builder::subj("c1"),
                        crate::ir_builder::dec("1"),
                    ],
                ),
                assert_(
                    "Reading",
                    vec![
                        crate::ir_builder::subj("s1"),
                        crate::ir_builder::subj("c2"),
                        crate::ir_builder::dec("2"),
                    ],
                ),
            ],
        )])
        .build();
    let Outcome::Accepted {
        candidate_state, ..
    } = propose_with_test_actor(&p.transformations[0], vec![], &State::default(), &[], &[])
        .unwrap()
    else {
        panic!("seed commits");
    };
    let probe = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            crate::ir_builder::value_of(
                "Reading",
                vec![
                    crate::ir_builder::subj("s1"),
                    crate::ir_builder::subj("c1"),
                    Term::Wildcard,
                ],
            ),
            term(crate::ir_builder::dec("1")),
        ))],
    );
    let outcome = propose_with_test_actor(&probe, vec![], &candidate_state, &[], &[]).unwrap();
    assert!(
        matches!(outcome, Outcome::Accepted { .. }),
        "the pattern rules out the bucket mate: {outcome:?}"
    );
}

/// The claims three sensors share one level over.
fn three_equal_readings() -> State {
    let p = program("readings")
        .predicates(vec![
            predicate("Reading")
                .subject("sensor")
                .decimal("level")
                .build(),
        ])
        .transformations(vec![transformation(
            "seed",
            params(&[]),
            ["s1", "s2", "s3"]
                .into_iter()
                .map(|s| {
                    assert_(
                        "Reading",
                        vec![crate::ir_builder::subj(s), crate::ir_builder::dec("1")],
                    )
                })
                .collect(),
        )])
        .build();
    let Outcome::Accepted {
        candidate_state, ..
    } = propose_with_test_actor(&p.transformations[0], vec![], &State::default(), &[], &[])
        .unwrap()
    else {
        panic!("seed accepted");
    };
    candidate_state
}

#[test]
fn an_expression_target_evaluates_once_per_witness() {
    // Three witnesses share the level 1, so `level * 2` is added three
    // times: the answer is a property of the witness SET, and equal
    // target values are never collapsed.
    let probe = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            sum(
                mul(term(var("level")), term(crate::ir_builder::dec("2"))),
                claim("Reading", vec![Term::Wildcard, var("level")]),
            ),
            term(crate::ir_builder::dec("6")),
        ))],
    );
    let outcome =
        propose_with_test_actor(&probe, vec![], &three_equal_readings(), &[], &[]).unwrap();
    assert!(matches!(outcome, Outcome::Accepted { .. }), "{outcome:?}");
}

#[test]
fn a_failing_expression_target_fails_the_whole_sum() {
    // One witness dividing by zero is not skipped, zeroed, or summed
    // around: the sum surfaces the error.
    let probe = transformation(
        "probe",
        params(&[]),
        vec![require(eq(
            sum(
                div(term(crate::ir_builder::dec("1")), term(var("level"))),
                claim("Reading", vec![Term::Wildcard, var("level")]),
            ),
            term(crate::ir_builder::dec("0")),
        ))],
    );
    let p = program("zeroed")
        .predicates(vec![
            predicate("Reading")
                .subject("sensor")
                .decimal("level")
                .build(),
        ])
        .transformations(vec![transformation(
            "seed",
            params(&[]),
            vec![assert_(
                "Reading",
                vec![crate::ir_builder::subj("s1"), crate::ir_builder::dec("0")],
            )],
        )])
        .build();
    let Outcome::Accepted {
        candidate_state, ..
    } = propose_with_test_actor(&p.transformations[0], vec![], &State::default(), &[], &[])
        .unwrap()
    else {
        panic!("seed accepted");
    };
    let err = propose_with_test_actor(&probe, vec![], &candidate_state, &[], &[]).unwrap_err();
    assert!(matches!(err, EvalError::DivisionByZero), "{err:?}");
}

/// A defined call's matches as first written: the body's matches, each
/// projected onto the caller's bindings and kept unless an equal one is
/// already in the list.
fn defined_by_scan(
    def: &Definition,
    args: &[Term],
    ctx: &crate::eval::EvalContext<'_>,
    state: &State,
) -> Vec<crate::state::Bindings> {
    let frame = crate::eval::definition_call_frame(def, args, ctx).unwrap();
    let body_ctx = crate::eval::EvalContext::new(
        state,
        None,
        &frame,
        None,
        crate::definitions::DefinitionTable::new(&[]),
    );
    let mut out: Vec<crate::state::Bindings> = Vec::new();
    for m in crate::eval::find_matches(def.body.as_prop().unwrap(), &body_ctx).unwrap() {
        let mut extended = ctx.bindings.clone();
        let mut admit = true;
        for (param, arg) in def.parameters.iter().zip(args) {
            let value = &m[param];
            if let Term::Var(v) = arg {
                match extended.get(v) {
                    Some(prev) if prev != value => {
                        admit = false;
                        break;
                    }
                    Some(_) => {}
                    None => {
                        extended.insert(v.clone(), value.clone());
                    }
                }
            }
        }
        if admit && !out.contains(&extended) {
            out.push(extended);
        }
    }
    out
}

proptest::proptest! {
    /// A defined call yields the same matches, in the same order, as the
    /// scan it replaced, for every way a call can pass its arguments:
    /// fresh variables, a wildcard, a repeated variable, a variable the
    /// caller already bound, a literal, and a caller binding the call
    /// never mentions. The claims come from a small universe, so many
    /// body matches project to the same arguments, and the distinct
    /// projections cross the point where a set takes over.
    #[test]
    fn a_defined_call_projects_as_the_scan_did(
        rows in proptest::collection::vec((0..6u8, 0..12u8, 0..3u8), 0..240),
        shape in 0..6usize,
        bound in 0..6u8,
    ) {
        use crate::kernel_tests::support::subj;
        use crate::state::{Bindings, Bound};
        let name = |prefix: &str, i: u8| subj(&format!("{prefix}{i}"));
        let def = Definition {
            origin: crate::DefinitionOrigin::Authored,
            name: "f".into(),
            parameters: vec![Var::from("p"), Var::from("q")],
            body: crate::ir::DefinitionBody::Prop(claim("R", vec![var("p"), var("q"), var("t")])),
        };
        let state = State::from_claims(
            rows.iter()
                .map(|&(p, q, t)| crate::ClaimInstance {
                    predicate: "R".into(),
                    args: vec![name("p", p), name("q", q), name("t", t)],
                })
                .collect(),
        );
        let mut bindings = Bindings::new();
        let args = match shape {
            0 => vec![var("x"), var("y")],
            1 => vec![var("x"), Term::Wildcard],
            2 => vec![var("z"), var("z")],
            3 => {
                bindings.insert(Var::from("x"), Bound::from(name("p", bound)));
                vec![var("x"), var("y")]
            }
            4 => vec![var("x"), Term::Literal(crate::Value::Subject("q1".into()))],
            _ => {
                bindings.insert(Var::from("w"), Bound::from(name("p", bound)));
                vec![Term::Wildcard, var("y")]
            }
        };
        let defs = vec![def];
        let ctx = crate::eval::EvalContext::new(
            &state,
            None,
            &bindings,
            None,
            crate::definitions::DefinitionTable::new(&defs),
        );
        let call = Prop::Defined { name: "f".into(), args: args.clone() };
        proptest::prop_assert_eq!(
            crate::eval::find_matches(&call, &ctx).unwrap(),
            defined_by_scan(&defs[0], &args, &ctx, &state)
        );
    }
}
