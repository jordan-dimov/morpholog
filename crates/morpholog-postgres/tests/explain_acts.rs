//! Several acts explained as one decision. Attacker capability: none -
//! the claims under test are the explanation's own: each act is judged
//! against the state the acts before it would leave, all at one decision
//! time, ending at the first refusal; nothing is written, refused or
//! admitted; and `transact` over the same record reaches the same
//! verdict at the same act.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::{
    ClaimInstance, Compared, EvalValue, Explanation, GateRejection, PreparedProgram, Program,
    Rejection, State, Subject, Transition, Verdict, WitnessBinding,
};
use morpholog_postgres::{
    PgAtomicOutcome, PgError, PgPool, PgProgram, PgProposalOutcome, Proposal,
    explain_acts_against_pg, explain_against_pg, propose_against_pg, propose_against_pg_explaining,
    propose_all_against_pg, propose_all_against_pg_explaining,
};
use morpholog_surface::parse_program;
use morpholog_test_support::differential::{normalize_uuids, sample_args, sample_state};
use morpholog_test_support::{dec, subj};

mod common;
use common::{reset_db, seed_claims, test_pool};

const FIXTURE: &str = r#"
program explain_acts_fixture

predicate Account(id: Subject)
predicate Balance(account: Subject, figure: Decimal)
    unique by (account)
predicate Flagged(account: Subject)
predicate Cleared(account: Subject)
predicate Ticket(account: Subject, ticket: Subject)
predicate Stamp(account: Subject, at: Timestamp)
predicate Limit(account: Subject, cap: Decimal)
    unique by (account)
predicate Spend(account: Subject, ref: Subject, amount: Decimal)

intent Posted(account: Subject)

invariant a_flag_is_cleared:
    Flagged(a) implies Cleared(a)

invariant spending_within_its_limit:
    Limit(a, cap) implies sum(n | Spend(a, _, n)) <= cap

transformation open(id):
    admit Account(id)

transformation close(id):
    retract Account(id)

transformation post(account, figure):
    require has_account: Account(account)
    admit Balance(account, figure)
    emit Posted(account)

transformation check_balance(account, figure):
    bind Balance(account, held)
    require balance_is: held = figure
    admit Account(account)

transformation flag(account):
    admit Flagged(account)

transformation clear(account):
    admit Cleared(account)

transformation draw(account):
    let ticket = new Subject()
    admit Ticket(account, ticket)

transformation stamp(account):
    admit Stamp(account, decided_at)

transformation set_limit(account, cap):
    admit Limit(account, cap)

transformation spend(account, ref, amount):
    admit Spend(account, ref, amount)

transformation stamped(account):
    bind Stamp(account, at)
    require same_time: at = decided_at
    admit Account(account)
"#;

fn fixture() -> Program {
    let p = parse_program(FIXTURE).expect("parses");
    p.validate().expect("validates");
    p
}

fn act(transformation: &str, args: Vec<EvalValue>) -> Proposal {
    Proposal::gateway(&Transition {
        transformation_name: transformation.into(),
        args,
        actor: Subject::from("alex"),
        decided_at: None,
    })
}

/// Every row of every table an act could write, as one fingerprint.
async fn record(pool: &PgPool) -> Vec<String> {
    const TABLES: [&str; 4] = [
        "SELECT count(*)::text || md5(coalesce(string_agg(t::text, '|' ORDER BY t::text), '')) FROM morpholog.claims t",
        "SELECT count(*)::text || md5(coalesce(string_agg(t::text, '|' ORDER BY t::text), '')) FROM morpholog.audit t",
        "SELECT count(*)::text || md5(coalesce(string_agg(t::text, '|' ORDER BY t::text), '')) FROM morpholog.rejections t",
        "SELECT count(*)::text || md5(coalesce(string_agg(t::text, '|' ORDER BY t::text), '')) FROM morpholog.outbox t",
    ];
    let mut out = Vec::new();
    for sql in TABLES {
        out.push(
            sqlx::query_scalar::<_, String>(sql)
                .fetch_one(pool)
                .await
                .unwrap(),
        );
    }
    out
}

