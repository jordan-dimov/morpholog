//! Derived rows worked out inside the act that is asked for them (#1057).
//!
//! The rows are over the claims the act was decided on and what it changed,
//! and are handed out only once it has committed. Attacker capability:
//! none. The defects modelled are a reply that mixes in a later act, rows
//! from a transaction that aborted, and a read that locks a whole
//! predicate. `DATABASE_URL`-gated.

use morpholog_core::{
    ClaimInstance, EvalError, EvalValue, PreparedProgram, State, Subject, TransformationName,
    Transition,
};
use morpholog_test_support::differential::{sample_args, sample_state};
use morpholog_test_support::{dec, subj, test_actor};
use sqlx::PgPool;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::compiled_differential::test_pool;
use crate::derived::{KeyedRead, NotKeyed, UnservedLookup};
use crate::derived_differential::programs;
use crate::load_differential::seed;
use crate::propose::propose_against_pg_reading;
use crate::{
    ActRows, PgError, PgProgram, PgProposalOutcome, Proposal, list_derived, list_derived_at,
    propose_against_pg, unserved_lookups,
};

/// Orders resting at a venue, the fills they take, and what a host replies
/// with. `Book` is of one venue, which many orders share. `Weight` reads every fill, and `Priced` leaves the decimal range
/// once an order is filled by more than one.
const EXCHANGE: &str = "program resting_orders
predicate Book(venue: Subject, quantity: Decimal)
predicate Fill(fill: Subject, order: Subject, quantity: Decimal)
predicate Halted(venue: Subject)
predicate Order(order: Subject, venue: Subject, quantity: Decimal)
predicate OrderState(order: Subject, filled: Decimal, status: Subject, halted: Decimal)
predicate Priced(order: Subject, worth: Decimal)
predicate Weight(order: Subject, everything: Decimal)
define filled(order) = (sum(q | Fill(_, order, q)))
derived Book(venue):
    over Order(_, venue, _)
    value quantity = sum(q | Order(_, venue, q))
derived OrderState(order):
    over Order(order, _, _)
    value filled = filled(order)
    value status = if(exists size: Order(order, _, size) and filled(order) < size, #resting, #filled)
    value halted = sum(1 | Order(order, venue, _) and Halted(venue))
derived Priced(order):
    over Order(order, _, _)
    value worth = filled(order) * 79228162514264337593543950335
derived Weight(order):
    over Order(order, _, _)
    value everything = sum(q | Fill(_, _, q))
transformation rest(order, venue, quantity):
    require order_unused: not Order(order, _, _)
    require venue_open: not Halted(venue)
    admit Order(order, venue, quantity)
transformation fill(fill, order, quantity):
    bind Order(order, _, size)
    require fits: filled(order) + quantity <= size
    admit Fill(fill, order, quantity)
transformation halt(venue):
    admit Halted(venue)
";

pub(crate) fn exchange() -> PgProgram {
    let program = morpholog_surface::parse_program(EXCHANGE).expect("the exchange parses");
    PgProgram::new(PreparedProgram::new(program).expect("the exchange prepares"))
}

/// A venue's worth of claims, so that two acts on different things meet on
/// no index page, as in a real record.
async fn set_up(pool: &PgPool, program: &PgProgram) {
    crate::testing::reset_database(pool).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         SELECT 'Halted', jsonb_build_array(jsonb_build_object('type','subject','value','v' || i)), '00000000-0000-0000-0000-000000000000'::uuid
           FROM generate_series(1, 1000) AS i
         UNION ALL
         SELECT 'Order', jsonb_build_array(jsonb_build_object('type','subject','value','o' || i), jsonb_build_object('type','subject','value','lse'), jsonb_build_object('type','decimal','value','10')), '00000000-0000-0000-0000-000000000000'::uuid
           FROM generate_series(1, 1000) AS i",
    )
    .execute(pool)
    .await
    .unwrap();
    crate::testing::accept_seeded_claims(pool).await.unwrap();
    crate::provision_indexes(pool, &[program], false)
        .await
        .unwrap();
    // A programme's first act records that it fits, and an act overlapping
    // that one waits for it.
    commit(pool, program, &rest("first", "lse")).await;
}

