//! Proves predicate-scoped loading drops nothing: a proposal against state
//! cut down to `compute_load_scope`'s answer must behave exactly as against
//! full state. If any walker misses a predicate an evaluation can read (a
//! `value` default, one arm of `if`, a sum target, a defined-call chain, a
//! `pre`-only read), this fails without needing to know which walker.
//!
//! Pure kernel, no database. The corpus is every worked example plus
//! hostile fragments that hide predicates in awkward places, over
//! generated states and arguments. It proves nothing was dropped, not that
//! the scope is tight.
//!
//! Three checks. A scope of body and invariant reads must leave the
//! kernel's decision unchanged. A proposal may load only
//! the body's reads, so staging over that projection must match
//! staging over full state. The first check cannot replace the second: a
//! dropped body read is hidden whenever an invariant reads the same
//! predicate. And the scope an interpreted rule is checked over leaves out
//! the rules the act cannot touch, so its verdict, witness or error must be
//! full state's, given the delta the claims table reports.
//!
//! The projection is keyed as the loader keys it: a predicate a body
//! reads only through patterns with known coordinates keeps only the
//! rows matching one of those patterns, a coordinate a `bind` fixed
//! resolved against the whole state. The hostile fragments cover each
//! way a coordinate can be known (a parameter, the actor, a literal, a
//! definition's parameter passed a known argument, a value an earlier
//! `bind` found, a name a called condition's patterns or a `forall`'s
//! source bind, an element of a collection parameter a `for`, a
//! `forall` or a membership test ranges over) and each way it cannot (a
//! key a `let` produces, a rebound parameter, a pattern beside a keyed
//! one that fixes nothing, a read before the bind that would key it, a
//! membership test behind a conjunct that can raise, a loop binding a
//! `let` replaces, a call whose body is an `or`, calls nesting a key
//! deeper than the loader may send).
//!
//! A fourth check is of what a refusal says. The load an act is decided on
//! may leave out rows the reason names, so a refusal is described over
//! the wider `describing_scope`, which must give the whole reason and
//! explanation full state gives.
//!
//! Generated states seldom let a `bind` match, so the dependent reads
//! are also exercised over built states where every link of a chain
//! matches, and the projection is held to be strictly smaller than the
//! whole state there: equal outcomes over a projection that dropped
//! nothing would also hold for one that narrowed nothing.
//!
//! In-crate so `compute_load_scope` can stay `pub(crate)`: the promise is
//! the equivalence, not the scope set itself.

use morpholog_core::{Program, StagedDelta, State};
use morpholog_test_support::differential::{observable, same_subjects, sample_args, sample_state};

use crate::compiled::keys::UniqueKeys;
use crate::propose::{LoadScope, Reads, compute_load_scope, describing_scope};

