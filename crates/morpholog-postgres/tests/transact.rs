//! Several proposals as one decision. Attacker capability: none - the
//! claims under test are the batch's own: every act or none, later acts
//! see earlier acts (state and actor policy alike), audit order is act
//! order, and intents reach the outbox only on commit.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::{EvalValue, PreparedProgram, Program, Subject, Transition};
use morpholog_postgres::{
    PgAtomicOutcome, PgError, PgPool, PgProgram, PgProposalOutcome, Proposal, propose_against_pg,
    propose_all_against_pg,
};
use morpholog_surface::parse_program;
use morpholog_test_support::{date, dec, dec_str, subj};
use uuid::Uuid;

mod common;
use common::{reset_db, test_pool};

const FIXTURE: &str = r#"
program transact_fixture

predicate Account(id: Subject)
predicate Balance(account: Subject, figure: Decimal)
    unique by (account)
predicate ActorAssertionRestricted(actor: Subject)
predicate ActorAssertionAuthority(actor: Subject, login_role: Subject)

intent Posted(account: Subject)

transformation open(id):
    admit Account(id)

transformation post(account, figure):
    require Account(account)
    admit Balance(account, figure)
    emit Posted(account)

transformation arm(person, login_role):
    admit ActorAssertionRestricted(person)
    admit ActorAssertionAuthority(person, login_role)

transformation revoke(person, login_role):
    retract ActorAssertionAuthority(person, login_role)

transformation revoke_if(person, login_role, now: Decimal):
    if now = 1:
        retract ActorAssertionAuthority(person, login_role)
"#;

fn fixture() -> Program {
    let p = parse_program(FIXTURE).expect("parses");
    p.validate().expect("validates");
    p
}

fn act(transformation: &str, actor: &str, args: Vec<EvalValue>) -> Proposal {
    Proposal::gateway(&Transition {
        transformation_name: transformation.into(),
        args,
        actor: Subject::from(actor),
        decided_at: None,
    })
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn a_refused_act_leaves_nothing_of_the_batch_written() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let pg = common::pg_program(fixture());

    let outcome = propose_all_against_pg(
        &pool,
        &pg,
        &[
            act("open", "teller", vec![subj("a1")]),
            act("post", "teller", vec![subj("ghost"), dec(5)]),
        ],
    )
    .await
    .unwrap();
    let PgAtomicOutcome::Rejected { act, reason, .. } = outcome else {
        panic!("the second act's gate fails");
    };
    assert_eq!(act, 2);
    assert!(reason.contains("require"), "{reason}");

    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.claims").await,
        0
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.audit").await,
        0
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.outbox").await,
        0
    );
    let recorded: Vec<String> =
        sqlx::query_scalar("SELECT transformation_name FROM morpholog.rejections")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, vec!["post"], "the refusing act alone is logged");
}

#[tokio::test]
async fn later_acts_see_earlier_acts_and_the_audit_keeps_act_order() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let pg = common::pg_program(fixture());

    let outcome = propose_all_against_pg(
        &pool,
        &pg,
        &[
            act("open", "teller", vec![subj("a1")]),
            act("post", "teller", vec![subj("a1"), dec(100)]),
            act("open", "teller", vec![subj("a2")]),
        ],
    )
    .await
    .unwrap();
    let PgAtomicOutcome::Committed { acts } = outcome else {
        panic!("every act admitted");
    };
    assert_eq!(
        acts.iter().map(|a| a.row).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(acts[1].emitted_intents.len(), 1, "the intent rides its act");
    let ids: Vec<Uuid> = acts.iter().map(|a| a.transition_id).collect();
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "ids increase in act order: {ids:?}"
    );

    // The batch draws one order and its acts take ordinals in act order,
    // which is the canonical replay order.
    let replayed: Vec<(Uuid, i64, i32)> = sqlx::query_as(
        "SELECT transition_id, audit_order, act_ordinal FROM morpholog.audit
         ORDER BY audit_order, act_ordinal, committed_at, transition_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        replayed.iter().map(|r| r.0).collect::<Vec<_>>(),
        ids,
        "audit replay order is act order"
    );
    assert!(
        replayed.iter().all(|r| r.1 == replayed[0].1),
        "one order for the batch: {replayed:?}"
    );
    assert_eq!(
        replayed.iter().map(|r| r.2).collect::<Vec<_>>(),
        (0..ids.len() as i32).collect::<Vec<_>>(),
        "ordinals in act order"
    );
    let stamps: i64 = count(
        &pool,
        "SELECT count(DISTINCT committed_at) FROM morpholog.audit",
    )
    .await;
    assert_eq!(stamps, 1, "one transaction, one committed_at");

    // So the last act's id is the record just after the whole decision.
    let after = morpholog_postgres::reconstruct_state_at(&pool, *ids.last().unwrap())
        .await
        .unwrap();
    assert_eq!(
        after.claims().len(),
        3,
        "every act's claims, as of the last id"
    );

    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.claims").await,
        3
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.outbox").await,
        1,
        "the intent reached the outbox with the commit"
    );
}

