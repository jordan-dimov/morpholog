//! A claim whose whole unique key is known is read by that key: the loads
//! and the checks read the claims a key names and no others, whatever the
//! statistics say and whatever other indexes there are, and decide what the
//! kernel decides over the whole state. `DATABASE_URL`-gated.

use std::collections::BTreeSet;

use morpholog_core::{ClaimInstance, EvalValue, Outcome, PreparedProgram, State, Transition};
use morpholog_test_support::{claim_instance, coll, date, dec, fresh, subj, test_actor};
use sqlx::PgPool;

use crate::Proposal;
use crate::compiled::{CaseFilter, IndexSpec, compile_invariants};
use crate::compiled_differential::test_pool;
use crate::compiled_plan_shapes::{reset, rows_handled_with};
use crate::error::PgError;
use crate::indexes::provision_indexes;
use crate::load_differential::seed;
use crate::program::PgProgram;
use crate::propose::{
    LoadFilter, LoadScope, PgProposalOutcome, Reads, compute_load_scope, load_sql, load_state,
    propose_against_pg,
};

/// Deliveries by contract and day, and a release naming each by both. The
/// other rules need an index on the contract alone and on the day alone,
/// each a way in the planner could prefer.
const DELIVERIES: &str = "program deliveries
predicate Delivery(contract: Subject, day: Date, status: Subject, quantity: Decimal)
    unique by (contract, day)
predicate Release(day: Date, contract: Subject, quantity: Decimal)
    unique by (day, contract)