/// Hostile fragments: each hides a predicate where a careless walker
/// would lose it.
const HOSTILE: &[(&str, &str)] = &[
    (
        "value_default_only",
        "program value_default_only
predicate Reading(m: Subject, v: Decimal)
predicate Fallback(v: Decimal)
predicate Out(v: Decimal)
transformation record(m):
    let v = value Reading(m, _) default value Fallback(_)
    admit Out(v)
",
    ),
    (
        "if_branch_only",
        "program if_branch_only
predicate Armed(x: Subject)
predicate OnlyThen(v: Decimal)
predicate OnlyOtherwise(v: Decimal)
predicate Out(v: Decimal)
transformation pick(x):
    let v = if(Armed(x), value OnlyThen(_), value OnlyOtherwise(_))
    admit Out(v)
",
    ),
    (
        "sum_target_lookup",
        "program sum_target_lookup
predicate Holding(h: Subject, n: Decimal)
predicate Weight(f: Decimal)
predicate Book(v: Decimal)
transformation total(caller):
    let v = sum(n * (value Weight(_)) | Holding(_, n))
    admit Book(v)
",
    ),
    (
        "through_defined_chain",
        "program through_defined_chain
predicate Inner(x: Subject)
predicate Out(x: Subject)
define leaf(x):
    Inner(x)
define stem(x):
    leaf(x)
transformation note(x):
    require stem(x)
    admit Out(x)
",
    ),
    // A value a `bind` found keys the read after it: the bind's own
    // pattern keys on the parameter, the read on the field the matching
    // row holds.
    (
        "bind_key_deferred",
        "program bind_key_deferred
predicate Owner(k: Subject, who: Subject)
predicate Cleared(who: Subject)
predicate Out(k: Subject)
transformation clear(k):
    bind Owner(k, who)
    require Cleared(who)
    admit Out(k)
",
    ),
    // A parameter the bind does not mention stays bound after it: a
    // match extends the bindings in force, so the read after the bind
    // keys on the parameter still.
    (
        "parameter_survives_bind",
        "program parameter_survives_bind
predicate Owner(who: Subject)
predicate Cleared(k: Subject)
predicate Out(k: Subject)
transformation clear(k):
    bind Owner(who)
    require Cleared(k)
    admit Out(k)
",
    ),
    // One pattern fixes nothing, beside one that keys: the predicate is
    // whole.
    (
        "keyed_beside_unkeyed",
        "program keyed_beside_unkeyed
predicate Seat(k: Subject, n: Decimal)
predicate Out(k: Subject)
transformation take(k):
    require not Seat(k, _)
    require exists n: Seat(_, n)
    admit Out(k)
",
    ),
    // Two coordinates in one pattern: a row must match both.
    (
        "two_coordinates",
        "program two_coordinates
predicate Booked(trade: Subject, book: Subject, n: Decimal)
predicate Out(trade: Subject)
transformation book(trade, book):
    require not Booked(trade, book, _)
    admit Out(trade)
",
    ),
    // A definition's parameter passed a parameter keys the definition's
    // pattern; passed a wildcard it does not.
    (
        "through_definition_parameter",
        "program through_definition_parameter
predicate Held(k: Subject, x: Subject)
predicate Free(x: Subject)
predicate Out(k: Subject)
define held(k, x):
    Held(k, x)
define free(x):
    Free(x)
transformation take(k):
    require not held(k, _)
    require not free(_)
    admit Out(k)
",
    ),
    // The actor keys a gate like a parameter does.
    (
        "actor_keyed",
        "program actor_keyed
predicate May(who: Subject, k: Subject)
predicate Out(k: Subject)
transformation act(k):
    require May(actor, k)
    admit Out(k)
",
    ),
    // A retract pattern and a sum's body key on the parameter.
    (
        "keyed_retract_and_sum",
        "program keyed_retract_and_sum
predicate Line(k: Subject, n: Decimal)
predicate Total(k: Subject, n: Decimal)
transformation settle(k):
    require sum(n | Line(k, n)) <= 100
    retract Total(k, _)
    admit Total(k, 1)
",
    ),
    // The spike's shape: each link of a chain keyed by the one before
    // it, a gate and a retract pattern keyed two and one links down.
    (
        "bind_chain",
        "program bind_chain
predicate Allocation(a: Subject, shipment: Subject, item: Subject)
predicate Shipment(shipment: Subject, order: Subject)
predicate Order(order: Subject, customer: Subject)
predicate Stock(item: Subject, on_hand: Decimal)
predicate Good(customer: Subject)
transformation ship(a):
    bind Allocation(a, shipment, item)
    bind Shipment(shipment, order)
    bind Order(order, customer)
    require Good(customer)
    bind Stock(item, on_hand)
    require on_hand >= 1
    let left = on_hand - 1
    retract Stock(item, on_hand)
    admit Stock(item, left)
",
    ),
    // A read before the bind names a fresh variable, not the bind's.
    (
        "read_before_bind",
        "program read_before_bind
predicate Owner(k: Subject, who: Subject)
predicate Cleared(who: Subject)
predicate Out(k: Subject)
transformation clear(k):
    require Cleared(who)
    bind Owner(k, who)
    admit Out(k)
",
    ),
    // A name a `let` also binds is never known, before or after.
    (
        "bind_then_let",
        "program bind_then_let
predicate Owner(k: Subject, who: Subject)
predicate Pointer(k: Subject, to: Subject)
predicate Cleared(who: Subject)
predicate Out(k: Subject)
transformation clear(k):
    bind Owner(k, who)
    let who = value Pointer(k, _) default who
    require Cleared(who)
    admit Out(k)
",
    ),
    // A bind inside a `for` body keys the rest of that body and nothing
    // after it.
    (
        "bind_in_for",
        "program bind_in_for
predicate Owner(k: Subject, who: Subject)
predicate Cleared(who: Subject)
predicate Done(who: Subject)
predicate Out(k: Subject)
transformation clear(k, others):
    for o in others:
        bind Owner(k, who)
        require Cleared(who)
        admit Out(o)
    require Done(who)
    admit Out(k)
",
    ),
    // A bind whose own pattern fixes nothing gives nothing.
    (
        "whole_bind_gives_nothing",
        "program whole_bind_gives_nothing
predicate Owner(k: Subject, who: Subject)
predicate Cleared(who: Subject)
predicate Out(k: Subject)
transformation clear(k):
    bind Owner(_, who)
    require Cleared(who)
    admit Out(k)
",
    ),
    // A bound field passes into a definition and keys a retract pattern.
    (
        "bind_key_through_definition_and_retract",
        "program bind_key_through_definition_and_retract
predicate Owner(k: Subject, who: Subject)
predicate Cleared(who: Subject)
predicate Flag(who: Subject, n: Decimal)
predicate Out(k: Subject)
define cleared(x):
    Cleared(x)
transformation clear(k):
    bind Owner(k, who)
    require cleared(who)
    retract Flag(who, _)
    admit Out(k)
",
    ),
    // An element of a collection parameter keys a read, through a `for`,
    // a `forall ... in`, or a membership test beside a pattern; the
    // fragments after the first four are the ways it does not.
    (
        "for_over_parameter",
        "program for_over_parameter
predicate Stock(item: Subject, n: Decimal)
predicate Held(item: Subject)
predicate Out(t: Subject)
transformation merge(t, others):
    for o in others:
        require Held(o)
        retract Stock(o, _)
    admit Out(t)
",
    ),
    // A row taken apart: each place keys by its own column of the rows, and
    // the one the load needs is not the first.
    (
        "for_over_rows",
        "program for_over_rows
predicate Cost(day: Subject, amount: Decimal)
predicate Seen(day: Subject)
transformation see(t, rows: Collection(amount: Decimal, day: Subject)):
    for (a, d) in rows:
        if not Cost(d, a):
            retract Cost(d, _)
            admit Cost(d, a)
        admit Seen(d)
",
    ),
    (
        "forall_in_parameter",
        "program forall_in_parameter
predicate Stock(item: Subject, n: Decimal)
predicate Out(t: Subject)
transformation merge(t, others):
    require all_stocked: forall o in others: Stock(o, _)
    admit Out(t)
",
    ),
    (
        "member_in_negated_exists",
        "program member_in_negated_exists
predicate Alloc(a: Subject, item: Subject)
predicate Out(t: Subject)
transformation merge(t, others, listed):
    require every_listed: not (exists a: Alloc(a, i) and i in others and not (a in listed))
    admit Out(t)
",
    ),
    (
        "member_in_sum",
        "program member_in_sum
predicate Stock(item: Subject, n: Decimal)
predicate Total(t: Subject, n: Decimal)
transformation merge(t, others):
    let added = sum(q | Stock(o, q) and o in others)
    admit Total(t, added)
",
    ),
    (
        "member_before_pattern",
        "program member_before_pattern
predicate Stock(item: Subject, n: Decimal)
predicate Out(t: Subject)
transformation merge(t, others):
    require some: exists o: o in others and Stock(o, _)
    admit Out(t)
",
    ),
    (
        "member_after_raising",
        "program member_after_raising
predicate Stock(item: Subject, q: Decimal)
predicate Out(t: Subject)
transformation check(t, others):
    require exists x: Stock(x, q) and 1 / q > 0 and x in others
    admit Out(t)
",
    ),
    (
        "negated_membership",
        "program negated_membership
predicate Stock(item: Subject, n: Decimal)
predicate Out(t: Subject)
transformation merge(t, others):
    require none_outside: not (exists o: Stock(o, _) and not (o in others))
    admit Out(t)
",
    ),
    (
        "membership_under_or",
        "program membership_under_or
predicate Stock(item: Subject, n: Decimal)
predicate Out(t: Subject)
transformation merge(t, others):
    require some: exists o: Stock(o, _) and (o in others or o = t)
    admit Out(t)
",
    ),
    (
        "for_over_let_collection",
        "program for_over_let_collection
predicate Items(t: Subject, items: Collection)
predicate Stock(item: Subject, n: Decimal)
predicate Out(t: Subject)
transformation merge(t):
    let items = value Items(t, _)
    for o in items:
        require Stock(o, _)
    admit Out(t)
",
    ),
    (
        "collection_rebound_by_let",
        "program collection_rebound_by_let
predicate Items(t: Subject, items: Collection)
predicate Stock(item: Subject, n: Decimal)
predicate Out(t: Subject)
transformation merge(t, others):
    let others = value Items(t, _) default others
    for o in others:
        require Stock(o, _)
    admit Out(t)
",
    ),
    (
        "loop_binding_rebound_by_let",
        "program loop_binding_rebound_by_let
predicate Stock(item: Subject)
predicate Out(t: Subject)
transformation check(t, others):
    for o in others:
        let o = #outside
        require Stock(o)
    admit Out(t)
",
    ),
    (
        "loop_binding_read_after_loop",
        "program loop_binding_read_after_loop
predicate Stock(item: Subject, n: Decimal)
predicate Done(item: Subject)
predicate Out(t: Subject)
transformation merge(t, others):
    for o in others:
        require Stock(o, _)
    require Done(o)
    admit Out(t)
",
    ),
    // A loop binding named like an earlier bind's variable is the loop's
    // element inside the loop, not the bind's value.
    (
        "loop_binding_shadows_bind_field",
        "program loop_binding_shadows_bind_field
predicate Link(t: Subject, o: Subject)
predicate Stock(item: Subject)
predicate Out(t: Subject)
transformation check(t, others):
    bind Link(t, o)
    for o in others:
        require Stock(o)
    admit Out(t)
",
    ),
    // An inner loop over a collection the body computed reuses the outer
    // loop's name: inside it the name is the inner loop's, unknown.
    (
        "nested_loop_rebinds_the_name",
        "program nested_loop_rebinds_the_name
predicate Items(t: Subject, items: Collection)
predicate Stock(item: Subject)
predicate Out(t: Subject)
transformation check(t, others):
    let more = value Items(t, _)
    for o in others:
        for o in more:
            require Stock(o)
    admit Out(t)
",
    ),
    // A key produced by `let` is unknown before the body runs.
    (
        "let_key_deferred",
        "program let_key_deferred
predicate Pointer(k: Subject, to: Subject)
predicate Target(to: Subject)
predicate Out(k: Subject)
transformation follow(k):
    let to = value Pointer(k, _)
    require Target(to)
    admit Out(k)
",
    ),
    // A parameter rebound by `let` or `for` is unknown wherever it is
    // read; the surface permits both.
    (
        "parameter_rebound_by_let",
        "program parameter_rebound_by_let
predicate P(x: Subject)
predicate Link(from: Subject, to: Subject)
predicate Out(x: Subject)
transformation t(k):
    let k = value Link(k, _) default k
    require P(k)
    admit Out(k)
",
    ),
    (
        "parameter_rebound_by_for",
        "program parameter_rebound_by_for
predicate P(x: Subject)
predicate Out(x: Subject)
transformation t(k, items):
    for k in items:
        require P(k)
    admit Out(k)
",
    ),
    // `Ledger` is reachable ONLY through the invariant's `pre(...)`. The
    // transformation must not touch it, or a statement walker would put it
    // in scope and the fragment would prove nothing about `pre`.
    (
        "pre_only_read",
        "program pre_only_read
predicate Ledger(x: Subject)
predicate Out(x: Subject)
invariant there_was_no_ledger_before:
    not pre(Ledger(_))
transformation touch(x):
    admit Out(x)
",
    ),
    // A condition that calls itself reads its claims again under other
    // arguments. Keying them by the first call's argument would load one
    // step of the tree and refuse a grandchild.
    (
        "recursive_condition",
        "program recursive_condition
predicate Parent(part: Subject, parent: Subject)
predicate Out(part: Subject)
define descends_from(part, ancestor):
    Parent(part, ancestor) or (Parent(part, between) and descends_from(between, ancestor))
transformation t(part, ancestor):
    require descends_from(part, ancestor)
    admit Out(part)
",
    ),
    (
        "recursive_condition_through_another",
        "program recursive_condition_through_another
predicate Parent(part: Subject, parent: Subject)
predicate Out(part: Subject)
define descends_from(part, ancestor):
    Parent(part, ancestor) or (Parent(part, between) and descends_from(between, ancestor))
define fits(part, wanted):
    part = wanted or descends_from(part, wanted)
transformation t(part, wanted):
    require fits(part, wanted)
    admit Out(part)
",
    ),
    // A walk up from a part bound by an earlier `bind`: the load seeks
    // the item's part, then the chain above it.
    (
        "recursive_condition_from_a_bind",
        "program recursive_condition_from_a_bind
predicate Parent(part: Subject, parent: Subject)
predicate Item(item: Subject, part: Subject)
predicate Out(item: Subject)
define descends_from(part, ancestor):
    Parent(part, ancestor) or (Parent(part, between) and descends_from(between, ancestor))
transformation t(item, ancestor):
    bind Item(item, part)
    require descends_from(part, ancestor)
    admit Out(item)
",
    ),
    // A walk down from the far argument and a step that also tests
    // another claim, each read whole; and a link that follows the
    // predicate from its second coordinate to its first, which is
    // followed.
    (
        "recursive_condition_far_argument_only",
        "program recursive_condition_far_argument_only
predicate Parent(part: Subject, parent: Subject)
predicate Out(part: Subject)
define descends_from(part, ancestor):
    Parent(part, ancestor) or (Parent(part, between) and descends_from(between, ancestor))
transformation t(ancestor):
    require descends_from(_, ancestor)
    admit Out(ancestor)
",
    ),
    (
        "recursive_condition_with_a_filter",
        "program recursive_condition_with_a_filter
predicate Parent(part: Subject, parent: Subject)
predicate Active(part: Subject)
predicate Out(part: Subject)
define descends_from(part, ancestor):
    Parent(part, ancestor) or (Parent(part, between) and Active(between) and descends_from(between, ancestor))
transformation t(part, ancestor):
    require descends_from(part, ancestor)
    admit Out(part)
",
    ),
    (
        "recursive_condition_walking_down",
        "program recursive_condition_walking_down
predicate Parent(part: Subject, parent: Subject)
predicate Out(part: Subject)
define above(ancestor, part):
    Parent(part, ancestor) or (Parent(between, ancestor) and above(between, part))
transformation t(ancestor, part):
    require above(ancestor, part)
    admit Out(part)
",
    ),
    (
        "mints",
        "program mints
predicate Minted(x: Subject, s: Subject)
transformation mint(x):
    let s = new Subject()
    admit Minted(x, s)
",
    ),
    (
        "join_in_sum",
        "program join_in_sum
predicate Alloc(a: Subject, item: Subject, q: Decimal)
predicate Live(a: Subject)
predicate Out(t: Subject)
transformation t(out, item):
    require sum(q | Alloc(a, item, q) and Live(a)) <= 10
    admit Out(out)
",
    ),
    (
        "join_in_negated_exists",
        "program join_in_negated_exists
predicate Ship(s: Subject, order: Subject)
predicate Sent(s: Subject)
predicate Out(t: Subject)
transformation t(out, order):
    require not (exists s: Ship(s, order) and not Sent(s))
    admit Out(out)
",
    ),
    (
        "join_through_definitions",
        "program join_through_definitions
predicate Alloc(a: Subject, line: Subject, item: Subject, q: Decimal)
predicate Line(line: Subject, order: Subject)
predicate Status(order: Subject, s: Subject)
predicate Out(t: Subject)
define open(order):
    Status(order, s) and s in (#open, #held)
define counts(line):
    Line(line, order) and open(order)
transformation t(out, item):
    require sum(q | Alloc(_, l, item, q) and counts(l)) <= 10
    admit Out(out)
",
    ),
    (
        "join_reversed",
        "program join_reversed
predicate Alloc(a: Subject, line: Subject, sh: Subject)
predicate Line(line: Subject, order: Subject)
predicate Sent(sh: Subject)
predicate Out(t: Subject)
transformation t(out, order):
    require not (exists a: Alloc(a, l, sh) and Line(l, order) and not Sent(sh))
    admit Out(out)
",
    ),
    // The member matches and no sponsor does: the refusal names the
    // member, which a load keyed by the sponsors' rows leaves out.
    (
        "key_after_its_pattern",
        "program key_after_its_pattern
predicate Member(m: Subject)
predicate Sponsor(day: Subject, m: Subject)
predicate Out(day: Subject)
transformation t(day):
    require Member(m) and Sponsor(day, m)
    admit Out(day)
",
    ),
    (
        "member_after_its_pattern",
        "program member_after_its_pattern
predicate Tagged(x: Subject, tag: Subject)
predicate Live(x: Subject)
predicate Out(x: Subject)
transformation t(out, xs):
    require Tagged(y, other) and y in xs and Live(other)
    admit Out(out)
",
    ),
    (
        "member_between_patterns",
        "program member_between_patterns
predicate P(x: Subject)
predicate Q(x: Subject, tag: Subject)
predicate Out(t: Subject)
transformation t(out, xs, tag):
    let ys = xs
    require not (P(x) and x in ys and Q(x, tag))
    admit Out(out)
",
    ),
    (
        "two_occurrences",
        "program two_occurrences
predicate Link(from: Subject, to: Subject)
predicate Mark(x: Subject)
predicate Out(t: Subject)
transformation t(out, start):
    require exists y: Link(start, y) and Link(y, z) and Mark(z)
    admit Out(out)
",
    ),
    (
        "repeated_variable",
        "program repeated_variable
predicate Pair(k: Subject, x: Subject, y: Subject)
predicate Val(x: Subject, q: Decimal)
predicate Out(t: Subject)
transformation t(out, k):
    require sum(q | Pair(k, x, x) and Val(x, q)) <= 10
    admit Out(out)
",
    ),
    (
        "raising_between_patterns",
        "program raising_between_patterns
predicate Live(a: Subject, q: Decimal)
predicate Alloc(a: Subject, item: Subject)
predicate Out(t: Subject)
transformation t(out, item):
    require not (Live(a, q) and 1 / q > 0 and Alloc(a, item))
    admit Out(out)
",
    ),
    (
        "raising_after_parent",
        "program raising_after_parent
predicate Alloc(a: Subject, item: Subject)
predicate Live(a: Subject, q: Decimal)
predicate Out(t: Subject)
transformation t(out, item):
    require sum(q | Alloc(a, item) and Live(a, q) and 1 / q > 0) >= 0
    admit Out(out)
",
    ),
    (
        "called_exists_shares_a_name",
        "program called_exists_shares_a_name
predicate Ship(s: Subject, order: Subject)
predicate Sent(s: Subject)
predicate Out(t: Subject)
define unsent(order): exists s: Ship(s, order) and not Sent(s)
transformation t(out, order, s):
    require not unsent(order)
    admit Out(out)
",
    ),
    (
        "let_named_like_a_binder",
        "program let_named_like_a_binder
predicate Alloc(a: Subject, line: Subject, item: Subject)
predicate Line(line: Subject)
predicate Out(t: Subject)
transformation t(out, item):
    let l = out
    require not (exists a: Alloc(a, l, item) and not Line(l))
    admit Out(out)
",
    ),
    // A key the patterns inside a called condition find keys the patterns
    // after the call, through a call inside a call.
    (
        "key_out_of_a_call",
        "program key_out_of_a_call
predicate Cite(r: Subject, s: Subject, c: Subject)
predicate Err(r: Subject, s: Subject, why: Subject)
predicate Cur(s: Subject, c: Subject)
predicate Out(t: Subject)
define standing(r, s, c):
    Cite(r, s, c) and not Err(r, s, _)
define stale(r, s, c):
    standing(r, s, c) and not Cur(s, c)
transformation t(out, r):
    require not stale(r, _, _)
    admit Out(out)
",
    ),
    (
        "key_out_of_a_forall_source",
        "program key_out_of_a_forall_source
predicate Cite(r: Subject, s: Subject, c: Subject)
predicate Cur(s: Subject, c: Subject)
predicate Out(t: Subject)
transformation t(out, r):
    require (forall c in Cite(r, s, c): Cur(s, c))
    admit Out(out)
",
    ),
    (
        "key_out_of_a_bound_call",
        "program key_out_of_a_bound_call
predicate Owner(k: Subject, who: Subject)
predicate Cleared(who: Subject)
predicate Out(k: Subject)
define owns(k, who):
    Owner(k, who)
transformation t(k):
    bind owns(k, who)
    require Cleared(who)
    admit Out(k)
",
    ),
    (
        "key_out_of_a_raising_call",
        "program key_out_of_a_raising_call
predicate Live(a: Subject, item: Subject, q: Decimal)
predicate Mark(a: Subject)
predicate Out(t: Subject)
define live(a, item):
    Live(a, item, q) and 1 / q > 0
transformation t(out, item):
    require not (live(a, item) and Mark(a))
    admit Out(out)
",
    ),
    // A call whose body is an `or` binds its names in either branch, so
    // no one pattern keys them.
    (
        "call_with_an_or",
        "program call_with_an_or
predicate A(r: Subject, s: Subject)
predicate B(r: Subject, s: Subject)
predicate C(s: Subject)
predicate Out(t: Subject)
define either(r, s):
    A(r, s) or B(r, s)
transformation t(out, r):
    require not (either(r, s) and not C(s))
    admit Out(out)
",
    ),
    // A call can raise, so a membership test after it keys nothing
    // before it.
    (
        "member_after_a_call",
        "program member_after_a_call
predicate P(x: Subject)
predicate R(x: Subject, q: Decimal)
predicate Out(t: Subject)
define big(x):
    R(x, q) and 1 / q > 0
transformation t(out, xs):
    require not (P(x) and big(x) and x in xs)
    admit Out(out)
",
    ),
    // Each call reaches its result through four calls a level down, so
    // `y`'s key would be 1,365 steps of `P` long: a subquery each, more
    // than PostgreSQL parses in one statement.
    (
        "calls_nesting_deep",
        "program calls_nesting_deep
predicate P(x: Subject, y: Subject)
predicate Out(y: Subject)
define d0(x, y):
    P(x, a) and d1(a, b) and d1(b, c) and d1(c, d) and d1(d, y)
define d1(x, y):
    P(x, a) and d2(a, b) and d2(b, c) and d2(c, d) and d2(d, y)
define d2(x, y):
    P(x, a) and d3(a, b) and d3(b, c) and d3(c, d) and d3(d, y)
define d3(x, y):
    P(x, a) and d4(a, b) and d4(b, c) and d4(c, d) and d4(d, y)
define d4(x, y):
    P(x, a) and d5(a, b) and d5(b, c) and d5(c, d) and d5(d, y)
define d5(x, y):
    P(x, y)
transformation t(x):
    bind d0(x, y)
    admit Out(y)
",
    ),
    // Each act reaches a rule another way: by a retraction alone, through
    // a condition the rule names, from inside a branch or a loop. `aside`
    // reaches none, and `reads_backing` reads what a rule reads and
    // writes nothing the rule does.
    (
        "rules_reached_by_writes",
        "program rules_reached_by_writes
predicate Held(x: Subject)
predicate Backing(x: Subject, by: Subject)
predicate Share(x: Subject, n: Decimal)
predicate Aside(x: Subject)
define backed(x):
    Backing(x, by)
invariant held_is_backed:
    Held(x) implies backed(x)
invariant a_share_divides:
    Share(x, n) implies 10 / n >= 1
transformation drop_backing(x, by):
    retract Backing(x, by)
transformation hold_if(x):
    if not Aside(x):
        admit Held(x)
transformation hold_each(xs):
    for x in xs:
        admit Held(x)
transformation share(x, n):
    admit Share(x, n)
transformation aside(x):
    admit Aside(x)
transformation reads_backing(x):
    require Backing(x, _)
    admit Aside(x)
",
    ),
    // A rule over `pre` asks what the act changed, so every act that
    // writes anything reaches it.
    (
        "every_write_reaches_a_pre_rule",
        "program every_write_reaches_a_pre_rule
predicate Count(n: Decimal)
predicate Aside(x: Subject)
invariant the_count_stays:
    pre(Count(n)) implies Count(n)
transformation aside(x):
    admit Aside(x)
transformation count(n):
    admit Count(n)
transformation uncount(n):
    retract Count(n)
",
    ),
];

pub(crate) fn hostile_program(name: &str) -> Program {
    hostile_programs()
        .into_iter()
        .find(|(n, _)| n == &format!("hostile:{name}"))
        .unwrap_or_else(|| panic!("{name} is a hostile fragment"))
        .1
}

fn hostile_programs() -> Vec<(String, Program)> {
    HOSTILE
        .iter()
        .map(|(name, source)| {
            let program = morpholog_surface::parse_program(source)
                .unwrap_or_else(|e| panic!("hostile fragment `{name}` must parse: {e:?}"));
            (format!("hostile:{name}"), program)
        })
        .collect()
}

pub(crate) fn corpus_with_hostiles() -> Vec<(String, Program)> {
    corpus()
}

fn corpus() -> Vec<(String, Program)> {
    morpholog_examples::all_programs()
        .into_iter()
        .map(|p| (p.name.clone(), p))
        .chain(hostile_programs())
        .collect()
}

fn project(full: &State, scope: &LoadScope) -> State {
    State::from_claims(
        full.claims()
            .iter()
            .filter(|c| scope.admits(c, full))
            .cloned()
            .collect(),
    )
}

/// What a staged body shows an observer: the decision, or the delta
/// it would apply. A kernel error is compared by its text.
fn staged_observable(staged: &Result<StagedDelta, morpholog_core::EvalError>) -> String {
    match staged {
        Ok(StagedDelta::Rejected { reason }) => format!("rejected: {reason}"),
        Ok(StagedDelta::Staged {
            asserted,
            retracted,
            emitted,
        }) => format!("staged: +{asserted:?} -{retracted:?} !{emitted:?}"),
        Err(e) => format!("error: {e}"),
    }
}

/// What an outcome over the scope an act is decided on must share with
/// full state: everything but a body refusal's bindings and compared
/// values, which are read again over `describing_scope`.
fn decided_observable(
    outcome: &Result<morpholog_core::Outcome, morpholog_core::EvalError>,
) -> String {
    use morpholog_core::{Outcome, RejectionReason};
    if let Ok(Outcome::Rejected { reason }) = outcome
        && !matches!(reason, RejectionReason::Invariant { .. })
    {
        return format!("rejected: {reason}");
    }
    observable(outcome)
}

#[test]
fn body_only_scope_stages_the_same_delta_as_full_state() {
    let mut cases = 0usize;
    let mut skipped = 0usize;
    for (name, program) in &corpus() {
        let prepared = morpholog_test_support::prepare(program);
        for t in &program.transformations {
            for salt in 0..3u64 {
                let Some(args) = sample_args(program, t, salt) else {
                    skipped += 1;
                    continue;
                };
                let full = sample_state(program, 2, salt);
                let transition = morpholog_core::Transition {
                    transformation_name: t.name.clone(),
                    args,
                    actor: morpholog_test_support::test_actor(),
                    decided_at: None,
                };
                let scope = compute_load_scope(program, t, &transition, Reads::BODY);
                let projected = project(&full, &scope);
                let on_full = prepared
                    .stage_delta(&transition, &full, &mut same_subjects())
                    .map(|staged| staged.expect("the transformation is declared"));
                let on_projected = prepared
                    .stage_delta(&transition, &projected, &mut same_subjects())
                    .map(|staged| staged.expect("the transformation is declared"));
                assert_eq!(
                    staged_observable(&on_full),
                    staged_observable(&on_projected),
                    "programme `{name}`, transformation `{}`, salt {salt}: \
                     the body-only projection changed the staged delta - a \
                     body walker dropped a predicate the body reads (scope: {scope:?})",
                    t.name
                );
                cases += 1;
            }
        }
    }
    assert!(
        cases >= 100,
        "generator collapse: only {cases} cases ran ({skipped} skipped)"
    );
}

/// A refusal, described over `describing_scope`, is what full state says
/// of it in every part: the bindings, the values compared, the failing
/// part and the missing claims. The scope the act was decided on gives
/// some of them differently, so the wider one is doing the work.
#[test]
fn a_refusal_is_described_as_over_full_state() {
    let (mut refused, mut only_the_wider) = (0usize, 0usize);
    for (name, program) in &corpus() {
        let prepared = morpholog_test_support::prepare(program);
        for t in &program.transformations {
            for (salt, rows) in (0..12u64).flat_map(|salt| [(salt, 1), (salt, 2), (salt, 5)]) {
                let Some(args) = sample_args(program, t, salt) else {
                    continue;
                };
                let full = sample_state(program, rows, salt);
                let transition = morpholog_core::Transition {
                    transformation_name: t.name.clone(),
                    args,
                    actor: morpholog_test_support::test_actor(),
                    decided_at: None,
                };
                let reason = |state: &State| {
                    let staged = prepared.stage_delta(&transition, state, &mut same_subjects());
                    match staged {
                        Ok(Some(StagedDelta::Rejected { reason })) => Some(format!("{reason:?}")),
                        Ok(Some(StagedDelta::Staged { .. })) | Err(_) => None,
                        Ok(None) => panic!("the transformation is declared"),
                    }
                };
                let Some(whole) = reason(&full) else {
                    continue;
                };
                let reads = Reads::BODY;
                let wider = project(
                    &full,
                    &describing_scope(
                        program,
                        prepared.impact_plans(),
                        &UniqueKeys::of(program),
                        t,
                        &transition,
                        reads,
                    ),
                );
                let decided = project(&full, &compute_load_scope(program, t, &transition, reads));
                let case = format!("programme `{name}`, `{}`, salt {salt}, {rows} rows", t.name);
                assert_eq!(reason(&wider), Some(whole.clone()), "{case}");
                assert_eq!(
                    prepared.explain(&transition, &wider, &mut same_subjects()),
                    prepared.explain(&transition, &full, &mut same_subjects()),
                    "{case}"
                );
                refused += 1;
                only_the_wider += usize::from(reason(&decided) != Some(whole));
            }
        }
    }
    assert!(
        refused > 500 && only_the_wider > 10,
        "{refused} refused, {only_the_wider} described only by the wider scope"
    );
}

#[test]
fn scoped_loading_is_observationally_equivalent_to_full_state() {
    let mut cases = 0usize;
    let mut skipped = 0usize;
    let mut minted = false;
    let corpus = corpus();

    for (name, program) in &corpus {
        let prepared = morpholog_test_support::prepare(program);
        for t in &program.transformations {
            for salt in 0..3u64 {
                let Some(args) = sample_args(program, t, salt) else {
                    skipped += 1;
                    continue;
                };
                let full = sample_state(program, 2, salt);
                let transition = morpholog_core::Transition {
                    transformation_name: t.name.clone(),
                    args,
                    actor: morpholog_test_support::test_actor(),
                    decided_at: None,
                };
                let scope = compute_load_scope(program, t, &transition, Reads::BodyAndInvariants);
                let projected = project(&full, &scope);

                // Both runs draw the same subjects, so a minted subject
                // compares like any other value.
                let on_full = prepared
                    .propose(&transition, &full, &mut same_subjects())
                    .map(|outcome| outcome.expect("the transformation is declared"));
                let on_projected = prepared
                    .propose(&transition, &projected, &mut same_subjects())
                    .map(|outcome| outcome.expect("the transformation is declared"));
                minted |= observable(&on_full).contains("same-0");
                assert_eq!(
                    decided_observable(&on_full),
                    decided_observable(&on_projected),
                    "programme `{name}`, transformation `{}`, salt {salt}: \
                     the projected state changed the outcome - a walker \
                     dropped a predicate the evaluator reads (scope: {scope:?})",
                    t.name
                );
                // What `explain` prints says more than the outcome: the
                // failing part and the claims it is missing.
                let described = project(
                    &full,
                    &describing_scope(
                        program,
                        prepared.impact_plans(),
                        &UniqueKeys::of(program),
                        t,
                        &transition,
                        Reads::BodyAndInvariants,
                    ),
                );
                assert_eq!(
                    prepared.explain(&transition, &full, &mut same_subjects()),
                    prepared.explain(&transition, &described, &mut same_subjects()),
                    "programme `{name}`, transformation `{}`, salt {salt}: \
                     the projected state changed the explanation (scope: {scope:?})",
                    t.name
                );
                cases += 1;
            }
        }
    }
    // No silent caps: a generator regression that skips most of the
    // corpus must fail here, not quietly shrink coverage.
    assert!(
        cases >= 100,
        "generator collapse: only {cases} cases ran ({skipped} skipped)"
    );
    assert!(
        minted,
        "no case committed a minted subject, so the shared subject sequence is untested"
    );
}

/// What an act loads for the rules the interpreter keeps: every claim a
/// rule reads where the act writes one of them, and nothing for a rule it
/// cannot touch. What the body reads is loaded whatever the rules say.
#[test]
fn a_rule_is_loaded_only_where_the_act_can_touch_it() {
    let loads = |fragment: &str, act: &str| -> Vec<String> {
        let program = hostile_program(fragment);
        let t = program
            .transformations
            .iter()
            .find(|t| t.name.as_str() == act)
            .unwrap();
        let transition = morpholog_core::Transition {
            transformation_name: t.name.clone(),
            args: sample_args(&program, t, 0).unwrap(),
            actor: morpholog_test_support::test_actor(),
            decided_at: None,
        };
        let every: Vec<usize> = (0..program.invariants.len()).collect();
        compute_load_scope(&program, t, &transition, Reads::BodyAnd(&every))
            .filters
            .iter()
            .map(|(predicate, filter)| match filter {
                crate::propose::LoadFilter::Whole => predicate.to_string(),
                crate::propose::LoadFilter::Keyed(_) => format!("{predicate} by key"),
            })
            .collect()
    };
    let reached = "rules_reached_by_writes";
    for (act, expected) in [
        ("drop_backing", &["Backing", "Held"][..]),
        ("hold_if", &["Aside by key", "Backing", "Held"]),
        ("hold_each", &["Backing", "Held"]),
        ("share", &["Share"]),
        ("aside", &[]),
        ("reads_backing", &["Backing by key"]),
    ] {
        assert_eq!(loads(reached, act), expected, "{act}");
    }
    for act in ["aside", "count", "uncount"] {
        assert_eq!(
            loads("every_write_reaches_a_pre_rule", act),
            ["Count"],
            "{act}"
        );
    }
}

/// The rules the interpreter keeps, checked over what the act loaded and
/// over the whole record, given the delta the claims table reports: one
/// verdict, one witness, one error.
#[test]
fn an_interpreted_check_is_the_same_over_its_load_and_over_full_state() {
    use morpholog_core::{effective_delta, execution};
    let (mut held, mut refused, mut raised, mut spared) = (0usize, 0usize, 0usize, 0usize);
    for (name, program) in &corpus() {
        let prepared = morpholog_test_support::prepare(program);
        let every: Vec<usize> = (0..program.invariants.len()).collect();
        for t in &program.transformations {
            for (salt, rows) in (0..12u64).flat_map(|salt| [(salt, 1), (salt, 2)]) {
                let Some(args) = sample_args(program, t, salt) else {
                    continue;
                };
                let full = sample_state(program, rows, salt);
                let transition = morpholog_core::Transition {
                    transformation_name: t.name.clone(),
                    args,
                    actor: morpholog_test_support::test_actor(),
                    decided_at: None,
                };
                let Ok(Some(StagedDelta::Staged {
                    asserted,
                    retracted,
                    ..
                })) = prepared.stage_delta(&transition, &full, &mut same_subjects())
                else {
                    continue;
                };
                let effective = effective_delta(&full, &asserted, &retracted);
                let check = |state: &State| {
                    execution::refusal_under_effective_delta(
                        &asserted,
                        &retracted,
                        state,
                        &prepared.admission(),
                        &effective,
                    )
                };
                let scope = compute_load_scope(program, t, &transition, Reads::BodyAnd(&every));
                let on_full = check(&full);
                assert_eq!(
                    format!("{on_full:?}"),
                    format!("{:?}", check(&project(&full, &scope))),
                    "programme `{name}`, `{}`, salt {salt}, {rows} rows (scope: {scope:?})",
                    t.name
                );
                match on_full {
                    Ok(None) => held += 1,
                    Ok(Some(_)) => refused += 1,
                    Err(_) => raised += 1,
                }
                let written = morpholog_core::predicates_written_by(t);
                spared += usize::from(
                    prepared
                        .impact_plans()
                        .iter()
                        .any(|plan| !written.iter().any(|p| plan.may_read(p))),
                );
            }
        }
    }
    assert!(
        held > 100 && refused > 100 && raised > 0 && spared > 100,
        "{held} held, {refused} refused, {raised} raised, {spared} spared a rule"
    );
}

/// The plan's shape on the hostile fragments: which reads key, on what,
/// and which stay whole. Conjunction within a pattern is what makes a
/// narrow case narrow; a key a body produces, a rebound parameter, or an
/// unkeyed pattern beside a keyed one makes the read whole.
#[test]
fn the_read_plan_keys_what_the_body_fixes_and_nothing_else() {
    use morpholog_core::{KeyedPattern, KnownTerm, ReadFilter, ReadPlan, Row};
    let plan = |program_name: &str, transformation: &str| -> ReadPlan {
        let program = hostile_program(program_name);
        let t = program
            .transformations
            .iter()
            .find(|t| t.name.as_str() == transformation)
            .unwrap();
        ReadPlan::of(t, &program.definitions)
    };
    let param = |p: &str| KnownTerm::Parameter(p.into());
    let keyed = |patterns: &[&[(usize, KnownTerm)]]| {
        ReadFilter::Keyed(
            patterns
                .iter()
                .map(|c| KeyedPattern {
                    coordinates: c.to_vec(),
                })
                .collect(),
        )
    };

    let field = |predicate: &str, position: usize, of: &[(usize, KnownTerm)]| KnownTerm::Field {
        predicate: predicate.into(),
        position,
        of: of.to_vec(),
    };

    // A walk up from a known part: both of the body's patterns fix the
    // part, and the narrower one (part and ancestor) is subsumed.
    let reached = |seed: KnownTerm, from: usize, to: usize| KnownTerm::Reached {
        seed: Box::new(seed),
        link: morpholog_core::Link {
            predicate: "Parent".into(),
            from,
            to,
        },
    };
    let p = plan("recursive_condition", "t");
    assert_eq!(
        p.reads[&"Parent".into()],
        keyed(&[&[(0, reached(param("part"), 0, 1))]])
    );
    let p = plan("recursive_condition_from_a_bind", "t");
    assert_eq!(
        p.reads[&"Parent".into()],
        keyed(&[&[(0, reached(field("Item", 1, &[(0, param("item"))]), 0, 1))]])
    );
    let p = plan("recursive_condition_walking_down", "t");
    assert_eq!(
        p.reads[&"Parent".into()],
        keyed(&[&[(1, reached(param("ancestor"), 1, 0))]])
    );
    for whole in [
        "recursive_condition_far_argument_only",
        "recursive_condition_with_a_filter",
    ] {
        assert_eq!(
            plan(whole, "t").reads[&"Parent".into()],
            ReadFilter::Whole,
            "{whole}"
        );
    }

    let p = plan("bind_key_deferred", "clear");
    assert_eq!(p.reads[&"Owner".into()], keyed(&[&[(0, param("k"))]]));
    let who = field("Owner", 1, &[(0, param("k"))]);
    assert_eq!(p.reads[&"Cleared".into()], keyed(&[&[(0, who.clone())]]));
    assert_eq!(p.admits[&"Out".into()], keyed(&[&[(0, param("k"))]]));

    let p = plan("bind_chain", "ship");
    let shipment = field("Allocation", 1, &[(0, param("a"))]);
    let item = field("Allocation", 2, &[(0, param("a"))]);
    let order = field("Shipment", 1, &[(0, shipment.clone())]);
    let customer = field("Order", 1, &[(0, order.clone())]);
    assert_eq!(p.reads[&"Shipment".into()], keyed(&[&[(0, shipment)]]));
    assert_eq!(p.reads[&"Order".into()], keyed(&[&[(0, order)]]));
    assert_eq!(p.reads[&"Good".into()], keyed(&[&[(0, customer)]]));
    assert_eq!(
        p.reads[&"Stock".into()],
        keyed(&[&[(0, item.clone())]]),
        "the retract pattern, keyed by the item and the quantity the bind found, adds nothing to the bind's own"
    );
    assert_eq!(
        p.admits[&"Stock".into()],
        keyed(&[&[(0, item)]]),
        "`left` is a let, so the admit keys on the item alone"
    );

    let p = plan("read_before_bind", "clear");
    assert_eq!(p.reads[&"Cleared".into()], ReadFilter::Whole);
    assert_eq!(p.reads[&"Owner".into()], keyed(&[&[(0, param("k"))]]));

    let p = plan("bind_then_let", "clear");
    assert_eq!(p.reads[&"Owner".into()], keyed(&[&[(0, param("k"))]]));
    assert_eq!(p.reads[&"Cleared".into()], ReadFilter::Whole);

    let p = plan("bind_in_for", "clear");
    assert_eq!(p.reads[&"Cleared".into()], keyed(&[&[(0, who.clone())]]));
    assert_eq!(p.reads[&"Done".into()], ReadFilter::Whole);

    let p = plan("whole_bind_gives_nothing", "clear");
    assert_eq!(p.reads[&"Owner".into()], ReadFilter::Whole);
    assert_eq!(p.reads[&"Cleared".into()], ReadFilter::Whole);

    let p = plan("bind_key_through_definition_and_retract", "clear");
    assert_eq!(p.reads[&"Cleared".into()], keyed(&[&[(0, who.clone())]]));
    assert_eq!(p.reads[&"Flag".into()], keyed(&[&[(0, who)]]));

    let p = plan("parameter_survives_bind", "clear");
    assert_eq!(p.reads[&"Owner".into()], ReadFilter::Whole);
    assert_eq!(p.reads[&"Cleared".into()], keyed(&[&[(0, param("k"))]]));

    let p = plan("keyed_beside_unkeyed", "take");
    assert_eq!(p.reads[&"Seat".into()], ReadFilter::Whole);

    let p = plan("two_coordinates", "book");
    assert_eq!(
        p.reads[&"Booked".into()],
        keyed(&[&[(0, param("trade")), (1, param("book"))]]),
        "two coordinates of one pattern stay one conjunction"
    );

    let p = plan("through_definition_parameter", "take");
    assert_eq!(p.reads[&"Held".into()], keyed(&[&[(0, param("k"))]]));
    assert_eq!(p.reads[&"Free".into()], ReadFilter::Whole);

    let p = plan("actor_keyed", "act");
    assert_eq!(
        p.reads[&"May".into()],
        keyed(&[&[(0, KnownTerm::Actor), (1, param("k"))]])
    );

    let p = plan("keyed_retract_and_sum", "settle");
    assert_eq!(p.reads[&"Line".into()], keyed(&[&[(0, param("k"))]]));
    assert_eq!(p.reads[&"Total".into()], keyed(&[&[(0, param("k"))]]));
    assert_eq!(
        p.admits[&"Total".into()],
        keyed(&[&[
            (0, param("k")),
            (
                1,
                KnownTerm::Literal(morpholog_core::Value::decimal("1").unwrap())
            )
        ]])
    );

    let p = plan("let_key_deferred", "follow");
    assert_eq!(p.reads[&"Pointer".into()], keyed(&[&[(0, param("k"))]]));
    assert_eq!(p.reads[&"Target".into()], ReadFilter::Whole);

    let p = plan("parameter_rebound_by_let", "t");
    assert_eq!(p.reads[&"Link".into()], ReadFilter::Whole);
    assert_eq!(p.reads[&"P".into()], ReadFilter::Whole);
    assert_eq!(p.admits[&"Out".into()], ReadFilter::Whole);
    let element = |p: &str| KnownTerm::Element {
        parameter: p.into(),
    };
    let p = plan("parameter_rebound_by_for", "t");
    assert_eq!(
        p.reads[&"P".into()],
        keyed(&[&[(0, element("items"))]]),
        "inside the loop the name is the loop's element, whatever it was outside"
    );
    assert_eq!(p.admits[&"Out".into()], ReadFilter::Whole);

    let p = plan("for_over_parameter", "merge");
    assert_eq!(p.reads[&"Held".into()], keyed(&[&[(0, element("others"))]]));
    assert_eq!(
        p.reads[&"Stock".into()],
        keyed(&[&[(0, element("others"))]])
    );
    let place = |place: usize| KnownTerm::Place {
        row: Row {
            parameter: "rows".into(),
            nesting: 0,
        },
        place,
    };
    let p = plan("for_over_rows", "see");
    assert_eq!(
        p.reads[&"Cost".into()],
        keyed(&[&[(0, place(1))]]),
        "the pattern naming both places loads no row the day alone does not"
    );
    assert_eq!(
        p.admits[&"Cost".into()],
        keyed(&[&[(0, place(1)), (1, place(0))]])
    );
    let p = plan("forall_in_parameter", "merge");
    assert_eq!(
        p.reads[&"Stock".into()],
        keyed(&[&[(0, element("others"))]])
    );
    let p = plan("member_in_negated_exists", "merge");
    assert_eq!(
        p.reads[&"Alloc".into()],
        keyed(&[&[(1, element("others"))]])
    );
    let p = plan("member_in_sum", "merge");
    assert_eq!(
        p.reads[&"Stock".into()],
        keyed(&[&[(0, element("others"))]])
    );
    let p = plan("member_before_pattern", "merge");
    assert_eq!(
        p.reads[&"Stock".into()],
        keyed(&[&[(0, element("others"))]])
    );
    for (fragment, transformation) in [
        ("member_after_raising", "check"),
        ("negated_membership", "merge"),
        ("membership_under_or", "merge"),
        ("for_over_let_collection", "merge"),
        ("collection_rebound_by_let", "merge"),
        ("loop_binding_rebound_by_let", "check"),
    ] {
        let p = plan(fragment, transformation);
        assert_eq!(
            p.reads[&"Stock".into()],
            ReadFilter::Whole,
            "{fragment}: no element key here"
        );
    }
    let p = plan("loop_binding_read_after_loop", "merge");
    assert_eq!(
        p.reads[&"Stock".into()],
        keyed(&[&[(0, element("others"))]])
    );
    assert_eq!(p.reads[&"Done".into()], ReadFilter::Whole);
    let p = plan("loop_binding_shadows_bind_field", "check");
    assert_eq!(
        p.reads[&"Stock".into()],
        keyed(&[&[(0, element("others"))]]),
        "the loop's name wins over the bind's inside the loop"
    );
    let p = plan("nested_loop_rebinds_the_name", "check");
    assert_eq!(
        p.reads[&"Stock".into()],
        ReadFilter::Whole,
        "inside the inner loop the name is the inner loop's"
    );
}

/// Stage one transformation of a hostile fragment over `full` and over
/// its body-only projection; both must show the same.
fn stage_over(
    fragment: &str,
    args: Vec<morpholog_core::EvalValue>,
    full: Vec<morpholog_core::ClaimInstance>,
) -> (String, State) {
    let program = hostile_program(fragment);
    let t = &program.transformations[0];
    let prepared = morpholog_test_support::prepare(&program);
    let full = State::from_claims(full);
    let transition = morpholog_core::Transition {
        transformation_name: t.name.clone(),
        args,
        actor: morpholog_test_support::test_actor(),
        decided_at: None,
    };
    let scope = compute_load_scope(&program, t, &transition, Reads::BODY);
    let projected = project(&full, &scope);
    let on_full = prepared
        .stage_delta(&transition, &full, &mut same_subjects())
        .map(|staged| staged.expect("the transformation is declared"));
    let on_projected = prepared
        .stage_delta(&transition, &projected, &mut same_subjects())
        .map(|staged| staged.expect("the transformation is declared"));
    let shown = staged_observable(&on_full);
    assert_eq!(
        shown,
        staged_observable(&on_projected),
        "{fragment}: the projection changed the staged delta (scope: {scope:?})"
    );
    (shown, projected)
}

/// Three held items in stock, two of them in the collection: the loop
/// runs over two, the projection holds two of three, and the act stages.
#[test]
fn a_loop_over_a_collection_parameter_reads_only_its_elements() {
    use morpholog_test_support::{claim_instance, coll, dec, subj};
    let full = vec![
        claim_instance("Held", &[subj("i1")]),
        claim_instance("Held", &[subj("i2")]),
        claim_instance("Held", &[subj("i3")]),
        claim_instance("Stock", &[subj("i1"), dec(5)]),
        claim_instance("Stock", &[subj("i2"), dec(5)]),
        claim_instance("Stock", &[subj("i3"), dec(5)]),
    ];
    let (shown, projected) = stage_over(
        "for_over_parameter",
        vec![subj("t"), coll(vec![subj("i1"), subj("i2")])],
        full.clone(),
    );
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Stock").count(), 2);
    assert_eq!(projected.claims_for("Held").count(), 2);

    // An empty collection: the loop runs over nothing, the load holds nothing.
    let (shown, projected) = stage_over(
        "for_over_parameter",
        vec![subj("t"), coll(vec![])],
        full.clone(),
    );
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims().len(), 0);

    // A duplicate element: the kernel iterates it twice, the load holds it once.
    let (shown, projected) = stage_over(
        "for_over_parameter",
        vec![subj("t"), coll(vec![subj("i1"), subj("i1")])],
        full,
    );
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Stock").count(), 1);
}

