//! Integration tests for the verified-revenue example
//! (`examples/02_verified_revenue/`).
//!
//! Two patterns in one programme:
//!
//! - **Restatement.** A verifier corrects a figure: the
//!   `CurrentVerification` pointer moves, `Supersedes` records the
//!   lineage, standing on the old figure is withdrawn, and past
//!   decisions survive.
//!
//! - **Admissibility for purpose.** Two authorities grant standing for
//!   different decisions on the same figure. Standing can be revoked;
//!   the figure never changes, and past decisions survive.

mod common;
use std::sync::OnceLock;

use common::{Example, dec, has_claim, refused_by, subj};
use morpholog_core::{Outcome, State};
use morpholog_examples::verified_revenue;

fn ex() -> &'static Example {
    static EX: OnceLock<Example> = OnceLock::new();
    EX.get_or_init(|| Example::new(&verified_revenue::program()))
}

fn asset() -> morpholog_core::EvalValue {
    subj("asset_a")
}

fn period() -> morpholog_core::EvalValue {
    subj("p_2026_04")
}

fn admit_iv(state: State, amount: i64, ver: &str) -> State {
    ex().must_accept(
        &verified_revenue::admit_independent_verification(),
        vec![asset(), period(), dec(amount), subj(ver)],
        state,
    )
}

fn grant(state: State, ver: &str, purpose: &str, authority: &str, grant_id: &str) -> State {
    ex().must_accept(
        &verified_revenue::grant_standing(),
        vec![subj(ver), subj(purpose), subj(authority), subj(grant_id)],
        state,
    )
}

// ============================================================
// Restatement pattern
// ============================================================

#[test]
fn admit_then_correct_preserves_history_and_moves_pointer() {
    // Admit 91, then correct to 88. The original figure stays admitted;
    // the pointer moves and Supersedes records the lineage.
    let pre = admit_iv(State::default(), 91, "ver_001");
    let post = ex().must_accept(
        &verified_revenue::correct_independent_verification(),
        vec![asset(), period(), dec(88), subj("ver_002"), subj("ver_001")],
        pre,
    );

    // Both verifications in admitted state.
    assert!(has_claim(
        &post,
        "IndependentlyVerifiedRevenue",
        &[asset(), period(), dec(91), subj("ver_001")],
    ));
    assert!(has_claim(
        &post,
        "IndependentlyVerifiedRevenue",
        &[asset(), period(), dec(88), subj("ver_002")],
    ));
    // Lineage recorded.
    assert!(has_claim(
        &post,
        "Supersedes",
        &[subj("ver_002"), subj("ver_001")],
    ));
    // Pointer moved.
    assert!(has_claim(
        &post,
        "CurrentVerification",
        &[asset(), period(), subj("ver_002")],
    ));
    assert!(!has_claim(
        &post,
        "CurrentVerification",
        &[asset(), period(), subj("ver_001")],
    ));
}

#[test]
fn a_correction_extends_only_an_admitted_figure_not_yet_corrected() {
    let correct = |amount: i64, new: &str, prior: &str| {
        vec![asset(), period(), dec(amount), subj(new), subj(prior)]
    };
    // A figure that was never admitted cannot be corrected.
    let reason = ex().must_reject(
        &verified_revenue::correct_independent_verification(),
        correct(88, "ver_002", "ver_phantom"),
        &State::default(),
    );
    refused_by(&reason, "prior_figure_exists");
    let pre = admit_iv(State::default(), 91, "ver_001");
    let pre = ex().must_accept(
        &verified_revenue::correct_independent_verification(),
        correct(88, "ver_002", "ver_001"),
        pre,
    );
    // Neither the same correction replayed, which would change no claim
    // but send its notice again, nor a fork of the chain is admitted.
    for args in [
        correct(88, "ver_002", "ver_001"),
        correct(85, "ver_003", "ver_001"),
    ] {
        let reason = ex().must_reject(
            &verified_revenue::correct_independent_verification(),
            args,
            &pre,
        );
        refused_by(&reason, "prior_figure_not_yet_superseded");
    }
    // Nor does an old figure come back as its successor's correction, or a
    // figure as its own: the chain would loop, and could never be corrected
    // again.
    for args in [
        correct(91, "ver_001", "ver_002"),
        correct(88, "ver_002", "ver_002"),
    ] {
        let reason = ex().must_reject(
            &verified_revenue::correct_independent_verification(),
            args,
            &pre,
        );
        refused_by(&reason, "new_figure_id_unused");
    }
}

