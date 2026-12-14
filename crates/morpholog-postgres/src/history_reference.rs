//! A small model of how the claims table was kept, apart from the code
//! that replays it: text and nothing else. Until version 11 a row was its
//! text; since, a claim is its figures without their trailing zeros.
//!
//! Generated histories cross every boundary: legacy rows, the activation
//! in one chunk or several, rows ordered under the old key, migration 038,
//! rows under the new one. Each act is run against the real table under
//! the key of its day, so PostgreSQL holds the model to account. Then every
//! route that rebuilds the past must give the model's rows at every place
//! in the log: the claim as it was written, and who admitted it.
//!
//! Ids are drawn at random, so nothing that takes an id for a time passes.
//! `DATABASE_URL`-gated.

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::as_of::{Start, reconstruct_from, with_asserted_in};
use crate::audit::list_audit_rows;
use crate::claims::ClaimRead;
use crate::compiled_differential::test_pool;
use crate::history::HistoryCheck;
use crate::replay::{Replay, Table, Upkeep};
use crate::testing::{activate_in_chunks_of, key_claims_by_value, reset_before_activation};
use crate::verify::{VerifyOutcome, verify_replay};

const HISTORIES: u64 = 60;
const DIGITS: [&str; 8] = ["1", "1.0", "1.00", "2", "2.0", "0", "0.0", "10"];

/// A row of the table: predicate, key, figure as written, admitter.
type Row = (&'static str, String, &'static str, Uuid);

#[derive(Clone, Default)]
struct Model {
    /// In the order they came.
    rows: Vec<Row>,
    by_value: bool,
    ever_twice: bool,
}

fn figure(digits: &str) -> &str {
    if digits.contains('.') {
        digits.trim_end_matches('0').trim_end_matches('.')
    } else {
        digits
    }
}

impl Model {
    fn insert(&mut self, row: Row) -> bool {
        let same = |r: &&Row| r.0 == row.0 && r.1 == row.1 && figure(r.2) == figure(row.2);
        let claims = self.rows.iter().filter(same);
        let held = claims.clone().any(|r| self.by_value || r.2 == row.2);
        if !held {
            self.ever_twice |= claims.count() > 0;
            self.rows.push(row);
        }
        !held
    }

    /// One row for each claim, the one that came first.
    fn claims(&self) -> Vec<Row> {
        let mut firsts: Vec<Row> = Vec::new();
        for row in &self.rows {
            let same = |r: &Row| r.0 == row.0 && r.1 == row.1 && figure(r.2) == figure(row.2);
            if !firsts.iter().any(same) {
                firsts.push(row.clone());
            }
        }
        firsts
    }
}

pub(crate) struct Dice(pub(crate) u64);

impl Dice {
    pub(crate) fn roll(&mut self, sides: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % sides as u64) as usize
    }

    fn id(&mut self) -> Uuid {
        let half = |dice: &mut Dice| dice.roll(u32::MAX as usize) as u128;
        let parts = [half(self), half(self), half(self), half(self)];
        uuid::Builder::from_random_bytes(
            parts
                .iter()
                .fold(0, |id, part| id << 32 | part)
                .to_be_bytes(),
        )
        .into_uuid()
    }
}

fn args(key: &str, digits: &str) -> Value {
    json!([{ "type": "subject", "value": key }, { "type": "decimal", "value": digits }])
}

