//! A rule whose left side is an `or`, checked in SQL over the cases an act
//! touches: the kernel and the adapter decide alike from every state of a
//! small world, lawful or not; acts that break the rule only together never
//! both commit; and the work is the touched cases', however many others are
//! on record. The attacker capability modelled is none: honest proposals,
//! over a record that may already break the rule. `DATABASE_URL`-gated.

use std::collections::BTreeSet;

use morpholog_core::{
    EffectiveDelta, EvalValue, Outcome, PreparedProgram, RejectionReason, State, Transition,
};
use morpholog_test_support::{claim_instance, dec, subj, test_actor};
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::oneshot;

use crate::compiled::keys::UniqueKeys;
use crate::compiled::{KernelFallback, Stage, compile_invariants};
use crate::compiled_differential::{ProbeFailure, judge, test_pool};
use crate::compiled_plan_shapes::rows_handled_with;
use crate::propose::{load_sql, propose_against_pg_holding};
use crate::{PgError, PgProgram, PgProposalOutcome, Proposal, propose_against_pg};

/// Each predicate writes its figure its own way: `1`, `1.0` and `1.00`.
fn source(rule: &str) -> String {
    format!(
        "program either
predicate A(x: Subject, q: Decimal)
predicate B(x: Subject, q: Decimal)
predicate C(x: Subject, q: Decimal)
invariant either:
    {rule}
transformation admit_each(x, y):
    admit A(x, 1)
    admit B(y, 1.0)
transformation admit_turned(x, y):
    admit B(x, 1.0)
    admit A(y, 1)
transformation admit_zero(x, y):
    admit B(x, 0)
    admit A(y, 1)
transformation drop_c(x, y):
    retract C(x, 1)
    retract C(y, 1)
transformation move_c(x, y):
    retract C(x, 1)
    admit C(y, 1.00)
transformation drop_b(x, y):
    retract B(x, 1)
    retract B(y, 0)
"
    )
}

const PLAIN: &str = "(A(x, _) or B(x, _)) implies C(x, _)";

const ACTS: [&str; 6] = [
    "admit_each",
    "admit_turned",
    "admit_zero",
    "drop_c",
    "move_c",
    "drop_b",
];

fn prepared(rule: &str) -> PreparedProgram {
    PreparedProgram::new(morpholog_surface::parse_program(&source(rule)).unwrap()).unwrap()
}

fn act(name: &str, args: &[&str]) -> Proposal {
    Proposal::gateway(&Transition {
        transformation_name: name.into(),
        args: args.iter().copied().map(subj).collect(),
        actor: test_actor(),
        decided_at: None,
    })
}

/// The record as `rows` alone, whatever the rules say of it.
async fn record(pool: &PgPool, rows: Vec<serde_json::Value>) {
    crate::testing::reset_database(pool).await.unwrap();
    sqlx::query(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT r ->> 0, r -> 1, gen_random_uuid() FROM jsonb_array_elements($1) r",
    )
    .bind(serde_json::Value::from(rows))
    .execute(pool)
    .await
    .unwrap();
    crate::testing::accept_seeded_claims(pool).await.unwrap();
}

/// A claim as a row.
fn row(predicate: &str, key: &str, q: &str) -> serde_json::Value {
    json!([
        predicate,
        [{"type": "subject", "value": key}, {"type": "decimal", "value": q}]
    ])
}