#[test]
fn second_admission_against_existing_current_is_rejected() {
    // An (asset, period) has at most one current verification; replacing
    // it goes through correct_independent_verification.
    let pre = admit_iv(State::default(), 91, "ver_001");
    ex().must_reject(
        &verified_revenue::admit_independent_verification(),
        vec![asset(), period(), dec(95), subj("ver_002")],
        &pre,
    );
    // Another asset's figure is admitted under its own id, never under
    // ver_001: a standing granted on ver_001 must not reach it.
    let other = |ver: &str| vec![subj("asset_b"), period(), dec(50), subj(ver)];
    let reason = ex().must_reject(
        &verified_revenue::admit_independent_verification(),
        other("ver_001"),
        &pre,
    );
    refused_by(
        &reason,
        "independently_verified_revenue_unique_by_verification_id",
    );
    ex().must_accept(
        &verified_revenue::admit_independent_verification(),
        other("ver_b_001"),
        pre,
    );
}

/// Corrections chain to any depth. Being current is a pointer read, not a
/// walk along the chain, so depth never matters. The one thing refused is a
/// fork: correcting a version already superseded, at any depth.
#[test]
fn correction_chains_run_to_any_depth_and_stale_versions_stay_stale() {
    let mut state = admit_iv(State::default(), 91, "ver_001");
    let chain = ["ver_001", "ver_002", "ver_003", "ver_004", "ver_005"];
    for (depth, pair) in chain.windows(2).enumerate() {
        state = ex().must_accept(
            &verified_revenue::correct_independent_verification(),
            vec![
                asset(),
                period(),
                dec(90 - depth as i64),
                subj(pair[1]),
                subj(pair[0]),
            ],
            state,
        );
    }

    // The pointer sits on the head; every earlier version is admitted
    // history, none is current.
    assert!(has_claim(
        &state,
        "CurrentVerification",
        &[asset(), period(), subj("ver_005")]
    ));
    for pair in chain.windows(2) {
        let (prior, next) = (pair[0], pair[1]);
        assert!(
            !has_claim(
                &state,
                "CurrentVerification",
                &[asset(), period(), subj(prior)]
            ),
            "{prior} must no longer be current"
        );
        assert!(has_claim(&state, "Supersedes", &[subj(next), subj(prior)]));
    }

    // Standing attaches to the head only, whatever the chain's depth.
    for stale in &chain[..4] {
        ex().must_reject(
            &verified_revenue::grant_standing(),
            vec![
                subj(stale),
                subj(verified_revenue::BANK_DEBT_SERVICE),
                subj("credit_committee"),
                subj(&format!("grant_{stale}")),
            ],
            &state,
        );
    }
    let state = grant(
        state,
        "ver_005",
        verified_revenue::BANK_DEBT_SERVICE,
        "credit_committee",
        "grant_head",
    );
    assert!(has_claim(
        &state,
        "AdmissibleFor",
        &[subj("ver_005"), subj(verified_revenue::BANK_DEBT_SERVICE)],
    ));

    // A fork anywhere in the chain is refused: correcting a version that
    // was itself already corrected, whether the first or the third.
    for forked in ["ver_001", "ver_003"] {
        ex().must_reject(
            &verified_revenue::correct_independent_verification(),
            vec![asset(), period(), dec(50), subj("ver_fork"), subj(forked)],
            &state,
        );
    }
    // Correcting the head is not a fork: the chain grows, and standing on
    // the old head is withdrawn while past decisions stand.
    let state = ex().must_accept(
        &verified_revenue::correct_independent_verification(),
        vec![asset(), period(), dec(70), subj("ver_006"), subj("ver_005")],
        state,
    );
    assert!(has_claim(
        &state,
        "CurrentVerification",
        &[asset(), period(), subj("ver_006")]
    ));
    assert!(
        !has_claim(
            &state,
            "AdmissibleFor",
            &[subj("ver_005"), subj(verified_revenue::BANK_DEBT_SERVICE)],
        ),
        "standing on the superseded head is retracted by the correction"
    );
}

