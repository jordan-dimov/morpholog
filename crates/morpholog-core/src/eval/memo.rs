//! One evaluation's memo of the aggregates it has computed.
//!
//! A body `let` is substituted before the IR exists, so a figure named
//! once and used three times is three copies of one subtree. Evaluation
//! is pure, so within one evaluation a copy read under the same values,
//! over the same state, gives what the first gave. The memo keeps that
//! result: the rule means what substitution says, and computes each
//! figure once.
//!
//! Only `sum` and `max`/`min` are kept, the forms that scan state. The
//! key is the node's structure, the exact values of the variables it
//! mentions, and the state it reads. Exact means as written: `7` and
//! `7.0` are equal to the kernel and different keys here, so a result
//! never carries another binding's scale.
//!
//! A call of a named condition that finds many rows keeps them too, so
//! the sums that range over one set read the state once.
//!
//! A prepared programme numbers its aggregates once (see [`Numbering`]),
//! so an evaluation finds a node's entry by its number instead of hashing
//! the node, and learns what the node mentions without walking it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use crate::definitions::DefinitionTable;
use crate::fold::{Node, walk_prop, walk_stmt, walk_value};
use crate::ir::{Definition, DefinitionName, Program, Prop, Term, Unit, ValueExpr, Var};
use crate::state::{Bindings, EvalValue};

use super::prefix::{Group, Shape, exists_as_count, might_be_ordered, recognise};
use super::{EvalContext, EvalError};

#[cfg(feature = "memo-differential")]
static OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// For the memo differential only, built with `memo-differential`:
/// evaluations started after `set_memo(false)` run without a memo until
/// `set_memo(true)`. Process-wide, so that test runs alone in its binary.
#[cfg(feature = "memo-differential")]
pub fn set_memo(on: bool) {
    OFF.store(!on, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(feature = "memo-differential")]
pub(crate) fn memo_on() -> bool {
    !OFF.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(feature = "memo-differential"))]
pub(crate) fn memo_on() -> bool {
    true
}

#[cfg(feature = "memo-differential")]
static UNNUMBERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// For the memo differentials only, built with `memo-differential`: memos
/// made after `set_numbering(false)` key every node by structure, as an
/// unprepared evaluation does, until `set_numbering(true)`. Process-wide.
#[cfg(feature = "memo-differential")]
pub fn set_numbering(on: bool) {
    UNNUMBERED.store(!on, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(feature = "memo-differential")]
fn numbering_on() -> bool {
    !UNNUMBERED.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(feature = "memo-differential"))]
fn numbering_on() -> bool {
    true
}

/// Every `sum`, `max` and `min` a programme holds, numbered when the
/// programme is prepared. Structurally identical nodes share a number, so
/// the copies a body `let` leaves share one entry, as they do by
/// structure.
///
/// A node is found by its address. That is sound because the numbering
/// holds the programme: each address it records stays that node for as
/// long as the numbering lives, and no other live node can have it. A
/// node built during evaluation is not in the table and is keyed by
/// structure.
pub(crate) struct Numbering {
    _program: Arc<Program>,
    numbers: HashMap<usize, usize>,
    facts: Vec<Facts>,
}

impl std::fmt::Debug for Numbering {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Numbering({} aggregates)", self.facts.len())
    }
}

impl Numbering {
    pub(crate) fn of(program: Arc<Program>) -> Self {
        let definitions = DefinitionTable::new(&program.definitions);
        let mut by_structure: HashMap<&ValueExpr, usize> = HashMap::new();
        let mut numbers = HashMap::new();
        let mut facts = Vec::new();
        each_node(&program, &mut |n| {
            if let Node::Value(node @ (ValueExpr::Sum { .. } | ValueExpr::Extremum { .. })) = n {
                let number = *by_structure.entry(node).or_insert_with(|| {
                    facts.push(Facts::of(node, definitions));
                    facts.len() - 1
                });
                numbers.insert(std::ptr::from_ref(node).addr(), number);
            }
        });
        Self {
            _program: program,
            numbers,
            facts,
        }
    }

    pub(crate) fn number(&self, node: &ValueExpr) -> Option<usize> {
        self.numbers.get(&std::ptr::from_ref(node).addr()).copied()
    }
}

/// Every node an evaluation under a prepared programme can meet as the
/// programme holds it: definitions, invariants and transformation bodies.
fn each_node<'a>(program: &'a Program, visit: &mut dyn FnMut(Node<'a>)) {
    for definition in &program.definitions {
        if let Some(body) = definition.body.as_prop() {
            walk_prop(body, visit);
        } else if let Some(body) = definition.body.as_value() {
            walk_value(body, visit);
        }
    }
    for invariant in &program.invariants {
        walk_prop(&invariant.body, visit);
    }
    for stmt in program.transformations.iter().flat_map(|t| &t.body) {
        walk_stmt(stmt, visit);
    }
}

