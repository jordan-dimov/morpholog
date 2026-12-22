use crate::error::{PgError, classify, classify_checked_query};
use crate::propose::{Reads, compute_load_scope};
use crate::sql_quote::quote_literal;
use crate::txn::{TxIsolation, begin_isolated_tx};
use morpholog_core::{
    ClaimInstance, PredicateArgKind, PredicateName, PreparedProgram, State, TransformationName,
};
use sqlx::PgPool;
use std::fmt::Write as _;
use uuid::Uuid;

/// A claim as a read reports it: the claim, and the transition whose
/// commit made it present. Admitting a claim already present leaves it
/// alone; a retraction ends it, and a later admission starts another.
///
/// At the head this is the `claims` table's own column, which no audit
/// leaf covers. Read as of a transition, it is taken from the audit
/// replay instead.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClaimRead {
    #[serde(flatten)]
    pub claim: ClaimInstance,
    pub asserted_in: Uuid,
}

pub(crate) fn claims_of(reads: Vec<ClaimRead>) -> Vec<ClaimInstance> {
    reads.into_iter().map(|read| read.claim).collect()
}

/// Return every currently-admitted claim from `morpholog.claims`.
///
/// Ordered by `(asserted_at, predicate_name, arguments::text)`: admission
/// order with a stable tie-break, so the result is deterministic.
///
/// Reads the whole table; meant for tests, demos and small states.
pub async fn list_claims(pool: &PgPool) -> Result<Vec<ClaimInstance>, PgError> {
    read_claims(pool).await.map(claims_of)
}

/// [`list_claims`] with each claim's [`ClaimRead::asserted_in`].
pub async fn read_claims(pool: &PgPool) -> Result<Vec<ClaimRead>, PgError> {
    let rows = sqlx::query!(
        "SELECT predicate_name, arguments, asserted_in
         FROM morpholog.claims
         ORDER BY asserted_at, predicate_name, arguments::text",
    )
    .fetch_all(pool)
    .await
    .map_err(classify_checked_query)?;
    decode_claim_reads(
        rows.into_iter()
            .map(|r| (r.predicate_name, r.arguments, r.asserted_in))
            .collect(),
    )
}

/// Current claims of one predicate that share a shape: the kind at each
/// position, a quantity with its unit, and how many claims have it.
#[derive(Debug)]
pub struct StoredShape {
    pub predicate: PredicateName,
    pub kinds: Vec<PredicateArgKind>,
    pub claims: i64,
}

/// Every distinct shape among the current claims. The grouping runs in
/// SQL: one scan of the claims table, one row back per shape.
pub async fn stored_claim_shapes(pool: &PgPool) -> Result<Vec<StoredShape>, PgError> {
    // Non-null overrides: `predicate_name` is a NOT NULL column, the shape
    // is coalesced, and `count(*)` is never null.
    let rows = sqlx::query!(
        r#"SELECT predicate_name AS "predicate!", shape AS "shape!", count(*) AS "claims!"
           FROM (
               SELECT c.predicate_name,
                      coalesce(
                          (SELECT jsonb_agg(
                                      jsonb_build_array(a.e ->> 'type', a.e -> 'value' ->> 'unit')
                                      ORDER BY a.i)
                           FROM jsonb_array_elements(c.arguments) WITH ORDINALITY AS a(e, i)),
                          '[]'::jsonb) AS shape
               FROM morpholog.claims c
           ) s
           GROUP BY predicate_name, shape
           ORDER BY predicate_name, shape"#,
    )
    .fetch_all(pool)
    .await
    .map_err(classify_checked_query)?;
    rows.into_iter()
        .map(|r| {
            let positions: Vec<(Option<String>, Option<String>)> = serde_json::from_value(r.shape)?;
            let kinds = positions
                .into_iter()
                .map(|(tag, unit)| stored_kind(&r.predicate, tag.as_deref(), unit))
                .collect::<Result<_, _>>()?;
            Ok(StoredShape {
                predicate: PredicateName::from(r.predicate),
                kinds,
                claims: r.claims,
            })
        })
        .collect()
}

