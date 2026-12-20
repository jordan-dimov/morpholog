//! Whether a programme reads the stored claims as they were written. The
//! database keeps the fields of each predicate and the programmes checked
//! against them, compares, and refuses a commit by any other; this states
//! a programme's declarations to it and puts its answer into words.

use crate::claims::{StoredShape, stored_kind};
use crate::error::{PgError, classify, classify_checked_query};
use crate::txn::{TxIsolation, begin_isolated_tx};
use morpholog_core::{PredicateArgKind, PredicateDecl, PredicateName, PreparedProgram, Program};
use serde::Deserialize;
use sqlx::{PgExecutor, PgPool};
use std::collections::BTreeMap;

/// One way a programme does not fit the claims a database holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misfit {
    /// The predicate it concerns; none for the programme as a whole.
    pub predicate: Option<PredicateName>,
    pub kind: MisfitKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MisfitKind {
    /// Stored claims have another number of fields.
    FieldCount,
    /// Stored claims hold another kind in a field.
    FieldKind,
    /// A field's name belongs to another position of the stored claims.
    FieldMoved,
    /// Nothing says what the fields of the stored claims are.
    FieldsUnknown,
    /// Another programme has since given one of its predicates other fields.
    Retired,
    /// Named as in force here, but it never committed here.
    NeverCommitted,
}

impl std::fmt::Display for Misfit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// What the comparison in the database answers.
#[derive(Deserialize)]
#[serde(tag = "problem", rename_all = "snake_case")]
enum Problem {
    StoredShape {
        predicate: String,
        kinds: Vec<(Option<String>, Option<String>)>,
        claims: i64,
    },
    FieldMoved {
        predicate: String,
        field: String,
        from: usize,
        to: usize,
    },
    FieldsUnknown {
        predicate: Option<String>,
        in_force: Option<String>,
        #[serde(default)]
        admitted_by: Vec<Option<String>>,
    },
    Retired {
        by: String,
    },
    NeverCommitted,
}

/// How an operator names the fields of claims nobody has named.
#[derive(Debug, Clone, Copy)]
pub enum Baseline<'a> {
    /// The programme committed here, so its declarations are evidence.
    Recorded,
    /// Nothing here proves it: an operator says so, for this reason.
    Declared(&'a str),
}

/// Have the database check `prepared` against its claims and record it, so
/// its proposals are accepted from here on.
pub(crate) async fn fit_program(pool: &PgPool, prepared: &PreparedProgram) -> Result<(), PgError> {
    settle(pool, prepared, None).await
}

/// Refuse a programme that does not fit, recording nothing: what a
/// long-lived runtime and an explanation ask.
pub async fn require_program_fits(
    db: impl PgExecutor<'_>,
    prepared: &PreparedProgram,
) -> Result<(), PgError> {
    let found = program_misfits(db, prepared).await?;
    if found.is_empty() {
        Ok(())
    } else {
        Err(refusal(prepared, found))
    }
}

/// Every way `prepared` does not fit the claims, recording nothing.
pub async fn program_misfits(
    db: impl PgExecutor<'_>,
    prepared: &PreparedProgram,
) -> Result<Vec<Misfit>, PgError> {
    let answer = sqlx::query_scalar!(
        r#"SELECT morpholog.program_misfits($1, $2) AS "problems!""#,
        prepared.model_hash(),
        declares(prepared.program()),
    )
    .fetch_one(db)
    .await
    .map_err(classify_checked_query)?;
    misfits_of(prepared.program(), answer)
}

/// Let `prepared` say what the fields of the stored claims are. The
/// owner's act: a writer cannot reach it. Every claim is still checked
/// against what it declares, and a misfit is refused.
///
/// Returns the predicates whose claims other programmes admitted, with the
/// hashes recorded for them, `None` where there is none: what the fields
/// meant to those is not known.
pub async fn establish_baseline(
    pool: &PgPool,
    prepared: &PreparedProgram,
    baseline: Baseline<'_>,
) -> Result<BTreeMap<String, Vec<Option<String>>>, PgError> {
    settle(pool, prepared, Some(baseline)).await?;
    let unproven = sqlx::query_scalar!(
        "SELECT unproven FROM morpholog.program_fit WHERE model_hash = $1",
        prepared.model_hash(),
    )
    .fetch_one(pool)
    .await
    .map_err(classify_checked_query)?;
    Ok(unproven.map_or(Ok(BTreeMap::new()), serde_json::from_value)?)
}

/// How many times a check lost to a concurrent one is run again. Programmes
/// are checked once each, so a race is over in a round or two.
const ATTEMPTS: u32 = 10;

