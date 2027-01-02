use crate::attestation::{AuditAttestation, Proposal};
use crate::audit::{Operation, OperationKind};
use crate::compiled::keys::{UniqueKeys, brought_key, joint, joint_expression};
use crate::compiled::{DeltaStep, Run, Stage};
use crate::error::{PgError, classify, classify_checked_query, classify_commit};
use crate::program::{ExecutionPlan, PgProgram};
use crate::sql_quote::quote_literal;
use crate::txn::{LoginRole, begin_authorised_proposal_tx};
use morpholog_core::{
    Admission, BrokenCases, ClaimInstance, Compared, Definition, EffectiveDelta, EvalError,
    EvalValue, Explanation, ImpactPlan, IntentInstance, Invariant, InvariantName, Key,
    MAX_ELEMENT_KEYS, PredicateName, PreparedProgram, Program, ReadFilter, ReadPlan,
    RejectionReason, RuleName, StagedDelta, State, Subject, SubjectSource, TraceEntry,
    TracedProposal, Transformation, TransformationName, Transition, WitnessBinding, execution,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, Row as _, Transaction};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use uuid::Uuid;

/// The result of proposing a transformation against PostgreSQL.
///
/// On `Committed`, the transaction has committed: claims changed, one
/// audit row, and one outbox row per emitted intent. On `Rejected`, it
/// rolled back and no governed state changed; one row was then recorded
/// in the rejection log (`morpholog.rejections`). A failed log insert is
/// `Err(PgError)`, never `Rejected`.
///
/// Serialises with a `status` tag.
#[must_use = "a proposal outcome must be inspected; a dropped `Rejected` silently treats a refused change as if it had committed"]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum PgProposalOutcome {
    Committed {
        transition_id: Uuid,
        #[serde(with = "morpholog_core::actor_repr")]
        actor: Subject,
        asserted_claims: Vec<ClaimInstance>,
        /// How many claims the record holds that it did not hold before
        /// the act: an admission of a claim already held, a repeat, and a
        /// claim retracted and admitted again are in `asserted_claims`
        /// and not counted here.
        new_claims: usize,
        retracted_claims: Vec<ClaimInstance>,
        emitted_intents: Vec<IntentInstance>,
        /// The subjects the act drew from `new Subject()`, in draw order,
        /// as its audit row records them. A draw that reached no admitted
        /// claim is still listed, and no entry is "the record created":
        /// the asserted claims say which claim holds a subject.
        drawn_subjects: Vec<Subject>,
    },
    Rejected {
        reason: String,
        /// The refused rule's stable name: an invariant's, or a named
        /// gate's. Absent for an unnamed gate, never the rendered
        /// expression, so rewording cannot change it.
        #[serde(skip_serializing_if = "Option::is_none")]
        rule: Option<String>,
        /// The values the refused rule was reading where it failed. Omitted
        /// when the kernel could not single out an iteration.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        witness: Vec<WitnessBinding>,
        /// The comparison the diagnosis blamed, with its two evaluated
        /// values. Omitted when it blamed none, or could not evaluate it.
        #[serde(skip_serializing_if = "Option::is_none")]
        compared: Option<Compared>,
        /// For a refused `or` whose branches are each a comparison, every
        /// branch's two values in branch order; `compared` is then absent.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        compared_branches: Vec<Compared>,
        /// Why it was refused, in full: only when asked for, with
        /// [`propose_against_pg_explaining`].
        #[serde(skip_serializing_if = "Option::is_none")]
        explanation: Option<Box<Explanation>>,
        /// Whether an invariant or a gate refused. `rule` names either,
        /// and a gate may share an invariant's name.
        #[serde(skip)]
        refused_by: RefusedBy,
    },
}

/// What refused a proposal: an invariant, or a gate in the act's body (a
/// `require`, a `bind` that found nothing, or a repeated `emit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusedBy {
    Invariant,
    Gate,
}

impl RefusedBy {
    pub(crate) fn of(reason: &RejectionReason) -> Self {
        match reason {
            RejectionReason::Invariant { .. } => Self::Invariant,
            RejectionReason::Require { .. }
            | RejectionReason::BindNone { .. }
            | RejectionReason::RepeatedIntent { .. } => Self::Gate,
        }
    }
}

impl PgProposalOutcome {
    /// The named gate that refused, if a named gate did: never an
    /// invariant, whatever its name.
    #[must_use]
    pub fn refused_gate(&self) -> Option<&str> {
        match self {
            Self::Rejected {
                rule,
                refused_by: RefusedBy::Gate,
                ..
            } => rule.as_deref(),
            Self::Rejected {
                refused_by: RefusedBy::Invariant,
                ..
            }
            | Self::Committed { .. } => None,
        }
    }
}

/// Propose a transformation against the live `morpholog.*` tables.
///
/// Opens one SERIALIZABLE transaction, loads the claims the proposal
/// needs into an in-memory [`State`], and runs the body through the
/// kernel. The delta is written into the transaction, and the invariants
/// are checked in programme order, each by the evaluator
/// [`PgProgram::plan`] gives it: SQL over the claims table, or the kernel
/// over the loaded state and the delta the table reported. Claims, audit
/// and outbox rows commit or roll back together; a rejection is then
/// logged (see [`PgProposalOutcome`]).
///
/// External side effects never run inside this transaction: outbox rows
/// are delivered after commit by workers outside it.
///
/// The [`Proposal`] carries the transformation name, the arguments, and
/// the [`ActorAttestation`](crate::ActorAttestation) establishing the
/// actor. On `Committed`, the actor goes to `morpholog.audit.actor` and
/// the attestation to `morpholog.audit.attestation`.
pub async fn propose_against_pg(
    pool: &PgPool,
    program: &PgProgram,
    proposal: &Proposal,
) -> Result<PgProposalOutcome, PgError> {
    let (transformation, _, _) = resolve(program.prepared(), &proposal.transformation_name)?;
    propose_against_pg_inner(pool, program, transformation, &proposal.transition()).await
}

/// The prepared programme's answer for `transition`, whose transformation
/// was already resolved by name: `None` is an unknown transformation.
pub(crate) fn named<T>(answer: Option<T>, transition: &Transition) -> Result<T, PgError> {
    answer.ok_or_else(|| PgError::UnknownTransformation {
        name: transition.transformation_name.clone(),
    })
}

/// Look up the named transformation and the programme's invariants and
/// definitions. Refuses misshapen actor-policy declarations; an unknown
/// name is [`PgError::UnknownTransformation`].
pub(crate) fn resolve<'a>(
    prepared: &'a PreparedProgram,
    name: &TransformationName,
) -> Result<(&'a Transformation, &'a [Invariant], &'a [Definition]), PgError> {
    let findings = crate::actor_policy::validate_declarations(prepared.program());
    if !findings.is_empty() {
        return Err(PgError::ActorPolicyDeclaration {
            findings: findings.iter().map(ToString::to_string).collect(),
        });
    }
    let transformation = prepared
        .transformation(name)
        .ok_or_else(|| PgError::UnknownTransformation { name: name.clone() })?;
    Ok((
        transformation,
        &prepared.program().invariants,
        &prepared.program().definitions,
    ))
}

/// The subjects this runtime hands `new Subject()`: fresh UUIDv7, its
/// convention for every identifier it mints. The kernel takes whatever it
/// is given; the clock and randomness live here.
pub fn runtime_subjects() -> impl SubjectSource {
    minted()
}

fn minted() -> impl Iterator<Item = Subject> {
    std::iter::repeat_with(|| Subject::from(Uuid::now_v7().to_string()))
}

/// [`propose_against_pg`] of a transition already resolved, which a
/// compensation is.
pub(crate) async fn propose_against_pg_inner(
    pool: &PgPool,
    program: &PgProgram,
    transformation: &Transformation,
    transition: &Transition,
) -> Result<PgProposalOutcome, PgError> {
    let run =
        propose_against_pg_run(pool, program, transformation, transition, false, false).await?;
    Ok(run.outcome)
}

/// [`propose_against_pg`], whose refusal also carries an explanation: every
/// gate of the act that fails, or the rule it broke, on the record the act
/// was refused on. It decides and records the same, and a commit does no
/// more work.
pub async fn propose_against_pg_explaining(
    pool: &PgPool,
    program: &PgProgram,
    proposal: &Proposal,
) -> Result<PgProposalOutcome, PgError> {
    let (transformation, _, _) = resolve(program.prepared(), &proposal.transformation_name)?;
    let transition = proposal.transition();
    let run =
        propose_against_pg_run(pool, program, transformation, &transition, false, true).await?;
    Ok(run.outcome)
}

/// [`propose_against_pg`] with a breakdown of where the wall time went.
/// Same path, same outcome; the ordinary facade reads no clock.
pub async fn propose_against_pg_timed(
    pool: &PgPool,
    program: &PgProgram,
    proposal: &Proposal,
) -> Result<TimedProposalOutcome, PgError> {
    let (transformation, _, _) = resolve(program.prepared(), &proposal.transformation_name)?;
    let transition = proposal.transition();
    let run =
        propose_against_pg_run(pool, program, transformation, &transition, true, false).await?;
    let phases = run
        .phases
        .ok_or_else(|| PgError::InvalidState("a timed proposal recorded no phases".to_string()))?;
    Ok(TimedProposalOutcome {
        outcome: run.outcome,
        phases,
    })
}

