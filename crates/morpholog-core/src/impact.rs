//! Which cases of an invariant a transition's delta can affect. The plan is
//! built once per programme, then applied to each delta. The kernel and the
//! PostgreSQL compiler use the same plan, so both check exactly the same
//! cases.
//!
//! When in doubt, the answer widens toward the whole invariant; it never
//! misses a touched case. A delta against a body holding `pre`,
//! `xor`, membership, a value lookup, a conditional value or a sum over
//! an expression checks the whole invariant, and so does a defined call
//! unless the plan was built with the definitions to follow. An `or` on
//! a rule's left side does too, unless every arm binds a name in common.
//! Arithmetic, an extremum or a builtin over terms reads nothing, so it widens
//! nothing. A delta that touches no predicate a state rule reads leaves
//! the rule's truth where it was, whatever its shape; a rule over `pre`
//! judges the change itself, so only an empty delta escapes it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

use crate::analysis::predicates_referenced_by_prop;
use crate::definitions::DefinitionTable;
use crate::fold::{Node, conjuncts, mentions_pre, walk_prop, walk_value};
use crate::ir::{
    Definition, DefinitionName, Invariant, PredicateName, Prop, Term, Value, ValueExpr, Var,
};
use crate::state::{ClaimInstance, EvalValue};

/// How much of an invariant a delta touches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Impact {
    /// The delta is disjoint from every claim pattern in the body: the
    /// invariant's truth over the candidate is its truth over the
    /// pre-state.
    Untouched,
    /// The touched cases, each a partial binding of the invariant's case
    /// variables; a case matching any of them may have changed. Empty
    /// when every touched occurrence bound contradictory values.
    Bounded(Vec<BTreeMap<Var, EvalValue>>),
    /// Touched, and not boundable to the case variables.
    Unbounded,
}

/// A claim pattern in the body: which delta claims can affect it, and
/// which case variables their arguments fix.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Occurrence {
    predicate: PredicateName,
    /// Literal arguments: a delta claim mismatching one cannot affect
    /// this occurrence.
    guards: Vec<(usize, Value)>,
    /// Argument position to the case variable it binds.
    var_map: Vec<(usize, Var)>,
}

/// The one claim pattern an invariant's case is bounded to, and the
/// positions a case variable or a literal the bounding proof compares
/// fixes in it.
pub(crate) struct BoundedOccurrence<'a> {
    pub(crate) predicate: &'a PredicateName,
    pub(crate) constrained: BTreeSet<usize>,
}

/// What stops the bounding proof, named as the source spells it: a
/// construct, which makes every delta inside the body's reads check it
/// whole, or a claim pattern binding no case variable, which widens
/// only the deltas that touch that pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Widening {
    Pre,
    Or,
    Xor,
    In,
    ValueLookup,
    ConditionalValue,
    SumOverExpression,
    ExtremumOverExpression,
    UnfollowedCall(DefinitionName),
    /// A condition that calls itself: a change to a claim it reads can
    /// reach a case any number of calls away.
    RecursiveCall(DefinitionName),
    /// A claim pattern binding no case variable: a delta touching it has
    /// no case to be bounded to.
    NoCaseVariable(PredicateName),
    /// A closed scope (`exists`, `forall`, `not`, a nested rule, a sum)
    /// reads a case variable's name before the conjunction around it has
    /// bound it. Inside the scope the name is the scope's own binding,
    /// not the rule's case, so a case bounded on it would miss what the
    /// scope sees.
    ScopeReadsBeforeBinding(Var),
}

impl fmt::Display for Widening {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Widening::Pre => f.write_str("`pre`"),
            Widening::Or => f.write_str("`or`"),
            Widening::Xor => f.write_str("`xor`"),
            Widening::In => f.write_str("`in`"),
            Widening::ValueLookup => f.write_str("`value`"),
            Widening::ConditionalValue => f.write_str("`if`"),
            Widening::SumOverExpression => f.write_str("a sum over an expression"),
            Widening::ExtremumOverExpression => f.write_str("a `max` or `min` over an expression"),
            Widening::UnfollowedCall(name) => {
                write!(f, "`{name}` is a call that could not be followed")
            }
            Widening::RecursiveCall(name) => write!(f, "`{name}` calls itself"),
            Widening::NoCaseVariable(p) => write!(f, "`{p}` binds no case variable"),
            Widening::ScopeReadsBeforeBinding(v) => {
                write!(f, "`{v}` is read inside a scope before the rule binds it")
            }
        }
    }
}

/// Whether admission can bound every delta the rule sees to the cases it
/// touches, or some delta checks the rule whole. A property of the plan:
/// an execution route may still widen a bounded check on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bounding {
    Bound,
    Whole(Widening),
}

/// An invariant's impact plan, built once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactPlan {
    occurrences: Vec<Occurrence>,
    /// The first construct the bounding proof does not cover, when the
    /// body holds one.
    widening: Option<Widening>,
    /// Every predicate the body reads, through its calls, when a delta
    /// outside it can be dismissed: `None` when a call was not followed,
    /// so the set is not known, or the body reads `pre`, so the rule
    /// judges the change and not the state.
    footprint: Option<BTreeSet<PredicateName>>,
    /// The rule with the rules nested in it written out, when the plan is
    /// for that form.
    written_out: Option<Prop>,
    /// The cases are taken through an `or` on the left side (see [`Split`]).
    split: bool,
}

