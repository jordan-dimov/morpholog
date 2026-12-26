//! What the record says about the state a decision read (#644). The log is
//! in the order of effects, and a proposal can commit after another it
//! never saw. Attacker capability: none. The defect modelled is a promise
//! the record cannot keep: that the rows before a commit are what its
//! decision read.
//!
//! What they are is an upper bound. A decision's snapshot is taken before
//! its place in the log, so every commit it saw is before it there; some
//! commits before it there it may not have seen. `DATABASE_URL`-gated.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;
use common::*;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use morpholog_core::{EvalValue, TraceEntry, Transition};
use morpholog_postgres::{
    PgError, PgPool, PgProgram, PgProposalOutcome, PgTracedOutcome, VerifyOutcome, list_claims_at,
    list_derived_at, propose_against_pg_with_trace, rehearse_candidate, verify_replay,
};
use morpholog_test_support::{coll, dec, subj, test_actor};
use uuid::Uuid;

/// `rest` reads how many venues are halted and does nothing with the
/// answer, so only its trace says what it read. `Middle` comes between the
/// other two in the claims table's key.
const EXCHANGE: &str = "program halts
predicate Halted(venue: Subject)
predicate Middle(n: Subject)
predicate Order(order: Subject, venue: Subject)
predicate OrderHalted(order: Subject, halts: Decimal)
intent VenueHalted(venue: Subject)
derived OrderHalted(order):
    over Order(order, _)
    value halts = sum(1 | Order(order, venue) and Halted(venue))
transformation space_out(ns):
    for n in ns:
        admit Middle(n)
transformation halt(venue):
    admit Halted(venue)
    emit VenueHalted(venue)
transformation rest(order, venue):
    let halts = sum(1 | Halted(venue))
    admit Order(order, venue)
transformation rest_counting(order, venue):
    let halts = sum(1 | Halted(_))
    admit Order(order, venue)
";

/// A fresh record, and a first act that puts enough claims between
/// `Halted` and `Order` for them to lie on different pages: PostgreSQL
/// notes what was read by the page, and would refuse the overlap.
async fn set_up() -> (PgPool, Arc<PgProgram>) {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let program = Arc::new(pg_program(
        morpholog_surface::parse_program(EXCHANGE).unwrap(),
    ));
    morpholog_postgres::provision_indexes(&pool, &[&program], false)
        .await
        .unwrap();
    let between = (0..5_000).map(|n| subj(&format!("n{n}"))).collect();
    commit(&pool, &program, "space_out", vec![coll(between)])
        .await
        .unwrap();
    run_sql(&pool, "ANALYZE morpholog.claims").await;
    (pool, program)
}

/// Commit one act over subjects.
async fn act(
    pool: &PgPool,
    program: &PgProgram,
    name: &str,
    args: &[&str],
) -> Result<(Uuid, Option<EvalValue>), PgError> {
    commit(pool, program, name, args.iter().map(|a| subj(a)).collect()).await
}

/// Commit one act: its transition, and the halts it read, if it reads them.
async fn commit(
    pool: &PgPool,
    program: &PgProgram,
    name: &str,
    args: Vec<EvalValue>,
) -> Result<(Uuid, Option<EvalValue>), PgError> {
    let proposal = attested(&Transition {
        transformation_name: name.into(),
        args,
        actor: test_actor(),
        decided_at: None,
    });
    match propose_against_pg_with_trace(pool, program, &proposal).await? {
        PgTracedOutcome::Outcome {
            outcome: PgProposalOutcome::Committed { transition_id, .. },
            trace,
        } => {
            let read = trace.into_iter().find_map(|entry| match entry {
                TraceEntry::Let { value, .. } => Some(value),
                _ => None,
            });
            Ok((transition_id, read))
        }
        other => panic!("{name} commits: {other:?}"),
    }
}

/// `halt` and then `rest`, one after the other.
async fn apart(pool: &PgPool, program: &Arc<PgProgram>) -> (Uuid, (Uuid, Option<EvalValue>)) {
    let (halt, _) = act(pool, program, "halt", &["lse"]).await.unwrap();
    (
        halt,
        act(pool, program, "rest", &["a", "lse"]).await.unwrap(),
    )
}

/// The same two where `halt` has taken its place in the log and not yet
/// committed when `rest` begins and commits. A lock on the outbox holds
/// `halt` there: its intent is the last thing it writes. PostgreSQL may
/// refuse one of them: where its statistics say the log is one page, the
/// outbox's foreign key reads the whole log, and so the other's row.
async fn overlapping(
    pool: &PgPool,
    program: &Arc<PgProgram>,
) -> Result<(Uuid, (Uuid, Option<EvalValue>)), PgError> {
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE morpholog.outbox IN SHARE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let halt = {
        let (pool, program) = (pool.clone(), program.clone());
        tokio::spawn(async move { act(&pool, &program, "halt", &["lse"]).await })
    };
    for waited in 0.. {
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l
              WHERE NOT l.granted AND l.relation = 'morpholog.outbox'::regclass",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if held > 0 {
            break;
        }
        assert!(waited < 400, "halt never reached the outbox");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let rest = act(pool, program, "rest", &["a", "lse"]).await;
    holder.rollback().await.unwrap();
    let halt = halt.await.unwrap();
    Ok((halt?.0, rest?))
}

