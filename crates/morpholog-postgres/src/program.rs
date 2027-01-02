//! A programme as the adapter runs it: a prepared programme bound to its
//! execution plan, which says how its invariants are checked. Each invariant compiles to SQL or the
//! interpreter keeps it, decided once, here, at load; an execution walks
//! them in programme order, each run of like kind through its evaluator.

use morpholog_core::{
    KeyedPattern, KnownTerm, PredicateName, PreparedProgram, ReadFilter, ReadPlan, Transformation,
    Transition,
};

use crate::compiled::keys::{UniqueKeys, brought_key};
use crate::compiled::{CompileRefusal, CompiledInvariantSet, IndexSpec, Run, compile_each};
use crate::indexes::NeedKind;
use crate::propose::{LoadScope, Reads, load_scope};
use std::collections::{BTreeMap, BTreeSet};

/// The PostgreSQL binding of a programme: the prepared programme and the
/// execution plan that runs it. The plan changes what a proposal costs,
/// never what it decides.
pub struct PgProgram {
    prepared: PreparedProgram,
    execution: ExecutionPlan,
}

/// The execution plan: the unique keys its loads find claims by, and how
/// its invariants are checked. The ones that compiled, in programme order, the refusals that keep the
/// rest with the interpreter, and the runs that say which evaluator
/// checks which, in order. Every invariant compiled, none did, and some
/// did are the same shape.
pub(crate) struct ExecutionPlan {
    pub(crate) keys: UniqueKeys,
    pub(crate) compiled: CompiledInvariantSet,
    /// Empty when the interpreter was chosen without asking.
    refusals: Vec<CompileRefusal>,
    pub(crate) runs: Vec<Run>,
    /// The programme's invariants the interpreter keeps, by index.
    pub(crate) interpreted: Vec<usize>,
}

impl ExecutionPlan {
    /// Every one of `count` invariants with the interpreter.
    pub(crate) fn interpreted(count: usize, keys: UniqueKeys) -> Self {
        let runs = if count == 0 {
            Vec::new()
        } else {
            vec![Run::Interpreted(0..count)]
        };
        Self {
            keys,
            compiled: CompiledInvariantSet {
                invariants: Vec::new(),
            },
            refusals: Vec::new(),
            interpreted: Self::interpreted_indices(&runs),
            runs,
        }
    }

    /// What to load: the body's reads, and what the invariants the
    /// interpreter keeps read, where the body can touch them. The compiled
    /// checks read the claims table, which also says what the delta changed.
    pub(crate) fn reads(&self) -> Reads<'_> {
        Reads::BodyAnd(&self.interpreted)
    }

    fn interpreted_indices(runs: &[Run]) -> Vec<usize> {
        runs.iter()
            .filter_map(|run| match run {
                Run::Interpreted(range) => Some(range.clone()),
                Run::Compiled(_) => None,
            })
            .flatten()
            .collect()
    }
}

/// How a programme's invariants are checked, as `check -v` reports it.
/// Decided once at load, invariant by invariant.
#[derive(Debug, Clone, Copy)]
pub enum InvariantPlan<'a> {
    /// Every invariant compiles.
    Compiled,
    /// The interpreter runs every invariant; each refusal names its
    /// invariant and the construct that kept it out. Empty when the
    /// interpreter was chosen directly rather than forced by a refusal.
    Interpreted { refusals: &'a [CompileRefusal] },
    /// The compiled checks run the invariants that compile, `compiled`
    /// of them, and the interpreter the rest, each named by its refusal.
    Mixed {
        compiled: usize,
        refusals: &'a [CompileRefusal],
    },
}

impl PgProgram {
    pub fn new(prepared: PreparedProgram) -> Self {
        let keys = UniqueKeys::of(prepared.program());
        let compilation = compile_each(&prepared.validated(), &keys);
        let interpreted = ExecutionPlan::interpreted_indices(&compilation.runs);
        Self {
            prepared,
            execution: ExecutionPlan {
                keys,
                compiled: compilation.compiled,
                refusals: compilation.refusals,
                runs: compilation.runs,
                interpreted,
            },
        }
    }

    /// The interpreter for every invariant, whatever the programme is
    /// eligible for. Lets the benchmark run one programme through both
    /// evaluators; not a knob for embedders, since both decide the same.
    #[doc(hidden)]
    pub fn interpreted(prepared: PreparedProgram) -> Self {
        let program = prepared.program();
        let execution =
            ExecutionPlan::interpreted(program.invariants.len(), UniqueKeys::of(program));
        Self {
            prepared,
            execution,
        }
    }