/// A loop over rows loads what its rows' days name, and decides what a
/// load of everything decides.
#[test]
fn a_loop_over_rows_reads_only_the_rows_its_places_name() {
    use morpholog_test_support::{claim_instance, coll, dec, subj};
    let cost = |day: &str, amount: i64| claim_instance("Cost", &[subj(day), dec(amount)]);
    let (shown, projected) = stage_over(
        "for_over_rows",
        vec![
            subj("t"),
            coll(vec![
                coll(vec![dec(5), subj("d1")]),
                coll(vec![dec(7), subj("d2")]),
            ]),
        ],
        vec![cost("d1", 5), cost("d2", 6), cost("d3", 7)],
    );
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Cost").count(), 2);
}

/// A tree with a chain four steps long, a second chain beside it, and a
/// loop.
pub(crate) fn a_forest() -> Vec<morpholog_core::ClaimInstance> {
    use morpholog_test_support::{claim_instance, subj};
    vec![
        claim_instance("Parent", &[subj("b"), subj("a")]),
        claim_instance("Parent", &[subj("c"), subj("b")]),
        claim_instance("Parent", &[subj("d"), subj("c")]),
        claim_instance("Parent", &[subj("e"), subj("d")]),
        claim_instance("Parent", &[subj("s"), subj("c")]),
        claim_instance("Parent", &[subj("x"), subj("y")]),
        claim_instance("Parent", &[subj("y"), subj("x")]),
    ]
}