/// The declarable kind a stored value's tag stands for.
pub(crate) fn stored_kind(
    predicate: &str,
    tag: Option<&str>,
    unit: Option<String>,
) -> Result<PredicateArgKind, PgError> {
    Ok(match (tag, unit) {
        (Some("subject"), _) => PredicateArgKind::Subject,
        (Some("decimal"), _) => PredicateArgKind::Decimal,
        (Some("date"), _) => PredicateArgKind::Date,
        (Some("timestamp"), _) => PredicateArgKind::Timestamp,
        (Some("duration"), _) => PredicateArgKind::Duration,
        (Some("bool"), _) => PredicateArgKind::Bool,
        (Some("collection"), _) => PredicateArgKind::Collection,
        (Some("quantity"), Some(unit)) => PredicateArgKind::Quantity(unit.into()),
        (tag, _) => {
            return Err(PgError::InvalidState(format!(
                "a stored `{predicate}` claim holds a value tagged {tag:?}, which is no stored kind"
            )));
        }
    })
}

/// Decode `(predicate_name, arguments)` rows into `ClaimInstance`s.
pub(crate) fn decode_claim_rows(
    rows: Vec<(String, serde_json::Value)>,
) -> Result<Vec<ClaimInstance>, PgError> {
    rows.into_iter()
        .map(|(predicate, args_json)| {
            Ok(ClaimInstance {
                predicate: PredicateName::from(predicate),
                args: serde_json::from_value(args_json)?,
            })
        })
        .collect()
}

fn decode_claim_reads(
    rows: Vec<(String, serde_json::Value, Uuid)>,
) -> Result<Vec<ClaimRead>, PgError> {
    rows.into_iter()
        .map(|(predicate, args_json, asserted_in)| {
            Ok(ClaimRead {
                claim: ClaimInstance {
                    predicate: PredicateName::from(predicate),
                    args: serde_json::from_value(args_json)?,
                },
                asserted_in,
            })
        })
        .collect()
}

/// Return every currently-admitted claim whose `predicate_name` is in
/// `predicates`. Empty `predicates` returns `Ok(vec![])` without a query:
/// an empty footprint is meaningful, not an error.
///
/// Order matches [`list_claims`].
pub async fn list_claims_for_predicates(
    pool: &PgPool,
    predicates: &[String],
) -> Result<Vec<ClaimInstance>, PgError> {
    read_claims_for_predicates(pool, predicates)
        .await
        .map(claims_of)
}

/// [`list_claims_for_predicates`] with each claim's
/// [`ClaimRead::asserted_in`].
pub async fn read_claims_for_predicates(
    pool: &PgPool,
    predicates: &[String],
) -> Result<Vec<ClaimRead>, PgError> {
    claim_reads_in(pool, predicates).await
}

async fn claim_reads_in<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    predicates: &[String],
) -> Result<Vec<ClaimRead>, PgError> {
    if predicates.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query!(
        "SELECT predicate_name, arguments, asserted_in
         FROM morpholog.claims
         WHERE predicate_name = ANY($1)
         ORDER BY asserted_at, predicate_name, arguments::text",
        predicates,
    )
    .fetch_all(executor)
    .await
    .map_err(classify_checked_query)?;
    decode_claim_reads(
        rows.into_iter()
            .map(|r| (r.predicate_name, r.arguments, r.asserted_in))
            .collect(),
    )
}

/// One argument-level equality test: which position to compare, the
/// value to compare against, and whether the comparison is numeric.
///
/// One record per filter, not parallel slices, so the parts cannot arrive
/// at different lengths and silently drop conditions.
#[derive(Debug, Clone)]
pub struct ClaimFilter {
    pub position: i32,
    pub value: serde_json::Value,
    pub numeric: bool,
}