/// The `or` a rule's left side takes its cases through: the left side
/// itself, or its one conjunct that is an `or`, where every arm binds a
/// name in common. A case binds those names, and is checked by the whole
/// rule, every arm, so one still broken through the arm a change did not
/// touch is refused.
struct Split<'a> {
    left: &'a Prop,
    /// The `or`, with any that is an arm of it.
    ors: Vec<&'a Prop>,
    arms: Vec<&'a Prop>,
    shared: BTreeSet<Var>,
}

impl<'a> Split<'a> {
    fn of(body: &'a Prop, table: Option<DefinitionTable<'_>>) -> Option<Self> {
        fn arms<'a>(p: &'a Prop, ors: &mut Vec<&'a Prop>, out: &mut Vec<&'a Prop>) {
            if let Prop::Or(ps) = p {
                ors.push(p);
                ps.iter().for_each(|arm| arms(arm, ors, out));
            } else {
                out.push(p);
            }
        }
        let (left, _) = sides(body)?;
        let mut found = conjuncts(left)
            .into_iter()
            .filter(|p| matches!(p, Prop::Or(_)));
        let (Some(or), None) = (found.next(), found.next()) else {
            return None;
        };
        let mut split = Split {
            left,
            ors: Vec::new(),
            arms: Vec::new(),
            shared: BTreeSet::new(),
        };
        arms(or, &mut split.ors, &mut split.arms);
        split.shared = split
            .arms
            .iter()
            .map(|arm| bound_by(arm, table))
            .reduce(|a, b| a.intersection(&b).cloned().collect())?;
        (!split.shared.is_empty()).then_some(split)
    }

    /// The left side with each arm in turn standing where the `or` does.
    fn lefts(&self) -> impl Iterator<Item = Prop> {
        self.arms.iter().map(|arm| {
            Prop::And(
                conjuncts(self.left)
                    .into_iter()
                    .flat_map(|p| {
                        if matches!(p, Prop::Or(_)) {
                            conjuncts(arm)
                        } else {
                            vec![p]
                        }
                    })
                    .cloned()
                    .collect(),
            )
        })
    }
}

/// A rule's two sides, a `forall` read as the rule it is.
fn sides(p: &Prop) -> Option<(&Prop, &Prop)> {
    match p {
        Prop::Implies { left, right }
        | Prop::Forall {
            source: left,
            body: right,
            ..
        } => Some((left, right)),
        Prop::Claim { .. }
        | Prop::Defined { .. }
        | Prop::Exists { .. }
        | Prop::And(_)
        | Prop::Or(_)
        | Prop::Not(_)
        | Prop::Pre(_)
        | Prop::Xor(..)
        | Prop::Eq(..)
        | Prop::Neq(..)
        | Prop::Compare { .. }
        | Prop::In(..) => None,
    }
}

/// `A implies (B implies C)` as `A and B implies C`, however deep, a
/// `forall` read as the rule it is. The two forbid the same thing, and the
/// second has every name a case can carry on its left. `None` when no rule
/// is nested in this one.
fn written_out(body: &Prop) -> Option<Prop> {
    let (outer, mut right) = sides(body)?;
    let mut left = vec![outer];
    while let Some((inner, rest)) = sides(right) {
        left.push(inner);
        right = rest;
    }
    (left.len() > 1).then(|| Prop::Implies {
        left: Box::new(Prop::And(left.into_iter().cloned().collect())),
        right: Box::new(right.clone()),
    })
}

impl ImpactPlan {
    /// The plan with no definitions to follow: a defined call checks the
    /// whole invariant.
    pub fn new(inv: &Invariant) -> Self {
        let case_vars = candidate_case_variables(&inv.body, None);
        let split = Split::of(&inv.body, None);
        let antecedent = antecedent_nodes(&inv.body, split.as_ref());
        let mut occurrences = Vec::new();
        let mut widening = None;
        let mut calls = false;
        walk_prop(&inv.body, &mut |n| match classify_node(&n, &antecedent) {
            NodeKind::Claim(predicate, args) => {
                let mut guards = Vec::new();
                let mut var_map = Vec::new();
                for (i, term) in args.iter().enumerate() {
                    match term {
                        Term::Literal(v) => guards.push((i, v.clone())),
                        Term::Var(v) if case_vars.contains(v) => var_map.push((i, v.clone())),
                        Term::Var(_) | Term::Wildcard | Term::Actor | Term::DecidedAt => {}
                    }
                }
                occurrences.push(Occurrence {
                    predicate: predicate.clone(),
                    guards,
                    var_map,
                });
            }
            NodeKind::Call(name, _) | NodeKind::ValueCall(name, _) => {
                widening.get_or_insert_with(|| Widening::UnfollowedCall(name.clone()));
                calls = true;
            }
            NodeKind::Grid(binder) => {
                if let Term::Var(v) = binder
                    && case_vars.contains(v)
                {
                    widening.get_or_insert_with(|| Widening::ScopeReadsBeforeBinding(v.clone()));
                }
            }
            NodeKind::Widens(w) => {
                widening.get_or_insert(w);
            }
            NodeKind::Inert => {}
        });
        if widening.is_none() {
            let frame: Frame = case_vars
                .iter()
                .map(|v| (v.clone(), Traced::Case(v.clone())))
                .collect();
            if let Some(v) = antecedent_scope_read(&inv.body, &frame, None, &mut BTreeSet::new()) {
                widening = Some(Widening::ScopeReadsBeforeBinding(v));
            }
        }
        Self {
            occurrences,
            widening,
            footprint: if calls { None } else { footprint_of(inv, &[]) },
            written_out: None,
            split: split.is_some(),
        }
    }

