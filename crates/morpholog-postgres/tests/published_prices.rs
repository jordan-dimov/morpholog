//! Example 28 against PostgreSQL: a document of many rows is one act.
//!
//! The risk is a list taken in part: some rows kept and others not, a
//! refusal that leaves an entry in the log, a log that cannot say what
//! was sent, or two documents about one day that interleave. The sender
//! modelled is a lawful publisher whose document has a bad row in it, or
//! who sends while somebody else is sending.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use std::{collections::BTreeSet, time::Duration};

use common::{
    attested, coll, date, dec, dec_str, expect_committed, refused_by, reset_db, subj, test_pool,
};
use jiff::{SignedDuration, Timestamp};
use jiff_sqlx::ToSqlx;
use morpholog_core::{ClaimInstance, EvalValue, PreparedProgram, Transformation};
use morpholog_examples::published_prices::{appoint, correct, declare_day, program, publish};
use morpholog_postgres::{
    OutboxRow, OutboxUpdate, PgAtomicOutcome, PgError, PgPool, PgProgram, PgProposalOutcome,
    VerifyOutcome, claim_pending_outbox_row, list_audit_rows, list_claims, mark_outbox_delivered,
    mark_outbox_transient_attempt, propose_against_pg, propose_all_against_pg,
    reconstruct_state_at, rehearse_candidate, verify_replay,
};
use morpholog_test_support::{qty, test_transition};

const DAY: &str = "2026-10-25";
const FIRST: [(i64, &str); 4] = [(1, "60"), (2, "55"), (3, "58"), (4, "90")];

fn routes() -> [(&'static str, PgProgram); 2] {
    let prepared = || PreparedProgram::new(program()).unwrap();
    [
        ("compiled", PgProgram::new(prepared())),
        ("interpreted", PgProgram::interpreted(prepared())),
    ]
}

fn document(name: &str, prices: &[(i64, &str)]) -> Vec<EvalValue> {
    let rows = prices
        .iter()
        .map(|(slot, price)| coll(vec![dec(*slot), qty(price, "GBP")]))
        .collect();
    vec![subj(name), date(DAY), coll(rows)]
}

async fn propose(
    pool: &PgPool,
    pg: &PgProgram,
    act: &Transformation,
    args: Vec<EvalValue>,
) -> Result<PgProposalOutcome, PgError> {
    propose_against_pg(pool, pg, &attested(&test_transition(act, args))).await
}

/// A publisher, and a day of four slots.
async fn declared(pool: &PgPool, pg: &PgProgram) {
    reset_db(pool).await;
    for (act, args) in [
        (appoint(), vec![subj("test_actor")]),
        (declare_day(), vec![date(DAY), dec(4)]),
    ] {
        expect_committed(propose(pool, pg, &act, args).await.unwrap());
    }
}

async fn published(pool: &PgPool, pg: &PgProgram) {
    declared(pool, pg).await;
    expect_committed(
        propose(pool, pg, &publish(), document("first", &FIRST))
            .await
            .unwrap(),
    );
}

async fn record(pool: &PgPool) -> BTreeSet<String> {
    as_set(&list_claims(pool).await.unwrap())
}

fn as_set<'c>(claims: impl IntoIterator<Item = &'c ClaimInstance>) -> BTreeSet<String> {
    claims.into_iter().map(|c| format!("{c:?}")).collect()
}

