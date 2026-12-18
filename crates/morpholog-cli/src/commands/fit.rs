//! Whether a programme fits the claims a database holds now. `check
//! --database-url` reports what does not fit; `session` and `serve`
//! refuse to start on it.

use anyhow::Context;
use std::collections::BTreeMap;

use morpholog_cli::envelopes::CheckCode;
use morpholog_core::{PredicateArgKind, PredicateDecl, PredicateName, Program};
use morpholog_postgres::{PgPool, StoredShape};

use crate::commands::AlreadyReported;

/// The most misfits a refusal to start lists. The generated client keeps
/// only the last lines of a session's stderr, and the first must be among
/// them.
const LISTED: usize = 20;

/// One way the stored claims of a declared predicate fail to fit it.
pub(crate) struct Misfit {
    pub(crate) predicate: PredicateName,
    pub(crate) code: CheckCode,
    pub(crate) message: String,
}

/// Every misfit, in the order the programme declares its predicates: a
/// different number of fields, or a field holding another kind. The kind
/// rule is the one admission applies, [`PredicateArgKind::holds`]. A
/// stored predicate the programme does not declare is no misfit: it may
/// belong to another programme.
pub(crate) fn misfits(program: &Program, shapes: &[StoredShape]) -> Vec<Misfit> {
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
            let (code, message) = match found {
                Found::Arity(stored) => (
                    CheckCode::StoredFieldCount,
                    format!(
                        "predicate `{name}` declares {} ({}), but {} {stored}; no pattern in \
                         this programme can match them",
                        plural(decl.args.len(), "field", "fields"),
                        fields(decl),
                        plural(claims, "stored claim has", "stored claims have"),
                    ),
                ),
                Found::Kind(i, stored) => (
                    CheckCode::StoredFieldKind,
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
                code,
                message,
            }
        })
        .collect()
}

/// Refuse to serve a programme that does not fit the stored claims: its
/// rules would miss them and say nothing. One scan of the claims table.
/// A scan that fails is its own error, because then nobody knows whether
/// the programme fits. A misfit is an answer, so it is printed here and
/// carries no backtrace.
pub(crate) async fn require_fit(program: &Program, pool: &PgPool) -> anyhow::Result<()> {
    let shapes = morpholog_postgres::stored_claim_shapes(pool)
        .await
        .context(
            "could not read the stored claims, so whether the programme fits them is not \
             known; nothing was started",
        )?;
    let found = misfits(program, &shapes);
    if found.is_empty() {
        return Ok(());
    }
    let mut lines: Vec<String> = found
        .iter()
        .take(LISTED)
        .map(|m| format!("  {}", m.message))
        .collect();
    if found.len() > LISTED {
        lines.push(format!("  and {} more", found.len() - LISTED));
    }
    eprintln!(
        "Error: programme `{}` does not fit the claims this database holds, so its rules \
         would miss them; nothing was started\n{}\n`morpholog check --database-url` reports \
         each one against the source",
        program.name,
        lines.join("\n")
    );
    Err(AlreadyReported.into())
}

/// A predicate's fields as its declaration spells them.
pub(crate) fn fields(decl: &PredicateDecl) -> String {
    decl.args
        .iter()
        .map(|a| format!("{}: {}", a.name, a.kind))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn plural(n: impl std::fmt::Display, one: &str, many: &str) -> String {
    let n = n.to_string();
    if n == "1" {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}