/// One act: what it drops and admits is run against the table, and the row
/// the binary of that day would have logged is written.
async fn act(pool: &PgPool, model: &mut Model, dice: &mut Dice, n: i64, semantics: Option<i64>) {
    let id = dice.id();
    let mut dropped: Vec<Row> = Vec::new();
    for _ in 0..dice.roll(3) {
        if !model.rows.is_empty() {
            let at = dice.roll(model.rows.len());
            dropped.push(model.rows.remove(at));
        }
    }
    let admitted: Vec<Row> = (0..dice.roll(4))
        .map(|_| {
            let predicate = ["Price", "Volume"][dice.roll(2)];
            let key = format!("k{}", dice.roll(2));
            (predicate, key, DIGITS[dice.roll(DIGITS.len())], id)
        })
        .collect();

    let mut operations = Vec::new();
    let mut tx = pool.begin().await.unwrap();
    for (predicate, key, digits, _) in &dropped {
        let gone = sqlx::query(
            "DELETE FROM morpholog.claims WHERE predicate_name = $1 AND arguments = $2",
        )
        .bind(predicate)
        .bind(args(key, digits))
        .execute(&mut *tx)
        .await
        .unwrap();
        assert_eq!(
            gone.rows_affected(),
            1,
            "the table lacks a row of the model"
        );
        operations.push(json!({ "op": "del", "predicate": predicate, "args": args(key, digits) }));
    }
    for row in &admitted {
        let (predicate, key, digits, by) = row;
        let came = sqlx::query(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             VALUES ($1, $2, $3) ON CONFLICT (predicate_name, arguments_hash) DO NOTHING",
        )
        .bind(predicate)
        .bind(args(key, digits))
        .bind(by)
        .execute(&mut *tx)
        .await
        .unwrap();
        let came = came.rows_affected() == 1;
        assert_eq!(model.insert(row.clone()), came, "{row:?}: model and table");
        let op = if came { "ins" } else { "noop" };
        operations.push(json!({ "op": op, "predicate": predicate, "args": args(key, digits) }));
    }
    let listed = |rows: &[Row]| -> Value {
        rows.iter()
            .map(|(p, key, digits, _)| json!({ "predicate": p, "args": args(key, digits) }))
            .collect()
    };
    sqlx::query(
        "INSERT INTO morpholog.audit (
             transition_id, transformation_name, arguments, actor, invariant_epoch,
             invariants_checked, asserted_claims, retracted_claims, emitted_intents,
             attestation, parameters, model_hash, semantics_version, drawn_subjects,
             operations, committed_at)
         VALUES ($1, 'set_prices', '[]', '{\"type\": \"subject\", \"value\": \"w\"}', 1, '[]',
             $2, $3, '[]', '{\"mode\": \"gateway\", \"authenticated_by\": \"w\"}', '[]',
             'sha256:' || repeat('d', 64), $4, '[]', $5,
             timestamptz '2026-01-01' + $6 * interval '1 second')",
    )
    .bind(id)
    .bind(listed(&admitted))
    .bind(listed(&dropped))
    .bind(semantics.unwrap_or(9))
    .bind(semantics.map(|_| Value::from(operations)))
    .bind(n)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// Rows as text, in one order.
fn text(reads: &[ClaimRead]) -> Vec<String> {
    let mut rows: Vec<String> = reads
        .iter()
        .map(|r| {
            let args = serde_json::to_value(&r.claim.args).unwrap();
            format!("{} {args} {}", r.claim.predicate, r.asserted_in)
        })
        .collect();
    rows.sort();
    rows
}

fn model_text(rows: &[Row]) -> Vec<String> {
    let mut rows: Vec<String> = rows
        .iter()
        .map(|(p, key, digits, by)| format!("{p} {} {by}", args(key, digits)))
        .collect();
    rows.sort();
    rows
}