/// The explanations, with the record proven untouched by them.
async fn explain(pool: &PgPool, pg: &PgProgram, acts: &[Proposal]) -> Vec<Explanation> {
    let before = record(pool).await;
    let explained = explain_acts_against_pg(pool, pg, acts).await.unwrap();
    assert_eq!(record(pool).await, before, "an explanation writes nothing");
    explained
}

/// The refusing rule's name, if the explanation is a refusal.
fn refused_by(explanation: &Explanation) -> Option<String> {
    match &explanation.verdict {
        Verdict::Admissible => None,
        Verdict::Rejected(Rejection::Invariant(r)) => Some(r.name.clone()),
        Verdict::Rejected(Rejection::Gate(r)) => Some(r.rule.clone().unwrap_or_default()),
        Verdict::Rejected(Rejection::Error(r)) => Some(r.message.clone()),
    }
}

/// An explanation without what two runs of one act differ in: the instant
/// and the subjects drawn.
fn apart_from_its_run(explanation: &Explanation) -> String {
    let text = normalize_uuids(&serde_json::to_string(explanation).unwrap());
    match explanation.transition.decided_at {
        Some(at) => text.replace(&at.to_string(), "then"),
        None => text,
    }
}

/// One act refused, with its explanation.
async fn refused(pool: &PgPool, pg: &PgProgram, act: &Proposal) -> (Blamed, Explanation) {
    let outcome = propose_against_pg_explaining(pool, pg, act).await.unwrap();
    let PgProposalOutcome::Rejected {
        witness,
        compared,
        compared_branches,
        explanation,
        ..
    } = outcome
    else {
        panic!("the act is refused");
    };
    let explanation = explanation.expect("asked for");
    ((witness, compared, compared_branches), *explanation)
}

/// What a refusal blames: the bindings and the values compared.
type Blamed = (Vec<WitnessBinding>, Option<Compared>, Vec<Compared>);

fn blamed(explanation: &Explanation) -> Blamed {
    match &explanation.verdict {
        Verdict::Rejected(Rejection::Invariant(r)) => (
            r.witness.clone(),
            r.compared.clone(),
            r.compared_branches.clone(),
        ),
        Verdict::Rejected(Rejection::Gate(r)) => (
            r.witness.clone(),
            r.compared.clone(),
            r.compared_branches.clone(),
        ),
        Verdict::Admissible | Verdict::Rejected(Rejection::Error(_)) => (vec![], None, vec![]),
    }
}

/// Explain, then transact the same acts on the same record: the two
/// stop at the same act for the same rule, blaming the same bindings and
/// values, or both admit every act. A refused act sent alone, not as a
/// batch, says the same again.
async fn agree(pool: &PgPool, pg: &PgProgram, acts: &[Proposal]) -> Vec<Explanation> {
    let explained = explain(pool, pg, acts).await;
    match propose_all_against_pg_explaining(pool, pg, acts)
        .await
        .unwrap()
    {
        PgAtomicOutcome::Committed { acts: committed } => {
            assert_eq!(explained.len(), committed.len());
            assert!(
                explained.iter().all(|e| refused_by(e).is_none()),
                "{explained:?}"
            );
        }
        PgAtomicOutcome::Rejected {
            act,
            rule,
            witness,
            compared,
            compared_branches,
            explanation,
            ..
        } => {
            assert_eq!(explained.len() as u64, act, "{explained:?}");
            let (last, earlier) = explained.split_last().unwrap();
            assert!(earlier.iter().all(|e| refused_by(e).is_none()));
            assert_eq!(refused_by(last), Some(rule.unwrap_or_default()), "{last:?}");
            let explanation = explanation.expect("asked for");
            assert_eq!(blamed(&explanation), (witness, compared, compared_branches));
            assert_eq!(apart_from_its_run(&explanation), apart_from_its_run(last));
            if let [alone] = acts {
                let (blames, explanation) = refused(pool, pg, alone).await;
                assert_eq!(blamed(&explanation), blames);
                assert_eq!(apart_from_its_run(&explanation), apart_from_its_run(last));
            }
        }
    }
    explained
}