// ============================================================
// Standing pattern
// ============================================================

#[test]
fn parallel_standings_coexist_on_same_verification() {
    let pre = admit_iv(State::default(), 91, "ver_001");
    let pre = grant(
        pre,
        "ver_001",
        verified_revenue::BANK_DEBT_SERVICE,
        "credit_committee",
        "grant_bank_001",
    );
    // The investor standing needs its own grant id: one id names one grant.
    let reason = ex().must_reject(
        &verified_revenue::grant_standing(),
        vec![
            subj("ver_001"),
            subj(verified_revenue::INVESTOR_REPORTING),
            subj("investor_relations"),
            subj("grant_bank_001"),
        ],
        &pre,
    );
    refused_by(&reason, "standing_granted_by_unique_by_grant_id");
    let pre = grant(
        pre,
        "ver_001",
        verified_revenue::INVESTOR_REPORTING,
        "investor_relations",
        "grant_inv_001",
    );

    assert!(has_claim(
        &pre,
        "AdmissibleFor",
        &[subj("ver_001"), subj(verified_revenue::BANK_DEBT_SERVICE)],
    ));
    assert!(has_claim(
        &pre,
        "AdmissibleFor",
        &[subj("ver_001"), subj(verified_revenue::INVESTOR_REPORTING)],
    ));

    // A live standing is not granted again, and a decision is recorded
    // once: a replay would change no claim, but would send its notice again.
    let reason = ex().must_reject(
        &verified_revenue::grant_standing(),
        vec![
            subj("ver_001"),
            subj(verified_revenue::BANK_DEBT_SERVICE),
            subj("credit_committee"),
            subj("grant_bank_001"),
        ],
        &pre,
    );
    refused_by(&reason, "standing_not_yet_live");
    for (decide, id, rule) in [
        (
            verified_revenue::admit_debt_service_revenue(),
            "decision_001",
            "decision_not_yet_recorded",
        ),
        (
            verified_revenue::admit_investor_reported_revenue(),
            "report_001",
            "report_not_yet_recorded",
        ),
    ] {
        let args = vec![asset(), period(), dec(91), subj(id), subj("ver_001")];
        let post = ex().must_accept(&decide, args.clone(), pre.clone());
        refused_by(&ex().must_reject(&decide, args, &post), rule);
    }

    // Revoking the two standings takes two revocation ids.
    let revoke = |purpose: &str, id: &str| vec![subj("ver_001"), subj(purpose), subj(id)];
    let pre = ex().must_accept(
        &verified_revenue::revoke_standing(),
        revoke(verified_revenue::BANK_DEBT_SERVICE, "revoke_001"),
        pre,
    );
    let reason = ex().must_reject(
        &verified_revenue::revoke_standing(),
        revoke(verified_revenue::INVESTOR_REPORTING, "revoke_001"),
        &pre,
    );
    refused_by(&reason, "standing_revoked_unique_by_revocation_id");
    ex().must_accept(
        &verified_revenue::revoke_standing(),
        revoke(verified_revenue::INVESTOR_REPORTING, "revoke_002"),
        pre,
    );
}

