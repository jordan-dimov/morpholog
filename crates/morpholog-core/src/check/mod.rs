//! The static check. One walk over every invariant, transformation, and
//! derived-claim body finds, before any `propose`, the errors the
//! runtime would raise:
//!
//! - **kinds** - a value in a slot, comparator, or arithmetic operand
//!   must match the expected kind (`EvalError::TypeMismatch`);
//! - **binding flow** - a name must be bound before it is used, under
//!   the runtime's export rules (`EvalError::UnboundVariable`);
//! - **actor context** - `Term::Actor` in an invariant or derived body,
//!   where there is no proposer (`UnboundActor`).
//!
//! The walk splits by sort ([`CheckCtx::walk_prop`] and
//! [`CheckCtx::infer_value`]); the IR cannot put a value where a
//! proposition belongs.
//!
//! A [`Scope`] carries kinds and bound names together. It is cloned
//! where bindings do not export (`require`, `sum`, `for`, `or`
//! branches), so those rules follow from the structure.
//!
//! `Any` is unconstrained, not a kind-eraser: a variable first seen
//! through an `Any` slot refines on its next concrete use.
//!
//! The IR has no source spans; findings carry a context instead.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::analysis::{ParamKind, project};
use crate::fold;
use crate::format::{FormatContext, arith_token, compare_token, fmt_value};

pub(crate) mod grid;
mod rows;
use crate::ir::{
    ArithOp, Builtin, CompareOp, DeclaredKind, LoopBinding, OrderedDomain, PredicateArgKind,
    PredicateDecl, Program, Prop, RuleName, Stmt, SumSeed, Term, Transformation, Value, ValueExpr,
    Var, arith_result_kind, arith_unique_counterpart,
};
use crate::validate::{ValidationContext, ValidationError, VocabularyKind};

/// Inferred kind of a value during static analysis. Unlike the
/// declared [`PredicateArgKind`], a variable can be seen but not yet
/// pinned (`UnknownOrAny`); it refines on its first specific use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InferredKind {
    /// Either an `Any`-declared slot or a variable not yet observed
    /// in any specific slot. Compatible with every other kind and
    /// refinable to a specific kind on first specific observation.
    UnknownOrAny,
    /// A specific kind learned from a literal, a specific-kind
    /// declaration, or a prior refinement.
    Known(PredicateArgKind),
}

impl InferredKind {
    /// Combine an existing inferred kind with a new observation.
    /// Returns `Ok(refined)` when compatible; `Err((prev, new))`
    /// when the two specific kinds genuinely conflict. The refined
    /// kind is whichever side is more specific (a `Known(X)` always
    /// wins over an `UnknownOrAny`).
    pub(crate) fn refine(
        self,
        observed: InferredKind,
    ) -> Result<InferredKind, (PredicateArgKind, PredicateArgKind)> {
        match (self, observed) {
            (InferredKind::UnknownOrAny, observed) => Ok(observed),
            (existing, InferredKind::UnknownOrAny) => Ok(existing),
            (InferredKind::Known(prev), InferredKind::Known(new)) => {
                if kinds_compatible(&prev, &new) {
                    // Prefer the more specific of the two: `Any` on
                    // either side loses to a concrete kind.
                    if matches!(prev, PredicateArgKind::Any) {
                        Ok(InferredKind::Known(new))
                    } else {
                        Ok(InferredKind::Known(prev))
                    }
                } else {
                    Err((prev, new))
                }
            }
        }
    }
}

/// Two declared kinds are compatible if either is `Any` or they are
/// equal.
/// A grid edge as the author wrote it, for a diagnostic.
fn render_operand(operand: &ValueExpr) -> String {
    match operand {
        ValueExpr::Term(t) => crate::format::format_term(t),
        other @ (ValueExpr::Arith { .. }
        | ValueExpr::Sum { .. }
        | ValueExpr::Extremum { .. }
        | ValueExpr::ValueOf { .. }
        | ValueExpr::Cond { .. }
        | ValueExpr::Call { .. }
        | ValueExpr::Defined { .. }) => format!("{other:?}"),
    }
}

fn kinds_compatible(a: &PredicateArgKind, b: &PredicateArgKind) -> bool {
    *a == PredicateArgKind::Any || *b == PredicateArgKind::Any || a == b
}

/// The comparator that DOES order `actual`, spelled for the same
/// comparison sense - `on_or_before` for a Date under `<=`, `before`
/// for a Date under `<`. `None` when nothing orders the kind.
fn comparator_suggestion(op: CompareOp, actual: &PredicateArgKind) -> Option<&'static str> {
    OrderedDomain::for_concrete_kind(actual).map(|domain| compare_token(op, domain))
}

/// Where a name's observations accumulate for the input contract. A
/// scope cloned at a branch, a gate or a quantifier keeps the same
/// cell, so the set is flat across `or` branches and `require`;
/// `let x = y` gives both names one cell until either is rebound; a
/// loop binding gets a cell of its own, so it never types an outer
/// name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CellId(usize);

/// The observation cells of one checker run.
#[derive(Debug, Default)]
pub(crate) struct Cells {
    observed: Vec<BTreeSet<PredicateArgKind>>,
    /// What the loop bindings iterating a collection cell were used as.
    elements: HashMap<CellId, BTreeSet<PredicateArgKind>>,
    /// The element kind a collection cell holds by construction (a
    /// `periods` grid holds timestamps), which types its loop bindings
    /// before their first use. A supplied collection has none.
    generated: HashMap<CellId, PredicateArgKind>,
    /// The kinds a name was used as where a value of another kind
    /// raises rather than failing to match: an ordered comparison, an
    /// arithmetic operand, `round`.
    strict: HashMap<CellId, BTreeSet<PredicateArgKind>>,
}

impl Cells {
    fn fresh(&mut self) -> CellId {
        self.observed.push(BTreeSet::new());
        CellId(self.observed.len() - 1)
    }

    fn record(&mut self, cell: CellId, kind: PredicateArgKind) {
        self.observed[cell.0].insert(kind);
    }

    fn observed(&self, cell: CellId) -> &BTreeSet<PredicateArgKind> {
        &self.observed[cell.0]
    }

    fn strict(&self, cell: CellId) -> BTreeSet<PredicateArgKind> {
        self.strict.get(&cell).cloned().unwrap_or_default()
    }

    /// The loop binding `binder` iterated `collection`: its kinds are
    /// the collection's element kinds.
    fn iterated(&mut self, collection: CellId, binder: CellId) {
        let kinds = self.observed(binder).clone();
        if !kinds.is_empty() {
            self.elements.entry(collection).or_default().extend(kinds);
        }
    }

    /// A parameter's contract from its cell.
    fn contract(&self, cell: CellId) -> ParamKind {
        let observed = self.observed(cell);
        if observed.len() == 1
            && observed.contains(&PredicateArgKind::Collection)
            && let Some(elements) = self.elements.get(&cell)
        {
            return ParamKind::Collection(Box::new(project(elements)));
        }
        project(observed)
    }
}

/// One name in a scope: the kind inferred so far, and the cell its
/// observations go to.
#[derive(Debug, Clone)]
struct Slot {
    inferred: InferredKind,
    cell: CellId,
}

/// Variable name -> inferred kind, for one invariant, derived claim,
/// or transformation body.
#[derive(Debug, Default, Clone)]
pub(crate) struct KindEnv {
    bindings: HashMap<Var, Slot>,
}

impl KindEnv {
    /// A variable's current inferred kind; `UnknownOrAny` if unseen.
    pub(crate) fn lookup(&self, name: &Var) -> InferredKind {
        self.bindings
            .get(name)
            .map(|slot| slot.inferred.clone())
            .unwrap_or(InferredKind::UnknownOrAny)
    }

    fn cell(&self, name: &Var) -> Option<CellId> {
        self.bindings.get(name).map(|slot| slot.cell)
    }

    fn names(&self) -> impl Iterator<Item = &Var> {
        self.bindings.keys()
    }

    fn slot_mut(&mut self, name: &Var, cells: &mut Cells) -> &mut Slot {
        self.bindings.entry(name.clone()).or_insert_with(|| Slot {
            inferred: InferredKind::UnknownOrAny,
            cell: cells.fresh(),
        })
    }

    /// Observe a variable at a kind: refine if compatible, else return
    /// the conflict as `(previous, new)`. A concrete kind is also
    /// recorded in the variable's cell.
    pub(crate) fn observe(
        &mut self,
        name: &Var,
        observed: InferredKind,
        cells: &mut Cells,
    ) -> Result<(), (PredicateArgKind, PredicateArgKind)> {
        let cell = self.slot_mut(name, cells).cell;
        if let InferredKind::Known(kind) = &observed {
            cells.record(cell, kind.clone());
        }
        self.refine(name, observed, cells)
    }

    /// Refine without recording, where the position says nothing about
    /// the kind the name must carry: an equality, or a `let`'s own name.
    pub(crate) fn refine(
        &mut self,
        name: &Var,
        observed: InferredKind,
        cells: &mut Cells,
    ) -> Result<(), (PredicateArgKind, PredicateArgKind)> {
        let slot = self.slot_mut(name, cells);
        let existing = std::mem::replace(&mut slot.inferred, InferredKind::UnknownOrAny);
        match existing.refine(observed) {
            Ok(refined) => {
                slot.inferred = refined;
                Ok(())
            }
            Err(conflict) => {
                slot.inferred = InferredKind::Known(conflict.0.clone());
                Err(conflict)
            }
        }
    }

    /// `let name = of`: both names share one cell from here on.
    fn alias(&mut self, name: &Var, of: &Var, cells: &mut Cells) {
        let cell = self.slot_mut(of, cells).cell;
        let inferred = self.lookup(name);
        self.bindings.insert(name.clone(), Slot { inferred, cell });
    }

    /// A new binding of `name`: a cell of its own. The inferred kind
    /// stays, so a rebinding still refines against the earlier one.
    fn rebind(&mut self, name: &Var, cells: &mut Cells) {
        let inferred = self.lookup(name);
        let cell = cells.fresh();
        self.bindings.insert(name.clone(), Slot { inferred, cell });
    }
}

/// The variables bound at a point in the walk. A variable can have a
/// known kind without being bound, e.g. one matched inside a `require`,
/// whose bindings do not export.
#[derive(Debug, Default, Clone)]
pub(crate) struct BoundEnv {
    bound: HashSet<Var>,
    /// Names an earlier `or` bound in some branches and not others. The
    /// runtime keeps whichever branch matched, so a later match on one
    /// would filter after one branch and bind afresh after another.
    partial: HashSet<Var>,
}

impl BoundEnv {
    fn bind(&mut self, name: &Var) {
        self.partial.remove(name);
        self.bound.insert(name.clone());
    }

    fn is_partial(&self, name: &Var) -> bool {
        self.partial.contains(name)
    }

    /// The names bound after branches walked from `before`: those every
    /// branch bound. A name some branch bound and another did not is
    /// partial from here on.
    fn after_branches(before: &BoundEnv, branches: Vec<BoundEnv>) -> BoundEnv {
        let mut partial = before.partial.clone();
        let mut bound: Option<HashSet<Var>> = None;
        for branch in branches {
            partial.extend(branch.partial);
            partial.extend(branch.bound.iter().cloned());
            bound = Some(match bound {
                None => branch.bound,
                Some(mut acc) => {
                    acc.retain(|v| branch.bound.contains(v));
                    acc
                }
            });
        }
        let bound = bound.unwrap_or_else(|| before.bound.clone());
        partial.retain(|v| !bound.contains(v));
        BoundEnv { bound, partial }
    }

    /// The names bound here, in every branch or in some, and not in `before`.
    fn new_since(&self, before: &BoundEnv) -> impl Iterator<Item = &Var> {
        self.bound
            .iter()
            .chain(&self.partial)
            .filter(|v| !before.is_bound(v) && !before.is_partial(v))
    }

    fn is_bound(&self, name: &Var) -> bool {
        self.bound.contains(name)
    }

    /// The bound names, for carrying kind evidence back out of a
    /// proposition that exports nothing.
    fn names(&self) -> impl Iterator<Item = &Var> {
        self.bound.iter()
    }
}

/// Kinds and bound names, cloned together at scope boundaries, so one
/// walk does both kind inference and unbound-variable detection.
#[derive(Debug, Default, Clone)]
struct Scope {
    kinds: KindEnv,
    bound: BoundEnv,
    /// Windows an earlier `require` or conjunct has bounded, as (until,
    /// from) cells, so a `periods` grid over them has a size the rule
    /// fixes.
    windows: Vec<(CellId, CellId)>,
}

impl Scope {
    fn new() -> Self {
        Self::default()
    }

    /// Bind a loop's name: its own, whatever the name meant outside.
    fn bind_fresh(&mut self, name: &Var, cells: &mut Cells) {
        self.bound.bind(name);
        self.kinds.rebind(name, cells);
    }
}

/// Whether a reference binds its variables or consumes them. A claim
/// matched against state (`require`, `bind`, an invariant body, a
/// `forall` source, an `exists` body) binds them (`Match`). `admit`,
/// `retract`, `emit`, and a `value` lookup's keys need them bound
/// (`Use`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefMode {
    Match,
    Use,
}

