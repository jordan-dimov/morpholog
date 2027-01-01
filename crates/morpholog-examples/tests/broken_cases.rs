//! An explanation of an act that a rule on the record refuses names every
//! case of the rule that fails, of those admission checked, and not only
//! the one that refused.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::{claim_instance, dec, dec_str, fresh, prepare, subj};
use morpholog_core::{
    ClaimInstance, EvalValue, InvariantRejection, Outcome, Rejection, State, Subject, Transition,
    Verdict, WitnessBinding,
};
use morpholog_surface::parse_program;
use morpholog_test_support::{coll, propose};

const LOADS: &str = "program loads
predicate Load(vessel: Subject, ref: Subject, amount: Decimal)
invariant within_ten:
    Load(v, _, _) implies sum(n | Load(v, _, n)) <= 10
transformation act(
    loads: Collection(vessel: Subject, ref: Subject, amount: Decimal),
    gone: Collection(vessel: Subject, ref: Subject, amount: Decimal),
):
    for (v, r, n) in gone:
        retract Load(v, r, n)
    for (v, r, n) in loads:
        admit Load(v, r, n)
";

fn row(vessel: &str, name: &str, amount: i64) -> EvalValue {
    coll(vec![subj(vessel), subj(name), dec(amount)])
}

fn load(vessel: &str, name: &str, amount: i64) -> ClaimInstance {
    claim_instance("Load", &[subj(vessel), subj(name), dec(amount)])
}

/// What the explanation says of the rule that refused, or `None` for an act
/// that is admissible. The first case listed is the one a refusal names.
fn refusal(source: &str, args: Vec<EvalValue>, claims: Vec<ClaimInstance>) -> Option<Refused> {
    let program = parse_program(source).unwrap_or_else(|e| panic!("{e:?}\n{source}"));
    let transition = Transition {
        transformation_name: "act".into(),
        args,
        actor: Subject::from("ann"),
        decided_at: None,
    };
    let state = State::from_claims(claims);
    let explanation = prepare(&program).explain(&transition, &state, &mut fresh());
    let outcome = propose(&program, &transition, &state, &mut fresh()).unwrap();
    match (explanation.verdict.clone(), outcome) {
        (Verdict::Admissible, Outcome::Accepted { .. }) => None,
        (Verdict::Rejected(Rejection::Invariant(rule)), Outcome::Rejected { reason }) => {
            assert_eq!(rule.witness, reason.witness());
            if let Some(first) = rule.broken_cases.first() {
                assert_eq!(
                    (&first.witness, &first.compared, &first.compared_branches),
                    (&rule.witness, &rule.compared, &rule.compared_branches)
                );
                assert_eq!(
                    rule.broken_cases.len(),
                    rule.broken_in_all.unwrap().min(100)
                );
            }
            Some(Refused {
                rule,
                told: explanation.render(),
            })
        }
        (verdict, outcome) => panic!("{verdict:?}, and a proposal gave {outcome:?}"),
    }
}

struct Refused {
    rule: InvariantRejection,
    told: String,
}

impl Refused {
    /// Each case as `name=value`, in the order it is listed.
    fn cases(&self) -> Vec<String> {
        let text = |case: &[WitnessBinding]| {
            let named = case.iter().map(|w| {
                let value = match &w.value {
                    EvalValue::Subject(s) => s.to_string(),
                    EvalValue::Decimal(n) => n.normalize().to_string(),
                    other => panic!("{other:?}"),
                };
                format!("{}={value}", w.var)
            });
            named.collect::<Vec<_>>().join(" ")
        };
        self.rule
            .broken_cases
            .iter()
            .map(|c| text(&c.case))
            .collect()
    }

    /// The left figure of each case's comparison.
    fn figures(&self) -> Vec<EvalValue> {
        let listed = self.rule.broken_cases.iter();
        listed.map(|c| c.compared.clone().unwrap().left).collect()
    }
}

/// Ten accounts short is ten names, not one. A vessel that was over its
/// limit before the act, and that the act leaves alone, is not among them.
#[test]
fn every_case_the_act_breaks_is_named_and_no_other() {
    let loads = |rows| vec![coll(rows), coll(vec![])];
    let before = || vec![load("v3", "old", 20)];
    let two = |rows| refusal(LOADS, loads(rows), before()).unwrap();

    let both = two(vec![row("v1", "a", 20), row("v2", "b", 30)]);
    assert_eq!(both.cases(), ["v=v1", "v=v2"]);
    assert_eq!(both.figures(), [dec(20), dec(30)]);
    assert!(
        both.told.contains("This case fails too:\n    v = v2\n"),
        "{}",
        both.told
    );
    assert!(
        !both.told.contains("for the case"),
        "its witness says it: {}",
        both.told
    );
    let turned = two(vec![row("v2", "b", 30), row("v1", "a", 20)]);
    let set = |r: &Refused| BTreeSet::from_iter(r.cases());
    assert_eq!(set(&turned), set(&both));

    let twice = two(vec![row("v1", "a", 6), row("v1", "b", 6)]);
    assert_eq!(twice.cases(), ["v=v1"]);
    assert_eq!(twice.figures(), [dec(12)]);

    let held = refusal(
        LOADS,
        loads(vec![row("v1", "a", 5), row("v2", "b", 5)]),
        before(),
    );
    assert!(held.is_none());
}

