//! What a transformation body reads from history, position by position:
//! the storage access plan an adapter loads by.
//!
//! Before a body runs, some of its claim patterns already fix values at
//! some positions: a literal, `actor`, or a parameter no statement
//! rebinds. Every evaluation of such a pattern matches only rows equal to
//! those values there, so a load that keeps, for each read predicate, the
//! rows matching any of its patterns' known coordinates contains every row
//! the body can observe. One pattern with no known coordinate makes its
//! predicate whole. The plan is static; the values arrive with the
//! transition.
//!
//! A `bind` of one claim pattern with a known coordinate makes its other
//! variables known to the statements after it, each as the value some
//! matching row holds at that position. The kernel binds only rows of
//! the snapshot, so a load keeping the rows equal to any such value
//! holds every row a later pattern can match, and a chain is keyed as
//! far as each link is keyed by the one before it. Inside a rule, a
//! keyed pattern keys the patterns beside it, a condition's call keys the
//! conjuncts after it by what its body's patterns bind, and a `forall`'s
//! source keys its body. A variable ranging over a collection parameter, through a `for`, a `forall ... in`, or a
//! membership test beside a pattern in one conjunction, is known as one
//! of that parameter's elements. A key a `let` produces is still unknown
//! here and makes its reads whole.
//!
//! A key found later in a conjunction, or a membership test there, also
//! narrows the patterns before it. That cannot change a decision, but it
//! drops rows that matched before the conjunction failed, and a refusal
//! names those. [`ReadPlan::in_order`] keys a pattern only by what comes
//! before it, for a reader that has a refusal to describe.
//!
//! Admits are kept apart from reads: an interpreter needs the admitted
//! predicates' membership to tell an effective admission from a repeat,
//! while a route that writes the delta and lets the database say what
//! changed does not.

use std::collections::{BTreeMap, BTreeSet};

use crate::definitions::DefinitionTable;
use crate::ir::{
    Claim, Definition, DefinitionName, LoopBinding, PredicateName, Prop, RuleName, Stmt, Term,
    Transformation, Value, ValueExpr, Var,
};
use crate::propose::Transition;
use crate::state::EvalValue;

/// A term whose value is fixed before the body runs, or is one of the
/// values a snapshot row holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnownTerm {
    Literal(Value),
    Actor,
    Parameter(Var),
    /// The value at `position` of a `predicate` row matching the
    /// coordinates `of`: what a `bind` earlier in the body found there.
    /// `of` is never empty.
    Field {
        predicate: PredicateName,
        position: usize,
        of: Vec<(usize, KnownTerm)>,
    },
    /// One of the elements of the collection `parameter` carries.
    Element {
        parameter: Var,
    },
    /// The value at `place` of a row of the collection `row` names. Two
    /// places of one row are held by one element together.
    Place {
        row: Row,
        place: usize,
    },
    /// The seed's value, or a value reached from it by following `link`
    /// any number of times: what a condition that walks a tree up from a
    /// known part can ask about.
    Reached {
        seed: Box<KnownTerm>,
        link: Link,
    },
}

/// The row a `for` is at, in the collection `parameter` carries.
/// `nesting` counts the enclosing loops over the same collection, each at
/// a row of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub parameter: Var,
    pub nesting: usize,
}

/// One step through a two-place predicate: from a row whose coordinate
/// `from` holds a value already reached, to the value at `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub predicate: PredicateName,
    pub from: usize,
    pub to: usize,
}

/// A known coordinate with the transition's values in place: a value,
/// or the value at `position` of a `predicate` row matching `of`. A
/// loader resolves the second against the database, a reference
/// implementation against the whole state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Value(EvalValue),
    Field {
        predicate: PredicateName,
        position: usize,
        of: Vec<(usize, Key)>,
    },
    /// Any of these values: a collection argument's elements, each once,
    /// never more than [`MAX_ELEMENT_KEYS`].
    OneOf(Vec<EvalValue>),
    /// The value at one place of each of a collection's rows, in their
    /// order and repeated as they repeat it, so that the places of one
    /// `row` line up. No more than [`MAX_ELEMENT_KEYS`] are distinct.
    Place {
        row: Row,
        values: Vec<EvalValue>,
    },
    /// The seed's values and every value reached from them through
    /// `link`. A loader walks the link in the database.
    Reached {
        seed: Box<Key>,
        link: Link,
    },
}

