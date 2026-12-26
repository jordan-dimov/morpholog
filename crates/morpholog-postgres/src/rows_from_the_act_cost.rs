//! What asking an act for its rows costs (#1057): time on one act, and
//! retries among writers. Measurements, not gates, so they are ignored:
//!
//! `cargo test --release -p morpholog-postgres --lib rows_from_the_act_cost -- --ignored --nocapture --test-threads=1`
//!
//! Every arm of a round starts from the same record, the arms take turns
//! at going first, and two arms do the same thing, so the difference
//! between those two is the noise.

use std::time::{Duration, Instant};

use sqlx::PgPool;

use crate::compiled_differential::test_pool;
use crate::rows_from_the_act::{by_key, exchange, fill, propose_reading, rest};
use crate::{PgError, PgProgram, PgProposalOutcome, Proposal, list_derived, propose_against_pg};

const RESTING: [i64; 3] = [100, 1_000, 3_000];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Arm {
    /// Asks for nothing.
    Plain,
    /// The same again.
    PlainAgain,
    /// Asks for the order's state.
    Asking,
    /// Commits, then reads the latest state: what a host does today.
    Then,
}

/// `resting` orders, each filled once, and one order too large to fill,
/// in a record that holds five thousand other claims: PostgreSQL scans a
/// table of a few hundred rows, and then every writer meets every other
/// whatever it asks. The orders rest at `venues` venues, evenly.
async fn record(pool: &PgPool, program: &PgProgram, resting: i64, venues: i64) {
    crate::testing::reset_database(pool).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Order', jsonb_build_array(jsonb_build_object('type','subject','value','o' || i), jsonb_build_object('type','subject','value','venue' || i % {venues}), jsonb_build_object('type','decimal','value', CASE i WHEN 0 THEN '1000000' ELSE '10' END)), '00000000-0000-0000-0000-000000000000'::uuid
           FROM generate_series(0, {resting}) AS i
         UNION ALL
         SELECT 'Halted', jsonb_build_array(jsonb_build_object('type','subject','value','v' || i)), '00000000-0000-0000-0000-000000000000'::uuid
           FROM generate_series(1, 5000) AS i
         UNION ALL
         SELECT 'Fill', jsonb_build_array(jsonb_build_object('type','subject','value','f' || i), jsonb_build_object('type','subject','value','o' || i), jsonb_build_object('type','decimal','value','1')), '00000000-0000-0000-0000-000000000000'::uuid
           FROM generate_series(1, {resting}) AS i"
    )))
    .execute(pool)
    .await
    .unwrap();
    crate::testing::accept_seeded_claims(pool).await.unwrap();
    crate::provision_indexes(pool, &[program], false)
        .await
        .unwrap();
    run(pool, program, Arm::Plain, &rest("first", "lse"), ("", ""))
        .await
        .unwrap();
    sqlx::raw_sql("VACUUM ANALYZE morpholog.claims")
        .execute(pool)
        .await
        .unwrap();
}

/// One act, as `arm` proposes it and gets a row for the reply.
async fn run(
    pool: &PgPool,
    program: &PgProgram,
    arm: Arm,
    act: &Proposal,
    (derived, key): (&str, &str),
) -> Result<(), PgError> {
    let outcome = if arm == Arm::Asking {
        let wanted = by_key(program, derived, key);
        let (outcome, rows) = propose_reading(pool, program, act, &wanted).await?;
        assert_eq!(rows[0].as_ref().unwrap().len(), 1);
        outcome
    } else {
        propose_against_pg(pool, program, act).await?
    };
    assert!(
        matches!(outcome, PgProposalOutcome::Committed { .. }),
        "{outcome:?}"
    );
    if arm == Arm::Then {
        let filters = [(0, morpholog_test_support::subj(key))];
        let validated = program.prepared().validated();
        let rows = list_derived(pool, &validated, derived, &filters).await?;
        assert_eq!(rows.unwrap().len(), 1);
    }
    Ok(())
}

fn at(sorted: &[f64], share: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * share).round() as usize]
}

#[tokio::test]
#[ignore = "a measurement"]
async fn what_asking_adds_to_one_act() {
    const ARMS: [Arm; 4] = [Arm::Plain, Arm::PlainAgain, Arm::Asking, Arm::Then];
    let pool = test_pool().await;
    let program = exchange();
    println!("act, resting: arm median ms (p95) [median of paired differences from plain]");
    for resting in RESTING {
        let mut times = [const { Vec::<[f64; 4]>::new() }; 2];
        for block in 0..8 {
            record(&pool, &program, resting, 1).await;
            for i in 0..25usize {
                for (kind, times) in times.iter_mut().enumerate() {
                    let mut pair = [0.0; 4];
                    for turn in 0..ARMS.len() {
                        let which = (turn + i + block) % ARMS.len();
                        let name = format!("n{block}_{i}_{which}");
                        let act = if kind == 0 {
                            rest(&name, "lse")
                        } else {
                            fill(&format!("g{name}"), &name, 1)
                        };
                        let clock = Instant::now();
                        run(&pool, &program, ARMS[which], &act, ("OrderState", &name))
                            .await
                            .unwrap();
                        pair[which] = clock.elapsed().as_secs_f64() * 1e3;
                    }
                    // The first acts of a block meet cold plans.
                    if i >= 5 {
                        times.push(pair);
                    }
                }
            }
        }
        for (kind, times) in ["rest", "fill"].iter().zip(&times) {
            print!("{kind} {resting:>5}:");
            for (which, arm) in ARMS.iter().enumerate() {
                let sorted = |of: &dyn Fn(&[f64; 4]) -> f64| {
                    let mut v: Vec<f64> = times.iter().map(of).collect();
                    v.sort_by(f64::total_cmp);
                    v
                };
                let own = sorted(&|pair| pair[which]);
                let added = sorted(&|pair| pair[which] - pair[0]);
                print!(
                    "  {arm:?} {:.2} ({:.2}) [{:+.2}]",
                    at(&own, 0.5),
                    at(&own, 0.95),
                    at(&added, 0.5)
                );
            }
            println!("  n={}", times.len());
        }
    }
}