/// Claims of one predicate whose arguments match every filter, filtered in
/// the database.
///
/// Each filter is asked twice, of the stored argument and of its key, and
/// the two agree. Where `provision indexes` made an index on the field, the
/// key finds the rows. Where there is none, the plain comparison goes
/// first and the key costs nothing.
///
/// A row whose arity disagrees with the declaration is returned whatever
/// the filters say, so the decoder refuses the skew as a hard error. That
/// is asked apart, of every row of the predicate: no index answers it.
///
/// `numeric` marks filters that compare as numbers rather than as JSON.
/// Decimals are stored as strings, so `13.5` and `13.50` differ as JSON;
/// a JSON comparison would miss a row that exists.
///
/// Order matches [`list_claims`].
pub async fn list_claims_where(
    pool: &PgPool,
    predicate: &str,
    filters: &[ClaimFilter],
    declared_arity: i32,
) -> Result<Vec<ClaimInstance>, PgError> {
    read_claims_where(pool, predicate, filters, declared_arity)
        .await
        .map(claims_of)
}

/// [`list_claims_where`] with each claim's [`ClaimRead::asserted_in`].
pub async fn read_claims_where(
    pool: &PgPool,
    predicate: &str,
    filters: &[ClaimFilter],
    declared_arity: i32,
) -> Result<Vec<ClaimRead>, PgError> {
    let sql = claims_where_sql(predicate, filters, declared_arity)?;
    // Safe: the predicate is quoted, the positions and the arity are
    // integers, and each value is bound.
    let mut query =
        sqlx::query_as::<_, (String, serde_json::Value, Uuid)>(sqlx::AssertSqlSafe(sql));
    for filter in filters {
        query = query.bind(&filter.value);
    }
    decode_claim_reads(query.fetch_all(pool).await.map_err(classify)?)
}

/// The predicate and the positions are written out, not bound: an index
/// is used only where the planner reads its own expression in the query.
pub(crate) fn claims_where_sql(
    predicate: &str,
    filters: &[ClaimFilter],
    declared_arity: i32,
) -> Result<String, PgError> {
    let of_predicate = format!(
        "SELECT predicate_name, arguments, asserted_in, asserted_at
           FROM morpholog.claims
          WHERE predicate_name = {}",
        quote_literal(predicate)
    );
    let mut matching = String::new();
    for (i, filter) in filters.iter().enumerate() {
        let value = format!("${}::jsonb", i + 1);
        let position = usize::try_from(filter.position).map_err(|_| {
            PgError::InvalidState(format!("no argument has position {}", filter.position))
        })?;
        let plain = if filter.numeric {
            format!(
                "CASE WHEN arguments -> {position} ->> 'type' = 'decimal'
                      THEN (arguments -> {position} ->> 'value')::numeric
                           = ({value} ->> 'value')::numeric
                      ELSE false END"
            )
        } else {
            format!("arguments -> {position} = {value}")
        };
        let _ = write!(
            matching,
            "\n            AND {plain}\n            AND {} = morpholog.claim_digest(morpholog.value_key_v1({value}))",
            crate::compiled::seek_expression("", position),
        );
    }
    Ok(format!(
        "SELECT predicate_name, arguments, asserted_in
           FROM ({of_predicate}
            AND jsonb_array_length(arguments) = {declared_arity}{matching}
         UNION ALL
         {of_predicate}
            AND jsonb_array_length(arguments) <> {declared_arity}) AS found
          ORDER BY asserted_at, predicate_name, arguments::text"
    ))
}