    pub fn prepared(&self) -> &PreparedProgram {
        &self.prepared
    }

    pub(crate) fn execution(&self) -> &ExecutionPlan {
        &self.execution
    }

    /// This programme's plan with every invariant left to the interpreter,
    /// for an execution that describes as well as decides.
    pub(crate) fn interpreting(&self) -> ExecutionPlan {
        let count = self.prepared.program().invariants.len();
        ExecutionPlan::interpreted(count, self.execution.keys.clone())
    }

    /// What one execution of `transformation` must load to serve `reads`,
    /// keyed by the transition's values.
    pub(crate) fn load_scope(
        &self,
        transformation: &Transformation,
        transition: &Transition,
        reads: Reads<'_>,
    ) -> LoadScope {
        load_scope(
            self.prepared.program(),
            self.prepared.impact_plans(),
            &self.execution.keys,
            transformation,
            transition,
            reads,
        )
    }

    /// The specifications of [`Self::index_needs`], in order.
    #[cfg(test)]
    pub(crate) fn required_indexes(&self) -> Vec<IndexSpec> {
        self.index_needs().into_keys().collect()
    }

    /// The indexes this programme's executions seek on, each with what
    /// needs it: what a transformation's loads seek, and the compiled
    /// checks' own.
    /// What `provision indexes` reconciles; an interpreted programme has
    /// the same physical contract as a compiled one for its loads.
    pub(crate) fn index_needs(&self) -> BTreeMap<IndexSpec, BTreeSet<(NeedKind, String)>> {
        let program = self.prepared.program();
        let mut needs: BTreeMap<IndexSpec, BTreeSet<(NeedKind, String)>> = BTreeMap::new();
        for t in &program.transformations {
            for spec in load_seeks(&ReadPlan::of(t, &program.definitions), &self.execution.keys) {
                needs
                    .entry(spec)
                    .or_default()
                    .insert((NeedKind::Transformation, t.name.to_string()));
            }
        }
        for (spec, invariant) in self.execution.compiled.index_needs() {
            needs
                .entry(spec.clone())
                .or_default()
                .insert((NeedKind::Invariant, invariant.to_string()));
        }
        // A derived claim the renderer can read live seeks on these,
        // whether or not this deployment generates its views live: the
        // index is the same contract either way.
        for (spec, derived) in crate::sql_views::live_index_needs(program) {
            needs
                .entry(spec)
                .or_default()
                .insert((NeedKind::Derived, derived));
        }
        needs
    }

    pub fn plan(&self) -> InvariantPlan<'_> {
        let execution = &self.execution;
        let compiled = execution.compiled.invariants.len();
        if execution.interpreted.is_empty() {
            InvariantPlan::Compiled
        } else if compiled == 0 {
            InvariantPlan::Interpreted {
                refusals: &execution.refusals,
            }
        } else {
            InvariantPlan::Mixed {
                compiled,
                refusals: &execution.refusals,
            }
        }
    }
}

/// The indexes a transformation's loads seek on: for each read pattern the
/// unique key it brings, or every coordinate it fixes. A membership check
/// for an admit finds its claim through any one coordinate, so it takes one
/// a read already indexes, and the pattern's first otherwise: every one
/// would index every amount a body writes.
fn load_seeks(plan: &ReadPlan, keys: &UniqueKeys) -> BTreeSet<IndexSpec> {
    let by_key = |predicate: &PredicateName, coordinates: &[(usize, KnownTerm)]| {
        let key = brought_key(keys, predicate, coordinates)?;
        Some(IndexSpec::over(predicate.clone(), key.to_vec()))
    };
    let mut seeks = BTreeSet::new();
    for (predicate, pattern) in keyed_patterns(&plan.reads) {
        for (_, term) in &pattern.coordinates {
            lookups(term, &mut |predicate, of| {
                seeks.extend(by_key(predicate, of));
            });
        }
        match by_key(predicate, &pattern.coordinates) {
            Some(spec) => {
                seeks.insert(spec);
            }
            None => seeks.extend(pattern.coordinates.iter().map(|(p, _)| at(predicate, *p))),
        }
    }
    for (predicate, pattern) in keyed_patterns(&plan.admits) {
        let mut each = pattern.coordinates.iter().map(|(p, _)| at(predicate, *p));
        let spec = by_key(predicate, &pattern.coordinates)
            .or_else(|| each.clone().find(|spec| seeks.contains(spec)))
            .or_else(|| each.next());
        seeks.extend(spec);
    }
    seeks
}

fn at(predicate: &PredicateName, position: usize) -> IndexSpec {
    IndexSpec::new(predicate.clone(), position)
}