/// Every state over two keys, each act on it with its keys each way round
/// and the same: one staged act judged by the kernel and by the SQL over
/// its cases, reason, witness, comparison and error alike, as written. One
/// act from each state is then proposed, and the adapter decides as the
/// kernel did.
async fn every_state_is_decided_alike(rules: &[(&str, bool)]) {
    let pool = test_pool().await;
    for (rule, raises) in rules {
        let prepared = prepared(rule);
        let set = compile_invariants(&prepared.program().validated().unwrap()).expect("compiles");
        let program = PgProgram::new(self::prepared(rule));
        // `B` holds zero at the first key and one at the second.
        let universe = [
            row("A", "k1", "1"),
            row("A", "k2", "1"),
            row("B", "k1", "0"),
            row("B", "k2", "1.0"),
            row("C", "k1", "1.00"),
            row("C", "k2", "1.00"),
        ];
        let (mut errors, mut refused, mut over_a_broken_record) = (0, 0, 0);
        for mask in 0..64usize {
            let holds = |bit: usize| mask >> bit & 1 == 1;
            let broken = (0..2).any(|k| (holds(k) || holds(2 + k)) && !holds(4 + k));
            let rows = universe.iter().enumerate().filter(|(bit, _)| holds(*bit));
            record(&pool, rows.map(|(_, row)| row.clone()).collect()).await;
            let mut decided = Vec::new();
            for name in ACTS {
                for keys in [["k1", "k2"], ["k2", "k1"], ["k2", "k2"]] {
                    let at = format!("{rule}: {name}{keys:?} from {mask:06b}");
                    let args: Vec<EvalValue> = keys.map(subj).to_vec();
                    let judged = match judge(&pool, &prepared, &[&set], name, args).await {
                        Ok(judged) => judged.expect("no act has a gate"),
                        Err(ProbeFailure::Pg(e)) => panic!("{at}: {e:?}"),
                        Err(other) => panic!("{at}: {other:?}"),
                    };
                    let kernel = judged.kernel.map(|outcome| match outcome {
                        Outcome::Accepted { .. } => None,
                        Outcome::Rejected { reason } => Some(reason),
                    });
                    let sql = match judged.sets.into_iter().next().unwrap().1 {
                        Ok(found) => Ok(found.map(RejectionReason::from)),
                        Err(PgError::Kernel(e)) => Err(e),
                        Err(other) => panic!("{at}: {other:?}"),
                    };
                    assert_eq!(sql, kernel, "{at}");
                    match &kernel {
                        Err(_) => errors += 1,
                        Ok(Some(_)) => refused += 1,
                        Ok(None) => over_a_broken_record += usize::from(broken),
                    }
                    decided.push((name, keys, kernel));
                }
            }
            let (name, keys, kernel) = decided.swap_remove(mask % decided.len());
            let adapter = match propose_against_pg(&pool, &program, &act(name, &keys)).await {
                Ok(PgProposalOutcome::Committed { .. }) => Ok(None),
                Ok(PgProposalOutcome::Rejected {
                    reason,
                    witness,
                    compared,
                    ..
                }) => Ok(Some((reason, witness, compared))),
                Err(PgError::Kernel(e)) => Err(e),
                other => panic!("{rule}: {name}{keys:?} from {mask:06b}: {other:?}"),
            };
            let kernel = kernel.map(|refused| {
                refused.map(|reason| {
                    let said = reason.to_string();
                    let RejectionReason::Invariant {
                        witness, compared, ..
                    } = reason
                    else {
                        panic!("{rule}: refused by another rule: {said}")
                    };
                    (said, witness, compared)
                })
            });
            assert_eq!(adapter, kernel, "{rule}: {name}{keys:?} from {mask:06b}");
        }
        assert!(refused > 0 && over_a_broken_record > 0, "{rule}");
        assert_eq!(errors > 0, *raises, "{rule}");
    }
}

#[tokio::test]
async fn every_state_is_decided_alike_whichever_arm_raises() {
    every_state_is_decided_alike(&[
        ("(A(x, _) or (B(x, q) and 1 / q = 1)) implies C(x, _)", true),
        ("((B(x, q) and 1 / q = 1) or A(x, _)) implies C(x, _)", true),
    ])
    .await;
}

/// One figure is one case however each claim writes it.
#[tokio::test]
async fn every_state_is_decided_alike_over_figures_written_differently() {
    every_state_is_decided_alike(&[
        ("(A(x, q) or B(x, q)) implies C(x, q)", false),
        ("(B(x, q) or A(x, q)) implies sum(c | C(x, c)) = q", false),
    ])
    .await;
}