async fn history(pool: &PgPool, seed: u64) -> Model {
    let mut dice = Dice(seed);
    reset_before_activation(pool).await.unwrap();
    let mut model = Model::default();
    // What the model held after each row of the log, its control rows
    // included.
    let mut places: Vec<Model> = Vec::new();
    let mut n = 0;
    for _ in 0..dice.roll(6) {
        act(pool, &mut model, &mut dice, n, None).await;
        places.push(model.clone());
        n += 1;
    }
    activate_in_chunks_of(pool, 1 + dice.roll(4)).await.unwrap();
    let written: i64 = sqlx::query_scalar("SELECT count(*) FROM morpholog.audit")
        .fetch_one(pool)
        .await
        .unwrap();
    places.resize(written as usize, model.clone());
    for _ in 0..dice.roll(7) {
        act(pool, &mut model, &mut dice, n, Some(9 + dice_bit(seed, n))).await;
        places.push(model.clone());
        n += 1;
    }
    key_claims_by_value(pool).await.unwrap();
    model.rows = model.claims();
    model.by_value = true;
    for _ in 0..dice.roll(6) {
        act(pool, &mut model, &mut dice, n, Some(11)).await;
        places.push(model.clone());
        n += 1;
    }

    let live = sqlx::query_as::<_, (String, Value, Uuid)>(
        "SELECT predicate_name, arguments, asserted_in FROM morpholog.claims",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut live: Vec<String> = live
        .iter()
        .map(|(p, a, by)| format!("{p} {a} {by}"))
        .collect();
    live.sort();
    assert_eq!(
        live,
        model_text(&model.rows),
        "seed {seed}: the table itself"
    );

    every_route_gives(pool, seed, &mut dice, &places).await;

    match (
        verify_replay(pool, &mut |_| {}).await.unwrap(),
        model.ever_twice,
    ) {
        (VerifyOutcome::Consistent { .. }, false) | (VerifyOutcome::Respelt { .. }, true) => {}
        (found, twice) => panic!("seed {seed}: held twice {twice}, and verify says {found:?}"),
    }
    model
}

/// Either version of the binaries that kept claims by text.
fn dice_bit(seed: u64, n: i64) -> i64 {
    (seed as i64 + n) % 2
}

async fn every_route_gives(pool: &PgPool, seed: u64, dice: &mut Dice, places: &[Model]) {
    let rows = list_audit_rows(pool).await.unwrap();
    assert_eq!(rows.len(), places.len());

    // Over rows in memory: a pack, a rehearsal, a receipt and a score.
    let mut folds = [Upkeep::Ordinary, Upkeep::Replay].map(Replay::new);
    let mut check = HistoryCheck::default();
    for (at, (row, model)) in rows.iter().zip(places).enumerate() {
        check.push(row).unwrap();
        let chunk = row.transformation_name.as_str() == crate::activation::BASELINE;
        for fold in &mut folds {
            fold.apply(&row.effect());
            if chunk {
                continue;
            }
            let place = format!("seed {seed}, row {at}");
            let all = fold.table.lacking(&Table::default());
            assert_eq!(text(&all), model_text(&model.rows), "{place}: every row");
            let state = with_asserted_in(fold);
            assert_eq!(
                text(&state),
                model_text(&model.claims()),
                "{place}: the state"
            );
        }
        if chunk {
            continue;
        }
        if dice.roll(3) == 0 {
            crate::snapshots::build_state_snapshot(pool, row.transition_id)
                .await
                .unwrap();
        }
    }
    let verdict = check.finish();
    assert!(
        verdict.conflicts.is_empty(),
        "seed {seed}: {:?}",
        verdict.conflicts
    );
    assert!(verdict.legacy_disagreement.is_none(), "seed {seed}");
    assert_eq!(
        text(&verdict.table.lacking(&Table::default())),
        model_text(&places.last().map(|m| m.rows.clone()).unwrap_or_default())
    );

    // From the database: from the first row, and from the nearest snapshot.
    let mut conn = pool.acquire().await.unwrap();
    for (row, model) in rows.iter().zip(places) {
        if row.transformation_name.as_str() == crate::activation::BASELINE {
            continue;
        }
        for scope in [None, Some(["Price".to_string()])] {
            let scope = scope.as_ref().map(<[String; 1]>::as_slice);
            let mut want = model.claims();
            want.retain(|r| scope.is_none() || r.0 == "Price");
            let mut found = Vec::new();
            for start in [Start::Beginning, Start::Snapshot] {
                let id = row.transition_id;
                let replay = reconstruct_from(&mut conn, start, id, scope, None)
                    .await
                    .unwrap();
                let reads = with_asserted_in(&replay);
                assert_eq!(
                    text(&reads),
                    model_text(&want),
                    "seed {seed}: {start:?} at {id}"
                );
                found.push(serde_json::to_string(&reads).unwrap());
            }
            assert_eq!(found[0], found[1], "seed {seed}: the order of the claims");
        }
    }
}

#[tokio::test]
async fn every_route_rebuilds_the_table_the_model_kept() {
    let pool = test_pool().await;
    let (mut twice, mut last) = (0, 0);
    for seed in 0..HISTORIES {
        let model = history(&pool, seed).await;
        twice += usize::from(model.ever_twice);
        last += model.rows.len();
    }
    assert!(
        twice > 20 && last > 60,
        "the histories say little: {twice}, {last}"
    );
    crate::testing::reset_database(&pool).await.unwrap();
}