#[tokio::test]
async fn a_later_act_sees_what_an_earlier_act_declares_retracts_or_changes() {
    let pool = test_pool().await;
    let pg = common::pg_program(fixture());
    let (a, five) = (subj("acct_a"), dec(5));

    reset_db(&pool).await;
    let declared = agree(
        &pool,
        &pg,
        &[
            act("open", vec![a.clone()]),
            act("post", vec![a.clone(), five.clone()]),
        ],
    )
    .await;
    assert_eq!(declared.len(), 2);

    reset_db(&pool).await;
    let opened = propose_all_against_pg(&pool, &pg, &[act("open", vec![a.clone()])])
        .await
        .unwrap();
    assert!(matches!(opened, PgAtomicOutcome::Committed { .. }));
    let retracted = agree(
        &pool,
        &pg,
        &[
            act("close", vec![a.clone()]),
            act("post", vec![a.clone(), five.clone()]),
        ],
    )
    .await;
    assert_eq!(refused_by(&retracted[1]).as_deref(), Some("has_account"));

    reset_db(&pool).await;
    let changed = agree(
        &pool,
        &pg,
        &[
            act("open", vec![a.clone()]),
            act("post", vec![a.clone(), five.clone()]),
            act("check_balance", vec![a.clone(), five]),
        ],
    )
    .await;
    assert_eq!(changed.len(), 3);
}

#[tokio::test]
async fn the_answer_ends_at_the_first_refusal() {
    let pool = test_pool().await;
    let pg = common::pg_program(fixture());
    reset_db(&pool).await;
    let (a, b) = (subj("acct_a"), subj("acct_b"));
    let explained = agree(
        &pool,
        &pg,
        &[
            act("open", vec![a.clone()]),
            act("post", vec![b, dec(1)]),
            act("post", vec![a, dec(1)]),
        ],
    )
    .await;
    assert_eq!(explained.len(), 2);
    assert_eq!(refused_by(&explained[1]).as_deref(), Some("has_account"));
}

#[tokio::test]
async fn an_intent_or_a_drawn_subject_leaves_no_record() {
    let pool = test_pool().await;
    let pg = common::pg_program(fixture());
    reset_db(&pool).await;
    let a = subj("acct_a");
    // `explain` itself proves the record unchanged, for an admitted batch
    // that emits and draws, and for a refused one.
    let admitted = explain(
        &pool,
        &pg,
        &[
            act("open", vec![a.clone()]),
            act("post", vec![a.clone(), dec(1)]),
            act("draw", vec![a.clone()]),
        ],
    )
    .await;
    assert!(admitted.iter().all(|e| refused_by(e).is_none()));
    let refused = explain(
        &pool,
        &pg,
        &[act("draw", vec![a.clone()]), act("post", vec![a, dec(1)])],
    )
    .await;
    assert!(refused_by(&refused[1]).is_some());
}

#[tokio::test]
async fn a_state_that_breaks_a_rule_between_acts_is_refused_there() {
    let pool = test_pool().await;
    let pg = common::pg_program(fixture());
    reset_db(&pool).await;
    let a = subj("acct_a");
    // The second act would repair it; the first is still refused.
    let explained = agree(
        &pool,
        &pg,
        &[act("flag", vec![a.clone()]), act("clear", vec![a])],
    )
    .await;
    assert_eq!(explained.len(), 1);
    assert_eq!(
        refused_by(&explained[0]).as_deref(),
        Some("a_flag_is_cleared")
    );
}

#[tokio::test]
async fn every_act_reads_one_decision_time() {
    let pool = test_pool().await;
    let pg = common::pg_program(fixture());
    reset_db(&pool).await;
    let a = subj("acct_a");
    let explained = agree(
        &pool,
        &pg,
        &[
            act("stamp", vec![a.clone()]),
            act("stamped", vec![a.clone()]),
            act("stamped", vec![a]),
        ],
    )
    .await;
    assert_eq!(explained.len(), 3);
    let times: std::collections::BTreeSet<_> =
        explained.iter().map(|e| e.transition.decided_at).collect();
    assert_eq!(times.len(), 1, "{times:?}");
    assert!(times.iter().all(Option::is_some));
}

