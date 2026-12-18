//! Integration tests for the outbox lease helpers
//! (`claim_pending_outbox_row`, `release_outbox_claim`; doctrine in
//! `docs/outbox-sketch.md`). The state-changing helpers are tested in
//! `outbox_helpers.rs`.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use jiff_sqlx::ToSqlx;
use morpholog_examples::double_entry_ledger;
use morpholog_postgres::{
    OutboxStatus, OutboxUpdate, PgError, PgPool, PgProposalOutcome, begin_compensation,
    claim_pending_outbox_row, mark_outbox_delivered, mark_outbox_failed, release_outbox_claim,
};
use uuid::Uuid;

mod common;
use common::{dec, subj};
use common::{reset_db, test_pool};

// ============================================================
// Test infrastructure
// ============================================================

/// Commit one ledger entry with the supplied `entry_id` and return
/// the resulting outbox row's `intent_id`. The row is in
/// `status='pending'`, no lease held, no `next_attempt_at`.
async fn enqueue_pending(pool: &PgPool, entry_id: &str) -> Uuid {
    let outcome = common::propose_pg_with_test_actor(
        pool,
        &common::pg_program(double_entry_ledger::program()),
        &double_entry_ledger::post_simple_entry(),
        vec![
            subj(entry_id),
            subj("d_2026_05_17"),
            subj("p_lease"),
            subj(&format!("account_cash_{entry_id}")),
            subj(&format!("account_revenue_{entry_id}")),
            dec(100),
        ],
    )
    .await
    .unwrap();
    match outcome {
        PgProposalOutcome::Committed { transition_id, .. } => transition_id,
        PgProposalOutcome::Rejected { reason, .. } => panic!("setup rejected: {reason}"),
    };
    // post_simple_entry emits one intent per call, so its intent_id
    // is the latest pending row for this transition.
    let (intent_id,): (Uuid,) = sqlx::query_as(
        "SELECT intent_id FROM morpholog.outbox
         ORDER BY enqueued_at DESC LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    intent_id
}

/// Set next_attempt_at on a pending row, as if its backoff has not
/// elapsed.
async fn set_next_attempt_at(pool: &PgPool, intent_id: Uuid, when: Timestamp) {
    sqlx::query("UPDATE morpholog.outbox SET next_attempt_at=$2 WHERE intent_id=$1")
        .bind(intent_id)
        .bind(when.to_sqlx())
        .execute(pool)
        .await
        .unwrap();
}

/// Force a row into in_progress with an expired lease, as if its worker
/// crashed mid-delivery.
async fn force_expired_lease(pool: &PgPool, intent_id: Uuid, worker_id: &str) {
    sqlx::query(
        "UPDATE morpholog.outbox
         SET status='in_progress',
             locked_by=$2,
             lock_expires_at=now() - interval '1 second'
         WHERE intent_id=$1",
    )
    .bind(intent_id)
    .bind(worker_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn row_status_and_lease(pool: &PgPool, intent_id: Uuid) -> (String, Option<String>) {
    sqlx::query_as("SELECT status, locked_by FROM morpholog.outbox WHERE intent_id=$1")
        .bind(intent_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Run a held lease out, as if its worker died before recording an outcome.
async fn expire_lease(pool: &PgPool, intent_id: Uuid) {
    sqlx::query(
        "UPDATE morpholog.outbox SET lock_expires_at=now() - interval '1 second'
         WHERE intent_id=$1",
    )
    .bind(intent_id)
    .execute(pool)
    .await
    .unwrap();
}

/// The row's `(lease_count, attempt_count)`.
async fn leases_and_attempts(pool: &PgPool, intent_id: Uuid) -> (i32, i32) {
    sqlx::query_as("SELECT lease_count, attempt_count FROM morpholog.outbox WHERE intent_id=$1")
        .bind(intent_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

const INTENT_TYPE: &str = "JournalEntryPosted";
const LEASE: Duration = Duration::from_secs(30);

// ============================================================
// Tests
// ============================================================

#[tokio::test]
async fn claim_returns_first_pending_row_and_sets_lease() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let enqueued = enqueue_pending(&pool, "entry_001").await;

    let claimed = claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, Timestamp::now())
        .await
        .unwrap()
        .expect("must return Some when a pending row is available");

    assert_eq!(claimed.intent_id, enqueued);
    assert_eq!(claimed.status, morpholog_postgres::OutboxStatus::InProgress);
    assert_eq!(claimed.locked_by, Some("worker_a".to_string()));
    let lease_until = claimed
        .lock_expires_at
        .expect("lock_expires_at must be populated");
    assert!(
        lease_until > Timestamp::now(),
        "lease must be in the future, got {lease_until}"
    );
    assert!(
        lease_until.duration_since(Timestamp::now()) <= SignedDuration::from_secs(31),
        "lease must be roughly the requested duration, got {} seconds",
        lease_until.duration_since(Timestamp::now()).as_secs()
    );
}

#[tokio::test]
async fn claim_returns_none_when_no_pending_row_exists() {
    let pool = test_pool().await;
    reset_db(&pool).await;

    let claimed = claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, Timestamp::now())
        .await
        .unwrap();
    assert!(
        claimed.is_none(),
        "must return None when the outbox is empty"
    );
}

#[tokio::test]
async fn claim_respects_intent_type_filter() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let _enqueued = enqueue_pending(&pool, "entry_001").await;

    // The pending row's intent_type is JournalEntryPosted; a worker
    // dedicated to a different intent_type must not pick it up.
    let claimed = claim_pending_outbox_row(
        &pool,
        "worker_wire",
        "WireTransferRequested",
        LEASE,
        Timestamp::now(),
    )
    .await
    .unwrap();
    assert!(
        claimed.is_none(),
        "worker filtering on a different intent_type must not claim the row"
    );
}

#[tokio::test]
async fn claim_returns_oldest_pending_row_first() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let first = enqueue_pending(&pool, "entry_001").await;
    // A small gap so the second row's enqueued_at is later.
    tokio::time::sleep(Duration::from_millis(15)).await;
    let _second = enqueue_pending(&pool, "entry_002").await;

    let claimed = claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, Timestamp::now())
        .await
        .unwrap()
        .expect("must return the oldest pending row");
    assert_eq!(
        claimed.intent_id, first,
        "must claim the earlier-enqueued row first"
    );
}

#[tokio::test]
async fn claim_skips_row_with_future_next_attempt_at() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let intent_id = enqueue_pending(&pool, "entry_001").await;
    // Simulate a row that was tried, failed transiently, and
    // scheduled to retry well in the future.
    set_next_attempt_at(
        &pool,
        intent_id,
        Timestamp::now() + SignedDuration::from_hours(1),
    )
    .await;

    let claimed = claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, Timestamp::now())
        .await
        .unwrap();
    assert!(
        claimed.is_none(),
        "row whose retry is scheduled in the future must not be claimable yet"
    );
}