/// The most elements a collection may hold and still key a read; a
/// larger one reads its predicate whole. Measured at this size an index
/// seek over the elements already locks the relation, as a whole read
/// does, so keys beyond it narrow nothing, and the statement stays far
/// from PostgreSQL's limit on bound parameters, one per element.
pub const MAX_ELEMENT_KEYS: usize = 1_000;

/// The most subqueries one key may nest in the load's statement; a name
/// a deeper key would find stays unknown, and what it keys reads whole.
/// Calls that each call the next more than once nest keys exponentially
/// deep, and PostgreSQL's parser gives up a few hundred deep. Every
/// programme measured stays under twenty.
const MAX_KEY_SUBQUERIES: usize = 64;

impl Key {
    /// Whether any predicate the key reads through is one of `these`.
    pub fn reads_any(&self, these: &BTreeSet<PredicateName>) -> bool {
        match self {
            Key::Value(_) | Key::OneOf(_) | Key::Place { .. } => false,
            Key::Field { predicate, of, .. } => {
                these.contains(predicate) || of.iter().any(|(_, key)| key.reads_any(these))
            }
            Key::Reached { seed, link } => these.contains(&link.predicate) || seed.reads_any(these),
        }
    }
}

/// One claim pattern's known coordinates, all of which a matching row
/// satisfies at once. Never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyedPattern {
    pub coordinates: Vec<(usize, KnownTerm)>,
}

/// How much of one predicate a body can observe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadFilter {
    /// Some pattern fixes nothing: every row.
    Whole,
    /// Rows matching any of these patterns' coordinates.
    Keyed(Vec<KeyedPattern>),
}

impl ReadFilter {
    fn add(&mut self, coordinates: Vec<(usize, KnownTerm)>) {
        if coordinates.is_empty() {
            *self = ReadFilter::Whole;
            return;
        }
        if let ReadFilter::Keyed(patterns) = self {
            insert(patterns, KeyedPattern { coordinates });
        }
    }

    /// Both filters' rows.
    pub fn union(&mut self, other: &ReadFilter) {
        match (&mut *self, other) {
            (ReadFilter::Whole, _) => {}
            (_, ReadFilter::Whole) => *self = ReadFilter::Whole,
            (ReadFilter::Keyed(mine), ReadFilter::Keyed(theirs)) => {
                for pattern in theirs {
                    insert(mine, pattern.clone());
                }
            }
        }
    }

    /// The coordinates as keys, for one transition. `None` when the
    /// filter is whole.
    pub fn resolve(
        &self,
        transformation: &Transformation,
        transition: &Transition,
    ) -> Option<Vec<Vec<(usize, Key)>>> {
        let ReadFilter::Keyed(patterns) = self else {
            return None;
        };
        patterns
            .iter()
            .map(|pattern| resolve_coordinates(&pattern.coordinates, transformation, transition))
            .collect()
    }
}

/// A pattern fixing everything another fixes matches only rows the other
/// matches, so the filter keeps the one fixing less. A keyed bind
/// followed by a retract of the row it found would otherwise add a key on
/// every other position, over values few rows tell apart.
fn insert(patterns: &mut Vec<KeyedPattern>, pattern: KeyedPattern) {
    let within = |narrow: &KeyedPattern, wide: &KeyedPattern| {
        narrow
            .coordinates
            .iter()
            .all(|c| wide.coordinates.contains(c))
    };
    if patterns.iter().any(|kept| within(kept, &pattern)) {
        return;
    }
    patterns.retain(|kept| !within(&pattern, kept));
    patterns.push(pattern);
}

fn resolve_coordinates(
    coordinates: &[(usize, KnownTerm)],
    transformation: &Transformation,
    transition: &Transition,
) -> Option<Vec<(usize, Key)>> {
    coordinates
        .iter()
        .map(|(position, term)| Some((*position, resolve_term(term, transformation, transition)?)))
        .collect()
}

fn resolve_term(
    term: &KnownTerm,
    transformation: &Transformation,
    transition: &Transition,
) -> Option<Key> {
    let key = match term {
        KnownTerm::Literal(v) => Key::Value(EvalValue::from(v)),
        KnownTerm::Actor => Key::Value(EvalValue::Subject(transition.actor.clone())),
        KnownTerm::Parameter(p) => {
            let index = transformation.parameters.iter().position(|q| q == p)?;
            Key::Value(transition.args.get(index)?.clone())
        }
        KnownTerm::Field {
            predicate,
            position,
            of,
        } => Key::Field {
            predicate: predicate.clone(),
            position: *position,
            of: resolve_coordinates(of, transformation, transition)?,
        },
        KnownTerm::Element { parameter } => Key::OneOf(distinct(collection(
            parameter,
            transformation,
            transition,
        )?)?),
        KnownTerm::Place { row, place } => {
            let values: Vec<EvalValue> = collection(&row.parameter, transformation, transition)?
                .iter()
                .map(|item| items(item)?.get(*place).cloned())
                .collect::<Option<_>>()?;
            distinct(&values)?;
            Key::Place {
                row: row.clone(),
                values,
            }
        }
        KnownTerm::Reached { seed, link } => Key::Reached {
            seed: Box::new(resolve_term(seed, transformation, transition)?),
            link: link.clone(),
        },
    };
    Some(key)
}

