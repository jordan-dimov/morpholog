//! An act that a rule on the record refuses, explained by the transaction
//! that refused it. Attacker capability: none. SQL refuses and the kernel
//! lists the failing cases from a second read, so what is tested is that
//! the list is the one the kernel gives over the whole record, whichever
//! of the two checked the rule.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::{
    ClaimInstance, EvalValue, InvariantRejection, PreparedProgram, Rejection, State, Subject,
    Transition, Verdict,
};
use morpholog_postgres::{
    InvariantPlan, PgAtomicOutcome, PgPool, PgProgram, PgProposalOutcome, Proposal,
    explain_acts_against_pg, propose_against_pg, propose_against_pg_explaining,
    propose_all_against_pg_explaining,
};
use morpholog_surface::parse_program;
use morpholog_test_support::{coll, dec, fresh, subj};

mod common;
use common::{reset_db, test_pool};

/// Each rule is one way SQL checks a rule, or a reason it does not: a sum
/// by case, an `or`, a rule that looks back, one checked whole, an `or`
/// checked whole, a condition with names of its own, and one left to the
/// kernel.
const RULES: [(&str, &str); 7] = [
    (
        "a sum by case",
        "Load(v, _, _) implies sum(n | Load(v, _, n)) <= 10",
    ),
    (
        "an or",
        "Load(v, _, _) or Seen(v) implies sum(n | Load(v, _, n)) <= 10",
    ),
    (
        "looks back",
        "Load(v, r, n) and not pre(Load(v, r, n)) implies n <= 10",
    ),
    (
        "checked whole",
        "Load(v, _, _) implies count(Load(_, _, _)) <= 3",
    ),
    (
        "an or checked whole",
        "Load(v, _, _) or Seen(v) implies count(Load(_, _, _)) <= 3",
    ),
    (
        "a named condition",
        "Load(v, r, amount) implies small(amount)",
    ),
    (
        "left to the kernel",
        "Load(v, _, _) implies max(n | Load(v, _, n) and n in (n, 1)) <= 10",
    ),
];

fn programme(rule: &str) -> PreparedProgram {
    let source = format!(
        "program loads
predicate Load(vessel: Subject, ref: Subject, amount: Decimal)
predicate Seen(vessel: Subject)
define small(n): n <= 10
invariant the_rule: {rule}
transformation load(loads: Collection(vessel: Subject, ref: Subject, amount: Decimal)):
    for (v, r, n) in loads:
        admit Load(v, r, n)
transformation unload(vessel, ref, amount):
    retract Load(vessel, ref, amount)
transformation reload(vessel, ref, amount, loads: Collection(vessel: Subject, ref: Subject, amount: Decimal)):
    retract Load(vessel, ref, amount)
    admit Load(vessel, ref, amount)
    for (v, r, n) in loads:
        admit Load(v, r, n)
transformation see(vessel):
    admit Seen(vessel)
"
    );
    PreparedProgram::new(parse_program(&source).unwrap_or_else(|e| panic!("{e:?}\n{source}")))
        .unwrap()
}

fn act(name: &str, args: Vec<EvalValue>) -> Transition {
    Transition {
        transformation_name: name.into(),
        args,
        actor: Subject::from("alex"),
        decided_at: None,
    }
}

fn load(rows: &[(&str, &str, i64)]) -> Transition {
    let row = |(v, r, n): &(&str, &str, i64)| coll(vec![subj(v), subj(r), dec(*n)]);
    act("load", vec![coll(rows.iter().map(row).collect())])
}

fn unload((v, r, n): (&str, &str, i64)) -> Transition {
    act("unload", vec![subj(v), subj(r), dec(n)])
}

/// The record in the order a commit reads it.
async fn in_a_commit_s_order(pool: &PgPool) -> State {
    let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT predicate_name, arguments FROM morpholog.claims
         ORDER BY predicate_name, arguments_hash",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let claim = |(predicate, args): (String, serde_json::Value)| ClaimInstance {
        predicate: predicate.as_str().into(),
        args: serde_json::from_value(args).unwrap(),
    };
    State::from_claims(rows.into_iter().map(claim).collect())
}

fn rule_of(verdict: &Verdict) -> InvariantRejection {
    match verdict {
        Verdict::Rejected(Rejection::Invariant(rule)) => rule.clone(),
        other => panic!("refused by the rule: {other:?}"),
    }
}