/// An act that needs a clearance, through either arm, and one that takes
/// it away: each lawful alone. Whichever is held before committing while
/// the other runs, at most one commits, and the other's retry is refused.
#[tokio::test]
async fn a_clearance_and_what_relies_on_it_never_part_unseen() {
    let pool = test_pool().await;
    let program = PgProgram::new(prepared(PLAIN));
    crate::provision_indexes(&pool, &[&program], false)
        .await
        .unwrap();
    let relies = [
        act("admit_each", &["k1", "other"]),
        act("admit_each", &["other", "k1"]),
    ];
    let drop = act("drop_c", &["k1", "k1"]);
    for relies in &relies {
        for (held, other) in [(relies, &drop), (&drop, relies)] {
            let cleared = ["k1", "other"].map(|k| row("C", k, "1"));
            record(&pool, cleared.to_vec()).await;
            // The first act a programme commits writes its record, which
            // the next waits for: not what is asked here.
            let warmed = propose_against_pg(&pool, &program, &act("move_c", &["z", "z"])).await;
            assert!(matches!(warmed, Ok(PgProposalOutcome::Committed { .. })));
            let (decided, decided_rx) = oneshot::channel::<()>();
            let (go, go_rx) = oneshot::channel::<()>();
            let first = propose_against_pg_holding(&pool, &program, held, async move || {
                decided.send(()).unwrap();
                go_rx.await.unwrap();
            });
            let second = async {
                decided_rx.await.unwrap();
                let outcome = propose_against_pg(&pool, &program, other).await;
                go.send(()).unwrap();
                outcome
            };
            let (first, second) = tokio::join!(first, second);
            let mut committed = 0;
            for (proposal, outcome) in [(held, first), (other, second)] {
                match outcome {
                    Ok(PgProposalOutcome::Committed { .. }) => committed += 1,
                    Err(PgError::SerializationFailure) => {
                        let retried = propose_against_pg(&pool, &program, proposal).await;
                        assert!(
                            matches!(retried, Ok(PgProposalOutcome::Rejected { .. })),
                            "{retried:?}"
                        );
                    }
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!(committed, 1);
        }
    }
}

/// The check through every arm, and what the kernel then loads to name a
/// refusal, handle the touched case's rows, however many others are held.
#[tokio::test]
async fn the_work_is_the_touched_cases_however_large_the_record() {
    let pool = test_pool().await;
    let prepared = prepared(PLAIN);
    let program = PgProgram::new(self::prepared(PLAIN));
    let set = compile_invariants(&prepared.program().validated().unwrap()).expect("compiles");
    let inv = &set.invariants[0];
    // Every arm's, whatever the acts' own reads ask for.
    let sought: BTreeSet<&str> = (inv.required_indexes.iter())
        .chain(&inv.case_indexes)
        .map(|i| i.predicate.as_str())
        .collect();
    assert_eq!(sought, BTreeSet::from(["A", "B", "C"]));
    let (admission, keys) = (prepared.admission(), UniqueKeys::of(prepared.program()));
    for held in [500, 5_000] {
        record(&pool, Vec::new()).await;
        crate::provision_indexes(&pool, &[&program], false)
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             SELECT p, jsonb_build_array(k, '{{\"type\": \"decimal\", \"value\": \"1\"}}'::jsonb),
                    gen_random_uuid()
             FROM generate_series(1, {held}) i, unnest(ARRAY['A', 'B', 'C']) p,
                  LATERAL jsonb_build_object('type', 'subject', 'value', 'x' || i) k;
             ANALYZE morpholog.claims"
        )))
        .execute(&pool)
        .await
        .unwrap();
        for retracted in ["C", "A"] {
            let effective = EffectiveDelta {
                asserted: Vec::new(),
                retracted: vec![claim_instance(retracted, &[subj("x7"), dec(1)])],
            };
            let check = inv
                .check_sql(Stage::CaseBound, &[], &effective.retracted)
                .expect("the act touches the rule");
            let checked = rows_handled_with(&pool, &check, &[]).await;
            let fallback = KernelFallback {
                admission: &admission,
                asserted: &effective.asserted,
                retracted: &effective.retracted,
                effective: &effective,
                keys: &keys,
            };
            let (load, binds) = load_sql(&fallback.reads(&inv.name, &inv.plan)).unwrap();
            let loaded = rows_handled_with(&pool, &load, &binds).await;
            assert!(
                checked < 50.0 && loaded < 50.0,
                "{checked} rows checked and {loaded} loaded, with {held} cases on record"
            );
        }
    }
}

/// Many cases of many names each: every list of values is within the limit
/// on one, and together they are past what one statement can bind. The
/// refusal and its witness are still the kernel's.
#[tokio::test]
async fn a_refusal_over_more_values_than_one_statement_binds_is_still_a_refusal() {
    const CASES: usize = 1_000;
    let names: Vec<String> = (1..=22).map(|i| format!("a{i}")).collect();
    let fields = names.join(": Subject, ") + ": Subject";
    let names = names.join(", ");
    let same = ["x"; 22].join(", ");
    let source = format!(
        "program wide
predicate A({fields})
predicate B({fields})
predicate C({fields})
invariant wide:
    (A({names}) or B({names})) implies C({names})
transformation admit_all(xs):
    for x in xs:
        admit A({same})
"
    );
    let parsed = || PreparedProgram::new(morpholog_surface::parse_program(&source).unwrap());
    let (prepared, program) = (parsed().unwrap(), PgProgram::new(parsed().unwrap()));
    let transition = Transition {
        transformation_name: "admit_all".into(),
        args: vec![EvalValue::Collection(
            (0..CASES).map(|i| subj(&format!("x{i}"))).collect(),
        )],
        actor: test_actor(),
        decided_at: None,
    };
    let kernel = prepared
        .propose(&transition, &State::default(), &mut std::iter::empty())
        .unwrap()
        .unwrap();
    let Outcome::Rejected {
        reason: RejectionReason::Invariant { witness: named, .. },
    } = kernel
    else {
        panic!("the kernel did not refuse it: {kernel:?}");
    };
    assert_eq!(named.len(), 22);

    let pool = test_pool().await;
    record(&pool, Vec::new()).await;
    match propose_against_pg(&pool, &program, &Proposal::gateway(&transition)).await {
        Ok(PgProposalOutcome::Rejected { rule, witness, .. }) => {
            assert_eq!((rule.as_deref(), witness), (Some("wide"), named));
        }
        other => panic!("{other:?}"),
    }
}