/// Everything one run yields; each public entry point hands out its part.
/// Phases are recorded only when asked for.
pub(crate) struct ProposalRun {
    outcome: PgProposalOutcome,
    phases: Option<ProposalPhases>,
}

/// A subject source that remembers what it handed out, in order.
struct Recorder<S> {
    inner: S,
    drawn: Vec<Subject>,
}

impl<S: SubjectSource> SubjectSource for Recorder<S> {
    fn next_subject(&mut self) -> Option<Subject> {
        let subject = self.inner.next_subject()?;
        self.drawn.push(subject.clone());
        Some(subject)
    }
}

/// The subjects one execution drew, in order. Only the executions below
/// make one, each beside what it decided, so a commit records the draws of
/// the execution it commits.
pub(crate) struct DrawRecord(Vec<Subject>);

/// What an execution decided, and the subjects it drew to decide it.
pub(crate) struct Drawn<T> {
    pub(crate) decided: T,
    pub(crate) draws: DrawRecord,
}

fn drawing<T>(
    transition: &Transition,
    source: impl SubjectSource,
    run: impl FnOnce(&mut dyn SubjectSource) -> Result<Option<T>, PgError>,
) -> Result<Drawn<T>, PgError> {
    let mut subjects = Recorder {
        inner: source,
        drawn: Vec::new(),
    };
    let decided = named(run(&mut subjects)?, transition)?;
    Ok(Drawn {
        decided,
        draws: DrawRecord(subjects.drawn),
    })
}

/// The act's staged delta over `state`, drawing from `source`.
fn stage_drawing(
    prepared: &PreparedProgram,
    transition: &Transition,
    state: &State,
    source: impl SubjectSource,
) -> Result<Drawn<StagedDelta>, PgError> {
    drawing(transition, source, |s| {
        Ok(prepared.stage_delta(transition, state, s)?)
    })
}

/// The kernel's trace of the act over `state`, drawing the runtime's
/// subjects.
fn trace_drawing(
    prepared: &PreparedProgram,
    transition: &Transition,
    state: &State,
) -> Result<Drawn<TracedProposal>, PgError> {
    drawing(transition, runtime_subjects(), |s| {
        Ok(prepared.propose_with_trace(transition, state, s))
    })
}

impl DrawRecord {
    fn into_subjects(self) -> Vec<Subject> {
        self.0
    }

    pub(crate) fn subjects(&self) -> Vec<Subject> {
        self.0.clone()
    }

    /// The draws again and then new ones, for an explanation: past the
    /// refusal the body is only explained, and what it draws there is in
    /// no record.
    fn and_more(&self) -> impl SubjectSource {
        self.subjects().into_iter().chain(minted())
    }
}

/// A proposal's outcome with where its wall time went, from
/// [`propose_against_pg_timed`].
#[must_use = "the proposal outcome must be inspected; a dropped `Rejected` silently treats a refused change as if it had committed"]
pub struct TimedProposalOutcome {
    pub outcome: PgProposalOutcome,
    pub phases: ProposalPhases,
}

/// Where one proposal's wall time went: opening the transaction, loading
/// state, deciding, and persisting.
///
/// `kernel` is the body, the delta write and every invariant, and
/// `finalise` the record alone. `load` grows with what the invariants the
/// interpreter keeps read, so compare plans by total time.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProposalPhases {
    pub begin: std::time::Duration,
    pub load: std::time::Duration,
    pub kernel: std::time::Duration,
    pub finalise: std::time::Duration,
}

pub(crate) async fn propose_against_pg_run(
    pool: &PgPool,
    program: &PgProgram,
    transformation: &Transformation,
    transition: &Transition,
    timed: bool,
    explaining: bool,
) -> Result<ProposalRun, PgError> {
    propose_against_pg_run_pausing(
        pool,
        program,
        transformation,
        transition,
        timed,
        explaining,
        async || {},
        async || {},
    )
    .await
}

/// [`propose_against_pg`] with a pause after the transaction has read the
/// claims it decides on and before it decides or writes anything,
/// so a test can commit another proposal in between. A refusal is
/// explained.
#[cfg(test)]
pub(crate) async fn propose_against_pg_pausing(
    pool: &PgPool,
    program: &PgProgram,
    proposal: &Proposal,
    after_load: impl AsyncFnOnce(),
) -> Result<PgProposalOutcome, PgError> {
    let (transformation, _, _) = resolve(program.prepared(), &proposal.transformation_name)?;
    let transition = proposal.transition();
    let run = propose_against_pg_run_pausing(
        pool,
        program,
        transformation,
        &transition,
        false,
        true,
        after_load,
        async || {},
    )
    .await?;
    Ok(run.outcome)
}

/// [`propose_against_pg`] held after it has decided and before it
/// commits. The delta is written and every check has read by then, so a
/// test can let other proposals run against a transaction that has done
/// all its reading and writing.
#[cfg(test)]
pub(crate) async fn propose_against_pg_holding(
    pool: &PgPool,
    program: &PgProgram,
    proposal: &Proposal,
    after_decide: impl AsyncFnOnce(),
) -> Result<PgProposalOutcome, PgError> {
    let (transformation, _, _) = resolve(program.prepared(), &proposal.transformation_name)?;
    let transition = proposal.transition();
    let run = propose_against_pg_run_pausing(
        pool,
        program,
        transformation,
        &transition,
        false,
        false,
        async || {},
        after_decide,
    )
    .await?;
    Ok(run.outcome)
}

#[expect(
    clippy::too_many_arguments,
    reason = "propose_against_pg_run's arguments and the two pauses"
)]
async fn propose_against_pg_run_pausing(
    pool: &PgPool,
    program: &PgProgram,
    transformation: &Transformation,
    transition: &Transition,
    timed: bool,
    explaining: bool,
    after_load: impl AsyncFnOnce(),
    after_decide: impl AsyncFnOnce(),
) -> Result<ProposalRun, PgError> {
    let (prepared, plan) = (program.prepared(), program.execution());
    let clock = timed.then(std::time::Instant::now);
    let elapsed = |clock: Option<std::time::Instant>| {
        clock.map_or(std::time::Duration::ZERO, |c| c.elapsed())
    };
    let (mut tx, login_role, decided_at) =
        begin_authorised_proposal_tx(pool, prepared, &transition.actor).await?;
    let transition = &Transition {
        decided_at: Some(decided_at),
        ..transition.clone()
    };
    let begin = elapsed(clock);

    let scope = program.load_scope(transformation, transition, plan.reads());
    let state = load_state(&mut tx, &scope).await?;
    let load = elapsed(clock) - begin;
    after_load().await;

    let mut steps = Vec::new();
    let Drawn { decided, draws } = decide_act(
        &mut tx,
        plan,
        prepared,
        transition,
        &state,
        runtime_subjects(),
        &mut steps,
    )
    .await?;
    let decided = match decided {
        Ok(written) => Ok(written),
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
            Err((refused.reason, explanation))
        }
    };
    let kernel = elapsed(clock) - begin - load;
    after_decide().await;

    let pg_outcome = finalise_outcome(
        pool,
        tx,
        transformation,
        transition,
        prepared,
        decided,
        &draws,
        &login_role,
    )
    .await?;
    let finalise = elapsed(clock) - begin - load - kernel;
    Ok(ProposalRun {
        outcome: pg_outcome,
        phases: timed.then_some(ProposalPhases {
            begin,
            load,
            kernel,
            finalise,
        }),
    })
}

/// A delta written into the open transaction, whose record is owed once
/// its invariants are discharged.
pub(crate) struct Written {
    pub(crate) transition_id: Uuid,
    pub(crate) asserted: Vec<ClaimInstance>,
    pub(crate) retracted: Vec<ClaimInstance>,
    pub(crate) emitted: Vec<IntentInstance>,
    /// What the database says the delta changed.
    effective: EffectiveDelta,
    operations: Vec<Operation>,
}

impl Written {
    pub(crate) fn new_claims(&self) -> usize {
        self.effective.asserted.len()
    }
}

async fn write_delta(
    tx: &mut Transaction<'_, Postgres>,
    transition: &Transition,
    draws: &DrawRecord,
    asserted: Vec<ClaimInstance>,
    retracted: Vec<ClaimInstance>,
    emitted: Vec<IntentInstance>,
) -> Result<Written, PgError> {
    let transition_id = Uuid::now_v7();
    crate::actor_policy::authorise_policy_writes(
        tx,
        transition,
        &draws.subjects(),
        &asserted,
        &retracted,
    )
    .await?;
    let (effective, operations) =
        write_claim_delta(tx, transition_id, &asserted, &retracted).await?;
    Ok(Written {
        transition_id,
        asserted,
        retracted,
        emitted,
        effective,
        operations,
    })
}