#[tokio::test]
async fn an_empty_or_unknown_batch_is_an_input_error_as_in_transact() {
    let pool = test_pool().await;
    let pg = common::pg_program(fixture());
    reset_db(&pool).await;
    assert!(matches!(
        explain_acts_against_pg(&pool, &pg, &[]).await,
        Err(PgError::InvalidState(_))
    ));
    assert!(matches!(
        explain_acts_against_pg(&pool, &pg, &[act("nope", vec![])]).await,
        Err(PgError::UnknownTransformation { .. })
    ));
}

#[tokio::test]
async fn a_figure_an_earlier_act_stages_is_blamed_as_transact_blames_it() {
    let pool = test_pool().await;
    let pg = common::pg_program(fixture());
    reset_db(&pool).await;
    let a = subj("acct_a");
    let limited = propose_all_against_pg(&pool, &pg, &[act("set_limit", vec![a.clone(), dec(10)])])
        .await
        .unwrap();
    assert!(matches!(limited, PgAtomicOutcome::Committed { .. }));
    // Six fits the limit alone; five more does not, only because of the six.
    let explained = agree(
        &pool,
        &pg,
        &[
            act("spend", vec![a.clone(), subj("r1"), dec(6)]),
            act("spend", vec![a, subj("r2"), dec(5)]),
        ],
    )
    .await;
    assert_eq!(explained.len(), 2);
    assert_eq!(
        refused_by(&explained[1]).as_deref(),
        Some("spending_within_its_limit")
    );
    let (witness, compared, _) = blamed(&explained[1]);
    assert!(!witness.is_empty(), "{explained:?}");
    let compared = compared.expect("the sum against the cap");
    assert_eq!((compared.left, compared.right), (dec(11), dec(10)));
}

/// The whole record in the order a commit reads its claims, which decides
/// which of several failing cases is named.
async fn in_a_commit_s_order(pool: &PgPool) -> Vec<ClaimInstance> {
    let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT predicate_name, arguments FROM morpholog.claims
         ORDER BY predicate_name, arguments_hash",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(predicate, args)| ClaimInstance {
            predicate: predicate.as_str().into(),
            args: serde_json::from_value(args).unwrap(),
        })
        .collect()
}

/// Every gallery act explained from the database is what the kernel says
/// over the whole record: a load that dropped or reordered a claim the
/// explanation shows would differ.
#[tokio::test]
async fn one_gallery_act_is_explained_as_over_the_whole_record() {
    let pool = test_pool().await;
    let (mut admissible, mut refused, mut skipped) = (0usize, 0usize, 0usize);
    for program in morpholog_examples::all_programs() {
        let pg = common::pg_program(program.clone());
        for t in &program.transformations {
            for salt in 0..2u64 {
                let Some(args) = sample_args(&program, t, salt) else {
                    skipped += 1;
                    continue;
                };
                // A sampled state may hold a claim twice; the table holds it once.
                let mut seeded: Vec<ClaimInstance> = sample_state(&program, 2, salt)
                    .claims()
                    .iter()
                    .cloned()
                    .collect();
                seeded.sort_by_key(|c| format!("{c:?}"));
                seeded.dedup();
                reset_db(&pool).await;
                seed_claims(&pool, &seeded).await;
                let mut transition = Transition {
                    transformation_name: t.name.clone(),
                    args,
                    actor: Subject::from("alex"),
                    decided_at: None,
                };
                let explained = explain_against_pg(&pool, &pg, &Proposal::gateway(&transition))
                    .await
                    .unwrap();
                transition.decided_at = explained.transition.decided_at;
                let whole = State::from_claims(in_a_commit_s_order(&pool).await);
                let over_whole = pg.prepared().explain(
                    &transition,
                    &whole,
                    &mut morpholog_postgres::runtime_subjects(),
                );
                let text = |e: &Explanation| normalize_uuids(&serde_json::to_string(e).unwrap());
                assert_eq!(
                    text(&explained),
                    text(&over_whole),
                    "programme `{}`, transformation `{}`, salt {salt}",
                    program.name,
                    t.name
                );
                // A kernel error is no refusal, and a batch answers it so.
                if !matches!(explained.verdict, Verdict::Rejected(Rejection::Error(_))) {
                    agree(&pool, &pg, &[Proposal::gateway(&transition)]).await;
                }
                match explained.verdict {
                    Verdict::Admissible => admissible += 1,
                    Verdict::Rejected(_) => refused += 1,
                }
            }
        }
    }
    assert!(
        admissible > 20 && refused > 20,
        "{admissible} admissible, {refused} refused, {skipped} skipped"
    );
}