    /// The plan following the body's defined calls. A call carries a case
    /// variable or a literal from its argument into the claim patterns of
    /// its body, and one in the antecedent gives a case variable where its
    /// body binds the parameter. A body variable no case is carried into
    /// binds nothing, so an occurrence reached only through such variables
    /// widens to the whole invariant when touched.
    ///
    /// A rule nested in the rule is written out first, unless that widens
    /// it or brings an `or` to its left side, which alters what a rule is
    /// checked over only where the author wrote it there. Then the plan is
    /// for the body as it stands.
    pub fn with_definitions(inv: &Invariant, definitions: &[Definition]) -> Self {
        if let Some(body) = written_out(&inv.body) {
            let mut plan = Self::of_body(inv, &body, definitions);
            if plan.widening.is_none() && !plan.split {
                plan.written_out = Some(body);
                return plan;
            }
        }
        Self::of_body(inv, &inv.body, definitions)
    }

    /// The rule the plan's cases are of: `inv`'s body, or that body with
    /// its nested rules written out.
    pub fn body<'a>(&'a self, inv: &'a Invariant) -> &'a Prop {
        self.written_out.as_ref().unwrap_or(&inv.body)
    }

    /// [`Self::body`], once for each arm of the `or` it takes its cases
    /// through: together they forbid what it forbids, over the same cases.
    /// The body alone where there is no such `or`.
    pub fn arms(&self, inv: &Invariant, definitions: &[Definition]) -> Vec<Prop> {
        let body = self.body(inv);
        match (
            Split::of(body, Some(DefinitionTable::new(definitions))),
            sides(body),
        ) {
            (Some(split), Some((_, right))) if self.split => split
                .lefts()
                .map(|left| Prop::Implies {
                    left: Box::new(left),
                    right: Box::new(right.clone()),
                })
                .collect(),
            _ => vec![body.clone()],
        }
    }

    fn of_body(inv: &Invariant, body: &Prop, definitions: &[Definition]) -> Self {
        let table = DefinitionTable::new(definitions);
        let split = Split::of(body, Some(table));
        let frame: Frame = candidate_case_variables(body, Some(table))
            .into_iter()
            .map(|v| (v.clone(), Traced::Case(v)))
            .collect();
        let mut out = Self {
            occurrences: Vec::new(),
            widening: None,
            footprint: footprint_of(inv, definitions),
            written_out: None,
            split: split.is_some(),
        };
        follow(
            Body::Prop(body),
            &frame,
            table,
            &mut BTreeSet::new(),
            &mut out,
            &antecedent_nodes(body, split.as_ref()),
        );
        if out.widening.is_none()
            && let Some(v) = antecedent_scope_read(body, &frame, Some(table), &mut BTreeSet::new())
        {
            out.widening = Some(Widening::ScopeReadsBeforeBinding(v));
        }
        out
    }

    /// The variables each bounded case can carry together: for each claim
    /// pattern in the body, those it holds. A check bounded to a case seeks
    /// on their columns.
    pub fn case_shapes(&self) -> BTreeSet<BTreeSet<Var>> {
        self.occurrences
            .iter()
            .map(|occ| occ.var_map.iter().map(|(_, var)| var.clone()).collect())
            .collect()
    }

