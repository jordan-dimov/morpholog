//! What else would have refused an act that a gate refused.
//!
//! A body reads only the state before the act. No write in it can change
//! what a later gate reads, and a failed `require` binds nothing. So the
//! body can be walked again past its first refusal, and each gate judged
//! as it would have been. The walk decides nothing: it runs only for an
//! explanation, after the refusal it adds to.

use crate::definitions::DefinitionTable;
use crate::eval::{EvalContext, EvalError, Memo, eval_value, find_matches, matching_claims};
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
    /// The walk stopped looking: at the limit, or at an error.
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
        found: Vec::new(),
    };
    let cut = walk.block(&transformation.body, &mut bindings).is_err();
    Failures {
        found: walk.found,
        cut,
    }
}

/// How a block ended, if the walk goes on.
#[derive(PartialEq, Eq)]
enum Ended {
    AtItsEnd,
    /// At a `bind` that found nothing: what follows may read its names.
    Early,
}

/// The walk is over.
struct Stopped;

impl From<EvalError> for Stopped {
    fn from(_: EvalError) -> Self {
        Self
    }
}

struct Walk<'a> {
    vocabulary: Vocabulary<'a>,
    transition: &'a Transition,
    pre_state: &'a State,
    definitions: DefinitionTable<'a>,
    memo: &'a Memo<'a>,
    subjects: &'a mut dyn SubjectSource,
    found: Vec<(RejectionReason, TraceEntry)>,
}

impl Walk<'_> {
    fn block(&mut self, block: &[Stmt], bindings: &mut Bindings) -> Result<Ended, Stopped> {
        for stmt in block {
            if self.statement(stmt, bindings)? == Ended::Early {
                return Ok(Ended::Early);
            }
        }
        Ok(Ended::AtItsEnd)
    }

    fn statement(&mut self, stmt: &Stmt, bindings: &mut Bindings) -> Result<Ended, Stopped> {
        match stmt {
            Stmt::Assert(_) | Stmt::Retract { .. } | Stmt::Emit(_) => Ok(Ended::AtItsEnd),
            Stmt::Require { .. } | Stmt::Let { .. } | Stmt::LetNewSubject { .. } => {
                self.judge(stmt, bindings)?;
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
                    return Err(Stopped);
                };
                for (index, item) in items.into_iter().enumerate() {
                    let mut row = bindings.clone();
                    bind_item(binding, item, &mut row)?;
                    let before = self.found.len();
                    let ended = self.block(body, &mut row);
                    for (reason, _) in &mut self.found[before..] {
                        reason.at_item(binding, &row, collection, index);
                    }
                    ended?;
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
                    bind_claim(args, &claim, &mut row);
                    self.block(body, &mut row)?;
                }
                Ok(Ended::AtItsEnd)
            }
        }
    }

    /// Run one statement that writes nothing. Whether it held.
    fn judge(&mut self, stmt: &Stmt, bindings: &mut Bindings) -> Result<bool, Stopped> {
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
            return Err(Stopped);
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