#[tokio::test]
async fn claim_reclaims_row_whose_lease_has_expired() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let intent_id = enqueue_pending(&pool, "entry_001").await;
    force_expired_lease(&pool, intent_id, "worker_crashed").await;

    let claimed = claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, Timestamp::now())
        .await
        .unwrap()
        .expect("expired-lease row must be reclaimable");
    assert_eq!(claimed.intent_id, intent_id);
    assert_eq!(claimed.locked_by, Some("worker_a".to_string()));
    assert_eq!(
        claimed.status,
        morpholog_postgres::OutboxStatus::InProgress,
        "row remains in_progress; lease just moved to the new worker"
    );
    let lease_until = claimed.lock_expires_at.unwrap();
    assert!(
        lease_until > Timestamp::now(),
        "reclaim must set a fresh future lease, not preserve the expired one"
    );
}

#[tokio::test]
async fn release_returns_row_to_pending_and_clears_lease() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let intent_id = enqueue_pending(&pool, "entry_001").await;
    let _claimed =
        claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, Timestamp::now())
            .await
            .unwrap()
            .expect("claim must succeed");

    let result = release_outbox_claim(&pool, intent_id, "worker_a")
        .await
        .unwrap();
    assert_eq!(result, OutboxUpdate::Applied);

    let (status, locked_by) = row_status_and_lease(&pool, intent_id).await;
    assert_eq!(status, "pending", "row must return to pending");
    assert!(locked_by.is_none(), "lease must be cleared");

    // And the row is once again claimable by a different worker.
    let reclaimed =
        claim_pending_outbox_row(&pool, "worker_b", INTENT_TYPE, LEASE, Timestamp::now())
            .await
            .unwrap()
            .expect("released row must be re-claimable");
    assert_eq!(reclaimed.intent_id, intent_id);
    assert_eq!(reclaimed.locked_by, Some("worker_b".to_string()));
}

