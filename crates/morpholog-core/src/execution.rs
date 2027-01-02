//! Privileged execution seams.
//!
//! Ordinary execution uses the normal kernel entry points. These
//! operations exist for an execution layer that has already established
//! something the kernel cannot verify from its own inputs: a partition of
//! the invariants it has taken on itself, or the change a staged delta
//! made to the admitted set. Each operation states the obligation its
//! caller assumes. Keeping those obligations is how an execution layer
//! keeps the law that preparation and execution may change cost, never
//! meaning.
//!
//! An operation belongs here only when an execution layer supplies a
//! derived fact or partition that claims to preserve semantics
//! established elsewhere, the kernel cannot verify it from its own
//! inputs, and a false but well-formed value can change the semantic
//! outcome: the admitted change, the rejection with its rule, version
//! and witness, or the error. Primary inputs, performance hints and
//! storage helpers do not qualify.

use crate::admission::{Admission, EffectiveDelta};
use crate::eval::EvalError;
use crate::explain::BrokenCases;
use crate::ir::InvariantName;
use crate::propose::{RejectionReason, TraceSink, judge_invariants};
use crate::state::{Candidate, ClaimInstance, State, StateRef};

/// The admission for one contiguous run of `admission`'s invariants, with
/// their impact plans: the part an execution layer that checks the other
/// invariants itself hands back to the kernel.
///
/// The caller owes the exact run its execution plan assigned to the
/// kernel, in programme order. Any other run can leave a rule unchecked,
/// or name the wrong rule on a refusal whose verdict is otherwise the
/// same.
///
/// # Panics
///
/// If `run` reaches past the invariants.
pub fn admission_range<'a>(
    admission: &'a Admission<'_>,
    run: std::ops::Range<usize>,
) -> Admission<'a> {
    admission.range(run)
}

/// The first of `admission`'s invariants a staged change breaks, or none,
/// under an effective delta the execution layer established itself, so
/// every evaluator in one transaction classifies impact from one delta.
/// The candidate state is a view of `pre_state` with the staged lists
/// over it, and nothing is copied.
///
/// The caller owes the true change in the admitted set: the staged admits
/// that were absent and the staged retracts that were present and not
/// re-admitted, exactly as [`effective_delta`](crate::effective_delta)
/// computes it from a complete pre-state. Impact is classified from it
/// and nothing else, so an understated delta can leave a touched
/// obligation unchecked, and an overstated one can evaluate an untouched
/// obligation and reject or error on history the proposal never reached.
pub fn refusal_under_effective_delta(
    asserted: &[ClaimInstance],
    retracted: &[ClaimInstance],
    pre_state: &State,
    admission: &Admission<'_>,
    effective: &EffectiveDelta,
) -> Result<Option<RejectionReason>, EvalError> {
    judge_invariants(
        StateRef::Candidate(&Candidate::new(pre_state, asserted, retracted)),
        pre_state,
        admission,
        effective,
        &mut TraceSink::Off,
    )
}

/// Every failing case of the invariant `name` that
/// [`refusal_under_effective_delta`] refused a change for, on the same
/// arguments and under the same obligation. None for a rule that has no
/// cases to tell apart.
pub fn broken_cases_under_effective_delta(
    name: &InvariantName,
    asserted: &[ClaimInstance],
    retracted: &[ClaimInstance],
    pre_state: &State,
    admission: &Admission<'_>,
    effective: &EffectiveDelta,
) -> Result<Option<BrokenCases>, EvalError> {
    crate::propose::broken_cases(
        name,
        StateRef::Candidate(&Candidate::new(pre_state, asserted, retracted)),
        pre_state,
        admission,
        effective,
    )
}