/// Check a written delta's invariants in programme order, each run of
/// like kind through its evaluator: the compiled runs over the table, the
/// interpreted runs in the kernel over the loaded state plus the staged
/// lists, all judging impact from the one effective delta the table
/// reported. The first violation or error is the answer, as the kernel's
/// would be.
async fn check_in_order(
    tx: &mut Transaction<'_, Postgres>,
    plan: &ExecutionPlan,
    admission: &Admission<'_>,
    state: &State,
    written: &Written,
    steps: &[DeltaStep],
) -> Result<Option<RejectionReason>, PgError> {
    let effective = &written.effective;
    for run in &plan.runs {
        match run {
            Run::Compiled(range) => {
                let violation = plan
                    .compiled
                    .first_violation_in(
                        range.clone(),
                        tx,
                        Stage::CaseBound,
                        &effective.asserted,
                        &effective.retracted,
                        steps,
                        &crate::compiled::KernelFallback {
                            admission,
                            asserted: &written.asserted,
                            retracted: &written.retracted,
                            effective,
                            keys: &plan.keys,
                        },
                    )
                    .await?;
                if let Some(v) = violation {
                    return Ok(Some(v.into()));
                }
            }
            Run::Interpreted(range) => {
                let refusal = execution::refusal_under_effective_delta(
                    &written.asserted,
                    &written.retracted,
                    state,
                    &execution::admission_range(admission, range.clone()),
                    effective,
                )?;
                if refusal.is_some() {
                    return Ok(refusal);
                }
            }
        }
    }
    Ok(None)
}

/// Why an act was refused. `state` is what the reason was read from, when
/// that is more than the act was decided on, and `written` the change a
/// rule on the record refused.
pub(crate) struct Refused {
    pub(crate) reason: RejectionReason,
    state: Option<State>,
    written: Option<Written>,
}

impl Refused {
    /// The refusal explained from what the act was refused on: `decided_on`
    /// or the wider rows its reason was read from, and its own draws. Read
    /// in the transaction that refused it, before it rolls back.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct input the caller already holds"
    )]
    pub(crate) async fn explanation(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        plan: &ExecutionPlan,
        prepared: &PreparedProgram,
        transition: &Transition,
        decided_on: &State,
        draws: &DrawRecord,
        steps: &[DeltaStep],
    ) -> Result<Box<Explanation>, PgError> {
        let broken = self
            .broken_cases(tx, plan, prepared, decided_on, steps)
            .await?;
        Ok(Box::new(prepared.explain_refusal(
            transition,
            self.state.as_ref().unwrap_or(decided_on),
            &self.reason,
            broken,
            &mut draws.and_more(),
        )))
    }

    /// The failing cases of the rule on the record that refused the act. A
    /// rule the kernel checked is listed from the state it was checked on,
    /// and one SQL checked from a read of what its cases touch.
    async fn broken_cases(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        plan: &ExecutionPlan,
        prepared: &PreparedProgram,
        decided_on: &State,
        steps: &[DeltaStep],
    ) -> Result<Option<BrokenCases>, PgError> {
        let (RejectionReason::Invariant { name, .. }, Some(written)) =
            (&self.reason, &self.written)
        else {
            return Ok(None);
        };
        let (admission, effective) = (prepared.admission(), &written.effective);
        let rules = &prepared.program().invariants;
        let Some(index) = rules.iter().position(|rule| rule.name == *name) else {
            return Ok(None);
        };
        if plan.interpreted.contains(&index) {
            return Ok(execution::broken_cases_under_effective_delta(
                name,
                &written.asserted,
                &written.retracted,
                decided_on,
                &admission,
                effective,
            )?);
        }
        crate::compiled::KernelFallback {
            admission: &admission,
            asserted: &written.asserted,
            retracted: &written.retracted,
            effective,
            keys: &plan.keys,
        }
        .broken_cases(tx, name, &prepared.impact_plans()[index], steps)
        .await
    }
}

/// The reason a body refused, as the whole record gives it. The load an
/// act is decided on may leave out rows that matched before the rule
/// failed, which the reason names, so they are read here, in the same
/// transaction, and the body is run again over them. A commit never pays
/// for this.
async fn body_refusal(
    tx: &mut Transaction<'_, Postgres>,
    keys: &UniqueKeys,
    prepared: &PreparedProgram,
    transition: &Transition,
    draws: &DrawRecord,
    reason: RejectionReason,
    steps: &[DeltaStep],
) -> Result<Refused, PgError> {
    let (transformation, _, _) = resolve(prepared, &transition.transformation_name)?;
    let (program, impact) = (prepared.program(), prepared.impact_plans());
    let reads = Reads::BODY;
    let wider = describing_scope(program, impact, keys, transformation, transition, reads);
    if wider == load_scope(program, impact, keys, transformation, transition, reads) {
        return Ok(Refused {
            reason,
            state: None,
            written: None,
        });
    }
    let state = load_state_after(tx, &wider, steps).await?;
    let again = stage_drawing(prepared, transition, &state, draws.subjects().into_iter())?;
    let StagedDelta::Rejected { reason } = again.decided else {
        return Err(PgError::InvalidState(format!(
            "`{}` was refused on the rows it was decided on and not on more of them; this is a defect in Morpholog",
            transition.transformation_name
        )));
    };
    Ok(Refused {
        reason,
        state: Some(state),
        written: None,
    })
}

/// Decide one act inside the open transaction, committing nothing: run
/// the body, write its delta, check it. The delta joins `steps`, every
/// one the transaction has written in order.
pub(crate) async fn decide_act(
    tx: &mut Transaction<'_, Postgres>,
    plan: &ExecutionPlan,
    prepared: &PreparedProgram,
    transition: &Transition,
    state: &State,
    source: impl SubjectSource,
    steps: &mut Vec<DeltaStep>,
) -> Result<Drawn<Result<Written, Box<Refused>>>, PgError> {
    let Drawn { decided, draws } = stage_drawing(prepared, transition, state, source)?;
    let decided = match decided {
        StagedDelta::Rejected { reason } => {
            let refused =
                body_refusal(tx, &plan.keys, prepared, transition, &draws, reason, steps).await?;
            Err(Box::new(refused))
        }
        StagedDelta::Staged {
            asserted,
            retracted,
            emitted,
        } => {
            let written = write_delta(tx, transition, &draws, asserted, retracted, emitted).await?;
            steps.push(DeltaStep::of(written.transition_id, &written.operations));
            let refused =
                check_in_order(tx, plan, &prepared.admission(), state, &written, steps).await?;
            match refused {
                None => Ok(written),
                Some(reason) => Err(Box::new(Refused {
                    reason,
                    state: None,
                    written: Some(written),
                })),
            }
        }
    };
    Ok(Drawn { decided, draws })
}

/// What [`propose_against_pg_with_trace`] returns for kernel-side results;
/// PG-layer errors arrive as `Err`.
///
/// `KernelErrored` keeps the trace up to the error, where it matters most
/// for debugging.
#[must_use = "a traced proposal outcome carries the commit/reject result (a dropped `Rejected` silently treats a refused change as committed) and the diagnostic trace"]
#[derive(Debug, Clone)]
pub enum PgTracedOutcome {
    /// The kernel committed or rejected, and persistence succeeded.
    Outcome {
        outcome: PgProposalOutcome,
        trace: Vec<TraceEntry>,
    },
    /// The kernel raised an [`EvalError`]. The transaction was rolled
    /// back; `trace` holds every statement that ran before the error.
    KernelErrored {
        error: EvalError,
        trace: Vec<TraceEntry>,
    },
}

/// [`propose_against_pg`] plus a per-statement diagnostic trace.
///
/// - **Committed** / **Rejected**: `Ok(PgTracedOutcome::Outcome { .. })`.
///   A rejection is logged as on the untraced path.
/// - **Kernel error**: `Ok(PgTracedOutcome::KernelErrored { .. })`, after
///   rolling back.
/// - **PG-layer error**: `Err(PgError)`, with no trace.
pub async fn propose_against_pg_with_trace(
    pool: &PgPool,
    program: &PgProgram,
    proposal: &Proposal,
) -> Result<PgTracedOutcome, PgError> {
    let (transformation, _, _) = resolve(program.prepared(), &proposal.transformation_name)?;
    let transition = proposal.transition();
    propose_against_pg_with_trace_inner(pool, program, transformation, &transition).await
}

pub(crate) async fn propose_against_pg_with_trace_inner(
    pool: &PgPool,
    program: &PgProgram,
    transformation: &Transformation,
    transition: &Transition,
) -> Result<PgTracedOutcome, PgError> {
    let (prepared, plan) = (program.prepared(), program.interpreting());
    let (mut tx, login_role, decided_at) =
        begin_authorised_proposal_tx(pool, prepared, &transition.actor).await?;
    let transition = &Transition {
        decided_at: Some(decided_at),
        ..transition.clone()
    };

    // Always interpreted, so the trace shows the specification's own steps.
    let scope = describing_scope(
        prepared.program(),
        prepared.impact_plans(),
        &plan.keys,
        transformation,
        transition,
        Reads::BodyAndInvariants,
    );
    let state = load_state(&mut tx, &scope).await?;
    // The trace only describes. The act is then decided as any other is,
    // over the same state and the same draws, so asking for a trace cannot
    // change what is decided or recorded.
    let Drawn {
        decided: traced,
        draws,
    } = trace_drawing(prepared, transition, &state)?;
    let (TracedProposal::Completed { trace, .. } | TracedProposal::Errored { trace, .. }) = traced;
    let decided = decide_act(
        &mut tx,
        &plan,
        prepared,
        transition,
        &state,
        draws.into_subjects().into_iter(),
        &mut Vec::new(),
    )
    .await;
    let Drawn { decided, draws } = match decided {
        Ok(drawn) => drawn,
        Err(PgError::Kernel(error)) => {
            // Explicit, so a rollback failure surfaces as an error.
            tx.rollback().await.map_err(classify)?;
            return Ok(PgTracedOutcome::KernelErrored { error, trace });
        }
        Err(other) => return Err(other),
    };
    let outcome = finalise_outcome(
        pool,
        tx,
        transformation,
        transition,
        prepared,
        decided.map_err(|refused| (refused.reason, None)),
        &draws,
        &login_role,
    )
    .await?;
    Ok(PgTracedOutcome::Outcome { outcome, trace })
}

