//! A rule whose left side is an `or` takes its cases through it, and each
//! touched case is checked by the whole rule. What that decides is worked
//! out here from the definition alone, never by the evaluator, and held to
//! the kernel over every transition of a small world.

use std::collections::{BTreeMap, BTreeSet};

use super::impact::assert_never_narrower_over;
use super::support::{claim_instance, dec, dec_str, def, subj};
use super::*;
use crate::analysis::predicates_referenced_by_prop;
use crate::derive::{eval_invariant, eval_invariant_cases, invariant_witness_cases};
use crate::impact::{Bounding, Widening};
use crate::ir_builder::{
    and, claim, dec as number, defined, div, eq, exists, forall, implies, invariant, not, or,
    subj as lit, term, var, wildcard,
};

/// What the admission check answers: it holds, it names the key at fault,
/// or it raises.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Answer {
    Holds,
    Fails(String),
    Raises,
}

/// The key a witness binds `i` to.
fn named(witness: &[WitnessBinding]) -> String {
    witness
        .iter()
        .find_map(|w| match &w.value {
            EvalValue::Subject(s) if w.var.as_str() == "i" => Some(s.to_string()),
            EvalValue::Decimal(d) if w.var.as_str() == "i" => Some(d.to_string()),
            _ => None,
        })
        .unwrap()
}

fn admission(
    inv: &Invariant,
    post: &State,
    new: &[ClaimInstance],
    gone: &[ClaimInstance],
) -> Answer {
    let cases = match ImpactPlan::with_definitions(inv, &[]).classify(new, gone) {
        Impact::Untouched => return Answer::Holds,
        Impact::Unbounded => panic!("{} was checked whole", inv.name),
        Impact::Bounded(cases) => cases,
    };
    match eval_invariant_cases(inv, post, None, &[], &cases) {
        Ok(true) => Answer::Holds,
        Ok(false) => Answer::Fails(named(
            &invariant_witness_cases(inv, post, None, &[], &cases)
                .unwrap()
                .witness,
        )),
        Err(EvalError::DivisionByZero) => Answer::Raises,
        Err(other) => panic!("{other:?}"),
    }
}

/// Every state over two keys of three predicates, and every state after
/// it, with the claims an act between them admits and retracts. Bit
/// `2p + k` is predicate `p` at key `k`.
fn every_transition(
    universe: &[ClaimInstance],
    mut judge: impl FnMut(usize, usize, &State, &State, &[ClaimInstance], &[ClaimInstance]),
) {
    let of = |mask: usize| -> Vec<ClaimInstance> {
        universe
            .iter()
            .enumerate()
            .filter(|(i, _)| mask >> i & 1 == 1)
            .map(|(_, c)| c.clone())
            .collect()
    };
    assert_eq!(universe.len(), 6);
    for pre in 0..64usize {
        for post in 0..64usize {
            judge(
                pre,
                post,
                &State::from_claims(of(pre)),
                &State::from_claims(of(post)),
                &of(post & !pre),
                &of(pre & !post),
            );
        }
    }
}

/// The first claim to touch each case, admissions before retractions, each
/// in the universe's order.
fn touched(pre: usize, post: usize) -> Vec<usize> {
    let mut first: Vec<usize> = Vec::new();
    for bits in [post & !pre, pre & !post] {
        for bit in (0..6).filter(|b| bits >> b & 1 == 1) {
            if !first.iter().any(|b| b % 2 == bit % 2) {
                first.push(bit);
            }
        }
    }
    first
}

const KEYS: [&str; 2] = ["1", "2"];