/// What the memo needs to know of a node besides its results.
struct Facts {
    mentions: Box<[Var]>,
    /// The node as a sum over a set in an order, when it is one.
    shape: Option<Shape>,
}

impl Facts {
    fn of(node: &ValueExpr, definitions: DefinitionTable<'_>) -> Self {
        Self {
            mentions: mentions(node),
            shape: recognise(node, definitions),
        }
    }
}

/// A node's facts: the numbering's, or the memo's own for a node the
/// numbering does not hold.
enum FactsRef<'p> {
    Numbered(&'p Facts),
    Seen(Rc<Facts>),
}

impl std::ops::Deref for FactsRef<'_> {
    type Target = Facts;
    fn deref(&self) -> &Facts {
        match self {
            Self::Numbered(facts) => facts,
            Self::Seen(facts) => facts,
        }
    }
}

/// Where a node's entry is kept.
#[derive(Clone, Copy)]
enum Slot<'n> {
    Numbered(usize),
    Node(&'n ValueExpr),
}

/// Created where one evaluation starts and dropped where it ends: a
/// transformation's body, an invariant's judgement, a derived claim's rows.
#[derive(Default)]
pub(crate) struct Memo<'p> {
    numbering: Option<&'p Numbering>,
    /// Entries of numbered nodes, by number.
    numbered: RefCell<HashMap<usize, Entry>>,
    /// Entries of other nodes, keyed by structure, not address: a node
    /// built during evaluation (an `xor` lowered on the fly) can reuse a
    /// freed address.
    entries: RefCell<HashMap<ValueExpr, (Rc<Facts>, Entry)>>,
    /// Each `exists` met, by address, with the node itself and the count
    /// it is answered through when that count is a sum over a set in an
    /// order. The address saves hashing the node on every call; the node
    /// is compared on a hit, since a freed address can be reused.
    exists: RefCell<HashMap<usize, ExistsEntry>>,
    /// For each condition, the last call that matched much and what its
    /// body matched.
    matches: RefCell<HashMap<DefinitionName, KeptMatches>>,
    computed: Cell<usize>,
    matches_reused: Cell<usize>,
    groups_built: Cell<usize>,
    probes_answered: Cell<usize>,
}

type KeptMatches = (Key, Rc<Vec<Bindings>>);

/// An `exists`, and the count it is answered through, if any.
type ExistsEntry = (Prop, Option<Rc<ValueExpr>>);

/// A call keeps its matches past this many. To keep them costs about an
/// eighth more than to use each and let it go, so the many small calls a
/// rule makes, one a case, keep nothing.
pub(super) const KEEP_OVER: usize = 256;

#[derive(Default)]
struct Entry {
    results: HashMap<Key, Result<EvalValue, EvalError>>,
    /// Its sorted groups, keyed as `results` is with the probe left out.
    groups: HashMap<Key, Rc<Group>>,
}

#[derive(PartialEq, Eq, Hash)]
struct Key {
    /// The state read, by address: the context's own, or the pre-state
    /// inside `pre(...)`.
    state: usize,
    transition: bool,
    values: Vec<Option<Exact>>,
}

/// A value's identity as written. `EvalValue`'s own `Eq` and `Hash`
/// follow numeric equality, so they are never used here for a decimal.
#[derive(PartialEq, Eq, Hash)]
enum Exact {
    Decimal([u8; 16]),
    Quantity([u8; 16], Unit),
    Collection(Vec<Exact>),
    /// A kind whose equality is already exact.
    Other(EvalValue),
}

fn exact(value: &EvalValue) -> Exact {
    match value {
        EvalValue::Decimal(d) => Exact::Decimal(d.serialize()),
        EvalValue::Quantity { amount, unit } => Exact::Quantity(amount.serialize(), unit.clone()),
        EvalValue::Collection(items) => Exact::Collection(items.iter().map(exact).collect()),
        other @ (EvalValue::Subject(_)
        | EvalValue::Bool(_)
        | EvalValue::Date(_)
        | EvalValue::Timestamp(_)
        | EvalValue::Duration(_)
        | EvalValue::CalendarSpan(_)
        | EvalValue::Fraction(_)) => Exact::Other(other.clone()),
    }
}

/// Every variable the node names, in its own order, once.
fn mentions(node: &ValueExpr) -> Box<[Var]> {
    let mut out: Vec<Var> = Vec::new();
    walk_value(node, &mut |n| {
        let var = match n {
            Node::Slot(Term::Var(v)) | Node::Value(ValueExpr::Term(Term::Var(v))) => v,
            Node::Stmt(_) | Node::Prop(_) | Node::Value(_) | Node::Slot(_) | Node::Binder(_) => {
                return;
            }
        };
        if !out.contains(var) {
            out.push(var.clone());
        }
    });
    out.into()
}