fn keyed_patterns(
    filters: &BTreeMap<PredicateName, ReadFilter>,
) -> impl Iterator<Item = (&PredicateName, &KeyedPattern)> {
    filters.iter().flat_map(|(predicate, filter)| {
        let patterns = match filter {
            ReadFilter::Keyed(patterns) => patterns.as_slice(),
            ReadFilter::Whole => &[],
        };
        patterns.iter().map(move |pattern| (predicate, pattern))
    })
}

/// Every lookup a coordinate's value is read through.
fn lookups(term: &KnownTerm, found: &mut impl FnMut(&PredicateName, &[(usize, KnownTerm)])) {
    match term {
        KnownTerm::Field { predicate, of, .. } => {
            found(predicate, of);
            for (_, term) in of {
                lookups(term, found);
            }
        }
        KnownTerm::Reached { seed, .. } => lookups(seed, found),
        KnownTerm::Literal(_)
        | KnownTerm::Actor
        | KnownTerm::Parameter(_)
        | KnownTerm::Element { .. }
        | KnownTerm::Place { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A programme that compiles loads the body's reads alone; the
    /// interpreter adds what the invariants read. On the ledger the balance
    /// invariant reads lines a posting never consults.
    #[test]
    fn a_compiled_programme_loads_less_than_an_interpreted_one() {
        let prepared = PreparedProgram::new(morpholog_examples::double_entry_ledger::program())
            .expect("ledger is valid");
        let program = PgProgram::new(prepared);
        assert!(matches!(program.plan(), InvariantPlan::Compiled));
        let post = program
            .prepared()
            .transformation(&"post_simple_entry".into())
            .expect("declared")
            .clone();
        let transition = morpholog_core::Transition {
            transformation_name: post.name.clone(),
            args: vec![
                morpholog_test_support::subj("e1"),
                morpholog_test_support::date("2026-05-17"),
                morpholog_test_support::subj("cash"),
                morpholog_test_support::subj("rev"),
                morpholog_test_support::dec(1),
            ],
            actor: morpholog_test_support::test_actor(),
            decided_at: None,
        };
        let pinned = PgProgram::interpreted(
            PreparedProgram::new(morpholog_examples::double_entry_ledger::program()).unwrap(),
        );
        let scope = program.load_scope(&post, &transition, program.execution().reads());
        let keys = &program.execution().keys;
        assert!(
            scope.keys.shared_with(keys) && program.interpreting().keys.shared_with(keys),
            "an act works no keys out again"
        );
        let compiled = scope.predicates();
        let interpreted = program
            .load_scope(&post, &transition, pinned.execution().reads())
            .predicates();
        assert!(compiled.iter().all(|p| interpreted.contains(p)));
        assert!(
            interpreted.contains(&"JournalLine".into())
                && !compiled.contains(&"JournalLine".into()),
            "compiled {compiled:?}, interpreted {interpreted:?}"
        );
        assert!(
            matches!(pinned.plan(), InvariantPlan::Interpreted { refusals } if refusals.is_empty())
        );
    }

    /// A derived claim the renderer can read live needs indexes on the
    /// positions its body seeks, named as the derived claim's, whichever
    /// source a deployment generates its views from.
    #[test]
    fn a_live_derived_claims_seeks_are_index_needs() {
        let program = morpholog_surface::parse_program(
            "program derived_needs
predicate Part(part: Subject)
predicate StockItem(item: Subject, part: Subject, quantity: Decimal)
predicate SalesAllocation(allocation: Subject, item: Subject, quantity: Decimal)
predicate PartAllocated(part: Subject, quantity: Decimal)
derived PartAllocated(part):
    over Part(part: part)
    value quantity = sum(q | SalesAllocation(_, i, q) and StockItem(i, part, _))
transformation allocate(allocation, item, quantity):
    admit SalesAllocation(allocation, item, quantity)
",
        )
        .unwrap();
        let pg = PgProgram::new(PreparedProgram::new(program).unwrap());
        let derived: Vec<(String, Vec<usize>)> = pg
            .index_needs()
            .iter()
            .filter(|(_, by)| by.contains(&(NeedKind::Derived, "PartAllocated".to_string())))
            .map(|(spec, _)| (spec.predicate.to_string(), spec.positions.clone()))
            .collect();
        assert_eq!(
            derived,
            [
                ("SalesAllocation".to_string(), vec![1]),
                ("StockItem".to_string(), vec![0]),
                ("StockItem".to_string(), vec![1])
            ],
            "both sides of the join on the item, and the stock item's part, sought from the key; \
             the keys are read whole, so `Part` needs none"
        );
    }
}