/// The collection a parameter carries.
fn collection<'a>(
    parameter: &Var,
    transformation: &Transformation,
    transition: &'a Transition,
) -> Option<&'a [EvalValue]> {
    let index = transformation
        .parameters
        .iter()
        .position(|q| q == parameter)?;
    items(transition.args.get(index)?)
}

fn items(value: &EvalValue) -> Option<&[EvalValue]> {
    if let EvalValue::Collection(items) = value {
        Some(items)
    } else {
        None
    }
}

/// The values, each once, unless they are too many to key a read.
fn distinct(values: &[EvalValue]) -> Option<Vec<EvalValue>> {
    let mut distinct: Vec<EvalValue> = Vec::new();
    for value in values {
        if !distinct.contains(value) {
            if distinct.len() == MAX_ELEMENT_KEYS {
                return None;
            }
            distinct.push(value.clone());
        }
    }
    Some(distinct)
}

/// A transformation's reads and admits, by predicate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadPlan {
    /// Predicates the body consults: gates, lookups, sums, retract
    /// patterns, through definitions.
    pub reads: BTreeMap<PredicateName, ReadFilter>,
    /// Predicates the body admits, keyed by the admitted claim's known
    /// coordinates: enough to tell whether the claim is already present.
    pub admits: BTreeMap<PredicateName, ReadFilter>,
}

/// A body read that makes its predicate whole, and where it is: the
/// top-level statement (counted from 1), the name of the rule it sits in
/// when that rule has one, and the definitions it was reached through,
/// outermost first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WholeRead {
    pub predicate: PredicateName,
    pub statement: usize,
    pub rule: Option<RuleName>,
    pub through: Vec<DefinitionName>,
}

impl ReadPlan {
    pub fn of(transformation: &Transformation, definitions: &[Definition]) -> Self {
        let mut plan = ReadPlan::default();
        Self::walk(
            transformation,
            definitions,
            &mut plan,
            Keyed::EitherWay,
            None,
        );
        plan
    }

    /// [`ReadPlan::of`] with each pattern keyed only by what comes before
    /// it, so a load by this plan holds every row the kernel matches on
    /// its way to the conjunct that fails.
    pub fn in_order(transformation: &Transformation, definitions: &[Definition]) -> Self {
        let mut plan = ReadPlan::default();
        Self::walk(transformation, definitions, &mut plan, Keyed::InOrder, None);
        plan
    }

    /// Every read that makes its predicate whole, in body order, each
    /// place once: what to key, for a body whose loads contend.
    pub fn whole_reads(
        transformation: &Transformation,
        definitions: &[Definition],
    ) -> Vec<WholeRead> {
        let mut trace = Trace::default();
        Self::walk(
            transformation,
            definitions,
            &mut ReadPlan::default(),
            Keyed::EitherWay,
            Some(&mut trace),
        );
        trace.found
    }

    /// The one analysis behind both: `trace`, when given, also records
    /// where each read lost its keys. The proposal path passes none and
    /// builds no records.
    fn walk(
        transformation: &Transformation,
        definitions: &[Definition],
        plan: &mut ReadPlan,
        keyed: Keyed,
        trace: Option<&mut Trace>,
    ) {
        let mut rebound = BTreeSet::new();
        let mut let_bound = BTreeSet::new();
        for stmt in &transformation.body {
            rebound_names(stmt, &mut rebound);
            let_names(stmt, &mut let_bound);
        }
        let mut known: Env = transformation
            .parameters
            .iter()
            .filter(|p| !rebound.contains(*p))
            .map(|p| (p.clone(), KnownTerm::Parameter(p.clone())))
            .collect();
        let mut walker = Walker {
            definitions: DefinitionTable::new(definitions),
            rebound,
            let_bound,
            plan,
            keyed,
            loops: Vec::new(),
            trace,
        };
        for (index, stmt) in transformation.body.iter().enumerate() {
            if let Some(trace) = walker.trace.as_deref_mut() {
                trace.statement = index + 1;
            }
            walker.stmt(stmt, &known, &mut BTreeSet::new());
            walker.extend(stmt, &mut known);
        }
    }
}