    /// What checking `cases` reads: for each claim pattern in the body, its
    /// predicate, and the values the cases hold at each position where they
    /// all hold one. No position means the whole predicate. A claim outside
    /// it could be retracted without touching a case, so none is missed.
    pub fn reads_of<'a>(
        &'a self,
        cases: &'a [BTreeMap<Var, EvalValue>],
    ) -> impl Iterator<Item = (&'a PredicateName, Vec<(usize, Vec<EvalValue>)>)> {
        self.occurrences.iter().map(move |occ| {
            let held = occ.var_map.iter().filter_map(|(position, var)| {
                let mut values: Vec<EvalValue> = Vec::new();
                for case in cases {
                    let value = case.get(var)?;
                    if !values.contains(value) {
                        values.push(value.clone());
                    }
                }
                Some((*position, values))
            });
            (&occ.predicate, held.collect())
        })
    }

    /// The plan's one claim pattern, when admission bounds every delta
    /// that touches the invariant to cases of that pattern alone: the
    /// plan is not conservative, the body holds exactly one claim
    /// pattern, and the pattern binds a case variable (one that binds
    /// none leaves a touching delta unbounded).
    pub(crate) fn single_bounded_occurrence(&self) -> Option<BoundedOccurrence<'_>> {
        if self.widening.is_some() {
            return None;
        }
        let [occ] = self.occurrences.as_slice() else {
            return None;
        };
        if occ.var_map.is_empty() {
            return None;
        }
        Some(BoundedOccurrence {
            predicate: &occ.predicate,
            constrained: occ
                .guards
                .iter()
                .filter(|(_, lit)| literal_narrows(lit))
                .map(|(pos, _)| *pos)
                .chain(occ.var_map.iter().map(|(pos, _)| *pos))
                .collect(),
        })
    }

    /// Whether every delta the body sees is bounded to its cases, or some
    /// delta checks the rule whole, with one construct responsible: the
    /// first the plan met, or the first claim pattern binding no case
    /// variable. Derived from what `classify` consults, never stored
    /// apart from it.
    pub fn bounding(&self) -> Bounding {
        if let Some(w) = &self.widening {
            return Bounding::Whole(w.clone());
        }
        match self.occurrences.iter().find(|occ| occ.var_map.is_empty()) {
            Some(occ) => Bounding::Whole(Widening::NoCaseVariable(occ.predicate.clone())),
            None => Bounding::Bound,
        }
    }

    /// Whether a change to `predicate` can touch the invariant. Where it
    /// answers false of everything an act writes, [`Self::classify`] finds
    /// that act's delta `Untouched`, so its claims need not be loaded.
    pub fn may_read(&self, predicate: &PredicateName) -> bool {
        if self.widening.is_some() {
            return self
                .footprint
                .as_ref()
                .is_none_or(|footprint| footprint.contains(predicate));
        }
        self.occurrences
            .iter()
            .any(|occ| occ.predicate == *predicate)
    }

    /// The cases the delta can affect.
    pub fn classify(&self, asserted: &[ClaimInstance], retracted: &[ClaimInstance]) -> Impact {
        // Nothing changed, so nothing is affected, whatever the body holds.
        if asserted.is_empty() && retracted.is_empty() {
            return Impact::Untouched;
        }
        if self.widening.is_some() {
            // A delta outside everything the body reads changes no claim
            // the body can see, so the truth it had over the pre-state is
            // its truth over the candidate, whatever the shape.
            let touched = asserted
                .iter()
                .chain(retracted)
                .any(|claim| self.may_read(&claim.predicate));
            return if touched {
                Impact::Unbounded
            } else {
                Impact::Untouched
            };
        }
        // Occurrence order, each case once. A delta names few cases, so
        // they are compared directly until a set pays for itself, which
        // keeps a large delta linear in its distinct cases.
        const SCAN_UP_TO: usize = 32;
        let mut cases: Vec<BTreeMap<Var, EvalValue>> = Vec::new();
        let mut seen: Option<HashSet<BTreeMap<Var, EvalValue>>> = None;
        let mut touched = false;
        for claim in asserted.iter().chain(retracted) {
            for occ in &self.occurrences {
                if occ.predicate != claim.predicate {
                    continue;
                }
                if !occ.guards.iter().all(|(pos, lit)| {
                    claim
                        .args
                        .get(*pos)
                        .is_some_and(|ev| literal_matches(lit, ev))
                }) {
                    continue;
                }
                touched = true;
                if occ.var_map.is_empty() {
                    return Impact::Unbounded;
                }
                let mut case = BTreeMap::new();
                let mut contradictory = false;
                for (pos, var) in &occ.var_map {
                    let Some(ev) = claim.args.get(*pos) else {
                        return Impact::Unbounded;
                    };
                    match case.insert(var.clone(), ev.clone()) {
                        Some(earlier) if earlier != *ev => contradictory = true,
                        _ => {}
                    }
                }
                if contradictory {
                    continue;
                }
                let fresh = match &mut seen {
                    Some(set) => set.insert(case.clone()),
                    None => !cases.contains(&case),
                };
                if fresh {
                    cases.push(case);
                    if seen.is_none() && cases.len() > SCAN_UP_TO {
                        seen = Some(cases.iter().cloned().collect());
                    }
                }
            }
        }
        if !touched {
            return Impact::Untouched;
        }
        Impact::Bounded(cases)
    }
}

/// What a variable is known to hold where a definition body reads it,
/// traced through the calls that led there.
#[derive(Debug, Clone)]
enum Traced {
    Case(Var),
    Literal(Value),
}

/// A body's variables that trace to a case variable or a literal. A
/// variable absent here traces to nothing: a body's own variable, or a
/// parameter whose argument was a wildcard or a non-case variable.
type Frame = BTreeMap<Var, Traced>;