fn proposal(name: &str, args: Vec<EvalValue>) -> Proposal {
    Proposal::gateway(&Transition {
        transformation_name: TransformationName::from(name),
        args,
        actor: Subject::from("host"),
        decided_at: None,
    })
}

pub(crate) fn rest(order: &str, venue: &str) -> Proposal {
    proposal("rest", vec![subj(order), subj(venue), dec(10)])
}

pub(crate) fn fill(name: &str, order: &str, quantity: i64) -> Proposal {
    proposal("fill", vec![subj(name), subj(order), dec(quantity)])
}

pub(crate) fn by_key(program: &PgProgram, derived: &str, key: &str) -> Vec<KeyedRead> {
    let read = KeyedRead::of(
        &program.prepared().validated(),
        derived,
        vec![(0, subj(key))],
    );
    vec![read.unwrap_or_else(|why| panic!("{derived} is keyed: {why:?}"))]
}

/// One order's state: filled, status, halted.
fn state(order: &str, filled: i64, status: &str, halted: i64) -> ClaimInstance {
    ClaimInstance {
        predicate: "OrderState".into(),
        args: vec![subj(order), dec(filled), subj(status), dec(halted)],
    }
}

pub(crate) async fn propose_reading(
    pool: &PgPool,
    program: &PgProgram,
    act: &Proposal,
    wanted: &[KeyedRead],
) -> Result<(PgProposalOutcome, Vec<ActRows>), PgError> {
    propose_against_pg_reading(pool, program, act, wanted, async || {}, async || {}).await
}

async fn commit(pool: &PgPool, program: &PgProgram, act: &Proposal) {
    let outcome = propose_against_pg(pool, program, act).await.unwrap();
    committed(&outcome);
}

fn committed(outcome: &PgProposalOutcome) -> Uuid {
    match outcome {
        PgProposalOutcome::Committed { transition_id, .. } => *transition_id,
        PgProposalOutcome::Rejected { .. } => panic!("the act commits: {outcome:?}"),
    }
}

async fn latest(pool: &PgPool, program: &PgProgram, order: &str) -> Vec<ClaimInstance> {
    let validated = program.prepared().validated();
    list_derived(pool, &validated, "OrderState", &[(0, subj(order))])
        .await
        .unwrap()
        .unwrap()
}

async fn as_of(
    pool: &PgPool,
    program: &PgProgram,
    order: &str,
    transition: Uuid,
) -> Vec<ClaimInstance> {
    let validated = program.prepared().validated();
    list_derived_at(
        pool,
        &validated,
        "OrderState",
        transition,
        &[(0, subj(order))],
    )
    .await
    .unwrap()
    .unwrap()
}

/// Everything an act can leave behind: claims, audit rows, refusals.
async fn left_behind(pool: &PgPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM morpholog.claims),
                (SELECT count(*) FROM morpholog.audit),
                (SELECT count(*) FROM morpholog.rejections)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The issue's three steps: an order rests, another act fills it before
/// the first one's host has replied, and the reply still says what the
/// first act left behind. The latest state would not.
#[tokio::test]
async fn a_later_act_is_not_in_the_rows() {
    let pool = test_pool().await;
    let program = exchange();
    set_up(&pool, &program).await;
    let wanted = by_key(&program, "OrderState", "a");
    let (outcome, rows) = propose_reading(&pool, &program, &rest("a", "lse"), &wanted)
        .await
        .unwrap();
    commit(&pool, &program, &fill("f1", "a", 10)).await;

    assert_eq!(rows, [Ok(vec![state("a", 0, "resting", 0)])]);
    assert_eq!(
        latest(&pool, &program, "a").await,
        [state("a", 10, "filled", 0)]
    );
    assert_eq!(
        Ok(as_of(&pool, &program, "a", committed(&outcome)).await),
        rows[0]
    );
}