/// The names of the cases, as the rules above bind them.
fn vessels(rule: &InvariantRejection) -> Vec<String> {
    let listed = rule.broken_cases.iter();
    listed
        .map(|c| {
            let bound = c.case.iter().find(|w| w.var.as_str() == "v").unwrap();
            match &bound.value {
                EvalValue::Subject(s) => s.to_string(),
                other => panic!("{other:?}"),
            }
        })
        .collect()
}

/// What the kernel says of `acts` over the whole record, which every way of
/// asking the database must say too.
async fn refused_alike(pool: &PgPool, pg: &PgProgram, acts: &[Transition]) -> InvariantRejection {
    let record = in_a_commit_s_order(pool).await;
    let kernel = pg.prepared().explain_acts(acts, &record, &mut fresh());
    assert_eq!(kernel.len(), acts.len(), "the last act is refused");
    let expected = rule_of(&kernel.last().unwrap().verdict);

    let proposals: Vec<Proposal> = acts.iter().map(Proposal::gateway).collect();
    let asked = explain_acts_against_pg(pool, pg, &proposals).await.unwrap();
    assert_eq!(rule_of(&asked.last().unwrap().verdict), expected, "explain");

    let PgAtomicOutcome::Rejected {
        explanation,
        witness,
        ..
    } = propose_all_against_pg_explaining(pool, pg, &proposals)
        .await
        .unwrap()
    else {
        panic!("the batch is refused");
    };
    assert_eq!(rule_of(&explanation.unwrap().verdict), expected, "a batch");
    assert_eq!(witness, expected.witness);

    if let [alone] = &proposals[..] {
        let refused = propose_against_pg_explaining(pool, pg, alone)
            .await
            .unwrap();
        let PgProposalOutcome::Rejected { explanation, .. } = refused else {
            panic!("the act is refused");
        };
        assert_eq!(rule_of(&explanation.unwrap().verdict), expected, "one act");
        let PgProposalOutcome::Rejected { explanation, .. } =
            propose_against_pg(pool, pg, alone).await.unwrap()
        else {
            panic!("the act is refused");
        };
        assert_eq!(explanation, None, "nobody asked");
    }
    assert_eq!(
        in_a_commit_s_order(pool).await,
        record,
        "nothing is written"
    );
    expected
}

/// Every rule, both ways of checking it, one act and the last of several.
/// Before the rule is checked, an old load breaks it and is left alone.
#[tokio::test]
async fn both_ways_of_checking_list_what_the_kernel_lists() {
    let pool = test_pool().await;
    let old = ClaimInstance {
        predicate: "Load".into(),
        args: vec![subj("old"), subj("z"), dec(20)],
    };
    let mut by_sql = Vec::new();
    for (what, rule) in RULES {
        let compiled = PgProgram::new(programme(rule));
        if matches!(compiled.plan(), InvariantPlan::Compiled) {
            by_sql.push(what);
        }
        for pg in [compiled, PgProgram::interpreted(programme(rule))] {
            reset_db(&pool).await;
            common::seed_claims(&pool, std::slice::from_ref(&old)).await;
            let over = load(&[("v1", "a", 20), ("v2", "a", 30), ("v3", "a", 4)]);
            let one = refused_alike(&pool, &pg, std::slice::from_ref(&over)).await;
            let mut named = vessels(&one);
            named.sort();
            let expected = match what {
                "checked whole" | "an or checked whole" => vec!["old", "v1", "v2", "v3"],
                _ => vec!["v1", "v2"],
            };
            assert_eq!(named, expected, "{what}");
            assert_eq!(one.broken_in_all, Some(expected.len()), "{what}");

            // The second act's cases include what the first admitted, in the
            // order it admitted it, and not what the first took away.
            let first = load(&[("v2", "b", 9), ("v1", "b", 9)]);
            let batch = [first, unload(("v1", "b", 9)), over];
            let last = refused_alike(&pool, &pg, &batch).await;
            assert!(last.broken_cases.len() >= 2, "{what}: {last:?}");
        }
    }
    assert_eq!(
        by_sql,
        [
            "a sum by case",
            "an or",
            "checked whole",
            "an or checked whole",
            "a named condition"
        ]
    );
}

