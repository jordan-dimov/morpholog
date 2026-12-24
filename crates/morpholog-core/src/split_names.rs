//! Names that look shared and are not: `not Paid(o) implies not Shipped(o)`.
//!
//! A part that only answers yes or no, or gives a figure, keeps the names
//! it binds to itself. Where nothing has bound `o` first, `not Paid(o)`
//! asks about every `o` at once, and an `o` elsewhere in the rule is
//! another one. The walk follows evaluation order and reports such a name
//! where an `and`, an `implies` or an `or` joins it to its namesake.

use std::collections::{BTreeMap, BTreeSet};

use crate::definitions::DefinitionTable;
use crate::format::format_prop_inline;
use crate::ir::{
    DefinitionBody, DefinitionName, DefinitionOrigin, InvariantOrigin, Program, Prop, Stmt, Term,
    ValueExpr, Var,
};
use crate::lint::{Joined, Lint};

/// The names one part of a rule uses that nothing before it bound.
#[derive(Default)]
struct Part<'a> {
    /// Those it passes on, each with the pattern that binds it.
    binds: Names<'a>,
    /// Those it keeps to itself, each with the scope that asks about it.
    keeps: Names<'a>,
}

type Names<'a> = BTreeMap<&'a Var, Asks<'a>>;
type Bound<'a> = BTreeSet<&'a Var>;

/// What a scope asks of a name nothing bound for it.
#[derive(Clone, Copy)]
enum Asks<'a> {
    /// Whether nothing at all satisfies the proposition inside.
    None { scope: &'a Prop, inside: &'a Prop },
    /// Whether everything does.
    Every(&'a Prop),
    /// Whether anything does.
    Any(&'a Prop),
    /// A figure taken over everything, reached through this proposition.
    Figure(&'a Prop),
    /// The same, before the proposition that quotes it is known.
    Unquoted,
}

impl Asks<'_> {
    /// What the scope answers, whatever it stands in.
    fn text(self, name: &Var) -> String {
        let quote = format_prop_inline;
        match self {
            Asks::None { scope, inside } => format!(
                "`{}` holds only when no `{name}` at all satisfies `{}`",
                quote(scope),
                quote(inside)
            ),
            Asks::Every(scope) => {
                format!("`{}` must hold for every `{name}` at once", quote(scope))
            }
            Asks::Any(scope) => format!(
                "`{}` holds as soon as any `{name}` satisfies it",
                quote(scope)
            ),
            Asks::Figure(scope) => format!(
                "`{}` takes its figure over every `{name}` together",
                quote(scope)
            ),
            Asks::Unquoted => format!("the figure is taken over every `{name}` together"),
        }
    }
}

impl Asks<'_> {
    fn scope(self) -> String {
        match self {
            Asks::None { scope, .. }
            | Asks::Every(scope)
            | Asks::Any(scope)
            | Asks::Figure(scope) => format_prop_inline(scope),
            Asks::Unquoted => String::new(),
        }
    }
}

/// Whether `scope` failing makes `part` fail: it is the part, or one of
/// the conjuncts it joins.
fn decides(scope: &Prop, part: &Prop) -> bool {
    std::ptr::eq(scope, part)
        || matches!(part, Prop::And(ps) if ps.iter().any(|p| decides(scope, p)))
}

impl<'a> Part<'a> {
    /// The part as a scope that passes nothing on.
    fn closed(mut self, asks: impl Fn(Asks<'a>) -> Asks<'a>) -> Self {
        for (name, site) in std::mem::take(&mut self.binds) {
            self.keeps.entry(name).or_insert(asks(site));
        }
        self
    }

    fn without(mut self, name: &Var) -> Self {
        self.binds.remove(name);
        self.keeps.remove(name);
        self
    }

    fn uses(&self, name: &Var) -> Option<Asks<'a>> {
        self.binds
            .get(name)
            .or_else(|| self.keeps.get(name))
            .copied()
    }
}