#[tokio::test]
async fn a_refusal_from_the_staged_prefix_names_the_act_and_carries_its_witness() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let pg = common::pg_program(fixture());

    // Act 3 collides with a balance only act 2 staged, and the witness
    // describes that staged state.
    let outcome = propose_all_against_pg(
        &pool,
        &pg,
        &[
            act("open", "teller", vec![subj("a1")]),
            act("post", "teller", vec![subj("a1"), dec(1)]),
            act("post", "teller", vec![subj("a1"), dec(2)]),
        ],
    )
    .await
    .unwrap();
    let PgAtomicOutcome::Rejected {
        act, rule, witness, ..
    } = outcome
    else {
        panic!("the third act is refused");
    };
    assert_eq!(act, 3);
    assert_eq!(rule.as_deref(), Some("balance_unique_by_account"));
    assert!(!witness.is_empty(), "the witness names the staged balance");
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.claims").await,
        0
    );
}

#[tokio::test]
async fn later_authorisation_reads_the_policy_as_earlier_acts_left_it() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let pg = common::pg_program(fixture());
    let login_role: String = sqlx::query_scalar("SELECT session_user")
        .fetch_one(&pool)
        .await
        .unwrap();

    // B is armed and authorised for this connection's role.
    let armed = propose_against_pg(
        &pool,
        &pg,
        &act("arm", "bootstrap", vec![subj("b"), subj(&login_role)]),
    )
    .await
    .unwrap();
    assert!(matches!(armed, PgProposalOutcome::Committed { .. }));
    assert!(matches!(
        propose_against_pg(&pool, &pg, &act("open", "b", vec![subj("x0")]))
            .await
            .unwrap(),
        PgProposalOutcome::Committed { .. }
    ));

    // Act 1 revokes B; act 2 acts as B against that staged revocation.
    let err = propose_all_against_pg(
        &pool,
        &pg,
        &[
            act("revoke", "bootstrap", vec![subj("b"), subj(&login_role)]),
            act("open", "b", vec![subj("x1")]),
        ],
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, PgError::ActorAssertionUnauthorised { .. }),
        "{err}"
    );
    // The revocation rolled back with the rest.
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM morpholog.claims WHERE predicate_name = 'ActorAssertionAuthority'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM morpholog.claims WHERE predicate_name = 'Account'"
        )
        .await,
        1,
        "x1 was never admitted"
    );
}

/// B is restricted and granted to this connection's role, D restricted
/// with no grant, C never restricted. The connection's role.
async fn three_actors(pool: &PgPool, pg: &PgProgram) -> String {
    let login_role: String = sqlx::query_scalar("SELECT session_user")
        .fetch_one(pool)
        .await
        .unwrap();
    for proposal in [
        act("arm", "bootstrap", vec![subj("b"), subj(&login_role)]),
        act("arm", "bootstrap", vec![subj("d"), subj(&login_role)]),
        act("revoke", "bootstrap", vec![subj("d"), subj(&login_role)]),
    ] {
        let outcome = propose_against_pg(pool, pg, &proposal).await.unwrap();
        assert!(matches!(outcome, PgProposalOutcome::Committed { .. }));
    }
    login_role
}

/// With no act able to change the policy, each actor is still judged at
/// its first act, in act order: an actor with no grant is refused where
/// it first appears, and a refusal before that is the batch's answer.
#[tokio::test]
async fn each_actor_is_authorised_at_its_first_act_in_act_order() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let pg = common::pg_program(fixture());
    three_actors(&pool, &pg).await;

    let outcome = propose_all_against_pg(
        &pool,
        &pg,
        &[
            act("open", "b", vec![subj("x1")]),
            act("open", "c", vec![subj("x2")]),
            act("open", "b", vec![subj("x3")]),
            act("open", "c", vec![subj("x4")]),
        ],
    )
    .await
    .unwrap();
    let PgAtomicOutcome::Committed { acts } = outcome else {
        panic!("b and c may both act");
    };
    let actors: Vec<&str> = acts.iter().map(|a| a.actor.as_str()).collect();
    assert_eq!(actors, ["b", "c", "b", "c"]);

    let err = propose_all_against_pg(
        &pool,
        &pg,
        &[
            act("open", "b", vec![subj("y1")]),
            act("open", "c", vec![subj("y2")]),
            act("open", "d", vec![subj("y3")]),
            act("open", "b", vec![subj("y4")]),
        ],
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, PgError::ActorAssertionUnauthorised { actor, .. } if actor.as_str() == "d"),
        "{err}"
    );

    let outcome = propose_all_against_pg(
        &pool,
        &pg,
        &[
            act("open", "b", vec![subj("z1")]),
            act("post", "b", vec![subj("ghost"), dec(5)]),
            act("open", "d", vec![subj("z3")]),
        ],
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, PgAtomicOutcome::Rejected { act: 2, .. }),
        "the gate at act 2 answers before d's first act: {outcome:?}"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM morpholog.claims WHERE predicate_name = 'Account'"
        )
        .await,
        4,
        "only the committed batch wrote"
    );
}

