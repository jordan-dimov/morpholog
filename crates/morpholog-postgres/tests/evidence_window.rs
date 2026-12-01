//! Windowed evidence packs end to end: export the interval between two real
//! checkpoints and verify it offline, as a regulator holding the prior
//! period's anchor would. The attacker holds the file and edits the pack's
//! JSON.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_postgres::{
    Checkpoint, PgPool, WindowEvidencePack, WindowStart, WindowVerification, export_window,
    verify_window,
};

mod common;
use common::{reset_db, test_pool};

/// Commit two entries, checkpoint (the prior period's anchor), commit two
/// more, checkpoint again (the window end), and export `[from, to)`.
async fn window_q1_q2(pool: &PgPool, tag: &str) -> (WindowEvidencePack, Checkpoint, Checkpoint) {
    for i in 0..2 {
        common::commit_entry(pool, &format!("{tag}_q1_{i}")).await;
    }
    let q1 = common::make_checkpoint(pool).await; // tree_size 2
    for i in 0..2 {
        common::commit_entry(pool, &format!("{tag}_q2_{i}")).await;
    }
    let q2 = common::make_checkpoint(pool).await; // tree_size 4
    let pack = export_window(
        pool,
        WindowStart::TreeSize(q1.tree_size),
        Some(q2.tree_size),
    )
    .await
    .unwrap();
    (pack, q1, q2)
}

#[tokio::test]
async fn a_window_extends_its_anchor_and_includes_its_rows() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let (pack, q1, _q2) = window_q1_q2(&pool, "ok").await;

    assert_eq!(pack.manifest.from_tree_size, 2);
    assert_eq!(pack.manifest.to_tree_size, 4);
    assert_eq!(pack.rows.len(), 2);
    assert_eq!(pack.inclusion_proofs.len(), 2);

    // Offline, no pool: intact, and intact against the prior anchor.
    assert!(matches!(
        verify_window(&pack, None).unwrap(),
        WindowVerification::Intact {
            from_tree_size: 2,
            to_tree_size: 4,
            rows: 2,
            anchor: None,
        }
    ));
    // The evidence names the anchor compared, the older checkpoint, never
    // the window's later head.
    match verify_window(&pack, Some(&q1)).unwrap() {
        WindowVerification::Intact {
            anchor: Some(anchor),
            ..
        } => {
            assert_eq!(anchor.tree_size, 2);
            assert_eq!(anchor.checkpoint_hash, q1.checkpoint_hash);
        }
        other => panic!("expected an anchored intact window, got {other:?}"),
    }
}

#[tokio::test]
async fn a_tampered_window_row_is_caught_by_inclusion_not_consistency() {
    // The consistency proof stays genuine, yet editing a window row's body
    // fails its inclusion proof. Consistency alone would never catch it.
    let pool = test_pool().await;
    reset_db(&pool).await;
    let (pack, _q1, _q2) = window_q1_q2(&pool, "tamper").await;

    let tampered = common::edit_json(&pack, |v| {
        v["rows"][0]["transformation_name"] = serde_json::json!("tampered");
    });
    assert!(matches!(
        verify_window(&tampered, None).unwrap(),
        WindowVerification::RowNotIncluded { .. }
    ));
}

#[tokio::test]
async fn a_corrupted_consistency_proof_is_an_inconsistent_extension() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let (pack, _q1, _q2) = window_q1_q2(&pool, "incon").await;

    let broken = common::edit_json(&pack, |v| {
        v["consistency_proof"][0] = serde_json::json!(
            "sha256:0000000000000000000000000000000000000000000000000000000000000000"
        );
    });
    assert!(matches!(
        verify_window(&broken, None).unwrap(),
        WindowVerification::InconsistentExtension {
            from_tree_size: 2,
            to_tree_size: 4
        }
    ));
}

#[tokio::test]
async fn a_forged_anchor_is_an_anchor_mismatch() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let (pack, _q1, _q2) = window_q1_q2(&pool, "anchor").await;

    // The pack's internal proof verifies, but the prior anchor the regulator
    // holds does not match the pack's from-checkpoint - a coordinated rewrite.
    let forged = Checkpoint {
        tree_size: 2,
        root_hash: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
            .parse()
            .unwrap(),
        prev_checkpoint_hash: None,
        checkpoint_hash: format!("sha256:{}", "f".repeat(64)).parse().unwrap(),
        signatures: Vec::new(),
        witnesses: Vec::new(),
    };
    assert!(matches!(
        verify_window(&pack, Some(&forged)).unwrap(),
        WindowVerification::AnchorMismatch { tree_size: 2, .. }
    ));
}

#[tokio::test]
async fn export_refuses_a_window_with_an_unknown_endpoint() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    for i in 0..2 {
        common::commit_entry(&pool, &format!("end_{i}")).await;
    }
    common::make_checkpoint(&pool).await; // only checkpoint, tree_size 2

    // `from` is not an existing checkpoint.
    assert!(matches!(
        export_window(&pool, WindowStart::TreeSize(1), Some(2)).await,
        Err(morpholog_postgres::PgError::NoCheckpoint)
    ));
    // `to` is not an existing checkpoint.
    assert!(matches!(
        export_window(&pool, WindowStart::TreeSize(2), Some(99)).await,
        Err(morpholog_postgres::PgError::NoCheckpoint)
    ));
    // `from` is not strictly before `to` (latest == from here).
    assert!(matches!(
        export_window(&pool, WindowStart::TreeSize(2), None).await,
        Err(morpholog_postgres::PgError::InvalidState(_))
    ));
}

#[tokio::test]
async fn export_from_a_diverged_anchor_refuses() {
    // If the stored start checkpoint no longer matches the anchor the
    // operator holds (`--from-anchor`), export must refuse.
    let pool = test_pool().await;
    reset_db(&pool).await;
    let (_pack, q1, q2) = window_q1_q2(&pool, "div").await;

    // The genuine anchor exports fine.
    assert!(
        export_window(&pool, WindowStart::Anchor(q1.clone()), Some(q2.tree_size))
            .await
            .is_ok()
    );

    // An anchor at the same size but a different tree head is refused.
    let forged = Checkpoint {
        tree_size: q1.tree_size,
        root_hash: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
            .parse()
            .unwrap(),
        prev_checkpoint_hash: None,
        checkpoint_hash: format!("sha256:{}", "f".repeat(64)).parse().unwrap(),
        signatures: Vec::new(),
        witnesses: Vec::new(),
    };
    assert!(matches!(
        export_window(&pool, WindowStart::Anchor(forged), Some(q2.tree_size)).await,
        Err(morpholog_postgres::PgError::AnchorDivergedFromStart { tree_size }) if tree_size == q1.tree_size
    ));
}
