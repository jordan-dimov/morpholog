//! Finding a claim by its whole unique key, and by nothing else.
//!
//! Where every field of a key is known, the claim is sought by the key's
//! joint value: the digests of its fields, end to end. No index on one
//! field serves that, so the planner has no other way in to weigh against
//! it, and an index every claim shares cannot win on old statistics. The
//! claim's other fields are compared and never sought, for the same
//! reason. A key known in part is sought field by field.
//!
//! The compiled checks and the loader both follow this.

use std::collections::BTreeMap;
use std::sync::Arc;

use morpholog_core::{Key, KnownTerm, PredicateName, Program, Row};

use super::{ColRef, key_sql, seek_expression, seek_sql};

/// The most fields a key is sought by jointly. Each adds 32 bytes to the
/// index entry, and PostgreSQL refuses one over a third of a page. A longer
/// key is sought field by field.
const MAX_JOINT_FIELDS: usize = 32;

/// Each predicate's unique keys, as their positions in ascending order: the
/// one order every seek and index of a key is spelled in. Worked out once,
/// with a programme's plan; a clone shares it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UniqueKeys(Arc<BTreeMap<PredicateName, Vec<Vec<usize>>>>);

impl UniqueKeys {
    pub(crate) fn of(program: &Program) -> Self {
        let mut keys = morpholog_core::unique_keys(program);
        for keys in keys.values_mut() {
            keys.retain(|key| key.len() <= MAX_JOINT_FIELDS);
            keys.iter_mut().for_each(|key| key.sort_unstable());
        }
        Self(Arc::new(keys))
    }

    /// Whether these are the same keys in memory, not ones worked out again.
    #[cfg(test)]
    pub(crate) fn shared_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// The keys of a predicate `field` gives every position of, each with
    /// what it gives.
    pub(super) fn given<T>(
        &self,
        predicate: &PredicateName,
        field: impl Fn(usize) -> Option<T>,
    ) -> impl Iterator<Item = (&[usize], Vec<T>)> {
        self.0
            .get(predicate)
            .into_iter()
            .flatten()
            .filter_map(move |key| {
                let given = key.iter().map(|p| field(*p)).collect::<Option<_>>()?;
                Some((key.as_slice(), given))
            })
    }

    pub(super) fn holds(&self, predicate: &PredicateName, positions: &[usize]) -> bool {
        self.given(predicate, |_| Some(()))
            .any(|(key, _)| key == positions)
    }
}

/// Several digests as one value. Each is 32 bytes, so two such values are
/// equal only where every field is.
pub(crate) fn joint(digests: impl IntoIterator<Item = String>) -> String {
    let digests: Vec<String> = digests.into_iter().collect();
    match digests.as_slice() {
        [one] => one.clone(),
        many => format!("({})", many.join(" || ")),
    }
}

/// What an index over `positions` holds and a seek by them compares: the
/// one position's digest, or the joint value of several.
pub(crate) fn joint_expression(qualifier: &str, positions: &[usize]) -> String {
    joint(positions.iter().map(|p| seek_expression(qualifier, *p)))
}

/// How a compiled check finds the rows of a case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Held {
    /// By these columns of one row, through an index over them.
    Sought(Vec<ColRef>),
    /// The row is found by its key, and this column only compared.
    Compared(ColRef),
}

impl Held {
    pub(super) fn columns(&self) -> &[ColRef] {
        match self {
            Held::Sought(cols) => cols,
            Held::Compared(col) => std::slice::from_ref(col),
        }
    }

    pub(super) fn sql(&self) -> String {
        match self {
            Held::Sought(cols) => joint(cols.iter().map(seek_sql)),
            Held::Compared(col) => key_sql(col),
        }
    }

    /// The value the columns must hold, given each one's key.
    pub(super) fn value(&self, key_of: impl Fn(&ColRef) -> String) -> String {
        match self {
            Held::Sought(cols) => joint(
                cols.iter()
                    .map(|col| format!("morpholog.claim_digest({})", key_of(col))),
            ),
            Held::Compared(col) => key_of(col),
        }
    }