impl<'p> Memo<'p> {
    /// A memo that finds `numbering`'s nodes by number.
    pub(crate) fn numbered(numbering: Option<&'p Numbering>) -> Self {
        Self {
            numbering: numbering.filter(|_| numbering_on()),
            ..Self::default()
        }
    }

    /// `node`'s result under `ctx`, computed by `compute` only if this
    /// evaluation has not computed it already. No borrow is held while
    /// computing: a miss may evaluate another aggregate.
    pub(crate) fn get_or_compute(
        &self,
        node: &ValueExpr,
        ctx: &EvalContext<'_>,
        compute: impl FnOnce() -> Result<EvalValue, EvalError>,
    ) -> Result<EvalValue, EvalError> {
        let (slot, facts) = self.entry(node, ctx);
        let key = key(&facts.mentions, ctx, &[]);
        if let Some(found) = self
            .with_entry(slot, |entry| entry.results.get(&key).cloned())
            .flatten()
        {
            return found;
        }
        if let Some(answer) = facts.shape.as_ref().and_then(|shape| {
            let group = self.group(slot, &facts.mentions, shape, ctx)?;
            let answer = shape.answer(&group, ctx)?;
            self.probes_answered.set(self.probes_answered.get() + 1);
            Some(answer)
        }) {
            return answer;
        }
        let result = compute();
        self.computed.set(self.computed.get() + 1);
        self.with_entry(slot, |entry| entry.results.insert(key, result.clone()));
        result
    }

    /// Where the node's entry is kept, and its facts: the numbering's,
    /// or worked out on first sight and the node cloned then.
    fn entry<'n>(&self, node: &'n ValueExpr, ctx: &EvalContext<'_>) -> (Slot<'n>, FactsRef<'p>) {
        if let Some((numbering, number)) = self
            .numbering
            .and_then(|numbering| Some((numbering, numbering.number(node)?)))
        {
            return (
                Slot::Numbered(number),
                FactsRef::Numbered(&numbering.facts[number]),
            );
        }
        if let Some((facts, _)) = self.entries.borrow().get(node) {
            return (Slot::Node(node), FactsRef::Seen(Rc::clone(facts)));
        }
        let facts = Rc::new(Facts::of(node, ctx.definitions));
        self.entries
            .borrow_mut()
            .insert(node.clone(), (Rc::clone(&facts), Entry::default()));
        (Slot::Node(node), FactsRef::Seen(facts))
    }

    /// `f` over the slot's entry, which `entry` has made. The borrow ends
    /// with `f`.
    fn with_entry<T>(&self, slot: Slot<'_>, f: impl FnOnce(&mut Entry) -> T) -> Option<T> {
        match slot {
            Slot::Numbered(number) => {
                Some(f(self.numbered.borrow_mut().entry(number).or_default()))
            }
            Slot::Node(node) => self
                .entries
                .borrow_mut()
                .get_mut(node)
                .map(|(_, entry)| f(entry)),
        }
    }

    /// What the body of `def` matched, if the call `inside` is the context
    /// of is the one kept. A body sees nothing but the call's own values
    /// and the state, so those are the key.
    pub(crate) fn matches(
        &self,
        def: &Definition,
        inside: &EvalContext<'_>,
    ) -> Option<Rc<Vec<Bindings>>> {
        let kept = self.matches.borrow();
        let (call, matches) = kept.get(&def.name)?;
        if *call != key(&def.parameters, inside, &[]) {
            return None;
        }
        self.matches_reused.set(self.matches_reused.get() + 1);
        Some(Rc::clone(matches))
    }

    /// Keep a call's matches in place of the last the condition kept: a
    /// rule that calls it for a thousand cases holds one case's rows.
    pub(crate) fn keep_matches(
        &self,
        def: &Definition,
        inside: &EvalContext<'_>,
        matches: Vec<Bindings>,
    ) -> Rc<Vec<Bindings>> {
        let matches = Rc::new(matches);
        self.matches.borrow_mut().insert(
            def.name.clone(),
            (key(&def.parameters, inside, &[]), Rc::clone(&matches)),
        );
        matches
    }

    /// Whether `exists` holds, answered from the sorted group of the
    /// count it asks, or `None` for the direct path.
    pub(crate) fn exists(&self, exists: &Prop, ctx: &EvalContext<'_>) -> Option<bool> {
        if !might_be_ordered(exists) {
            return None;
        }
        let at = std::ptr::from_ref(exists).addr();
        let known = self
            .exists
            .borrow()
            .get(&at)
            .filter(|(node, _)| node == exists)
            .map(|(_, count)| count.clone());
        let count = match known {
            Some(count) => count?,
            None => {
                let count = exists_as_count(exists)
                    .filter(|count| recognise(count, ctx.definitions).is_some())
                    .map(Rc::new);
                self.exists
                    .borrow_mut()
                    .insert(at, (exists.clone(), count.clone()));
                count?
            }
        };
        let (slot, facts) = self.entry(&count, ctx);
        let shape = facts.shape.as_ref()?;
        let group = self.group(slot, &facts.mentions, shape, ctx)?;
        let holds = shape.any_before(&group, ctx)?;
        self.probes_answered.set(self.probes_answered.get() + 1);
        Some(holds)
    }

    /// The sorted group for this entry, built once per group, or `None`
    /// when the shape does not apply here.
    fn group(
        &self,
        slot: Slot<'_>,
        mentions: &[Var],
        shape: &Shape,
        ctx: &EvalContext<'_>,
    ) -> Option<Rc<Group>> {
        if !shape.applies(ctx.bindings) {
            return None;
        }
        let group_key = key(mentions, ctx, &shape.probe_vars);
        let known = self
            .with_entry(slot, |entry| entry.groups.get(&group_key).cloned())
            .flatten();
        let group = match known {
            Some(group) => group,
            None => {
                // No borrow is held while building: the source may
                // evaluate other aggregates.
                let group = Rc::new(shape.build(ctx));
                self.groups_built.set(self.groups_built.get() + 1);
                self.with_entry(slot, |entry| {
                    entry.groups.insert(group_key, Rc::clone(&group))
                });
                group
            }
        };
        Some(group)
    }

    /// How many aggregates this evaluation actually computed.
    #[cfg(test)]
    pub(crate) fn computed(&self) -> usize {
        self.computed.get()
    }

    /// How many calls were answered by matches already kept.
    #[cfg(test)]
    pub(crate) fn matches_reused(&self) -> usize {
        self.matches_reused.get()
    }

    /// How many sorted groups it built, and how many sums they answered.
    #[cfg(test)]
    pub(crate) fn prefix_work(&self) -> (usize, usize) {
        (self.groups_built.get(), self.probes_answered.get())
    }
}