/// Lists what `body` reads, in body order: the order cases are found in,
/// and so the order a refusal picks its case by. A call's claims stand
/// where the call does.
fn follow(
    body: Body<'_>,
    frame: &Frame,
    table: DefinitionTable<'_>,
    seen: &mut BTreeSet<DefinitionName>,
    out: &mut ImpactPlan,
    antecedent: &HashSet<*const Prop>,
) {
    body.walk(&mut |n| {
        let here = match &n {
            Node::Prop(q) => Some(std::ptr::from_ref(*q)),
            Node::Stmt(_) | Node::Value(_) | Node::Slot(_) | Node::Binder(_) => None,
        };
        match classify_node(&n, antecedent) {
            NodeKind::Claim(predicate, args) => {
                let mut guards = Vec::new();
                let mut var_map = Vec::new();
                for (i, term) in args.iter().enumerate() {
                    match term {
                        Term::Literal(v) => guards.push((i, v.clone())),
                        Term::Var(v) => match frame.get(v) {
                            Some(Traced::Case(case)) => var_map.push((i, case.clone())),
                            Some(Traced::Literal(lit)) => guards.push((i, lit.clone())),
                            None => {}
                        },
                        Term::Wildcard | Term::Actor | Term::DecidedAt => {}
                    }
                }
                out.occurrences.push(Occurrence {
                    predicate: predicate.clone(),
                    guards,
                    var_map,
                });
            }
            NodeKind::Call(name, args) => {
                let in_antecedent = here.is_some_and(|p| antecedent.contains(&p));
                follow_call(name, args, in_antecedent, frame, table, seen, out);
            }
            NodeKind::ValueCall(name, args) => match call_terms(args) {
                Some(terms) => follow_call(name, &terms, false, frame, table, seen, out),
                None => {
                    out.widening
                        .get_or_insert_with(|| Widening::UnfollowedCall(name.clone()));
                    out.footprint = None;
                }
            },
            NodeKind::Grid(binder) => {
                if let Term::Var(v) = binder
                    && matches!(frame.get(v), Some(Traced::Case(_)))
                {
                    out.widening
                        .get_or_insert_with(|| Widening::ScopeReadsBeforeBinding(v.clone()));
                }
            }
            NodeKind::Widens(w) => {
                out.widening.get_or_insert(w);
            }
            NodeKind::Inert => {}
        }
    });
}

/// Follows one call into the body it names.
fn follow_call(
    name: &DefinitionName,
    args: &[Term],
    in_antecedent: bool,
    frame: &Frame,
    table: DefinitionTable<'_>,
    seen: &mut BTreeSet<DefinitionName>,
    out: &mut ImpactPlan,
) {
    let followed = table.enter(name, seen, |def, seen| {
        let callee: Frame = def
            .parameters
            .iter()
            .zip(args)
            .filter_map(|(param, arg)| {
                let traced = match arg {
                    Term::Literal(v) => Traced::Literal(v.clone()),
                    Term::Var(v) => frame.get(v)?.clone(),
                    Term::Wildcard | Term::Actor | Term::DecidedAt => return None,
                };
                Some((param.clone(), traced))
            })
            .collect();
        // A body called from the antecedent is antecedent whole; one
        // called elsewhere has its own antecedent, if it is a rule. A
        // figure's body has none.
        let inner = match &def.body {
            crate::ir::DefinitionBody::Prop(body) if in_antecedent => every_node(body),
            crate::ir::DefinitionBody::Prop(body) => antecedent_nodes(body, None),
            crate::ir::DefinitionBody::Value(_) => HashSet::new(),
        };
        follow(Body::of(&def.body), &callee, table, seen, out, &inner);
        true
    });
    // A condition's call to itself reaches claims beyond the ones
    // the first call traced, so no case bounds it. Its body was
    // walked once already, so the footprint holds every predicate it
    // reads and is kept.
    let recursive = !followed
        && seen.contains(name)
        && table.get(name).is_some_and(crate::recursion::asks_itself);
    if recursive {
        out.widening
            .get_or_insert_with(|| Widening::RecursiveCall(name.clone()));
    } else if !followed {
        // An undeclared or cyclic call contributes nothing to a
        // walker that only reads; here nothing would be unsound.
        out.widening
            .get_or_insert_with(|| Widening::UnfollowedCall(name.clone()));
        out.footprint = None;
    }
}

/// What a node means to the plan.
enum NodeKind<'a> {
    Claim(&'a PredicateName, &'a [Term]),
    Call(&'a DefinitionName, &'a [Term]),
    /// Ranging over a grid built from terms: inert, unless the binder
    /// takes a case variable's name, which the body would then read as
    /// the grid's hour and the plan as the case.
    Grid(&'a Term),
    /// A call to a figure: followed as a condition's call is when every
    /// argument is a term, since an expression carries no case variable
    /// into the body.
    ValueCall(&'a DefinitionName, &'a [ValueExpr]),
    /// A construct the bounding proof does not cover.
    Widens(Widening),
    Inert,
}