/// An act's own changes are in its rows, and a refused act has none: its
/// reads are not even worked out, or this one would fail.
#[tokio::test]
async fn a_refusal_works_out_no_rows() {
    let pool = test_pool().await;
    let program = exchange();
    set_up(&pool, &program).await;
    let wanted = by_key(&program, "OrderState", "o1");
    let (_, rows) = propose_reading(&pool, &program, &fill("f1", "o1", 9), &wanted)
        .await
        .unwrap();
    assert_eq!(rows, [Ok(vec![state("o1", 9, "resting", 0)])]);

    let wanted = by_key(&program, "Priced", "o1");
    let (outcome, rows) = propose_reading(&pool, &program, &fill("f2", "o1", 9), &wanted)
        .await
        .unwrap();
    assert!(
        matches!(&outcome, PgProposalOutcome::Rejected { rule, .. } if rule.as_deref() == Some("fits")),
        "{outcome:?}"
    );
    assert!(rows.is_empty(), "{rows:?}");
}

/// A figure past the decimal range is that entry's error. The act commits
/// all the same, as it would unasked, and the entry beside it is answered.
#[tokio::test]
async fn a_figure_that_cannot_be_worked_out_does_not_stop_the_act() {
    let pool = test_pool().await;
    let program = exchange();
    set_up(&pool, &program).await;
    let (claims, audits, refusals) = left_behind(&pool).await;
    let mut wanted = by_key(&program, "Priced", "o1");
    wanted.extend(by_key(&program, "OrderState", "o1"));
    let (_, rows) = propose_reading(&pool, &program, &fill("f1", "o1", 1), &wanted)
        .await
        .unwrap();
    assert_eq!(rows[0].as_ref().map(Vec::len), Ok(1), "in range");

    let (outcome, rows) = propose_reading(&pool, &program, &fill("f2", "o1", 8), &wanted)
        .await
        .unwrap();
    committed(&outcome);
    assert_eq!(
        rows[0].as_ref().map_err(EvalError::kind),
        Err("arith_out_of_range")
    );
    assert_eq!(rows[1], Ok(vec![state("o1", 9, "resting", 0)]));
    assert_eq!(left_behind(&pool).await, (claims + 2, audits + 2, refusals));
}

/// A read is served only while every index `provision_indexes` builds for
/// it is there and valid. Attacker capability: none; an operator who
/// upgraded a programme and did not provision again.
#[tokio::test]
async fn a_lookup_without_its_index_is_named() {
    let pool = test_pool().await;
    let program = exchange();
    set_up(&pool, &program).await;
    let wanted = by_key(&program, "OrderState", "o1");
    assert_eq!(
        unserved_lookups(&pool, &program, &wanted).await.unwrap(),
        []
    );

    let index = program.seek_indexes()[&("Fill".into(), 1)].clone();
    let expected = [UnservedLookup {
        predicate: "Fill".into(),
        positions: vec![1],
        missing: vec![index.clone()],
    }];
    let set_valid = async |valid: bool| {
        sqlx::query(
            "UPDATE pg_index SET indisvalid = $1
             WHERE indexrelid = ('morpholog.' || quote_ident($2))::regclass",
        )
        .bind(valid)
        .bind(&index)
        .execute(&pool)
        .await
        .unwrap();
    };
    set_valid(false).await;
    assert_eq!(
        unserved_lookups(&pool, &program, &wanted).await.unwrap(),
        expected,
        "an interrupted build serves nothing"
    );
    set_valid(true).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP INDEX morpholog.{index}")))
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        unserved_lookups(&pool, &program, &wanted).await.unwrap(),
        expected
    );
}

/// Hold `act` where `hold_after_load` says, commit `other`, and let it go.
async fn overlapped(
    pool: &PgPool,
    program: &PgProgram,
    act: &Proposal,
    wanted: &[KeyedRead],
    hold_after_load: bool,
    other: &Proposal,
) -> Result<(PgProposalOutcome, Vec<ActRows>), PgError> {
    let (ready, ready_rx) = oneshot::channel::<()>();
    let (go, go_rx) = oneshot::channel::<()>();
    let hold = async move || {
        ready.send(()).expect("the test is waiting");
        go_rx.await.expect("the test releases it");
    };
    let director = async {
        ready_rx.await.expect("the act is held");
        commit(pool, program, other).await;
        go.send(()).expect("the act is waiting");
    };
    let (outcome, ()) = if hold_after_load {
        let held = propose_against_pg_reading(pool, program, act, wanted, hold, async || {});
        tokio::join!(held, director)
    } else {
        let held = propose_against_pg_reading(pool, program, act, wanted, async || {}, hold);
        tokio::join!(held, director)
    };
    outcome
}