/// Names a body binds as it runs: unknown before it does. A `for x in`
/// loop's own variable counts; [`let_names`] leaves it out.
fn rebound_names(stmt: &Stmt, out: &mut BTreeSet<Var>) {
    crate::fold::walk_stmt(stmt, &mut |node| {
        if let crate::fold::Node::Stmt(Stmt::Let { name, .. } | Stmt::LetNewSubject { name }) = node
        {
            out.insert(name.clone());
        } else if let crate::fold::Node::Stmt(Stmt::For { binding, .. }) = node {
            out.extend(binding.names().cloned());
        }
    });
}

/// Names a `let` or a `new Subject()` binds, anywhere in the body: a
/// loop binding so named is replaced as the body runs, so it is never
/// known as an element.
fn let_names(stmt: &Stmt, out: &mut BTreeSet<Var>) {
    crate::fold::walk_stmt(stmt, &mut |node| {
        if let crate::fold::Node::Stmt(Stmt::Let { name, .. } | Stmt::LetNewSubject { name }) = node
        {
            out.insert(name.clone());
        }
    });
}

/// The variables known at a point, and what they are known as.
type Env = BTreeMap<Var, KnownTerm>;

struct Walker<'a> {
    definitions: DefinitionTable<'a>,
    /// Names some statement binds as the body runs: never known.
    rebound: BTreeSet<Var>,
    /// Names a `let` or a `new Subject()` binds: never an element.
    let_bound: BTreeSet<Var>,
    plan: &'a mut ReadPlan,
    keyed: Keyed,
    /// The collections the enclosing `for`s walk, outermost first.
    loops: Vec<Var>,
    trace: Option<&'a mut Trace>,
}

/// Which way a key travels between the conjuncts of a conjunction.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keyed {
    /// To the conjuncts after it, and back to the patterns before it.
    EitherWay,
    /// Only to the conjuncts after it.
    InOrder,
}

/// Where the walk is, and the whole reads found so far, for
/// [`ReadPlan::whole_reads`].
#[derive(Default)]
struct Trace {
    statement: usize,
    rule: Option<RuleName>,
    through: Vec<DefinitionName>,
    found: Vec<WholeRead>,
}

