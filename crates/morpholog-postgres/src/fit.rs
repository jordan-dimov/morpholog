//! Whether a programme reads the stored claims as they were written. The
//! database keeps the fields of each predicate and the programmes checked
//! against them, compares, and refuses a commit by any other; this states
//! a programme's declarations to it and puts its answer into words.

use crate::claims::{StoredShape, stored_kind};
use crate::error::{PgError, classify, classify_checked_query};
use crate::txn::{TxIsolation, begin_isolated_tx};
use morpholog_core::{
    ArgDecl, PredicateArgKind, PredicateDecl, PredicateName, PreparedProgram, Program,
};
use serde::Deserialize;
use sqlx::{PgExecutor, PgPool, Postgres, Transaction};
use std::collections::{BTreeMap, BTreeSet};

/// One way a programme does not fit the claims a database holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misfit {
    pub predicate: PredicateName,
    pub kind: MisfitKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MisfitKind {
    /// Another number of fields.
    FieldCount,
    /// A field of another kind or unit.
    FieldKind,
    /// A field of another name: renamed, or exchanged with another, and
    /// nothing here can tell which.
    FieldName,
    /// Nothing says what the fields of the stored claims are. One misfit
    /// speaks for every such predicate and carries the first of them.
    FieldsUnknown,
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
    OtherFields {
        predicate: String,
        known: Vec<Field>,
    },
    FieldsUnknown {
        predicate: String,
        admitted_by: Vec<Option<String>>,
    },
}

/// A field as the database keeps it.
#[derive(Deserialize)]
struct Field {
    name: String,
    kind: (Option<String>, Option<String>),
}