/// The race of `completeness_race.rs`: an order rests while its venue is
/// halted, neither act seeing the other. The order read the venue open, so
/// it comes first, and its rows say so. But it writes its audit row last,
/// and the log is in the order of effects, so an as-of read of its own
/// transition counts the halt. Neither is wrong: one is what the act left
/// behind, the other a place in the log.
#[tokio::test]
async fn an_overlapping_act_the_log_puts_first_is_not_in_the_rows() {
    let pool = test_pool().await;
    let program = exchange();
    let wanted = by_key(&program, "OrderState", "a");
    let halt = proposal("halt", vec![subj("lse")]);
    for hold_after_load in [true, false] {
        set_up(&pool, &program).await;
        let (outcome, rows) = overlapped(
            &pool,
            &program,
            &rest("a", "lse"),
            &wanted,
            hold_after_load,
            &halt,
        )
        .await
        .expect("nothing links the halt back to the order");
        assert_eq!(rows, [Ok(vec![state("a", 0, "resting", 0)])]);
        assert_eq!(
            as_of(&pool, &program, "a", committed(&outcome)).await,
            [state("a", 0, "resting", 1)]
        );
    }
}

/// An act that worked out its rows and then lost to another gives an error
/// and no rows, and trying again works them out again, with the winner's.
#[tokio::test]
async fn an_act_that_aborts_after_the_read_gives_no_rows() {
    let pool = test_pool().await;
    let program = exchange();
    set_up(&pool, &program).await;
    let wanted = by_key(&program, "OrderState", "o1");
    let act = fill("f1", "o1", 3);
    let lost = overlapped(&pool, &program, &act, &wanted, false, &fill("f2", "o1", 4)).await;
    assert!(
        matches!(lost, Err(PgError::SerializationFailure)),
        "{lost:?}"
    );
    let (_, rows) = propose_reading(&pool, &program, &act, &wanted)
        .await
        .unwrap();
    assert_eq!(rows, [Ok(vec![state("o1", 7, "resting", 0)])]);
}

/// What an act cannot be asked, each refused with no database in sight.
/// `Weight` of one order looks keyed, and its order is, but its figure is
/// over every fill.
#[test]
fn a_read_that_would_take_a_whole_predicate_is_refused() {
    let program = exchange();
    let validated = program.prepared().validated();
    let refused = |derived: &str, filters| KeyedRead::of(&validated, derived, filters).err();
    let order = || vec![(0, subj("o1"))];
    assert_eq!(refused("OrderState", order()), None);
    assert_eq!(
        refused("Weight", order()),
        Some(NotKeyed::ReadsWhole(vec!["Fill".into()]))
    );
    let everything = Some(NotKeyed::ReadsWhole(vec!["Fill".into(), "Order".into()]));
    assert_eq!(refused("Weight", vec![]), everything);
    assert_eq!(refused("Weight", vec![(1, dec(1))]), everything);
    assert_eq!(refused("Order", order()), Some(NotKeyed::NotDerived));
    assert_eq!(refused("Nothing", order()), Some(NotKeyed::NotDerived));
    assert_eq!(
        refused("Priced", vec![(0, subj("o1")), (2, dec(1))]),
        Some(NotKeyed::NoSuchField(2))
    );
}

/// A derived claim and the filters to read it under.
type Asked = (String, Vec<(usize, EvalValue)>);

/// Every keyed read worth asking of `act`: each derived claim, by each of
/// its keys, for the values the act names and those of rows already there.
fn reads_to_ask(
    program: &PgProgram,
    state: &State,
    act: &[EvalValue],
    whole: &mut usize,
) -> (Vec<Asked>, Vec<KeyedRead>) {
    let validated = program.prepared().validated();
    let (mut asked, mut wanted) = (Vec::new(), Vec::new());
    for derived in &validated.as_program().derived_claims {
        let name = derived.predicate.as_str();
        let rows = validated
            .enumerate_derived(name, state)
            .ok()
            .flatten()
            .unwrap_or_default();
        for key in 0..derived.keys.len() {
            let mut values: Vec<EvalValue> = act.to_vec();
            values.extend(rows.iter().take(3).map(|row| row.args[key].clone()));
            values.dedup();
            for value in values {
                let filters = vec![(key, value)];
                match KeyedRead::of(&validated, name, filters.clone()) {
                    Ok(read) => {
                        asked.push((name.to_string(), filters));
                        wanted.push(read);
                    }
                    Err(NotKeyed::ReadsWhole(_)) => *whole += 1,
                    Err(why) => panic!("{name} {filters:?}: {why:?}"),
                }
            }
        }
    }
    (asked, wanted)
}