/// A revocation in a branch counts as a policy write whether or not the
/// branch is taken, so B's later act is judged again: refused when the
/// branch revoked its grant, admitted when it did not.
#[tokio::test]
async fn a_revocation_inside_an_if_reaches_the_actor_s_later_act() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let pg = common::pg_program(fixture());
    let login_role = three_actors(&pool, &pg).await;

    let batch = |now: i64| {
        [
            act("open", "b", vec![subj(&format!("x{now}a"))]),
            act(
                "revoke_if",
                "bootstrap",
                vec![subj("b"), subj(&login_role), dec(now)],
            ),
            act("open", "b", vec![subj(&format!("x{now}b"))]),
        ]
    };
    let err = propose_all_against_pg(&pool, &pg, &batch(1))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, PgError::ActorAssertionUnauthorised { actor, .. } if actor.as_str() == "b"),
        "{err}"
    );
    let outcome = propose_all_against_pg(&pool, &pg, &batch(0)).await.unwrap();
    assert!(
        matches!(outcome, PgAtomicOutcome::Committed { ref acts } if acts.len() == 3),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn an_empty_or_unknown_batch_is_refused_before_a_transaction_opens() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let pg = common::pg_program(fixture());
    let err = propose_all_against_pg(&pool, &pg, &[]).await.unwrap_err();
    assert!(matches!(err, PgError::InvalidState(_)), "{err}");
    let err = propose_all_against_pg(
        &pool,
        &pg,
        &[
            act("open", "teller", vec![subj("a1")]),
            act("no_such_act", "teller", vec![]),
        ],
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, PgError::UnknownTransformation { .. }),
        "{err}"
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.claims").await,
        0
    );
}

const OVERFLOW: &str = r"
program error_order

predicate Enabled(flag: Subject)
predicate Terms(x: Subject, q: Decimal)

invariant scaled_is_positive:
    Enabled(_) and Terms(_, q) implies round(q, q - 79228162514264337593543950335 - 1) > 0

transformation hold(x1, q1, x2, q2):
    admit Terms(x1, q1)
    admit Terms(x2, q2)

transformation enable(flag):
    admit Enabled(flag)

transformation enable_and_hold(flag, x1, q1, x2, q2):
    admit Enabled(flag)
    admit Terms(x1, q1)
    admit Terms(x2, q2)
";

/// The kernel error a proposal or batch raises on one route.
async fn kernel_error(
    pool: &PgPool,
    pg: &PgProgram,
    proposals: &[Proposal],
) -> morpholog_core::EvalError {
    reset_db(pool).await;
    let err = match proposals {
        [one] => propose_against_pg(pool, pg, one).await.map(|_| ()),
        many => propose_all_against_pg(pool, pg, many).await.map(|_| ()),
    };
    match err {
        Err(PgError::Kernel(e)) => e,
        other => panic!("a quantum is not positive: {other:?}"),
    }
}

/// Two roundings meet a quantum that is not positive, each a different
/// one, and the kernel names the first it meets, in
/// statement order and, across a batch, in act order. The compiled
/// checks meet the transaction's rows in that order only if each act
/// hands them its own admissions and every earlier act's. Each case runs
/// both ways round, so one of them disagrees with any other order.
#[tokio::test]
async fn the_compiled_checks_meet_the_kernels_first_error() {
    let pool = test_pool().await;
    let program = || PreparedProgram::new(parse_program(OVERFLOW).expect("parses")).unwrap();
    let interpreted = PgProgram::interpreted(program());
    let compiled = PgProgram::new(program());
    let (big, bigger) = (
        dec_str("79228162514264337593543950334"),
        dec_str("79228162514264337593543950335"),
    );
    for (q1, q2) in [(big.clone(), bigger.clone()), (bigger, big)] {
        let held = vec![subj("x1"), q1.clone(), subj("x2"), q2.clone()];
        let single = [act(
            "enable_and_hold",
            "teller",
            [vec![subj("f")], held.clone()].concat(),
        )];
        let batch = [
            act("hold", "teller", held),
            act("enable", "teller", vec![subj("f")]),
        ];
        for proposals in [&single[..], &batch[..]] {
            let expected = kernel_error(&pool, &interpreted, proposals).await;
            let got = kernel_error(&pool, &compiled, proposals).await;
            assert_eq!(got, expected, "{} act(s), q1 = {q1:?}", proposals.len());
        }
    }
}

