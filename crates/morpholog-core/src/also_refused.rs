//! What else would have refused an act that a gate refused.
//!
//! A body reads only the state before the act. No write in it can change
//! what a later gate reads, and a failed `require` binds nothing. So the
//! body can be walked again past its first refusal, and each gate judged
//! as it would have been. The walk decides nothing: it runs only for an
//! explanation, after the refusal it adds to.
//!
//! One thing a failed `require` does take away is a bound. Validation lets
//! a body lay out `periods(from, until, step)` only behind a gate on the
//! window's length, so past such a gate that failed no grid is laid out.

use crate::check::grid::{grid_call, window_bound};
use crate::definitions::DefinitionTable;
use crate::eval::{EvalContext, EvalError, Memo, eval_value, find_matches, matching_claims};
use crate::fold::{Node, conjuncts, walk_prop, walk_value};
use crate::ir::{Definition, Stmt, Subject, Transformation};
use crate::propose::{
    RejectionReason, StmtOutcome, SubjectSource, TraceEntry, TraceSink, Transition, Vocabulary,
    bind_claim, bind_item, execute_stmt,
};
use crate::state::{Bindings, Bound, EvalValue, State};

/// How many refusals beside the first an explanation lists.
pub(crate) const LISTED: usize = 100;

pub(crate) struct Failures {
    /// Each failure in the order the body meets it, the deciding one
    /// first, with the trace entry its own statement left.
    pub(crate) found: Vec<(RejectionReason, TraceEntry)>,
    /// Something was not looked at: past the limit, past an error, or a
    /// grid with no bound.
    pub(crate) cut: bool,
}

/// Every `require` that fails and every `bind` that finds nothing when the
/// body of a refused act is walked to its end.
pub(crate) fn failures(
    vocabulary: Vocabulary<'_>,
    transformation: &Transformation,
    transition: &Transition,
    pre_state: &State,
    definitions: &[Definition],
    subjects: &mut dyn SubjectSource,
) -> Failures {
    let mut bindings: Bindings = transformation
        .parameters
        .iter()
        .zip(&transition.args)
        .map(|(name, value)| (name.clone(), Bound::from(value.clone())))
        .collect();
    let memo = Memo::numbered(vocabulary.numbering());
    let mut walk = Walk {
        vocabulary,
        transition,
        pre_state,
        definitions: DefinitionTable::new(definitions),
        memo: &memo,
        subjects,
        unbounded: false,
        found: Vec::new(),
        cut: false,
    };
    let full = walk.block(&transformation.body, &mut bindings).is_err();
    Failures {
        found: walk.found,
        cut: walk.cut || full,
    }
}

/// How a block ended, if the walk goes on.
#[derive(PartialEq, Eq)]
enum Ended {
    AtItsEnd,
    /// At a `bind` that found nothing, or a statement that could not be
    /// judged: what follows may read the names it would have given.
    Early,
}

enum Stop {
    /// This statement cannot be judged, so its block ends.
    Block,
    /// The list is full, so the walk ends.
    Walk,
}

impl From<EvalError> for Stop {
    fn from(_: EvalError) -> Self {
        Self::Block
    }
}

struct Walk<'a> {
    vocabulary: Vocabulary<'a>,
    transition: &'a Transition,
    pre_state: &'a State,
    definitions: DefinitionTable<'a>,
    memo: &'a Memo<'a>,
    subjects: &'a mut dyn SubjectSource,
    /// A gate on a window's length failed in this block or one around it.
    unbounded: bool,
    found: Vec<(RejectionReason, TraceEntry)>,
    cut: bool,
}

