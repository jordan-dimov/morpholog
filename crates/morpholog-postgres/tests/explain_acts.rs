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
    Compared, EvalValue, Explanation, Program, Rejection, Subject, Transition, Verdict,
    WitnessBinding,
};
use morpholog_postgres::{
    PgAtomicOutcome, PgError, PgPool, PgProgram, Proposal, explain_acts_against_pg,
    propose_all_against_pg,
};
use morpholog_surface::parse_program;
use morpholog_test_support::{dec, subj};

mod common;
use common::{reset_db, test_pool};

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
/// values, or both admit every act.
async fn agree(pool: &PgPool, pg: &PgProgram, acts: &[Proposal]) -> Vec<Explanation> {
    let explained = explain(pool, pg, acts).await;
    match propose_all_against_pg(pool, pg, acts).await.unwrap() {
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
            ..
        } => {
            assert_eq!(explained.len() as u64, act, "{explained:?}");
            let (last, earlier) = explained.split_last().unwrap();
            assert!(earlier.iter().all(|e| refused_by(e).is_none()));
            assert_eq!(refused_by(last), rule, "{last:?}");
            assert_eq!(blamed(last), (witness, compared, compared_branches));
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