predicate Open(contract: Subject)
predicate Closed(day: Date)
invariant a_release_is_of_an_open_delivery:
    Release(day, contract, quantity) implies Delivery(contract, day, #open, quantity)
invariant a_delivery_is_under_an_open_contract:
    Open(contract) and Delivery(contract, _, _, quantity) implies 0 <= quantity
invariant nothing_is_delivered_on_a_closed_day:
    Closed(day) and Delivery(_, day, _, quantity) implies quantity = 0
transformation release(contract, day, quantity):
    require Delivery(contract, day, #open, quantity)
    admit Release(day, contract, quantity)
transformation restate(contract, day, quantity):
    bind Delivery(contract, day, status, before)
    retract Delivery(contract, day, status, before)
    admit Delivery(contract, day, status, quantity)
transformation record(contract, day, status, quantity):
    admit Delivery(contract, day, status, quantity)
transformation release_rows(rows: Collection(contract: Subject, day: Date, quantity: Decimal)):
    for (contract, day, quantity) in rows:
        require Delivery(contract, day, #open, quantity)
        admit Release(day, contract, quantity)
transformation release_pairs(rows: Collection(contract: Subject, day: Date)):
    for (contract, _) in rows:
        for (_, day) in rows:
            require Delivery(contract, day, #open, _)
transformation release_grid(contracts, days):
    for contract in contracts:
        for day in days:
            require Delivery(contract, day, #open, _)
transformation release_day(contracts, day):
    for contract in contracts:
        require Delivery(contract, day, #open, _)
";

struct Desk {
    pool: PgPool,
    program: PgProgram,
}

fn day(n: usize) -> EvalValue {
    date(&format!("2026-{:02}-{:02}", 1 + n / 28, 1 + n % 28))
}

fn delivery(contract: usize, on: usize) -> ClaimInstance {
    claim_instance(
        "Delivery",
        &[subj(&format!("c{contract}")), day(on), subj("open"), dec(5)],
    )
}

impl Desk {
    async fn new() -> Self {
        let pool = test_pool().await;
        reset(&pool).await;
        let program = morpholog_surface::parse_program(DELIVERIES).expect("parses");
        let program = PgProgram::new(PreparedProgram::new(program).unwrap());
        provision_indexes(&pool, &[&program], false).await.unwrap();
        Desk { pool, program }
    }

    /// Every contract's delivery on every day, the statistics taken when
    /// one contract was on record.
    async fn with_old_statistics(contracts: usize, days: usize) -> Self {
        let desk = Self::new().await;
        desk.fill(0, 1, days).await;
        sqlx::raw_sql("ANALYZE morpholog.claims")
            .execute(&desk.pool)
            .await
            .unwrap();
        desk.fill(1, contracts, days).await;
        desk
    }

    async fn fill(&self, from: usize, to: usize, days: usize) {
        // Safe: the interpolated values are this test's counts.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             SELECT 'Delivery', jsonb_build_array(
                        jsonb_build_object('type', 'subject', 'value', 'c' || c),
                        jsonb_build_object('type', 'date', 'value',
                            format('2026-%s-%s', to_char(1 + d / 28, 'FM00'), to_char(1 + d % 28, 'FM00'))),
                        jsonb_build_object('type', 'subject', 'value', 'open'),
                        jsonb_build_object('type', 'decimal', 'value', '5')),
                    '00000000-0000-0000-0000-000000000000'
             FROM generate_series({from}, {to} - 1) c, generate_series(0, {days} - 1) d"
        )))
        .execute(&self.pool)
        .await
        .unwrap();
    }

    fn transition(&self, act: &str, args: Vec<EvalValue>) -> Transition {
        Transition {
            transformation_name: act.into(),
            args,
            actor: test_actor(),
            decided_at: None,
        }
    }

    fn scope(&self, act: &str, args: Vec<EvalValue>) -> LoadScope {
        let program = self.program.prepared().program();
        compute_load_scope(
            program,
            program.transformation(act).unwrap(),
            &self.transition(act, args),
            Reads::BODY,
        )
    }

    async fn load(&self, scope: &LoadScope) -> State {
        let mut tx = self.pool.begin().await.unwrap();
        let state = load_state(&mut tx, scope).await.unwrap();
        tx.rollback().await.unwrap();
        state
    }

    /// The contracts and days of the deliveries an act loads.
    async fn deliveries(&self, act: &str, args: Vec<EvalValue>) -> BTreeSet<(String, String)> {
        let loaded = self.load(&self.scope(act, args)).await;
        let shown = |v: &EvalValue| serde_json::to_value(v).unwrap()["value"].to_string();
        loaded
            .claims_for("Delivery")
            .map(|c| (shown(&c.args[0]), shown(&c.args[1])))
            .collect()
    }

    /// Rows every step of an act's load handles.
    async fn load_handles(&self, act: &str, args: Vec<EvalValue>) -> f64 {
        let (sql, binds) = load_sql(&self.scope(act, args)).unwrap();
        rows_handled_with(&self.pool, &sql, &binds).await
    }

    /// What the kernel decides over the whole state, which must be what
    /// PostgreSQL then decides.
    async fn decided(&self, act: &str, args: Vec<EvalValue>) -> String {
        let mut whole = LoadScope::default();
        for decl in &self.program.prepared().program().predicates {
            whole.filters.insert(decl.name.clone(), LoadFilter::Whole);
        }
        let state = self.load(&whole).await;
        let transition = self.transition(act, args);
        let kernel = match self
            .program
            .prepared()
            .propose(&transition, &state, &mut fresh())
        {
            Ok(Some(Outcome::Accepted { .. })) => "accepted".to_string(),
            Ok(Some(Outcome::Rejected { reason })) => format!(
                "{reason} {:?} {:?}",
                reason.witness(),
                reason.compared().0.cloned()
            ),
            Ok(None) => panic!("{act} is declared"),
            Err(error) => format!("error: {error}"),
        };
        crate::testing::accept_seeded_claims(&self.pool)
            .await
            .unwrap();
        let proposal = Proposal::gateway(&transition);
        let stored = match propose_against_pg(&self.pool, &self.program, &proposal).await {
            Ok(PgProposalOutcome::Committed { .. }) => "accepted".to_string(),
            Ok(PgProposalOutcome::Rejected {
                reason,
                witness,
                compared,
                ..
            }) => format!("{reason} {witness:?} {compared:?}"),
            Err(PgError::Kernel(error)) => format!("error: {error}"),
            Err(error) => panic!("{error}"),
        };
        assert_eq!(kernel, stored, "{act} {:?}", transition.args);
        kernel
    }
}

fn pairs(of: &[(usize, usize)]) -> BTreeSet<(String, String)> {
    let shown = |v: EvalValue| serde_json::to_value(v).unwrap()["value"].to_string();
    of.iter()
        .map(|(c, d)| (shown(subj(&format!("c{c}"))), shown(day(*d))))
        .collect()
}

/// An empty collection names no key, so its load binds nothing, whatever
/// else the key takes. Both acts' loads are then the same text, and a
/// connection keeps one statement for it: a value bound for one and not
/// the other would make whichever comes second fail.
#[tokio::test]
async fn an_empty_collection_binds_nothing_beside_a_fixed_field() {
    use sqlx::Connection as _;

    let desk = Desk::new().await;
    desk.fill(0, 1, 1).await;
    let rows = desk.scope("release_rows", vec![coll(vec![])]);
    let on_a_day = desk.scope("release_day", vec![coll(vec![]), day(0)]);
    let (sql, binds) = load_sql(&on_a_day).unwrap();
    assert_eq!(sql, load_sql(&rows).unwrap().0);
    for order in [[&rows, &on_a_day], [&on_a_day, &rows]] {
        let options = desk.pool.connect_options();
        let mut one = sqlx::PgConnection::connect_with(&options).await.unwrap();
        for scope in order {
            let mut tx = one.begin().await.unwrap();
            let state = load_state(&mut tx, scope).await.unwrap();
            assert_eq!(state.claims_for("Delivery").count(), 0);
            tx.rollback().await.unwrap();
        }
    }
    assert!(binds.is_empty(), "{binds:?}");
}

/// The act's own reads and each rule's check read the claims their keys
/// name, with the statistics from when one contract was on record and
/// indexes on the contract and on the day beside the key's. The release
/// gives the key in the other order.
#[tokio::test]
async fn a_whole_key_is_read_alone_whatever_the_statistics_say() {
    const CONTRACTS: usize = 80;
    const DAYS: usize = 80;
    let desk = Desk::with_old_statistics(CONTRACTS, DAYS).await;
    for index in [vec![0], vec![1], vec![0, 1]] {
        assert!(
            desk.program
                .required_indexes()
                .contains(&IndexSpec::over("Delivery".into(), index.clone())),
            "{index:?} competes"
        );
    }
    let args = vec![subj("c70"), day(70), dec(5)];
    let handled = desk.load_handles("release", args.clone()).await;
    assert!(handled < 20.0, "the load handled {handled} rows");

    let program = desk.program.prepared().program().clone();
    let set = compile_invariants(&program.validated().unwrap()).unwrap();
    let released = claim_instance("Release", &[day(70), subj("c70"), dec(5)]);
    let mut bounded = 0;
    for inv in &set.invariants {
        if let CaseFilter::Bounded(cases) = inv.case_filter(std::slice::from_ref(&released), &[]) {
            bounded += 1;
            let sql = inv.violation_sql(Some(&cases.filter()), Some(&cases));
            let handled = rows_handled_with(&desk.pool, &sql, &[]).await;
            assert!(handled < 20.0, "{}: {handled} rows handled", inv.name);
        }
    }
    assert_eq!(
        bounded, 2,
        "the release's own key, and the delivery it is of"
    );
    assert_eq!(desk.decided("release", args).await, "accepted");
}

/// Fifty lines in one act: fifty keys, each read alone.
#[tokio::test]
async fn an_act_of_many_rows_reads_each_rows_key_alone() {
    let desk = Desk::with_old_statistics(80, 80).await;
    let rows = |n: usize| {
        let row = |i: usize| coll(vec![subj(&format!("c{}", i % 80)), day(i / 80), dec(5)]);
        vec![coll((0..n).map(row).collect())]
    };
    for (n, most) in [(50, 400.0), (1_600, 16_000.0)] {
        let handled = desk.load_handles("release_rows", rows(n)).await;
        assert!(handled < most, "{n} rows: the load handled {handled}");
        let (_, binds) = load_sql(&desk.scope("release_rows", rows(n))).unwrap();
        assert!(binds.len() <= 2 * 2 * n.min(1_000), "{}", binds.len());
    }
    assert_eq!(desk.decided("release_rows", rows(50)).await, "accepted");
}

/// A row's contract goes with that row's day. The rows repeat and overlap,
/// and the delivery of one row's contract on another's day is on record and
/// is not read; past the size a statement names each row's key in, the same.
#[tokio::test]
async fn the_fields_of_a_row_are_one_key_and_never_every_pairing() {
    let desk = Desk::new().await;
    let grid: Vec<ClaimInstance> = (0..3)
        .flat_map(|c| (0..3).map(move |d| delivery(c, d)))
        .collect();
    seed(&desk.pool, &grid).await;
    let named = [(0, 0), (1, 1), (0, 0), (0, 2), (1, 0)];
    let row = |(c, d): (usize, usize)| coll(vec![subj(&format!("c{c}")), day(d), dec(5)]);
    for rows in [5, 1_500] {
        let rows = named.iter().copied().cycle().take(rows).map(row).collect();
        assert_eq!(
            desk.deliveries("release_rows", vec![coll(rows)]).await,
            pairs(&named)
        );
    }
    assert!(
        desk.deliveries("release_rows", vec![coll(vec![])])
            .await
            .is_empty()
    );
    // A row naming no delivery is refused.
    let missing = vec![coll(vec![row((0, 0)), row((2, 7))])];
    assert_ne!(desk.decided("release_rows", missing).await, "accepted");
}

/// Two loops over one collection are at two rows, so a key taken from both
/// is any pairing: the load holds every one. So it does for two collections.
#[tokio::test]
async fn a_key_from_two_rows_loads_every_pairing_the_loops_reach() {
    let desk = Desk::new().await;
    let grid: Vec<ClaimInstance> = (0..3)
        .flat_map(|c| (0..3).map(move |d| delivery(c, d)))
        .collect();
    seed(&desk.pool, &grid).await;
    let every = pairs(&[(0, 1), (0, 2), (1, 1), (1, 2)]);
    let contract = |c: usize| subj(&format!("c{c}"));
    let nested = vec![coll(vec![
        coll(vec![contract(0), day(1)]),
        coll(vec![contract(1), day(2)]),
    ])];
    let two = vec![
        coll(vec![contract(0), contract(1)]),
        coll(vec![day(1), day(2)]),
    ];
    for (act, args) in [("release_pairs", nested), ("release_grid", two)] {
        assert_eq!(desk.deliveries(act, args.clone()).await, every, "{act}");
        assert_eq!(desk.decided(act, args).await, "accepted", "{act}");
    }
    // One collection beside a value every key shares.
    let one_day = vec![coll(vec![contract(0), contract(2)]), day(1)];
    assert_eq!(
        desk.deliveries("release_day", one_day).await,
        pairs(&[(0, 1), (2, 1)])
    );
}

/// Attacker capability modelled: none. Two deliveries under one key stand
/// in for a record made before the key was declared. Every act on them is
/// decided as the kernel decides it over the whole state, with the same
/// rule, witness and figures; an act beside them is accepted.
#[tokio::test]
async fn two_claims_already_under_one_key_are_decided_as_the_kernel_decides() {
    let twice = |second: ClaimInstance| {
        vec![
            delivery(0, 0),
            second,
            delivery(1, 1),
            claim_instance("Open", &[subj("c0")]),
        ]
    };
    let other_quantity = claim_instance("Delivery", &[subj("c0"), day(0), subj("open"), dec(9)]);
    let other_status = claim_instance("Delivery", &[subj("c0"), day(0), subj("held"), dec(5)]);
    let mut verdicts = BTreeSet::new();
    for second in [other_quantity, other_status] {
        for (act, args) in [
            ("release", vec![subj("c0"), day(0), dec(5)]),
            ("release", vec![subj("c0"), day(0), dec(9)]),
            ("release", vec![subj("c0"), day(0), dec(7)]),
            ("restate", vec![subj("c0"), day(0), dec(6)]),
            ("record", vec![subj("c0"), day(0), subj("late"), dec(5)]),
            ("record", vec![subj("c0"), day(0), subj("open"), dec(5)]),
            ("record", vec![subj("c0"), day(3), subj("open"), dec(-5)]),
            ("restate", vec![subj("c1"), day(1), dec(-6)]),
            ("restate", vec![subj("c1"), day(1), dec(6)]),
            (
                "release_rows",
                vec![coll(vec![
                    coll(vec![subj("c1"), day(1), dec(5)]),
                    coll(vec![subj("c0"), day(0), dec(5)]),
                ])],
            ),
        ] {
            let desk = Desk::new().await;
            seed(&desk.pool, &twice(second.clone())).await;
            verdicts.insert(desk.decided(act, args).await);
        }
    }
    // Accepted; refused by the act's gate, by the key's rule and by
    // another's; and a bind that finds two.
    for kind in [
        "accepted",
        "require",
        "delivery_unique_by_contract_day",
        "a_delivery_is_under_an_open_contract",
        "error",
    ] {
        assert!(
            verdicts.iter().any(|v| v.contains(kind)),
            "{kind}: {verdicts:#?}"
        );
    }
}