impl Walk<'_> {
    fn block(&mut self, block: &[Stmt], bindings: &mut Bindings) -> Result<Ended, Stop> {
        self.block_at(block, bindings, |_, _| {})
    }

    /// Walk a block, giving `at` each failure under the bindings of its
    /// own moment: a later `let` may take a name again.
    fn block_at(
        &mut self,
        block: &[Stmt],
        bindings: &mut Bindings,
        at: impl Fn(&mut RejectionReason, &Bindings),
    ) -> Result<Ended, Stop> {
        let outside = self.unbounded;
        let mut ended = Ok(Ended::AtItsEnd);
        for stmt in block {
            let before = self.found.len();
            ended = match self.statement(stmt, bindings) {
                Err(Stop::Block) => {
                    self.cut = true;
                    Ok(Ended::Early)
                }
                other => other,
            };
            for (reason, _) in &mut self.found[before..] {
                at(reason, bindings);
            }
            if !matches!(ended, Ok(Ended::AtItsEnd)) {
                break;
            }
        }
        self.unbounded = outside;
        ended
    }

    fn statement(&mut self, stmt: &Stmt, bindings: &mut Bindings) -> Result<Ended, Stop> {
        if self.unbounded && lays_out_a_grid(stmt) {
            return Err(Stop::Block);
        }
        match stmt {
            Stmt::Assert(_) | Stmt::Retract { .. } | Stmt::Emit(_) => Ok(Ended::AtItsEnd),
            Stmt::Let { .. } | Stmt::LetNewSubject { .. } => {
                self.judge(stmt, bindings)?;
                Ok(Ended::AtItsEnd)
            }
            Stmt::Require { prop, .. } => {
                let held = self.judge(stmt, bindings)?;
                self.unbounded |= !held
                    && conjuncts(prop)
                        .into_iter()
                        .any(|gate| window_bound(gate).is_some());
                Ok(Ended::AtItsEnd)
            }
            Stmt::BindOne { .. } => Ok(if self.judge(stmt, bindings)? {
                Ended::AtItsEnd
            } else {
                Ended::Early
            }),
            Stmt::If {
                when,
                then,
                otherwise,
            } => {
                let taken = !find_matches(when, &self.context(bindings))?.is_empty();
                self.block(if taken { then } else { otherwise }, &mut bindings.clone())
            }
            Stmt::For {
                binding,
                collection,
                body,
            } => {
                let EvalValue::Collection(items) = eval_value(collection, &self.context(bindings))?
                else {
                    return Err(Stop::Block);
                };
                for (index, item) in items.into_iter().enumerate() {
                    let mut row = bindings.clone();
                    bind_item(binding, item, &mut row)?;
                    self.block_at(body, &mut row, |reason, row| {
                        reason.at_item(binding, row, collection, index);
                    })?;
                }
                Ok(Ended::AtItsEnd)
            }
            Stmt::ForEach {
                predicate,
                args,
                body,
            } => {
                let mut claims = matching_claims(predicate, args, &self.context(bindings))?;
                claims.sort_by(|a, b| crate::state::cmp_values(&a.args, &b.args));
                for claim in claims {
                    let mut row = bindings.clone();
                    bind_claim(args, &claim, bindings, &mut row);
                    self.block(body, &mut row)?;
                }
                Ok(Ended::AtItsEnd)
            }
        }
    }

    /// Run one statement that writes nothing. Whether it held.
    fn judge(&mut self, stmt: &Stmt, bindings: &mut Bindings) -> Result<bool, Stop> {
        let mut entries = Vec::new();
        let outcome = execute_stmt(
            self.vocabulary,
            stmt,
            self.pre_state,
            bindings,
            Some(self.transition),
            self.definitions,
            self.memo,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut Vec::new(),
            &mut TraceSink::On(&mut entries),
            self.subjects,
        )?;
        let StmtOutcome::Rejected(reason) = outcome else {
            return Ok(true);
        };
        // The deciding refusal is in the list and not counted.
        if self.found.len() > LISTED {
            return Err(Stop::Walk);
        }
        self.found
            .extend(entries.pop().map(|entry| (*reason, entry)));
        Ok(false)
    }

    fn context<'c>(&'c self, bindings: &'c Bindings) -> EvalContext<'c> {
        EvalContext::new(
            self.pre_state,
            None,
            bindings,
            Some(self.transition),
            self.definitions,
        )
        .with_memo(self.memo)
    }
}

/// Whether a statement works out `periods` itself, not in a block under it.
/// A condition it calls bounds its own grids.
fn lays_out_a_grid(stmt: &Stmt) -> bool {
    let mut found = false;
    let mut look = |node: Node<'_>| {
        found |= matches!(node, Node::Value(value) if grid_call(value).is_some());
    };
    match stmt {
        Stmt::Require { prop, .. } | Stmt::BindOne { prop, .. } | Stmt::If { when: prop, .. } => {
            walk_prop(prop, &mut look);
        }
        Stmt::Let { value, .. }
        | Stmt::For {
            collection: value, ..
        } => walk_value(value, &mut look),
        Stmt::LetNewSubject { .. }
        | Stmt::Assert(_)
        | Stmt::Retract { .. }
        | Stmt::Emit(_)
        | Stmt::ForEach { .. } => {}
    }
    found
}

/// A source that remembers what it handed out, so the walk can be given
/// the same subjects as far as the refusal.
pub(crate) struct Recording<'a> {
    source: &'a mut dyn SubjectSource,
    drawn: Vec<Subject>,
}

impl<'a> Recording<'a> {
    pub(crate) fn of(source: &'a mut dyn SubjectSource) -> Self {
        Self {
            source,
            drawn: Vec::new(),
        }
    }

    /// What was drawn, again, and then more from the source.
    pub(crate) fn replayed(self) -> impl SubjectSource {
        let Self { source, drawn } = self;
        drawn
            .into_iter()
            .chain(std::iter::from_fn(move || source.next_subject()))
    }
}

impl SubjectSource for Recording<'_> {
    fn next_subject(&mut self) -> Option<Subject> {
        let subject = self.source.next_subject()?;
        self.drawn.push(subject.clone());
        Some(subject)
    }
}