/// A claim taken away and admitted again is where the act left it, after
/// the ones it did not touch, though the record gains nothing by it.
#[tokio::test]
async fn a_claim_admitted_again_is_listed_where_the_act_left_it() {
    let pool = test_pool().await;
    for (what, rule) in RULES {
        for pg in [
            PgProgram::new(programme(rule)),
            PgProgram::interpreted(programme(rule)),
        ] {
            reset_db(&pool).await;
            let held = ["v1", "v2", "v3"].map(|v| ClaimInstance {
                predicate: "Load".into(),
                args: vec![subj(v), subj("a"), dec(20)],
            });
            common::seed_claims(&pool, &held).await;
            let record = in_a_commit_s_order(&pool).await;
            let first = record.claims().iter().next().unwrap().clone();
            let more = coll(vec![coll(vec![subj("v4"), subj("a"), dec(20)])]);
            let reload = act("reload", [first.args.clone(), vec![more]].concat());
            let listed = refused_alike(&pool, &pg, std::slice::from_ref(&reload)).await;
            if what.ends_with("checked whole") {
                let at = vessels(&listed);
                assert_eq!(at.len(), 4);
                assert_eq!(subj(&at[2]), first.args[0], "{at:?}");
            }
        }
    }
}

/// An earlier act of the batch moves a claim by taking it away and admitting
/// it again, and does not move one it only admits again.
#[tokio::test]
async fn an_earlier_act_of_the_batch_moves_only_what_it_took_away() {
    let pool = test_pool().await;
    for (what, rule) in RULES {
        for pg in [
            PgProgram::new(programme(rule)),
            PgProgram::interpreted(programme(rule)),
        ] {
            reset_db(&pool).await;
            let two = load(&[("v1", "a", 2), ("v2", "a", 2)]);
            let reload = act("reload", vec![subj("v1"), subj("a"), dec(2), coll(vec![])]);
            let held_already = load(&[("v2", "a", 2)]);
            let over = load(&[("v3", "a", 20), ("v4", "a", 20)]);
            for acts in [
                vec![two.clone(), reload.clone(), over.clone()],
                vec![two, reload, held_already, over],
            ] {
                let listed = refused_alike(&pool, &pg, &acts).await;
                assert_eq!(listed.witness, listed.broken_cases[0].witness, "{what}");
                if what.ends_with("checked whole") {
                    assert_eq!(vessels(&listed), ["v2", "v1", "v3", "v4"]);
                }
            }
        }
    }
}

/// Random acts on random records, one at a time and in twos.
#[tokio::test]
async fn random_acts_list_what_the_kernel_lists() {
    let pool = test_pool().await;
    // SplitMix64: the same acts every run.
    let mut seed = 255_u64;
    let mut below = |most: usize| {
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        usize::try_from((z ^ (z >> 31)) % most as u64).unwrap()
    };
    let (mut refused, mut several) = (0, 0);
    for (_, rule) in RULES {
        let pg = PgProgram::new(programme(rule));
        for _ in 0..12 {
            let mut rows = |most: usize, over: usize| -> Vec<(String, String, i64)> {
                let count = 1 + below(most);
                (0..count)
                    .map(|_| {
                        let (v, r) = (below(5), below(3));
                        let amount = i64::try_from(1 + below(over)).unwrap();
                        (format!("v{v}"), format!("r{r}"), amount)
                    })
                    .collect()
            };
            let (before, first, then) = (rows(5, 12), rows(3, 6), rows(6, 14));
            let borrowed = |rows: &[(String, String, i64)]| {
                let rows: Vec<(&str, &str, i64)> = rows
                    .iter()
                    .map(|(v, r, n)| (v.as_str(), r.as_str(), *n))
                    .collect();
                load(&rows)
            };
            reset_db(&pool).await;
            let held: std::collections::BTreeSet<_> = before.iter().cloned().collect();
            let held: Vec<ClaimInstance> = held
                .iter()
                .map(|(v, r, n)| ClaimInstance {
                    predicate: "Load".into(),
                    args: vec![subj(v), subj(r), dec(*n)],
                })
                .collect();
            common::seed_claims(&pool, &held).await;
            let record = in_a_commit_s_order(&pool).await;
            for acts in [
                vec![borrowed(&then)],
                vec![borrowed(&first), borrowed(&then)],
            ] {
                let kernel = pg.prepared().explain_acts(&acts, &record, &mut fresh());
                let last = &kernel.last().unwrap().verdict;
                if kernel.len() == acts.len() && *last != Verdict::Admissible {
                    let rule = refused_alike(&pool, &pg, &acts).await;
                    refused += 1;
                    several += usize::from(rule.broken_cases.len() > 1);
                }
            }
        }
    }
    assert!(refused > 40 && several > 20, "{refused}, {several}");
}