/// A gate that follows a tree four steps loads the chain above the part
/// and nothing else, and decides as the whole state does, whether it
/// calls the recursive condition itself or reaches it through another,
/// up, down, sideways and round a loop.
#[test]
fn a_walk_up_from_a_known_part_loads_the_chain_above_it() {
    use morpholog_test_support::subj;
    for fragment in ["recursive_condition", "recursive_condition_through_another"] {
        for (part, ancestor, admitted, chain) in [
            ("e", "a", true, 4),
            ("e", "c", true, 4),
            ("a", "e", false, 0),
            ("e", "s", false, 4),
            ("s", "b", true, 3),
            ("x", "x", true, 2),
            ("x", "a", false, 2),
            ("nobody", "a", false, 0),
        ] {
            let (shown, projected) =
                stage_over(fragment, vec![subj(part), subj(ancestor)], a_forest());
            assert_eq!(
                shown.starts_with("staged:"),
                admitted,
                "{fragment} {part} {ancestor}: {shown}"
            );
            assert_eq!(
                projected.claims_for("Parent").count(),
                chain,
                "{fragment} {part} {ancestor}"
            );
        }
    }
}

/// The seed is the part an earlier `bind` found: the load seeks the
/// item, then the chain above its part.
#[test]
fn a_walk_up_from_a_bound_part_loads_the_item_and_its_chain() {
    use morpholog_test_support::{claim_instance, subj};
    let mut full = a_forest();
    full.push(claim_instance("Item", &[subj("i1"), subj("e")]));
    full.push(claim_instance("Item", &[subj("i2"), subj("s")]));
    let (shown, projected) = stage_over(
        "recursive_condition_from_a_bind",
        vec![subj("i1"), subj("b")],
        full.clone(),
    );
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Item").count(), 1);
    assert_eq!(projected.claims_for("Parent").count(), 4);
    let (shown, _) = stage_over(
        "recursive_condition_from_a_bind",
        vec![subj("i2"), subj("d")],
        full,
    );
    assert!(!shown.starts_with("staged:"), "{shown}");
}