/// What an act asks for and does not change leaves an old break out of the
/// list: a claim already held, and one taken away and put back.
#[test]
fn a_case_the_act_does_not_change_is_left_out() {
    let old = || vec![load("v3", "old", 20)];
    let again = vec![row("v3", "old", 20), row("v1", "a", 20)];
    for gone in [vec![], vec![row("v3", "old", 20)]] {
        let args = vec![coll(again.clone()), coll(gone)];
        assert_eq!(refusal(LOADS, args, old()).unwrap().cases(), ["v=v1"]);
    }
    let only_old = vec![coll(vec![row("v3", "old", 20)]), coll(vec![])];
    assert!(refusal(LOADS, only_old, old()).is_none());
}

/// Two accounts that fail a named condition on the same figure have one
/// witness between them. The case tells them apart.
#[test]
fn two_cases_with_one_witness_are_two_entries() {
    let refused = refusal(
        "program enough
predicate Balance(account: Subject, amount: Decimal)
define enough(n): 10 <= n
invariant has_enough: Balance(account, amount) implies enough(amount)
transformation act(a, b):
    admit Balance(a, 5)
    admit Balance(b, 5)
",
        vec![subj("a"), subj("b")],
        vec![],
    )
    .unwrap();
    assert_eq!(
        refused.cases(),
        ["account=a amount=5", "account=b amount=5"]
    );
    let listed = &refused.rule.broken_cases;
    assert_eq!(listed[0].witness, listed[1].witness);
    assert_eq!(listed[0].witness[0].var.as_str(), "n");
    for named in [
        "  for the case:\n    account = a\n    amount = 5\n  judged under:\n    n = 5\n",
        "This case fails too:\n    account = b\n    amount = 5\n",
    ] {
        assert!(refused.told.contains(named), "{}", refused.told);
    }
}

/// A case can match more than once: through an `or`, through a `_`, by two
/// ways of writing one number, and where two touched cases overlap. It is
/// listed and counted once.
#[test]
fn a_case_that_matches_twice_is_listed_once() {
    for (what, rule, act, cases) in [
        (
            "an `or`",
            "Hot(x, _) or Cold(x, _) implies Checked(x)",
            "admit Hot(a, 1)\n    admit Cold(a, 1)",
            vec!["x=a"],
        ),
        (
            "a `_`",
            "Hot(x, _) implies Checked(x)",
            "admit Hot(a, 1)\n    admit Hot(a, 2)",
            vec!["x=a"],
        ),
        (
            "7 and 7.0",
            "Hot(x, n) or Cold(x, n) implies Checked(x)",
            "admit Hot(a, n)\n    admit Cold(a, m)",
            vec!["n=7 x=a"],
        ),
        (
            "overlapping cases",
            "Pair(x, y) and Hot(x, n) and Cold(y, m) implies n + m <= 10",
            "admit Hot(a, 6)\n    admit Cold(b, 6)",
            vec!["m=6 n=6 x=a y=b"],
        ),
    ] {
        let source = format!(
            "program twice
predicate Hot(x: Subject, n: Decimal)
predicate Cold(x: Subject, n: Decimal)
predicate Checked(x: Subject)
predicate Pair(x: Subject, y: Subject)
invariant the_rule: {rule}
transformation act(a, b, n, m):
    {act}
"
        );
        let refused = refusal(
            &source,
            vec![subj("a"), subj("b"), dec(7), dec_str("7.0")],
            vec![claim_instance("Pair", &[subj("a"), subj("b")])],
        )
        .unwrap();
        assert_eq!(refused.cases(), cases, "{what}");
        assert_eq!(refused.rule.broken_in_all, Some(1), "{what}");
    }
}

#[test]
fn a_hundred_cases_are_listed_and_all_are_counted() {
    for (broken, listed) in [(100, 100), (150, 100)] {
        let rows = (0..broken).map(|i| row(&format!("v{i:03}"), "a", 11));
        let args = vec![coll(rows.collect()), coll(vec![])];
        let refused = refusal(LOADS, args, vec![]).unwrap();
        assert_eq!(refused.rule.broken_cases.len(), listed);
        assert_eq!(refused.rule.broken_in_all, Some(broken));
        assert_eq!(
            refused
                .told
                .contains("50 more failing cases are not listed."),
            broken == 150
        );
    }
}