/// Of two cases that fail one rule, an explanation names the one the
/// refusal names, whichever was admitted first.
#[tokio::test]
async fn an_explanation_blames_the_case_the_refusal_blames() {
    const TWO_FAIL: &str = r#"
program two_cases_fail

predicate Item(id: Subject, n: Decimal)
predicate Shipped(ref: Subject)

transformation add(id, n):
    admit Item(id, n)

transformation ship(ref):
    require all_small: forall i in Item(id, n): n <= 10
    admit Shipped(ref)
"#;
    let pool = test_pool().await;
    let pg = common::pg_program(parse_program(TWO_FAIL).unwrap());
    let shipping = Transition {
        transformation_name: "ship".into(),
        args: vec![subj("s1")],
        actor: Subject::from("alex"),
        decided_at: None,
    };
    let ship = Proposal::gateway(&shipping);
    for order in [["a", "b"], ["b", "a"]] {
        reset_db(&pool).await;
        for id in order {
            let add = act("add", vec![subj(id), dec(20)]);
            let added = propose_all_against_pg(&pool, &pg, &[add]).await.unwrap();
            assert!(matches!(added, PgAtomicOutcome::Committed { .. }));
        }
        let explained = explain_against_pg(&pool, &pg, &ship).await.unwrap();
        let (_, refused) = refused(&pool, &pg, &ship).await;
        assert_eq!(refused_by(&explained).as_deref(), Some("all_small"));
        assert!(!blamed(&explained).0.is_empty());
        assert_eq!(blamed(&explained), blamed(&refused), "admitted {order:?}");
    }
}

/// A refused proposal explained on the state it was refused on lists the
/// gates `explain` lists. The subject drawn between two of them is new, and
/// the refusal keeps the one it was decided with.
#[tokio::test]
async fn a_refused_proposal_lists_every_failing_gate_as_explain_does() {
    const SEVERAL: &str = r#"
program several_gates_fail

predicate Limit(part: Subject, most: Decimal)
predicate Ticket(ticket: Subject, part: Subject)

transformation limit(part, most):
    admit Limit(part, most)

transformation order(part, qty: Decimal):
    let first = new Subject()
    require qty_small: Ticket(first, part) or qty < 5
    let second = new Subject()
    require ticketed: Ticket(second, part)
    bind Limit(part, most)
    require within_limit: qty <= most
    admit Ticket(first, part)
"#;
    let pool = test_pool().await;
    reset_db(&pool).await;
    let pg = common::pg_program(parse_program(SEVERAL).unwrap());
    let limit = act("limit", vec![subj("p"), dec(7)]);
    let limited = propose_all_against_pg(&pool, &pg, &[limit]).await.unwrap();
    assert!(matches!(limited, PgAtomicOutcome::Committed { .. }));
    let ordering = Transition {
        transformation_name: "order".into(),
        args: vec![subj("p"), dec(9)],
        actor: Subject::from("alex"),
        decided_at: None,
    };
    let order = Proposal::gateway(&ordering);

    let explained = explain(&pool, &pg, std::slice::from_ref(&order))
        .await
        .remove(0);
    let ((decided_with, ..), refused) = refused(&pool, &pg, &order).await;

    let gate_of = |explanation: &Explanation| match &explanation.verdict {
        Verdict::Rejected(Rejection::Gate(gate)) => gate.clone(),
        other => panic!("a gate refuses: {other:?}"),
    };
    let (asked, told) = (gate_of(&explained), gate_of(&refused));
    let rules = |gate: &GateRejection| -> Vec<Option<String>> {
        gate.also_refused.iter().map(|g| g.rule.clone()).collect()
    };
    let expected = ["ticketed", "within_limit"].map(|rule| Some(rule.to_string()));
    assert_eq!(rules(&asked), expected);
    assert_eq!(rules(&told), expected);
    assert!(!told.also_refused_cut && !asked.also_refused_cut);

    let drawn = |witness: &[WitnessBinding], name: &str| {
        let bound = witness.iter().find(|w| w.var.as_str() == name);
        bound
            .map(|w| w.value.clone())
            .expect("the subject is named")
    };
    assert_eq!(told.witness, decided_with);
    let ticketed = &told.also_refused[0].witness;
    assert_eq!(drawn(ticketed, "first"), drawn(&decided_with, "first"));
    assert_ne!(drawn(ticketed, "second"), drawn(ticketed, "first"));

    let unasked = propose_against_pg(&pool, &pg, &order).await.unwrap();
    let PgProposalOutcome::Rejected { explanation, .. } = unasked else {
        panic!("the act is refused");
    };
    assert_eq!(explanation, None);
}