/// The key a result is kept under: the state, whether a transition is in
/// context, and the exact value of each mentioned variable, `None` for
/// one unbound or left out.
fn key(mentions: &[Var], ctx: &EvalContext<'_>, leave_out: &[Var]) -> Key {
    Key {
        state: ctx.state.address(),
        transition: ctx.transition.is_some(),
        values: mentions
            .iter()
            .map(|v| {
                if leave_out.contains(v) {
                    None
                } else {
                    ctx.bindings.get(v).map(|b| exact(b))
                }
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::Memo;
    use crate::definitions::DefinitionTable;
    use crate::eval::{EvalContext, eval_value, find_matches};
    use crate::ir::{Definition, Prop, ValueExpr};
    use crate::ir_builder::{
        add, and, claim, defined, definition, eq, forall, le, or, params, pre, sum, term, var,
        wildcard,
    };
    use crate::state::{Bindings, Bound, ClaimInstance, EvalValue, State};

    fn decimal(text: &str) -> EvalValue {
        EvalValue::Decimal(rust_decimal::Decimal::from_str_exact(text).unwrap())
    }

    fn row(predicate: &str, args: Vec<EvalValue>) -> ClaimInstance {
        ClaimInstance {
            predicate: predicate.into(),
            args,
        }
    }

    fn subject(text: &str) -> EvalValue {
        EvalValue::Subject(text.into())
    }

    /// An hour's traded total, as one copy of a substituted figure.
    fn hour_total() -> ValueExpr {
        sum(var("q"), claim("Trade", vec![var("h"), var("q")]))
    }

    fn hours(count: usize) -> State {
        let mut claims = Vec::new();
        for h in 0..count {
            let hour = subject(&format!("h{h}"));
            claims.push(row("Hour", vec![hour.clone()]));
            claims.push(row("Trade", vec![hour.clone(), decimal("2")]));
            claims.push(row("Trade", vec![hour, decimal("3")]));
        }
        State::from_claims(claims)
    }

    /// Whether `prop` holds over `state`, with or without a memo, and
    /// how many aggregates the memo computed.
    fn holds(prop: &Prop, state: &State, definitions: &[Definition], memo: bool) -> (bool, usize) {
        let bindings = Bindings::new();
        let keep = Memo::default();
        let ctx = EvalContext::new(
            state,
            None,
            &bindings,
            None,
            DefinitionTable::new(definitions),
        );
        let ctx = if memo { ctx.with_memo(&keep) } else { ctx };
        let held = !find_matches(prop, &ctx).unwrap().is_empty();
        (held, keep.computed())
    }

    /// Three copies of one hour's figure, and one figure that reads no
    /// hour: per hour the copies are computed once, and the figure that
    /// reads no hour once in all.
    #[test]
    fn copies_of_a_figure_are_computed_once_per_binding() {
        let state = hours(24);
        let everything = sum(var("q"), claim("Trade", vec![wildcard(), var("q")]));
        let rule = forall(
            "h",
            claim("Hour", vec![var("h")]),
            le(
                add(
                    add(add(hour_total(), hour_total()), hour_total()),
                    everything,
                ),
                term(crate::ir_builder::dec("1000")),
            ),
        );
        assert_eq!(holds(&rule, &state, &[], true), (true, 24 + 1));
        assert!(holds(&rule, &state, &[], false).0);
    }

    /// Where nothing inside a point ranges over claims, what `check -v`
    /// prints for a grid is what a full grid computes: 25 points, each
    /// computing the copied figure once and the other figure once. A window off the grid by half an hour meets every
    /// period its bound allows.
    #[test]
    fn a_grid_computes_what_its_cost_line_says() {
        use crate::ir_builder::{
            duration, duration_le, in_grid, invariant, periods, program, sub, timestamp,
        };
        let fills = sum(var("q"), claim("Fill", vec![var("h"), var("q")]));
        let rule = and(vec![
            claim("Window", vec![var("from"), var("until")]),
            duration_le(
                sub(term(var("until")), term(var("from"))),
                term(duration("PT24H")),
            ),
            forall(
                "h",
                in_grid(
                    var("h"),
                    periods(
                        term(var("from")),
                        term(var("until")),
                        term(duration("PT1H")),
                    ),
                ),
                le(
                    add(add(hour_total(), hour_total()), fills),
                    term(crate::ir_builder::dec("1000")),
                ),
            ),
        ]);
        let p = program("grid")
            .invariants(vec![invariant("per_hour", rule.clone())])
            .build();
        assert_eq!(
            crate::grid_costs(&p),
            [(
                "invariant `per_hour`".to_string(),
                "up to 25 points x 2 sums over Fill, Trade".to_string()
            )]
        );
        let at = |t: &str| {
            let crate::ir::Term::Literal(v) = timestamp(t) else {
                unreachable!()
            };
            EvalValue::from(&v)
        };
        let state = State::from_claims(vec![row(
            "Window",
            vec![at("2026-03-01T00:30:00Z"), at("2026-03-02T00:30:00Z")],
        )]);
        assert_eq!(holds(&rule, &state, &[], true), (true, 25 * 2));
    }

    /// The same figure under `7` and then `7.0` keeps each binding's own
    /// scale: the key is the value as written, not as compared. A `max`
    /// gives its value as written, where a sum's total is normalised.
    #[test]
    fn a_result_keeps_its_own_bindings_scale() {
        let state = State::from_claims(vec![row("One", vec![subject("x")])]);
        let figure = ValueExpr::Extremum {
            op: crate::ir::ExtremumOp::Max,
            value: Box::new(ValueExpr::Term(var("k"))),
            body: Box::new(claim("One", vec![var("x")])),
        };
        let memo = Memo::default();
        let mut seen = Vec::new();
        for k in ["7", "7.0", "7"] {
            let bindings: Bindings = [(crate::ir::Var::from("k"), Bound::from(decimal(k)))].into();
            let ctx = EvalContext::new(&state, None, &bindings, None, DefinitionTable::new(&[]))
                .with_memo(&memo);
            let EvalValue::Decimal(d) = eval_value(&figure, &ctx).unwrap() else {
                panic!("a decimal");
            };
            seen.push(d.to_string());
        }
        assert_eq!(seen, ["7", "7.0", "7"]);
        assert_eq!(memo.computed(), 2);
    }

    /// A programme whose rule reads one hour's figure three times and a
    /// figure that reads no hour once.
    fn hourly() -> (crate::ir::Program, Prop) {
        use crate::ir_builder::{invariant, program};
        let everything = sum(var("q"), claim("Trade", vec![wildcard(), var("q")]));
        let rule = forall(
            "h",
            claim("Hour", vec![var("h")]),
            le(
                add(
                    add(add(hour_total(), hour_total()), hour_total()),
                    everything,
                ),
                term(crate::ir_builder::dec("1000")),
            ),
        );
        let p = program("hourly")
            .invariants(vec![invariant("per_hour", rule.clone())])
            .build();
        (p, rule)
    }

    /// The copies a `let` leaves share one number, as they share one
    /// entry by structure, so the numbered memo computes what the
    /// structural one does.
    #[test]
    fn copies_of_a_figure_share_one_number() {
        let (p, _) = hourly();
        let p = std::sync::Arc::new(p);
        let numbering = super::Numbering::of(std::sync::Arc::clone(&p));
        assert_eq!(numbering.facts.len(), 2);
        assert_eq!(numbering.numbers.len(), 4);
        let state = hours(24);
        let bindings = Bindings::new();
        let memo = Memo::numbered(Some(&numbering));
        let ctx = EvalContext::new(&state, None, &bindings, None, DefinitionTable::new(&[]))
            .with_memo(&memo);
        assert!(
            !find_matches(&p.invariants[0].body, &ctx)
                .unwrap()
                .is_empty()
        );
        assert_eq!(memo.computed(), 24 + 1);
        assert!(memo.entries.borrow().is_empty(), "every node was numbered");
    }

    /// Each hour's figure is its own: one hour over its limit among 24
    /// breaks the rule with the memo off, keyed by structure, and
    /// numbered alike. A key that ignored the hour would reuse the first
    /// hour's figure and miss it.
    #[test]
    fn each_binding_keeps_its_own_figure() {
        let (p, _) = hourly();
        let p = std::sync::Arc::new(p);
        let numbering = super::Numbering::of(std::sync::Arc::clone(&p));
        let mut state = hours(24);
        state = state.with_delta(&[row("Trade", vec![subject("h7"), decimal("300")])], &[]);
        let bindings = Bindings::new();
        let held = |memo: Option<&Memo<'_>>| {
            let ctx = EvalContext::new(&state, None, &bindings, None, DefinitionTable::new(&[]));
            let ctx = match memo {
                Some(memo) => ctx.with_memo(memo),
                None => ctx,
            };
            !find_matches(&p.invariants[0].body, &ctx)
                .unwrap()
                .is_empty()
        };
        assert!(!held(None));
        assert!(!held(Some(&Memo::default())));
        assert!(!held(Some(&Memo::numbered(Some(&numbering)))));
    }

    /// A memo keeps entries only for the aggregates its evaluation meets,
    /// however many the programme numbers: a rule elsewhere costs this
    /// one nothing.
    #[test]
    fn a_memo_holds_only_the_aggregates_it_meets() {
        use crate::ir_builder::{invariant, program};
        let rules: Vec<_> = (0..500)
            .map(|k| {
                let figure = sum(var("q"), claim(&format!("A{k}"), vec![var("h"), var("q")]));
                invariant(
                    &format!("r{k}"),
                    forall(
                        "h",
                        claim("Hour", vec![var("h")]),
                        le(figure, term(crate::ir_builder::dec("1000"))),
                    ),
                )
            })
            .collect();
        let p = std::sync::Arc::new(program("many").invariants(rules).build());
        let numbering = super::Numbering::of(std::sync::Arc::clone(&p));
        assert_eq!(numbering.facts.len(), 500);
        let state = hours(3);
        let bindings = Bindings::new();
        let memo = Memo::numbered(Some(&numbering));
        let ctx = EvalContext::new(&state, None, &bindings, None, DefinitionTable::new(&[]))
            .with_memo(&memo);
        assert!(
            !find_matches(&p.invariants[499].body, &ctx)
                .unwrap()
                .is_empty()
        );
        assert_eq!(memo.numbered.borrow().len(), 1);
    }

    /// A node equal to the programme's but held elsewhere is not in the
    /// numbering: it is keyed by structure and gives the same answers.
    #[test]
    fn a_node_the_programme_does_not_hold_is_keyed_by_structure() {
        let (p, rule) = hourly();
        let numbering = super::Numbering::of(std::sync::Arc::new(p));
        let state = hours(24);
        let bindings = Bindings::new();
        let memo = Memo::numbered(Some(&numbering));
        let ctx = EvalContext::new(&state, None, &bindings, None, DefinitionTable::new(&[]))
            .with_memo(&memo);
        assert!(!find_matches(&rule, &ctx).unwrap().is_empty());
        assert_eq!(memo.computed(), 24 + 1);
        assert!(memo.numbered.borrow().is_empty(), "no node was numbered");
        assert_eq!(memo.entries.borrow().len(), 2);
    }

    /// One figure inside and outside `pre(...)` reads two states.
    #[test]
    fn a_figure_inside_pre_reads_the_pre_state() {
        let after = hours(1);
        let before = State::from_claims(vec![row("Trade", vec![subject("h0"), decimal("1")])]);
        let bindings: Bindings = [(crate::ir::Var::from("h"), Bound::from(subject("h0")))].into();
        let rule = and(vec![
            eq(hour_total(), term(crate::ir_builder::dec("5"))),
            pre(eq(hour_total(), term(crate::ir_builder::dec("1")))),
        ]);
        let memo = Memo::default();
        let ctx = EvalContext::new(
            &after,
            Some(&before),
            &bindings,
            None,
            DefinitionTable::new(&[]),
        )
        .with_memo(&memo);
        assert!(!find_matches(&rule, &ctx).unwrap().is_empty());
        assert_eq!(memo.computed(), 2);
    }

    /// A figure that raises raises the same error on every copy, with or
    /// without the memo.
    #[test]
    fn a_raising_figure_raises_the_same_error_with_the_memo() {
        let state = State::from_claims(vec![
            row("Hour", vec![subject("h0")]),
            row("Trade", vec![subject("h0"), decimal("2")]),
            row("Trade", vec![subject("h0"), subject("not_a_number")]),
        ]);
        let rule = forall(
            "h",
            claim("Hour", vec![var("h")]),
            le(
                add(hour_total(), hour_total()),
                term(crate::ir_builder::dec("1000")),
            ),
        );
        let bindings = Bindings::new();
        let errors: Vec<_> = [true, false]
            .into_iter()
            .map(|memo| {
                let keep = Memo::default();
                let ctx =
                    EvalContext::new(&state, None, &bindings, None, DefinitionTable::new(&[]));
                let ctx = if memo { ctx.with_memo(&keep) } else { ctx };
                find_matches(&rule, &ctx).unwrap_err()
            })
            .collect();
        assert_eq!(errors[0], errors[1]);
    }

    /// A recursive condition whose body counts its own answers: the count
    /// grows each round, and `d` joins only once three others have. A
    /// memo kept inside the fixpoint would keep the first round's count,
    /// and `d` would never join.
    #[test]
    fn a_fixpoint_sees_its_answers_grow() {
        let reach = definition(
            "reach",
            params(&["x"]),
            or(vec![
                claim("Start", vec![var("x")]),
                and(vec![
                    claim("Edge", vec![var("y"), var("x")]),
                    crate::ir_builder::defined("reach", vec![var("y")]),
                ]),
                and(vec![
                    claim("Late", vec![var("x")]),
                    le(
                        term(crate::ir_builder::dec("3")),
                        sum(
                            crate::ir_builder::dec("1"),
                            crate::ir_builder::defined("reach", vec![var("z")]),
                        ),
                    ),
                ]),
            ]),
        );
        let state = State::from_claims(vec![
            row("Start", vec![subject("a")]),
            row("Edge", vec![subject("a"), subject("b")]),
            row("Edge", vec![subject("b"), subject("c")]),
            row("Late", vec![subject("d")]),
        ]);
        let rule = crate::ir_builder::defined("reach", vec![crate::ir_builder::subj("d")]);
        let definitions = [reach];
        assert!(holds(&rule, &state, &definitions, false).0);
        assert!(holds(&rule, &state, &definitions, true).0);
    }

    /// Rows of `R(g, id, q)`: `size` for each group, their figures from
    /// `first` up.
    fn grouped(groups: &[(EvalValue, usize)], size: usize) -> Vec<ClaimInstance> {
        let mut out = Vec::new();
        for (group, first) in groups {
            for i in 0..size {
                let figure = decimal(&(first + i).to_string());
                out.push(row(
                    "R",
                    vec![group.clone(), subject(&format!("r{i}")), figure],
                ));
            }
        }
        out
    }

    /// Every prop in turn under one memo, against no memo at all: the same
    /// bindings in the same order, or the same error. Gives how many calls
    /// were answered by matches already kept.
    fn reused(props: &[Prop], state: &State, pre: Option<&State>, defs: &[Definition]) -> usize {
        let memo = Memo::default();
        let empty = Bindings::new();
        for prop in props {
            let bare = EvalContext::new(state, pre, &empty, None, DefinitionTable::new(defs));
            let plain = find_matches(prop, &bare).map(in_name_order);
            let kept = find_matches(prop, &bare.with_memo(&memo)).map(in_name_order);
            assert_eq!(format!("{kept:?}"), format!("{plain:?}"), "{prop:?}");
        }
        memo.matches_reused()
    }

    fn in_name_order(rows: Vec<Bindings>) -> Vec<std::collections::BTreeMap<String, String>> {
        let written = |row: Bindings| {
            row.iter()
                .map(|(name, value)| (name.to_string(), format!("{:?}", **value)))
                .collect()
        };
        rows.into_iter().map(written).collect()
    }

    const MANY: usize = super::KEEP_OVER + 1;

    /// `rows(g, id, q)`: the rows of a group.
    fn rows_of_a_group() -> Definition {
        definition(
            "rows",
            params(&["g", "id", "q"]),
            claim("R", vec![var("g"), var("id"), var("q")]),
        )
    }

    fn rows(g: &str, id: crate::ir::Term, q: crate::ir::Term) -> Prop {
        defined("rows", vec![crate::ir_builder::subj(g), id, q])
    }

    /// A second call for the same rows reads what the first found, under
    /// whatever names it gives them: the same, others, a wildcard, or one
    /// name twice.
    #[test]
    fn a_call_repeated_reads_the_rows_already_found() {
        let state = State::from_claims(grouped(&[(subject("a"), 0), (subject("b"), 9)], MANY));
        let defs = [rows_of_a_group()];
        let a = rows("a", var("id"), var("q"));
        let same = [
            a.clone(),
            a.clone(),
            rows("a", var("other"), wildcard()),
            rows("a", var("x"), var("x")),
        ];
        assert_eq!(reused(&same, &state, None, &defs), 3);
        // A value the call gives is part of what it asks.
        let given = rows("a", var("id"), crate::ir_builder::dec("5"));
        assert_eq!(reused(&[a.clone(), given], &state, None, &defs), 0);
        // One result is kept, the last.
        let b = rows("b", var("id"), var("q"));
        let turns = [a.clone(), b.clone(), b.clone(), b, a];
        assert_eq!(reused(&turns, &state, None, &defs), 2);
    }

    /// A condition that calls itself is kept when it is finished. The call
    /// inside it reads the rows found so far, which are never kept.
    #[test]
    fn a_condition_that_calls_itself_is_kept_whole() {
        // Three steps out from `n0`, each finding many: each step reads
        // what the one before it found.
        let name = |step: usize, i: usize| match step {
            0 => subject("n0"),
            _ => subject(&format!("n{step}_{i}")),
        };
        let links = (0..3).flat_map(|step| {
            (0..MANY).map(move |i| row("Link", vec![name(step, i), name(step + 1, i)]))
        });
        let state = State::from_claims(links.collect());
        let defs = [definition(
            "reaches",
            params(&["from", "to"]),
            or(vec![
                claim("Link", vec![var("from"), var("to")]),
                and(vec![
                    defined("reaches", vec![var("from"), var("mid")]),
                    claim("Link", vec![var("mid"), var("to")]),
                ]),
            ]),
        )];
        let all = defined("reaches", vec![crate::ir_builder::subj("n0"), var("to")]);
        let empty = Bindings::new();
        let ctx = EvalContext::new(&state, None, &empty, None, DefinitionTable::new(&defs));
        assert_eq!(find_matches(&all, &ctx).unwrap().len(), 3 * MANY);
        assert_eq!(reused(&[all.clone(), all], &state, None, &defs), 1);
    }

    /// Few rows are found again, not kept.
    #[test]
    fn a_call_that_finds_few_rows_keeps_none() {
        let few = State::from_claims(grouped(&[(subject("a"), 0)], MANY - 1));
        let a = rows("a", var("id"), var("q"));
        assert_eq!(reused(&[a.clone(), a], &few, None, &[rows_of_a_group()]), 0);
    }

    /// The key is a value as written, as it is for a figure: `7` and
    /// `7.0` find the same rows, each for itself.
    #[test]
    fn a_kept_call_is_asked_again_in_another_spelling() {
        let state = State::from_claims(grouped(&[(decimal("7"), 0)], MANY));
        let call = |g: &str| {
            let g = crate::ir_builder::dec(g);
            defined("rows", vec![g, var("id"), var("q")])
        };
        let calls = [call("7"), call("7.0"), call("7.0"), call("7")];
        assert_eq!(reused(&calls, &state, None, &[rows_of_a_group()]), 1);
    }

    /// The rows before an act are not the rows after it.
    #[test]
    fn a_kept_call_answers_for_one_state() {
        let after = State::from_claims(grouped(&[(subject("a"), 0)], MANY));
        let before = State::from_claims(grouped(&[(subject("a"), 50)], MANY));
        let some = |q: &str| rows("a", var("id"), var(q));
        // Before the act the first figure is 50, and after it 0.
        let holds = |figure: &str| {
            and(vec![
                some("q"),
                eq(term(var("q")), term(crate::ir_builder::dec(figure))),
            ])
        };
        let calls = [holds("0"), pre(holds("0")), pre(holds("50")), holds("0")];
        let defs = [rows_of_a_group()];
        assert_eq!(reused(&calls, &after, Some(&before), &defs), 1);
    }

    /// A body that raises raises on every call, and a call after one that
    /// raised still finds its rows.
    #[test]
    fn a_call_that_raises_keeps_nothing() {
        let mut claims = grouped(&[(subject("a"), 0), (subject("b"), 0)], MANY);
        let bad = vec![subject("b"), subject("bad"), subject("no number")];
        claims.push(row("R", bad));
        let state = State::from_claims(claims);
        let defs = [definition(
            "rows",
            params(&["g", "id", "q"]),
            and(vec![
                claim("R", vec![var("g"), var("id"), var("q")]),
                le(term(crate::ir_builder::dec("0")), term(var("q"))),
            ]),
        )];
        let (a, b) = (
            rows("a", var("id"), var("q")),
            rows("b", var("id"), var("q")),
        );
        let turns = [a.clone(), b.clone(), b, a];
        assert_eq!(reused(&turns, &state, None, &defs), 1);
    }
}
