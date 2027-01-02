//! Several proposals as one decision: every act admitted or none.
//!
//! One `SERIALIZABLE` transaction. Acts apply in order, each judged
//! (actor policy included) against the state the earlier acts staged. An
//! accepted act writes its delta, audit and outbox rows at once, so later
//! acts and database uniqueness see them; the intents are delivered only
//! if the whole batch commits. A refused act rolls everything back and is
//! only recorded in the rejection log.
//!
//! Unlike `propose --batch`, which gives one receipt per row and carries
//! on.

use morpholog_core::{
    ClaimInstance, Compared, Explanation, IntentInstance, RejectionReason, Subject, Transformation,
    Transition, WitnessBinding,
};
use serde::Serialize;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::PgPool;
use crate::attestation::Proposal;
use crate::compiled::DeltaStep;
use crate::error::{PgError, classify, classify_checked_query, classify_commit};
use crate::program::PgProgram;
use crate::propose::{
    Drawn, LoadScope, Reads, Refusal, decide_act, describing_scope, load_state, record_refusal,
    resolve, write_acceptance_record,
};
use crate::txn::{TxIsolation, begin_authorised_proposal_tx, begin_isolated_tx};

/// One act's receipt inside a committed atomic batch: the single-run
/// committed envelope plus its 1-based `row`.
#[derive(Debug, Clone, Serialize)]
pub struct AtomicAct {
    #[serde(with = "morpholog_core::actor_repr")]
    pub actor: Subject,
    pub asserted_claims: Vec<ClaimInstance>,
    /// As on the single-run committed outcome, against the record as the
    /// acts before this one left it.
    pub new_claims: usize,
    /// As on the single-run committed outcome: this act's own draws.
    pub drawn_subjects: Vec<Subject>,
    pub emitted_intents: Vec<IntentInstance>,
    pub retracted_claims: Vec<ClaimInstance>,
    pub row: u64,
    pub transition_id: Uuid,
}

/// The one decision: every act committed, in order, or the first act
/// refused and nothing written.
#[must_use = "the batch outcome must be inspected; a dropped `Rejected` silently treats a refused batch as if it had committed"]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PgAtomicOutcome {
    Committed {
        acts: Vec<AtomicAct>,
    },
    Rejected {
        /// The refusing act's 1-based position. The acts before it were
        /// staged and rolled back; they get no receipt, because a
        /// receipt would read as committed.
        act: u64,
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        rule: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        witness: Vec<WitnessBinding>,
        /// The comparison the refusal blamed, with its two values.
        #[serde(skip_serializing_if = "Option::is_none")]
        compared: Option<Compared>,
        /// For a refused `or` of comparisons, each branch's two values.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        compared_branches: Vec<Compared>,
        /// Every reported problem with this act, when asked for. The acts
        /// after it were never judged, so it says nothing of them.
        #[serde(skip_serializing_if = "Option::is_none")]
        explanation: Option<Box<Explanation>>,
        /// Whether an invariant or a gate refused the act.
        #[serde(skip)]
        refused_by: crate::RefusedBy,
    },
}

impl PgAtomicOutcome {
    /// The named gate that refused the refusing act, if a named gate did:
    /// never an invariant, whatever its name.
    #[must_use]
    pub fn refused_gate(&self) -> Option<&str> {
        match self {
            Self::Rejected {
                rule,
                refused_by: crate::RefusedBy::Gate,
                ..
            } => rule.as_deref(),
            Self::Rejected {
                refused_by: crate::RefusedBy::Invariant,
                ..
            }
            | Self::Committed { .. } => None,
        }
    }
}

/// Propose every act as one decision.
///
/// An empty batch, an unknown transformation, or a misshapen actor-policy
/// declaration is refused before a transaction opens. Every actor is
/// authorised inside the transaction. Every error but
/// `CommitOutcomeUnknown` means nothing was committed. Retry the whole
/// batch on `40001`; read back an unknown outcome, never retry it blind.
pub async fn propose_all_against_pg(
    pool: &PgPool,
    program: &PgProgram,
    proposals: &[Proposal],
) -> Result<PgAtomicOutcome, PgError> {
    decide_all(pool, program, proposals, false).await
}