/// A refusal as a caller reports it.
pub(crate) struct Refusal {
    pub(crate) reason: String,
    pub(crate) rule: Option<String>,
    pub(crate) witness: Vec<WitnessBinding>,
    pub(crate) compared: Option<Compared>,
    pub(crate) compared_branches: Vec<Compared>,
    pub(crate) refused_by: RefusedBy,
}

/// Roll back, then record the refusal in `morpholog.rejections`. Every
/// refusing path records here, once.
///
/// The record is a separate autocommit insert on `pool`, because the
/// refusing transaction rolls back. A crash in between loses it: the log
/// is operational evidence, and audit stays the record that counts. A
/// failed insert is an error, never a rejected envelope.
pub(crate) async fn record_refusal(
    pool: &PgPool,
    tx: Transaction<'_, Postgres>,
    transformation: &Transformation,
    transition: &Transition,
    reason: &RejectionReason,
) -> Result<Refusal, PgError> {
    tx.rollback().await.map_err(classify)?;
    write_rejection(pool, transformation, transition, reason)
        .await
        .map_err(|e| PgError::RejectionLogFailure(Box::new(e)))?;
    let (compared, branches) = reason.compared();
    Ok(Refusal {
        reason: reason.to_string(),
        rule: rule_identity(reason),
        witness: reason.witness().to_vec(),
        compared: compared.cloned(),
        compared_branches: branches.to_vec(),
        refused_by: RefusedBy::of(reason),
    })
}

/// Persist a decided act: record and commit it, or roll back and log
/// the refusal.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a distinct input the caller already holds"
)]
async fn finalise_outcome(
    pool: &PgPool,
    mut tx: Transaction<'_, Postgres>,
    transformation: &Transformation,
    transition: &Transition,
    prepared: &PreparedProgram,
    decided: Result<Written, (RejectionReason, Option<Box<Explanation>>)>,
    draws: &DrawRecord,
    login_role: &LoginRole,
) -> Result<PgProposalOutcome, PgError> {
    match decided {
        Ok(written) => {
            write_acceptance_record(
                &mut tx,
                transformation,
                transition,
                prepared,
                &written,
                draws,
                login_role,
            )
            .await?;
            tx.commit().await.map_err(classify_commit)?;
            let new_claims = written.new_claims();
            Ok(PgProposalOutcome::Committed {
                transition_id: written.transition_id,
                actor: transition.actor.clone(),
                asserted_claims: written.asserted,
                new_claims,
                retracted_claims: written.retracted,
                emitted_intents: written.emitted,
                drawn_subjects: draws.subjects(),
            })
        }
        Err((reason, explanation)) => {
            let Refusal {
                reason,
                rule,
                witness,
                compared,
                compared_branches,
                refused_by,
            } = record_refusal(pool, tx, transformation, transition, &reason).await?;
            Ok(PgProposalOutcome::Rejected {
                reason,
                rule,
                witness,
                compared,
                compared_branches,
                explanation,
                refused_by,
            })
        }
    }
}

/// Load the pre-state for a proposal: every row of every predicate in
/// `scope`, or for a keyed predicate only the rows matching one of its
/// patterns' coordinates. Nothing else can affect the proposal. An empty
/// scope returns an empty state without a query.
///
/// Each pattern of each predicate is its own branch of a statement, with the
/// predicate spelled as a literal, so the partial indexes' predicates are
/// provable and each branch is its own index scan: two patterns in one
/// `or` became a bitmap scan, which locks heap pages, so a neighbouring
/// row's writer conflicted. A coordinate seeks by the digest of its key,
/// what those indexes hold, against the bound value's key through the
/// same function, or against the keys a subquery over another predicate's
/// matching rows yields. A seek that finds nothing still locks the index
/// range it searched, which is how SERIALIZABLE protects the absence. A
/// row two patterns both match comes back twice and is kept once. A scope
/// of many patterns takes several statements ([`PATTERNS_PER_LOAD`]), so
/// the caller's transaction must hold one snapshot.
pub(crate) async fn load_state(
    tx: &mut Transaction<'_, Postgres>,
    scope: &LoadScope,
) -> Result<State, PgError> {
    state_of(ordered_rows(tx, scope, "").await?)
}

/// The rows of `scope`, each once, by predicate and then digest. `also`
/// names further columns.
pub(crate) async fn ordered_rows(
    tx: &mut Transaction<'_, Postgres>,
    scope: &LoadScope,
    also: &str,
) -> Result<Vec<LoadedRow>, PgError> {
    if scope.filters.is_empty() {
        return Ok(Vec::new());
    }
    refuse_past_bind_limit(scope)?;
    let mut rows = Vec::new();
    if scope.patterns() <= PATTERNS_PER_LOAD {
        rows = load_rows(tx, load_sql_with(scope, also)?).await?;
    } else {
        for part in scope.parts(PATTERNS_PER_LOAD) {
            rows.extend(load_rows(tx, load_sql_with(&part, also)?).await?);
        }
        // Repeats must meet, and each predicate's claims come by digest, as
        // from one statement. The predicates may come in another order than
        // the database's collation gives; the kernel reads one at a time.
        rows.sort_by(|a, b| (&a.predicate, &a.hash).cmp(&(&b.predicate, &b.hash)));
    }
    each_once(&mut rows);
    Ok(rows)
}

/// [`load_state`] after the acts of `steps`, which this transaction has
/// written: their admissions come last, in the order they were made, as
/// the kernel's candidate state holds them.
async fn load_state_after(
    tx: &mut Transaction<'_, Postgres>,
    scope: &LoadScope,
    steps: &[DeltaStep],
) -> Result<State, PgError> {
    if steps.is_empty() {
        return load_state(tx, scope).await;
    }
    let mut placed = Vec::new();
    for row in ordered_rows(tx, scope, ", asserted_in").await? {
        let admitted_by = row.asserted_in()?;
        let claim = row.claim()?;
        let place = steps
            .iter()
            .position(|step| step.transition_id == admitted_by)
            .map(|step| {
                let within = steps[step].inserted.iter().position(|c| *c == claim);
                (step, within)
            });
        placed.push((place, claim));
    }
    // Stable, and `None` first: what was there before the acts keeps the
    // order it was loaded in.
    placed.sort_by_key(|(place, _)| *place);
    Ok(State::from_claims(
        placed.into_iter().map(|(_, claim)| claim).collect(),
    ))
}

/// [`load_state`] for a read that shows what it finds: the claims in the
/// order a whole read gives them, so of two spellings of one value it
/// shows the one the whole read does.
pub(crate) async fn load_state_as_asserted(
    tx: &mut Transaction<'_, Postgres>,
    scope: &LoadScope,
) -> Result<State, PgError> {
    if scope.filters.is_empty() {
        return Ok(State::default());
    }
    refuse_past_bind_limit(scope)?;
    let (union, binds) = load_union(scope, ", asserted_at")?;
    let sql = format!(
        "SELECT predicate_name, arguments, arguments_hash FROM (\n{union}\n) AS scope\n ORDER BY asserted_at, predicate_name, arguments::text, arguments_hash"
    );
    let mut rows = load_rows(tx, (sql, binds)).await?;
    each_once(&mut rows);
    state_of(rows)
}

fn refuse_past_bind_limit(scope: &LoadScope) -> Result<(), PgError> {
    let parameters = scope.parameters();
    if parameters > PG_BIND_LIMIT {
        return Err(PgError::InvalidState(format!(
            "the load would bind {parameters} parameters, more than PostgreSQL accepts in one statement"
        )));
    }
    Ok(())
}

/// A claim's row as a load returns it, its arguments not yet read.
pub(crate) struct LoadedRow {
    predicate: String,
    pub(crate) hash: Vec<u8>,
    row: PgRow,
}

async fn load_rows(
    tx: &mut Transaction<'_, Postgres>,
    (sql, binds): (String, Vec<serde_json::Value>),
) -> Result<Vec<LoadedRow>, PgError> {
    // Safe: the structure is rendered from the programme with the
    // predicate names quoted; every proposed value is a bound parameter.
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for value in binds {
        query = query.bind(value);
    }
    let rows = query.fetch_all(&mut **tx).await.map_err(classify)?;
    rows.into_iter()
        .map(|row| {
            Ok(LoadedRow {
                predicate: row.try_get("predicate_name").map_err(classify)?,
                hash: row.try_get("arguments_hash").map_err(classify)?,
                row,
            })
        })
        .collect()
}

impl LoadedRow {
    /// The transition that admitted the claim, where the load read it.
    pub(crate) fn asserted_in(&self) -> Result<Uuid, PgError> {
        self.row.try_get("asserted_in").map_err(classify)
    }