/// More keys than a flat union of their selects can carry: PostgreSQL's
/// default stack gives out at about 7,500.
const MANY_ACTS: usize = 10_000;

const SEATS: &str = "program seats
predicate Seat(hall: Subject, place: Subject)
intent Taken(place: Subject)
transformation take(hall, place):
    require seat_is_free: not Seat(hall, place)
    admit Seat(hall, place)
    emit Taken(place)
";

/// One act for each seat, each reading by two values at once, so no two
/// reads can share a key.
fn every_seat() -> Vec<Proposal> {
    (0..MANY_ACTS)
        .map(|i| {
            let (hall, place) = (format!("h{}", i / 100), format!("p{i}"));
            act("take", "you", vec![subj(&hall), subj(&place)])
        })
        .collect()
}

/// The rows of claims, audit and outbox.
async fn rows_kept(pool: &PgPool) -> [i64; 3] {
    [
        count(pool, "SELECT count(*) FROM morpholog.claims").await,
        count(pool, "SELECT count(*) FROM morpholog.audit").await,
        count(pool, "SELECT count(*) FROM morpholog.outbox").await,
    ]
}

/// The batch loads, and every act commits.
#[tokio::test]
async fn a_batch_of_ten_thousand_acts_commits() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let program = common::pg_program(parse_program(SEATS).unwrap());
    let outcome = propose_all_against_pg(&pool, &program, &every_seat())
        .await
        .unwrap();
    let PgAtomicOutcome::Committed { acts } = outcome else {
        panic!("every seat is free: {outcome:?}");
    };
    assert_eq!(acts.len(), MANY_ACTS);
    assert_eq!(
        rows_kept(&pool).await,
        [i64::try_from(MANY_ACTS).unwrap(); 3]
    );
}

/// The last seat is taken already, a claim only the load's last statement
/// finds. The last act is refused for it, and nothing of the 9,999 before
/// it is kept.
#[tokio::test]
async fn a_batch_of_ten_thousand_acts_is_refused_by_its_last() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let program = common::pg_program(parse_program(SEATS).unwrap());
    let acts = every_seat();
    let taken = propose_all_against_pg(&pool, &program, &acts[MANY_ACTS - 1..])
        .await
        .unwrap();
    assert!(
        matches!(taken, PgAtomicOutcome::Committed { .. }),
        "{taken:?}"
    );
    let outcome = propose_all_against_pg(&pool, &program, &acts)
        .await
        .unwrap();
    let PgAtomicOutcome::Rejected { act, rule, .. } = outcome else {
        panic!("the last seat is taken: {outcome:?}");
    };
    assert_eq!(usize::try_from(act).unwrap(), MANY_ACTS);
    assert_eq!(rule.as_deref(), Some("seat_is_free"));
    assert_eq!(rows_kept(&pool).await, [1; 3], "only the seat taken before");
}

/// The first act is refused, so the load is the only work there is: the
/// answer is the closed month's, not the size of the batch.
#[tokio::test]
async fn a_batch_of_ten_thousand_acts_is_refused_by_its_first() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let program = common::pg_program(morpholog_examples::double_entry_ledger::program());
    let close = act("close_period", "you", vec![date("2026-04-01")]);
    let closed = propose_all_against_pg(&pool, &program, &[close])
        .await
        .unwrap();
    assert!(
        matches!(closed, PgAtomicOutcome::Committed { .. }),
        "{closed:?}"
    );
    let acts: Vec<Proposal> = (0..MANY_ACTS)
        .map(|i| {
            let entry = subj(&format!("e{i}"));
            let (cash, revenue) = (subj("cash"), subj("revenue"));
            let args = vec![entry, date("2026-04-15"), cash, revenue, dec(100)];
            act("post_simple_entry", "you", args)
        })
        .collect();
    let outcome = propose_all_against_pg(&pool, &program, &acts)
        .await
        .unwrap();
    let PgAtomicOutcome::Rejected { act, rule, .. } = outcome else {
        panic!("April is closed: {outcome:?}");
    };
    assert_eq!((act, rule.as_deref()), (1, Some("period_is_open")));
    assert_eq!(
        count(&pool, "SELECT count(*) FROM morpholog.audit").await,
        1,
        "only the close"
    );
}
