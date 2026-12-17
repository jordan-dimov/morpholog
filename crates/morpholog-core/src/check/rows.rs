//! A parameter that declares its rows, and the loops that range over it.
//!
//! The declaration is the contract callers send to, so nothing in the body
//! can change it: the parameter is read by `for (..) in` it and nowhere
//! else, and each name a loop gives takes its field's declared kind.

use crate::fold::{Node, term_of, walk_stmt, walk_value};
use crate::ir::{
    ArgDecl, Builtin, DeclaredKind, LoopBinding, PredicateArgKind, Stmt, Term, Transformation,
    ValueExpr, Var,
};
use crate::validate::{ValidationContext, ValidationError};

/// The fields `collection` ranges over, when it is a parameter of
/// `transformation` that declares its rows.
pub(super) fn declared_rows<'t>(
    transformation: &'t Transformation,
    collection: &ValueExpr,
) -> Option<&'t [ArgDecl]> {
    let ValueExpr::Term(Term::Var(name)) = collection else {
        return None;
    };
    match transformation.declared_kind(name)? {
        DeclaredKind::Rows(fields) => Some(fields),
        DeclaredKind::Value(_) => None,
    }
}

/// What is wrong with a declaration of rows, on its own.
pub(super) fn declaration_errors(transformation: &Transformation) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    for (parameter, declared) in transformation
        .parameters
        .iter()
        .zip(&transformation.declared_kinds)
    {
        let Some(DeclaredKind::Rows(fields)) = declared else {
            continue;
        };
        let mut refuse = |problem: String| {
            errors.push(ValidationError::RowDeclaration {
                transformation: transformation.name.to_string(),
                parameter: parameter.to_string(),
                problem,
            });
        };
        if fields.is_empty() {
            refuse("a row needs at least one field".into());
        }
        for (i, field) in fields.iter().enumerate() {
            if fields[..i].iter().any(|f| f.name == field.name) {
                refuse(format!("field `{}` is declared twice", field.name));
            }
            if !a_row_holds(&field.kind) {
                refuse(format!(
                    "field `{}` is declared {}, and a field of a row is one value of one kind",
                    field.name, field.kind
                ));
            }
        }
    }
    errors
}

fn a_row_holds(kind: &PredicateArgKind) -> bool {
    match kind {
        PredicateArgKind::Subject
        | PredicateArgKind::Decimal
        | PredicateArgKind::Quantity(_)
        | PredicateArgKind::Date
        | PredicateArgKind::Timestamp
        | PredicateArgKind::Duration
        | PredicateArgKind::Bool => true,
        PredicateArgKind::Collection | PredicateArgKind::CalendarSpan | PredicateArgKind::Any => {
            false
        }
    }
}

/// Every use of a parameter that declares its rows, other than a loop
/// over it or an argument of a digest, and every name given to something
/// else that hides it.
pub(super) fn use_errors(
    transformation: &Transformation,
    stmt: &Stmt,
    context: &ValidationContext,
) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    for (parameter, declared) in transformation
        .parameters
        .iter()
        .zip(&transformation.declared_kinds)
    {
        if !matches!(declared, Some(DeclaredKind::Rows(_))) {
            continue;
        }
        let (mut uses, mut loops, mut hidden) = (0, 0, false);
        walk_stmt(stmt, &mut |node| {
            uses += reads(node, parameter);
            match node {
                Node::Stmt(Stmt::For {
                    binding,
                    collection,
                    ..
                }) => {
                    if matches!(collection, ValueExpr::Term(Term::Var(v)) if v == parameter) {
                        walk_value(collection, &mut |n| loops += reads(n, parameter));
                    }
                    hidden |= binding.names().any(|name| name == parameter);
                }
                // A digest commits to the rows whole, as they were sent.
                Node::Value(ValueExpr::Call {
                    builtin: Builtin::Digest | Builtin::DigestSet,
                    args,
                }) => {
                    loops += args
                        .iter()
                        .filter(
                            |arg| matches!(arg, ValueExpr::Term(Term::Var(v)) if v == parameter),
                        )
                        .count();
                }
                Node::Stmt(Stmt::Let { name, .. } | Stmt::LetNewSubject { name })
                | Node::Binder(name) => hidden |= name == parameter,
                Node::Stmt(_) | Node::Prop(_) | Node::Value(_) | Node::Slot(_) => {}
            }
        });
        let problem = if hidden {
            format!("`{parameter}` names the rows of this transformation; give this another name")
        } else if uses > loops {
            format!(
                "`{parameter}` holds rows, and rows are only looped over, \
                 `for (..) in {parameter}:`, or given whole to `digest` or `digest_set`"
            )
        } else {
            continue;
        };
        errors.push(ValidationError::RowLoop {
            problem,
            context: context.clone(),
        });
    }
    errors
}

fn reads(node: Node<'_>, name: &Var) -> usize {
    usize::from(matches!(term_of(node), Some(Term::Var(v)) if v == name))
}

/// What is wrong with how a loop takes its items apart, given the fields
/// its collection declares.
pub(super) fn loop_problem(
    binding: &LoopBinding,
    collection: &str,
    fields: Option<&[ArgDecl]>,
) -> Option<String> {
    match (binding, fields) {
        (LoopBinding::Item(_), None) => None,
        (LoopBinding::Item(name), Some(fields)) => {
            let row = LoopBinding::Row(
                fields
                    .iter()
                    .map(|f| Some(f.name.as_str().into()))
                    .collect(),
            );
            Some(format!(
                "`for {name} in {collection}` ranges over rows; name the fields: \
                 `for {row} in {collection}`"
            ))
        }
        (LoopBinding::Row(_), None) => Some(format!(
            "`for {binding} in {collection}` needs a parameter that declares its rows, as in \
             `{collection}: Collection(day: Date, amount: Decimal)`"
        )),
        (LoopBinding::Row(places), Some(fields)) => {
            if places.len() != fields.len() {
                let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
                return Some(format!(
                    "`for {binding} in {collection}` names {} place(s), and a row has {}: {}",
                    places.len(),
                    fields.len(),
                    names.join(", ")
                ));
            }
            places.iter().enumerate().find_map(|(i, place)| {
                let name = place.as_ref()?;
                if places[..i].contains(place) {
                    return Some(format!(
                        "`for {binding} in {collection}` names `{name}` twice"
                    ));
                }
                // Two swapped names of one kind would pass every other check.
                let (other, field) = (
                    fields.iter().position(|f| f.name == name.as_str())?,
                    &fields[i],
                );
                (other != i).then(|| {
                    format!(
                        "`for {binding} in {collection}` names place {} `{name}`, but that place \
                         is `{}` and `{name}` is place {}; put the names in the declared order, \
                         or name the fields: `for ({}: .., {name}: ..) in {collection}`",
                        i + 1,
                        field.name,
                        other + 1,
                        field.name,
                    )
                })
            })
        }
    }
}