/// Have the database check `prepared` against its claims and record it, as
/// part of the proposal `tx` carries: a proposal that is refused records
/// nothing.
pub(crate) async fn fit_program(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedProgram,
) -> Result<(), PgError> {
    // `problems!`: the comparison returns an array, empty for a fit.
    let answer = sqlx::query_scalar!(
        r#"SELECT morpholog.fit_program($1, $2) AS "problems!""#,
        prepared.model_hash(),
        declares(prepared.program()),
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(classify_checked_query)?;
    none_of(prepared.program(), misfits_of(prepared.program(), answer)?)
}

/// Refuse a programme that does not fit, recording nothing: what a
/// long-lived runtime and an explanation ask.
pub async fn require_program_fits(
    db: impl PgExecutor<'_>,
    prepared: &PreparedProgram,
) -> Result<(), PgError> {
    none_of(prepared.program(), program_misfits(db, prepared).await?)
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

/// Make what `programs` declare the known fields of their predicates. The
/// owner's act: a writer cannot reach it. They are taken together, so they
/// must agree on what they share, and either all of it is recorded or none.
///
/// `reason` is needed where claims exist that nothing proves were written
/// this way. A claim that holds other kinds is refused all the same.
/// Returns what was taken on that word alone: the hashes that admitted
/// such claims and were not among `programs`, `None` for claims whose
/// rules the record does not name.
pub async fn declare_fields(
    pool: &PgPool,
    programs: &[PreparedProgram],
    reason: Option<&str>,
) -> Result<Vec<Option<String>>, PgError> {
    let mut together = Program::default();
    for prepared in programs {
        for decl in stored(prepared.program()) {
            let Some(known) = together.predicates.iter().find(|d| d.name == decl.name) else {
                together.predicates.push(decl.clone());
                continue;
            };
            if let Some(kind) = difference(decl, known) {
                let message = format!(
                    "predicate `{}` is declared ({}) here and ({}) in another of the \
                     programmes named. Name only those that have it right, with \
                     `--declare <reason>` for the claims the others admitted",
                    decl.name,
                    declared_fields(decl),
                    declared_fields(known),
                );
                let predicate = decl.name.clone();
                let misfit = Misfit {
                    predicate,
                    kind,
                    message,
                };
                return Err(PgError::ProgramDoesNotFit {
                    program: prepared.program().name.to_string(),
                    misfits: vec![misfit],
                });
            }
        }
    }
    together.name = programs
        .iter()
        .map(|p| p.program().name.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    let hashes: Vec<String> = programs.iter().map(|p| p.model_hash().into()).collect();
    let mut tx = begin_isolated_tx(pool, TxIsolation::Serializable).await?;
    // `problems!`: an array, empty when it was recorded.
    let answer = sqlx::query_scalar!(
        r#"SELECT morpholog.declare_fields($1, $2, $3) AS "problems!""#,
        declares(&together),
        &hashes,
        reason,
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(classify_checked_query)?;
    none_of(&together, misfits_of(&together, answer)?)?;
    none_of(&together, lost_to_a_split(&mut tx, &together).await?)?;
    let unproven = sqlx::query_scalar!(
        r#"SELECT DISTINCT h AS "hash?"
             FROM morpholog.claim_fields s, jsonb_array_elements_text(s.unproven) h
            WHERE s.replaced_at IS NULL AND s.set_at = now()
            ORDER BY 1"#,
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(classify_checked_query)?;
    tx.commit().await.map_err(classify)?;
    Ok(unproven)
}

/// The fields that the change `tx` has just made takes from under a split
/// or its lists. They read a field by its position, so with fewer fields an
/// act would fail, or go by another field than the one chosen. Where the
/// number stays, as claims make it, every position still has its field.
async fn lost_to_a_split(
    tx: &mut Transaction<'_, Postgres>,
    program: &Program,
) -> Result<Vec<Misfit>, PgError> {
    let parts = crate::storage::parts(tx).await?;
    let mut lost = Vec::new();
    for (predicate, split) in parts.split() {
        let Some(decl) = program.predicate(predicate) else {
            continue;
        };
        let before = sqlx::query_scalar!(
            "SELECT fields FROM morpholog.claim_fields
              WHERE predicate_name = $1 AND replaced_at = now()",
            predicate
        )
        .fetch_optional(&mut **tx)
        .await
        .map_err(classify_checked_query)?;
        let Some(before) = before else { continue };
        let before: Vec<Field> = serde_json::from_value(before)?;
        if before.len() == decl.args.len() {
            continue;
        }
        let mut reads = std::iter::once(&split.by).chain(&split.listed);
        let gone = reads.find_map(|at| {
            let name = &before.get(*at)?.name;
            (decl.args.get(*at).is_none_or(|now| now.name != **name)).then_some(name)
        });
        if let Some(field) = gone {
            lost.push(Misfit {
                predicate: predicate.into(),
                kind: MisfitKind::FieldCount,
                message: format!(
                    "predicate `{predicate}` is split in this database and needs its field \
                     `{field}` where it was, but is declared ({}). Bring it back first, with \
                     `morpholog provision storage {predicate} --shared`",
                    declared_fields(decl),
                ),
            });
        }
    }
    Ok(lost)
}

fn none_of(program: &Program, misfits: Vec<Misfit>) -> Result<(), PgError> {
    if misfits.is_empty() {
        return Ok(());
    }
    Err(PgError::ProgramDoesNotFit {
        program: program.name.to_string(),
        misfits,
    })
}

/// The first way two declarations differ: the number of fields, then a
/// kind, then a name.
fn difference(this: &PredicateDecl, that: &PredicateDecl) -> Option<MisfitKind> {
    let differ = |by: fn(&ArgDecl, &ArgDecl) -> bool| {
        this.args.iter().zip(&that.args).any(|(a, b)| by(a, b))
    };
    if this.args.len() != that.args.len() {
        Some(MisfitKind::FieldCount)
    } else if differ(|a, b| a.kind != b.kind) {
        Some(MisfitKind::FieldKind)
    } else if differ(|a, b| a.name != b.name) {
        Some(MisfitKind::FieldName)
    } else {
        None
    }
}

/// The predicates whose claims a programme stores or reads. A derived claim
/// is computed and never stored, so its fields are free to change.
fn stored(program: &Program) -> impl Iterator<Item = &PredicateDecl> {
    program
        .predicates
        .iter()
        .filter(|d| program.derived_claim(d.name.as_str()).is_none())
}

/// Those predicates with their fields, as the database compares them.
pub(crate) fn declares(program: &Program) -> serde_json::Value {
    stored(program)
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
    let mut shapes = Vec::new();
    let mut found = Vec::new();
    let mut unknown: Vec<PredicateName> = Vec::new();
    let mut admitted = BTreeSet::new();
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
            Problem::OtherFields { predicate, known } => {
                let known = known_fields(&predicate, known)?;
                let decl = program.predicate(&predicate).ok_or_else(|| {
                    PgError::InvalidState(format!("`{predicate}` was compared and not declared"))
                })?;
                let message = format!(
                    "predicate `{predicate}` is declared ({}), but its fields here are ({}). \
                     Declare it as it is here, or have the schema's owner change it with \
                     `morpholog provision baseline`",
                    declared_fields(decl),
                    declared_fields(&known),
                );
                let kind = difference(decl, &known).unwrap_or(MisfitKind::FieldName);
                (predicate, kind, message)
            }
            Problem::FieldsUnknown {
                predicate,
                admitted_by,
            } => {
                unknown.push(predicate.into());
                admitted.extend(admitted_by);
                continue;
            }
        };
        found.push(Misfit {
            predicate: predicate.into(),
            kind,
            message,
        });
    }
    found.extend(shape_misfits(program, &shapes));
    let position = |name: &PredicateName| program.predicates.iter().position(|d| d.name == *name);
    unknown.sort_by_key(position);
    if let Some(first) = unknown.first() {
        found.push(Misfit {
            predicate: first.clone(),
            kind: MisfitKind::FieldsUnknown,
            message: fields_unknown(&unknown, &admitted),
        });
    }
    found.sort_by_key(|m| position(&m.predicate));
    Ok(found)
}

/// Whose fields nobody has named, and what settles it: the programmes that
/// admitted the claims, or the owner's word where the record names none.
fn fields_unknown(predicates: &[PredicateName], admitted: &BTreeSet<Option<String>>) -> String {
    let names: Vec<String> = predicates.iter().map(|p| format!("`{p}`")).collect();
    let hashes: Vec<&str> = admitted.iter().flatten().map(String::as_str).collect();
    let mut message = format!(
        "nothing says what the fields of the stored {} claims are.",
        names.join(", ")
    );
    if !hashes.is_empty() {
        message += &format!(" Some were admitted under {}.", hashes.join(", "));
    }
    message += if admitted.contains(&None) {
        " For some the record does not name the rules, so files alone cannot settle it: run \
         `morpholog provision baseline` with every version you have, and `--declare <reason>`"
    } else {
        " Name every programme that admitted them with `morpholog provision baseline`"
    };
    message
}

/// The fields a database keeps for a predicate, as a declaration.
fn known_fields(predicate: &str, fields: Vec<Field>) -> Result<PredicateDecl, PgError> {
    Ok(PredicateDecl {
        name: predicate.into(),
        args: fields
            .into_iter()
            .map(|f| {
                let kind = match f.kind.0.as_deref() {
                    Some("any") => PredicateArgKind::Any,
                    tag => stored_kind(predicate, tag, f.kind.1)?,
                };
                Ok(ArgDecl { name: f.name, kind })
            })
            .collect::<Result<_, PgError>>()?,
        disciplines: Vec::new(),
    })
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
                predicate: name.clone(),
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