/// The shapes the load cannot follow read the tree whole, and still
/// decide as the whole state does.
#[test]
fn a_shape_the_load_cannot_follow_reads_the_tree_whole() {
    use morpholog_test_support::{claim_instance, subj};
    let mut full = a_forest();
    for part in ["b", "c", "d", "e"] {
        full.push(claim_instance("Active", &[subj(part)]));
    }
    for (fragment, args) in [
        ("recursive_condition_far_argument_only", vec![subj("a")]),
        (
            "recursive_condition_with_a_filter",
            vec![subj("e"), subj("a")],
        ),
    ] {
        let (shown, projected) = stage_over(fragment, args, full.clone());
        assert!(shown.starts_with("staged:"), "{fragment}: {shown}");
        assert_eq!(projected.claims_for("Parent").count(), 7, "{fragment}");
    }
}

/// A condition that walks from a parent to its children follows the
/// link the other way: the load holds the rows below the part.
#[test]
fn a_link_followed_from_its_second_coordinate_loads_the_rows_below() {
    use morpholog_test_support::subj;
    for (ancestor, part, admitted, below) in [
        ("a", "e", true, 5),
        ("c", "s", true, 3),
        ("d", "s", false, 1),
        ("x", "x", true, 2),
    ] {
        let (shown, projected) = stage_over(
            "recursive_condition_walking_down",
            vec![subj(ancestor), subj(part)],
            a_forest(),
        );
        assert_eq!(
            shown.starts_with("staged:"),
            admitted,
            "{ancestor} {part}: {shown}"
        );
        assert_eq!(
            projected.claims_for("Parent").count(),
            below,
            "{ancestor} {part}"
        );
    }
}

/// The merge act's own shape: a positive membership test inside a
/// negated existential narrows the pattern beside it.
#[test]
fn a_membership_test_inside_a_negated_existential_keys_its_pattern() {
    use morpholog_test_support::{claim_instance, coll, subj};
    let full = vec![
        claim_instance("Alloc", &[subj("a1"), subj("i1")]),
        claim_instance("Alloc", &[subj("a2"), subj("i2")]),
        claim_instance("Alloc", &[subj("a3"), subj("i3")]),
    ];
    // a1 is listed, so the gate holds; a3's item is outside and never read.
    let (shown, projected) = stage_over(
        "member_in_negated_exists",
        vec![subj("t"), coll(vec![subj("i1")]), coll(vec![subj("a1")])],
        full.clone(),
    );
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Alloc").count(), 1);
    // a2 is in the collection and unlisted, so the gate refuses, alike.
    let (shown, _) = stage_over(
        "member_in_negated_exists",
        vec![
            subj("t"),
            coll(vec![subj("i1"), subj("i2")]),
            coll(vec![subj("a1")]),
        ],
        full,
    );
    assert!(shown.starts_with("rejected:"), "{shown}");
}

/// A row outside the collection makes a conjunct raise before the
/// membership test is reached. The whole state errors; a load that
/// dropped the row would reject instead. The plan keeps the read whole.
#[test]
fn a_membership_test_behind_a_raising_conjunct_keeps_the_error_observable() {
    use morpholog_test_support::{claim_instance, coll, dec, subj};
    let full = vec![
        claim_instance("Stock", &[subj("outside"), dec(0)]),
        claim_instance("Stock", &[subj("inside"), dec(5)]),
    ];
    let (shown, projected) = stage_over(
        "member_after_raising",
        vec![subj("t"), coll(vec![subj("inside")])],
        full,
    );
    assert!(
        shown.starts_with("error:"),
        "the division by zero must surface: {shown}"
    );
    assert_eq!(projected.claims_for("Stock").count(), 2);
}

/// A `let` in the loop replaces the loop's value, so the read it keys is
/// of the replacement, which the collection never named.
#[test]
fn a_loop_binding_a_let_replaces_reads_through_the_replacement() {
    use morpholog_test_support::{claim_instance, coll, subj};
    let full = vec![claim_instance("Stock", &[subj("outside")])];
    let (shown, projected) = stage_over(
        "loop_binding_rebound_by_let",
        vec![subj("t"), coll(vec![subj("inside")])],
        full,
    );
    assert!(
        shown.starts_with("staged:"),
        "the replaced value finds its row: {shown}"
    );
    assert_eq!(projected.claims_for("Stock").count(), 1);
}

/// A parameter rebound by `let` reads through its new value: with a link
/// from the argument to another subject, and a row only under that other
/// subject, the projection must still hold the row the body reads. The
/// generated states seldom hold this coincidence, so it is built.
#[test]
fn a_rebound_parameter_reads_its_predicate_whole() {
    let (_, program) = hostile_programs()
        .into_iter()
        .find(|(n, _)| n == "hostile:parameter_rebound_by_let")
        .unwrap();
    let t = &program.transformations[0];
    let prepared = morpholog_test_support::prepare(&program);
    let full = State::from_claims(vec![
        morpholog_test_support::claim_instance(
            "Link",
            &[
                morpholog_test_support::subj("k"),
                morpholog_test_support::subj("t"),
            ],
        ),
        morpholog_test_support::claim_instance("P", &[morpholog_test_support::subj("t")]),
    ]);
    let args = vec![morpholog_test_support::subj("k")];
    let transition = morpholog_core::Transition {
        transformation_name: t.name.clone(),
        args,
        actor: morpholog_test_support::test_actor(),
        decided_at: None,
    };
    let scope = compute_load_scope(&program, t, &transition, Reads::BODY);
    let projected = project(&full, &scope);
    let on_full = prepared
        .stage_delta(&transition, &full, &mut same_subjects())
        .map(|staged| staged.expect("the transformation is declared"));
    let on_projected = prepared
        .stage_delta(&transition, &projected, &mut same_subjects())
        .map(|staged| staged.expect("the transformation is declared"));
    assert!(
        matches!(on_full, Ok(StagedDelta::Staged { .. })),
        "the body reads P through the link: {on_full:?}"
    );
    assert_eq!(
        staged_observable(&on_full),
        staged_observable(&on_projected)
    );
}

/// The chain fixture: two shipments, each through its own shipment and
/// order to its own good customer, and a third item nobody allocated.
pub(crate) fn chain_state() -> Vec<morpholog_core::ClaimInstance> {
    use morpholog_test_support::{claim_instance, dec, subj};
    vec![
        claim_instance("Allocation", &[subj("a1"), subj("s1"), subj("i1")]),
        claim_instance("Allocation", &[subj("a2"), subj("s2"), subj("i2")]),
        claim_instance("Shipment", &[subj("s1"), subj("o1")]),
        claim_instance("Shipment", &[subj("s2"), subj("o2")]),
        claim_instance("Order", &[subj("o1"), subj("c1")]),
        claim_instance("Order", &[subj("o2"), subj("c2")]),
        claim_instance("Good", &[subj("c1")]),
        claim_instance("Good", &[subj("c2")]),
        claim_instance("Stock", &[subj("i1"), dec(5)]),
        claim_instance("Stock", &[subj("i2"), dec(5)]),
        claim_instance("Stock", &[subj("i3"), dec(5)]),
    ]
}