struct Walk<'a> {
    owner: String,
    definitions: DefinitionTable<'a>,
    /// The parameters of the definition being walked that its call leaves
    /// for the body to bind.
    free: Bound<'a>,
    /// Whether to look for a spelling to suggest.
    suggest: bool,
    /// The calls followed so far, by which parameters arrived bound.
    followed: BTreeSet<(&'a DefinitionName, Vec<bool>)>,
    reported: BTreeSet<(String, &'a Var)>,
    out: Vec<Lint>,
}

/// Every name in the programme's authored rules that two parts seem to
/// share and do not, once for each rule.
pub(crate) fn findings(program: &Program, definitions: DefinitionTable<'_>, out: &mut Vec<Lint>) {
    let mut walk = Walk {
        owner: String::new(),
        definitions,
        free: Bound::new(),
        suggest: true,
        followed: BTreeSet::new(),
        reported: BTreeSet::new(),
        out: Vec::new(),
    };
    for t in &program.transformations {
        walk.owner = format!("transformation `{}`", t.name);
        walk.stmts(&t.body, t.parameters.iter().collect());
    }
    for inv in &program.invariants {
        if inv.origin == InvariantOrigin::Authored {
            walk.owner = format!("invariant `{}`", inv.name);
            walk.prop(&inv.body, &Bound::new());
        }
    }
    for d in &program.derived_claims {
        walk.owner = format!("derived `{}`", d.predicate);
        walk.prop(&d.domain, &Bound::new());
        for value in &d.values {
            walk.value(&value.expr, &d.keys.iter().collect());
        }
    }
    // As called with every argument known. A call that leaves one free is
    // followed where it stands.
    for def in &program.definitions {
        walk.definition(def, vec![true; def.parameters.len()]);
    }
    out.append(&mut walk.out);
}

impl<'a> Walk<'a> {
    fn stmts(&mut self, body: &'a [Stmt], mut bound: Bound<'a>) {
        for stmt in body {
            match stmt {
                Stmt::Require { prop, .. } => {
                    self.prop(prop, &bound);
                }
                Stmt::BindOne { prop, .. } => {
                    let binds = self.prop(prop, &bound).binds;
                    bound.extend(binds.into_keys());
                }
                Stmt::Let { name, value } => {
                    self.value(value, &bound);
                    bound.insert(name);
                }
                Stmt::LetNewSubject { name } => {
                    bound.insert(name);
                }
                Stmt::For {
                    binding,
                    collection,
                    body,
                } => {
                    self.value(collection, &bound);
                    let mut inner = bound.clone();
                    inner.extend(binding.names());
                    self.stmts(body, inner);
                }
                Stmt::ForEach { args, body, .. } => {
                    let mut inner = bound.clone();
                    inner.extend(variables(args));
                    self.stmts(body, inner);
                }
                Stmt::If {
                    when,
                    then,
                    otherwise,
                } => {
                    self.prop(when, &bound);
                    self.stmts(then, bound.clone());
                    self.stmts(otherwise, bound.clone());
                }
                Stmt::Assert(_) | Stmt::Retract { .. } | Stmt::Emit(_) => {}
            }
        }
    }

    fn definition(&mut self, def: &'a crate::ir::Definition, arrives: Vec<bool>) {
        if def.origin != DefinitionOrigin::Authored
            || !self.followed.insert((&def.name, arrives.clone()))
        {
            return;
        }
        let owner = std::mem::replace(&mut self.owner, format!("definition `{}`", def.name));
        let mut bound = Bound::new();
        let mut free = Bound::new();
        for (param, arrives) in def.parameters.iter().zip(arrives) {
            if arrives { &mut bound } else { &mut free }.insert(param);
        }
        let free = std::mem::replace(&mut self.free, free);
        match &def.body {
            DefinitionBody::Prop(body) => self.prop(body, &bound),
            DefinitionBody::Value(body) => self.value(body, &bound),
        };
        self.owner = owner;
        self.free = free;
    }

    fn prop(&mut self, prop: &'a Prop, bound: &Bound<'a>) -> Part<'a> {
        match prop {
            Prop::Claim { args, .. } => binding(args, prop, bound),
            Prop::Defined { name, args } => {
                if let Some(def) = self.definitions.get(name) {
                    let arrives = args
                        .iter()
                        .map(|arg| match arg {
                            Term::Var(v) => bound.contains(v),
                            Term::Wildcard => false,
                            Term::Literal(_) | Term::Actor | Term::DecidedAt => true,
                        })
                        .collect();
                    self.definition(def, arrives);
                }
                binding(args, prop, bound)
            }
            Prop::In(element, collection) => {
                let mut part = binding(std::slice::from_ref(element), prop, bound);
                part.keeps.extend(self.value(collection, bound).keeps);
                part
            }
            Prop::Pre(inner) => self.prop(inner, bound),
            Prop::And(conjuncts) => self.conjunction(conjuncts, bound),
            Prop::Or(branches) => self.branches(&branches.iter().collect::<Vec<_>>(), bound),
            Prop::Xor(left, right) => self.branches(&[left, right], bound),
            Prop::Not(inner) => self.prop(inner, bound).closed(|_| Asks::None {
                scope: prop,
                inside: inner,
            }),
            Prop::Exists { binding, body } => {
                let mut inner = bound.clone();
                inner.remove(binding);
                self.prop(body, &inner)
                    .without(binding)
                    .closed(|_| Asks::Any(prop))
            }
            Prop::Implies { left, right } => self.implication(prop, left, right, bound),
            Prop::Forall {
                binding,
                source,
                body,
            } => {
                let mut inner = bound.clone();
                inner.remove(binding);
                self.implication(prop, source, body, &inner)
                    .without(binding)
            }
            Prop::Eq(left, right) | Prop::Neq(left, right) | Prop::Compare { left, right, .. } => {
                let mut part = self.value(left, bound);
                part.keeps.extend(self.value(right, bound).keeps);
                for asks in part.keeps.values_mut() {
                    if matches!(asks, Asks::Unquoted) {
                        *asks = Asks::Figure(prop);
                    }
                }
                part
            }
        }
    }

    fn value(&mut self, value: &'a ValueExpr, bound: &Bound<'a>) -> Part<'a> {
        let mut part = Part::default();
        match value {
            ValueExpr::Term(_) => {}
            ValueExpr::Arith { left, right, .. } => {
                part.keeps.extend(self.value(left, bound).keeps);
                part.keeps.extend(self.value(right, bound).keeps);
            }
            ValueExpr::Sum { value, body, .. } => {
                part = self.prop(body, bound);
                let mut inner = bound.clone();
                inner.extend(part.binds.keys());
                part.keeps.extend(self.value(value, &inner).keeps);
                let mut target = Vec::new();
                crate::fold::walk_value(value, &mut |node| {
                    if let crate::fold::Node::Value(ValueExpr::Term(Term::Var(v))) = node {
                        target.push(v);
                    }
                });
                // The target is the sum's own, as a quantifier's name is.
                for name in target {
                    part = part.without(name);
                }
                part = part.closed(|_| Asks::Unquoted);
            }
            ValueExpr::Extremum { value, body, .. } => {
                part = self.prop(body, bound);
                if let Term::Var(name) = value {
                    part = part.without(name);
                }
                part = part.closed(|_| Asks::Unquoted);
            }
            ValueExpr::ValueOf { default, .. } => {
                if let Some(default) = default {
                    part = self.value(default, bound);
                }
            }
            ValueExpr::Cond {
                when,
                then,
                otherwise,
            } => {
                part = self.prop(when, bound).closed(|site| site);
                part.keeps.extend(self.value(then, bound).keeps);
                part.keeps.extend(self.value(otherwise, bound).keeps);
            }
            ValueExpr::Call { args, .. } | ValueExpr::Defined { args, .. } => {
                for arg in args {
                    part.keeps.extend(self.value(arg, bound).keeps);
                }
            }
        }
        part
    }

    /// `not Paid(o) and Shipped(o)`: a part reads the name, and a later
    /// one binds it.
    fn conjunction(&mut self, conjuncts: &'a [Prop], bound: &Bound<'a>) -> Part<'a> {
        let mut whole = Part::default();
        let mut known = bound.clone();
        for conjunct in conjuncts {
            let part = self.prop(conjunct, &known);
            for (name, binder) in &part.binds {
                let Some(asks) = whole.keeps.remove(name) else {
                    continue;
                };
                let effect = match asks {
                    Asks::None { scope, inside } if conjuncts.iter().any(|c| decides(scope, c)) => {
                        format!(
                            "As soon as one `{name}` satisfies `{}`, the whole `and` is false, \
                             whatever `{name}` satisfies `{}`",
                            format_prop_inline(inside),
                            binder.scope()
                        )
                    }
                    Asks::None { .. }
                    | Asks::Every(_)
                    | Asks::Any(_)
                    | Asks::Figure(_)
                    | Asks::Unquoted => asks.text(name),
                };
                let instead = match conjuncts {
                    [reads, binds] => self.swapped(name, reads, binds, bound),
                    _ => None,
                };
                self.report(name, Joined::And, effect, instead);
            }
            known.extend(part.binds.keys());
            whole.binds.extend(part.binds);
            for (name, asks) in part.keeps {
                whole.keeps.entry(name).or_insert(asks);
            }
        }
        whole
    }

    /// `not Paid(o) implies not Shipped(o)`: the left side reads the name
    /// without binding it, and the right side uses it again.
    fn implication(
        &mut self,
        whole: &'a Prop,
        left: &'a Prop,
        right: &'a Prop,
        bound: &Bound<'a>,
    ) -> Part<'a> {
        let source = self.prop(left, bound);
        let mut inner = bound.clone();
        inner.extend(source.binds.keys());
        let then = self.prop(right, &inner);
        for (name, asks) in &source.keeps {
            if then.uses(name).is_some() {
                let effect = match asks {
                    Asks::None { scope, inside } if decides(scope, left) => format!(
                        "As soon as one `{name}` satisfies `{}`, the implication asks nothing of \
                         any other",
                        format_prop_inline(inside)
                    ),
                    Asks::None { .. }
                    | Asks::Every(_)
                    | Asks::Any(_)
                    | Asks::Figure(_)
                    | Asks::Unquoted => asks.text(name),
                };
                let instead = match (left, right) {
                    (Prop::Not(unless), Prop::Not(of)) => self.tied(name, of, unless, bound),
                    _ => None,
                };
                self.report(name, Joined::Implies, effect, instead);
            }
        }
        let mut part = source.closed(|_| Asks::Every(whole));
        for (name, asks) in then.closed(|site| site).keeps {
            part.keeps.entry(name).or_insert(asks);
        }
        part
    }

    /// `not Shipped(o) or Paid(o)`: one branch keeps the name to itself,
    /// and another uses it again.
    fn branches(&mut self, branches: &[&'a Prop], bound: &Bound<'a>) -> Part<'a> {
        let parts: Vec<Part<'a>> = branches.iter().map(|b| self.prop(b, bound)).collect();
        for (i, part) in parts.iter().enumerate() {
            for (name, asks) in &part.keeps {
                if part.binds.contains_key(name) {
                    continue;
                }
                let again = parts
                    .iter()
                    .enumerate()
                    .find_map(|(j, other)| (i != j).then(|| other.uses(name)).flatten());
                if let Some(again) = again {
                    let instead = match branches {
                        [Prop::Not(of), then] | [then, Prop::Not(of)] => {
                            self.tied(name, of, then, bound)
                        }
                        _ => None,
                    };
                    // A branch any one `name` satisfies settles the `or`.
                    let settles = |asks: Asks<'a>| match asks {
                        Asks::Any(scope) => branches.iter().any(|b| std::ptr::eq(*b, scope)),
                        Asks::None { .. } | Asks::Every(_) | Asks::Figure(_) | Asks::Unquoted => {
                            false
                        }
                    };
                    let effect = [*asks, again]
                        .into_iter()
                        .find(|a| settles(*a))
                        .map_or_else(
                            || asks.text(name),
                            |any| {
                                format!(
                                    "As soon as one `{name}` satisfies `{}`, the whole holds for \
                                 every other",
                                    any.scope()
                                )
                            },
                        );
                    self.report(name, Joined::Or, effect, instead);
                }
            }
        }
        let mut whole = Part::default();
        let shared: Vec<&'a Var> = parts.first().map_or_else(Vec::new, |first| {
            first
                .binds
                .keys()
                .copied()
                .filter(|name| parts.iter().all(|p| p.binds.contains_key(name)))
                .collect()
        });
        for part in parts {
            for (name, asks) in part.binds {
                if shared.contains(&name) {
                    whole.binds.entry(name).or_insert(asks);
                } else {
                    whole.keeps.entry(name).or_insert(asks);
                }
            }
            for (name, asks) in part.keeps {
                whole.keeps.entry(name).or_insert(asks);
            }
        }
        whole
    }

    /// `binds and reads`, where that order ties every name.
    fn swapped(
        &self,
        name: &Var,
        reads: &'a Prop,
        binds: &'a Prop,
        bound: &Bound<'a>,
    ) -> Option<String> {
        self.ties(
            name,
            binds,
            Prop::And(vec![binds.clone(), reads.clone()]),
            bound,
        )
    }

    /// `of implies then`, where `of` binds the name for `then` and the
    /// result ties every other name too.
    fn tied(&self, name: &Var, of: &'a Prop, then: &'a Prop, bound: &Bound<'a>) -> Option<String> {
        let instead = Prop::Implies {
            left: Box::new(of.clone()),
            right: Box::new(then.clone()),
        };
        self.ties(name, of, instead, bound)
    }

    /// `instead` as written, if `first` binds the name and no two parts
    /// of the result seem to share a name they do not.
    fn ties(&self, name: &Var, first: &Prop, instead: Prop, bound: &Bound<'_>) -> Option<String> {
        if !self.suggest {
            return None;
        }
        let mut again = Walk {
            owner: String::new(),
            definitions: self.definitions,
            free: Bound::new(),
            suggest: false,
            followed: BTreeSet::new(),
            reported: BTreeSet::new(),
            out: Vec::new(),
        };
        let binds = again.prop(first, bound).binds.contains_key(name);
        again.prop(&instead, bound);
        (binds && again.out.is_empty()).then(|| format_prop_inline(&instead))
    }

    fn report(&mut self, name: &'a Var, joined: Joined, effect: String, instead: Option<String>) {
        if self.reported.insert((self.owner.clone(), name)) {
            self.out.push(Lint::NameNotShared {
                owner: self.owner.clone(),
                name: name.to_string(),
                joined,
                free_in_a_call: self.free.contains(name),
                effect,
                instead,
            });
        }
    }
}

fn variables(args: &[Term]) -> impl Iterator<Item = &Var> {
    args.iter().filter_map(|arg| match arg {
        Term::Var(v) => Some(v),
        Term::Wildcard | Term::Literal(_) | Term::Actor | Term::DecidedAt => None,
    })
}

fn binding<'a>(args: &'a [Term], site: &'a Prop, bound: &Bound<'a>) -> Part<'a> {
    Part {
        binds: variables(args)
            .filter(|v| !bound.contains(v))
            .map(|v| (v, Asks::Any(site)))
            .collect(),
        keeps: Names::new(),
    }
}