/// Every column of the log, with each transition named by its place, and
/// of the two times only that `rest` began after `halt` took its place.
async fn record(pool: &PgPool, halt: Uuid, rest: Uuid) -> String {
    let (rows, rest_began_later): (serde_json::Value, bool) = sqlx::query_as(
        "SELECT (SELECT jsonb_agg(to_jsonb(a) - 'committed_at' - 'ordered_at'
                                  ORDER BY audit_order, act_ordinal)
                   FROM morpholog.audit a),
                (SELECT r.committed_at > h.ordered_at
                   FROM morpholog.audit r, morpholog.audit h
                  WHERE r.transition_id = $1 AND h.transition_id = $2)",
    )
    .bind(rest)
    .bind(halt)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(rest_began_later, "the times fit either history");
    let mut text = serde_json::to_string_pretty(&rows).unwrap();
    let ids: Vec<String> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["transition_id"].as_str().unwrap().to_string())
        .collect();
    for (i, id) in ids.iter().enumerate() {
        text = text.replace(id, &format!("transition {i}"));
    }
    text
}

/// Two histories, one record, and both verify. In one the venue was halted before the order
/// rested, and in the other the act never saw the halt. The log is the
/// same row for row, so whatever is worked out from it is the same: the
/// claims and derived figures as of the order, and its rehearsal, which
/// says `same` for both. Only the trace, which is not kept, tells them
/// apart. So no reading of the record can give the state a decision read.
#[tokio::test]
async fn one_record_can_come_of_two_decisions() {
    let mut records = Vec::new();
    let mut reads = Vec::new();
    for overlap in [false, true] {
        let mut tries = 0;
        let (pool, program, (halt, (rest, read))) = loop {
            let (pool, program) = set_up().await;
            let acts = if overlap {
                overlapping(&pool, &program).await
            } else {
                Ok(apart(&pool, &program).await)
            };
            tries += 1;
            match acts {
                Err(PgError::SerializationFailure) if tries < 5 => {}
                acts => break (pool, program, acts.unwrap()),
            }
        };
        reads.push(read.expect("the trace shows the halts read"));

        let replay = verify_replay(&pool, &mut |_| {}).await.unwrap();
        assert!(
            matches!(replay, VerifyOutcome::Consistent { transitions: 3, .. }),
            "{replay:?}"
        );
        let validated = program.prepared().validated();
        let claims = list_claims_at(&pool, rest).await.unwrap();
        let halts = list_derived_at(&pool, &validated, "OrderHalted", rest, &[(0, subj("a"))])
            .await
            .unwrap();
        let rehearsal = rehearse_candidate(&pool, program.prepared(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(rehearsal.totals.same, 3, "{:?}", rehearsal.differences);
        records.push((
            record(&pool, halt, rest).await,
            format!("{claims:?}"),
            format!("{halts:?}"),
        ));
    }
    assert_eq!(reads, [dec(1), dec(0)], "one act saw the halt, one did not");
    assert_eq!(records[0], records[1], "and nothing in the log says which");
}

/// A decision never read a commit that the log puts after it. Writers rest
/// orders, each counting the halts it can see, while others halt venues;
/// however they fall, no count is above the halts before it in the log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_decision_read_is_before_it_in_the_log() {
    let (pool, program) = set_up().await;
    // One halt before they start, so every order has one to see.
    act(&pool, &program, "halt", &["first"]).await.unwrap();
    let mut writers = Vec::new();
    for w in 0..4 {
        let (pool, program) = (pool.clone(), program.clone());
        writers.push(tokio::spawn(async move {
            let mut read = Vec::new();
            for i in 0..25 {
                let id = format!("w{w}_{i}");
                let (name, args) = if w < 2 {
                    ("rest_counting", vec![id.as_str(), "lse"])
                } else {
                    ("halt", vec![id.as_str()])
                };
                let mut tries = 0;
                let (transition, halts) = loop {
                    tries += 1;
                    assert!(tries < 1_000, "{name} {id} never committed");
                    match act(&pool, &program, name, &args).await {
                        Ok(committed) => break committed,
                        Err(PgError::SerializationFailure | PgError::DeadlockDetected) => {}
                        Err(e) => panic!("{name}: {e}"),
                    }
                };
                read.extend(halts.map(|halts| (transition, halts)));
            }
            read
        }));
    }
    let mut read = BTreeMap::new();
    for writer in writers {
        read.extend(writer.await.unwrap());
    }
    let log: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT transition_id, transformation_name FROM morpholog.audit
         ORDER BY audit_order, act_ordinal",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let (mut before, mut checked) = (0, 0);
    for (transition, name) in log {
        if name == "halt" {
            before += 1;
        }
        if let Some(EvalValue::Decimal(seen)) = read.get(&transition) {
            assert!(
                *seen <= before.into(),
                "{transition} read {seen} halts and the log has {before} before it"
            );
            checked += usize::from(!seen.is_zero());
        }
    }
    assert_eq!(checked, 50, "every order read a halt");
}