/// What four writers do at once.
#[derive(Clone, Copy, Debug)]
enum Work {
    /// Each rests and fills its own orders, and asks for the order's state.
    OwnOrders,
    /// All fill one order, and ask for its state.
    OneOrder,
    /// Each rests orders at a venue of its own, and asks for its book. The
    /// record's orders rest at those four venues.
    OwnBook,
    /// The same where they rest at fifty, the writers' four among them.
    OwnBookOfFifty,
    /// The same where they rest at a thousand.
    OwnBookOfMany,
    /// Each rests its own orders at one venue, and asks for the venue's
    /// book, which the act itself does not read.
    OneBook,
}

impl Work {
    fn venues(self) -> i64 {
        match self {
            Work::OwnBookOfMany => 1_000,
            Work::OwnBookOfFifty => 50,
            Work::OwnOrders | Work::OneOrder | Work::OwnBook | Work::OneBook => 4,
        }
    }
}

/// Four writers, each with `ACTS` acts, trying again until each commits:
/// the retries, the time in all, and each act's milliseconds until its
/// host has what it asked for, retries and all.
async fn burst(pool: &PgPool, arm: Arm, work: Work) -> (usize, Duration, Vec<f64>) {
    const WRITERS: usize = 4;
    const ACTS: usize = 40;
    let clock = Instant::now();
    let mut writers = Vec::new();
    for w in 0..WRITERS {
        let pool = pool.clone();
        writers.push(tokio::spawn(async move {
            let program = exchange();
            let venue = format!("venue{w}");
            let mut retries = 0usize;
            let mut waits = Vec::with_capacity(ACTS);
            for i in 0..ACTS {
                let (own, name) = (format!("w{w}_{}", i / 4), format!("x{w}_{i}"));
                let (act, asked) = match work {
                    Work::OwnOrders if i % 4 == 0 => {
                        (rest(&own, "lse"), ("OrderState", own.as_str()))
                    }
                    Work::OwnOrders => (fill(&name, &own, 1), ("OrderState", own.as_str())),
                    Work::OneOrder => (fill(&name, "o0", 1), ("OrderState", "o0")),
                    Work::OwnBook | Work::OwnBookOfFifty | Work::OwnBookOfMany => {
                        (rest(&name, &venue), ("Book", venue.as_str()))
                    }
                    Work::OneBook => (rest(&name, "venue0"), ("Book", "venue0")),
                };
                let asked_at = Instant::now();
                while let Err(e) = run(&pool, &program, arm, &act, asked).await {
                    assert!(
                        matches!(e, PgError::SerializationFailure | PgError::DeadlockDetected),
                        "{e}"
                    );
                    retries += 1;
                    assert!(retries < 100_000, "the writers never finish");
                }
                waits.push(asked_at.elapsed().as_secs_f64() * 1e3);
            }
            (retries, waits)
        }));
    }
    let (mut retries, mut waits) = (0, Vec::new());
    for writer in writers {
        let (its_retries, its_waits) = writer.await.unwrap();
        retries += its_retries;
        waits.extend(its_waits);
    }
    (retries, clock.elapsed(), waits)
}

async fn retries(work: Work, rounds: usize) {
    const ARMS: [Arm; 4] = [Arm::Plain, Arm::PlainAgain, Arm::Asking, Arm::Then];
    let pool = test_pool().await;
    let program = exchange();
    for resting in RESTING {
        let mut seen = [const { (Vec::new(), Vec::new(), Vec::new()) }; 4];
        for round in 0..rounds {
            for turn in 0..ARMS.len() {
                let which = (turn + round) % ARMS.len();
                record(&pool, &program, resting, work.venues()).await;
                let (retries, took, waits) = burst(&pool, ARMS[which], work).await;
                seen[which].0.push(retries as f64 / 1.6);
                seen[which].1.push(160.0 / took.as_secs_f64());
                seen[which].2.extend(waits);
            }
        }
        for (arm, (retries, rate, waits)) in ARMS.iter().zip(&mut seen) {
            for of in [&mut *retries, &mut *rate, &mut *waits] {
                of.sort_by(f64::total_cmp);
            }
            println!(
                "{work:?} {resting:>5} {arm:?}: retries per 100 {:.1} ({:.1} to {:.1}); {:.0} commits/s; ms median {:.2}, p99 {:.1}",
                at(retries, 0.5),
                retries[0],
                retries[retries.len() - 1],
                at(rate, 0.5),
                at(waits, 0.5),
                at(waits, 0.99),
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement"]
async fn retries_on_own_orders() {
    retries(Work::OwnOrders, 12).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement"]
async fn retries_on_one_order() {
    retries(Work::OneOrder, 6).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement"]
async fn retries_on_own_book() {
    retries(Work::OwnBook, 10).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement"]
async fn retries_on_own_book_of_fifty() {
    retries(Work::OwnBookOfFifty, 10).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement"]
async fn retries_on_own_book_of_many() {
    retries(Work::OwnBookOfMany, 10).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement"]
async fn retries_on_one_book() {
    retries(Work::OneBook, 6).await;
}