#[test]
fn decision_admits_only_with_matching_standing() {
    let pre = admit_iv(State::default(), 91, "ver_001");

    // With no bank standing, admit_debt_service_revenue is rejected. The
    // trace shows why: the figure exists (first require held) but the
    // standing does not (second require rejected).
    use morpholog_core::{RequireOutcome, Subject, TraceEntry, TracedProposal, Transition};
    use morpholog_test_support::propose_with_trace;
    let t = verified_revenue::admit_debt_service_revenue();
    let transition = Transition {
        transformation_name: t.name,
        args: vec![
            asset(),
            period(),
            dec(91),
            subj("decision_001"),
            subj("ver_001"),
        ],
        actor: Subject::from("test_actor"),
        decided_at: None,
    };
    let TracedProposal::Completed { outcome, trace } = propose_with_trace(
        &verified_revenue::program(),
        &transition,
        &pre,
        &mut morpholog_test_support::fresh(),
    ) else {
        panic!("expected Completed");
    };
    assert!(matches!(outcome, Outcome::Rejected { .. }));
    let require_outcomes: Vec<(&str, &RequireOutcome)> = trace
        .iter()
        .filter_map(|e| match e {
            TraceEntry::Require {
                expression,
                outcome,
                ..
            } => Some((expression.as_str(), outcome)),
            _ => None,
        })
        .collect();
    let held_verification = require_outcomes.iter().any(|(expr, out)| {
        expr.contains("IndependentlyVerifiedRevenue") && matches!(out, RequireOutcome::Held { .. })
    });
    let rejected_standing = require_outcomes.iter().any(|(expr, out)| {
        expr.contains("AdmissibleFor") && matches!(out, RequireOutcome::Rejected { .. })
    });
    assert!(
        held_verification,
        "expected the IndependentlyVerifiedRevenue gate to hold; trace: {trace:#?}"
    );
    assert!(
        rejected_standing,
        "expected the AdmissibleFor gate to reject; trace: {trace:#?}"
    );

    // Bank grants standing; a decision on the verified 91 admits, and one
    // recording any other amount does not.
    let pre = grant(
        pre,
        "ver_001",
        verified_revenue::BANK_DEBT_SERVICE,
        "credit_committee",
        "grant_001",
    );
    let reason = ex().must_reject(
        &verified_revenue::admit_debt_service_revenue(),
        vec![
            asset(),
            period(),
            dec(95),
            subj("decision_001"),
            subj("ver_001"),
        ],
        &pre,
    );
    refused_by(&reason, "figure_matches");
    let post = ex().must_accept(
        &verified_revenue::admit_debt_service_revenue(),
        vec![
            asset(),
            period(),
            dec(91),
            subj("decision_001"),
            subj("ver_001"),
        ],
        pre,
    );
    assert!(has_claim(
        &post,
        "DebtServiceRevenue",
        &[
            asset(),
            period(),
            dec(91),
            subj("decision_001"),
            subj("ver_001"),
        ],
    ));
}

#[test]
fn investor_standing_does_not_admit_bank_decision() {
    // Bank decision requires bank_debt_service standing specifically;
    // investor_reporting standing is not enough.
    let pre = admit_iv(State::default(), 91, "ver_001");
    let pre = grant(
        pre,
        "ver_001",
        verified_revenue::INVESTOR_REPORTING,
        "investor_relations",
        "grant_inv_001",
    );
    ex().must_reject(
        &verified_revenue::admit_debt_service_revenue(),
        vec![
            asset(),
            period(),
            dec(91),
            subj("decision_001"),
            subj("ver_001"),
        ],
        &pre,
    );
}