#[tokio::test]
async fn claim_rejects_sub_second_lease_duration() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    // The pending row is irrelevant: validation happens before any SQL.
    let _ = enqueue_pending(&pool, "entry_001").await;

    // A zero-length lease would expire before the worker could call
    // mark_*, so the row could never be updated.
    let zero = claim_pending_outbox_row(
        &pool,
        "worker_a",
        INTENT_TYPE,
        Duration::ZERO,
        Timestamp::now(),
    )
    .await
    .expect_err("zero-second lease must be rejected explicitly");
    assert!(matches!(zero, PgError::InvalidState(_)));

    // Sub-second durations get truncated by as_secs() to 0 and are
    // also rejected.
    let half = claim_pending_outbox_row(
        &pool,
        "worker_a",
        INTENT_TYPE,
        Duration::from_millis(500),
        Timestamp::now(),
    )
    .await
    .expect_err("sub-second lease must be rejected explicitly");
    assert!(matches!(half, PgError::InvalidState(_)));
}

#[tokio::test]
async fn release_returns_lease_lost_when_worker_does_not_hold_lease() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let intent_id = enqueue_pending(&pool, "entry_001").await;
    let _claimed =
        claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, Timestamp::now())
            .await
            .unwrap()
            .expect("claim must succeed");

    let result = release_outbox_claim(&pool, intent_id, "worker_b_imposter")
        .await
        .unwrap();
    assert_eq!(result, OutboxUpdate::LeaseLost);

    // Row remains in_progress under worker_a's lease.
    let (status, locked_by) = row_status_and_lease(&pool, intent_id).await;
    assert_eq!(status, "in_progress");
    assert_eq!(locked_by, Some("worker_a".to_string()));
}

#[tokio::test]
async fn claim_before_excludes_rows_scheduled_after_the_boundary() {
    // Only rows with next_attempt_at <= claim_before are eligible, even
    // if the clock has passed a later row's next_attempt_at by query
    // time. This stops a drain looping on sub-second retries.
    let pool = test_pool().await;
    reset_db(&pool).await;
    let intent_id = enqueue_pending(&pool, "entry_001").await;

    // Schedule the row for "now plus a tiny window".
    let scheduled = Timestamp::now() + SignedDuration::from_millis(50);
    sqlx::query("UPDATE morpholog.outbox SET next_attempt_at = $1 WHERE intent_id = $2")
        .bind(scheduled.to_sqlx())
        .bind(intent_id)
        .execute(&pool)
        .await
        .unwrap();

    // The pass started just before that schedule, so the claim returns
    // None even if the clock has moved on by query time.
    let pass_start = scheduled - SignedDuration::from_millis(1);
    let claimed = claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, pass_start)
        .await
        .unwrap();
    assert!(
        claimed.is_none(),
        "row scheduled after pass_start must not be claimable in this pass; got {claimed:?}"
    );

    // With a later pass_start (after the schedule), the same row
    // is claimable.
    let claimed = claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, scheduled)
        .await
        .unwrap()
        .expect("row scheduled at-or-before pass_start must be claimable");
    assert_eq!(claimed.intent_id, intent_id);
}

