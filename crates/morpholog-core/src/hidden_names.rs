//! Conditions that leave out a name able to tell two claims apart:
//! `define charge(invoice, amount): Line(line, invoice, amount)`. A call
//! yields each distinct answer once, so a sum through it counts two lines
//! of one amount as one.
//!
//! Every parameter is taken as given. Declared keys, equalities and "no
//! later version" then settle what else can hold one value only, and a
//! pattern still open can match twice with one answer.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::definitions::DefinitionTable;
use crate::disciplines::uniqueness_keys_for;
use crate::fold::{Node, walk_value};
use crate::ir::{
    CompareOp, Definition, DefinitionBody, DefinitionName, PredicateName, Program, Prop, Term,
    ValueExpr, Var,
};

/// Past this many ways to hold, a condition is not judged.
const MOST_WAYS: usize = 64;

/// A pattern that can match twice with one answer: what it reads, and the
/// fields left out that would tell the matches apart.
#[derive(Clone)]
pub(crate) struct Open {
    pub(crate) pattern: String,
    pub(crate) fields: Vec<String>,
}

/// What a condition leaves settled once some of its parameters are given.
#[derive(Clone)]
struct Settled {
    /// The parameters that can then hold one value only. Where branches of
    /// an `or` settle one each to its own value, it counts as settled:
    /// counting once what two branches both say is why an `or` is named.
    fixed: BTreeSet<Var>,
    open: Option<Open>,
}

pub(crate) struct Conditions<'a> {
    program: &'a Program,
    definitions: DefinitionTable<'a>,
    /// `None` for one that cannot be judged, and while it is being judged,
    /// so a condition that calls itself is not.
    judged: HashMap<(&'a DefinitionName, BTreeSet<Var>), Option<Settled>>,
}

impl<'a> Conditions<'a> {
    pub(crate) fn new(program: &'a Program, definitions: DefinitionTable<'a>) -> Self {
        Self {
            program,
            definitions,
            judged: HashMap::new(),
        }
    }

    /// The first pattern of the condition that a call naming every
    /// parameter can match twice with one answer.
    pub(crate) fn hides(&mut self, name: &DefinitionName) -> Option<Open> {
        let definition = self.definitions.get(name)?;
        let given = definition.parameters.iter().cloned().collect();
        self.settle(definition, given)?.open
    }

    fn settle(&mut self, definition: &'a Definition, given: BTreeSet<Var>) -> Option<Settled> {
        let key = (&definition.name, given);
        if let Some(judged) = self.judged.get(&key) {
            return judged.clone();
        }
        self.judged.insert(key.clone(), None);
        let settled = self.settle_ways(definition, &key.1);
        self.judged.insert(key, settled.clone());
        settled
    }

    fn settle_ways(
        &mut self,
        definition: &'a Definition,
        given: &BTreeSet<Var>,
    ) -> Option<Settled> {
        let DefinitionBody::Prop(body) = &definition.body else {
            return None;
        };
        let mut fixed: BTreeSet<Var> = definition.parameters.iter().cloned().collect();
        let mut open = None;
        for way in ways(body)? {
            let mut known = given.clone();
            while self.learn(&way, &mut known)? {}
            fixed.retain(|parameter| known.contains(parameter));
            if open.is_none() {
                open = self.first_open(&way, &known);
            }
        }
        Some(Settled { fixed, open })
    }