#[test]
fn revoking_standing_blocks_future_but_preserves_past() {
    // A decision admitted under valid standing survives a later
    // revocation, because standing is a gate, not an invariant.
    let pre = admit_iv(State::default(), 91, "ver_001");
    let pre = grant(
        pre,
        "ver_001",
        verified_revenue::BANK_DEBT_SERVICE,
        "credit_committee",
        "grant_001",
    );
    let pre = ex().must_accept(
        &verified_revenue::admit_debt_service_revenue(),
        vec![
            asset(),
            period(),
            dec(91),
            subj("decision_001"),
            subj("ver_001"),
        ],
        pre,
    );
    let after_revoke = ex().must_accept(
        &verified_revenue::revoke_standing(),
        vec![
            subj("ver_001"),
            subj(verified_revenue::BANK_DEBT_SERVICE),
            subj("revoke_001"),
        ],
        pre,
    );

    // Historical decision survives.
    assert!(has_claim(
        &after_revoke,
        "DebtServiceRevenue",
        &[
            asset(),
            period(),
            dec(91),
            subj("decision_001"),
            subj("ver_001"),
        ],
    ));
    // AdmissibleFor is gone.
    assert!(!has_claim(
        &after_revoke,
        "AdmissibleFor",
        &[subj("ver_001"), subj(verified_revenue::BANK_DEBT_SERVICE)],
    ));
    // StandingRevoked recorded.
    assert!(has_claim(
        &after_revoke,
        "StandingRevoked",
        &[
            subj("ver_001"),
            subj(verified_revenue::BANK_DEBT_SERVICE),
            subj("revoke_001"),
        ],
    ));
    // Revoking again is refused, so the revocation notice goes out once.
    let reason = ex().must_reject(
        &verified_revenue::revoke_standing(),
        vec![
            subj("ver_001"),
            subj(verified_revenue::BANK_DEBT_SERVICE),
            subj("revoke_001"),
        ],
        &after_revoke,
    );
    refused_by(&reason, "standing_is_live");
    // A new decision against the same verification is rejected.
    ex().must_reject(
        &verified_revenue::admit_debt_service_revenue(),
        vec![
            asset(),
            period(),
            dec(91),
            subj("decision_002"),
            subj("ver_001"),
        ],
        &after_revoke,
    );
}

#[test]
fn cannot_regrant_after_revocation() {
    // Revocation is terminal in v0. After StandingRevoked is admitted
    // for a (verification, purpose) pair, grant_standing is rejected.
    let pre = admit_iv(State::default(), 91, "ver_001");
    let pre = grant(
        pre,
        "ver_001",
        verified_revenue::BANK_DEBT_SERVICE,
        "credit_committee",
        "grant_001",
    );
    let after_revoke = ex().must_accept(
        &verified_revenue::revoke_standing(),
        vec![
            subj("ver_001"),
            subj(verified_revenue::BANK_DEBT_SERVICE),
            subj("revoke_001"),
        ],
        pre,
    );
    ex().must_reject(
        &verified_revenue::grant_standing(),
        vec![
            subj("ver_001"),
            subj(verified_revenue::BANK_DEBT_SERVICE),
            subj("credit_committee"),
            subj("grant_002"),
        ],
        &after_revoke,
    );
}

#[test]
fn cannot_grant_standing_on_nonexistent_verification() {
    // Standing must attach to a real admitted figure: a phantom
    // verification_id is refused.
    ex().must_reject(
        &verified_revenue::grant_standing(),
        vec![
            subj("ver_phantom"),
            subj(verified_revenue::BANK_DEBT_SERVICE),
            subj("credit_committee"),
            subj("grant_001"),
        ],
        &State::default(),
    );
}

#[test]
fn cannot_grant_standing_on_superseded_verification() {
    // After correction ver_001 is no longer current, and new standing
    // must attach to the live figure, ver_002.
    let pre = admit_iv(State::default(), 91, "ver_001");
    let pre = ex().must_accept(
        &verified_revenue::correct_independent_verification(),
        vec![asset(), period(), dec(88), subj("ver_002"), subj("ver_001")],
        pre,
    );

    // Attempt to grant standing on the now-superseded ver_001.
    ex().must_reject(
        &verified_revenue::grant_standing(),
        vec![
            subj("ver_001"),
            subj(verified_revenue::BANK_DEBT_SERVICE),
            subj("credit_committee"),
            subj("grant_001"),
        ],
        &pre,
    );

    // But standing CAN be granted on ver_002 (the current figure).
    let post = ex().must_accept(
        &verified_revenue::grant_standing(),
        vec![
            subj("ver_002"),
            subj(verified_revenue::BANK_DEBT_SERVICE),
            subj("credit_committee"),
            subj("grant_002"),
        ],
        pre,
    );
    assert!(has_claim(
        &post,
        "AdmissibleFor",
        &[subj("ver_002"), subj(verified_revenue::BANK_DEBT_SERVICE)],
    ));
}