/// Over subjects, and over figures each predicate writes its own way: `1`,
/// `1.0` and `1.00` are one case, named as the act's first claim wrote it.
#[test]
fn every_transition_is_decided_by_the_cases_it_touches() {
    let on = |p: &str| claim(p, vec![var("i")]);
    let whole = invariant("either", implies(or(vec![on("A"), on("B")]), on("C")));
    let by_hand = [
        invariant("a", implies(on("A"), on("C"))),
        invariant("b", implies(on("B"), on("C"))),
    ];
    let worlds = [
        ["A", "B", "C"].map(|p| KEYS.map(|k| (p, k.to_string(), subj(k)))),
        [("A", ""), ("B", ".0"), ("C", ".00")].map(|(p, zeros)| {
            KEYS.map(|k| {
                let written = format!("{k}{zeros}");
                let figure = dec_str(&written);
                (p, written, figure)
            })
        }),
    ]
    .map(|world| world.concat());
    for world in worlds {
        let universe: Vec<ClaimInstance> = world
            .iter()
            .map(|(p, _, key)| claim_instance(p, std::slice::from_ref(key)))
            .collect();
        let mut counts: BTreeMap<(bool, bool, bool), usize> = BTreeMap::new();
        let (mut refused, mut renamed) = (0, 0);
        every_transition(&universe, |pre, post, before, after, new, gone| {
            let holds = |at: usize| post >> at & 1 == 1;
            let expected = touched(pre, post)
                .into_iter()
                .find(|bit| (holds(bit % 2) || holds(2 + bit % 2)) && !holds(4 + bit % 2))
                .map_or(Answer::Holds, |bit| Answer::Fails(world[bit].1.clone()));
            let decided = admission(&whole, after, new, gone);
            assert_eq!(decided, expected, "{before:?} to {after:?}");

            // Checked whole, an act that changes nothing is still admitted.
            let was = pre != post && eval_invariant(&whole, after, None, &[]) != Ok(true);
            let is = decided != Answer::Holds;
            let split = by_hand
                .iter()
                .any(|inv| admission(inv, after, new, gone) != Answer::Holds);
            *counts.entry((was, is, split)).or_default() += 1;
            if eval_invariant(&whole, before, None, &[]) == Ok(true) {
                assert_eq!(was, is, "a lawful record: {before:?} to {after:?}");
                if is {
                    let first = invariant_witness(&whole, after, None, &[]).unwrap();
                    refused += 1;
                    renamed += usize::from(Answer::Fails(named(&first.witness)) != decided);
                }
            }
        });
        // Who refuses: the rule checked whole, by touched case, split by
        // hand. The split admits what the rule must refuse, a case left
        // broken through the arm the act did not touch.
        let agree = counts[&(false, false, false)] + counts[&(true, true, true)];
        assert_eq!(agree, 3710);
        assert_eq!(counts[&(true, false, false)], 210);
        assert_eq!(counts[&(true, true, false)], 176);
        assert_eq!(counts.values().sum::<usize>(), 64 * 64);
        assert_eq!(counts.len(), 4);
        // Even from a lawful record, a refusal can name another case than
        // the first in state order.
        assert!(renamed > 0 && renamed < refused, "{renamed} of {refused}");
    }
}

/// Every case is matched and judged before the answer, so an error in any
/// arm of a touched case wins over a violation, whichever the arm order,
/// and one in an untouched case is never met.
#[test]
fn an_error_in_any_arm_of_a_touched_case_wins() {
    let on = |p: &str| claim(p, vec![var("i")]);
    // `B(i, 0)` raises.
    let raising = || {
        and(vec![
            claim("B", vec![var("i"), var("q")]),
            eq(div(term(number("1")), term(var("q"))), term(number("1"))),
        ])
    };
    let universe = [
        KEYS.map(|k| claim_instance("A", &[subj(k)])),
        KEYS.map(|k| claim_instance("B", &[subj(k), dec(0)])),
        KEYS.map(|k| claim_instance("C", &[subj(k)])),
    ]
    .concat();
    for arms in [vec![on("A"), raising()], vec![raising(), on("A")]] {
        let inv = invariant("either", implies(or(arms), on("C")));
        let (mut both, mut unmet) = (0, 0);
        every_transition(&universe, |pre, post, before, after, new, gone| {
            let holds = |p: usize, k: usize| post >> (2 * p + k) & 1 == 1;
            let touched: Vec<usize> = touched(pre, post).iter().map(|b| b % 2).collect();
            let violated = touched.iter().find(|k| holds(0, **k) && !holds(2, **k));
            let raises = touched.iter().any(|k| holds(1, *k));
            let expected = match violated {
                _ if raises => Answer::Raises,
                Some(k) => Answer::Fails(KEYS[*k].to_string()),
                None => Answer::Holds,
            };
            assert_eq!(
                admission(&inv, after, new, gone),
                expected,
                "{before:?} to {after:?}"
            );
            both += usize::from(raises && violated.is_some());
            unmet += usize::from(pre != post && !raises && (0..2).any(|k| holds(1, k)));
        });
        assert!(both > 0, "no act met a violation and an error");
        assert!(unmet > 0, "no act left an erroring case untouched");
    }
}