    pub(crate) fn claim(self) -> Result<ClaimInstance, PgError> {
        let arguments: serde_json::Value = self.row.try_get("arguments").map_err(classify)?;
        let args: Vec<EvalValue> = serde_json::from_value(arguments)?;
        Ok(ClaimInstance {
            predicate: PredicateName::from(self.predicate),
            args,
        })
    }
}

/// Drop the repeats of a row, which sit beside it.
fn each_once(rows: &mut Vec<LoadedRow>) {
    rows.dedup_by(|a, b| a.predicate == b.predicate && a.hash == b.hash);
}

fn state_of(rows: Vec<LoadedRow>) -> Result<State, PgError> {
    let claims = rows
        .into_iter()
        .map(LoadedRow::claim)
        .collect::<Result<_, _>>()?;
    Ok(State::from_claims(claims))
}

/// The loader's statement and its bound values, apart so a plan gate can
/// explain what production runs.
#[cfg(test)]
pub(crate) fn load_sql(scope: &LoadScope) -> Result<(String, Vec<serde_json::Value>), PgError> {
    load_sql_with(scope, "")
}

fn load_sql_with(
    scope: &LoadScope,
    also: &str,
) -> Result<(String, Vec<serde_json::Value>), PgError> {
    let (union, binds) = load_union(scope, also)?;
    // Ordered because a refusal's witness is the first violating match;
    // an unordered scan could explain the same refusal differently between
    // runs. By the primary key, which the index already provides: ordering
    // by `asserted_at` forces a sort (measured ~1.8x propose latency at 20k
    // claims) and depends on history.
    let sql = format!(
        "SELECT predicate_name, arguments, arguments_hash{also} FROM (\n{union}\n) AS scope\n ORDER BY predicate_name, arguments_hash"
    );
    Ok((sql, binds))
}

/// The rows of `scope`, once for each pattern they match, and the values
/// the statement binds. `also` names further columns.
fn load_union(scope: &LoadScope, also: &str) -> Result<(String, Vec<serde_json::Value>), PgError> {
    // One select per pattern, joined by UNION ALL, so the planner plans
    // each on its own: a keyed pattern seeks its index whatever a whole
    // predicate beside it costs, and each read's lock footprint is its
    // own.
    let mut selects = Vec::with_capacity(scope.filters.len());
    let mut seeks = Seeks {
        keys: &scope.keys,
        binds: Vec::new(),
        depth: 0,
    };
    for (predicate, filter) in &scope.filters {
        let literal = quote_literal(predicate.as_str());
        let mut conditions = Vec::new();
        match filter {
            LoadFilter::Whole => conditions.push(format!("predicate_name = {literal}")),
            LoadFilter::Keyed(patterns) => {
                for pattern in patterns {
                    seeks.depth = 0;
                    let conjunction = seeks.claims(predicate, pattern, "")?;
                    conditions.push(format!("predicate_name = {literal} AND {conjunction}"));
                }
            }
        }
        for condition in conditions {
            selects.push(format!(
                "SELECT predicate_name, arguments, arguments_hash{also} FROM morpholog.claims WHERE {condition}"
            ));
        }
    }
    Ok((selects.join("\nUNION ALL\n"), seeks.binds))
}

/// The conditions of one load statement, and what they bind.
struct Seeks<'a> {
    keys: &'a UniqueKeys,
    binds: Vec<serde_json::Value>,
    /// How many aliases the subqueries have taken.
    depth: usize,
}

impl Seeks<'_> {
    /// The condition that finds one pattern's claims on the rows
    /// `qualifier` names. A pattern that brings the whole of a unique key
    /// is found by it alone: at most one claim holds the key, so the other
    /// coordinates would only leave out a claim the kernel can judge.
    /// Otherwise each coordinate is sought.
    fn claims(
        &mut self,
        predicate: &PredicateName,
        pattern: &[(usize, Key)],
        qualifier: &str,
    ) -> Result<String, PgError> {
        let keys = self.keys;
        if let Some(key) = brought_key(keys, predicate, pattern) {
            return self.by_key(key, pattern, qualifier);
        }
        let mut conjuncts = Vec::with_capacity(pattern.len());
        for (position, key) in pattern {
            let sought = crate::compiled::seek_expression(qualifier, *position);
            conjuncts.push(match key {
                Key::Value(value) => format!("{sought} = {}", self.digest(value)?),
                Key::OneOf(values) | Key::Place { values, .. } => {
                    any_of(&sought, &self.digests(values)?)
                }
                Key::Field { .. } | Key::Reached { .. } => {
                    format!("{sought} = ANY(ARRAY({}))", self.values_of(key)?)
                }
            });
        }
        Ok(conjuncts.join(" AND "))
    }

    /// The claims a whole key names: one key, or one for each element or
    /// row of a collection, its places kept together. More rows than
    /// [`MAX_ELEMENT_KEYS`] are bound as one value: a seek over so many
    /// locks the relation however it is written, and a parameter for each
    /// field would spend the statement's.
    fn by_key(
        &mut self,
        key: &[usize],
        pattern: &[(usize, Key)],
        qualifier: &str,
    ) -> Result<String, PgError> {
        let fields: Vec<&Key> = key
            .iter()
            .filter_map(|p| pattern.iter().find(|(q, _)| q == p))
            .map(|(_, key)| key)
            .collect();
        let sought = joint_expression(qualifier, key);
        let rows = fields.iter().find_map(|key| match key {
            Key::OneOf(values) | Key::Place { values, .. } => Some(values.len()),
            _ => None,
        });
        // No key, so nothing to bind: a statement binds only what it names.
        if rows == Some(0) {
            return Ok("FALSE".to_string());
        }
        // A field every key shares is bound once.
        let mut shared: Vec<Option<String>> = Vec::with_capacity(fields.len());
        for field in &fields {
            shared.push(match field {
                Key::Value(value) => Some(self.digest(value)?),
                _ => None,
            });
        }
        let Some(rows) = rows else {
            return Ok(format!(
                "{sought} = {}",
                joint(shared.into_iter().flatten())
            ));
        };
        // Each row's own fields, in the key's order.
        let varying = |row: usize| {
            fields.iter().filter_map(move |field| match field {
                Key::OneOf(values) | Key::Place { values, .. } => values.get(row),
                _ => None,
            })
        };
        if rows > MAX_ELEMENT_KEYS {
            let rows: Vec<Vec<&EvalValue>> = (0..rows).map(|row| varying(row).collect()).collect();
            self.binds.push(serde_json::to_value(rows)?);
            let mut places = 0..;
            let digests = shared.into_iter().map(|field| {
                field.unwrap_or_else(|| {
                    let place = places.next().unwrap_or_default();
                    format!(
                        "morpholog.claim_digest(morpholog.value_key_v1(brought.fields -> {place}))"
                    )
                })
            });
            return Ok(format!(
                "{sought} = ANY(ARRAY(SELECT {} FROM jsonb_array_elements(${}::jsonb) AS brought(fields)))",
                joint(digests),
                self.binds.len()
            ));
        }
        let mut digests = Vec::with_capacity(rows);
        for row in 0..rows {
            let mut varying = varying(row);
            let mut parts = Vec::with_capacity(fields.len());
            for field in &shared {
                if let Some(digest) = field {
                    parts.push(digest.clone());
                } else if let Some(value) = varying.next() {
                    parts.push(self.digest(value)?);
                }
            }
            digests.push(joint(parts));
        }
        Ok(any_of(&sought, &digests))
    }

    /// The digest of a bound value's key.
    fn digest(&mut self, value: &EvalValue) -> Result<String, PgError> {
        self.binds.push(serde_json::to_value(value)?);
        Ok(format!(
            "morpholog.claim_digest(morpholog.value_key_v1(${}::jsonb))",
            self.binds.len()
        ))
    }

    /// Each value's digest once.
    fn digests(&mut self, values: &[EvalValue]) -> Result<Vec<String>, PgError> {
        let mut seen: Vec<&EvalValue> = Vec::new();
        let mut digests = Vec::new();
        for value in values {
            if !seen.contains(&value) {
                digests.push(self.digest(value)?);
                seen.push(value);
            }
        }
        Ok(digests)
    }

    /// The digests of a value set, as a one-column select: a field's are
    /// what its own predicate's matching rows hold, each nesting level
    /// under its own alias.
    fn values_of(&mut self, key: &Key) -> Result<String, PgError> {
        Ok(match key {
            Key::Value(value) => format!("SELECT {}", self.digest(value)?),
            Key::OneOf(values) | Key::Place { values, .. } => {
                let digests = self.digests(values)?;
                if digests.is_empty() {
                    "SELECT NULL::bytea WHERE FALSE".to_string()
                } else {
                    format!("SELECT unnest(ARRAY[{}])", digests.join(", "))
                }
            }
            Key::Field {
                predicate,
                position,
                of,
            } => {
                self.depth += 1;
                let alias = format!("f{}", self.depth);
                let inner = format!("{alias}.");
                let matching = self.claims(predicate, of, &inner)?;
                format!(
                    "SELECT {} FROM morpholog.claims {alias} WHERE {alias}.predicate_name = {} AND {matching}",
                    crate::compiled::seek_expression(&inner, *position),
                    quote_literal(predicate.as_str())
                )
            }
            Key::Reached { seed, link } => self.reached(seed, link)?,
        })
    }

    /// The seed's keys and every key reached from them through the link,
    /// one step per round of a recursive query: each step an index seek on
    /// the link's `from` coordinate, which a pattern keyed by this reached
    /// key already asks `provision indexes` for. `UNION`, not `UNION ALL`,
    /// so a loop in the data ends.
    fn reached(&mut self, seed: &Key, link: &morpholog_core::Link) -> Result<String, PgError> {
        let seeds = self.values_of(seed)?;
        self.depth += 1;
        let (walk, edge) = (format!("r{}", self.depth), format!("e{}", self.depth));
        let at = format!("{edge}.");
        Ok(format!(
            "WITH RECURSIVE {walk}(k) AS ({seeds} UNION SELECT {} FROM morpholog.claims {edge} JOIN {walk} ON {} = {walk}.k WHERE {edge}.predicate_name = {}) SELECT k FROM {walk}",
            crate::compiled::seek_expression(&at, link.to),
            crate::compiled::seek_expression(&at, link.from),
            quote_literal(link.predicate.as_str())
        ))
    }
}