/// The static-check visitor: the declared vocabularies, the current
/// `ValidationContext`, and the errors so far. The [`Scope`] is passed
/// separately because it is cloned at scope boundaries.
struct CheckCtx<'a> {
    predicates: HashMap<&'a str, &'a PredicateDecl>,
    intents: HashMap<&'a str, &'a crate::IntentDecl>,
    definitions: HashMap<&'a str, &'a crate::Definition>,
    /// Inferred call signature per definition, computed callees-first
    /// before any caller body is walked.
    definition_sigs: HashMap<String, DefinitionSig>,
    /// Predicates a `derived` declaration computes. Rules read admitted
    /// claims only, so a rule naming one is an error.
    derived_heads: std::collections::BTreeSet<&'a str>,
    /// Invariant names the discipline lowering produced, so a finding
    /// inside one can be attributed to the declaration instead.
    generated_invariants: std::collections::BTreeSet<String>,
    context: ValidationContext,
    errors: Vec<ValidationError>,
    cells: Cells,
    /// Each transformation's input contract, read off its parameters'
    /// cells after the walk.
    param_kinds: BTreeMap<String, Vec<(Var, ParamKind)>>,
    /// The transformation being walked, for what its parameters declare.
    transformation: Option<&'a Transformation>,
    sum_seeds: HashMap<*const ValueExpr, SumSeed>,
    supposed: Option<Supposed<'a>>,
}

/// A name taken as bound just before one proposition, as a claim pattern
/// put there would bind it.
#[derive(Clone)]
struct Supposed<'a> {
    at: &'a Prop,
    name: &'a Var,
    kind: InferredKind,
    /// The cell its uses went to on the last walk of `at`.
    cell: Option<CellId>,
}

/// Whether a name a valid rule leaves unbound at a proposition could be
/// bound before it.
pub(crate) enum OneName {
    Fits,
    /// A quantifier has the name as its own.
    InUse,
    /// No one kind fits every use. The kinds the uses have.
    Kinds(Vec<PredicateArgKind>),
}

/// Ask the checker itself, so the answer is what the author would get.
pub(crate) fn one_name(program: &Program, at: &Prop, name: &Var) -> OneName {
    let suppose = |kind| {
        check_supposing(
            program,
            Some(Supposed {
                at,
                name,
                kind,
                cell: None,
            }),
        )
    };
    let (open, kinds) = suppose(InferredKind::UnknownOrAny);
    if open
        .errors
        .iter()
        .any(|e| matches!(e, ValidationError::QuantifierNameInUse { .. }))
    {
        return OneName::InUse;
    }
    // An `or` lets each branch take a name of open kind as its own, and a
    // name a claim binds has one kind, so each is tried.
    let fits = if kinds.is_empty() {
        open.errors.is_empty()
    } else {
        kinds.iter().any(|kind| {
            suppose(InferredKind::Known(kind.clone()))
                .0
                .errors
                .is_empty()
        })
    };
    if fits {
        OneName::Fits
    } else {
        OneName::Kinds(kinds)
    }
}

/// Inferred call signature of a definition: each parameter's kind,
/// every kind the body used it as, and whether the body binds it. A
/// parameter the body binds may arrive unbound. One the body only uses
/// (a date in a comparator, say), or uses before it binds it, must arrive
/// bound at every call, as the runtime requires.
struct DefinitionSig {
    param_kinds: Vec<InferredKind>,
    param_observed: Vec<BTreeSet<PredicateArgKind>>,
    /// Per parameter, the kinds the body used it as where another kind
    /// raises: see `Cells::strict`.
    param_strict: Vec<BTreeSet<PredicateArgKind>>,
    generator: Vec<bool>,
    /// Per parameter, whether the body uses it, when it arrives free,
    /// before anything in the body binds it.
    read_first: Vec<bool>,
    /// Per parameter, whether the body leaves it ambiguous when it arrives
    /// free: some branches of an `or` bind it and a later match reads it.
    ambiguous_free: Vec<bool>,
    /// Per parameter, whether a `xor` in the body binds it when it arrives
    /// free.
    xor_free: Vec<bool>,
    /// The kind of the figure a value body yields; `None` for a
    /// condition.
    result: Option<InferredKind>,
}

/// An `or` keeps no kind for what its branches refine. A parameter every
/// use in the body observed as one kind has that kind.
fn agreed_kinds(observed: &[BTreeSet<PredicateArgKind>]) -> Vec<InferredKind> {
    observed
        .iter()
        .map(|kinds| match kinds.iter().next() {
            Some(kind) if kinds.len() == 1 => InferredKind::Known(kind.clone()),
            _ => InferredKind::UnknownOrAny,
        })
        .collect()
}

/// What one checker run found.
pub(crate) struct Checked {
    pub(crate) errors: Vec<ValidationError>,
    /// Per transformation, each parameter's [`ParamKind`] in
    /// declaration order. Meaningful only when `errors` is empty.
    pub(crate) param_kinds: crate::validate::Contracts,
    /// The empty-case seed each `Sum` node's target kind gives, keyed by
    /// the node's address in the programme that was checked. Valid only
    /// while that programme is neither moved nor rebuilt; the seed
    /// lowering stamps from it within one call.
    pub(crate) sum_seeds: HashMap<*const ValueExpr, SumSeed>,
}

/// The names of a predicate this derived claim could fill: its keys, then
/// its values. Empty when a name repeats, since no predicate can declare
/// it twice and a key's field may be called anything.
fn fields_to_declare(derived: &crate::ir::DerivedClaim) -> Vec<String> {
    let names: Vec<String> = (derived.keys.iter().map(ToString::to_string))
        .chain(derived.values.iter().map(|value| value.name.clone()))
        .collect();
    let distinct: BTreeSet<&String> = names.iter().collect();
    if distinct.len() < names.len() {
        return Vec::new();
    }
    names
}

/// Run the static checks over the whole programme. Returns every
/// problem found (empty means it passes) and the transformations' input
/// contracts, which the same walk observes. Definitions are walked
/// first, then invariants, transformations, and derived claims, so the
/// order of diagnostics is predictable.
pub(crate) fn check_program(program: &Program) -> Checked {
    check_supposing(program, None).0
}