/// Which `or`s give a rule its cases, each plan held to the whole rule by
/// the never-narrower oracle.
#[test]
fn an_or_gives_the_cases_every_arm_binds() {
    let on = |p: &str, v: &str| claim(p, vec![var(v)]);
    let two = || claim("E", vec![var("i"), var("k")]);
    let any = || claim("E", vec![var("i"), wildcard()]);
    let c = || on("C", "i");
    let split = || or(vec![on("A", "i"), on("B", "i")]);
    let is = |k: &str| eq(term(var("k")), term(lit(k)));
    let defs = [
        def("gone", &["p"], on("A", "p")),
        def("either", &["p"], or(vec![on("A", "p"), on("B", "p")])),
    ];
    let whole = Bounding::Whole;
    let shapes: Vec<(&str, Prop, Bounding)> = vec![
        ("plain", implies(split(), c()), Bounding::Bound),
        ("forall", forall("i", split(), c()), Bounding::Bound),
        (
            "an_arm_binds_more",
            implies(or(vec![two(), on("B", "i")]), c()),
            Bounding::Bound,
        ),
        (
            "an_or_as_an_arm",
            implies(or(vec![on("A", "i"), or(vec![on("B", "i"), two()])]), c()),
            Bounding::Bound,
        ),
        (
            "beside_a_claim",
            implies(and(vec![two(), split()]), c()),
            Bounding::Bound,
        ),
        (
            "a_negated_claim_in_an_arm",
            implies(
                or(vec![and(vec![on("A", "i"), not(any())]), on("B", "i")]),
                c(),
            ),
            Bounding::Bound,
        ),
        (
            "a_negated_consequent",
            implies(split(), not(c())),
            Bounding::Bound,
        ),
        (
            "an_arm_that_is_a_call",
            implies(or(vec![defined("gone", vec![var("i")]), on("B", "i")]), c()),
            Bounding::Bound,
        ),
        (
            "a_call_whose_body_is_an_or",
            implies(defined("either", vec![var("i")]), c()),
            whole(Widening::Or),
        ),
        (
            "an_arm_whose_call_is_an_or",
            implies(or(vec![defined("either", vec![var("i")]), any()]), c()),
            whole(Widening::Or),
        ),
        (
            "nothing_in_common",
            implies(or(vec![on("A", "i"), on("B", "k")]), on("C", "z")),
            whole(Widening::Or),
        ),
        (
            "two_ors",
            implies(and(vec![split(), or(vec![any(), on("A", "i")])]), c()),
            whole(Widening::Or),
        ),
        (
            "tests_not_claims",
            implies(and(vec![two(), or(vec![is("1"), is("2")])]), c()),
            whole(Widening::Or),
        ),
        (
            "a_claim_with_no_case_in_an_arm",
            implies(
                or(vec![
                    and(vec![
                        on("A", "i"),
                        exists("z", claim("E", vec![var("z"), wildcard()])),
                    ]),
                    on("B", "i"),
                ]),
                c(),
            ),
            whole(Widening::NoCaseVariable("E".into())),
        ),
        (
            "a_scope_read_first_in_an_arm",
            implies(
                or(vec![and(vec![not(any()), on("A", "i")]), on("B", "i")]),
                c(),
            ),
            whole(Widening::ScopeReadsBeforeBinding("i".into())),
        ),
    ];
    let universe: Vec<ClaimInstance> = ["A", "B", "C"]
        .iter()
        .flat_map(|p| KEYS.map(|k| claim_instance(p, &[subj(k)])))
        .chain(KEYS.map(|k| claim_instance("E", &[subj(k), subj("2")])))
        .collect();
    for (name, body, bounding) in shapes {
        let mut read = BTreeSet::new();
        predicates_referenced_by_prop(&body, &defs, &mut read);
        let mut universe = universe.clone();
        universe.retain(|c| read.contains(&c.predicate));
        let inv = invariant(name, body);
        let plan = ImpactPlan::with_definitions(&inv, &defs);
        assert_eq!(plan.bounding(), bounding, "{name}");
        assert_never_narrower_over(&inv, &defs, &universe, &["i".into(), "k".into()]);
    }
}

/// The rule once for each arm, an arm standing where the `or` did.
#[test]
fn a_rule_is_written_once_for_each_arm() {
    let on = |p: &str| claim(p, vec![var("i")]);
    let arm = |p: &str| implies(and(vec![on("K"), on(p), on("L")]), on("C"));
    let inv = invariant(
        "either",
        implies(
            and(vec![
                on("K"),
                or(vec![on("A"), or(vec![on("B"), on("D")])]),
                on("L"),
            ]),
            on("C"),
        ),
    );
    assert_eq!(
        ImpactPlan::with_definitions(&inv, &[]).arms(&inv, &[]),
        vec![arm("A"), arm("B"), arm("D")]
    );
    let either = |p, q| or(vec![on(p), on(q)]);
    for whole in [on("A"), and(vec![either("A", "B"), either("D", "E")])] {
        let inv = invariant("whole", implies(whole, on("C")));
        assert_eq!(
            ImpactPlan::with_definitions(&inv, &[]).arms(&inv, &[]),
            vec![inv.body.clone()]
        );
    }
}

/// A rule nested in a rule keeps the cases it had: writing it out would
/// bring its `or` to the left side, where the author did not put it.
#[test]
fn a_nested_or_does_not_split_the_rule_around_it() {
    let of_both = |p: &str| claim(p, vec![var("i"), var("k")]);
    let inv = invariant(
        "nested",
        implies(
            claim("A", vec![var("i")]),
            implies(or(vec![of_both("E"), of_both("F")]), of_both("G")),
        ),
    );
    let plan = ImpactPlan::with_definitions(&inv, &[]);
    assert_eq!(plan.body(&inv), &inv.body);
    assert_eq!(
        plan.classify(&[claim_instance("E", &[subj("1"), subj("2")])], &[]),
        Impact::Bounded(vec![BTreeMap::from([("i".into(), subj("1"))])])
    );
}