/// An array, not `IN (subquery)`: the planner computes the array once and
/// seeks the index with it, where it turned a disjunction of subqueries
/// into a filter over every row. Each element binds one parameter inside
/// the array, so the planner knows how many it seeks and keeps a plain
/// index scan: an array built from one bound JSON array was a bitmap scan
/// at any size, which locks heap pages.
fn any_of(sought: &str, digests: &[String]) -> String {
    if digests.is_empty() {
        "FALSE".to_string()
    } else {
        format!("{sought} = ANY(ARRAY[{}])", digests.join(", "))
    }
}

/// The most parameters PostgreSQL binds in one statement (the count is a
/// 16-bit field of the protocol).
pub(crate) const PG_BIND_LIMIT: usize = 65_535;

/// The most patterns one statement of a load seeks. PostgreSQL recurses
/// once for each select of a union, so some thousands overflow its stack,
/// and PostgreSQL 19.0 plans a union in time that grows with the cube of
/// its selects: 10,000 took minutes where 18 took a second.
const PATTERNS_PER_LOAD: usize = 250;

/// The most parameters one key binds in the loader's statement.
fn parameters_of(key: &Key) -> usize {
    match key {
        Key::Value(_) => 1,
        Key::OneOf(values) => values.len(),
        Key::Place { values, .. } => values.len().min(MAX_ELEMENT_KEYS),
        Key::Field { of, .. } => of.iter().map(|(_, key)| parameters_of(key)).sum(),
        Key::Reached { seed, .. } => parameters_of(seed),
    }
}

/// What a loaded state must serve. `BodyAnd`: a proposal, where the
/// interpreter evaluates the invariants at these indices and the claims
/// table says what the delta changed. `BodyAndInvariants`: the kernel
/// alone, which evaluates every invariant and works out what the delta
/// changed from the state it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reads<'a> {
    BodyAnd(&'a [usize]),
    BodyAndInvariants,
}

impl Reads<'_> {
    pub(crate) const BODY: Self = Reads::BodyAnd(&[]);
}

/// How much of one predicate a load fetches: every row, or the rows
/// matching any pattern's coordinates, each pattern a conjunction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoadFilter {
    Whole,
    Keyed(Vec<Vec<(usize, Key)>>),
}

impl LoadFilter {
    /// Without the coordinates that read through any of `predicates`:
    /// whole once a pattern has none left.
    fn without_fields_through(&mut self, predicates: &BTreeSet<PredicateName>) {
        let LoadFilter::Keyed(patterns) = self else {
            return;
        };
        for pattern in patterns.iter_mut() {
            pattern.retain(|(_, key)| !key.reads_any(predicates));
        }
        if patterns.iter().any(Vec::is_empty) {
            *self = LoadFilter::Whole;
        }
    }

    fn union(&mut self, other: LoadFilter) {
        match (&mut *self, other) {
            (LoadFilter::Whole, _) => {}
            (_, LoadFilter::Whole) => *self = LoadFilter::Whole,
            (LoadFilter::Keyed(mine), LoadFilter::Keyed(theirs)) => {
                for pattern in theirs {
                    if !mine.contains(&pattern) {
                        mine.push(pattern);
                    }
                }
            }
        }
    }
}

/// What `load_state` fetches for one execution, by predicate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LoadScope {
    pub(crate) filters: BTreeMap<PredicateName, LoadFilter>,
    pub(crate) keys: UniqueKeys,
}

impl LoadScope {
    pub(crate) fn add(&mut self, predicate: PredicateName, filter: LoadFilter) {
        match self.filters.entry(predicate) {
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(filter);
            }
            std::collections::btree_map::Entry::Occupied(mut o) => o.get_mut().union(filter),
        }
    }

    /// Both scopes' rows: what a batch loads once for all its acts.
    pub(crate) fn union(&mut self, other: LoadScope) {
        // One programme's acts, so one set of keys.
        self.keys = other.keys;
        for (predicate, filter) in other.filters {
            self.add(predicate, filter);
        }
    }

    /// The parameters the loader's statement for this scope binds.
    pub(crate) fn parameters(&self) -> usize {
        self.filters
            .values()
            .map(|filter| match filter {
                LoadFilter::Whole => 0,
                LoadFilter::Keyed(patterns) => patterns
                    .iter()
                    .flatten()
                    .map(|(_, key)| parameters_of(key))
                    .sum(),
            })
            .sum()
    }

    /// The selects the loader writes for this scope.
    fn patterns(&self) -> usize {
        self.filters
            .values()
            .map(|filter| match filter {
                LoadFilter::Whole => 1,
                LoadFilter::Keyed(patterns) => patterns.len(),
            })
            .sum()
    }

    /// This scope as several, each of at most `most` patterns: together
    /// they load what it loads.
    fn parts(&self, most: usize) -> Vec<LoadScope> {
        let empty = || LoadScope {
            keys: self.keys.clone(),
            ..LoadScope::default()
        };
        let mut parts = vec![empty()];
        let mut room = most;
        for (predicate, filter) in &self.filters {
            let pieces = match filter {
                LoadFilter::Whole => vec![LoadFilter::Whole],
                LoadFilter::Keyed(patterns) => patterns
                    .iter()
                    .map(|pattern| LoadFilter::Keyed(vec![pattern.clone()]))
                    .collect(),
            };
            for piece in pieces {
                if room == 0 {
                    parts.push(empty());
                    room = most;
                }
                if let Some(part) = parts.last_mut() {
                    part.add(predicate.clone(), piece);
                }
                room -= 1;
            }
        }
        parts
    }

    /// Within what one statement can bind: while over the limit, the
    /// largest element key goes, the first of equals in predicate and
    /// pattern order, its pattern keeping its other coordinates and
    /// reading whole when none remain. Each step loads a superset, so the
    /// projection stays one the kernel decides the same over. An element
    /// key nested inside a field key is counted but never dropped; a
    /// statement still over the limit with none left to drop is refused
    /// by the loader.
    pub(crate) fn within_parameter_budget(&mut self) {
        while self.parameters() > PG_BIND_LIMIT {
            let mut largest: Option<(PredicateName, usize, usize, usize)> = None;
            for (predicate, filter) in &self.filters {
                let LoadFilter::Keyed(patterns) = filter else {
                    continue;
                };
                for (p, pattern) in patterns.iter().enumerate() {
                    for (c, (_, key)) in pattern.iter().enumerate() {
                        if let Key::OneOf(values) | Key::Place { values, .. } = key
                            && largest
                                .as_ref()
                                .is_none_or(|(_, _, _, n)| values.len() > *n)
                        {
                            largest = Some((predicate.clone(), p, c, values.len()));
                        }
                    }
                }
            }
            let Some((predicate, p, c, _)) = largest else {
                return;
            };
            if let Some(filter) = self.filters.get_mut(&predicate)
                && let LoadFilter::Keyed(patterns) = filter
            {
                patterns[p].remove(c);
                if patterns[p].is_empty() {
                    *filter = LoadFilter::Whole;
                }
            }
        }
    }

    /// The scope for an act that runs after acts admitting `predicates`.
    /// A key read through one of them may name a value only a row an
    /// earlier act admits holds, whose dependants the snapshot load would
    /// miss; that coordinate goes, the pattern's others stay. A retract
    /// only removes rows, so it changes nothing here.
    pub(crate) fn after_admissions_of(&mut self, predicates: &BTreeSet<PredicateName>) {
        for filter in self.filters.values_mut() {
            filter.without_fields_through(predicates);
        }
    }

    /// The predicates in scope, whatever their filters.
    #[cfg(test)]
    pub(crate) fn predicates(&self) -> Vec<PredicateName> {
        self.filters.keys().cloned().collect()
    }

    /// Whether a claim of `full` would be loaded: the same test in the
    /// kernel's terms, for holding the loader to the plan. A field is
    /// resolved against the whole state.
    #[cfg(test)]
    pub(crate) fn admits(&self, claim: &ClaimInstance, full: &State) -> bool {
        match self.filters.get(&claim.predicate) {
            None => false,
            Some(LoadFilter::Whole) => true,
            Some(LoadFilter::Keyed(patterns)) => patterns
                .iter()
                .any(|pattern| self.finds(&claim.predicate, pattern, &claim.args, full)),
        }
    }

    /// Whether a pattern finds these arguments: by the unique key it
    /// brings, one row of a collection at a time, or by every coordinate.
    #[cfg(test)]
    fn finds(
        &self,
        predicate: &PredicateName,
        pattern: &[(usize, Key)],
        args: &[EvalValue],
        full: &State,
    ) -> bool {
        let key = brought_key(&self.keys, predicate, pattern);
        let sought: Vec<&(usize, Key)> = pattern
            .iter()
            .filter(|(position, _)| key.is_none_or(|key| key.contains(position)))
            .collect();
        let columns: Vec<(Vec<EvalValue>, &EvalValue, bool)> = sought
            .iter()
            .filter_map(|(position, key)| {
                let of_a_row = matches!(key, Key::Place { .. });
                Some((self.key_values(key, full), args.get(*position)?, of_a_row))
            })
            .collect();
        let rows = columns.iter().map(|(values, ..)| values.len()).max();
        columns.len() == sought.len()
            && columns.iter().all(|(values, arg, _)| values.contains(arg))
            && (key.is_none()
                || (0..rows.unwrap_or(0)).any(|row| {
                    columns
                        .iter()
                        .all(|(values, arg, of_a_row)| !of_a_row || values.get(row) == Some(*arg))
                }))
    }

    /// Every value a key stands for, over the whole state.
    #[cfg(test)]
    fn key_values(&self, key: &Key, full: &State) -> Vec<EvalValue> {
        match key {
            Key::Value(v) => vec![v.clone()],
            Key::OneOf(values) | Key::Place { values, .. } => values.clone(),
            Key::Field {
                predicate,
                position,
                of,
            } => full
                .claims_for(predicate.as_str())
                .filter(|row| self.finds(predicate, of, &row.args, full))
                .filter_map(|row| row.args.get(*position).cloned())
                .collect(),
            Key::Reached { seed, link } => {
                let mut reached = self.key_values(seed, full);
                let mut next = 0;
                while let Some(at) = reached.get(next).cloned() {
                    next += 1;
                    for row in full.claims_for(link.predicate.as_str()) {
                        if row.args.get(link.from) == Some(&at)
                            && let Some(to) = row.args.get(link.to)
                            && !reached.contains(to)
                        {
                            reached.push(to.clone());
                        }
                    }
                }
                reached
            }
        }
    }
}