impl Walker<'_> {
    fn stmt(&mut self, stmt: &Stmt, known: &Env, seen: &mut BTreeSet<DefinitionName>) {
        match stmt {
            Stmt::Require { prop, name } | Stmt::BindOne { prop, name } => {
                let outer = match (self.trace.as_deref_mut(), name) {
                    (Some(trace), Some(_)) => {
                        Some(std::mem::replace(&mut trace.rule, name.clone()))
                    }
                    _ => None,
                };
                self.prop(prop, known, seen);
                if let (Some(trace), Some(outer)) = (self.trace.as_deref_mut(), outer) {
                    trace.rule = outer;
                }
            }
            Stmt::Let { value, .. } => self.value(value, known, seen),
            Stmt::LetNewSubject { .. } | Stmt::Emit(_) => {}
            Stmt::Assert(Claim { predicate, args }) => {
                let coordinates = coordinates(args, known);
                self.plan
                    .admits
                    .entry(predicate.clone())
                    .or_insert_with(|| ReadFilter::Keyed(Vec::new()))
                    .add(coordinates);
            }
            Stmt::Retract { predicate, args } => self.pattern(predicate, args, known),
            Stmt::ForEach {
                predicate,
                args,
                body,
            } => {
                // The pattern is read as a `bind`'s is, and what it binds
                // is known to the body as a `bind`'s is to its block.
                self.pattern(predicate, args, known);
                let mut known = known.clone();
                self.fields(predicate, args, &mut known);
                for inner in body {
                    self.stmt(inner, &known, seen);
                    self.extend(inner, &mut known);
                }
            }
            Stmt::For {
                binding,
                collection,
                body,
            } => {
                self.value(collection, known, seen);
                let mut known = known.clone();
                for name in binding.names() {
                    known.remove(name);
                }
                let walked = if let ValueExpr::Term(Term::Var(source)) = collection {
                    Some(source)
                } else {
                    None
                };
                if let Some(source) = walked {
                    match binding {
                        LoopBinding::Item(name) => self.element(name, source, &mut known),
                        LoopBinding::Row(places) => {
                            let row = Row {
                                parameter: source.clone(),
                                nesting: self.loops.iter().filter(|p| *p == source).count(),
                            };
                            for (place, name) in places.iter().enumerate() {
                                if let Some(name) = name {
                                    let term = KnownTerm::Place {
                                        row: row.clone(),
                                        place,
                                    };
                                    self.of_collection(name, source, term, &mut known);
                                }
                            }
                        }
                    }
                }
                self.loops.extend(walked.cloned());
                for inner in body {
                    self.stmt(inner, &known, seen);
                    self.extend(inner, &mut known);
                }
                if walked.is_some() {
                    self.loops.pop();
                }
            }
            Stmt::If {
                when,
                then,
                otherwise,
            } => {
                self.prop(when, known, seen);
                for branch in [then, otherwise] {
                    let mut known = known.clone();
                    for inner in branch {
                        self.stmt(inner, &known, seen);
                        self.extend(inner, &mut known);
                    }
                }
            }
        }
    }

    /// `binding` ranges over the elements of `source`.
    fn element(&self, binding: &Var, source: &Var, known: &mut Env) {
        let term = KnownTerm::Element {
            parameter: source.clone(),
        };
        self.of_collection(binding, source, term, known);
    }

    /// `binding` is `term`, a value of the collection `source`: known so
    /// when `source` is a parameter known as itself and nothing else binds
    /// the name.
    fn of_collection(&self, binding: &Var, source: &Var, term: KnownTerm, known: &mut Env) {
        if known.contains_key(binding) || self.let_bound.contains(binding) {
            return;
        }
        if matches!(known.get(source), Some(KnownTerm::Parameter(p)) if p == source) {
            known.insert(binding.clone(), term);
        }
    }

    /// The environment each conjunct of a conjunction is walked in. The
    /// kernel matches a conjunction left to right, so its leading run of
    /// patterns and membership tests is matched before anything that can
    /// raise, and a narrowed load must not change which rows reach a
    /// conjunct that can.
    ///
    /// An element of a known parameter is known to every conjunct. A keyed
    /// pattern in the run makes the names it binds known to every conjunct
    /// after it and to the patterns just before it, never across a
    /// membership test, which can raise (`In expects a collection`), and
    /// never to itself. A call in the run makes what its body's patterns
    /// key known to the conjuncts after it only: its body can raise, so
    /// the run of membership tests stops there. Under [`Keyed::InOrder`]
    /// nothing reaches back.
    ///
    /// Also returns what the run makes known, for a reader of the whole
    /// conjunction.
    fn members(
        &self,
        conjuncts: &[Prop],
        known: &Env,
        seen: &mut BTreeSet<DefinitionName>,
    ) -> (Vec<Env>, Env) {
        // Two limits: what may be keyed backwards stops at the first call,
        // whose body can raise; what may be keyed forwards runs on through
        // calls, since a call binds as a pattern does.
        let backward_limit = conjuncts
            .iter()
            .position(|c| !matches!(c, Prop::Claim { .. } | Prop::In(..)))
            .unwrap_or(conjuncts.len());
        let forward_limit = conjuncts
            .iter()
            .position(|c| !matches!(c, Prop::Claim { .. } | Prop::In(..) | Prop::Defined { .. }))
            .unwrap_or(conjuncts.len());
        let mut env = known.clone();
        let member = |conjunct: &Prop, env: &mut Env| {
            if let Prop::In(Term::Var(x), ValueExpr::Term(Term::Var(source))) = conjunct {
                self.element(x, source, env);
            }
        };
        if self.keyed == Keyed::EitherWay {
            for conjunct in &conjuncts[..backward_limit] {
                member(conjunct, &mut env);
            }
        }
        let mut envs = Vec::with_capacity(conjuncts.len());
        let mut at = 0;
        while at < conjuncts.len() {
            if at < forward_limit
                && let Prop::Defined { name, args } = &conjuncts[at]
            {
                envs.push(env.clone());
                let made = self.call_binds(name, args, &env, seen);
                env.extend(made);
                at += 1;
                continue;
            }
            let mut block = conjuncts[at..forward_limit.max(at)]
                .iter()
                .take_while(|c| matches!(c, Prop::Claim { .. }))
                .count();
            if self.keyed == Keyed::InOrder {
                block = block.min(1);
            }
            if block == 0 {
                envs.push(env.clone());
                if at < backward_limit {
                    member(&conjuncts[at], &mut env);
                }
                at += 1;
                continue;
            }
            let patterns = &conjuncts[at..at + block];
            // A key found later in the block can key a pattern earlier in
            // it, and what that pattern then binds can key others: scan
            // until nothing new is known. Each pass learns a name or ends.
            let mut own: Vec<Vec<Var>> = vec![Vec::new(); block];
            loop {
                let mut learned = false;
                for (names, pattern) in own.iter_mut().zip(patterns) {
                    if let Prop::Claim { predicate, args } = pattern {
                        let made = self.fields(predicate, args, &mut env);
                        learned |= !made.is_empty();
                        names.extend(made);
                    }
                }
                if !learned {
                    break;
                }
            }
            for names in &own {
                let mut inner = env.clone();
                for name in names {
                    inner.remove(name);
                }
                envs.push(inner);
            }
            at += block;
        }
        (envs, env)
    }

    /// What holding `prop` makes known: the names its patterns bind, keyed
    /// as [`Walker::members`] keys them. Records no reads.
    fn binds(&self, prop: &Prop, known: &Env, seen: &mut BTreeSet<DefinitionName>) -> Env {
        let mut env = known.clone();
        match prop {
            Prop::Claim { predicate, args } => {
                self.fields(predicate, args, &mut env);
            }
            Prop::And(conjuncts) => env = self.members(conjuncts, known, seen).1,
            Prop::Defined { name, args } => env.extend(self.call_binds(name, args, known, seen)),
            Prop::Implies { .. }
            | Prop::Exists { .. }
            | Prop::Or(_)
            | Prop::Pre(_)
            | Prop::Not(_)
            | Prop::Xor(..)
            | Prop::Eq(..)
            | Prop::Neq(..)
            | Prop::Compare { .. }
            | Prop::In(..)
            | Prop::Forall { .. } => {}
        }
        env
    }

    /// The caller's names a condition's call binds, each known as its
    /// body's patterns key the parameter it is passed for. Every value the
    /// call binds is one some keyed row holds, so a read keyed by it holds
    /// every row a later pattern can match. A condition that calls itself
    /// does so from a branch of an `or`, which binds nothing here.
    fn call_binds(
        &self,
        name: &DefinitionName,
        args: &[Term],
        known: &Env,
        seen: &mut BTreeSet<DefinitionName>,
    ) -> Vec<(Var, KnownTerm)> {
        let definitions = self.definitions;
        definitions.enter(name, seen, |def, seen| {
            let Some(body) = def.body.as_prop() else {
                return Vec::new();
            };
            let inner: Env = def
                .parameters
                .iter()
                .zip(args)
                .filter_map(|(param, arg)| known_term(arg, known).map(|term| (param.clone(), term)))
                .collect();
            let found = self.binds(body, &inner, seen);
            def.parameters
                .iter()
                .zip(args)
                .filter_map(|(param, arg)| {
                    let Term::Var(name) = arg else { return None };
                    if known.contains_key(name)
                        || self.rebound.contains(name)
                        || inner.contains_key(param)
                    {
                        return None;
                    }
                    found.get(param).map(|term| (name.clone(), term.clone()))
                })
                .collect()
        })
    }

    /// What a statement makes known to the statements after it in its
    /// block: a `bind` of one claim pattern with a known coordinate fixes
    /// each variable it binds to that row's value at the variable's
    /// position, and a `bind` of a condition's call what the call binds.
    /// A name already known, or bound as the body runs, is left as it is.
    fn extend(&self, stmt: &Stmt, known: &mut Env) {
        let Stmt::BindOne { prop, .. } = stmt else {
            return;
        };
        if let Prop::Claim { predicate, args } = prop {
            self.fields(predicate, args, known);
        } else if let Prop::Defined { name, args } = prop {
            let made = self.call_binds(name, args, known, &mut BTreeSet::new());
            known.extend(made);
        }
    }

    /// What a claim pattern with a known coordinate makes known: each
    /// variable it binds is that row's value at the variable's position.
    /// Returns the names it made known.
    fn fields(&self, predicate: &PredicateName, args: &[Term], known: &mut Env) -> Vec<Var> {
        let of = coordinates(args, known);
        let mut made = Vec::new();
        if of.is_empty() {
            return made;
        }
        if 1 + of.iter().map(|(_, t)| subqueries(t)).sum::<usize>() > MAX_KEY_SUBQUERIES {
            return made;
        }
        for (position, term) in args.iter().enumerate() {
            if let Term::Var(name) = term
                && !known.contains_key(name)
                && !self.rebound.contains(name)
            {
                known.insert(
                    name.clone(),
                    KnownTerm::Field {
                        predicate: predicate.clone(),
                        position,
                        of: of.clone(),
                    },
                );
                made.push(name.clone());
            }
        }
        made
    }

    fn pattern(&mut self, predicate: &PredicateName, args: &[Term], known: &Env) {
        let coordinates = coordinates(args, known);
        if let Some(trace) = self.trace.as_deref_mut()
            && coordinates.is_empty()
        {
            let read = WholeRead {
                predicate: predicate.clone(),
                statement: trace.statement,
                rule: trace.rule.clone(),
                through: trace.through.clone(),
            };
            if !trace.found.contains(&read) {
                trace.found.push(read);
            }
        }
        self.plan
            .reads
            .entry(predicate.clone())
            .or_insert_with(|| ReadFilter::Keyed(Vec::new()))
            .add(coordinates);
    }

    fn prop(&mut self, prop: &Prop, known: &Env, seen: &mut BTreeSet<DefinitionName>) {
        match prop {
            Prop::Claim { predicate, args } => self.pattern(predicate, args, known),
            // The definition's parameters are known as whatever the call
            // passes for them, when that is known; its body is walked in
            // that environment, so a nested call inherits the same rule.
            Prop::Defined { name, args } => {
                let definitions = self.definitions;
                if let Some(trace) = self.trace.as_deref_mut() {
                    trace.through.push(name.clone());
                }
                definitions.enter(name, seen, |def, seen| {
                    // A condition that calls itself reads its claims
                    // again under other arguments. When it walks one
                    // link up from a known argument, every argument it
                    // asks about is reached from that one; otherwise
                    // nothing is known in its body.
                    let inner: Env = if crate::recursion::asks_itself(def) {
                        crate::recursion::single_link(def)
                            .and_then(|walk| {
                                let seed = known_term(args.get(walk.walked)?, known)?;
                                let mut inner = Env::new();
                                inner.insert(
                                    def.parameters[walk.walked].clone(),
                                    KnownTerm::Reached {
                                        seed: Box::new(seed),
                                        link: walk.link,
                                    },
                                );
                                Some(inner)
                            })
                            .unwrap_or_default()
                    } else {
                        def.parameters
                            .iter()
                            .zip(args)
                            .filter_map(|(param, arg)| {
                                known_term(arg, known).map(|term| (param.clone(), term))
                            })
                            .collect()
                    };
                    if let Some(body) = def.body.as_prop() {
                        self.prop(body, &inner, seen);
                    }
                });
                if let Some(trace) = self.trace.as_deref_mut() {
                    trace.through.pop();
                }
            }
            Prop::And(props) => {
                let (envs, _) = self.members(props, known, seen);
                for (p, known) in props.iter().zip(envs) {
                    self.prop(p, &known, seen);
                }
            }
            Prop::Or(props) => {
                for p in props {
                    self.prop(p, known, seen);
                }
            }
            Prop::Implies { left, right } | Prop::Xor(left, right) => {
                self.prop(left, known, seen);
                self.prop(right, known, seen);
            }
            Prop::Not(p) | Prop::Pre(p) => self.prop(p, known, seen),
            Prop::Exists { binding, body } => {
                let mut inner = known.clone();
                inner.remove(binding);
                self.prop(body, &inner, seen);
            }
            Prop::Forall {
                binding,
                source,
                body,
            } => {
                self.prop(source, known, seen);
                let mut inner = known.clone();
                inner.remove(binding);
                // The body runs once for each binding the source finds.
                inner = self.binds(source, &inner, seen);
                if let Prop::In(Term::Var(x), ValueExpr::Term(Term::Var(collection))) = &**source
                    && x == binding
                {
                    self.element(binding, collection, &mut inner);
                }
                self.prop(body, &inner, seen);
            }
            Prop::Eq(l, r)
            | Prop::Neq(l, r)
            | Prop::Compare {
                left: l, right: r, ..
            } => {
                self.value(l, known, seen);
                self.value(r, known, seen);
            }
            Prop::In(_, _) => {}
        }
    }

    fn value(&mut self, expr: &ValueExpr, known: &Env, seen: &mut BTreeSet<DefinitionName>) {
        match expr {
            ValueExpr::ValueOf {
                predicate,
                args,
                default,
                ..
            } => {
                self.pattern(predicate, args, known);
                if let Some(d) = default {
                    self.value(d, known, seen);
                }
            }
            ValueExpr::Arith { left, right, .. } => {
                self.value(left, known, seen);
                self.value(right, known, seen);
            }
            ValueExpr::Sum { value, body, .. } => {
                self.value(value, known, seen);
                self.prop(body, known, seen);
            }
            ValueExpr::Extremum { body, .. } => self.prop(body, known, seen),
            ValueExpr::Cond {
                when,
                then,
                otherwise,
            } => {
                self.prop(when, known, seen);
                self.value(then, known, seen);
                self.value(otherwise, known, seen);
            }
            ValueExpr::Call { args, .. } => {
                for a in args {
                    self.value(a, known, seen);
                }
            }
            // The body's reads are followed under what the arguments are
            // known as, as a condition's are.
            ValueExpr::Defined { name, args } => {
                for a in args {
                    self.value(a, known, seen);
                }
                let definitions = self.definitions;
                if let Some(trace) = self.trace.as_deref_mut() {
                    trace.through.push(name.clone());
                }
                definitions.enter(name, seen, |def, seen| {
                    let inner: Env = def
                        .parameters
                        .iter()
                        .zip(args)
                        .filter_map(|(param, arg)| match arg {
                            ValueExpr::Term(term) => {
                                known_term(term, known).map(|t| (param.clone(), t))
                            }
                            ValueExpr::Arith { .. }
                            | ValueExpr::Sum { .. }
                            | ValueExpr::Extremum { .. }
                            | ValueExpr::ValueOf { .. }
                            | ValueExpr::Cond { .. }
                            | ValueExpr::Call { .. }
                            | ValueExpr::Defined { .. } => None,
                        })
                        .collect();
                    if let Some(body) = def.body.as_value() {
                        self.value(body, &inner, seen);
                    }
                });
                if let Some(trace) = self.trace.as_deref_mut() {
                    trace.through.pop();
                }
            }
            ValueExpr::Term(_) => {}
        }
    }
}