/// With no act overlapping, the rows are the ones an as-of read of the
/// act's own transition gives, over every act and derived claim of the
/// gallery and the derived claims' own fragments. Where a read fails as of
/// then, that entry fails too, the same way.
#[tokio::test]
async fn with_no_overlap_the_rows_are_the_as_of_reads() {
    let pool = test_pool().await;
    let (mut asked, mut found, mut whole, mut failed) = (0usize, 0usize, 0usize, 0usize);
    let mut unindexed = 0usize;
    for program in programs() {
        if program.derived_claims.is_empty() {
            continue;
        }
        let pg = PgProgram::new(PreparedProgram::new(program.clone()).unwrap());
        let validated = pg.prepared().validated();
        for salt in 0..3u64 {
            // The seed goes into the log as its first record, so an as-of
            // read has it.
            crate::testing::reset_before_activation(&pool)
                .await
                .unwrap();
            let mut claims = sample_state(&program, 3, salt).claims().to_vec();
            claims.sort_by_key(|c| format!("{c:?}"));
            claims.dedup();
            seed(&pool, &claims).await;
            crate::testing::activate(&pool).await.unwrap();
            let mut now = State::from_claims(claims);
            for t in &program.transformations {
                for arg_salt in 0..3u64 {
                    let Some(args) = sample_args(&program, t, salt + arg_salt) else {
                        continue;
                    };
                    let act = Proposal::gateway(&Transition {
                        transformation_name: t.name.clone(),
                        args: args.clone(),
                        actor: test_actor(),
                        decided_at: None,
                    });
                    let label = format!("{} salt {salt}: {} {args:?}", program.name, t.name);
                    let (reads, wanted) = reads_to_ask(&pg, &now, &args, &mut whole);
                    unindexed += unserved_lookups(&pool, &pg, &wanted)
                        .await
                        .unwrap()
                        .iter()
                        .filter(|lookup| lookup.missing.is_empty())
                        .count();
                    let (outcome, rows) = match propose_reading(&pool, &pg, &act, &wanted).await {
                        Ok(answer) => answer,
                        // The act's own failure: a read's is in its entry.
                        Err(PgError::Kernel(why)) => {
                            let alone = propose_against_pg(&pool, &pg, &act).await;
                            assert!(
                                matches!(&alone, Err(PgError::Kernel(same)) if *same == why),
                                "{label}: {alone:?}"
                            );
                            continue;
                        }
                        Err(e) => panic!("{label}: {e}"),
                    };
                    let PgProposalOutcome::Committed { transition_id, .. } = outcome else {
                        assert!(rows.is_empty(), "{label}");
                        continue;
                    };
                    now = crate::reconstruct_state_at(&pool, transition_id)
                        .await
                        .unwrap();
                    let as_of: Vec<_> = reads
                        .iter()
                        .map(|(name, filters)| {
                            validated.enumerate_derived_where(name, &now, filters)
                        })
                        .collect();
                    assert_eq!(rows.len(), as_of.len(), "{label}");
                    for ((mine, theirs), read) in rows.iter().zip(as_of).zip(&reads) {
                        let theirs = theirs.map(Option::unwrap);
                        assert_eq!(
                            format!("{mine:?}"),
                            format!("{theirs:?}"),
                            "{label} {read:?}"
                        );
                        asked += 1;
                        found += mine.as_ref().map_or(0, Vec::len);
                        failed += usize::from(mine.is_err());
                    }
                }
            }
        }
    }
    eprintln!(
        "rows of the act: {asked} reads, {found} rows, {whole} refused, {failed} failed, {unindexed} lookups no index is built for"
    );
    assert!(
        asked > 100 && found > 50 && whole > 20 && failed > 0,
        "{asked} reads, {found} rows, {whole} refused, {failed} failed"
    );
}