/// What `load_state` must fetch for this transformation:
///
/// - every predicate the body reads, keyed by the coordinates its
///   patterns fix before the body runs (see [`morpholog_core::ReadPlan`]),
///   or whole when a pattern fixes none;
/// - every predicate read by an invariant the interpreter checks, whole,
///   where the body writes something that can touch that invariant. The
///   kernel skips an invariant the delta leaves untouched, so one the body
///   cannot touch is never evaluated;
/// - with [`Reads::BodyAndInvariants`], where the interpreter checks every
///   invariant, also every predicate the body admits, keyed as the body's
///   reads are (it decides from its state whether an admit changed
///   anything).
///
/// `impact` is the programme's impact plans, one per invariant, in order.
///
/// The promise is equivalence: proposing against this projection decides
/// as against full state, pinned by the scope differential. What a
/// refusal says takes [`describing_scope`].
pub(crate) fn load_scope(
    program: &Program,
    impact: &[ImpactPlan],
    keys: &UniqueKeys,
    transformation: &Transformation,
    transition: &Transition,
    reads: Reads<'_>,
) -> LoadScope {
    let plan = ReadPlan::of(transformation, &program.definitions);
    scope_of_plan(
        &plan,
        program,
        impact,
        keys,
        transformation,
        transition,
        reads,
    )
}

/// [`load_scope`] of a programme that has no plan.
#[cfg(test)]
pub(crate) fn compute_load_scope(
    program: &Program,
    transformation: &Transformation,
    transition: &Transition,
    reads: Reads<'_>,
) -> LoadScope {
    let keys = UniqueKeys::of(program);
    let impact = impact_plans(program);
    load_scope(program, &impact, &keys, transformation, transition, reads)
}

/// The impact plans of a programme that has not been prepared.
#[cfg(test)]
pub(crate) fn impact_plans(program: &Program) -> Vec<ImpactPlan> {
    program
        .invariants
        .iter()
        .map(|inv| ImpactPlan::with_definitions(inv, &program.definitions))
        .collect()
}

/// [`load_scope`] for a load a refusal is described from: it also
/// holds every row matched before the conjunct that fails.
pub(crate) fn describing_scope(
    program: &Program,
    impact: &[ImpactPlan],
    keys: &UniqueKeys,
    transformation: &Transformation,
    transition: &Transition,
    reads: Reads<'_>,
) -> LoadScope {
    let plan = ReadPlan::in_order(transformation, &program.definitions);
    scope_of_plan(
        &plan,
        program,
        impact,
        keys,
        transformation,
        transition,
        reads,
    )
}

fn scope_of_plan(
    plan: &ReadPlan,
    program: &Program,
    impact: &[ImpactPlan],
    keys: &UniqueKeys,
    transformation: &Transformation,
    transition: &Transition,
    reads: Reads<'_>,
) -> LoadScope {
    let (invariants, definitions) = (&program.invariants, &program.definitions);
    let resolve = |filter: &ReadFilter| match filter.resolve(transformation, transition) {
        Some(patterns) => LoadFilter::Keyed(patterns),
        None => LoadFilter::Whole,
    };
    let mut scope = LoadScope {
        keys: keys.clone(),
        ..LoadScope::default()
    };
    for (predicate, filter) in &plan.reads {
        scope.add(predicate.clone(), resolve(filter));
    }
    let interpreted: Vec<usize> = match reads {
        Reads::BodyAndInvariants => {
            for (predicate, filter) in &plan.admits {
                scope.add(predicate.clone(), resolve(filter));
            }
            (0..invariants.len()).collect()
        }
        Reads::BodyAnd(indices) => indices.to_vec(),
    };
    let mut referenced = std::collections::BTreeSet::new();
    if !interpreted.is_empty() {
        let written = morpholog_core::predicates_written_by(transformation);
        for i in interpreted {
            if written.iter().any(|p| impact[i].may_read(p)) {
                let body = &invariants[i].body;
                morpholog_core::predicates_referenced_by_prop(body, definitions, &mut referenced);
            }
        }
    }
    for predicate in referenced {
        scope.add(predicate, LoadFilter::Whole);
    }
    scope.within_parameter_budget();
    scope
}

/// One entry in an audit row's `invariants_checked`: an active invariant
/// the transition was admitted under, with its `version` at the time.
///
/// Every active invariant is listed, whether it was discharged because the
/// delta could not affect it, because every affected case held, or by a
/// whole evaluation. Distinct from the kernel's transient
/// `TraceEntry::InvariantCheck`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditedInvariantCheck {
    pub name: InvariantName,
    pub version: u32,
}

/// The `kind` column's values, shared by writer and readers so they cannot
/// drift; the schema's CHECK constraint pins the same set.
pub(crate) const REJECTION_KIND_INVARIANT: &str = "invariant";

pub(crate) const REJECTION_KIND_REQUIRE: &str = "require";

pub(crate) const REJECTION_KIND_BIND: &str = "bind";

pub(crate) const REJECTION_KIND_EMIT: &str = "emit";

/// The refused rule's stable identifier, or `None` when it has none.
/// Taken from the variant, never parsed from the display text.
pub(crate) fn rule_identity(reason: &RejectionReason) -> Option<String> {
    match reason {
        RejectionReason::Invariant { name, .. } => Some(name.to_string()),
        RejectionReason::Require { name, .. } | RejectionReason::BindNone { name, .. } => {
            name.as_ref().map(ToString::to_string)
        }
        RejectionReason::RepeatedIntent { .. } => None,
    }
}

/// NULL for an empty list, not `[]`: "none captured", not "captured, empty".
fn some_json<T: serde::Serialize>(list: &[T]) -> Result<Option<serde_json::Value>, PgError> {
    (!list.is_empty())
        .then(|| serde_json::to_value(list))
        .transpose()
        .map_err(PgError::Encoding)
}

/// Record a refused proposal in `morpholog.rejections`, autocommit on the
/// pool, since the refusing transaction has rolled back (see
/// [`record_refusal`]). The kind, rule and version columns come from the
/// [`RejectionReason`] variant, never from parsing its display text.
pub(crate) async fn write_rejection(
    pool: &PgPool,
    transformation: &Transformation,
    transition: &Transition,
    reason: &RejectionReason,
) -> Result<(), PgError> {
    let (kind, rule, invariant_version): (&str, &str, Option<i64>) = match reason {
        RejectionReason::Invariant { name, version, .. } => (
            REJECTION_KIND_INVARIANT,
            name.as_str(),
            Some(i64::from(*version)),
        ),
        // A named gate stores its name, so refusals group by cause. An
        // unnamed one stores the rendered expression: unstable, but better
        // than nothing in an operational log.
        RejectionReason::Require { name, rendered, .. } => (
            REJECTION_KIND_REQUIRE,
            name.as_ref().map_or(rendered.as_str(), RuleName::as_str),
            None,
        ),
        RejectionReason::BindNone { name, rendered, .. } => (
            REJECTION_KIND_BIND,
            name.as_ref().map_or(rendered.as_str(), RuleName::as_str),
            None,
        ),
        RejectionReason::RepeatedIntent { rendered, .. } => {
            (REJECTION_KIND_EMIT, rendered.as_str(), None)
        }
    };
    // NULL, not `[]`: "none captured", not "captured, empty".
    let witness_json = some_json(reason.witness())?;
    let (compared, branches) = reason.compared();
    let compared_json = compared
        .map(serde_json::to_value)
        .transpose()
        .map_err(PgError::Encoding)?;
    let compared_branches_json = some_json(branches)?;
    let args_json: serde_json::Value =
        serde_json::to_value(&transition.args).map_err(PgError::Encoding)?;
    let actor_json: serde_json::Value =
        serde_json::to_value(EvalValue::Subject(transition.actor.clone()))
            .map_err(PgError::Encoding)?;
    sqlx::query!(
        "INSERT INTO morpholog.rejections (
            rejection_id, transformation_name, arguments, actor,
            kind, rule, invariant_version, reason, witness, compared, compared_branches
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        Uuid::now_v7(),
        transformation.name.as_str(),
        args_json,
        actor_json,
        kind,
        rule,
        invariant_version,
        reason.to_string(),
        witness_json,
        compared_json,
        compared_branches_json,
    )
    .execute(pool)
    .await
    .map_err(classify_checked_query)?;
    Ok(())
}