/// [`check_program`], and the kinds a supposed name was used as.
fn check_supposing<'a>(
    program: &'a Program,
    supposed: Option<Supposed<'a>>,
) -> (Checked, Vec<PredicateArgKind>) {
    let mut cx = CheckCtx {
        transformation: None,
        derived_heads: program
            .derived_claims
            .iter()
            .map(|d| d.predicate.as_str())
            .collect(),
        generated_invariants: program
            .invariants
            .iter()
            .filter(|i| i.origin != crate::ir::InvariantOrigin::Authored)
            .map(|i| i.name.to_string())
            .collect(),
        predicates: program
            .predicates
            .iter()
            .map(|d| (d.name.as_str(), d))
            .collect(),
        intents: program
            .intents
            .iter()
            .map(|d| (d.name.as_str(), d))
            .collect(),
        definitions: program
            .definitions
            .iter()
            .map(|d| (d.name.as_str(), d))
            .collect(),
        definition_sigs: HashMap::new(),
        // Reassigned per top-level item below; this placeholder is
        // never the context of an emitted error.
        context: ValidationContext::Invariant {
            name: String::new(),
        },
        errors: Vec::new(),
        cells: Cells::default(),
        param_kinds: BTreeMap::new(),
        sum_seeds: HashMap::new(),
        supposed,
    };

    // Definitions first, callees before callers, so every call site
    // checks against an inferred signature. `validate_program` already
    // rejected cycles; `unwrap_or_default` covers direct calls on cyclic
    // IR.
    let definition_order =
        crate::definitions::definition_topo_order(&program.definitions).unwrap_or_default();
    for i in definition_order {
        let def = &program.definitions[i];
        cx.context = ValidationContext::Definition {
            name: def.name.to_string(),
        };
        // Bodies are context-free: no `actor` (pass it as a call
        // argument) and no `pre(...)` (wrap the call instead), so a
        // definition means the same thing in a gate as in an invariant.
        if body_mentions(&def.body, Term::Actor) {
            let context = cx.context.clone();
            cx.errors
                .push(ValidationError::ActorNotAvailable { context });
        }
        if body_mentions(&def.body, Term::DecidedAt) {
            let context = cx.context.clone();
            cx.errors
                .push(ValidationError::DecisionTimeNotAvailable { context });
        }
        if def.parameters.iter().any(|p| p.as_str() == DECIDED_AT) {
            cx.errors.push(ValidationError::DecisionTimeAsName {
                context: cx.context.clone(),
                what: "a parameter".into(),
            });
        }
        if body_mentions_pre(&def.body) {
            let context = cx.context.clone();
            cx.errors.push(ValidationError::PreNotAvailable { context });
        }
        // A condition that calls itself is checked against its own
        // signature, which is not known yet. A first walk, its errors
        // discarded, takes each parameter's kind from the claims the
        // body reads; the real walk below then holds the call to itself
        // to that. Its shape rules already make every branch bind every
        // parameter, and the call to itself binds what it is passed.
        let recursive = crate::recursion::calls_itself(def);
        if recursive && let crate::ir::DefinitionBody::Prop(body) = &def.body {
            let arity = def.parameters.len();
            cx.definition_sigs.insert(
                def.name.to_string(),
                DefinitionSig {
                    param_kinds: vec![InferredKind::UnknownOrAny; arity],
                    param_observed: vec![BTreeSet::new(); arity],
                    param_strict: vec![BTreeSet::new(); arity],
                    generator: vec![true; arity],
                    read_first: vec![false; arity],
                    ambiguous_free: vec![false; arity],
                    xor_free: vec![false; arity],
                    result: None,
                },
            );
            let mut first = Scope::new();
            for param in &def.parameters {
                first.bound.bind(param);
                let _ = first
                    .kinds
                    .observe(param, InferredKind::UnknownOrAny, &mut cx.cells);
            }
            let kept = std::mem::take(&mut cx.errors);
            cx.walk_prop(body, &mut first);
            cx.errors = kept;
            let param_observed: Vec<BTreeSet<PredicateArgKind>> = def
                .parameters
                .iter()
                .map(|p| {
                    first
                        .kinds
                        .cell(p)
                        .map(|c| cx.cells.observed(c).clone())
                        .unwrap_or_default()
                })
                .collect();
            let param_kinds = agreed_kinds(&param_observed);
            let param_strict = def
                .parameters
                .iter()
                .map(|p| {
                    first
                        .kinds
                        .cell(p)
                        .map(|c| cx.cells.strict(c))
                        .unwrap_or_default()
                })
                .collect();
            cx.definition_sigs.insert(
                def.name.to_string(),
                DefinitionSig {
                    param_kinds,
                    param_observed,
                    param_strict,
                    generator: vec![true; arity],
                    read_first: vec![false; arity],
                    ambiguous_free: vec![false; arity],
                    xor_free: vec![false; arity],
                    result: None,
                },
            );
        }
        // Probe walk: which parameters does the body bind? Parameters
        // start unbound and the probe's errors are discarded. A figure's
        // parameters are inputs only, so none is a generator.
        let generator: Vec<bool> = match &def.body {
            crate::ir::DefinitionBody::Prop(_) if recursive => vec![true; def.parameters.len()],
            crate::ir::DefinitionBody::Prop(body) => {
                let mut probe = Scope::new();
                let kept = std::mem::take(&mut cx.errors);
                cx.walk_prop(body, &mut probe);
                cx.errors = kept;
                def.parameters
                    .iter()
                    .map(|p| probe.bound.is_bound(p))
                    .collect()
            }
            crate::ir::DefinitionBody::Value(_) => vec![false; def.parameters.len()],
        };
        // Which branches bind a parameter, and whether the body uses it
        // first, depend on the body alone and not on whether the others
        // are bound, so one probe per parameter, with only that one free,
        // finds each that a call may not leave free. A condition that
        // calls itself binds every parameter in every branch, so none is
        // ambiguous; its call to itself is held to what the last round
        // found, until a round finds nothing more.
        let arity = def.parameters.len();
        let mut read_first = vec![false; arity];
        let mut ambiguous_free = vec![false; arity];
        let mut xor_free = vec![false; arity];
        if let crate::ir::DefinitionBody::Prop(body) = &def.body {
            loop {
                let before = (read_first.clone(), xor_free.clone());
                for (free, name) in def.parameters.iter().enumerate() {
                    if !generator[free] {
                        continue;
                    }
                    let mut probe = Scope::new();
                    for param in def.parameters.iter().filter(|p| *p != name) {
                        probe.bound.bind(param);
                    }
                    let kept = std::mem::take(&mut cx.errors);
                    cx.walk_prop(body, &mut probe);
                    let probed = std::mem::replace(&mut cx.errors, kept);
                    read_first[free] = probed.iter().any(|e| {
                        matches!(e, ValidationError::UnboundVariable { variable, .. }
                            if variable == name.as_str())
                    });
                    ambiguous_free[free] = !recursive
                        && probed
                            .iter()
                            .any(|e| matches!(e, ValidationError::BoundInSomeBranches { .. }));
                    xor_free[free] = probed.iter().any(|e| {
                        matches!(e, ValidationError::XorBindsName { variable, .. }
                            if variable == name.as_str())
                    });
                }
                if !recursive || (&read_first, &xor_free) == (&before.0, &before.1) {
                    break;
                }
                if let Some(sig) = cx.definition_sigs.get_mut(def.name.as_str()) {
                    sig.read_first.clone_from(&read_first);
                    sig.xor_free.clone_from(&xor_free);
                }
            }
        }
        // Real walk: parameters arrive bound and untyped, like
        // transformation parameters, so kinds refine on use.
        let mut scope = Scope::new();
        for param in &def.parameters {
            scope.bound.bind(param);
            let _ = scope
                .kinds
                .observe(param, InferredKind::UnknownOrAny, &mut cx.cells);
        }
        let result = match &def.body {
            crate::ir::DefinitionBody::Prop(body) => {
                cx.walk_prop(body, &mut scope);
                None
            }
            crate::ir::DefinitionBody::Value(body) => {
                let kind = cx.infer_value(body, &mut scope);
                if matches!(kind, InferredKind::UnknownOrAny) {
                    cx.errors.push(ValidationError::DefinitionKindUnknown {
                        definition: def.name.to_string(),
                    });
                }
                Some(kind)
            }
        };
        for param in &def.parameters {
            if !occurs_in_body(param, &def.body) {
                cx.errors.push(ValidationError::ParameterNotReferenced {
                    definition: def.name.to_string(),
                    parameter: param.to_string(),
                });
            }
        }
        let param_observed: Vec<BTreeSet<PredicateArgKind>> = def
            .parameters
            .iter()
            .map(|p| {
                scope
                    .kinds
                    .cell(p)
                    .map(|c| cx.cells.observed(c).clone())
                    .unwrap_or_default()
            })
            .collect();
        // A condition that calls itself is an `or` at its root, so its
        // callers are held to the same kinds its call to itself is.
        let param_kinds = if recursive {
            agreed_kinds(&param_observed)
        } else {
            def.parameters
                .iter()
                .map(|p| scope.kinds.lookup(p))
                .collect()
        };
        let param_strict = def
            .parameters
            .iter()
            .map(|p| {
                scope
                    .kinds
                    .cell(p)
                    .map(|c| cx.cells.strict(c))
                    .unwrap_or_default()
            })
            .collect();
        cx.definition_sigs.insert(
            def.name.to_string(),
            DefinitionSig {
                param_kinds,
                param_observed,
                param_strict,
                generator,
                read_first,
                ambiguous_free,
                xor_free,
                result,
            },
        );
    }

    for inv in &program.invariants {
        cx.context = ValidationContext::Invariant {
            name: inv.name.to_string(),
        };
        if prop_mentions(&inv.body, Term::Actor) {
            let context = cx.context.clone();
            cx.errors
                .push(ValidationError::ActorNotAvailable { context });
        }
        if prop_mentions(&inv.body, Term::DecidedAt) {
            let context = cx.context.clone();
            cx.errors
                .push(ValidationError::DecisionTimeNotAvailable { context });
        }
        if let Some(target) = &inv.totality_for {
            match program.predicates.iter().find(|d| &d.name == target) {
                None => cx.errors.push(ValidationError::UnknownTotalityTarget {
                    invariant: inv.name.to_string(),
                    predicate: target.to_string(),
                }),
                Some(decl)
                    if decl.disciplines.iter().any(|d| {
                        matches!(d, crate::ir::Discipline::EffectiveBy { partial: true, .. })
                    }) =>
                {
                    cx.errors.push(ValidationError::PartialContradictsTotality {
                        predicate: target.to_string(),
                        invariant: inv.name.to_string(),
                    });
                }
                Some(_) => {}
            }
        }
        let mut scope = Scope::new();
        cx.walk_prop(&inv.body, &mut scope);
    }

    for transformation in &program.transformations {
        cx.errors.extend(rows::declaration_errors(transformation));
        cx.transformation = Some(transformation);
        let mut scope = Scope::new();
        // Parameters arrive bound and untyped, so their kind refines on
        // first use.
        // A declared kind is observed before the body, so every use
        // refines against it and the contract starts from it. `Any`
        // declared refines nothing but is recorded, so a parameter the
        // body never uses is polymorphic rather than unconstrained.
        for (i, param) in transformation.parameters.iter().enumerate() {
            scope.bound.bind(param);
            let declared = transformation
                .declared_kinds
                .get(i)
                .and_then(Option::as_ref)
                .map(DeclaredKind::kind);
            let entry = match declared {
                Some(PredicateArgKind::Any) | None => InferredKind::UnknownOrAny,
                Some(kind) => InferredKind::Known(kind.clone()),
            };
            let _ = scope.kinds.observe(param, entry, &mut cx.cells);
            if declared == Some(&PredicateArgKind::Any) {
                let cell = scope.kinds.slot_mut(param, &mut cx.cells).cell;
                cx.cells.record(cell, PredicateArgKind::Any);
            }
        }
        // The contract reads these cells after the walk: a parameter
        // rebound by a `let` keeps its input contract on the cell it
        // entered with.
        let param_cells: Vec<Option<CellId>> = transformation
            .parameters
            .iter()
            .map(|p| scope.kinds.cell(p))
            .collect();
        // A duplicate name within one transformation would make a
        // refusal ambiguous. Two transformations may share a gate name.
        let mut seen: HashSet<&RuleName> = HashSet::new();
        for (index, stmt) in transformation.body.iter().enumerate() {
            let mut names = Vec::new();
            collect_rule_names(stmt, &mut names);
            for name in names {
                if !seen.insert(name) {
                    cx.errors.push(ValidationError::DuplicateRuleName {
                        context: ValidationContext::Transformation {
                            name: transformation.name.to_string(),
                            statement: Some(index),
                        },
                        name: name.to_string(),
                    });
                }
            }
        }

        if transformation
            .parameters
            .iter()
            .any(|p| p.as_str() == DECIDED_AT)
        {
            cx.errors.push(ValidationError::DecisionTimeAsName {
                context: ValidationContext::Transformation {
                    name: transformation.name.to_string(),
                    statement: None,
                },
                what: "a parameter".into(),
            });
        }

        // The context carries the statement index so a finding points
        // at its statement. Inside a nested `for`, the top-level index.
        for (index, stmt) in transformation.body.iter().enumerate() {
            cx.context = ValidationContext::Transformation {
                name: transformation.name.to_string(),
                statement: Some(index),
            };
            decision_time_misuse(stmt, &cx.context, &mut cx.errors);
            cx.errors
                .extend(rows::use_errors(transformation, stmt, &cx.context));
            cx.walk_stmt(stmt, &mut scope);
        }

        // A parameter inferred as CalendarSpan can never be supplied,
        // since no transition argument may carry a span. Checked after
        // the walk so later refinements count.
        for param in &transformation.parameters {
            if scope.kinds.lookup(param) == InferredKind::Known(PredicateArgKind::CalendarSpan) {
                cx.errors
                    .push(ValidationError::CalendarSpanEscapesExpression {
                        place: format!(
                            "parameter `{param}` (no transition argument may carry a span; \
                             write the span as a literal in the body)"
                        ),
                        context: ValidationContext::Transformation {
                            name: transformation.name.to_string(),
                            statement: None,
                        },
                    });
            }
        }

        let contract = transformation
            .parameters
            .iter()
            .zip(param_cells)
            .map(|(param, cell)| {
                let kind = match (transformation.declared_kind(param), cell) {
                    (Some(DeclaredKind::Rows(fields)), _) => ParamKind::Rows(fields.clone()),
                    (_, Some(cell)) => cx.cells.contract(cell),
                    (_, None) => ParamKind::Unconstrained,
                };
                (param.clone(), kind)
            })
            .collect();
        cx.param_kinds
            .insert(transformation.name.to_string(), contract);
    }

    for derived in &program.derived_claims {
        cx.context = ValidationContext::DerivedClaim {
            predicate: derived.predicate.to_string(),
        };
        // Disciplines are promises about governed state. A derived
        // output is replaced wholesale on refresh, so it can keep none.
        // Refused at the declaration, where the author wrote the clause.
        if let Some(decl) = cx.predicates.get(derived.predicate.as_str()).copied()
            && !decl.disciplines.is_empty()
        {
            cx.errors.push(ValidationError::DisciplineOnDerived {
                predicate: derived.predicate.to_string(),
            });
        }
        if prop_mentions(&derived.domain, Term::Actor)
            || derived
                .values
                .iter()
                .any(|v| value_mentions(&v.expr, Term::Actor))
        {
            let context = cx.context.clone();
            cx.errors
                .push(ValidationError::ActorNotAvailable { context });
        }
        if prop_mentions(&derived.domain, Term::DecidedAt)
            || derived
                .values
                .iter()
                .any(|v| value_mentions(&v.expr, Term::DecidedAt))
        {
            let context = cx.context.clone();
            cx.errors
                .push(ValidationError::DecisionTimeNotAvailable { context });
        }
        // Values run once per distinct key tuple, with only the keys
        // bound. So values are inferred in a scope holding just the keys,
        // and a use of another domain variable gets the not-a-key error.
        let mut scope = Scope::new();
        cx.walk_prop(&derived.domain, &mut scope);
        let mut value_scope = Scope::new();
        for key in &derived.keys {
            if scope.bound.is_bound(key) {
                value_scope.bound.bind(key);
            }
            let kind = scope.kinds.lookup(key);
            let _ = value_scope.kinds.observe(key, kind, &mut cx.cells);
        }
        let before_values = cx.errors.len();
        let value_kinds: Vec<InferredKind> = derived
            .values
            .iter()
            .map(|v| cx.infer_value(&v.expr, &mut value_scope))
            .collect();
        for error in &mut cx.errors[before_values..] {
            if let ValidationError::UnboundVariable { variable, context } = error
                && scope.bound.is_bound(&Var::from(variable.as_str()))
            {
                *error = ValidationError::DerivedValueNotAKey {
                    variable: std::mem::take(variable),
                    context: context.clone(),
                };
            }
        }
        // A derived output may never be a span.
        for (i, kind) in value_kinds.iter().enumerate() {
            if *kind == InferredKind::Known(PredicateArgKind::CalendarSpan) {
                let context = cx.context.clone();
                cx.errors
                    .push(ValidationError::CalendarSpanEscapesExpression {
                        place: format!("derived value #{i} of `{}`", derived.predicate),
                        context,
                    });
            }
        }

        // Output is `predicate(keys.., values..)`: declared, with arity
        // keys + values, and each position of its declared kind.
        let Some(decl) = cx.predicates.get(derived.predicate.as_str()).copied() else {
            let context = cx.context.clone();
            cx.errors.push(ValidationError::Undeclared {
                vocabulary: VocabularyKind::Predicate,
                name: derived.predicate.to_string(),
                context,
                fields: fields_to_declare(derived),
            });
            continue;
        };
        let output_arity = derived.keys.len() + derived.values.len();
        if decl.args.len() != output_arity {
            let context = cx.context.clone();
            cx.errors.push(ValidationError::ArityMismatch {
                vocabulary: VocabularyKind::Predicate,
                name: derived.predicate.to_string(),
                expected: decl.args.len(),
                actual: output_arity,
                context,
            });
        }
        for (value, column) in derived
            .values
            .iter()
            .zip(&decl.args[derived.keys.len().min(decl.args.len())..])
        {
            if value.name != column.name {
                let context = cx.context.clone();
                cx.errors.push(ValidationError::DerivedValueOutOfPlace {
                    value: value.name.clone(),
                    predicate: derived.predicate.to_string(),
                    column: column.name.clone(),
                    context,
                });
            }
        }
        let n = output_arity.min(decl.args.len());
        for position in 0..n {
            let actual = if position < derived.keys.len() {
                // The value scope may have refined a key's kind since the
                // domain walk, so it knows more.
                value_scope.kinds.lookup(&derived.keys[position])
            } else {
                value_kinds[position - derived.keys.len()].clone()
            };
            let expected = decl.args[position].kind.clone();
            if let InferredKind::Known(actual_kind) = actual
                && !kinds_compatible(&expected, &actual_kind)
            {
                let context = cx.context.clone();
                cx.errors.push(ValidationError::ArgKindMismatch {
                    vocabulary: VocabularyKind::Predicate,
                    name: derived.predicate.to_string(),
                    position,
                    expected,
                    actual: actual_kind,
                    context,
                });
            }
        }
    }

    let kinds = cx
        .supposed
        .and_then(|s| s.cell)
        .map(|cell| {
            let concrete = |k: &&PredicateArgKind| **k != PredicateArgKind::Any;
            cx.cells
                .observed(cell)
                .iter()
                .filter(concrete)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let checked = Checked {
        errors: cx.errors,
        param_kinds: cx.param_kinds,
        sum_seeds: cx.sum_seeds,
    };
    (checked, kinds)
}

impl CheckCtx<'_> {
    /// Walk a proposition. `And`, `Implies`, and `Pre` thread the scope;
    /// `Or` branches each walk a clone. Claims here bind their variables.
    fn walk_prop(&mut self, prop: &Prop, scope: &mut Scope) {
        if self
            .supposed
            .as_ref()
            .is_some_and(|s| std::ptr::eq(s.at, prop))
        {
            self.walk_supposed(prop, scope.clone());
        }
        match prop {
            Prop::Claim { predicate, args } => {
                // A claim naming a definition means call resolution was
                // skipped (hand-built IR). Say so, not just "undeclared".
                if self.definitions.contains_key(predicate.as_str()) {
                    self.report(|context| ValidationError::UnresolvedDefinitionCall {
                        name: predicate.to_string(),
                        context,
                    });
                } else {
                    self.check_predicate_ref(predicate.as_str(), args, RefMode::Match, scope);
                }
            }
            Prop::Defined { name, args } => {
                self.check_defined_call(name.as_str(), args, scope);
            }
            Prop::And(items) => {
                // Conjuncts thread the scope forward: each branch
                // sees bindings and refinements from earlier ones. A
                // conjunct that bounds a window bounds a grid in a
                // later conjunct, as a `require` does for a body.
                for item in items {
                    self.walk_prop(item, scope);
                    if let Some(bound) = grid::window_bound(item)
                        && let (Some(until), Some(from)) =
                            (scope.kinds.cell(bound.until), scope.kinds.cell(bound.from))
                    {
                        scope.windows.push((until, from));
                    }
                }
            }
            Prop::Or(items) => {
                // Each branch starts from the same scope, as at runtime.
                // A name bound in every branch is bound after the `or`.
                // A kind holds after it only where every branch gave an
                // outer name that same kind: a branch that leaves the
                // name alone can hold whatever it is, so a kind one
                // branch alone refines is dropped. Dropping can only miss
                // an error, never invent one.
                let mut branches = Vec::with_capacity(items.len());
                let mut agreed: Option<HashMap<Var, PredicateArgKind>> = None;
                for item in items {
                    let mut branch = scope.clone();
                    self.walk_prop(item, &mut branch);
                    let kinds: HashMap<Var, PredicateArgKind> = scope
                        .kinds
                        .names()
                        .filter_map(|name| match branch.kinds.lookup(name) {
                            InferredKind::Known(kind) => Some((name.clone(), kind)),
                            InferredKind::UnknownOrAny => None,
                        })
                        .collect();
                    agreed = Some(match agreed {
                        None => kinds,
                        Some(mut acc) => {
                            acc.retain(|name, kind| kinds.get(name) == Some(kind));
                            acc
                        }
                    });
                    branches.push(branch.bound);
                }
                scope.bound = BoundEnv::after_branches(&scope.bound, branches);
                for (name, kind) in agreed.into_iter().flatten() {
                    // Every branch refined from this scope's kind without
                    // conflict, so refining it here cannot conflict.
                    let _ = scope
                        .kinds
                        .refine(&name, InferredKind::Known(kind), &mut self.cells);
                }
            }
            Prop::Xor(left, right) => {
                // Asked as `(a or b) and not (a and b)`: a name an operand
                // binds would be a value by the second time, and make the
                // operands other questions. Each operand counts alone, and
                // so does a name only some of its branches bind.
                let mut names = BTreeSet::new();
                for operand in [left, right] {
                    let mut own = scope.clone();
                    self.walk_prop(operand, &mut own);
                    names.extend(own.bound.new_since(&scope.bound).cloned());
                }
                for name in names {
                    self.report(|context| ValidationError::XorBindsName {
                        variable: name.to_string(),
                        context,
                        through: None,
                    });
                    // Refused once, whatever reads it afterwards.
                    scope.bound.bind(&name);
                }
            }
            Prop::Pre(inner) => {
                self.walk_prop(inner, scope);
            }
            Prop::Not(inner) => {
                self.walk_closed(scope, |cx, scoped| cx.walk_prop(inner, scoped));
            }
            Prop::Implies { left, right } => {
                self.walk_closed(scope, |cx, scoped| {
                    // The antecedent's bindings reach the consequent; a
                    // window bound there does not. A window beyond it
                    // would make the rule vacuous, not broken.
                    let windows = scoped.windows.clone();
                    cx.walk_prop(left, scoped);
                    scoped.windows = windows;
                    cx.walk_prop(right, scoped);
                });
            }
            // Declaring a quantifier's name does not bind it: at runtime
            // only the body, or `forall`'s source, gives it a value.
            Prop::Exists { binding, body } => {
                self.refuse_name_in_use(scope, binding, "exists");
                self.walk_closed(scope, |cx, scoped| cx.walk_prop(body, scoped));
            }
            Prop::Forall {
                binding,
                source,
                body,
            } => {
                self.refuse_name_in_use(scope, binding, "forall");
                self.walk_closed(scope, |cx, scoped| {
                    cx.walk_prop(source, scoped);
                    cx.walk_prop(body, scoped);
                    if let Prop::In(_, ValueExpr::Term(Term::Var(collection))) = source.as_ref()
                        && let (Some(over), Some(each)) =
                            (scoped.kinds.cell(collection), scoped.kinds.cell(binding))
                    {
                        cx.cells.iterated(over, each);
                    }
                });
            }
            Prop::Compare {
                op,
                domain,
                left,
                right,
            } => {
                match domain {
                    // The decimal domain has two flavours: bare decimals
                    // and quantities (`Decimal[U]`). Both operands must
                    // share one.
                    OrderedDomain::Decimal => {
                        self.check_decimal_domain_operands(left, right, *op, scope);
                    }
                    OrderedDomain::Date | OrderedDomain::Timestamp | OrderedDomain::Duration => {
                        self.check_temporal_domain_operands(left, right, *op, *domain, scope);
                    }
                }
            }
            Prop::Eq(left, right) => {
                self.check_equality_operands(left, right, "=", scope);
            }
            Prop::Neq(left, right) => {
                self.check_equality_operands(left, right, "!=", scope);
            }
            Prop::In(element, collection) => {
                // `In` binds an unbound element to each item, or filters
                // on a bound one; either way it is bound afterwards. The
                // collection must be bound and a Collection.
                if let Term::Var(name) = element {
                    self.bind_match(scope, name);
                    let _ = scope
                        .kinds
                        .observe(name, InferredKind::UnknownOrAny, &mut self.cells);
                }
                match collection {
                    ValueExpr::Term(Term::Var(name)) => {
                        self.use_var(scope, name);
                        self.observe_or_report(
                            scope,
                            name,
                            InferredKind::Known(PredicateArgKind::Collection),
                        );
                        if let Term::Var(each) = element
                            && let Some(cell) = scope.kinds.cell(name)
                            && let Some(kind) = self.cells.generated.get(&cell).cloned()
                        {
                            self.observe_or_report(scope, each, InferredKind::Known(kind));
                        }
                    }
                    ValueExpr::Term(Term::Wildcard) => {}
                    // A grid: its own checks (kinds, a literal step, a
                    // bound before it), and the element is an instant.
                    grid @ ValueExpr::Call { .. } if grid::grid_call(grid).is_some() => {
                        let _ = self.infer_value(grid, scope);
                        if let Term::Var(each) = element {
                            self.observe_or_report(
                                scope,
                                each,
                                InferredKind::Known(PredicateArgKind::Timestamp),
                            );
                        }
                    }
                    ValueExpr::Term(other) => {
                        if let InferredKind::Known(actual) = term_kind(other)
                            && !kinds_compatible(&PredicateArgKind::Collection, &actual)
                        {
                            self.report(|context| ValidationError::OperandKindMismatch {
                                operator: "in",
                                expected: PredicateArgKind::Collection,
                                actual,
                                suggestion: None,
                                context,
                            });
                        }
                    }
                    // Hand-built IR: the parser never produces another
                    // shape, and no walker is proven over one.
                    ValueExpr::Arith { .. }
                    | ValueExpr::Sum { .. }
                    | ValueExpr::Extremum { .. }
                    | ValueExpr::ValueOf { .. }
                    | ValueExpr::Cond { .. }
                    | ValueExpr::Call { .. }
                    | ValueExpr::Defined { .. } => {
                        self.report(|context| ValidationError::InSourceShape { context })
                    }
                }
            }
        }
    }

    /// Walk the supposed proposition with its name bound first.
    fn walk_supposed(&mut self, prop: &Prop, mut scope: Scope) {
        let Some(mut supposed) = self.supposed.take() else {
            return;
        };
        scope.bind_fresh(supposed.name, &mut self.cells);
        self.refine_or_report(&mut scope, supposed.name, supposed.kind.clone());
        supposed.cell = scope.kinds.cell(supposed.name);
        self.walk_prop(prop, &mut scope);
        self.supposed = Some(supposed);
    }

    /// Walk a proposition that answers yes or no and exports nothing,
    /// so names it binds are gone afterwards. Kind evidence about a
    /// name bound before it does carry out (`Member(who)` pins
    /// `who: Subject`); dropping it would let later uses refine the
    /// name to a contradictory kind.
    fn walk_closed(&mut self, scope: &mut Scope, walk: impl FnOnce(&mut Self, &mut Scope)) {
        let mut scoped = scope.clone();
        walk(self, &mut scoped);
        // Refine only: the walk's observations already sit in the cells
        // the clone shares, and a shadowing binder's must stay its own.
        let entry_bound: Vec<Var> = scope.bound.names().cloned().collect();
        for name in entry_bound {
            let refined = scoped.kinds.lookup(&name);
            if matches!(refined, InferredKind::Known(_)) {
                self.refine_or_report(scope, &name, refined);
            }
        }
    }

    /// Walk a statement, threading the scope as the runtime does:
    ///
    /// - `Require` walks a clone: its matches do not export, and what it
    ///   says of the kinds of names bound before it does.
    /// - `BindOne` walks the live scope (its matches bind).
    /// - `Let` / `LetNewSubject` bind their name.
    /// - `Assert` / `Retract` / `Emit` consume args (`Use` mode).
    /// - `For` consumes the collection and binds the loop variable
    ///   in a scoped clone.
    /// - `If` walks its condition in a clone and each branch in a clone.
    fn walk_stmt(&mut self, stmt: &Stmt, scope: &mut Scope) {
        match stmt {
            Stmt::Require { prop, .. } => {
                self.walk_closed(scope, |cx, scoped| cx.walk_prop(prop, scoped));
                for conjunct in grid::conjuncts(prop) {
                    if let Some(bound) = grid::window_bound(conjunct)
                        && let (Some(until), Some(from)) =
                            (scope.kinds.cell(bound.until), scope.kinds.cell(bound.from))
                    {
                        scope.windows.push((until, from));
                    }
                }
            }
            Stmt::BindOne { prop, .. } => {
                self.walk_prop(prop, scope);
            }
            Stmt::Let { name, value } => {
                let value_kind = self.infer_value(value, scope);
                scope.bound.bind(name);
                // A new binding: the aliased name's cell when the value
                // is just that name, otherwise a cell of its own. The
                // name itself is not a kind-bearing position.
                match value {
                    ValueExpr::Term(Term::Var(of)) => scope.kinds.alias(name, of, &mut self.cells),
                    ValueExpr::Term(_)
                    | ValueExpr::Arith { .. }
                    | ValueExpr::Sum { .. }
                    | ValueExpr::Extremum { .. }
                    | ValueExpr::ValueOf { .. }
                    | ValueExpr::Cond { .. }
                    | ValueExpr::Call { .. }
                    | ValueExpr::Defined { .. } => scope.kinds.rebind(name, &mut self.cells),
                }
                self.refine_or_report(scope, name, value_kind);
                if let Some(element) = self.generated_element(value, scope)
                    && let Some(cell) = scope.kinds.cell(name)
                {
                    self.cells.generated.insert(cell, element);
                }
            }
            Stmt::LetNewSubject { name } => {
                scope.bound.bind(name);
                scope.kinds.rebind(name, &mut self.cells);
                self.observe_or_report(scope, name, InferredKind::Known(PredicateArgKind::Subject));
            }
            Stmt::Assert(claim) => {
                self.check_predicate_ref(
                    claim.predicate.as_str(),
                    &claim.args,
                    RefMode::Use,
                    scope,
                );
            }
            Stmt::Retract { predicate, args } => {
                self.check_predicate_ref(predicate.as_str(), args, RefMode::Use, scope);
            }
            Stmt::For {
                binding,
                collection,
                body,
            } => {
                self.check_operand_kind(collection, PredicateArgKind::Collection, "for", scope);
                // A clone, so loop bindings do not leak out. The binding
                // is the loop's own name, as in `forall`.
                let mut scoped = scope.clone();
                let fields = self
                    .transformation
                    .and_then(|t| rows::declared_rows(t, collection));
                if let Some(problem) = rows::loop_problem(
                    binding,
                    &fmt_value(collection, FormatContext::DIAGNOSTIC),
                    fields,
                ) {
                    self.errors.push(ValidationError::RowLoop {
                        problem,
                        context: self.context.clone(),
                    });
                }
                match binding {
                    LoopBinding::Item(name) => {
                        scoped.bind_fresh(name, &mut self.cells);
                        if let Some(element) = self.generated_element(collection, scope) {
                            self.observe_or_report(&mut scoped, name, InferredKind::Known(element));
                        }
                    }
                    LoopBinding::Row(places) => {
                        for (i, name) in places.iter().enumerate() {
                            let Some(name) = name else { continue };
                            scoped.bind_fresh(name, &mut self.cells);
                            if let Some(field) = fields.and_then(|f| f.get(i)) {
                                let kind = InferredKind::Known(field.kind.clone());
                                self.observe_or_report(&mut scoped, name, kind);
                            }
                        }
                    }
                }
                for inner in body {
                    self.walk_stmt(inner, &mut scoped);
                }
                if let ValueExpr::Term(Term::Var(over)) = collection
                    && let LoopBinding::Item(binding) = binding
                    && let (Some(over), Some(each)) =
                        (scope.kinds.cell(over), scoped.kinds.cell(binding))
                {
                    self.cells.iterated(over, each);
                }
            }
            Stmt::ForEach {
                predicate,
                args,
                body,
            } => {
                // The pattern binds as a `bind`'s does, for the body
                // alone: a clone, so nothing leaks out.
                let mut scoped = scope.clone();
                self.check_predicate_ref(predicate.as_str(), args, RefMode::Match, &mut scoped);
                for inner in body {
                    self.walk_stmt(inner, &mut scoped);
                }
            }
            Stmt::If {
                when,
                then,
                otherwise,
            } => {
                // The condition exports nothing, and each branch binds
                // for itself alone.
                let mut condition = scope.clone();
                self.walk_prop(when, &mut condition);
                for branch in [then, otherwise] {
                    let mut scoped = scope.clone();
                    for inner in branch {
                        self.walk_stmt(inner, &mut scoped);
                    }
                }
            }
            Stmt::Emit(intent) => {
                self.check_intent_ref(intent.name.as_str(), &intent.args, RefMode::Use, scope);
            }
        }
    }

    /// Check that a value-shaped operand evaluates to the expected
    /// kind. A bare variable is a use: it must be bound, and its
    /// kind refines toward `expected`. Anything else infers its
    /// kind and emits `OperandKindMismatch` on disagreement.
    fn check_operand_kind(
        &mut self,
        operand: &ValueExpr,
        expected: PredicateArgKind,
        operator: &'static str,
        scope: &mut Scope,
    ) {
        if let ValueExpr::Term(Term::Var(name)) = operand {
            self.use_var(scope, name);
            self.observe_strict(scope, name, expected);
            return;
        }
        // A variable inside `abs(...)` refines too, so
        // `abs(d) <cmp> duration(...)` pins `d` to Duration.
        self.refine_through_abs(operand, &expected, scope);
        self.record_expected(operand, &expected, scope);
        let inferred = self.infer_value(operand, scope);
        if let InferredKind::Known(actual) = inferred
            && !kinds_compatible(&expected, &actual)
        {
            self.report(|context| ValidationError::OperandKindMismatch {
                operator,
                expected,
                actual,
                suggestion: None,
                context,
            });
        }
    }

    /// Both operands of a `Date`/`Timestamp`/`Duration` comparison. Both
    /// are judged first; if either is refused, nothing is inferred, so
    /// the healthy side gets no spurious later conflict. A refused bare
    /// variable is an operand mismatch naming the comparator that would
    /// order it, not a variable-kind conflict. In a clean pair, unknown
    /// operands refine to the domain's kind (so `on_or_before` pins a
    /// free parameter to Date).
    fn check_temporal_domain_operands(
        &mut self,
        left: &ValueExpr,
        right: &ValueExpr,
        op: CompareOp,
        domain: OrderedDomain,
        scope: &mut Scope,
    ) {
        let expected = match domain {
            // Never called with Decimal; mapped anyway to stay
            // panic-free.
            OrderedDomain::Decimal => PredicateArgKind::Decimal,
            OrderedDomain::Date => PredicateArgKind::Date,
            OrderedDomain::Timestamp => PredicateArgKind::Timestamp,
            OrderedDomain::Duration => PredicateArgKind::Duration,
        };
        let l_refused = self.judge_ordered_operand(left, op, domain, &expected, scope);
        let r_refused = self.judge_ordered_operand(right, op, domain, &expected, scope);
        if l_refused || r_refused {
            return;
        }
        for operand in [left, right] {
            if let ValueExpr::Term(Term::Var(name)) = operand {
                self.observe_strict(scope, name, expected.clone());
            } else {
                // `abs(gap) no_longer_than allowed` pins `gap` to Duration.
                self.refine_through_abs(operand, &expected, scope);
                self.record_expected(operand, &expected, scope);
            }
        }
    }

    /// One temporal operand: report a known kind the domain does not
    /// order, naming the comparator that would, and return whether it
    /// was refused. Refines nothing.
    fn judge_ordered_operand(
        &mut self,
        operand: &ValueExpr,
        op: CompareOp,
        domain: OrderedDomain,
        expected: &PredicateArgKind,
        scope: &mut Scope,
    ) -> bool {
        let inferred = if let ValueExpr::Term(Term::Var(name)) = operand {
            self.use_var(scope, name);
            scope.kinds.lookup(name)
        } else {
            self.infer_value(operand, scope)
        };
        if let InferredKind::Known(actual) = inferred
            && !domain.admits(&actual)
        {
            let suggestion = comparator_suggestion(op, &actual);
            self.report(|context| ValidationError::OperandKindMismatch {
                operator: compare_token(op, domain),
                expected: expected.clone(),
                actual,
                suggestion,
                context,
            });
            return true;
        }
        false
    }

    /// Refine the variable inside an `abs(...)` operand toward `expected`,
    /// when abs preserves that kind (decimal, quantity, duration), so
    /// `abs(x) <= 10` pins `x` to Decimal. Anything else is left alone.
    fn refine_through_abs(
        &mut self,
        operand: &ValueExpr,
        expected: &PredicateArgKind,
        scope: &mut Scope,
    ) {
        if !matches!(
            operand,
            ValueExpr::Call {
                builtin: Builtin::Abs,
                ..
            }
        ) || !expected.is_signed()
        {
            return;
        }
        // Peel nested `abs(abs(x))` down to the variable.
        let mut cur = operand;
        while let ValueExpr::Call {
            builtin: Builtin::Abs,
            args,
        } = cur
            && let [inner] = args.as_slice()
        {
            cur = inner;
        }
        if let ValueExpr::Term(Term::Var(name)) = cur {
            self.observe_or_report(scope, name, InferredKind::Known(expected.clone()));
        }
    }

    /// Record, for the contract only, that the variables an expected kind
    /// reaches through kind-transparent shapes are used as that kind: the
    /// operands of `abs`, `min` and `max`, the branches of `if`, a lookup's
    /// default. `min(p, q) <= 10` needs two decimals from the caller
    /// whatever the checker can prove about them, so the contract says
    /// so. The inferred kinds are untouched, so validation does not
    /// change.
    fn record_expected(&mut self, operand: &ValueExpr, expected: &PredicateArgKind, scope: &Scope) {
        match operand {
            ValueExpr::Term(Term::Var(name)) => {
                if let Some(cell) = scope.kinds.cell(name) {
                    self.cells.record(cell, expected.clone());
                }
            }
            ValueExpr::Call {
                builtin: Builtin::Abs | Builtin::Min | Builtin::Max,
                args,
            } => {
                for arg in args {
                    self.record_expected(arg, expected, scope);
                }
            }
            ValueExpr::Cond {
                then, otherwise, ..
            } => {
                self.record_expected(then, expected, scope);
                self.record_expected(otherwise, expected, scope);
            }
            ValueExpr::ValueOf {
                default: Some(default),
                ..
            } => self.record_expected(default, expected, scope),
            // A literal, `actor` or a wildcard binds nothing; arithmetic,
            // a sum, an extremum and the remaining builtins decide their
            // own operand kinds, which the walk observes where it checks
            // them.
            ValueExpr::Term(_)
            | ValueExpr::Arith { .. }
            | ValueExpr::Sum { .. }
            | ValueExpr::Extremum { .. }
            | ValueExpr::ValueOf { default: None, .. }
            | ValueExpr::Call { .. }
            | ValueExpr::Defined { .. } => {}
        }
    }

    /// One operand of a decimal-domain comparison, plus whether it was
    /// refused. An unknown variable's flavour is decided later from the
    /// other operand. A known kind that is neither a decimal nor a
    /// quantity is reported once and treated as unknown from then on.
    fn infer_decimal_domain_operand(
        &mut self,
        operand: &ValueExpr,
        op: CompareOp,
        scope: &mut Scope,
    ) -> (InferredKind, bool) {
        let inferred = if let ValueExpr::Term(Term::Var(name)) = operand {
            self.use_var(scope, name);
            scope.kinds.lookup(name)
        } else {
            self.infer_value(operand, scope)
        };
        if let InferredKind::Known(actual) = &inferred
            && !OrderedDomain::Decimal.admits(actual)
        {
            let suggestion = comparator_suggestion(op, actual);
            self.report(|context| ValidationError::OperandKindMismatch {
                operator: compare_token(op, OrderedDomain::Decimal),
                expected: PredicateArgKind::Decimal,
                actual: actual.clone(),
                suggestion,
                context,
            });
            return (InferredKind::UnknownOrAny, true);
        }
        (inferred, false)
    }

    /// Both operands of a decimal-domain comparison: two bare decimals,
    /// or two quantities of the same unit. A known side refines an
    /// unknown variable to match (`settled <= due` gives `settled` the
    /// unit of `due`); two unknowns default to bare decimal.
    fn check_decimal_domain_operands(
        &mut self,
        left: &ValueExpr,
        right: &ValueExpr,
        op: CompareOp,
        scope: &mut Scope,
    ) {
        let operator = compare_token(op, OrderedDomain::Decimal);
        let (l, l_refused) = self.infer_decimal_domain_operand(left, op, scope);
        let (r, r_refused) = self.infer_decimal_domain_operand(right, op, scope);
        // A refused comparison infers nothing, or the healthy side would
        // pick up spurious conflicts later.
        if l_refused || r_refused {
            return;
        }
        let refine =
            |this: &mut Self, operand: &ValueExpr, kind: PredicateArgKind, scope: &mut Scope| {
                if let ValueExpr::Term(Term::Var(name)) = operand {
                    this.observe_strict(scope, name, kind);
                } else {
                    // `abs(x) <= 10` pins `x` to Decimal.
                    this.refine_through_abs(operand, &kind, scope);
                    this.record_expected(operand, &kind, scope);
                }
            };
        match (l, r) {
            (InferredKind::Known(a), InferredKind::Known(b)) => {
                if kinds_compatible(&a, &b) {
                    // Variables still refine toward the more specific
                    // side (`Any` loses to a literal's kind).
                    let specific = more_specific(a, b);
                    refine(self, left, specific.clone(), scope);
                    refine(self, right, specific, scope);
                } else {
                    self.report(|context| ValidationError::OperandKindMismatch {
                        operator,
                        expected: a,
                        actual: b,
                        suggestion: None,
                        context,
                    });
                }
            }
            (InferredKind::Known(k), InferredKind::UnknownOrAny) => {
                refine(self, right, k, scope);
            }
            (InferredKind::UnknownOrAny, InferredKind::Known(k)) => {
                refine(self, left, k, scope);
            }
            (InferredKind::UnknownOrAny, InferredKind::UnknownOrAny) => {
                refine(self, left, PredicateArgKind::Decimal, scope);
                refine(self, right, PredicateArgKind::Decimal, scope);
            }
        }
    }

    /// Strict equality, for `Eq` and `Neq`. Two known kinds must be
    /// compatible; a bare variable refines to the other side's kind.
    /// `Subject == Decimal` is an error, never a coercion.
    fn check_equality(
        &mut self,
        left: EqualityOperand<'_>,
        right: EqualityOperand<'_>,
        operator: &'static str,
        scope: &mut Scope,
    ) {
        self.unify_value_kinds(
            left,
            right,
            scope,
            Recording::RefineOnly,
            |l, r, context| ValidationError::EqualityKindMismatch {
                operator,
                left: l,
                right: r,
                context,
            },
        );
    }

    /// Unify two value kinds, for equality and for a conditional's
    /// branches: check compatibility, keep the more specific kind, and
    /// refine bare variables. Each caller supplies its own `mismatch`
    /// error and says whether the refinement is also an observation: a
    /// conditional's branches share one kind, so a branch variable is
    /// used as the other branch's kind; an equality relates values of
    /// any kind, so it only refines. Returns the combined kind.
    fn unify_value_kinds(
        &mut self,
        left: EqualityOperand<'_>,
        right: EqualityOperand<'_>,
        scope: &mut Scope,
        recording: Recording,
        mismatch: impl FnOnce(PredicateArgKind, PredicateArgKind, ValidationContext) -> ValidationError,
    ) -> InferredKind {
        let combined = match (left.0, right.0) {
            (InferredKind::Known(l), InferredKind::Known(r)) => {
                if !kinds_compatible(&l, &r) {
                    self.report(|context| mismatch(l, r, context));
                    None
                } else {
                    Some(InferredKind::Known(more_specific(l, r)))
                }
            }
            (k @ InferredKind::Known(_), InferredKind::UnknownOrAny)
            | (InferredKind::UnknownOrAny, k @ InferredKind::Known(_)) => Some(k),
            (InferredKind::UnknownOrAny, InferredKind::UnknownOrAny) => None,
        };
        if let Some(refined) = &combined {
            for name in [left.1, right.1].into_iter().flatten() {
                match recording {
                    Recording::Observe => self.observe_or_report(scope, name, refined.clone()),
                    Recording::RefineOnly => self.refine_or_report(scope, name, refined.clone()),
                }
            }
        }
        combined.unwrap_or(InferredKind::UnknownOrAny)
    }

    fn check_equality_operands(
        &mut self,
        left: &ValueExpr,
        right: &ValueExpr,
        operator: &'static str,
        scope: &mut Scope,
    ) {
        // `infer_value` use-checks a bare-variable operand.
        let left_op = (self.infer_value(left, scope), value_var_name(left));
        let right_op = (self.infer_value(right, scope), value_var_name(right));
        self.check_equality(left_op, right_op, operator, scope);
    }

    /// Infer the kind of a value expression. A bare variable is a use
    /// (must be bound); literals carry their kind; `Arith` follows the
    /// arithmetic rule matrix; `Sum` walks its body in a cloned scope and
    /// yields a decimal, duration, or quantity; `ValueOf` yields the
    /// declared kind of the extracted slot.
    fn infer_value(&mut self, expr: &ValueExpr, scope: &mut Scope) -> InferredKind {
        match expr {
            ValueExpr::Term(term) => {
                if let Term::Var(name) = term {
                    self.use_var(scope, name);
                }
                // A wildcard has no value, and patterns hold theirs as
                // bare `Term`s, so this is a value position. Reported once
                // per context, since a node can be inferred twice.
                if matches!(term, Term::Wildcard) {
                    let error = ValidationError::WildcardAsValue {
                        context: self.context.clone(),
                    };
                    if !self.errors.contains(&error) {
                        self.errors.push(error);
                    }
                    return InferredKind::UnknownOrAny;
                }
                resolved_term_kind(term, &scope.kinds)
            }
            // The condition walks a clone (its bindings do not export,
            // like `require`). The branches infer in the outer scope and
            // must unify; any kind is allowed, since selecting is not
            // ordering.
            ValueExpr::Cond {
                when,
                then,
                otherwise,
            } => {
                self.walk_closed(scope, |cx, scoped| cx.walk_prop(when, scoped));
                let then_op = (self.infer_value(then, scope), value_var_name(then));
                let otherwise_op = (
                    self.infer_value(otherwise, scope),
                    value_var_name(otherwise),
                );
                self.unify_value_kinds(
                    then_op,
                    otherwise_op,
                    scope,
                    Recording::Observe,
                    |t, o, context| ValidationError::CondBranchKindMismatch {
                        then_kind: t,
                        otherwise_kind: o,
                        context,
                    },
                )
            }
            ValueExpr::Arith { op, left, right } => {
                let operator = arith_token(*op);
                // Every operator goes through the rule matrix. With both
                // sides known, the matrix decides, and a missing rule is
                // an authoring-time error.
                let l = self.infer_value(left, scope);
                let r = self.infer_value(right, scope);
                match (l, r) {
                    (InferredKind::Known(a), InferredKind::Known(b)) => {
                        match arith_result_kind(*op, &a, &b) {
                            Some(kind) => InferredKind::Known(kind),
                            None => {
                                self.report(|context| ValidationError::NoArithRule {
                                    operator,
                                    left: a,
                                    right: b,
                                    context,
                                });
                                InferredKind::UnknownOrAny
                            }
                        }
                    }
                    // One side known: if exactly one rule fits, a bare
                    // variable on the other side is refined (`tendered_at
                    // + turn_time` makes `turn_time` a Duration). If
                    // several fit (`Timestamp - x`), nothing is assumed.
                    (InferredKind::Known(k), InferredKind::UnknownOrAny) => {
                        match arith_unique_counterpart(*op, &k, true) {
                            Some((expected, result)) => {
                                self.check_operand_kind(right, expected, operator, scope);
                                InferredKind::Known(result)
                            }
                            None => InferredKind::UnknownOrAny,
                        }
                    }
                    (InferredKind::UnknownOrAny, InferredKind::Known(k)) => {
                        match arith_unique_counterpart(*op, &k, false) {
                            Some((expected, result)) => {
                                self.check_operand_kind(left, expected, operator, scope);
                                InferredKind::Known(result)
                            }
                            None => InferredKind::UnknownOrAny,
                        }
                    }
                    // Both unknown: Mul / Div / Mod default to bare
                    // decimal, since a unit cannot come from nothing.
                    // Add / Sub stay unrefined.
                    _ if matches!(op, ArithOp::Mul | ArithOp::Div | ArithOp::Mod) => {
                        self.check_operand_kind(left, PredicateArgKind::Decimal, operator, scope);
                        self.check_operand_kind(right, PredicateArgKind::Decimal, operator, scope);
                        InferredKind::Known(PredicateArgKind::Decimal)
                    }
                    _ => InferredKind::UnknownOrAny,
                }
            }
            ValueExpr::Extremum { op, value, body } => {
                // Body first, in a clone, as `Sum` does.
                let mut scoped = scope.clone();
                self.walk_prop(body, &mut scoped);
                if let Term::Var(name) = value {
                    self.use_var(&scoped, name);
                }
                let resolved = resolved_term_kind(value, &scoped.kinds);
                // An extremum yields a member, so it has the member's
                // kind, which must be ordered.
                if let InferredKind::Known(actual) = resolved {
                    if !actual.is_ordered() {
                        self.report(|context| ValidationError::UnorderedExtremum {
                            op: op.as_str(),
                            actual: actual.clone(),
                            context,
                        });
                        return InferredKind::UnknownOrAny;
                    }
                    return InferredKind::Known(actual);
                }
                InferredKind::UnknownOrAny
            }
            ValueExpr::Sum { value, body, seed } => {
                // Body first, in a clone, so its bindings do not leak.
                // The target is inferred in that scope, with the body's
                // bindings in force.
                let mut scoped = scope.clone();
                self.walk_prop(body, &mut scoped);
                let resolved = self.infer_value(value, &mut scoped);
                // The empty sum is the typed zero of the target's kind, a
                // decimal where nothing decides it. Any other known kind
                // cannot be summed. The expected seed comes from this
                // inference alone, never from the node's own seed, which
                // the hash leaves out.
                let (expected, result) = match resolved {
                    InferredKind::Known(PredicateArgKind::Any) | InferredKind::UnknownOrAny => {
                        (SumSeed::Decimal, PredicateArgKind::Decimal)
                    }
                    InferredKind::Known(kind) => match kind.sum_seed() {
                        Some(seed) => (seed, kind),
                        None => {
                            self.report(|context| ValidationError::OperandKindMismatch {
                                operator: "sum",
                                expected: PredicateArgKind::Decimal,
                                actual: kind,
                                suggestion: None,
                                context,
                            });
                            return InferredKind::Known(PredicateArgKind::Decimal);
                        }
                    },
                };
                self.sum_seeds
                    .insert(std::ptr::from_ref(expr), expected.clone());
                if *seed != expected {
                    // A node under arithmetic is inferred twice, so an
                    // identical diagnostic is kept once; two like sums in
                    // one rule share it.
                    let error = ValidationError::SumSeedNotFaithful {
                        found: seed.clone(),
                        expected,
                        context: self.context.clone(),
                    };
                    if !self.errors.contains(&error) {
                        self.errors.push(error);
                    }
                }
                InferredKind::Known(result)
            }
            ValueExpr::ValueOf {
                predicate,
                args,
                extract,
                default,
            } => {
                // A lookup consumes its key arguments (the wildcard
                // marks the extracted value, not a binding).
                self.check_predicate_ref(predicate.as_str(), args, RefMode::Use, scope);
                if !matches!(args.get(*extract), Some(Term::Wildcard)) {
                    self.report(|context| ValidationError::InvalidValueExtraction {
                        predicate: predicate.to_string(),
                        extract: *extract,
                        context,
                    });
                }
                let result_kind =
                    value_of_result_kind(predicate.as_str(), *extract, &self.predicates);
                if let Some(default_expr) = default {
                    let default_kind = self.infer_value(default_expr, scope);
                    // Either the value or the default is returned, so
                    // their kinds must agree.
                    if let (InferredKind::Known(expected), InferredKind::Known(actual)) =
                        (result_kind.clone(), default_kind)
                        && !kinds_compatible(&expected, &actual)
                    {
                        self.report(|context| ValidationError::OperandKindMismatch {
                            operator: "value default",
                            expected,
                            actual,
                            suggestion: None,
                            context,
                        });
                    }
                }
                result_kind
            }
            // Arity first, so a wrong count is one clear error rather
            // than a cascade about kinds.
            ValueExpr::Call { builtin, args } => {
                if !builtin.arity().accepts(args.len()) {
                    self.report(|context| ValidationError::BuiltinArity {
                        builtin: builtin.name(),
                        expected: builtin.arity(),
                        found: args.len(),
                        context,
                    });
                    for a in args {
                        let _ = self.infer_value(a, scope);
                    }
                    return InferredKind::UnknownOrAny;
                }
                self.infer_builtin(*builtin, args, scope)
            }
            ValueExpr::Defined { name, args } => {
                self.infer_defined_value(name.as_str(), args, scope)
            }
        }
    }

    /// A call to a figure: every argument is an input, used as the body
    /// used the parameter, and the call has the body's kind.
    fn infer_defined_value(
        &mut self,
        name: &str,
        args: &[ValueExpr],
        scope: &mut Scope,
    ) -> InferredKind {
        let Some(def) = self.definitions.get(name).copied() else {
            self.report(|context| ValidationError::Undeclared {
                vocabulary: VocabularyKind::Definition,
                name: name.into(),
                context,
                fields: Vec::new(),
            });
            for a in args {
                let _ = self.infer_value(a, scope);
            }
            return InferredKind::UnknownOrAny;
        };
        if def.body.as_value().is_none() {
            self.report(|context| ValidationError::DefinitionYieldsNoValue {
                name: name.into(),
                context,
            });
            for a in args {
                let _ = self.infer_value(a, scope);
            }
            return InferredKind::UnknownOrAny;
        }
        if def.parameters.len() != args.len() {
            self.report(|context| ValidationError::ArityMismatch {
                vocabulary: VocabularyKind::Definition,
                name: name.into(),
                expected: def.parameters.len(),
                actual: args.len(),
                context,
            });
        }
        // Absent only for cyclic IR, which `validate_program` rejects
        // first.
        let Some(sig) = self.definition_sigs.get(name) else {
            return InferredKind::UnknownOrAny;
        };
        let param_kinds = sig.param_kinds.clone();
        let param_observed = sig.param_observed.clone();
        let param_strict = sig.param_strict.clone();
        let result = sig.result.clone();
        let n = args.len().min(param_kinds.len());
        for (position, arg) in args.iter().take(n).enumerate() {
            let expected = param_kinds[position].clone();
            match (arg, expected) {
                (ValueExpr::Term(Term::Var(var_name)), expected) => {
                    self.use_var(scope, var_name);
                    let open = matches!(expected, InferredKind::UnknownOrAny);
                    self.observe_or_report(scope, var_name, expected);
                    if open {
                        self.check_raising_uses(scope, var_name, &param_strict[position]);
                    }
                    let cell = scope.kinds.slot_mut(var_name, &mut self.cells).cell;
                    for kind in &param_observed[position] {
                        self.cells.record(cell, kind.clone());
                    }
                    if !param_strict[position].is_empty() {
                        self.cells
                            .strict
                            .entry(cell)
                            .or_default()
                            .extend(param_strict[position].iter().cloned());
                    }
                }
                (arg, InferredKind::Known(kind)) => {
                    self.check_operand_kind(arg, kind, "a call", scope);
                }
                (arg, InferredKind::UnknownOrAny) => {
                    let _ = self.infer_value(arg, scope);
                }
            }
        }
        result.unwrap_or(InferredKind::UnknownOrAny)
    }

    /// The static rules of each builtin: what its arguments must be,
    /// what it yields, and which literal arguments are refused here
    /// rather than at runtime. Exhaustive over [`Builtin`], because the
    /// rules genuinely differ (`abs` keeps its operand's kind, `round`
    /// fixes one).
    fn infer_builtin(
        &mut self,
        builtin: Builtin,
        args: &[ValueExpr],
        scope: &mut Scope,
    ) -> InferredKind {
        match builtin {
            Builtin::Digest => {
                for (position, arg) in args.iter().enumerate() {
                    if let InferredKind::Known(PredicateArgKind::CalendarSpan) =
                        self.infer_value(arg, scope)
                    {
                        self.report(|context| ValidationError::DigestArgumentKind {
                            position: position + 1,
                            context,
                        });
                    }
                }
                InferredKind::Known(PredicateArgKind::Subject)
            }
            Builtin::DigestSet => {
                self.check_operand_kind(
                    &args[0],
                    PredicateArgKind::Collection,
                    "digest_set",
                    scope,
                );
                InferredKind::Known(PredicateArgKind::Subject)
            }
            Builtin::Abs => match self.infer_value(&args[0], scope) {
                // abs keeps a signed value's kind; other kinds are errors.
                InferredKind::Known(k) if k.is_signed() => InferredKind::Known(k),
                InferredKind::Known(kind) => {
                    self.report(|context| ValidationError::AbsKind { kind, context });
                    InferredKind::UnknownOrAny
                }
                InferredKind::UnknownOrAny => InferredKind::UnknownOrAny,
            },
            Builtin::Round
                if matches!(
                    self.infer_value(&args[0], scope),
                    InferredKind::Known(PredicateArgKind::Quantity(_))
                ) =>
            {
                // A quantity rounds by a quantum of its own unit.
                let InferredKind::Known(kind) = self.infer_value(&args[0], scope) else {
                    unreachable!("the guard matched a known quantity")
                };
                self.check_operand_kind(&args[1], kind.clone(), "round", scope);
                InferredKind::Known(kind)
            }
            Builtin::Round => {
                // Refines a bare variable to Decimal, accepts Any, and
                // reports other kinds as OperandKindMismatch.
                self.check_operand_kind(&args[0], PredicateArgKind::Decimal, "round", scope);
                self.check_operand_kind(&args[1], PredicateArgKind::Decimal, "round", scope);
                // A literal quantum must be positive; the runtime checks
                // a variable one.
                if let ValueExpr::Term(Term::Literal(Value::Decimal(d))) = &args[1]
                    && d.value() <= rust_decimal::Decimal::ZERO
                {
                    self.report(|context| ValidationError::RoundQuantumNotPositive {
                        quantum: d.to_string(),
                        context,
                    });
                }
                InferredKind::Known(PredicateArgKind::Decimal)
            }
            Builtin::PeriodIndex => {
                self.check_operand_kind(&args[0], PredicateArgKind::Date, "period_index", scope);
                self.check_operand_kind(
                    &args[1],
                    PredicateArgKind::CalendarSpan,
                    "period_index",
                    scope,
                );
                self.check_operand_kind(&args[2], PredicateArgKind::Date, "period_index", scope);
                // A literal zero span is refused here; the runtime checks
                // one passed in through a parameter.
                self.refuse_literal_zero_span(&args[1], "period_index");
                InferredKind::Known(PredicateArgKind::Decimal)
            }
            Builtin::PeriodStartOf => {
                self.check_operand_kind(&args[0], PredicateArgKind::Date, "period_start_of", scope);
                self.check_operand_kind(
                    &args[1],
                    PredicateArgKind::CalendarSpan,
                    "period_start_of",
                    scope,
                );
                self.check_operand_kind(
                    &args[2],
                    PredicateArgKind::Decimal,
                    "period_start_of",
                    scope,
                );
                self.refuse_literal_zero_span(&args[1], "period_start_of");
                // A literal fractional index is refused here; the runtime
                // checks a computed one.
                if let ValueExpr::Term(Term::Literal(Value::Decimal(d))) = &args[2]
                    && !d.value().is_integer()
                {
                    self.report(|context| ValidationError::PeriodIndexNotWhole {
                        index: d.to_string(),
                        context,
                    });
                }
                InferredKind::Known(PredicateArgKind::Date)
            }
            Builtin::Periods => {
                self.check_operand_kind(&args[0], PredicateArgKind::Timestamp, "periods", scope);
                self.check_operand_kind(&args[1], PredicateArgKind::Timestamp, "periods", scope);
                self.check_operand_kind(&args[2], PredicateArgKind::Duration, "periods", scope);
                if let ValueExpr::Term(Term::Literal(Value::Duration(step))) = &args[2]
                    && (step.is_zero() || step.is_negative())
                {
                    self.report(|context| ValidationError::PeriodSpanNotPositive {
                        builtin: "periods",
                        span: step.to_string(),
                        context,
                    });
                }
                let literal_step = matches!(&args[2], ValueExpr::Term(Term::Literal(_)));
                if !literal_step || !self.window_is_bounded(&args[0], &args[1], scope) {
                    let (from, until) = (render_operand(&args[0]), render_operand(&args[1]));
                    self.report(|context| ValidationError::PeriodsUnbounded {
                        from,
                        until,
                        context,
                    });
                }
                InferredKind::Known(PredicateArgKind::Collection)
            }
            // Both arguments of one kind, which is the result kind,
            // over the kinds `ordered_domain` allows.
            Builtin::Min | Builtin::Max => {
                let name = builtin.name();
                let left = self.infer_value(&args[0], scope);
                let right = self.infer_value(&args[1], scope);
                match (left, right) {
                    (InferredKind::Known(a), InferredKind::Known(b)) if a == b => {
                        self.ordered_domain(name, a)
                    }
                    (InferredKind::Known(a), InferredKind::Known(b)) => {
                        self.report(|context| ValidationError::OperandKindMismatch {
                            operator: name,
                            expected: a,
                            actual: b,
                            suggestion: None,
                            context,
                        });
                        InferredKind::UnknownOrAny
                    }
                    // One side known: the other must agree, so a bare
                    // variable refines (`min(x, 1.0)` makes `x` a decimal).
                    (InferredKind::Known(k), InferredKind::UnknownOrAny) => {
                        let resolved = self.ordered_domain(name, k);
                        if let InferredKind::Known(k) = &resolved {
                            self.check_operand_kind(&args[1], k.clone(), name, scope);
                        }
                        resolved
                    }
                    (InferredKind::UnknownOrAny, InferredKind::Known(k)) => {
                        let resolved = self.ordered_domain(name, k);
                        if let InferredKind::Known(k) = &resolved {
                            self.check_operand_kind(&args[0], k.clone(), name, scope);
                        }
                        resolved
                    }
                    _ => InferredKind::UnknownOrAny,
                }
            }
        }
    }

    /// The period builtins' span rule: a literal zero span is refused
    /// here by name; the runtime checks one passed in through a
    /// parameter.
    /// The element kind a collection expression holds by construction:
    /// a `periods` grid, or a name bound to one.
    fn generated_element(&self, collection: &ValueExpr, scope: &Scope) -> Option<PredicateArgKind> {
        match collection {
            ValueExpr::Call {
                builtin: Builtin::Periods,
                ..
            } => Some(PredicateArgKind::Timestamp),
            ValueExpr::Term(Term::Var(name)) => scope
                .kinds
                .cell(name)
                .and_then(|cell| self.cells.generated.get(&cell).cloned()),
            ValueExpr::Term(_)
            | ValueExpr::Arith { .. }
            | ValueExpr::Sum { .. }
            | ValueExpr::Extremum { .. }
            | ValueExpr::ValueOf { .. }
            | ValueExpr::Cond { .. }
            | ValueExpr::Call { .. }
            | ValueExpr::Defined { .. } => None,
        }
    }

    /// Whether a grid over `[from, until)` has a size the rule fixes: both
    /// edges literal, or both named and bounded by an earlier gate on the
    /// same two names (through any `let` alias, since cells are shared).
    fn window_is_bounded(&self, from: &ValueExpr, until: &ValueExpr, scope: &Scope) -> bool {
        match (from, until) {
            (ValueExpr::Term(Term::Literal(_)), ValueExpr::Term(Term::Literal(_))) => true,
            (ValueExpr::Term(Term::Var(from)), ValueExpr::Term(Term::Var(until))) => {
                match (scope.kinds.cell(until), scope.kinds.cell(from)) {
                    (Some(until), Some(from)) => scope.windows.contains(&(until, from)),
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn refuse_literal_zero_span(&mut self, span_arg: &ValueExpr, builtin: &'static str) {
        if let ValueExpr::Term(Term::Literal(Value::CalendarSpan(span))) = span_arg
            && span.months == 0
            && span.days == 0
        {
            self.report(|context| ValidationError::PeriodSpanNotPositive {
                builtin,
                span: span.to_string(),
                context,
            });
        }
    }

    /// The kinds `min`/`max` accept: those the language already orders,
    /// dates and timestamps included.
    ///
    /// Calendar spans are excluded: P1M against P30D has no answer
    /// without a date, so spans compare only for equality.
    fn ordered_domain(&mut self, builtin: &'static str, kind: PredicateArgKind) -> InferredKind {
        if kind.is_ordered() {
            return InferredKind::Known(kind);
        }
        self.report(|context| ValidationError::BuiltinKind {
            builtin,
            kind,
            context,
        });
        InferredKind::UnknownOrAny
    }

    /// Record an error at the current context.
    fn report(&mut self, error: impl FnOnce(ValidationContext) -> ValidationError) {
        let context = self.context.clone();
        self.errors.push(error(context));
    }

    /// A variable a match binds, or filters on when it is bound already.
    /// One an earlier `or` bound in some branches only is refused, since
    /// which of the two it does would depend on the branch that matched.
    fn bind_match(&mut self, scope: &mut Scope, name: &Var) {
        if scope.bound.is_partial(name) {
            self.report(|context| ValidationError::BoundInSomeBranches {
                variable: name.to_string(),
                context,
                through: None,
            });
        }
        scope.bound.bind(name);
    }

    /// A quantifier goes through values under a name of its own. One that
    /// has a value already is matched instead, so `forall` would ask about
    /// that value alone, and pass when the source does not hold it.
    fn refuse_name_in_use(&mut self, scope: &Scope, name: &Var, quantifier: &'static str) {
        if scope.bound.is_bound(name) || scope.bound.is_partial(name) {
            self.report(|context| ValidationError::QuantifierNameInUse {
                quantifier,
                variable: name.to_string(),
                context,
            });
        }
    }

    /// A variable used where a bound value is required. Flags
    /// `UnboundVariable` if nothing has bound it at this point.
    fn use_var(&mut self, scope: &Scope, name: &Var) {
        if !scope.bound.is_bound(name) {
            self.report(|context| ValidationError::UnboundVariable {
                variable: name.to_string(),
                context,
            });
        }
    }

    /// Check a predicate reference end to end: declared, right
    /// arity, then arg kinds (and, per `mode`, binding or use of
    /// its variable arguments).
    fn check_predicate_ref(
        &mut self,
        predicate: &str,
        args: &[Term],
        mode: RefMode,
        scope: &mut Scope,
    ) {
        self.check_reference(VocabularyKind::Predicate, predicate, args, mode, scope);
    }

    /// Check a definition call: declared, right arity, then each
    /// argument against the inferred signature. A parameter the body
    /// binds can bind an unbound argument; one it only uses, or uses
    /// first, needs its argument already bound, as at runtime.
    fn check_defined_call(&mut self, name: &str, args: &[Term], scope: &mut Scope) {
        let Some(def) = self.definitions.get(name).copied() else {
            self.report(|context| ValidationError::Undeclared {
                vocabulary: VocabularyKind::Definition,
                name: name.into(),
                context,
                fields: Vec::new(),
            });
            return;
        };
        if def.body.as_prop().is_none() {
            self.report(|context| ValidationError::DefinitionYieldsValue {
                name: name.into(),
                context,
            });
            return;
        }
        if def.parameters.len() != args.len() {
            self.report(|context| ValidationError::ArityMismatch {
                vocabulary: VocabularyKind::Definition,
                name: name.into(),
                expected: def.parameters.len(),
                actual: args.len(),
                context,
            });
        }
        // Absent only for cyclic IR, which `validate_program` rejects
        // first.
        let Some(sig) = self.definition_sigs.get(name) else {
            return;
        };
        let param_kinds = sig.param_kinds.clone();
        let param_observed = sig.param_observed.clone();
        let param_strict = sig.param_strict.clone();
        let generator = sig.generator.clone();
        let read_first = sig.read_first.clone();
        let ambiguous_free = sig.ambiguous_free.clone();
        let xor_free = sig.xor_free.clone();
        let n = args.len().min(param_kinds.len());
        // The runtime builds the whole frame from the caller's bindings,
        // so an argument an earlier one binds still arrives free.
        let free_on_entry: Vec<bool> = args
            .iter()
            .map(|arg| matches!(arg, Term::Var(v) if !scope.bound.is_bound(v)))
            .collect();
        for (position, arg) in args.iter().take(n).enumerate() {
            let expected = param_kinds[position].clone();
            match arg {
                Term::Var(var_name) => {
                    if ambiguous_free[position] && free_on_entry[position] {
                        self.report(|context| ValidationError::BoundInSomeBranches {
                            variable: var_name.to_string(),
                            context,
                            through: Some(format!(
                                "`{name}` as its parameter `{}`",
                                def.parameters[position]
                            )),
                        });
                    }
                    if xor_free[position] && free_on_entry[position] {
                        self.report(|context| ValidationError::XorBindsName {
                            variable: var_name.to_string(),
                            context,
                            through: Some(format!(
                                "`{name}` as its parameter `{}`",
                                def.parameters[position]
                            )),
                        });
                    }
                    if generator[position] {
                        self.bind_match(scope, var_name);
                    }
                    if free_on_entry[position] && (!generator[position] || read_first[position]) {
                        self.report(|context| ValidationError::UnboundVariable {
                            variable: var_name.to_string(),
                            context,
                        });
                    }
                    let open = matches!(expected, InferredKind::UnknownOrAny);
                    self.observe_or_report(scope, var_name, expected);
                    if open {
                        self.check_raising_uses(scope, var_name, &param_strict[position]);
                    }
                    // The argument is used as everything the body used
                    // the parameter as, branches included.
                    let cell = scope.kinds.slot_mut(var_name, &mut self.cells).cell;
                    for kind in &param_observed[position] {
                        self.cells.record(cell, kind.clone());
                    }
                    if !param_strict[position].is_empty() {
                        self.cells
                            .strict
                            .entry(cell)
                            .or_default()
                            .extend(param_strict[position].iter().cloned());
                    }
                }
                Term::Wildcard => {
                    if ambiguous_free[position] {
                        self.report(|context| ValidationError::BoundInSomeBranches {
                            variable: "_".into(),
                            context,
                            through: Some(format!(
                                "`{name}` as its parameter `{}`",
                                def.parameters[position]
                            )),
                        });
                    }
                    if xor_free[position] {
                        self.report(|context| ValidationError::XorBindsName {
                            variable: "_".into(),
                            context,
                            through: Some(format!(
                                "`{name}` as its parameter `{}`",
                                def.parameters[position]
                            )),
                        });
                    }
                    if !generator[position] || read_first[position] {
                        // The body needs a value here and a wildcard
                        // supplies none, as the runtime would report.
                        self.report(|context| ValidationError::UnboundVariable {
                            variable: def.parameters[position].to_string(),
                            context,
                        });
                    }
                }
                other @ (Term::Literal(_) | Term::Actor | Term::DecidedAt) => {
                    if let (InferredKind::Known(expected_kind), InferredKind::Known(actual_kind)) =
                        (expected, term_kind(other))
                        && !kinds_compatible(&expected_kind, &actual_kind)
                    {
                        self.report(|context| ValidationError::ArgKindMismatch {
                            vocabulary: VocabularyKind::Definition,
                            name: name.into(),
                            position,
                            expected: expected_kind,
                            actual: actual_kind,
                            context,
                        });
                    }
                }
            }
        }
    }

    /// Same, against the intent vocabulary; powers `Stmt::Emit`.
    fn check_intent_ref(&mut self, intent: &str, args: &[Term], mode: RefMode, scope: &mut Scope) {
        self.check_reference(VocabularyKind::Intent, intent, args, mode, scope);
    }

    /// Declared, arity, and argument checks for a reference in either
    /// vocabulary. `.copied()` releases the borrow of `self` before the
    /// `&mut self` argument walk.
    fn check_reference(
        &mut self,
        vocabulary: VocabularyKind,
        name: &str,
        args: &[Term],
        mode: RefMode,
        scope: &mut Scope,
    ) {
        // Nothing admits a derived predicate, so a rule reading one never
        // fires, and one writing it gives the name two sources. Refused
        // here, except inside a generated discipline invariant: the
        // clause behind it is already refused at the declaration.
        let generated_discipline_rule = matches!(
            &self.context,
            ValidationContext::Invariant { name } if self.generated_invariants.contains(name.as_str())
        );
        if vocabulary == VocabularyKind::Predicate
            && self.derived_heads.contains(name)
            && !generated_discipline_rule
        {
            self.report(|context| ValidationError::DerivedInRule {
                predicate: name.into(),
                context,
            });
        }
        let decl_args = match vocabulary {
            VocabularyKind::Predicate => self.predicates.get(name).copied().map(|d| &d.args),
            VocabularyKind::Intent => self.intents.get(name).copied().map(|d| &d.args),
            // Definition calls are checked by the `Prop::Defined` walk,
            // never here. If one arrives, it reports as Undeclared.
            VocabularyKind::Definition => None,
            // Rules naming a derived head are refused above as
            // DerivedInRule; if one arrives, it reports as Undeclared.
            VocabularyKind::Derived => None,
        };
        let Some(decl_args) = decl_args else {
            // Naming a definition here gets its own error: admit, retract,
            // and value need a claim, not a definition.
            if vocabulary == VocabularyKind::Predicate && self.definitions.contains_key(name) {
                self.report(|context| ValidationError::UnresolvedDefinitionCall {
                    name: name.into(),
                    context,
                });
            } else {
                self.report(|context| ValidationError::Undeclared {
                    vocabulary,
                    name: name.into(),
                    context,
                    fields: Vec::new(),
                });
            }
            return;
        };
        if decl_args.len() != args.len() {
            self.report(|context| ValidationError::ArityMismatch {
                vocabulary,
                name: name.into(),
                expected: decl_args.len(),
                actual: args.len(),
                context,
            });
        }
        // Arity is reported above; the kinds are checked over the
        // positions both sides have.
        for (position, (arg, decl_arg)) in args.iter().zip(decl_args).enumerate() {
            self.check_one_arg(
                vocabulary,
                name,
                position,
                arg,
                decl_arg.kind.clone(),
                mode,
                scope,
            );
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct input the caller already holds"
    )]
    fn check_one_arg(
        &mut self,
        vocabulary: VocabularyKind,
        name: &str,
        position: usize,
        arg: &Term,
        expected: PredicateArgKind,
        mode: RefMode,
        scope: &mut Scope,
    ) {
        // Spans are expression-only. Refuse one in any claim or intent
        // argument here, even in an `Any` slot, rather than on every
        // proposal at runtime.
        if matches!(resolved_term_kind(arg, &scope.kinds), InferredKind::Known(k) if k == PredicateArgKind::CalendarSpan)
        {
            self.report(|context| ValidationError::CalendarSpanEscapesExpression {
                place: format!("argument #{position} of {vocabulary} `{name}`"),
                context,
            });
            return;
        }
        let actual = term_kind(arg);
        if let Term::Var(var_name) = arg {
            match mode {
                RefMode::Match => self.bind_match(scope, var_name),
                RefMode::Use => self.use_var(scope, var_name),
            }
            if let Err((previous, new)) =
                scope
                    .kinds
                    .observe(var_name, InferredKind::Known(expected), &mut self.cells)
            {
                self.report(|context| ValidationError::VariableKindConflict {
                    variable: var_name.as_str().to_string(),
                    previous,
                    new,
                    context,
                });
            }
            // VariableKindConflict is the right diagnostic when the
            // variable already held an incompatible kind.
        } else if let InferredKind::Known(actual_kind) = actual
            && !kinds_compatible(&expected, &actual_kind)
        {
            self.report(|context| ValidationError::ArgKindMismatch {
                vocabulary,
                name: name.into(),
                position,
                expected,
                actual: actual_kind,
                context,
            });
        }
    }

    /// Observe `name` at `kind` in the scope's kind environment; on
    /// a refinement conflict, push a `VariableKindConflict`.
    fn observe_or_report(&mut self, scope: &mut Scope, name: &Var, kind: InferredKind) {
        if let Err((previous, new)) = scope.kinds.observe(name, kind, &mut self.cells) {
            self.report(|context| ValidationError::VariableKindConflict {
                variable: name.to_string(),
                previous,
                new,
                context,
            });
        }
    }

    /// An argument whose kind is already known, passed to a parameter the
    /// definition's body uses where another kind raises: in an ordered
    /// comparison, in arithmetic or in `round`. An `or` keeps no kind for
    /// what one branch alone refines, so the call's expected kind says
    /// nothing; but such a use of this argument is an error at decision,
    /// not a branch that fails. A claim position of another kind only
    /// fails to match, so it is not checked here. Checked, not refined: an
    /// argument whose kind is still open keeps the `or`'s latitude.
    fn check_raising_uses(
        &mut self,
        scope: &Scope,
        name: &Var,
        strict: &BTreeSet<PredicateArgKind>,
    ) {
        let InferredKind::Known(actual) = scope.kinds.lookup(name) else {
            return;
        };
        if let Some(new) = strict
            .iter()
            .find(|k| !kinds_compatible(k, &actual))
            .cloned()
        {
            self.report(|context| ValidationError::VariableKindConflict {
                variable: name.to_string(),
                previous: actual,
                new,
                context,
            });
        }
    }

    /// As [`Self::observe_or_report`], for a use where a value of another
    /// kind raises: the kind is also recorded as strict for the name.
    fn observe_strict(&mut self, scope: &mut Scope, name: &Var, kind: PredicateArgKind) {
        self.observe_or_report(scope, name, InferredKind::Known(kind.clone()));
        let cell = scope.kinds.slot_mut(name, &mut self.cells).cell;
        self.cells.strict.entry(cell).or_default().insert(kind);
    }

    /// As [`Self::observe_or_report`], without recording for the contract.
    fn refine_or_report(&mut self, scope: &mut Scope, name: &Var, kind: InferredKind) {
        if let Err((previous, new)) = scope.kinds.refine(name, kind, &mut self.cells) {
            self.report(|context| ValidationError::VariableKindConflict {
                variable: name.to_string(),
                previous,
                new,
                context,
            });
        }
    }
}

/// Whether a refinement of a bare variable is also an observation for
/// the input contract.
#[derive(Clone, Copy)]
enum Recording {
    Observe,
    RefineOnly,
}

/// One side of an equality check: the inferred kind, plus the
/// variable name if the operand was a bare variable (so a refined
/// kind can be written back to the env).
type EqualityOperand<'a> = (InferredKind, Option<&'a Var>);

fn value_var_name(expr: &ValueExpr) -> Option<&Var> {
    match expr {
        ValueExpr::Term(Term::Var(name)) => Some(name),
        ValueExpr::Term(_)
        | ValueExpr::Arith { .. }
        | ValueExpr::Sum { .. }
        | ValueExpr::Extremum { .. }
        | ValueExpr::ValueOf { .. }
        | ValueExpr::Cond { .. }
        | ValueExpr::Call { .. }
        | ValueExpr::Defined { .. } => None,
    }
}

/// Resolve a `Term`'s kind through the kind env: variables look up
/// their current inferred kind; literals and `actor` return their
/// inherent kind. Wildcard stays UnknownOrAny.
fn resolved_term_kind(term: &Term, kinds: &KindEnv) -> InferredKind {
    match term {
        Term::Var(name) => kinds.lookup(name),
        other @ (Term::Wildcard | Term::Literal(_) | Term::Actor | Term::DecidedAt) => {
            term_kind(other)
        }
    }
}

/// Prefer the more specific of two compatible kinds. `Any` loses
/// to a concrete kind; otherwise the kinds are equal.
fn more_specific(a: PredicateArgKind, b: PredicateArgKind) -> PredicateArgKind {
    if matches!(a, PredicateArgKind::Any) {
        b
    } else {
        a
    }
}

/// Look up the kind of the value position in a `ValueOf` lookup:
/// the declared kind at the lookup's `extract` index, or UnknownOrAny
/// when the predicate is undeclared or the index is out of range
/// (`InvalidValueExtraction` reports that shape separately).
fn value_of_result_kind(
    predicate: &str,
    extract: usize,
    predicates: &HashMap<&str, &PredicateDecl>,
) -> InferredKind {
    let Some(decl) = predicates.get(predicate) else {
        return InferredKind::UnknownOrAny;
    };
    decl.args
        .get(extract)
        .map(|a| InferredKind::Known(a.kind.clone()))
        .unwrap_or(InferredKind::UnknownOrAny)
}

/// How the surface spells [`Term::DecidedAt`]; no binding may take the
/// name.
const DECIDED_AT: &str = "decided_at";

/// `decided_at` bound as a name, or matched against stored claims, in
/// one statement of a transformation body.
fn decision_time_misuse(
    stmt: &Stmt,
    context: &ValidationContext,
    errors: &mut Vec<ValidationError>,
) {
    let named = |what: &str| ValidationError::DecisionTimeAsName {
        context: context.clone(),
        what: what.into(),
    };
    let matched = |predicate: &crate::ir::PredicateName| ValidationError::DecisionTimeMatched {
        context: context.clone(),
        predicate: predicate.to_string(),
    };
    fold::walk_stmt(stmt, &mut |n| match n {
        fold::Node::Stmt(Stmt::Let { name, .. } | Stmt::LetNewSubject { name })
            if name.as_str() == DECIDED_AT =>
        {
            errors.push(named("a let value"));
        }
        fold::Node::Stmt(Stmt::For { binding, .. })
            if binding.names().any(|name| name.as_str() == DECIDED_AT) =>
        {
            errors.push(named("a for binder"));
        }
        fold::Node::Binder(v) if v.as_str() == DECIDED_AT => {
            errors.push(named("a quantifier binder"));
        }
        fold::Node::Stmt(
            Stmt::Retract { predicate, args }
            | Stmt::ForEach {
                predicate, args, ..
            },
        ) if args.contains(&Term::DecidedAt) => {
            errors.push(matched(predicate));
        }
        fold::Node::Prop(Prop::Claim { predicate, args }) if args.contains(&Term::DecidedAt) => {
            errors.push(matched(predicate));
        }
        fold::Node::Stmt(_)
        | fold::Node::Prop(_)
        | fold::Node::Value(_)
        | fold::Node::Slot(_)
        | fold::Node::Binder(_) => {}
    });
}

/// Whether a proposition references `term` (`actor`, `decided_at`)
/// anywhere, to flag it where only a transformation body can give it.
fn prop_mentions(prop: &Prop, term: Term) -> bool {
    fold::any_term_in_prop(prop, &|t, _| *t == term)
}

/// Value-sort companion to [`prop_mentions`].
fn value_mentions(expr: &ValueExpr, term: Term) -> bool {
    fold::any_term_in_value(expr, &|t, _| *t == term)
}

/// Every rule name a statement carries, including inside `for` bodies.
fn collect_rule_names<'s>(stmt: &'s Stmt, out: &mut Vec<&'s RuleName>) {
    fold::walk_stmt(stmt, &mut |n| match n {
        fold::Node::Stmt(Stmt::Require { name, .. } | Stmt::BindOne { name, .. }) => {
            out.extend(name.as_ref());
        }
        fold::Node::Stmt(
            Stmt::Let { .. }
            | Stmt::LetNewSubject { .. }
            | Stmt::Assert(_)
            | Stmt::Retract { .. }
            | Stmt::For { .. }
            | Stmt::ForEach { .. }
            | Stmt::If { .. }
            | Stmt::Emit(_),
        )
        | fold::Node::Prop(_)
        | fold::Node::Value(_)
        | fold::Node::Slot(_)
        | fold::Node::Binder(_) => {}
    });
}

/// Whether `name` occurs in any term position, honouring quantifier
/// shadowing. Flags a definition parameter the body never uses: the
/// body cannot bind it, and a ground argument would be ignored.
fn occurs_in_prop(name: &Var, prop: &Prop) -> bool {
    fold::any_term_in_prop(
        prop,
        &|t, binders| matches!(t, Term::Var(v) if v == name && !binders.contains(&v)),
    )
}

/// [`occurs_in_prop`] over either body.
fn occurs_in_body(name: &Var, body: &crate::ir::DefinitionBody) -> bool {
    match body {
        crate::ir::DefinitionBody::Prop(p) => occurs_in_prop(name, p),
        crate::ir::DefinitionBody::Value(v) => fold::any_term_in_value(
            v,
            &|t, binders| matches!(t, Term::Var(x) if x == name && !binders.contains(&x)),
        ),
    }
}

/// [`prop_mentions`] over either body.
fn body_mentions(body: &crate::ir::DefinitionBody, term: Term) -> bool {
    match body {
        crate::ir::DefinitionBody::Prop(p) => prop_mentions(p, term),
        crate::ir::DefinitionBody::Value(v) => value_mentions(v, term),
    }
}

/// Whether either body reads `pre(...)` anywhere.
fn body_mentions_pre(body: &crate::ir::DefinitionBody) -> bool {
    match body {
        crate::ir::DefinitionBody::Prop(p) => fold::mentions_pre(p),
        crate::ir::DefinitionBody::Value(v) => {
            let mut hit = false;
            fold::walk_value(v, &mut |n| {
                hit |= matches!(n, fold::Node::Prop(Prop::Pre(_)));
            });
            hit
        }
    }
}

/// Inherent kind of a `Term`. Variables are `UnknownOrAny` here;
/// callers that want the env-resolved kind look it up separately.
fn term_kind(term: &Term) -> InferredKind {
    match term {
        Term::Var(_) | Term::Wildcard => InferredKind::UnknownOrAny,
        Term::Actor => InferredKind::Known(PredicateArgKind::Subject),
        Term::DecidedAt => InferredKind::Known(PredicateArgKind::Timestamp),
        Term::Literal(Value::Subject(_)) => InferredKind::Known(PredicateArgKind::Subject),
        Term::Literal(Value::Bool(_)) => InferredKind::Known(PredicateArgKind::Bool),
        Term::Literal(Value::Decimal(_)) => InferredKind::Known(PredicateArgKind::Decimal),
        Term::Literal(Value::Date(_)) => InferredKind::Known(PredicateArgKind::Date),
        Term::Literal(Value::Timestamp(_)) => InferredKind::Known(PredicateArgKind::Timestamp),
        Term::Literal(Value::Duration(_)) => InferredKind::Known(PredicateArgKind::Duration),
        Term::Literal(Value::CalendarSpan(_)) => {
            InferredKind::Known(PredicateArgKind::CalendarSpan)
        }
        Term::Literal(Value::Quantity { unit, .. }) => {
            InferredKind::Known(PredicateArgKind::Quantity(unit.clone()))
        }
    }
}

#[cfg(test)]
mod tests;