/// Stage `ship(a1)` of the chain fragment over `full` and over its
/// body-only projection; both must show the same, and the projection is
/// returned for the caller to say how small it had to be.
fn ship_a1_over(full: Vec<morpholog_core::ClaimInstance>) -> (String, State) {
    let program = hostile_program("bind_chain");
    let t = &program.transformations[0];
    let prepared = morpholog_test_support::prepare(&program);
    let full = State::from_claims(full);
    let transition = morpholog_core::Transition {
        transformation_name: t.name.clone(),
        args: vec![morpholog_test_support::subj("a1")],
        actor: morpholog_test_support::test_actor(),
        decided_at: None,
    };
    let scope = compute_load_scope(&program, t, &transition, Reads::BODY);
    let projected = project(&full, &scope);
    let on_full = prepared
        .stage_delta(&transition, &full, &mut same_subjects())
        .map(|staged| staged.expect("the transformation is declared"));
    let on_projected = prepared
        .stage_delta(&transition, &projected, &mut same_subjects())
        .map(|staged| staged.expect("the transformation is declared"));
    let shown = staged_observable(&on_full);
    assert_eq!(
        shown,
        staged_observable(&on_projected),
        "the projection changed the staged delta (scope: {scope:?})"
    );
    (shown, projected)
}

/// Every link matches: the projection holds one row per link and the
/// one stock row the allocation names, and the act stages through it.
#[test]
fn a_chain_of_binds_reads_only_the_rows_the_links_name() {
    let (shown, projected) = ship_a1_over(chain_state());
    assert!(shown.starts_with("staged:"), "{shown}");
    let mut rows: Vec<String> = projected
        .claims()
        .iter()
        .map(|c| format!("{} {:?}", c.predicate, c.args))
        .collect();
    rows.sort();
    let wanted = ["Allocation", "Good", "Order", "Shipment", "Stock"];
    assert_eq!(rows.len(), wanted.len(), "{rows:#?}");
    for (row, predicate) in rows.iter().zip(wanted) {
        assert!(row.starts_with(predicate), "{row} is not a {predicate} row");
    }
    assert!(
        rows.iter()
            .any(|r| r.starts_with("Stock") && r.contains("i1")),
        "{rows:#?}"
    );
}

/// A parent matching several rows: every value they hold reaches the
/// load, and the kernel's error is the same over the projection.
#[test]
fn a_parent_matching_several_rows_loads_every_dependant_and_errors_alike() {
    use morpholog_test_support::{claim_instance, subj};
    let mut full = chain_state();
    full.push(claim_instance(
        "Allocation",
        &[subj("a1"), subj("s1"), subj("i2")],
    ));
    let (shown, projected) = ship_a1_over(full);
    assert!(shown.starts_with("error:"), "{shown}");
    assert_eq!(
        projected.claims_for("Stock").count(),
        2,
        "both items' stock"
    );
}