/// A batch asked to explain itself decides and records as one not asked.
/// Its explanation is of the act that refused, on what the act before it
/// staged, with the instant and the subject it was refused with.
#[tokio::test]
async fn a_refused_batch_explains_the_act_that_refused() {
    const DELIVERIES: &str = r#"
program deliveries_and_trades

predicate Delivery(delivery: Subject)
predicate Trade(trade: Subject, delivery: Subject)
predicate Signed(trade: Subject)
predicate Priced(delivery: Subject)

transformation declare(delivery):
    admit Delivery(delivery)

transformation sell(delivery, before: Timestamp):
    let trade = new Subject()
    require declared: Delivery(delivery)
    require in_time: decided_at strictly_before before
    require signed: Signed(trade)
    require priced: Priced(delivery)
    admit Trade(trade, delivery)
"#;
    let pool = test_pool().await;
    reset_db(&pool).await;
    let pg = common::pg_program(parse_program(DELIVERIES).unwrap());
    let sell = || {
        let long_ago = EvalValue::Timestamp("2020-01-01T00:00:00Z".parse().unwrap());
        act("sell", vec![subj("monday"), long_ago])
    };
    let acts = [act("declare", vec![subj("monday")]), sell(), sell()];
    let logged = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM morpholog.rejections")
            .fetch_one(&pool)
            .await
            .unwrap()
    };

    let plain = propose_all_against_pg(&pool, &pg, &acts).await.unwrap();
    assert_eq!(logged().await, 1);
    let asked = propose_all_against_pg_explaining(&pool, &pg, &acts)
        .await
        .unwrap();
    assert_eq!(logged().await, 2);
    let claims: i64 = sqlx::query_scalar("SELECT count(*) FROM morpholog.claims")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(claims, 0);

    let mut without = serde_json::to_value(&asked).unwrap();
    let explained = without.as_object_mut().unwrap().remove("explanation");
    assert!(explained.is_some());
    let text = |v: &serde_json::Value| {
        let mut v = v.clone();
        v["compared"]["left"]["value"] = "then".into();
        normalize_uuids(&v.to_string())
    };
    assert_eq!(text(&serde_json::to_value(&plain).unwrap()), text(&without));

    let PgAtomicOutcome::Rejected {
        act,
        witness,
        explanation,
        ..
    } = asked
    else {
        panic!("the sale is refused");
    };
    let explanation = explanation.unwrap();
    assert_eq!(act, 2);
    let Verdict::Rejected(Rejection::Gate(gate)) = &explanation.verdict else {
        panic!("a gate refuses: {explanation:?}");
    };
    assert_eq!(gate.rule.as_deref(), Some("in_time"));
    assert_eq!(gate.witness, witness, "the refused run's own draw");
    let also: Vec<_> = gate
        .also_refused
        .iter()
        .map(|g| g.rule.as_deref())
        .collect();
    assert_eq!(also, [Some("signed"), Some("priced")], "it was declared");
    let decided_at = explanation.transition.decided_at.unwrap();
    assert_eq!(
        gate.compared.as_ref().unwrap().left,
        EvalValue::Timestamp(decided_at)
    );
    let trade = |witness: &[WitnessBinding]| {
        let bound = witness.iter().find(|w| w.var.as_str() == "trade");
        bound.expect("the trade is named").value.clone()
    };
    assert_eq!(trade(&gate.also_refused[0].witness), trade(&witness));
}