/// A definition body, whichever it names, for the walkers that follow
/// calls into it.
#[derive(Clone, Copy)]
enum Body<'a> {
    Prop(&'a Prop),
    Value(&'a ValueExpr),
}

impl<'a> Body<'a> {
    fn of(body: &'a crate::ir::DefinitionBody) -> Self {
        match body {
            crate::ir::DefinitionBody::Prop(p) => Body::Prop(p),
            crate::ir::DefinitionBody::Value(v) => Body::Value(v),
        }
    }

    fn walk(self, visit: &mut dyn FnMut(Node<'a>)) {
        match self {
            Body::Prop(p) => walk_prop(p, visit),
            Body::Value(v) => walk_value(v, visit),
        }
    }
}

/// The terms a value call carries, when every argument is one.
fn call_terms(args: &[ValueExpr]) -> Option<Vec<Term>> {
    args.iter()
        .map(|a| match a {
            ValueExpr::Term(t) => Some(t.clone()),
            ValueExpr::Arith { .. }
            | ValueExpr::Sum { .. }
            | ValueExpr::Extremum { .. }
            | ValueExpr::ValueOf { .. }
            | ValueExpr::Cond { .. }
            | ValueExpr::Call { .. }
            | ValueExpr::Defined { .. } => None,
        })
        .collect()
}

/// Every proposition node inside the top-level antecedent, the one
/// place a disjunction takes part in which cases exist, but for the `or`
/// the cases are taken through. An `or` anywhere else is a truth test over
/// the case's claims: its branches' occurrences bind the case variables at
/// their own positions, as a conjunct's do, so it widens nothing.
fn antecedent_nodes(body: &Prop, split: Option<&Split<'_>>) -> HashSet<*const Prop> {
    let mut nodes = match body {
        Prop::Implies { left, .. } => every_node(left),
        Prop::Forall { source, .. } => every_node(source),
        Prop::Claim { .. }
        | Prop::Defined { .. }
        | Prop::Exists { .. }
        | Prop::And(_)
        | Prop::Or(_)
        | Prop::Pre(_)
        | Prop::Not(_)
        | Prop::Xor(..)
        | Prop::Eq(..)
        | Prop::Neq(..)
        | Prop::Compare { .. }
        | Prop::In(..) => HashSet::new(),
    };
    for or in split.iter().flat_map(|s| &s.ors) {
        nodes.remove(&std::ptr::from_ref::<Prop>(or));
    }
    nodes
}

fn every_node(p: &Prop) -> HashSet<*const Prop> {
    let mut out = HashSet::new();
    walk_prop(p, &mut |n| {
        if let Node::Prop(q) = n {
            out.insert(std::ptr::from_ref(q));
        }
    });
    out
}

fn classify_node<'a>(n: &Node<'a>, antecedent: &HashSet<*const Prop>) -> NodeKind<'a> {
    match n {
        Node::Prop(Prop::Claim { predicate, args }) => NodeKind::Claim(predicate, args),
        Node::Prop(Prop::Defined { name, args }) => NodeKind::Call(name, args),
        Node::Value(ValueExpr::Defined { name, args }) => NodeKind::ValueCall(name, args),
        Node::Prop(Prop::Pre(_)) => NodeKind::Widens(Widening::Pre),
        Node::Prop(q @ Prop::Or(_)) => {
            if antecedent.contains(&std::ptr::from_ref(*q)) {
                NodeKind::Widens(Widening::Or)
            } else {
                NodeKind::Inert
            }
        }
        Node::Prop(Prop::Xor(_, _)) => NodeKind::Widens(Widening::Xor),
        // A grid built from terms reads nothing and its binder is the
        // scope's own name, so ranging over it is inert; any other
        // collection is a value the plan cannot follow.
        Node::Prop(Prop::In(binder, source)) => match crate::check::grid::grid_call(source) {
            Some((from, until, step))
                if [from, until, step]
                    .iter()
                    .all(|a| matches!(a, ValueExpr::Term(_))) =>
            {
                NodeKind::Grid(binder)
            }
            _ => NodeKind::Widens(Widening::In),
        },
        Node::Prop(
            Prop::And(_)
            | Prop::Not(_)
            | Prop::Implies { .. }
            | Prop::Exists { .. }
            | Prop::Forall { .. }
            | Prop::Eq(_, _)
            | Prop::Neq(_, _)
            | Prop::Compare { .. },
        ) => NodeKind::Inert,
        // Arithmetic and a builtin read nothing themselves; their children
        // are walked on their own.
        Node::Value(ValueExpr::Term(_) | ValueExpr::Arith { .. } | ValueExpr::Call { .. }) => {
            NodeKind::Inert
        }
        Node::Value(ValueExpr::Sum { value, .. }) => {
            if matches!(**value, ValueExpr::Term(_)) {
                NodeKind::Inert
            } else {
                NodeKind::Widens(Widening::SumOverExpression)
            }
        }
        Node::Value(ValueExpr::Extremum { value, .. }) => {
            if matches!(**value, ValueExpr::Term(_)) {
                NodeKind::Inert
            } else {
                NodeKind::Widens(Widening::ExtremumOverExpression)
            }
        }
        Node::Value(ValueExpr::ValueOf { .. }) => NodeKind::Widens(Widening::ValueLookup),
        Node::Value(ValueExpr::Cond { .. }) => NodeKind::Widens(Widening::ConditionalValue),
        Node::Stmt(_) | Node::Slot(_) | Node::Binder(_) => NodeKind::Inert,
    }
}

/// Every predicate a state rule reads, through its definitions; nothing
/// for a rule over `pre`, which no delta outside its reads escapes.
fn footprint_of(inv: &Invariant, definitions: &[Definition]) -> Option<BTreeSet<PredicateName>> {
    if mentions_pre(&inv.body) {
        return None;
    }
    let mut out = BTreeSet::new();
    predicates_referenced_by_prop(&inv.body, definitions, &mut out);
    Some(out)
}