/// The dependent row is absent: the act stops at that bind on both.
#[test]
fn an_absent_dependant_decides_alike() {
    let full: Vec<_> = chain_state()
        .into_iter()
        .filter(|c| !(c.predicate.as_str() == "Stock" && format!("{:?}", c.args).contains("i1")))
        .collect();
    let (shown, projected) = ship_a1_over(full);
    assert!(!shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Stock").count(), 0);
}

/// Two allocations name one item: the item's row is loaded once, and the
/// act stages.
#[test]
fn two_parents_naming_one_dependant_load_it_once() {
    use morpholog_test_support::{claim_instance, subj};
    let full: Vec<_> = chain_state()
        .into_iter()
        .map(|c| {
            if c.predicate.as_str() == "Allocation" && format!("{:?}", c.args).contains("a2") {
                claim_instance("Allocation", &[subj("a2"), subj("s2"), subj("i1")])
            } else {
                c
            }
        })
        .collect();
    let (shown, projected) = ship_a1_over(full);
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Stock").count(), 1);
}

/// A refusal after the dependent read: the quantity the chain reached
/// fails the gate on both.
#[test]
fn a_refusal_after_the_dependent_read_decides_alike() {
    use morpholog_test_support::{claim_instance, dec, subj};
    let full: Vec<_> = chain_state()
        .into_iter()
        .map(|c| {
            if c.predicate.as_str() == "Stock" && format!("{:?}", c.args).contains("i1") {
                claim_instance("Stock", &[subj("i1"), dec(0)])
            } else {
                c
            }
        })
        .collect();
    let (shown, _) = ship_a1_over(full);
    assert!(shown.starts_with("rejected:"), "{shown}");
}

/// In an atomic batch, an act after one that admits a predicate a key
/// reads through loses that key and keeps its others; one that only
/// retracts, or admits a predicate off the chain, changes nothing.
#[test]
fn a_key_read_through_an_earlier_admission_is_dropped_and_the_rest_kept() {
    use crate::propose::LoadFilter;
    use std::collections::BTreeSet;
    let program = morpholog_surface::parse_program(
        "program batch_keys
predicate Allocation(a: Subject, item: Subject)
predicate Stock(warehouse: Subject, item: Subject, on_hand: Decimal)
predicate Out(a: Subject)
transformation ship(a, warehouse):
    bind Allocation(a, item)
    bind Stock(warehouse, item, on_hand)
    admit Out(a)
",
    )
    .expect("parses");
    let t = &program.transformations[0];
    let transition = morpholog_core::Transition {
        transformation_name: t.name.clone(),
        args: vec![
            morpholog_test_support::subj("a1"),
            morpholog_test_support::subj("w1"),
        ],
        actor: morpholog_test_support::test_actor(),
        decided_at: None,
    };
    let scope = || compute_load_scope(&program, t, &transition, Reads::BODY);
    let stock_positions = |scope: &LoadScope| -> Vec<Vec<usize>> {
        match &scope.filters[&"Stock".into()] {
            LoadFilter::Whole => vec![],
            LoadFilter::Keyed(patterns) => patterns
                .iter()
                .map(|p| p.iter().map(|(i, _)| *i).collect())
                .collect(),
        }
    };
    let untouched = scope();
    assert_eq!(stock_positions(&untouched), vec![vec![0, 1]]);

    let mut after_allocation = scope();
    after_allocation.after_admissions_of(&BTreeSet::from(["Allocation".into()]));
    assert_eq!(
        stock_positions(&after_allocation),
        vec![vec![0]],
        "the item key read through Allocation goes, the warehouse parameter stays"
    );
    assert_eq!(
        after_allocation.filters[&"Allocation".into()],
        untouched.filters[&"Allocation".into()],
        "the parent's own parameter key is untouched"
    );

    let mut after_stock = scope();
    after_stock.after_admissions_of(&BTreeSet::from(["Stock".into()]));
    assert_eq!(
        after_stock, untouched,
        "an admission off the chain changes nothing"
    );

    let mut after_nothing = scope();
    after_nothing.after_admissions_of(&BTreeSet::new());
    assert_eq!(after_nothing, untouched);

    // With no other coordinate, the pattern becomes whole.
    let program = morpholog_surface::parse_program(
        "program batch_keys_alone
predicate Allocation(a: Subject, item: Subject)
predicate Stock(item: Subject, on_hand: Decimal)
predicate Out(a: Subject)
transformation ship(a):
    bind Allocation(a, item)
    bind Stock(item, on_hand)
    admit Out(a)
",
    )
    .expect("parses");
    let t = &program.transformations[0];
    let mut alone = compute_load_scope(
        &program,
        t,
        &morpholog_core::Transition {
            transformation_name: t.name.clone(),
            args: vec![morpholog_test_support::subj("a1")],
            actor: morpholog_test_support::test_actor(),
            decided_at: None,
        },
        Reads::BODY,
    );
    alone.after_admissions_of(&BTreeSet::from(["Allocation".into()]));
    assert_eq!(alone.filters[&"Stock".into()], LoadFilter::Whole);
}

/// The read plan of a fragment's transformation `t`.
fn plan_of(fragment: &str) -> morpholog_core::ReadPlan {
    let program = hostile_program(fragment);
    let t = program
        .transformations
        .iter()
        .find(|t| t.name.as_str() == "t")
        .unwrap();
    morpholog_core::ReadPlan::of(t, &program.definitions)
}

fn keyed_by(patterns: &[&[(usize, morpholog_core::KnownTerm)]]) -> morpholog_core::ReadFilter {
    morpholog_core::ReadFilter::Keyed(
        patterns
            .iter()
            .map(|c| morpholog_core::KeyedPattern {
                coordinates: c.to_vec(),
            })
            .collect(),
    )
}

fn field_of(
    predicate: &str,
    position: usize,
    of: &[(usize, morpholog_core::KnownTerm)],
) -> morpholog_core::KnownTerm {
    morpholog_core::KnownTerm::Field {
        predicate: predicate.into(),
        position,
        of: of.to_vec(),
    }
}

fn param_of(name: &str) -> morpholog_core::KnownTerm {
    morpholog_core::KnownTerm::Parameter(name.into())
}

/// A pattern inside a proposition keys the patterns after it by what it
/// binds, and never itself.
#[test]
fn a_key_found_inside_a_proposition_keys_the_reads_after_it() {
    let by_item = [(1, param_of("item"))];
    let p = plan_of("join_in_sum");
    assert_eq!(p.reads[&"Alloc".into()], keyed_by(&[&by_item]));
    assert_eq!(
        p.reads[&"Live".into()],
        keyed_by(&[&[(0, field_of("Alloc", 0, &by_item))]])
    );

    let p = plan_of("join_in_negated_exists");
    assert_eq!(
        p.reads[&"Sent".into()],
        keyed_by(&[&[(0, field_of("Ship", 0, &[(1, param_of("order"))]))]])
    );

    let line = field_of("Alloc", 1, &[(2, param_of("item"))]);
    let p = plan_of("join_through_definitions");
    assert_eq!(p.reads[&"Line".into()], keyed_by(&[&[(0, line.clone())]]));
    assert_eq!(
        p.reads[&"Status".into()],
        keyed_by(&[&[(0, field_of("Line", 1, &[(0, line)]))]])
    );

    // A pattern with a known name and a new one: keyed by the known one.
    let start = [(0, param_of("start"))];
    let p = plan_of("two_occurrences");
    assert_eq!(
        p.reads[&"Link".into()],
        keyed_by(&[&start, &[(0, field_of("Link", 1, &start))]])
    );
    assert_eq!(
        p.reads[&"Mark".into()],
        keyed_by(&[&[(0, field_of("Link", 1, &[(0, field_of("Link", 1, &start))]))]])
    );

    let p = plan_of("repeated_variable");
    assert_eq!(
        p.reads[&"Val".into()],
        keyed_by(&[&[(0, field_of("Pair", 1, &[(0, param_of("k"))]))]])
    );

    let p = plan_of("raising_after_parent");
    assert_eq!(
        p.reads[&"Live".into()],
        keyed_by(&[&[(0, field_of("Alloc", 0, &by_item))]])
    );

    // The binder of an `exists` in a definition is its own, not the
    // caller's parameter of that name.
    let p = plan_of("called_exists_shares_a_name");
    assert_eq!(
        p.reads[&"Sent".into()],
        keyed_by(&[&[(0, field_of("Ship", 0, &[(1, param_of("order"))]))]])
    );

    // Patterns before their key, with only patterns between, are keyed,
    // and what they then bind keys the reads after them.
    let line = field_of("Line", 0, &[(1, param_of("order"))]);
    let p = plan_of("join_reversed");
    assert_eq!(p.reads[&"Alloc".into()], keyed_by(&[&[(1, line.clone())]]));
    assert_eq!(
        p.reads[&"Sent".into()],
        keyed_by(&[&[(0, field_of("Alloc", 2, &[(1, line)]))]])
    );
}

/// The order's allocations are found through its lines, though the gate
/// names the allocation first; another order's unsent shipment is not
/// loaded, and this order's refuses alike.
#[test]
fn a_key_found_after_its_pattern_decides_alike() {
    use morpholog_test_support::{claim_instance, subj};
    let full = |sent: &[&str]| {
        let mut claims = vec![
            claim_instance("Line", &[subj("l1"), subj("o1")]),
            claim_instance("Line", &[subj("l2"), subj("o2")]),
            claim_instance("Alloc", &[subj("a1"), subj("l1"), subj("s1")]),
            claim_instance("Alloc", &[subj("a2"), subj("l2"), subj("s2")]),
        ];
        claims.extend(sent.iter().map(|s| claim_instance("Sent", &[subj(s)])));
        claims
    };
    let args = || vec![subj("o"), subj("o1")];
    let (shown, projected) = stage_over("join_reversed", args(), full(&["s1"]));
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Alloc").count(), 1);
    assert_eq!(projected.claims_for("Sent").count(), 1);
    let (shown, _) = stage_over("join_reversed", args(), full(&["s2"]));
    assert!(shown.starts_with("rejected:"), "{shown}");
}

/// Where a key found inside a proposition would change what the kernel
/// sees, the read stays whole.
#[test]
fn a_key_found_inside_a_proposition_stays_out_of_reads_it_could_change() {
    // Behind a membership test, which can raise.
    let p = plan_of("member_between_patterns");
    assert_eq!(p.reads[&"P".into()], morpholog_core::ReadFilter::Whole);
    assert_eq!(p.reads[&"Q".into()], keyed_by(&[&[(1, param_of("tag"))]]));
    // Behind a conjunct that can raise.
    let p = plan_of("raising_between_patterns");
    assert_eq!(p.reads[&"Live".into()], morpholog_core::ReadFilter::Whole);
    // A name a `let` binds is never known.
    let p = plan_of("let_named_like_a_binder");
    assert_eq!(p.reads[&"Line".into()], morpholog_core::ReadFilter::Whole);
}

/// What a called condition's patterns bind, and what a `forall`'s source
/// binds, keys the reads after them.
#[test]
fn a_key_found_inside_a_call_or_a_forall_source_keys_the_reads_after_it() {
    let by_r = [(0, param_of("r"))];
    let cited = [
        (0, field_of("Cite", 1, &by_r)),
        (1, field_of("Cite", 2, &by_r)),
    ];
    let p = plan_of("key_out_of_a_call");
    assert_eq!(p.reads[&"Cite".into()], keyed_by(&[&by_r]));
    assert_eq!(p.reads[&"Cur".into()], keyed_by(&[&cited]));

    let p = plan_of("key_out_of_a_forall_source");
    assert_eq!(p.reads[&"Cur".into()], keyed_by(&[&cited]));

    let p = plan_of("key_out_of_a_bound_call");
    assert_eq!(
        p.reads[&"Cleared".into()],
        keyed_by(&[&[(0, field_of("Owner", 1, &[(0, param_of("k"))]))]])
    );

    let p = plan_of("key_out_of_a_raising_call");
    assert_eq!(
        p.reads[&"Mark".into()],
        keyed_by(&[&[(0, field_of("Live", 0, &[(1, param_of("item"))]))]])
    );
}

/// Where a call cannot say which row keys a name, or a key would reach
/// back across it, the read stays whole.
#[test]
fn a_call_keys_nothing_it_cannot_follow() {
    let p = plan_of("call_with_an_or");
    assert_eq!(p.reads[&"C".into()], morpholog_core::ReadFilter::Whole);
    let p = plan_of("member_after_a_call");
    assert_eq!(p.reads[&"P".into()], morpholog_core::ReadFilter::Whole);
}

/// A key the loader could not send reads whole: the deep calls' `P`, and
/// the `Out` that `y` would key.
#[test]
fn a_key_nested_too_deep_reads_whole() {
    let p = plan_of("calls_nesting_deep");
    assert_eq!(p.reads[&"P".into()], morpholog_core::ReadFilter::Whole);
    assert_eq!(p.admits[&"Out".into()], morpholog_core::ReadFilter::Whole);
}

/// Two revisions each cite one claim. Checking the first loads only its
/// citation's current claim, and decides as the full state does: current
/// stages, superseded refuses.
#[test]
fn a_key_out_of_a_call_reads_only_the_rows_it_reaches() {
    use morpholog_test_support::{claim_instance, subj};
    let full = |current: &str| {
        vec![
            claim_instance("Cite", &[subj("r1"), subj("s1"), subj("c1")]),
            claim_instance("Cite", &[subj("r2"), subj("s2"), subj("c2")]),
            claim_instance("Cur", &[subj("s1"), subj(current)]),
            claim_instance("Cur", &[subj("s2"), subj("c2")]),
        ]
    };
    for fragment in ["key_out_of_a_call", "key_out_of_a_forall_source"] {
        let (shown, projected) = stage_over(fragment, vec![subj("o"), subj("r1")], full("c1"));
        assert!(shown.starts_with("staged:"), "{fragment}: {shown}");
        assert_eq!(projected.claims_for("Cite").count(), 1, "{fragment}");
        assert_eq!(projected.claims_for("Cur").count(), 1, "{fragment}");
        let (shown, _) = stage_over(fragment, vec![subj("o"), subj("r1")], full("c0"));
        assert!(shown.starts_with("rejected:"), "{fragment}: {shown}");
    }
}

/// A zero quantity of the item raises inside the call, over the full
/// state and the projection alike.
#[test]
fn a_raising_call_raises_alike_over_the_projection() {
    use morpholog_test_support::{claim_instance, dec, subj};
    let full = vec![
        claim_instance("Live", &[subj("a1"), subj("i1"), dec(0)]),
        claim_instance("Live", &[subj("a2"), subj("i2"), dec(5)]),
        claim_instance("Mark", &[subj("a1")]),
        claim_instance("Mark", &[subj("a2")]),
    ];
    let (shown, projected) = stage_over(
        "key_out_of_a_raising_call",
        vec![subj("o"), subj("i1")],
        full,
    );
    assert!(shown.starts_with("error:"), "{shown}");
    assert_eq!(projected.claims_for("Mark").count(), 1);
}

/// Two allocations of the item, each live, sum past the limit: the sum
/// counts both rows, over the full state and the projection alike. A
/// third item's allocation and its live claim are not loaded.
#[test]
fn a_join_inside_a_sum_counts_every_row_it_keeps() {
    use morpholog_test_support::{claim_instance, dec, subj};
    let full = |live_a2: bool| {
        let mut claims = vec![
            claim_instance("Alloc", &[subj("a1"), subj("i1"), dec(6)]),
            claim_instance("Alloc", &[subj("a2"), subj("i1"), dec(6)]),
            claim_instance("Alloc", &[subj("a3"), subj("i2"), dec(6)]),
            claim_instance("Live", &[subj("a1")]),
            claim_instance("Live", &[subj("a3")]),
        ];
        if live_a2 {
            claims.push(claim_instance("Live", &[subj("a2")]));
        }
        claims
    };
    let (shown, projected) = stage_over("join_in_sum", vec![subj("o"), subj("i1")], full(true));
    assert!(shown.starts_with("rejected:"), "{shown}");
    assert_eq!(projected.claims_for("Alloc").count(), 2);
    assert_eq!(projected.claims_for("Live").count(), 2);
    let (shown, _) = stage_over("join_in_sum", vec![subj("o"), subj("i1")], full(false));
    assert!(shown.starts_with("staged:"), "{shown}");
}

/// The order's lines through two definitions: only its own line and
/// status load, and the decision is the full state's.
#[test]
fn a_join_through_definitions_reads_only_the_rows_it_reaches() {
    use morpholog_test_support::{claim_instance, dec, subj};
    let full = vec![
        claim_instance("Alloc", &[subj("a1"), subj("l1"), subj("i1"), dec(6)]),
        claim_instance("Alloc", &[subj("a2"), subj("l2"), subj("i2"), dec(6)]),
        claim_instance("Line", &[subj("l1"), subj("o1")]),
        claim_instance("Line", &[subj("l2"), subj("o2")]),
        claim_instance("Status", &[subj("o1"), subj("open")]),
        claim_instance("Status", &[subj("o2"), subj("open")]),
    ];
    let (shown, projected) = stage_over(
        "join_through_definitions",
        vec![subj("o"), subj("i1")],
        full,
    );
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Line").count(), 1);
    assert_eq!(projected.claims_for("Status").count(), 1);
}

/// A shipment of another order is unsent; only this order's shipments
/// load, and this order's one unsent shipment refuses alike.
#[test]
fn a_join_inside_a_negated_existential_decides_alike() {
    use morpholog_test_support::{claim_instance, subj};
    let full = |sent: &[&str]| {
        let mut claims = vec![
            claim_instance("Ship", &[subj("s1"), subj("o1")]),
            claim_instance("Ship", &[subj("s2"), subj("o1")]),
            claim_instance("Ship", &[subj("s3"), subj("o2")]),
        ];
        claims.extend(sent.iter().map(|s| claim_instance("Sent", &[subj(s)])));
        claims
    };
    let args = || vec![subj("o"), subj("o1")];
    let (shown, projected) = stage_over("join_in_negated_exists", args(), full(&["s1", "s2"]));
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Ship").count(), 2);
    assert_eq!(projected.claims_for("Sent").count(), 2);
    let (shown, _) = stage_over("join_in_negated_exists", args(), full(&["s1"]));
    assert!(shown.starts_with("rejected:"), "{shown}");
    let (shown, _) = stage_over("join_in_negated_exists", args(), vec![]);
    assert!(shown.starts_with("staged:"), "no shipments: {shown}");
}

/// A repeated name matches only rows whose two fields agree; the key is
/// every first field, a superset, and the sum is the full state's.
#[test]
fn a_repeated_name_decides_alike() {
    use morpholog_test_support::{claim_instance, dec, subj};
    let full = vec![
        claim_instance("Pair", &[subj("k1"), subj("a"), subj("a")]),
        claim_instance("Pair", &[subj("k1"), subj("b"), subj("c")]),
        claim_instance("Val", &[subj("a"), dec(4)]),
        claim_instance("Val", &[subj("b"), dec(20)]),
        claim_instance("Val", &[subj("c"), dec(20)]),
        claim_instance("Val", &[subj("d"), dec(1)]),
    ];
    let (shown, projected) = stage_over("repeated_variable", vec![subj("o"), subj("k1")], full);
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Val").count(), 2);
}

/// A collection argument that is not a collection makes the membership
/// test raise once a row reaches it. A load that narrowed `P` by `Q`,
/// which holds nothing, would never reach the test and would stage.
#[test]
fn a_membership_test_between_patterns_keeps_its_error() {
    use morpholog_test_support::{claim_instance, subj};
    let full = vec![claim_instance("P", &[subj("a")])];
    let (shown, projected) = stage_over(
        "member_between_patterns",
        vec![subj("o"), subj("a"), subj("active")],
        full,
    );
    assert!(shown.contains("In expects a collection"), "{shown}");
    assert_eq!(projected.claims_for("P").count(), 1);
}

/// A live claim of another item divides by zero: a row that reaches the
/// division before its allocation is matched raises on the full state,
/// and the read stays whole so it raises on the projection too.
#[test]
fn a_raising_conjunct_between_patterns_keeps_its_error() {
    use morpholog_test_support::{claim_instance, dec, subj};
    let full = vec![
        claim_instance("Live", &[subj("a0"), dec(0)]),
        claim_instance("Live", &[subj("a1"), dec(5)]),
        claim_instance("Alloc", &[subj("a1"), subj("i1")]),
    ];
    let (shown, projected) = stage_over(
        "raising_between_patterns",
        vec![subj("o"), subj("i1")],
        full,
    );
    assert!(shown.starts_with("error:"), "{shown}");
    assert_eq!(projected.claims_for("Live").count(), 2);
}

/// After its parent, a raising conjunct sees only rows that join it: the
/// other item's zero never reaches the division, on either load; this
/// item's zero raises on both.
#[test]
fn a_raising_conjunct_after_the_parent_errors_alike() {
    use morpholog_test_support::{claim_instance, dec, subj};
    let full = |q: i64| {
        vec![
            claim_instance("Alloc", &[subj("a1"), subj("i1")]),
            claim_instance("Alloc", &[subj("a2"), subj("i2")]),
            claim_instance("Live", &[subj("a1"), dec(q)]),
            claim_instance("Live", &[subj("a2"), dec(0)]),
        ]
    };
    let (shown, projected) =
        stage_over("raising_after_parent", vec![subj("o"), subj("i1")], full(5));
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Live").count(), 1);
    let (shown, _) = stage_over("raising_after_parent", vec![subj("o"), subj("i1")], full(0));
    assert!(shown.starts_with("error:"), "{shown}");
}

/// In an atomic batch, a key found inside a proposition through a
/// predicate an earlier act admits goes, as a bind's does.
#[test]
fn a_proposition_key_through_an_earlier_admission_is_dropped() {
    use crate::propose::LoadFilter;
    use std::collections::BTreeSet;
    let program = hostile_program("join_in_sum");
    let t = &program.transformations[0];
    let transition = morpholog_core::Transition {
        transformation_name: t.name.clone(),
        args: vec![
            morpholog_test_support::subj("o"),
            morpholog_test_support::subj("i1"),
        ],
        actor: morpholog_test_support::test_actor(),
        decided_at: None,
    };
    let mut scope = compute_load_scope(&program, t, &transition, Reads::BODY);
    assert!(matches!(
        scope.filters[&"Live".into()],
        LoadFilter::Keyed(_)
    ));
    scope.after_admissions_of(&BTreeSet::from(["Alloc".into()]));
    assert_eq!(scope.filters[&"Live".into()], LoadFilter::Whole);
}

/// A walk up the tree from a bound part, in a batch: an earlier act that
/// admits a step of the tree, or the item the walk starts from, makes the
/// tree whole, since the snapshot holds neither; one that admits
/// anything else leaves the walk keyed.
#[test]
fn a_walk_up_the_tree_reads_whole_after_an_act_that_admits_what_it_follows() {
    use crate::propose::LoadFilter;
    use morpholog_core::Key;
    use std::collections::BTreeSet;
    let program = hostile_program("recursive_condition_from_a_bind");
    let t = &program.transformations[0];
    let transition = morpholog_core::Transition {
        transformation_name: t.name.clone(),
        args: vec![
            morpholog_test_support::subj("i1"),
            morpholog_test_support::subj("a"),
        ],
        actor: morpholog_test_support::test_actor(),
        decided_at: None,
    };
    let scope = || compute_load_scope(&program, t, &transition, Reads::BODY);
    let untouched = scope();
    assert!(matches!(
        &untouched.filters[&"Parent".into()],
        LoadFilter::Keyed(patterns) if matches!(&patterns[0][0].1, Key::Reached { .. })
    ));
    for (admitted, whole) in [("Parent", true), ("Item", true), ("Out", false)] {
        let mut after = scope();
        after.after_admissions_of(&BTreeSet::from([admitted.into()]));
        assert_eq!(
            after.filters[&"Parent".into()] == LoadFilter::Whole,
            whole,
            "after an act admitting {admitted}"
        );
    }
}

/// A mixed execution loads what its interpreted invariants read, whole,
/// and nothing for the invariants the database checks or for the admits:
/// the table decides membership there.
#[test]
fn a_mixed_execution_loads_only_what_its_interpreted_invariants_read() {
    let program = morpholog_surface::parse_program(
        "program mixed\n\
         predicate Amount(id: Subject, v: Decimal)\n\
         predicate Big(id: Subject, v: Decimal)\n\
         predicate Seen(id: Subject)\n\
         invariant compiled_one: forall a in Amount(id, v): v <= 10\n\
         invariant interpreted_one: forall b in Big(id, v): v + 1 <= v\n\
         transformation both(id, amount, big):\n\
         \x20   require Seen(id)\n\
         \x20   admit Amount(id, amount)\n\
         \x20   admit Big(id, big)\n",
    )
    .expect("parses");
    let t = &program.transformations[0];
    let transition = morpholog_core::Transition {
        transformation_name: t.name.clone(),
        args: vec![
            morpholog_test_support::subj("a"),
            morpholog_test_support::dec(1),
            morpholog_test_support::dec(1),
        ],
        actor: morpholog_test_support::test_actor(),
        decided_at: None,
    };
    let scope = compute_load_scope(&program, t, &transition, Reads::BodyAnd(&[1]));
    let mut predicates: Vec<String> = scope.predicates().iter().map(ToString::to_string).collect();
    predicates.sort();
    assert_eq!(
        predicates,
        ["Big", "Seen"],
        "the body's read and the interpreted invariant's, not the compiled one's: {scope:?}"
    );
    assert_eq!(
        scope.filters.get(&"Big".into()),
        Some(&crate::propose::LoadFilter::Whole)
    );
}

/// The link names one item, the collection another: the loop reads the
/// collection's, and a load keyed by the link's would miss it.
#[test]
fn a_loop_binding_shadowing_a_bind_field_reads_the_elements() {
    use morpholog_test_support::{claim_instance, coll, subj};
    let full = vec![
        claim_instance("Link", &[subj("t"), subj("linked")]),
        claim_instance("Stock", &[subj("i1")]),
    ];
    let (shown, projected) = stage_over(
        "loop_binding_shadows_bind_field",
        vec![subj("t"), coll(vec![subj("i1")])],
        full,
    );
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Stock").count(), 1);
}

/// The outer loop names one item, the inner loop's computed collection
/// another: the read is of the inner one, which a key from the outer
/// loop would miss.
#[test]
fn a_nested_loop_reusing_the_name_reads_its_own_collection() {
    use morpholog_test_support::{claim_instance, coll, subj};
    let full = vec![
        claim_instance("Items", &[subj("t"), coll(vec![subj("i2")])]),
        claim_instance("Stock", &[subj("i2")]),
    ];
    let (shown, projected) = stage_over(
        "nested_loop_rebinds_the_name",
        vec![subj("t"), coll(vec![subj("i1")])],
        full,
    );
    assert!(shown.starts_with("staged:"), "{shown}");
    assert_eq!(projected.claims_for("Stock").count(), 1);
}

/// A scope with every kind of key: what the plan says it binds is what
/// the loader binds.
#[test]
fn the_parameter_count_is_the_loader_s_bind_count() {
    use crate::propose::{LoadFilter, load_sql};
    use morpholog_core::Key;
    use morpholog_test_support::{dec, subj};
    let mut scope = LoadScope::default();
    scope.filters.insert("W".into(), LoadFilter::Whole);
    scope.filters.insert(
        "K".into(),
        LoadFilter::Keyed(vec![
            vec![(0, Key::Value(subj("a"))), (1, Key::Value(dec(1)))],
            vec![(
                0,
                Key::Field {
                    predicate: "P".into(),
                    position: 1,
                    of: vec![
                        (0, Key::Value(subj("b"))),
                        (
                            1,
                            Key::Field {
                                predicate: "Q".into(),
                                position: 0,
                                of: vec![(0, Key::OneOf(vec![subj("c"), subj("d"), subj("e")]))],
                            },
                        ),
                    ],
                },
            )],
            vec![(0, Key::OneOf(vec![subj("f"), subj("g")]))],
            vec![(
                0,
                Key::Reached {
                    seed: Box::new(Key::Reached {
                        seed: Box::new(Key::OneOf(vec![subj("h"), subj("i")])),
                        link: morpholog_core::Link {
                            predicate: "R".into(),
                            from: 1,
                            to: 0,
                        },
                    }),
                    link: morpholog_core::Link {
                        predicate: "K".into(),
                        from: 0,
                        to: 1,
                    },
                },
            )],
        ]),
    );
    let (_, binds) = load_sql(&scope).unwrap();
    assert_eq!(scope.parameters(), binds.len());
    assert_eq!(binds.len(), 2 + 1 + 3 + 2 + 2);
}

/// At the limit nothing changes; one over, the largest element key goes,
/// the first of equals, its pattern keeping its other coordinate; a
/// pattern left with none reads whole.
#[test]
fn the_budget_widens_the_largest_element_key_first_and_only_past_the_limit() {
    use crate::propose::{LoadFilter, PG_BIND_LIMIT};
    use morpholog_core::Key;
    use morpholog_test_support::subj;
    let elements = |n: usize| Key::OneOf((0..n).map(|i| subj(&format!("e{i}"))).collect());
    let big = PG_BIND_LIMIT - 3;
    let at_limit = || {
        let mut scope = LoadScope::default();
        scope.filters.insert(
            "A".into(),
            LoadFilter::Keyed(vec![vec![(0, Key::Value(subj("a"))), (1, elements(2))]]),
        );
        scope.filters.insert(
            "B".into(),
            LoadFilter::Keyed(vec![vec![(0, elements(big))]]),
        );
        scope
    };
    let mut scope = at_limit();
    assert_eq!(scope.parameters(), PG_BIND_LIMIT);
    scope.within_parameter_budget();
    assert_eq!(scope, at_limit(), "at the limit nothing is widened");

    let mut scope = at_limit();
    scope.filters.insert(
        "C".into(),
        LoadFilter::Keyed(vec![vec![(0, Key::Value(subj("c")))]]),
    );
    assert_eq!(scope.parameters(), PG_BIND_LIMIT + 1);
    scope.within_parameter_budget();
    assert_eq!(
        scope.filters[&"B".into()],
        LoadFilter::Whole,
        "the largest element key goes, and its pattern had nothing else"
    );
    assert_eq!(
        scope.filters[&"A".into()],
        LoadFilter::Keyed(vec![vec![(0, Key::Value(subj("a"))), (1, elements(2))]]),
        "the small key stays"
    );
    assert!(scope.parameters() <= PG_BIND_LIMIT);

    // Equals: the first in predicate order goes, and the pattern keeps
    // its value coordinate.
    let mut scope = LoadScope::default();
    for name in ["X", "Y"] {
        scope.filters.insert(
            name.into(),
            LoadFilter::Keyed(vec![vec![
                (0, Key::Value(subj("k"))),
                (1, elements(big / 2 + 2)),
            ]]),
        );
    }
    assert!(scope.parameters() > PG_BIND_LIMIT);
    scope.within_parameter_budget();
    assert_eq!(
        scope.filters[&"X".into()],
        LoadFilter::Keyed(vec![vec![(0, Key::Value(subj("k")))]])
    );
    assert_eq!(
        scope.filters[&"Y".into()],
        LoadFilter::Keyed(vec![vec![
            (0, Key::Value(subj("k"))),
            (1, elements(big / 2 + 2))
        ]])
    );
}

/// Seventy loops over seventy collections of a thousand elements bind
/// seventy thousand parameters before the budget. After it the load fits
/// one statement, admits every row the unwidened plan admitted, and the
/// act decides the same over the projection as over the whole state,
/// including the refusal an omitted row would hide.
#[test]
fn a_load_past_the_limit_widens_conservatively_and_decides_alike() {
    use crate::propose::{LoadFilter, PG_BIND_LIMIT};
    use morpholog_core::{Key, ReadPlan};
    use morpholog_test_support::{claim_instance, coll, subj};
    let n = 70;
    let mut source = String::from("program wide\n");
    for k in 0..n {
        source.push_str(&format!("predicate P{k}(o: Subject)\n"));
    }
    source.push_str("predicate Out(t: Subject)\n");
    let params: Vec<String> = (0..n).map(|k| format!("c{k}")).collect();
    source.push_str(&format!(
        "transformation check(t, {}):\n",
        params.join(", ")
    ));
    for k in 0..n {
        source.push_str(&format!("    for o in c{k}:\n        require P{k}(o)\n"));
    }
    source.push_str("    admit Out(t)\n");
    let program = morpholog_surface::parse_program(&source).expect("parses");
    let t = &program.transformations[0];
    let prepared = morpholog_test_support::prepare(&program);

    // Each collection names a thousand items; the state holds a row for
    // each of them under its predicate, except one row under P69 for the
    // last element, which the gate then refuses on. One more row, under
    // a predicate the budget will read whole, names an item no
    // collection holds: the widened load must carry it and the act must
    // not notice it.
    let elements: Vec<morpholog_core::EvalValue> =
        (0..1000).map(|i| subj(&format!("i{i}"))).collect();
    let stranger = claim_instance("P0", &[subj("stranger")]);
    let mut full = vec![stranger.clone()];
    for k in 0..n {
        for (i, e) in elements.iter().enumerate() {
            if k == n - 1 && i == 999 {
                continue;
            }
            full.push(claim_instance(&format!("P{k}"), std::slice::from_ref(e)));
        }
    }
    let full = State::from_claims(full);
    let mut args = vec![subj("t")];
    args.extend((0..n).map(|_| coll(elements.clone())));
    let transition = morpholog_core::Transition {
        transformation_name: t.name.clone(),
        args,
        actor: morpholog_test_support::test_actor(),
        decided_at: None,
    };

    // The plan before the budget: every read keyed by its elements.
    let plan = ReadPlan::of(t, &program.definitions);
    let mut unwidened = LoadScope::default();
    for (predicate, filter) in &plan.reads {
        let patterns = filter.resolve(t, &transition).expect("every read is keyed");
        unwidened
            .filters
            .insert(predicate.clone(), LoadFilter::Keyed(patterns));
    }
    assert_eq!(unwidened.parameters(), n * 1000);

    let scope = compute_load_scope(&program, t, &transition, Reads::BODY);
    assert!(
        scope.parameters() <= PG_BIND_LIMIT,
        "{}",
        scope.parameters()
    );
    let whole: Vec<String> = scope
        .filters
        .iter()
        .filter(|(_, f)| **f == LoadFilter::Whole)
        .map(|(p, _)| p.to_string())
        .collect();
    assert_eq!(
        whole,
        ["P0", "P1", "P10", "P11", "P12"],
        "the first five of equals in name order, whole"
    );
    assert!(matches!(
        &scope.filters[&"P5".into()],
        LoadFilter::Keyed(patterns) if matches!(&patterns[0][0].1, Key::OneOf(v) if v.len() == 1000)
    ));

    for claim in full.claims().iter() {
        if unwidened.admits(claim, &full) {
            assert!(scope.admits(claim, &full), "widening dropped {claim:?}");
        }
    }
    assert!(
        !unwidened.admits(&stranger, &full) && scope.admits(&stranger, &full),
        "the widened read carries a row the keyed read did not"
    );
    let projected = project(&full, &scope);
    let on_full = prepared
        .stage_delta(&transition, &full, &mut same_subjects())
        .map(|staged| staged.expect("declared"));
    let on_projected = prepared
        .stage_delta(&transition, &projected, &mut same_subjects())
        .map(|staged| staged.expect("declared"));
    let shown = staged_observable(&on_full);
    assert!(shown.starts_with("rejected:"), "{shown}");
    assert_eq!(shown, staged_observable(&on_projected));
}