/// The window #736 found: a worker leases a row, its effect may reach the
/// receiver, and it dies before recording an outcome. Another worker then
/// delivers it. The row shows two leases for its one recorded attempt.
#[tokio::test]
async fn a_lease_that_ran_out_and_its_redelivery_count_two_leases_and_one_attempt() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let intent_id = enqueue_pending(&pool, "entry_001").await;
    assert_eq!(leases_and_attempts(&pool, intent_id).await, (0, 0));

    let first = claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, Timestamp::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((first.lease_count, first.attempt_count), (1, 0));
    assert_eq!(first.status, OutboxStatus::InProgress, "a lease still held");

    expire_lease(&pool, intent_id).await;
    let second = claim_pending_outbox_row(&pool, "worker_b", INTENT_TYPE, LEASE, Timestamp::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.lease_count, 2);
    assert_eq!(
        mark_outbox_delivered(&pool, intent_id, "worker_b")
            .await
            .unwrap(),
        OutboxUpdate::Applied
    );
    assert_eq!(leases_and_attempts(&pool, intent_id).await, (2, 1));
}

/// A lease given back at shutdown was still taken: it counts, and the
/// claim after it counts again. Releasing records no attempt.
#[tokio::test]
async fn a_released_lease_counts_and_so_does_the_claim_after_it() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let intent_id = enqueue_pending(&pool, "entry_001").await;
    claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, Timestamp::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        release_outbox_claim(&pool, intent_id, "worker_a")
            .await
            .unwrap(),
        OutboxUpdate::Applied
    );
    assert_eq!(leases_and_attempts(&pool, intent_id).await, (1, 0));

    let again = claim_pending_outbox_row(&pool, "worker_b", INTENT_TYPE, LEASE, Timestamp::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((again.lease_count, again.attempt_count), (2, 0));
}

/// Compensation is a later stage with its own lease; the count is of
/// delivery leases only.
#[tokio::test]
async fn a_compensation_lease_is_not_counted() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let intent_id = enqueue_pending(&pool, "entry_001").await;
    claim_pending_outbox_row(&pool, "worker_a", INTENT_TYPE, LEASE, Timestamp::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        mark_outbox_failed(&pool, intent_id, "worker_a", "refused")
            .await
            .unwrap(),
        OutboxUpdate::Applied
    );
    let compensating = begin_compensation(&pool, intent_id, "compensator", LEASE)
        .await
        .unwrap()
        .expect("a failed row can be compensated");
    assert_eq!(compensating.status, OutboxStatus::CompensationInProgress);
    assert_eq!(compensating.lease_count, 1);
    assert_eq!(leases_and_attempts(&pool, intent_id).await, (1, 1));
}

/// Workers racing for one row: only the claim that takes it counts.
#[tokio::test]
async fn of_workers_racing_for_one_row_only_the_winner_counts() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let intent_id = enqueue_pending(&pool, "entry_001").await;
    let racers: Vec<_> = (0..8)
        .map(|i| {
            let pool = pool.clone();
            tokio::spawn(async move {
                claim_pending_outbox_row(
                    &pool,
                    &format!("worker_{i}"),
                    INTENT_TYPE,
                    LEASE,
                    Timestamp::now(),
                )
                .await
                .unwrap()
            })
        })
        .collect();
    let mut won = 0;
    for racer in racers {
        won += usize::from(racer.await.unwrap().is_some());
    }
    assert_eq!(won, 1);
    assert_eq!(leases_and_attempts(&pool, intent_id).await, (1, 0));
}