/// The first case variable a closed scope in the rule's antecedent reads
/// before the conjunction has bound it, in evaluation order, through the
/// calls `table` follows. `None` when every scope reads only names bound
/// at its entry, which is what lets a case be seeded before the
/// antecedent is matched.
fn antecedent_scope_read(
    body: &Prop,
    frame: &Frame,
    table: Option<DefinitionTable<'_>>,
    seen: &mut BTreeSet<DefinitionName>,
) -> Option<Var> {
    let antecedent = match body {
        Prop::Implies { left, .. } => left,
        Prop::Forall { source, .. } => source,
        Prop::Not(inner) => inner.inside_exists(),
        Prop::Claim { .. }
        | Prop::Defined { .. }
        | Prop::Exists { .. }
        | Prop::And(_)
        | Prop::Or(_)
        | Prop::Pre(_)
        | Prop::Xor(..)
        | Prop::Eq(..)
        | Prop::Neq(..)
        | Prop::Compare { .. }
        | Prop::In(..) => return None,
    };
    let mut bound = BTreeSet::new();
    scope_read(antecedent, frame, &mut bound, table, seen)
}

/// Whether fixing `names` before `matched` is matched gives the matches
/// it has anyway with those values: the condition under which a rule's
/// case is seeded before its antecedent, asked of any proposition. `false`
/// where the plan cannot show it.
pub(crate) fn may_fix(matched: &Prop, names: &[&Var], definitions: &[Definition]) -> bool {
    let frame: Frame = names
        .iter()
        .map(|v| ((*v).clone(), Traced::Case((*v).clone())))
        .collect();
    let table = DefinitionTable::new(definitions);
    let mut plan = ImpactPlan {
        occurrences: Vec::new(),
        widening: None,
        footprint: None,
        written_out: None,
        split: false,
    };
    follow(
        Body::Prop(matched),
        &frame,
        table,
        &mut BTreeSet::new(),
        &mut plan,
        &every_node(matched),
    );
    plan.widening.is_none()
        && scope_read(
            matched,
            &frame,
            &mut BTreeSet::new(),
            Some(table),
            &mut BTreeSet::new(),
        )
        .is_none()
}

/// Walk one conjunction in evaluation order, binding what its claim
/// patterns and followed calls bind, and asking of every closed scope
/// whether the case names it reads were bound before it.
fn scope_read(
    prop: &Prop,
    frame: &Frame,
    bound: &mut BTreeSet<Var>,
    table: Option<DefinitionTable<'_>>,
    seen: &mut BTreeSet<DefinitionName>,
) -> Option<Var> {
    match prop {
        Prop::And(ps) => ps
            .iter()
            .find_map(|p| scope_read(p, frame, bound, table, seen)),
        Prop::Claim { args, .. } => {
            for term in args {
                if let Term::Var(v) = term {
                    bound.insert(v.clone());
                }
            }
            None
        }
        Prop::Defined { name, args } => {
            // Without a table the call widens the plan on its own.
            let table = table?;
            let (found, exported) = table.enter(name, seen, |def, seen| {
                let mut callee_frame = Frame::new();
                let mut callee_bound = BTreeSet::new();
                for (param, arg) in def.parameters.iter().zip(args) {
                    match arg {
                        Term::Var(v) => {
                            if let Some(t) = frame.get(v) {
                                callee_frame.insert(param.clone(), t.clone());
                            }
                            if bound.contains(v) {
                                callee_bound.insert(param.clone());
                            }
                        }
                        Term::Literal(_) | Term::Actor | Term::DecidedAt => {
                            callee_bound.insert(param.clone());
                        }
                        Term::Wildcard => {}
                    }
                }
                let found = def.body.as_prop().and_then(|body| {
                    scope_read(body, &callee_frame, &mut callee_bound, Some(table), seen)
                });
                // The caller's variables the body bound through its parameters.
                let exported: Vec<Var> = def
                    .parameters
                    .iter()
                    .zip(args)
                    .filter_map(|(param, arg)| match arg {
                        Term::Var(v) if callee_bound.contains(param) => Some(v.clone()),
                        Term::Var(_)
                        | Term::Wildcard
                        | Term::Literal(_)
                        | Term::Actor
                        | Term::DecidedAt => None,
                    })
                    .collect();
                (found, exported)
            });
            bound.extend(exported);
            found
        }
        Prop::Exists { .. } | Prop::Forall { .. } | Prop::Not(_) | Prop::Implies { .. } => {
            first_case_read(prop, frame, bound)
        }
        Prop::Eq(l, r)
        | Prop::Neq(l, r)
        | Prop::Compare {
            left: l, right: r, ..
        } => [l, r].into_iter().find_map(|e| {
            let mut found = None;
            crate::fold::walk_value(e, &mut |n| {
                if found.is_none()
                    && let Node::Value(v @ (ValueExpr::Sum { .. } | ValueExpr::Extremum { .. })) = n
                {
                    found = first_case_read_in_value(v, frame, bound);
                }
            });
            found
        }),
        // Each arm from the same bindings; afterwards only what every arm
        // bound counts as bound. Under a top-level `not` an `or` does not
        // widen the plan, so a scope inside an arm must be read here.
        Prop::Or(arms) => {
            let mut common: Option<BTreeSet<Var>> = None;
            for arm in arms {
                let mut after = bound.clone();
                if let Some(read) = scope_read(arm, frame, &mut after, table, seen) {
                    return Some(read);
                }
                common = Some(match common {
                    None => after,
                    Some(c) => c.intersection(&after).cloned().collect(),
                });
            }
            if let Some(common) = common {
                *bound = common;
            }
            None
        }
        // Each of these widens the plan on its own.
        Prop::Xor(_, _) | Prop::In(_, _) | Prop::Pre(_) => None,
    }
}