/// A broken rule and a repeated intent, each in the second act of a batch:
/// explained in the same words whether the database or the kernel checks
/// the rules.
#[tokio::test]
async fn a_batch_s_refusal_is_explained_alike_on_both_routes() {
    const TILL: &str = r#"
program till

predicate Paid(sale: Subject, amount: Decimal)

intent Receipt(sale: Subject)

invariant nothing_paid_below_zero:
    Paid(_, amount) implies amount >= 0

transformation pay(sale, amount):
    admit Paid(sale, amount)

transformation send(first, second):
    emit Receipt(first)
    emit Receipt(second)
"#;
    let pool = test_pool().await;
    let compiled = common::pg_program(parse_program(TILL).unwrap());
    let prepared = PreparedProgram::new(parse_program(TILL).unwrap()).unwrap();
    let interpreted = PgProgram::interpreted(prepared);
    let pay = |sale, amount| act("pay", vec![subj(sale), dec(amount)]);
    let below_zero = [pay("one", 5), pay("two", -1)];
    let repeated = [pay("one", 5), act("send", vec![subj("two"), subj("two")])];
    for (acts, named) in [
        (&below_zero, "nothing_paid_below_zero"),
        (&repeated, "Receipt"),
    ] {
        let mut told = Vec::new();
        for pg in [&compiled, &interpreted] {
            reset_db(&pool).await;
            let explained = agree(&pool, pg, acts).await;
            assert_eq!(explained.len(), 2, "the second act is refused");
            told.push(apart_from_its_run(&explained[1]));
        }
        assert!(told[0].contains(named), "{}", told[0]);
        assert_eq!(told[0], told[1]);
    }
}

/// A rule's failing part is named with what matched before it, whichever
/// way the act is asked about: `ann` is a member, so what is missing is a
/// sponsor for `ann`. The rows the act is decided on hold no member.
#[tokio::test]
async fn a_refusal_names_what_matched_before_the_rule_failed() {
    const SPONSORED: &str = r#"
program sponsored

predicate Member(m: Subject)
predicate Sponsor(day: Subject, m: Subject)
predicate Opened(day: Subject)

transformation join(m):
    admit Member(m)

transformation open(day):
    require sponsored: Member(m) and Sponsor(day, m)
    admit Opened(day)
"#;
    let pool = test_pool().await;
    let pg = common::pg_program(parse_program(SPONSORED).unwrap());
    let opening = Transition {
        transformation_name: "open".into(),
        args: vec![subj("monday")],
        actor: Subject::from("alex"),
        decided_at: None,
    };
    let open = Proposal::gateway(&opening);
    let join = |m: &str| act("join", vec![subj(m)]);
    let names = |explanation: &Explanation, member: &str| {
        let Verdict::Rejected(Rejection::Gate(gate)) = &explanation.verdict else {
            panic!("the gate refuses: {explanation:?}");
        };
        let missing: Vec<&str> = gate
            .directly_missing_claims
            .iter()
            .map(|claim| claim.rendered.as_str())
            .collect();
        assert_eq!(missing, [format!("Sponsor(monday, {member})")]);
    };

    // Joined in the same decision: the member is one the acts before it
    // admitted, and the first of them is named, not the first by digest.
    for joined in [["ann", "bob"], ["bob", "ann"]] {
        reset_db(&pool).await;
        let acts = [join(joined[0]), join(joined[1]), open.clone()];
        let explained = agree(&pool, &pg, &acts).await;
        names(&explained[2], joined[0]);
    }

    reset_db(&pool).await;
    let joined = propose_all_against_pg(&pool, &pg, &[join("ann")])
        .await
        .unwrap();
    assert!(matches!(joined, PgAtomicOutcome::Committed { .. }));
    let explained = agree(&pool, &pg, std::slice::from_ref(&open)).await;
    names(&explained[0], "ann");

    let PgProposalOutcome::Rejected { witness, .. } =
        propose_against_pg(&pool, &pg, &open).await.unwrap()
    else {
        panic!("the gate refuses");
    };
    assert_eq!(witness, blamed(&explained[0]).0);
    // Every refusal above is recorded with the member in its witness.
    let recorded: (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE witness::text LIKE '%ann%')
         FROM morpholog.rejections",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(recorded, (3, 3));
}