/// What a pattern's argument is known as, if anything.
fn known_term(term: &Term, known: &Env) -> Option<KnownTerm> {
    match term {
        Term::Literal(v) => Some(KnownTerm::Literal(v.clone())),
        Term::Actor => Some(KnownTerm::Actor),
        Term::Var(v) => known.get(v).cloned(),
        Term::Wildcard | Term::DecidedAt => None,
    }
}

/// The subqueries a key nests in the load's statement.
fn subqueries(term: &KnownTerm) -> usize {
    match term {
        KnownTerm::Field { of, .. } => 1 + of.iter().map(|(_, t)| subqueries(t)).sum::<usize>(),
        KnownTerm::Reached { seed, .. } => 1 + subqueries(seed),
        KnownTerm::Literal(_)
        | KnownTerm::Actor
        | KnownTerm::Parameter(_)
        | KnownTerm::Element { .. }
        | KnownTerm::Place { .. } => 0,
    }
}

fn coordinates(args: &[Term], known: &Env) -> Vec<(usize, KnownTerm)> {
    args.iter()
        .enumerate()
        .filter_map(|(i, term)| known_term(term, known).map(|t| (i, t)))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{let_names, rebound_names};
    use crate::ir::{LoopBinding, Stmt, ValueExpr, Var};
    use crate::ir_builder::{claim, for_each, let_, let_new_subject, var};

    /// Both walks find a `let` and a `new Subject()` at any depth, under
    /// an `if`, a `for` and a `for Pattern`. Only `rebound_names` counts a
    /// `for x in` loop's own variable: the loop rebinds it each turn, but
    /// a `let` is what replaces a pattern loop's element.
    #[test]
    fn a_for_loops_variable_is_rebound_but_not_let_bound() {
        let body = vec![Stmt::For {
            binding: LoopBinding::Item(Var::from("x")),
            collection: ValueExpr::Term(var("items")),
            body: vec![
                let_("a", ValueExpr::Term(var("x"))),
                Stmt::If {
                    when: claim("P", vec![var("x")]),
                    then: vec![let_new_subject("b")],
                    otherwise: vec![for_each(
                        "Q",
                        vec![var("y")],
                        vec![let_("c", ValueExpr::Term(var("y")))],
                    )],
                },
            ],
        }];
        let (mut rebound, mut let_bound) = (BTreeSet::new(), BTreeSet::new());
        for stmt in &body {
            rebound_names(stmt, &mut rebound);
            let_names(stmt, &mut let_bound);
        }
        let names = |n: &[&str]| n.iter().map(|s| Var::from(*s)).collect::<BTreeSet<_>>();
        assert_eq!(rebound, names(&["a", "b", "c", "x"]));
        assert_eq!(let_bound, names(&["a", "b", "c"]));
    }
}