    /// Add to `known` each name `way` now holds to one value, and say
    /// whether there was one.
    fn learn(&mut self, way: &[&'a Prop], known: &mut BTreeSet<Var>) -> Option<bool> {
        let before = known.len();
        for part in way {
            match part {
                Prop::Eq(left, right) => {
                    for (name, value) in [(left, right), (right, left)] {
                        if let ValueExpr::Term(Term::Var(name)) = &**name
                            && reads_only(value, known)
                        {
                            known.insert(name.clone());
                        }
                    }
                }
                Prop::Claim { predicate, args } => {
                    if self.one_claim(predicate, args, known) {
                        known.extend(vars(args).cloned());
                    }
                    if let Some(last) = way
                        .iter()
                        .find_map(|other| latest(predicate, args, other, way, known))
                    {
                        known.insert(last);
                    }
                }
                Prop::Defined { name, args } => {
                    let inner = self.definitions.get(name)?;
                    let passed = inner.parameters.iter().zip(args);
                    let given = passed
                        .clone()
                        .filter(|(_, arg)| is_fixed(arg, known))
                        .map(|(parameter, _)| parameter.clone())
                        .collect();
                    let fixed = self.settle(inner, given)?.fixed;
                    known.extend(passed.filter_map(|(parameter, arg)| match arg {
                        Term::Var(v) if fixed.contains(parameter) => Some(v.clone()),
                        Term::Var(_)
                        | Term::Wildcard
                        | Term::Literal(_)
                        | Term::Actor
                        | Term::DecidedAt => None,
                    }));
                }
                Prop::Implies { .. }
                | Prop::Exists { .. }
                | Prop::Forall { .. }
                | Prop::Not(_)
                | Prop::And(_)
                | Prop::Or(_)
                | Prop::Xor(..)
                | Prop::Pre(_)
                | Prop::Neq(..)
                | Prop::Compare { .. }
                | Prop::In(..) => {}
            }
        }
        Some(known.len() > before)
    }

    /// Whether what is known leaves the pattern one claim at most.
    fn one_claim(&self, predicate: &PredicateName, args: &[Term], known: &BTreeSet<Var>) -> bool {
        args.iter().all(|arg| is_fixed(arg, known))
            || uniqueness_keys_for(self.program, predicate)
                .iter()
                .any(|key| key.iter().all(|at| is_fixed(&args[*at], known)))
    }

    fn first_open(&mut self, way: &[&'a Prop], known: &BTreeSet<Var>) -> Option<Open> {
        for part in way {
            match part {
                Prop::Claim { predicate, args } if !self.one_claim(predicate, args, known) => {
                    let declared = self.program.predicate(predicate.as_str())?;
                    let keys = uniqueness_keys_for(self.program, predicate);
                    // With a key, its missing fields are the ones to name.
                    let told_apart_by = keys
                        .first()
                        .cloned()
                        .unwrap_or_else(|| (0..args.len()).collect());
                    let fields = told_apart_by
                        .into_iter()
                        .filter(|at| !is_fixed(&args[*at], known))
                        .map(|at| declared.args[at].name.clone())
                        .collect();
                    return Some(Open {
                        pattern: predicate.to_string(),
                        fields,
                    });
                }
                Prop::Defined { name, args } => {
                    let inner = self.definitions.get(name)?;
                    if let Some(open) = self.hides(name) {
                        return Some(open);
                    }
                    let fields: Vec<String> = inner
                        .parameters
                        .iter()
                        .zip(args)
                        .filter(|(_, arg)| !is_fixed(arg, known))
                        .map(|(parameter, _)| parameter.to_string())
                        .collect();
                    if !fields.is_empty() && !self.settled_call(inner, args, known) {
                        return Some(Open {
                            pattern: name.to_string(),
                            fields,
                        });
                    }
                }
                Prop::Claim { .. }
                | Prop::Implies { .. }
                | Prop::Exists { .. }
                | Prop::Forall { .. }
                | Prop::Not(_)
                | Prop::And(_)
                | Prop::Or(_)
                | Prop::Xor(..)
                | Prop::Pre(_)
                | Prop::Eq(..)
                | Prop::Neq(..)
                | Prop::Compare { .. }
                | Prop::In(..) => {}
            }
        }
        None
    }

    /// Whether what is known leaves the call one answer, its `_` included.
    fn settled_call(
        &mut self,
        inner: &'a Definition,
        args: &[Term],
        known: &BTreeSet<Var>,
    ) -> bool {
        let given = inner
            .parameters
            .iter()
            .zip(args)
            .filter(|(_, arg)| is_fixed(arg, known))
            .map(|(parameter, _)| parameter.clone())
            .collect();
        self.settle(inner, given)
            .is_some_and(|settled| settled.fixed.len() == inner.parameters.len())
    }
}

/// The names an amount is made of, through arithmetic and either branch
/// of an `if`. A name a figure is only looked up by is not one.
pub(crate) fn amounts<'a>(value: &'a ValueExpr, out: &mut BTreeSet<&'a Var>) {
    match value {
        ValueExpr::Term(Term::Var(name)) => {
            out.insert(name);
        }
        ValueExpr::Arith { left, right, .. } => {
            amounts(left, out);
            amounts(right, out);
        }
        ValueExpr::Call { args, .. } => {
            for arg in args {
                amounts(arg, out);
            }
        }
        ValueExpr::Cond {
            then, otherwise, ..
        } => {
            amounts(then, out);
            amounts(otherwise, out);
        }
        ValueExpr::Term(Term::Wildcard | Term::Literal(_) | Term::Actor | Term::DecidedAt)
        | ValueExpr::Sum { .. }
        | ValueExpr::Extremum { .. }
        | ValueExpr::ValueOf { .. }
        | ValueExpr::Defined { .. } => {}
    }
}

fn is_fixed(term: &Term, known: &BTreeSet<Var>) -> bool {
    match term {
        Term::Var(name) => known.contains(name),
        Term::Wildcard => false,
        Term::Literal(_) | Term::Actor | Term::DecidedAt => true,
    }
}

fn vars(args: &[Term]) -> impl Iterator<Item = &Var> {
    args.iter().filter_map(|arg| match arg {
        Term::Var(name) => Some(name),
        Term::Wildcard | Term::Literal(_) | Term::Actor | Term::DecidedAt => None,
    })
}

fn reads_only(value: &ValueExpr, known: &BTreeSet<Var>) -> bool {
    let mut only = true;
    walk_value(value, &mut |node| {
        if let Node::Slot(Term::Var(name)) | Node::Value(ValueExpr::Term(Term::Var(name))) = node {
            only &= known.contains(name);
        }
    });
    only
}

/// The ways a condition can hold, one per branch of every `or` in it, each
/// the parts that must hold together. `None` where that cannot be said.
fn ways(prop: &Prop) -> Option<Vec<Vec<&Prop>>> {
    Some(match prop {
        Prop::And(parts) => {
            let mut all: Vec<Vec<&Prop>> = vec![vec![]];
            for part in parts {
                let next = ways(part)?;
                if all.len() * next.len() > MOST_WAYS {
                    return None;
                }
                all = all
                    .iter()
                    .flat_map(|so_far| {
                        next.iter()
                            .map(|more| [so_far.as_slice(), more.as_slice()].concat())
                    })
                    .collect();
            }
            all
        }
        Prop::Or(branches) => {
            let mut all = Vec::new();
            for branch in branches {
                all.extend(ways(branch)?);
                if all.len() > MOST_WAYS {
                    return None;
                }
            }
            all
        }
        // What holds before the change need not hold after it, and a key
        // settles one state at a time.
        Prop::Pre(_) | Prop::Xor(..) => return None,
        Prop::Claim { .. }
        | Prop::Defined { .. }
        | Prop::Implies { .. }
        | Prop::Exists { .. }
        | Prop::Forall { .. }
        | Prop::Not(_)
        | Prop::Eq(..)
        | Prop::Neq(..)
        | Prop::Compare { .. }
        | Prop::In(..) => vec![vec![prop]],
    })
}

/// The name a `not` holds to one value: `Terms(k, e) and not (exists l:
/// Terms(k, l) and l after e)` leaves the last `e` for a fixed `k`. Every
/// other test on `l` must be one the pattern passes for `e`, or an
/// earlier `e` could answer too.
fn latest(
    predicate: &PredicateName,
    args: &[Term],
    part: &Prop,
    way: &[&Prop],
    known: &BTreeSet<Var>,
) -> Option<Var> {
    let Prop::Not(none) = part else { return None };
    let mut inside = &**none;
    let mut own = BTreeSet::new();
    while let Prop::Exists { binding, body } = inside {
        own.insert(binding);
        inside = body;
    }
    let Prop::And(parts) = inside else {
        return None;
    };
    // What each name of its own stands beside in the pattern.
    let mut beside: BTreeMap<&Var, &Term> = BTreeMap::new();
    let mut patterns = 0;
    let mut tests = Vec::new();
    for part in parts {
        match part {
            Prop::Claim {
                predicate: other,
                args: theirs,
            } if other == predicate => {
                patterns += 1;
                for (their, arg) in theirs.iter().zip(args) {
                    match their {
                        Term::Wildcard => {}
                        Term::Var(name) if own.contains(name) => {
                            if beside.insert(name, arg).is_some_and(|before| before != arg) {
                                return None;
                            }
                        }
                        Term::Var(_) | Term::Literal(_) | Term::Actor | Term::DecidedAt => {
                            if their != arg || !is_fixed(arg, known) {
                                return None;
                            }
                        }
                    }
                }
            }
            Prop::Compare {
                op,
                domain,
                left,
                right,
            } => tests.push((*op, *domain, &**left, &**right)),
            Prop::Claim { .. }
            | Prop::Defined { .. }
            | Prop::Implies { .. }
            | Prop::Exists { .. }
            | Prop::Forall { .. }
            | Prop::Not(_)
            | Prop::And(_)
            | Prop::Or(_)
            | Prop::Xor(..)
            | Prop::Pre(_)
            | Prop::Eq(..)
            | Prop::Neq(..)
            | Prop::In(..) => return None,
        }
    }
    if patterns != 1 {
        return None;
    }
    let for_the_pattern = |side: &ValueExpr| match side {
        ValueExpr::Term(Term::Var(name)) if own.contains(name) => beside
            .get(name)
            .map(|term| ValueExpr::Term((*term).clone())),
        ValueExpr::Term(term) if is_fixed(term, known) => Some(side.clone()),
        ValueExpr::Term(_)
        | ValueExpr::Arith { .. }
        | ValueExpr::Call { .. }
        | ValueExpr::Cond { .. }
        | ValueExpr::Sum { .. }
        | ValueExpr::Extremum { .. }
        | ValueExpr::ValueOf { .. }
        | ValueExpr::Defined { .. } => None,
    };
    let mut last = None;
    for (op, domain, left, right) in tests {
        let strict = matches!(op, CompareOp::Lt | CompareOp::Gt);
        let ordered =
            [(left, right), (right, left)]
                .into_iter()
                .find_map(|(own_side, side)| match (own_side, side) {
                    (ValueExpr::Term(Term::Var(l)), ValueExpr::Term(term @ Term::Var(e)))
                        if beside.get(l) == Some(&term) =>
                    {
                        Some(e.clone())
                    }
                    _ => None,
                });
        if strict && last.is_none() && ordered.is_some() {
            last = ordered;
            continue;
        }
        let passed = Prop::Compare {
            op,
            domain,
            left: Box::new(for_the_pattern(left)?),
            right: Box::new(for_the_pattern(right)?),
        };
        if !way.contains(&&passed) {
            return None;
        }
    }
    last
}