/// The first name under `scope` that traces to a case variable and is not
/// yet bound, binders included: a binder of a case name is a fresh
/// binding of it, which the plan would otherwise read as the case.
fn first_case_read(scope: &Prop, frame: &Frame, bound: &BTreeSet<Var>) -> Option<Var> {
    let mut found = None;
    walk_prop(scope, &mut |n| {
        if found.is_none() {
            found = case_read(&n, frame, bound);
        }
    });
    found
}

fn first_case_read_in_value(
    scope: &ValueExpr,
    frame: &Frame,
    bound: &BTreeSet<Var>,
) -> Option<Var> {
    let mut found = None;
    crate::fold::walk_value(scope, &mut |n| {
        if found.is_none() {
            found = case_read(&n, frame, bound);
        }
    });
    found
}

fn case_read(n: &Node<'_>, frame: &Frame, bound: &BTreeSet<Var>) -> Option<Var> {
    let name = match n {
        Node::Slot(Term::Var(v)) | Node::Value(ValueExpr::Term(Term::Var(v))) => v,
        Node::Binder(v) => v,
        Node::Stmt(_) | Node::Prop(_) | Node::Value(_) | Node::Slot(_) => return None,
    };
    match frame.get(name) {
        Some(Traced::Case(case)) if !bound.contains(name) => Some(case.clone()),
        _ => None,
    }
}

/// The case variables: those the top-level antecedent binds, and those
/// every arm of the `or` it takes its cases through binds. A negated
/// top-level body binds through the conjunction it forbids; any other shape
/// has none.
fn candidate_case_variables(body: &Prop, table: Option<DefinitionTable<'_>>) -> BTreeSet<Var> {
    let mut vars = match (body, sides(body)) {
        (Prop::Not(inner), _) => bound_by(inner.inside_exists(), table),
        (_, Some((left, _))) => bound_by(left, table),
        (_, None) => BTreeSet::new(),
    };
    if let Some(split) = Split::of(body, table) {
        vars.extend(split.shared);
    }
    vars
}

/// The variables the claim patterns of a conjunction bind, reached where
/// `table` follows it through a call whose body's own conjunction binds the
/// parameter.
fn bound_by(p: &Prop, table: Option<DefinitionTable<'_>>) -> BTreeSet<Var> {
    fn through_and(
        p: &Prop,
        table: Option<DefinitionTable<'_>>,
        seen: &mut BTreeSet<DefinitionName>,
        out: &mut BTreeSet<Var>,
    ) {
        match p {
            Prop::Claim { args, .. } => {
                for term in args {
                    if let Term::Var(v) = term {
                        out.insert(v.clone());
                    }
                }
            }
            Prop::And(ps) => {
                for q in ps {
                    through_and(q, table, seen, out);
                }
            }
            Prop::Defined { name, args } => {
                let Some(table) = table else { return };
                table.enter(name, seen, |def, seen| {
                    let mut inner = BTreeSet::new();
                    if let Some(body) = def.body.as_prop() {
                        through_and(body, Some(table), seen, &mut inner);
                    }
                    for (param, arg) in def.parameters.iter().zip(args) {
                        if let Term::Var(v) = arg
                            && inner.contains(param)
                        {
                            out.insert(v.clone());
                        }
                    }
                });
            }
            Prop::Implies { .. }
            | Prop::Exists { .. }
            | Prop::Or(_)
            | Prop::Pre(_)
            | Prop::Not(_)
            | Prop::Xor(..)
            | Prop::Eq(..)
            | Prop::Neq(..)
            | Prop::Compare { .. }
            | Prop::Forall { .. }
            | Prop::In(..) => {}
        }
    }
    let mut out = BTreeSet::new();
    through_and(p, table, &mut BTreeSet::new(), &mut out);
    out
}

/// Whether the bounding proof compares a literal of this kind against a
/// delta value. A literal of any other kind matches every value, so it
/// narrows nothing.
fn literal_narrows(lit: &Value) -> bool {
    match lit {
        Value::Subject(_) | Value::Bool(_) | Value::Decimal(_) => true,
        Value::Date(_)
        | Value::Timestamp(_)
        | Value::Duration(_)
        | Value::CalendarSpan(_)
        | Value::Quantity { .. } => false,
    }
}

/// A literal guard against a delta value. Kinds the bounding proof does
/// not compare are treated as matching, which only widens the touched
/// set.
fn literal_matches(lit: &Value, ev: &EvalValue) -> bool {
    if !literal_narrows(lit) {
        return true;
    }
    // A delta value of another kind than the literal also matches.
    match lit {
        Value::Subject(a) => !matches!(ev, EvalValue::Subject(b) if a != b),
        Value::Bool(a) => !matches!(ev, EvalValue::Bool(b) if a != b),
        Value::Decimal(a) => !matches!(ev, EvalValue::Decimal(b) if a.value() != *b),
        Value::Date(_)
        | Value::Timestamp(_)
        | Value::Duration(_)
        | Value::CalendarSpan(_)
        | Value::Quantity { .. } => true,
    }
}