// ============================================================
// Combined: correction retracts standing
// ============================================================

#[test]
fn correction_retracts_standing_on_prior_verification() {
    // Correcting a figure withdraws every standing on it, while decisions
    // made under those standings survive. Authorities must re-grant on
    // the corrected figure.
    let pre = admit_iv(State::default(), 91, "ver_001");
    let pre = grant(
        pre,
        "ver_001",
        verified_revenue::BANK_DEBT_SERVICE,
        "credit_committee",
        "grant_bank_001",
    );
    let pre = grant(
        pre,
        "ver_001",
        verified_revenue::INVESTOR_REPORTING,
        "investor_relations",
        "grant_inv_001",
    );
    let pre = ex().must_accept(
        &verified_revenue::admit_debt_service_revenue(),
        vec![
            asset(),
            period(),
            dec(91),
            subj("decision_bank_001"),
            subj("ver_001"),
        ],
        pre,
    );

    // Verifier corrects to 88. Both standings on ver_001 should be
    // retracted.
    let post = ex().must_accept(
        &verified_revenue::correct_independent_verification(),
        vec![asset(), period(), dec(88), subj("ver_002"), subj("ver_001")],
        pre,
    );

    // Historical verification + decision still in state.
    assert!(has_claim(
        &post,
        "IndependentlyVerifiedRevenue",
        &[asset(), period(), dec(91), subj("ver_001")],
    ));
    assert!(has_claim(
        &post,
        "DebtServiceRevenue",
        &[
            asset(),
            period(),
            dec(91),
            subj("decision_bank_001"),
            subj("ver_001"),
        ],
    ));
    // Both standings on ver_001 retracted.
    assert!(!has_claim(
        &post,
        "AdmissibleFor",
        &[subj("ver_001"), subj(verified_revenue::BANK_DEBT_SERVICE)],
    ));
    assert!(!has_claim(
        &post,
        "AdmissibleFor",
        &[subj("ver_001"), subj(verified_revenue::INVESTOR_REPORTING)],
    ));
    // StandingGrantedBy survives: who granted what stays on the record.
    assert!(has_claim(
        &post,
        "StandingGrantedBy",
        &[
            subj("ver_001"),
            subj(verified_revenue::BANK_DEBT_SERVICE),
            subj("credit_committee"),
            subj("grant_bank_001"),
        ],
    ));

    // A bank decision against ver_002 is rejected until the bank
    // re-grants standing on the corrected figure.
    ex().must_reject(
        &verified_revenue::admit_debt_service_revenue(),
        vec![
            asset(),
            period(),
            dec(88),
            subj("decision_bank_002"),
            subj("ver_002"),
        ],
        &post,
    );

    // After re-granting, the decision admits.
    let after_regrant = ex().must_accept(
        &verified_revenue::grant_standing(),
        vec![
            subj("ver_002"),
            subj(verified_revenue::BANK_DEBT_SERVICE),
            subj("credit_committee"),
            subj("grant_bank_002"),
        ],
        post,
    );
    let final_state = ex().must_accept(
        &verified_revenue::admit_debt_service_revenue(),
        vec![
            asset(),
            period(),
            dec(88),
            subj("decision_bank_002"),
            subj("ver_002"),
        ],
        after_regrant,
    );
    assert!(has_claim(
        &final_state,
        "DebtServiceRevenue",
        &[
            asset(),
            period(),
            dec(88),
            subj("decision_bank_002"),
            subj("ver_002"),
        ],
    ));
    // The OLD decision under ver_001 is still in admitted state - a
    // record of what the bank decided when ver_001 was current.
    assert!(has_claim(
        &final_state,
        "DebtServiceRevenue",
        &[
            asset(),
            period(),
            dec(91),
            subj("decision_bank_001"),
            subj("ver_001"),
        ],
    ));
}
