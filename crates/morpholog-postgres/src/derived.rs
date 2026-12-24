use crate::as_of::reconstruct_state_at_for_predicates;
use crate::claims::list_claims_for_predicates;
use crate::error::{PgError, classify};
use crate::propose::{LoadFilter, LoadScope, Reads, compute_load_scope, load_state_as_asserted};
use morpholog_core::{
    ClaimInstance, EvalValue, PredicateName, State, ValidatedProgram,
    predicates_referenced_by_derived,
};
use sqlx::{PgPool, Postgres, Transaction};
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
    let state = match keyed_scope(program, predicate, filters) {
        None => State::from_claims(list_claims_for_predicates(pool, &footprint).await?),
        Some(scope) => {
            let mut tx = pool.begin().await.map_err(classify)?;
            let state = load_state_as_asserted(&mut tx, &scope).await?;
            tx.commit().await.map_err(classify)?;
            state
        }
    };
    Ok(program.enumerate_derived_where(predicate, &state, filters)?)
}

/// What a read of `predicate` under `filters` loads, where a filter keys it.
fn keyed_scope(
    program: &ValidatedProgram<'_>,
    predicate: &str,
    filters: &[(usize, EvalValue)],
) -> Option<LoadScope> {
    let (act, transition) = program.derived_read(predicate, filters)?;
    let definitions = &program.as_program().definitions;
    Some(compute_load_scope(
        &act,
        &transition,
        &[],
        definitions,
        Reads::BODY,
    ))
}

/// A derived read an act may ask for, to be worked out inside its own
/// transaction (#1057). Every claim it loads is found by a key: a predicate
/// read whole there would conflict with every writer of it.
pub(crate) struct KeyedRead {
    predicate: String,
    filters: Vec<(usize, EvalValue)>,
    scope: LoadScope,
}

/// Why a derived read cannot be asked of an act.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "#1057 is a prototype"))]
pub(crate) enum NotKeyed {
    NotDerived,
    NoSuchField(usize),
    ReadsWhole(Vec<PredicateName>),
}

impl KeyedRead {
    /// Settled before any transaction opens.
    #[cfg_attr(not(test), expect(dead_code, reason = "#1057 is a prototype"))]
    pub(crate) fn of(
        program: &ValidatedProgram<'_>,
        predicate: &str,
        filters: Vec<(usize, EvalValue)>,
    ) -> Result<Self, NotKeyed> {
        let p = program.as_program();
        let derived = p.derived_claim(predicate).ok_or(NotKeyed::NotDerived)?;
        let fields = derived.keys.len() + derived.values.len();
        if let Some((position, _)) = filters.iter().find(|(position, _)| *position >= fields) {
            return Err(NotKeyed::NoSuchField(*position));
        }
        let Some(scope) = keyed_scope(program, predicate, &filters) else {
            let read = predicates_referenced_by_derived(derived, &p.definitions);
            return Err(NotKeyed::ReadsWhole(read.into_iter().collect()));
        };
        let whole: Vec<PredicateName> = scope
            .filters
            .iter()
            .filter(|(_, filter)| matches!(filter, LoadFilter::Whole))
            .map(|(predicate, _)| predicate.clone())
            .collect();
        if !whole.is_empty() {
            return Err(NotKeyed::ReadsWhole(whole));
        }
        Ok(Self {
            predicate: predicate.to_string(),
            filters,
            scope,
        })
    }

    /// The rows over what `tx` sees: its snapshot and its own writes.
    pub(crate) async fn rows(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        program: &ValidatedProgram<'_>,
    ) -> Result<Vec<ClaimInstance>, PgError> {
        let state = load_state_as_asserted(tx, &self.scope).await?;
        Ok(program
            .enumerate_derived_where(&self.predicate, &state, &self.filters)?
            .unwrap_or_default())
    }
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
/// Enumerate a derived claim's extension against the state that
/// existed immediately after `transition_id` committed.
///
/// [`list_derived`] over historical state: the audit log is replayed up to
/// `transition_id`, keeping only the footprint's predicates. Output is
/// byte-identical to what [`list_derived`] returned at that moment. An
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