/// Apply a delta to the claims table: deletes, then inserts. Split from
/// [`write_delta`] so the differentials can write one alone.
///
/// Returns the effective delta, with the table answering membership: a
/// delete that removed a row, or an insert that changed nothing, found
/// the claim present. Returns too the row operations, in the order they
/// ran, for the audit row: scoring reads the first, replay the second.
pub(crate) async fn write_claim_delta(
    tx: &mut Transaction<'_, Postgres>,
    transition_id: Uuid,
    asserted_claims: &[ClaimInstance],
    retracted_claims: &[ClaimInstance],
) -> Result<(EffectiveDelta, Vec<Operation>), PgError> {
    let mut present: HashSet<ClaimInstance> = HashSet::new();
    let mut operations = Vec::new();
    // Each distinct retraction must delete exactly one row; zero means
    // the table disagrees with the pre-state (SSI catches concurrent
    // interference later). The digest finds the row; the equality on the
    // array makes a digest collision retract nothing, not the wrong claim.
    let mut seen: HashSet<(PredicateName, String)> = HashSet::new();
    for claim in retracted_claims {
        let args_repr = serde_json::to_string(&claim.args)?;
        let key = (claim.predicate.clone(), args_repr);
        if !seen.insert(key) {
            continue;
        }
        let args_json: serde_json::Value = serde_json::to_value(&claim.args)?;
        // The name is written in, here and below. PostgreSQL may keep one
        // plan for every value of a parameter, and such a plan locks the
        // parts of all predicates.
        let delete = format!(
            "DELETE FROM morpholog.claims
             WHERE predicate_name = {}
               AND arguments_hash = morpholog.claim_key_v1($1)
               AND arguments = $1",
            quote_literal(claim.predicate.as_str())
        );
        let result = sqlx::query(sqlx::AssertSqlSafe(delete))
            .bind(args_json)
            .execute(&mut **tx)
            .await
            .map_err(classify)?;
        if result.rows_affected() != 1 {
            return Err(PgError::InvalidState(format!(
                "expected exactly 1 row deleted for retraction of `{}`, got {}",
                claim.predicate,
                result.rows_affected()
            )));
        }
        operations.push(Operation::new(OperationKind::Del, claim));
        present.insert(claim.clone());
    }

    // Claims are a set: asserting a present claim is a no-op.
    let mut inserted_here: HashSet<ClaimInstance> = HashSet::new();
    for claim in asserted_claims {
        // Two spellings of one figure, `1` and `1.0`, are one claim, and
        // the table's key would take them for two.
        if inserted_here.contains(claim) {
            operations.push(Operation::new(OperationKind::Noop, claim));
            continue;
        }
        let args_json: serde_json::Value = serde_json::to_value(&claim.args)?;
        let result = sqlx::query!(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             VALUES ($1, $2, $3)
             ON CONFLICT DO NOTHING",
            claim.predicate.as_str(),
            args_json,
            transition_id,
        )
        .execute(&mut **tx)
        .await
        .map_err(classify_checked_query)?;
        let inserted = result.rows_affected() == 1;
        operations.push(Operation::new(
            if inserted {
                OperationKind::Ins
            } else {
                OperationKind::Noop
            },
            claim,
        ));
        if inserted {
            inserted_here.insert(claim.clone());
        } else {
            // The whole table has no key to name in `ON CONFLICT`, so a
            // unique index of somebody else's skips a claim as silently.
            let sought = format!(
                "SELECT EXISTS (
                     SELECT 1 FROM morpholog.claims
                      WHERE predicate_name = {}
                        AND arguments_hash = morpholog.claim_key_v1($1))",
                quote_literal(claim.predicate.as_str())
            );
            let held: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sought))
                .bind(args_json)
                .fetch_one(&mut **tx)
                .await
                .map_err(classify)?;
            if !held {
                return Err(PgError::InvalidState(format!(
                    "a claim of `{}` is not held, and a unique index or constraint that is not \
                     Morpholog's own, on a table that holds the claims, refuses it",
                    claim.predicate
                )));
            }
            present.insert(claim.clone());
        }
    }

    let effective = EffectiveDelta::of(asserted_claims, retracted_claims, |c| present.contains(c));
    Ok((effective, operations))
}

/// The record of an admitted transition: the audit row and one outbox row
/// per emitted intent, written after every invariant is discharged.
/// `invariants_checked` lists all of the programme's invariants, so the
/// audit leaf does not depend on the plan.
pub(crate) async fn write_acceptance_record(
    tx: &mut Transaction<'_, Postgres>,
    transformation: &Transformation,
    transition: &Transition,
    prepared: &PreparedProgram,
    written: &Written,
    draws: &DrawRecord,
    login_role: &LoginRole,
) -> Result<(), PgError> {
    let checked: Vec<AuditedInvariantCheck> = prepared
        .program()
        .invariants
        .iter()
        .map(|inv| AuditedInvariantCheck {
            name: inv.name.clone(),
            version: inv.version,
        })
        .collect();
    // The login role that asserted the actor, read once when this
    // transaction opened and checked against the actor policy, so the
    // identity CHECKED and the identity RECORDED cannot differ.
    let attestation = AuditAttestation::Gateway {
        authenticated_by: login_role.name.clone(),
        authenticated_by_oid: Some(login_role.oid),
    };
    // The actor is stored as a tagged `EvalValue::Subject`; `actor_repr`
    // only applies when serialising through `Transition`.
    sqlx::query!(
        "INSERT INTO morpholog.audit (
            transition_id, transformation_name, arguments, actor,
            invariant_epoch, invariants_checked,
            asserted_claims, retracted_claims, emitted_intents, attestation,
            parameters, model_hash, semantics_version, drawn_subjects, operations
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
        written.transition_id,
        transformation.name.as_str(),
        serde_json::to_value(&transition.args)?,
        serde_json::to_value(EvalValue::Subject(transition.actor.clone()))?,
        1_i32,
        serde_json::to_value(&checked)?,
        serde_json::to_value(&written.asserted)?,
        serde_json::to_value(&written.retracted)?,
        serde_json::to_value(&written.emitted)?,
        serde_json::to_value(&attestation)?,
        serde_json::to_value(
            transformation
                .parameters
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        )?,
        prepared.model_hash(),
        // The kernel linked into this binary decided the row.
        i64::from(morpholog_core::SEMANTICS_VERSION),
        serde_json::to_value(&draws.0)?,
        serde_json::to_value(&written.operations)?,
    )
    .execute(&mut **tx)
    .await
    .map_err(classify_checked_query)?;

    for intent in &written.emitted {
        let intent_id = Uuid::now_v7();
        let idempotency_key = compute_idempotency_key(written.transition_id, intent)?;
        let args_json: serde_json::Value = serde_json::to_value(&intent.args)?;
        sqlx::query!(
            "INSERT INTO morpholog.outbox (
                intent_id, transition_id, intent_type, arguments, idempotency_key
             ) VALUES ($1, $2, $3, $4, $5)",
            intent_id,
            written.transition_id,
            intent.name.as_str(),
            args_json,
            idempotency_key,
        )
        .execute(&mut **tx)
        .await
        .map_err(classify_checked_query)?;
    }

    Ok(())
}

/// Deterministic idempotency key for an emitted intent:
///
/// ```text
/// hex(sha256(transition_id_bytes ‖ 0x00 ‖ name_bytes ‖ 0x00 ‖ canonical_json(args)))
/// ```
///
/// `canonical_json` is `serde_json` output, stable because derived
/// `Serialize` fixes field order and there are no map-like values.
///
/// Unique per `(transition_id, intent.name, intent.args)`. It prevents
/// duplicate outbox rows under retry, not duplicate business events,
/// which need a key from the inbound request.
///
/// The kernel refuses an act that emits one intent twice, so a key met
/// again at the insert, [`PgError::DuplicateIntent`], is not expected.
pub fn compute_idempotency_key(
    transition_id: Uuid,
    intent: &IntentInstance,
) -> Result<String, serde_json::Error> {
    let args_bytes = serde_json::to_vec(&intent.args)?;
    let mut hasher = Sha256::new();
    hasher.update(transition_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(intent.name.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(&args_bytes);
    Ok(hex::encode(hasher.finalize()))
}