    /// The same condition over another query's columns.
    pub(super) fn over(&self, column: impl Fn(&ColRef) -> Option<ColRef>) -> Option<Self> {
        Some(match self {
            Held::Sought(cols) => Held::Sought(cols.iter().map(column).collect::<Option<_>>()?),
            Held::Compared(col) => Held::Compared(column(col)?),
        })
    }
}

/// The rows a check finds by their whole key, each with the columns of the
/// row that gives it.
pub(super) type KeyedRows = BTreeMap<String, Vec<ColRef>>;

/// How to hold a case's columns: by the whole key of their row where the
/// case has it, and only compared where the row is found by a key already.
pub(super) fn hold(case: &[&ColRef], keyed: &KeyedRows, keys: &UniqueKeys) -> Vec<Held> {
    let at = |alias: &str, position: usize| {
        case.iter()
            .find(|c| c.alias == alias && c.position == position)
            .map(|c| (*c).clone())
    };
    let mut held: Vec<Held> = Vec::new();
    for &col in case {
        if held.iter().any(|h| h.columns().contains(col)) {
            continue;
        }
        let by_join = keyed
            .get(&col.alias)
            .is_some_and(|by| by.iter().all(|c| case.contains(&c)));
        let own = keys
            .given(&col.predicate, |p| at(&col.alias, p))
            .map(|(_, key)| key)
            .next();
        held.push(match own {
            _ if by_join => Held::Compared(col.clone()),
            Some(key) if key.contains(col) => Held::Sought(key),
            Some(_) => Held::Compared(col.clone()),
            None => Held::Sought(vec![col.clone()]),
        });
    }
    held
}

/// How many values an act brings for one coordinate of a load.
pub(crate) enum Brought<'a> {
    One,
    /// One for each element of a collection.
    Elements,
    /// One for each row of a collection, which hold their places together.
    Rows(&'a Row),
}

/// A coordinate of a load, before or after its values are known.
pub(crate) trait Coordinate {
    /// What the act brings, or none where another claim is read for it.
    fn brought(&self) -> Option<Brought<'_>>;
}

impl Coordinate for KnownTerm {
    fn brought(&self) -> Option<Brought<'_>> {
        match self {
            KnownTerm::Literal(_) | KnownTerm::Actor | KnownTerm::Parameter(_) => {
                Some(Brought::One)
            }
            KnownTerm::Element { .. } => Some(Brought::Elements),
            KnownTerm::Place { row, .. } => Some(Brought::Rows(row)),
            KnownTerm::Field { .. } | KnownTerm::Reached { .. } => None,
        }
    }
}

impl Coordinate for Key {
    fn brought(&self) -> Option<Brought<'_>> {
        match self {
            Key::Value(_) => Some(Brought::One),
            Key::OneOf(_) => Some(Brought::Elements),
            Key::Place { row, .. } => Some(Brought::Rows(row)),
            Key::Field { .. } | Key::Reached { .. } => None,
        }
    }
}

/// The unique key a load finds a pattern's claims by: one whose every
/// field is a value the act brings. Values from one collection at most, so
/// each of its rows is one key. Two collections would give every pairing.
pub(crate) fn brought_key<'k>(
    keys: &'k UniqueKeys,
    predicate: &PredicateName,
    coordinates: &[(usize, impl Coordinate)],
) -> Option<&'k [usize]> {
    let brought = |position| {
        let (_, term) = coordinates.iter().find(|(p, _)| *p == position)?;
        term.brought()
    };
    keys.given(predicate, brought)
        .find(|(_, fields)| {
            let mut elements = 0;
            let mut rows: Vec<&Row> = Vec::new();
            for field in fields {
                match field {
                    Brought::One => {}
                    Brought::Elements => elements += 1,
                    Brought::Rows(row) if rows.contains(row) => {}
                    Brought::Rows(row) => rows.push(row),
                }
            }
            elements + rows.len() <= 1
        })
        .map(|(key, _)| key)
}
