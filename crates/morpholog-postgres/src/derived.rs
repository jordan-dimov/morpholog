use crate::as_of::reconstruct_state_at_for_predicates;
use crate::claims::list_claims_for_predicates;
use crate::compiled::keys::UniqueKeys;
use crate::error::{PgError, classify};
use crate::propose::{Reads, load_scope, load_state_as_asserted};
use morpholog_core::{
    ClaimInstance, EvalValue, State, ValidatedProgram, predicates_referenced_by_derived,
};
use sqlx::PgPool;
use uuid::Uuid;
/// Enumerate a derived claim's extension against the current durable state.
///
/// Loads only the claims of predicates the body references (see
/// [`morpholog_core::predicates_referenced_by_derived`]) and enumerates
/// the derived claim over them. `Ok(None)` when nothing derives
/// `predicate`. Returns one [`ClaimInstance`] per
/// distinct key binding, with each computed value appended to the keys.
/// `filters` keeps some of them, as
/// [`ValidatedProgram::enumerate_derived_where`] does.
///
/// Read-only, and recomputed from scratch on every call.
///
/// The scoped load is safe because the footprint analysis matches
/// exhaustively: a new predicate-reading variant fails to compile until
/// it is handled.
///
/// Errors:
/// - [`PgError::Database`] / [`PgError::Encoding`] from the claims read.
/// - [`PgError::Kernel`] if the kernel rejects the derived claim's body
///   (a type mismatch, an unbound variable): an authoring error, not a
///   data condition.
///
/// Output is sorted by the `(keys ++ computed values)` tuple, so it is
/// deterministic for a given state.
pub async fn list_derived(
    pool: &PgPool,
    program: &ValidatedProgram<'_>,
    predicate: &str,
    filters: &[(usize, EvalValue)],
) -> Result<Option<Vec<ClaimInstance>>, PgError> {
    let Some(footprint) = derived_footprint(program, predicate) else {
        return Ok(None);
    };
    let state = match program.derived_read(predicate, filters) {
        None => State::from_claims(list_claims_for_predicates(pool, &footprint).await?),
        Some((act, transition)) => {
            let keys = UniqueKeys::of(program.as_program());
            // A read checks no invariant, so it needs none of their plans.
            let (program, impact) = (program.as_program(), &[]);
            let scope = load_scope(program, impact, &keys, &act, &transition, Reads::BODY);
            let mut tx = pool.begin().await.map_err(classify)?;
            let state = load_state_as_asserted(&mut tx, &scope).await?;
            tx.commit().await.map_err(classify)?;
            state
        }
    };
    Ok(program.enumerate_derived_where(predicate, &state, filters)?)
}

/// The predicates the derived claim computing `predicate` reads, or
/// `None` when nothing derives it.
fn derived_footprint(program: &ValidatedProgram<'_>, predicate: &str) -> Option<Vec<String>> {
    let p = program.as_program();
    let derived = p.derived_claim(predicate)?;
    Some(
        predicates_referenced_by_derived(derived, &p.definitions)
            .into_iter()
            .map(|p| p.to_string())
            .collect(),
    )
}
/// Enumerate a derived claim's extension against the state the audit log
/// builds up to and including `transition_id`.
///
/// [`list_derived`] over historical state: the audit log is replayed up to
/// `transition_id`, keeping only the footprint's predicates. Output is
/// byte-identical to what [`list_derived`] returns over that state. An
/// unknown id is [`PgError::TransitionNotFound`], never current state.
pub async fn list_derived_at(
    pool: &PgPool,
    program: &ValidatedProgram<'_>,
    predicate: &str,
    transition_id: Uuid,
    filters: &[(usize, EvalValue)],
) -> Result<Option<Vec<ClaimInstance>>, PgError> {
    let Some(footprint) = derived_footprint(program, predicate) else {
        // The coordinate is checked whatever the name, so an unknown id is
        // `TransitionNotFound` even for a name nothing derives.
        reconstruct_state_at_for_predicates(pool, transition_id, &[]).await?;
        return Ok(None);
    };
    let state = reconstruct_state_at_for_predicates(pool, transition_id, &footprint).await?;
    Ok(program.enumerate_derived_where(predicate, &state, filters)?)
}