async fn settle(
    pool: &PgPool,
    prepared: &PreparedProgram,
    baseline: Option<Baseline<'_>>,
) -> Result<(), PgError> {
    let mut attempt = 1;
    let answer = loop {
        match settle_once(pool, prepared, baseline).await {
            Err(PgError::SerializationFailure | PgError::DeadlockDetected)
                if attempt < ATTEMPTS =>
            {
                attempt += 1;
            }
            answer => break answer?,
        }
    };
    let found = misfits_of(prepared.program(), answer)?;
    if found.is_empty() {
        Ok(())
    } else {
        Err(refusal(prepared, found))
    }
}

/// One comparison, recorded if it fits, in a transaction of its own.
async fn settle_once(
    pool: &PgPool,
    prepared: &PreparedProgram,
    baseline: Option<Baseline<'_>>,
) -> Result<serde_json::Value, PgError> {
    let hash = prepared.model_hash();
    let declares = declares(prepared.program());
    let mut tx = begin_isolated_tx(pool, TxIsolation::Serializable).await?;
    // `problems!`: the comparison returns an array, empty for a fit.
    let answer = match baseline {
        None => sqlx::query_scalar!(
            r#"SELECT morpholog.fit_program($1, $2) AS "problems!""#,
            hash,
            declares,
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(classify_checked_query)?,
        Some(baseline) => {
            let reason = match baseline {
                Baseline::Recorded => None,
                Baseline::Declared(reason) => Some(reason),
            };
            sqlx::query_scalar!(
                r#"SELECT morpholog.settle_program_fit($1, $2, true, true, $3) AS "problems!""#,
                hash,
                declares,
                reason,
            )
            .fetch_one(&mut *tx)
            .await
            .map_err(classify_checked_query)?
        }
    };
    tx.commit().await.map_err(classify)?;
    Ok(answer)
}

fn refusal(prepared: &PreparedProgram, misfits: Vec<Misfit>) -> PgError {
    PgError::ProgramDoesNotFit {
        program: prepared.program().name.to_string(),
        misfits,
    }
}

/// The predicates whose claims a programme stores or reads, with their
/// fields. A derived claim is computed and never stored, so its fields
/// are free to change.
pub(crate) fn declares(program: &Program) -> serde_json::Value {
    program
        .predicates
        .iter()
        .filter(|d| program.derived_claim(d.name.as_str()).is_none())
        .map(|d| {
            let fields: serde_json::Value = d
                .args
                .iter()
                .map(|a| {
                    serde_json::json!({ "name": a.name.to_string(), "kind": stored_tag(&a.kind) })
                })
                .collect();
            (d.name.to_string(), fields)
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// The tag, and the unit, a stored value of `kind` carries: the inverse of
/// [`stored_kind`]. `any` is no stored tag; it stands for all of them.
fn stored_tag(kind: &PredicateArgKind) -> (&'static str, Option<String>) {
    match kind {
        PredicateArgKind::Subject => ("subject", None),
        PredicateArgKind::Decimal => ("decimal", None),
        PredicateArgKind::Date => ("date", None),
        PredicateArgKind::Timestamp => ("timestamp", None),
        PredicateArgKind::Duration => ("duration", None),
        PredicateArgKind::Bool => ("bool", None),
        PredicateArgKind::Collection => ("collection", None),
        PredicateArgKind::Quantity(unit) => ("quantity", Some(unit.to_string())),
        // Undeclarable, so no field has it.
        PredicateArgKind::CalendarSpan => ("calendar_span", None),
        PredicateArgKind::Any => ("any", None),
    }
}

/// The database's answer in words, in the order the programme declares its
/// predicates.
fn misfits_of(program: &Program, answer: serde_json::Value) -> Result<Vec<Misfit>, PgError> {
    let problems: Vec<Problem> = serde_json::from_value(answer)?;
    let position = |name: &str| {
        program
            .predicates
            .iter()
            .position(|d| d.name.as_str() == name)
    };
    let mut shapes = Vec::new();
    let mut found: Vec<(Option<usize>, Misfit)> = Vec::new();
    for problem in problems {
        let (predicate, kind, message) = match problem {
            Problem::StoredShape {
                predicate,
                kinds,
                claims,
            } => {
                let kinds = kinds
                    .into_iter()
                    .map(|(tag, unit)| stored_kind(&predicate, tag.as_deref(), unit))
                    .collect::<Result<_, _>>()?;
                shapes.push(StoredShape {
                    predicate: predicate.into(),
                    kinds,
                    claims,
                });
                continue;
            }
            Problem::FieldMoved {
                predicate,
                field,
                from,
                to,
            } => {
                let message = format!(
                    "field `{field}` of predicate `{predicate}` is declared at position {}, but \
                     the stored claims hold it at position {}; its rules would read one field as \
                     another",
                    to + 1,
                    from + 1,
                );
                (Some(predicate), MisfitKind::FieldMoved, message)
            }
            Problem::FieldsUnknown {
                predicate: None,
                in_force,
                ..
            } => {
                let hash = in_force.unwrap_or_default();
                (
                    None,
                    MisfitKind::FieldsUnknown,
                    format!(
                        "the rules in force here before this database was upgraded ({hash}) have \
                         not said what the fields of the stored claims are; run `morpholog \
                         provision baseline <those rules>` first, or run them once",
                    ),
                )
            }
            Problem::FieldsUnknown {
                predicate: Some(predicate),
                admitted_by,
                ..
            } => {
                let by: Vec<&str> = admitted_by.iter().flatten().map(String::as_str).collect();
                let by = if by.is_empty() {
                    "by rules the record does not name".to_string()
                } else {
                    format!("under {}", by.join(", "))
                };
                let message = format!(
                    "nothing says what the fields of the stored `{predicate}` claims are; they \
                     were admitted {by}. Run `morpholog provision baseline <the rules in force>`",
                );
                (Some(predicate), MisfitKind::FieldsUnknown, message)
            }
            Problem::Retired { by } => (
                None,
                MisfitKind::Retired,
                format!(
                    "another programme ({by}) has since given one of its predicates other \
                     fields, which retired it; to go back to these rules, run `morpholog \
                     provision baseline` with them",
                ),
            ),
            Problem::NeverCommitted => (
                None,
                MisfitKind::NeverCommitted,
                "these rules never committed here, so they are no evidence of what the stored \
                 claims' fields are; name the rules that did, or say why these are right with \
                 `--declare <reason>`"
                    .to_string(),
            ),
        };
        found.push((
            predicate.as_deref().and_then(position),
            Misfit {
                predicate: predicate.map(Into::into),
                kind,
                message,
            },
        ));
    }
    found.extend(
        shape_misfits(program, &shapes)
            .into_iter()
            .map(|m| (m.predicate.as_ref().and_then(|p| position(p.as_str())), m)),
    );
    found.sort_by_key(|(at, _)| *at);
    Ok(found.into_iter().map(|(_, m)| m).collect())
}

/// Where `shapes` differ from what the programme declares, in its order: a
/// different number of fields, or a field holding another kind. The kind
/// rule is the one admission applies, [`PredicateArgKind::holds`]. A
/// stored predicate the programme does not declare is no misfit: it may
/// belong to another programme.
pub fn shape_misfits(program: &Program, shapes: &[StoredShape]) -> Vec<Misfit> {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum Found {
        Arity(usize),
        Kind(usize, PredicateArgKind),
    }
    // Keyed by the declaration's position, so misfits follow the source.
    let mut counted: BTreeMap<(usize, Found), i64> = BTreeMap::new();
    for shape in shapes {
        let Some(d) = program
            .predicates
            .iter()
            .position(|d| d.name == shape.predicate)
        else {
            continue;
        };
        let decl = &program.predicates[d];
        if decl.args.len() != shape.kinds.len() {
            *counted
                .entry((d, Found::Arity(shape.kinds.len())))
                .or_default() += shape.claims;
            continue;
        }
        for (i, (arg, stored)) in decl.args.iter().zip(&shape.kinds).enumerate() {
            if !arg.kind.holds(stored) {
                *counted
                    .entry((d, Found::Kind(i, stored.clone())))
                    .or_default() += shape.claims;
            }
        }
    }
    counted
        .into_iter()
        .map(|((d, found), claims)| {
            let decl = &program.predicates[d];
            let name = &decl.name;
            let (kind, message) = match found {
                Found::Arity(stored) => (
                    MisfitKind::FieldCount,
                    format!(
                        "predicate `{name}` declares {} ({}), but {} {stored}; no pattern in \
                         this programme can match them",
                        plural(decl.args.len(), "field", "fields"),
                        declared_fields(decl),
                        plural(claims, "stored claim has", "stored claims have"),
                    ),
                ),
                Found::Kind(i, stored) => (
                    MisfitKind::FieldKind,
                    format!(
                        "field `{}` of predicate `{name}` is declared {}, but {} {stored} there",
                        decl.args[i].name,
                        decl.args[i].kind,
                        plural(claims, "stored claim holds", "stored claims hold"),
                    ),
                ),
            };
            Misfit {
                predicate: Some(name.clone()),
                kind,
                message,
            }
        })
        .collect()
}

/// A predicate's fields as its declaration spells them.
pub fn declared_fields(decl: &PredicateDecl) -> String {
    decl.args
        .iter()
        .map(|a| format!("{}: {}", a.name, a.kind))
        .collect::<Vec<_>>()
        .join(", ")
}

fn plural(n: impl std::fmt::Display, one: &str, many: &str) -> String {
    let n = n.to_string();
    if n == "1" {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}