/// Load the current pre-state a transformation would see, and the
/// decision time an explanation of it uses: the read-only counterpart of
/// the load inside [`crate::propose_against_pg`]. Only the predicates the
/// body reads and the invariants reference are fetched; nothing else can
/// affect the verdict.
///
/// One read-only REPEATABLE READ transaction, not a SERIALIZABLE one:
/// `explain` shows what would happen and commits nothing. The decision
/// time is that transaction's start, as a proposal uses its own. It is an
/// input to the explanation, not a promise about a later proposal, which
/// starts its own transaction and may decide differently.
///
/// The transformation is `prepared`'s own, by name, so the scope always
/// comes from the same programme's rules. `Ok(None)` when no
/// transformation has that name.
pub async fn load_explanation_state(
    pool: &PgPool,
    prepared: &PreparedProgram,
    name: &TransformationName,
) -> Result<Option<(State, jiff::Timestamp)>, PgError> {
    let Some(scope) = explanation_scope(prepared, name) else {
        return Ok(None);
    };
    let mut tx = begin_isolated_tx(pool, TxIsolation::RepeatableReadReadOnly).await?;
    let decided_at = sqlx::query_scalar!(r#"SELECT transaction_timestamp() AS "decided_at!""#)
        .fetch_one(&mut *tx)
        .await
        .map_err(classify_checked_query)?;
    crate::fit::require_program_fits(&mut *tx, prepared).await?;
    let claims = claims_of(claim_reads_in(&mut *tx, &scope).await?);
    tx.rollback().await.map_err(crate::error::classify)?;
    Ok(Some((State::from_claims(claims), decided_at.into())))
}

/// The predicates an explanation of `name` reads. A diagnostic read: the
/// explanation runs the interpreter, so the invariants' predicates are
/// loaded whatever the programme's plan.
fn explanation_scope(prepared: &PreparedProgram, name: &TransformationName) -> Option<Vec<String>> {
    let transformation = prepared.transformation(name)?;
    let program = prepared.program();
    Some(
        compute_load_scope(
            transformation,
            None,
            &program.invariants,
            &program.definitions,
            Reads::BodyAndInvariants,
        )
        .predicates()
        .into_iter()
        .map(|p| p.to_string())
        .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::stored_kind;
    use morpholog_core::{EvalValue, PredicateArgKind};

    /// Every value the codec can store reads back as the kind that
    /// declares it, through the same JSON the shape query reads.
    #[test]
    fn every_stored_value_reads_back_as_its_declared_kind() {
        let values = [
            EvalValue::Subject("s".into()),
            EvalValue::Decimal(rust_decimal::Decimal::ONE),
            EvalValue::Date(jiff::civil::date(2026, 10, 12)),
            EvalValue::Timestamp(jiff::Timestamp::UNIX_EPOCH),
            EvalValue::Duration(jiff::SignedDuration::from_hours(6)),
            EvalValue::Bool(true),
            EvalValue::Collection(vec![]),
            EvalValue::Quantity {
                amount: rust_decimal::Decimal::ONE,
                unit: "USD".into(),
            },
        ];
        for value in values {
            let expected = match &value {
                EvalValue::Subject(_) => PredicateArgKind::Subject,
                EvalValue::Decimal(_) => PredicateArgKind::Decimal,
                EvalValue::Date(_) => PredicateArgKind::Date,
                EvalValue::Timestamp(_) => PredicateArgKind::Timestamp,
                EvalValue::Duration(_) => PredicateArgKind::Duration,
                EvalValue::Bool(_) => PredicateArgKind::Bool,
                EvalValue::Collection(_) => PredicateArgKind::Collection,
                EvalValue::Quantity { unit, .. } => PredicateArgKind::Quantity(unit.clone()),
                EvalValue::CalendarSpan(_) | EvalValue::Fraction(_) => {
                    unreachable!("never stored")
                }
            };
            let json = serde_json::to_value(&value).unwrap();
            let tag = json["type"].as_str();
            let unit = json["value"]["unit"].as_str().map(str::to_string);
            assert_eq!(stored_kind("P", tag, unit).unwrap(), expected, "{json}");
        }
    }
}