/// [`propose_all_against_pg`], whose refusal also carries an explanation
/// of the refusing act: on the state it was refused in, which holds what
/// the acts before it staged, at its own decision time and with its own
/// draws. It is decided by the same checks, and a batch that commits does
/// no more work for it.
pub async fn propose_all_against_pg_explaining(
    pool: &PgPool,
    program: &PgProgram,
    proposals: &[Proposal],
) -> Result<PgAtomicOutcome, PgError> {
    decide_all(pool, program, proposals, true).await
}

async fn decide_all(
    pool: &PgPool,
    program: &PgProgram,
    proposals: &[Proposal],
    explaining: bool,
) -> Result<PgAtomicOutcome, PgError> {
    let mut acts = resolve_acts(program, proposals)?;
    let prepared = program.prepared();
    let plan = program.execution();

    let (mut tx, login_role, decided_at) =
        begin_authorised_proposal_tx(pool, prepared, &acts[0].1.actor).await?;
    // One transaction, one decision time, for every act.
    for (_, transition) in &mut acts {
        transition.decided_at = Some(decided_at);
    }

    let scope = batch_scope(&acts, |t, transition| {
        program.load_scope(t, transition, plan.reads())
    });
    let mut state = load_state(&mut tx, &scope).await?;

    // The batch runs on one login in one snapshot, so only its own acts
    // can change the policy. When none can, an actor authorised once stays
    // authorised; each is still authorised at its first act, in act order.
    let policy_fixed = !acts
        .iter()
        .any(|(t, _)| crate::actor_policy::can_write_policy(t));
    let mut authorised = std::collections::HashSet::from([&acts[0].1.actor]);

    let mut receipts = Vec::with_capacity(acts.len());
    // Every act's admissions so far, so an error query orders the batch's
    // rows as the kernel's candidate state holds them.
    let mut steps: Vec<DeltaStep> = Vec::new();
    for (index, (transformation, transition)) in acts.iter().enumerate() {
        let row = index as u64 + 1;
        if index > 0 && !(policy_fixed && authorised.contains(&transition.actor)) {
            // Against the policy as the acts before this one left it.
            crate::actor_policy::authorise(&mut tx, &transition.actor, &login_role.name).await?;
            authorised.insert(&transition.actor);
        }
        // Each act draws on its own, so its row records its own draws.
        let Drawn { decided, draws } = decide_act(
            &mut tx,
            plan,
            prepared,
            transition,
            &state,
            crate::runtime_subjects(),
            &mut steps,
        )
        .await?;
        let written = match decided {
            Ok(written) => written,
            Err(refused) => {
                let explanation = if explaining {
                    let (at, steps) = (&state, &steps);
                    Some(
                        refused
                            .explanation(&mut tx, plan, prepared, transition, at, &draws, steps)
                            .await?,
                    )
                } else {
                    None
                };
                let (reason, at) = (&refused.reason, (row, explanation));
                return refuse(pool, tx, transformation, transition, reason, at).await;
            }
        };
        write_acceptance_record(
            &mut tx,
            transformation,
            transition,
            prepared,
            &written,
            &draws,
            &login_role,
        )
        .await?;
        state.apply(&written.asserted, &written.retracted);
        let new_claims = written.new_claims();
        receipts.push(AtomicAct {
            actor: transition.actor.clone(),
            asserted_claims: written.asserted,
            new_claims,
            drawn_subjects: draws.subjects(),
            emitted_intents: written.emitted,
            retracted_claims: written.retracted,
            row,
            transition_id: written.transition_id,
        });
    }
    tx.commit().await.map_err(classify_commit)?;
    Ok(PgAtomicOutcome::Committed { acts: receipts })
}

/// Every act resolved against the programme, or the first that is not.
/// An empty batch, an unknown transformation, or a misshapen
/// actor-policy declaration is refused here, before any transaction.
fn resolve_acts<'a>(
    program: &'a PgProgram,
    proposals: &[Proposal],
) -> Result<Vec<(&'a Transformation, Transition)>, PgError> {
    if proposals.is_empty() {
        return Err(PgError::InvalidState(
            "an atomic batch needs at least one proposal".to_string(),
        ));
    }
    proposals
        .iter()
        .map(|p| {
            resolve(program.prepared(), &p.transformation_name).map(|(t, _, _)| (t, p.transition()))
        })
        .collect()
}