async fn intents(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM morpholog.outbox")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// What the reply says of an act that committed: the claims it admitted,
/// and how many of them the record did not hold before.
fn counted(outcome: PgProposalOutcome) -> (usize, usize) {
    match outcome {
        PgProposalOutcome::Committed {
            asserted_claims,
            new_claims,
            ..
        } => (asserted_claims.len(), new_claims),
        PgProposalOutcome::Rejected { reason, .. } => panic!("refused: {reason}"),
    }
}

#[tokio::test]
async fn a_bad_row_anywhere_leaves_nothing_of_the_document() {
    let pool = test_pool().await;
    for (route, pg) in routes() {
        published(&pool, &pg).await;
        let before = (
            record(&pool).await,
            intents(&pool).await,
            list_audit_rows(&pool).await.unwrap().len(),
        );
        for at in 0..3 {
            let mut rows = [(1, "61"), (2, "56"), (3, "59")];
            rows[at].0 = 9;
            let outcome = propose(&pool, &pg, &correct(), document("second", &rows))
                .await
                .unwrap();
            refused_by(&outcome, "slot_has_a_price");
            let PgProposalOutcome::Rejected { witness, .. } = outcome else {
                unreachable!()
            };
            let named: BTreeSet<usize> = witness.iter().filter_map(|b| b.index).collect();
            assert_eq!(named, BTreeSet::from([at]), "{route}");
            let after = (
                record(&pool).await,
                intents(&pool).await,
                list_audit_rows(&pool).await.unwrap().len(),
            );
            assert_eq!(after, before, "{route}: bad row {at}");
        }
    }
}

#[tokio::test]
async fn the_log_keeps_the_rows_as_they_were_sent_and_replays_to_the_record() {
    let pool = test_pool().await;
    for (route, pg) in routes() {
        declared(&pool, &pg).await;
        let sent = document("first", &[(3, "58"), (1, "60"), (4, "90"), (2, "55")]);
        let published_at =
            expect_committed(propose(&pool, &pg, &publish(), sent.clone()).await.unwrap());
        let then = record(&pool).await;
        let corrected_at = expect_committed(
            propose(&pool, &pg, &correct(), document("second", &[(2, "57")]))
                .await
                .unwrap(),
        );
        let log = list_audit_rows(&pool).await.unwrap();
        assert_eq!(log.len(), 4, "{route}: one entry for each act");
        let entry = log
            .iter()
            .find(|r| r.transition_id == published_at)
            .unwrap();
        assert_eq!(entry.arguments, sent, "{route}");
        for (at, held) in [(published_at, then), (corrected_at, record(&pool).await)] {
            let replayed = reconstruct_state_at(&pool, at).await.unwrap();
            assert_eq!(as_set(replayed.claims()), held, "{route}");
        }
        let rehearsed = rehearse_candidate(&pool, pg.prepared(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(rehearsed.totals.same, 4, "{route}: {rehearsed:?}");
    }
}

/// The count answers what a sender of a whole day asks: did this change
/// anything? It is not the number of admissions.
#[tokio::test]
async fn the_reply_counts_the_claims_that_are_new() {
    let pool = test_pool().await;
    for (route, pg) in routes() {
        declared(&pool, &pg).await;
        let outcome = propose(&pool, &pg, &publish(), document("first", &FIRST)).await;
        // The document, the day, and for each slot its price three times
        // over: as the document gave it, as a revision and as in force.
        assert_eq!(counted(outcome.unwrap()), (14, 14), "{route}");

        // The whole day again with one slot changed.
        let mut again = FIRST;
        again[2].1 = "61";
        let outcome = propose(&pool, &pg, &correct(), document("second", &again)).await;
        assert_eq!(counted(outcome.unwrap()), (7, 7), "{route}");
    }
}

/// What is in the reply's list and not new: a claim retracted and
/// admitted again, the same claim twice, and in a batch a claim an
/// earlier act of it admitted.
#[tokio::test]
async fn a_claim_put_back_or_given_twice_is_not_counted_again() {
    let pool = test_pool().await;
    let parsed = morpholog_surface::parse_program(
        "program counted\n\
         predicate Seen(run: Subject)\n\
         transformation note(runs: Collection(run: Subject)):\n    \
             for (run) in runs:\n        admit Seen(run)\n\
         transformation put_back(run):\n    \
             retract Seen(run)\n    admit Seen(run)\n",
    )
    .unwrap();
    let prepared = || PreparedProgram::new(parsed.clone()).unwrap();
    let [note, put_back] = [0, 1].map(|i| parsed.transformations[i].clone());
    let runs = |names: &[&str]| vec![coll(names.iter().map(|n| coll(vec![subj(n)])).collect())];
    for pg in [
        PgProgram::new(prepared()),
        PgProgram::interpreted(prepared()),
    ] {
        reset_db(&pool).await;
        let outcome = propose(&pool, &pg, &note, runs(&["a", "a"])).await;
        assert_eq!(counted(outcome.unwrap()).1, 1);
        let outcome = propose(&pool, &pg, &put_back, vec![subj("a")]).await;
        assert_eq!(counted(outcome.unwrap()), (1, 0));

        let acts = [runs(&["a", "b"]), runs(&["b", "c", "d"])]
            .map(|args| attested(&test_transition(&note, args)));
        let outcome = propose_all_against_pg(&pool, &pg, &acts).await.unwrap();
        let PgAtomicOutcome::Committed { acts } = outcome else {
            panic!("the batch stands: {outcome:?}");
        };
        let new: Vec<usize> = acts.iter().map(|act| act.new_claims).collect();
        assert_eq!(new, [1, 2]);
    }
}

/// `1` and `1.0` are one slot. A day with a slot missing is refused
/// however the slots it has are written, and a claim given twice in two
/// spellings is stored once, so the log still replays to the record.
#[tokio::test]
async fn two_spellings_of_one_figure_in_an_act_are_one_claim() {
    let pool = test_pool().await;
    let price = |slot| coll(vec![dec_str(slot), qty("60", "GBP")]);
    for (route, pg) in routes() {
        declared(&pool, &pg).await;
        let slots = ["1", "2", "3", "3.0"].map(price).to_vec();
        let short = vec![subj("first"), date(DAY), coll(slots)];
        let outcome = propose(&pool, &pg, &publish(), short).await.unwrap();
        refused_by(&outcome, "a_published_day_is_whole");

        let slots = ["1", "2", "3", "3.0", "4"].map(price).to_vec();
        let whole = vec![subj("first"), date(DAY), coll(slots)];
        let outcome = propose(&pool, &pg, &publish(), whole).await.unwrap();
        let (_, new) = counted(outcome);
        let held = record(&pool).await.len();
        // Three claims a slot, and the document and its day.
        assert_eq!((new, held), (14, 16), "{route}");
        let replayed = verify_replay(&pool, &mut |_| {}).await.unwrap();
        assert!(
            matches!(replayed, VerifyOutcome::Consistent { .. }),
            "{route}: {replayed:?}"
        );
    }
}

/// Delivery of an older correction fails and is retried after a newer one
/// got through. A receiver that keeps the highest revision ends on the
/// price in force; one that keeps the last message to arrive does not. The
/// second price is the lower, so the highest price is no answer either.
#[tokio::test]
async fn a_retried_message_cannot_undo_a_newer_price() {
    let pool = test_pool().await;
    let [(_, pg), _] = routes();
    published(&pool, &pg).await;
    for (name, price) in [("a", "62"), ("b", "61")] {
        let sent = document(name, &[(1, price)]);
        expect_committed(propose(&pool, &pg, &correct(), sent).await.unwrap());
    }

    let now = Timestamp::now();
    let retry = now + SignedDuration::from_hours(1);
    let claim = async |before| {
        claim_pending_outbox_row(&pool, "w", "PriceCorrected", Duration::from_mins(1), before)
            .await
            .unwrap()
            .expect("a message is due")
    };
    let failed = claim(now).await;
    let put_back = mark_outbox_transient_attempt(&pool, failed.intent_id, "w", retry).await;
    assert_eq!(put_back.unwrap(), OutboxUpdate::Applied);
    let mut arrived = Vec::new();
    for before in [now, retry] {
        let row = claim(before).await;
        let delivered = mark_outbox_delivered(&pool, row.intent_id, "w").await;
        assert_eq!(delivered.unwrap(), OutboxUpdate::Applied);
        arrived.push(row);
    }
    assert_eq!(
        arrived[1].intent_id, failed.intent_id,
        "the older came last"
    );

    // The receiver's statement is the one on the example's page. Both
    // messages are handled at once, and the older waits for the newer.
    let page = include_str!("../../../examples/28_published_prices/README.md");
    let keep_highest = page
        .split("```sql\n")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("the page shows the statement");
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS held;
         CREATE TABLE held (day date, slot numeric, revision numeric, price numeric,
                            PRIMARY KEY (day, slot))",
    )
    .execute(&pool)
    .await
    .unwrap();
    let receive = |row: &OutboxRow| {
        let [EvalValue::Date(day), slot, revision, price] = &row.arguments[..] else {
            panic!("day, slot, revision, price: {:?}", row.arguments);
        };
        let [slot, revision, price] = [slot, revision, price].map(|v| match v {
            EvalValue::Decimal(n) => *n,
            EvalValue::Quantity { amount, .. } => *amount,
            other => panic!("not a number: {other:?}"),
        });
        sqlx::query(keep_highest)
            .bind(day.to_sqlx())
            .bind(slot)
            .bind(revision)
            .bind(price)
    };
    let (newer, older) = (&arrived[0], &arrived[1]);
    let mut first = pool.begin().await.unwrap();
    receive(newer).execute(&mut *first).await.unwrap();
    let (second, ()) = tokio::join!(receive(older).execute(&pool), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        first.commit().await.unwrap();
    });
    second.unwrap();

    let agrees: bool = sqlx::query_scalar(
        "SELECT count(*) = 1 AND bool_and(h.revision = 3 AND h.price = 61) FROM held h",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::raw_sql("DROP TABLE held")
        .execute(&pool)
        .await
        .unwrap();
    assert!(agrees, "the older message was written over the newer");
    let in_force = [date(DAY), dec(1), dec(3), qty("61", "GBP")];
    let claims = list_claims(&pool).await.unwrap();
    assert!(
        claims
            .iter()
            .any(|c| c.predicate == "PriceInForce" && c.args == in_force)
    );
}

/// Two whole-day corrections at once. Whatever the overlap, the record
/// ends as one of the two orders would have left it, never as a mixture.
/// The documents give their slots in opposite orders, so the database
/// meets deadlocks here as well as conflicts.
#[tokio::test]
async fn two_documents_at_once_end_as_one_after_the_other() {
    let pool = test_pool().await;
    let [(_, pg), _] = routes();
    let up = document("up", &[(1, "61"), (2, "56"), (3, "59"), (4, "91")]);
    let down = document("down", &[(4, "89"), (3, "57"), (2, "54"), (1, "59")]);

    let mut orders = Vec::new();
    for order in [[&up, &down], [&down, &up]] {
        published(&pool, &pg).await;
        for sent in order {
            expect_committed(propose(&pool, &pg, &correct(), sent.clone()).await.unwrap());
        }
        orders.push(record(&pool).await);
    }
    assert_ne!(orders[0], orders[1], "the orders can be told apart");

    let send = async |sent: &Vec<EvalValue>| {
        for _ in 0..20 {
            match propose(&pool, &pg, &correct(), sent.clone()).await {
                Err(PgError::SerializationFailure | PgError::DeadlockDetected) => {}
                outcome => {
                    expect_committed(outcome.unwrap());
                    return;
                }
            }
        }
        panic!("still in conflict after twenty tries");
    };
    for round in 0..10 {
        published(&pool, &pg).await;
        tokio::join!(send(&up), send(&down));
        assert!(orders.contains(&record(&pool).await), "round {round}");
    }
}