/// An error in one case is the answer for the whole act, as it is for a
/// proposal, whatever failed before it.
#[test]
fn an_error_in_a_later_case_leaves_no_list() {
    let program = parse_program(
        "program shares
predicate Share(x: Subject, part: Decimal, whole: Decimal)
invariant at_most_all: Share(x, p, w) implies p / w <= 1
transformation act():
    admit Share(#a, 2, 1)
    admit Share(#b, 1, 0)
",
    )
    .unwrap();
    let transition = Transition {
        transformation_name: "act".into(),
        args: vec![],
        actor: Subject::from("ann"),
        decided_at: None,
    };
    let state = State::from_claims(vec![]);
    let explanation = prepare(&program).explain(&transition, &state, &mut fresh());
    assert!(
        matches!(explanation.verdict, Verdict::Rejected(Rejection::Error(_))),
        "{explanation:?}"
    );
}

/// `forall` has cases as `implies` does. A rule checked whole lists what
/// the whole check finds, old breaks included, since admission counts them.
/// Any other rule has no cases to list.
#[test]
fn what_is_listed_follows_the_shape_of_the_rule() {
    for (what, rule, cases) in [
        (
            "forall",
            "forall x in Hot(x): Checked(x)",
            Some(vec!["x=new"]),
        ),
        (
            "checked whole",
            "Hot(x) implies count(Hot(_)) <= 1",
            Some(vec!["x=old", "x=new"]),
        ),
        ("not", "not (Hot(x) and Cold(x))", None),
        ("a comparison", "count(Hot(_)) <= 1", None),
    ] {
        let source = format!(
            "program shapes
predicate Hot(x: Subject)
predicate Cold(x: Subject)
predicate Checked(x: Subject)
invariant the_rule: {rule}
transformation act(x):
    admit Cold(x)
    admit Hot(x)
"
        );
        let refused = refusal(
            &source,
            vec![subj("new")],
            vec![claim_instance("Hot", &[subj("old")])],
        )
        .unwrap();
        assert_eq!(refused.cases(), cases.clone().unwrap_or_default(), "{what}");
        assert_eq!(refused.rule.broken_in_all, cases.map(|c| c.len()), "{what}");
    }
}

/// A rule may look back to the record before the act, and the list does.
#[test]
fn a_rule_that_looks_back_lists_what_changed() {
    let cap = |v: &str, n| claim_instance("Cap", &[subj(v), dec(n)]);
    let refused = refusal(
        "program caps
predicate Cap(v: Subject, n: Decimal)
invariant never_lowered: Cap(v, n) and pre(Cap(v, was)) implies was <= n
transformation act(vs: Collection(v: Subject, was: Decimal), to):
    for (v, was) in vs:
        retract Cap(v, was)
        admit Cap(v, to)
",
        vec![
            coll(vec![
                coll(vec![subj("v1"), dec(5)]),
                coll(vec![subj("v2"), dec(2)]),
                coll(vec![subj("v3"), dec(7)]),
            ]),
            dec(3),
        ],
        vec![cap("v1", 5), cap("v2", 2), cap("v3", 7)],
    )
    .unwrap();
    assert_eq!(refused.cases(), ["n=3 v=v1 was=5", "n=3 v=v3 was=7"]);
}

/// Random acts over random records, against a count made here: the vessels
/// whose loads the act changed and that hold more than ten after it.
#[test]
fn the_list_is_what_a_separate_count_finds() {
    // SplitMix64: the same acts every run.
    let mut seed = 255_u64;
    let mut below = |most: usize| {
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        usize::try_from((z ^ (z >> 31)) % most as u64).unwrap()
    };
    let (mut several, mut admitted) = (0, 0);
    for round in 0..400 {
        let mut any = |most: usize| {
            let count = below(most + 1);
            (0..count)
                .map(|_| {
                    let vessel = format!("v{}", below(5));
                    let name = format!("r{}", below(4));
                    (vessel, name, i64::try_from(below(7)).unwrap() + 1)
                })
                .collect::<BTreeSet<_>>()
        };
        let (before, gone, new) = (any(12), any(4), any(6));
        let after: BTreeSet<_> = before.difference(&gone).chain(&new).cloned().collect();
        let mut held: BTreeMap<&str, i64> = BTreeMap::new();
        for (vessel, _, amount) in &after {
            *held.entry(vessel).or_default() += amount;
        }
        let changed: BTreeSet<&str> = before
            .symmetric_difference(&after)
            .map(|(vessel, ..)| vessel.as_str())
            .collect();
        let expected: BTreeMap<String, EvalValue> = held
            .into_iter()
            .filter(|(vessel, total)| *total > 10 && changed.contains(vessel))
            .map(|(vessel, total)| (format!("v={vessel}"), dec(total)))
            .collect();

        let rows = |set: &BTreeSet<(String, String, i64)>| {
            coll(set.iter().map(|(v, r, n)| row(v, r, *n)).collect())
        };
        let claims = before.iter().map(|(v, r, n)| load(v, r, *n)).collect();
        let found = refusal(LOADS, vec![rows(&new), rows(&gone)], claims);
        let listed: BTreeMap<String, EvalValue> = found.as_ref().map_or_else(BTreeMap::new, |r| {
            assert_eq!(r.rule.broken_in_all, Some(r.cases().len()));
            r.cases().into_iter().zip(r.figures()).collect()
        });
        assert_eq!(listed, expected, "round {round}");
        several += usize::from(expected.len() > 1);
        admitted += usize::from(expected.is_empty());
    }
    assert!(several > 40 && admitted > 40, "{several}, {admitted}");
}