/// One load over everything any act reads, each act keyed by its own
/// arguments: later acts see the earlier acts' effects through the
/// kernel's candidate state, never a reread. A key an act reads through
/// a predicate an earlier act admits is dropped.
fn batch_scope(
    acts: &[(&Transformation, Transition)],
    scope_of: impl Fn(&Transformation, &Transition) -> LoadScope,
) -> LoadScope {
    let mut scope = LoadScope::default();
    let mut admitted_before = std::collections::BTreeSet::new();
    for (t, transition) in acts {
        let mut own = scope_of(t, transition);
        own.after_admissions_of(&admitted_before);
        scope.union(own);
        for stmt in &t.body {
            morpholog_core::predicates_asserted_by_stmt(stmt, &mut admitted_before);
        }
    }
    scope
}

/// Explain every act as one decision would judge it, writing nothing:
/// the kernel's verdict over the sequence, ending with the first act
/// that is not admissible.
///
/// The acts are resolved as [`propose_all_against_pg`] resolves them and
/// read through the same batch scope, in one read-only snapshot, and
/// every act is given that snapshot's start as its decision time. Actor
/// policy is not checked, as with a single explanation. A later
/// `transact` opens its own transaction, at its own time, and may decide
/// differently.
pub async fn explain_acts_against_pg(
    pool: &PgPool,
    program: &PgProgram,
    proposals: &[Proposal],
) -> Result<Vec<Explanation>, PgError> {
    let mut acts = resolve_acts(program, proposals)?;
    let mut tx = begin_isolated_tx(pool, TxIsolation::RepeatableReadReadOnly).await?;
    let decided_at = sqlx::query_scalar!(r#"SELECT transaction_timestamp() AS "decided_at!""#)
        .fetch_one(&mut *tx)
        .await
        .map_err(classify_checked_query)?;
    crate::fit::require_program_fits(&mut *tx, program.prepared()).await?;
    let (declared, impact) = (
        program.prepared().program(),
        program.prepared().impact_plans(),
    );
    let (keys, reads) = (&program.execution().keys, Reads::BodyAndInvariants);
    let scope = batch_scope(&acts, |t, transition| {
        describing_scope(declared, impact, keys, t, transition, reads)
    });
    let state = load_state(&mut tx, &scope).await?;
    tx.rollback().await.map_err(classify)?;
    for (_, transition) in &mut acts {
        transition.decided_at = Some(decided_at.into());
    }
    let transitions: Vec<Transition> = acts.into_iter().map(|(_, t)| t).collect();
    Ok(program
        .prepared()
        .explain_acts(&transitions, &state, &mut crate::runtime_subjects()))
}

/// Explain one act: [`explain_acts_against_pg`] of a list of one.
pub async fn explain_against_pg(
    pool: &PgPool,
    program: &PgProgram,
    proposal: &Proposal,
) -> Result<Explanation, PgError> {
    explain_acts_against_pg(pool, program, std::slice::from_ref(proposal))
        .await?
        .pop()
        .ok_or_else(|| PgError::InvalidState("an act was given no explanation".to_string()))
}

/// Roll the whole batch back, then record the refusing act. Its witness
/// may carry values the rolled-back acts staged: it describes this act
/// against them, not against history.
async fn refuse(
    pool: &PgPool,
    tx: Transaction<'_, Postgres>,
    transformation: &Transformation,
    transition: &Transition,
    reason: &RejectionReason,
    (row, explanation): (u64, Option<Box<Explanation>>),
) -> Result<PgAtomicOutcome, PgError> {
    let Refusal {
        reason,
        rule,
        witness,
        compared,
        compared_branches,
        refused_by,
    } = record_refusal(pool, tx, transformation, transition, reason).await?;
    Ok(PgAtomicOutcome::Rejected {
        act: row,
        reason,
        rule,
        witness,
        compared,
        compared_branches,
        explanation,
        refused_by,
    })
}