const APART: &str = r#"
program an_act_apart_from_the_rule
predicate Held(x: Subject)
predicate Backing(x: Subject, by: Subject)
predicate Share(x: Subject, n: Decimal)
predicate Aside(x: Subject)
define backed(x):
    Backing(x, by)
invariant held_is_backed:
    Held(x) implies backed(x)
invariant a_share_divides:
    Share(x, n) implies 10 / n >= 1
transformation aside(x):
    admit Aside(x)
transformation drop_backing(x, by):
    retract Backing(x, by)
transformation share(x, n):
    admit Share(x, n)
"#;

/// A batch loads once for every act. The first act cannot touch the rule
/// and a later one reaches it by a retraction alone, through the condition
/// the rule names, so the batch must hold the rule's claims for the later
/// act. The interpreter checks every rule here, and each answer is the
/// kernel's over the whole record: the rule, its witness, or its error.
#[tokio::test]
async fn a_later_act_finds_the_rule_the_first_act_could_not_touch() {
    let program = parse_program(APART).unwrap();
    let prepared = || morpholog_core::PreparedProgram::new(program.clone()).unwrap();
    let pg = PgProgram::interpreted(prepared());
    let claim = |predicate: &str, args: &[EvalValue]| ClaimInstance {
        predicate: predicate.into(),
        args: args.to_vec(),
    };
    let held = [
        claim("Held", &[subj("a")]),
        claim("Held", &[subj("b")]),
        claim("Backing", &[subj("a"), subj("p")]),
        claim("Backing", &[subj("b"), subj("q")]),
    ];
    let pool = test_pool().await;
    reset_db(&pool).await;
    seed_claims(&pool, &held).await;

    let transition = |name: &str, args: Vec<EvalValue>| Transition {
        transformation_name: name.into(),
        args,
        actor: Subject::from("alex"),
        decided_at: None,
    };
    let aside = || act("aside", vec![subj("z")]);
    let drop_b = transition("drop_backing", vec![subj("b"), subj("q")]);
    let whole = prepared().explain(
        &drop_b,
        &State::from_claims(held.to_vec()),
        &mut morpholog_test_support::differential::same_subjects(),
    );
    assert_eq!(refused_by(&whole).as_deref(), Some("held_is_backed"));

    let explained = explain(&pool, &pg, &[aside(), Proposal::gateway(&drop_b)]).await;
    assert_eq!(explained.len(), 2);
    assert_eq!(refused_by(&explained[0]), None);
    assert_eq!(explained[1].verdict, whole.verdict);

    let outcome = propose_all_against_pg(&pool, &pg, &[aside(), Proposal::gateway(&drop_b)])
        .await
        .unwrap();
    let PgAtomicOutcome::Rejected {
        act: row,
        rule,
        witness,
        ..
    } = outcome
    else {
        panic!("the retraction leaves `b` held and unbacked: {outcome:?}");
    };
    assert_eq!((row, rule.as_deref()), (2, Some("held_is_backed")));
    assert_eq!(witness, [WitnessBinding::new("x".into(), subj("b"))]);

    let nothing_to_divide = transition("share", vec![subj("a"), dec(0)]);
    let raised = propose_all_against_pg(
        &pool,
        &pg,
        &[aside(), Proposal::gateway(&nothing_to_divide)],
    )
    .await;
    let whole = prepared().propose(
        &nothing_to_divide,
        &State::from_claims(held.to_vec()),
        &mut morpholog_test_support::differential::same_subjects(),
    );
    match (raised, whole) {
        (Err(PgError::Kernel(raised)), Err(whole)) => assert_eq!(raised, whole),
        other => panic!("both divide by zero: {other:?}"),
    }
}
