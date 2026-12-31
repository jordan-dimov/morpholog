//! The naming pass for an argument that is made where it is written down. `admit` and `emit`
//! take `new Subject()` and computed values; the statement parser writes each as a `let` before
//! the statement, without a name, and this pass names them. The IR, the kernel, the draw record
//! and replay see the long form, so a programme written the short way hashes as that does.

use std::collections::{BTreeMap, BTreeSet};

use morpholog_core::{Stmt, Term, Var};

use super::stmt::UNNAMED;
use super::walk::names_in_stmt;

/// Name every unnamed `let` in `body`, a transformation's top-level statements with their
/// spans. A generated name is one the transformation has nowhere: not a parameter, not a name a
/// `let` or `for` introduces, not a binder, not a variable it reads.
pub(super) fn name_the_lets<S>(parameters: &[String], mut body: Vec<(Stmt, S)>) -> Vec<(Stmt, S)> {
    let mut taken: BTreeSet<String> = parameters.iter().cloned().collect();
    for (stmt, _) in &body {
        names_in_stmt(stmt, &mut taken);
    }
    if taken.iter().any(|name| name.starts_with(UNNAMED)) {
        let mut names = Names {
            taken,
            subjects: 0,
            values: 0,
            given: BTreeMap::new(),
        };
        for (stmt, _) in &mut body {
            names.name_in(stmt);
        }
    }
    body
}

/// Generated names, `_subject_1` and `_value_1` onwards, skipping any the transformation
/// already uses.
struct Names {
    taken: BTreeSet<String>,
    subjects: usize,
    values: usize,
    /// What each unnamed `let` of the statement at hand became. The next statement's replace
    /// them, since a statement's own come right before it.
    given: BTreeMap<Var, Var>,
}

impl Names {
    fn name_in(&mut self, stmt: &mut Stmt) {
        match stmt {
            Stmt::LetNewSubject { name } => {
                give(
                    name,
                    "subject",
                    &mut self.subjects,
                    &mut self.taken,
                    &mut self.given,
                );
            }
            Stmt::Let { name, .. } => {
                give(
                    name,
                    "value",
                    &mut self.values,
                    &mut self.taken,
                    &mut self.given,
                );
            }
            Stmt::Assert(claim) => self.use_in(&mut claim.args),
            Stmt::Emit(intent) => self.use_in(&mut intent.args),
            Stmt::For { body, .. } | Stmt::ForEach { body, .. } => self.name_all(body),
            Stmt::If {
                then, otherwise, ..
            } => {
                self.name_all(then);
                self.name_all(otherwise);
            }
            Stmt::Require { .. } | Stmt::BindOne { .. } | Stmt::Retract { .. } => {}
        }
    }

    fn name_all(&mut self, body: &mut [Stmt]) {
        for stmt in body {
            self.name_in(stmt);
        }
    }

    fn use_in(&self, args: &mut [Term]) {
        for arg in args {
            if let Term::Var(name) = arg
                && let Some(given) = self.given.get(name)
            {
                *name = given.clone();
            }
        }
    }
}

fn give(
    name: &mut Var,
    kind: &str,
    count: &mut usize,
    taken: &mut BTreeSet<String>,
    given: &mut BTreeMap<Var, Var>,
) {
    if !name.as_str().starts_with(UNNAMED) {
        return;
    }
    let fresh = loop {
        *count += 1;
        let candidate = format!("_{kind}_{count}");
        if taken.insert(candidate.clone()) {
            break Var::from(candidate);
        }
    };
    given.insert(name.clone(), fresh.clone());
    *name = fresh;
}
