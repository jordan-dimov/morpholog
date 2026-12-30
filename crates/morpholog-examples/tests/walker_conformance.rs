//! The walker-conformance corpus: constructs in adversarial contexts,
//! run through every tree-walking pass at once.
//!
//! It guards against a pass that handles a construct at top level but
//! misses it nested (`pre` inside a comparison operand, a sum target bound
//! through a defined call). Most walkers write their own descent, so a fix
//! in one does not reach the others. Every fragment runs the same checks:
//! parse, validate, format round-trip, lints/controls/coverage run
//! deterministically, footprints are transitive, parameter kinds are total.
//! Targeted tests cover the cases where the nesting is the point.
//!
//! The rule: a new construct, or a new walker, adds a fragment or an
//! assertion here first.

use morpholog_core::{
    CoverageTracker, EvalValue, Outcome, PredicateName, PreparedProgram, Program, State, Stmt,
    controls, format::format_program, grid_costs, lints, predicates_referenced_by_prop,
    related_parameters, transformation_param_kinds,
};
use morpholog_surface::parse_program;

/// A sum whose target binds inside a defined call that itself calls a
/// second definition: seed resolution and footprints must descend two
/// call frames.
const SUM_THROUGH_DEFINED_CHAIN: &str = "\
program sum_through_defined_chain
predicate Parcel(p: Subject, qty: Decimal[t])
predicate Capacity(cap: Decimal[t])
define inner_parcel(p, q):
    Parcel(p, q)
define outer_parcel(p, q):
    inner_parcel(p, q)
invariant book_within_capacity:
    Capacity(cap) implies sum(q | outer_parcel(_, q)) <= cap
transformation declare(cap):
    admit Capacity(cap)
transformation load(p, qty):
    require Capacity(_)
    admit Parcel(p, qty)
";

/// Claims read only from inside an extremum's target, one through a call
/// and one by a sum whose empty total carries a unit.
const EXTREMUM_TARGET_READS: &str = "\
program extremum_target_reads
predicate Leg(p: Subject, qty: Decimal[t], grade: Subject)
predicate Factor(grade: Subject, factor: Decimal)
predicate Topping(p: Subject, extra: Decimal[t])
predicate Capacity(cap: Decimal[t])
define factor_of(g) = (value Factor(g, _))
invariant largest_leg_within_capacity:
    Capacity(cap) implies max(q * factor_of(g) + sum(x | Topping(p, x)) | Leg(p, q, g)) <= cap
transformation declare(p, qty, grade, factor, cap):
    require not Capacity(_)
    admit Leg(p, qty, grade)
    admit Factor(grade, factor)
    admit Capacity(cap)
transformation top_up(p, extra):
    admit Topping(p, extra)
";

/// `pre(...)` wrapping a defined call, once in a consequent and once in an
/// antecedent. The walkers must see through both the wrapper and the call;
/// the two positions affect coverage differently on purpose.
const PRE_AROUND_DEFINED: &str = "\
program pre_around_defined
predicate Sealed(box: Subject)
predicate Opened(box: Subject)
predicate Logged(box: Subject)
define was_sealed(b):
    Sealed(b)
invariant opening_needs_a_prior_seal:
    Opened(b) implies pre(was_sealed(b))
invariant a_prior_seal_is_logged:
    pre(was_sealed(b)) implies Logged(b)
transformation seal(box):
    admit Sealed(box)
    admit Logged(box)
transformation open(box):
    require Sealed(box)
    retract Sealed(box)
    admit Opened(box)
";

/// A chained comparison inside a `forall` body and inside a defined
/// body: the desugared conjunction must compose in both contexts.
const CHAIN_IN_FORALL_AND_DEFINED: &str = "\
program chain_in_forall_and_defined
predicate Reading(r: Subject, level: Decimal)
predicate Sensor(s: Subject)
define in_band(r, level):
    Reading(r, level) and 0 <= level <= 100
invariant every_reading_in_band:
    forall r in Reading(r, level): 0 <= level <= 100
invariant banded_readings_exist_lawfully:
    Reading(r, level) implies in_band(r, level)
transformation record(r, level):
    admit Reading(r, level)
transformation install(s):
    admit Sensor(s)
";

/// Named-field claim patterns in every position that takes them. They
/// become positional IR at parse time; the round-trip check pins the
/// formatter's named output.
const NAMED_PATTERNS: &str = "\
program named_patterns
predicate Line(id: Subject, invoice: Subject, rate: Decimal, volume: Decimal, net: Decimal)
invariant nets_positive:
    Line(invoice: inv, net: n, ..) implies 0 <= n
invariant some_line:
    Line(..) implies Line(..)
transformation add(id, inv, r, v, n):
    require not Line(id: id, ..)
    admit Line(id: id, invoice: inv, rate: r, volume: v, net: n)
transformation drop(inv):
    retract Line(invoice: inv, ..)
";

/// A chained date comparison, where the free parameter's kind comes only
/// from `on_or_before`. (The same chain spelled with `<=` is refused.)
const DATE_CHAIN: &str = "\
program date_chain
predicate Window(w: Subject, opens_on: Date, closes_on: Date)
invariant windows_are_ordered:
    Window(w, opens_on, closes_on) implies opens_on on_or_before closes_on
transformation open_window(w, opens_on, closes_on):
    admit Window(w, opens_on, closes_on)
transformation probe(w, asked_on):
    bind Window(w, opens_on, closes_on)
    require opens_on on_or_before asked_on on_or_before closes_on
    admit Window(w, asked_on, closes_on)
";

/// `xor` with claim branches as an `implies` consequent, a construct the
/// property generators never emit.
const XOR_IN_IMPLIES: &str = "\
program xor_in_implies
predicate Case(c: Subject)
predicate Accepted(c: Subject)
predicate Declined(c: Subject)
predicate Decided(c: Subject)
invariant a_decided_case_went_exactly_one_way:
    Decided(c) implies (Accepted(c) xor Declined(c))
transformation open_case(c):
    admit Case(c)
transformation accept(c):
    require Case(c)
    admit Accepted(c)
    admit Decided(c)
transformation decline(c):
    require Case(c)
    admit Declined(c)
    admit Decided(c)
";

/// A quantity-literal chain inside a wider `and`: the chain's typed
/// literals and the flat-conjunction splice, composed.
const QTY_CHAIN_IN_AND: &str = "\
program qty_chain_in_and
predicate Tank(t: Subject, level: Decimal[L], cap: Decimal[L])
predicate Commissioned(t: Subject)
invariant levels_stay_in_band:
    Tank(t, level, cap) implies (Commissioned(t) and 0 L <= level <= cap)
transformation commission(t, cap):
    admit Commissioned(t)
    admit Tank(t, 0 L, cap)
";

/// A `value` lookup whose default is a sum, inside a comparison
/// operand: nested value expressions through the lookup's fallback.
const VALUEOF_SUM_DEFAULT: &str = "\
program valueof_sum_default
predicate Override(cap: Decimal)
predicate Entry(e: Subject, amount: Decimal)
invariant total_within_cap:
    Entry(_, _) implies sum(a | Entry(_, a)) <= (value Override(_) default sum(a | Entry(_, a)))
transformation set_override(cap):
    admit Override(cap)
transformation post(e, amount):
    admit Entry(e, amount)
";

/// A `for` body whose `require` is a defined call: the statement
/// walkers must descend the loop AND expand the call.
const FOR_WITH_DEFINED_REQUIRE: &str = "\
program for_with_defined_require
predicate Approved(item: Subject)
predicate Shipped(item: Subject)
define is_approved(i):
    Approved(i)
transformation approve(item):
    admit Approved(item)
transformation ship_all(items):
    for item in items:
        require is_approved(item)
        admit Shipped(item)
";

/// An invariant whose antecedent is a defined call over a predicate no
/// transformation admits: the unsupplied-antecedent lint fires only if
/// the lint walker descends into the definition body.
const RETRACT_IN_NESTED_FOR: &str = "\
program retract_in_nested_for
predicate Held(item: Subject)
predicate Batch(batch: Subject)
transformation hold(item):
    admit Held(item)
transformation release_all(batches, items):
    for batch in batches:
        require Batch(batch)
        for item in items:
            retract Held(item)
";

/// Loops over a parameter that declares its rows, by place with a gap and
/// by name, one inside the other: every walker must bind each place's
/// name, and the round-trip must keep the declaration.
const FOR_OVER_ROWS: &str = "\
program for_over_rows
predicate Cost(day: Date, item: Subject, amount: Decimal[GBP])
predicate Known(item: Subject)
define is_known(i):
    Known(i)
transformation know(item):
    admit Known(item)
transformation record(costs: Collection(day: Date, item: Subject, amount: Decimal[GBP]), limit):
    for (_, i, _) in costs:
        require known: is_known(i)
        for (amount: a, item: i, ..) in costs:
            require within: a <= limit
    for (d, i, a) in costs:
        retract Cost(d, i, _)
        admit Cost(d, i, a)
";

/// An `if` whose condition calls a definition, with a gate, a mint, a
/// nested loop and a retraction inside its branches: every walker must
/// descend into both branches and the condition.
const IF_ACROSS_BRANCHES: &str = "\
program if_across_branches
predicate Held(item: Subject)
predicate Ticket(ticket: Subject, item: Subject)
predicate Batch(batch: Subject)
predicate Released(item: Subject)
define is_held(i):
    Held(i)
transformation hold(item):
    admit Held(item)
transformation release(item, batches):
    if is_held(item):
        require Batch(_)
        retract Held(item)
        for batch in batches:
            admit Ticket(new Subject(), item)
    else:
        admit Released(item)
";

/// A `for` over a claim pattern keyed by a parameter, with a gate that
/// calls a definition, a mint, a nested `if` and a retraction in its
/// body, and a named-field pattern with a rest: every walker must read
/// the pattern as a keyed `bind` and descend the body.
const FOR_OVER_A_PATTERN: &str = "\
program for_over_a_pattern
predicate Line(line: Subject, order: Subject, quantity: Decimal)
predicate Allocation(allocation: Subject, line: Subject, item: Subject)
predicate Held(item: Subject)
predicate Ticket(ticket: Subject, line: Subject)
predicate Closed(order: Subject)
define is_held(i):
    Held(i)
transformation hold(item):
    admit Held(item)
transformation close(order):
    for Line(line, order, quantity):
        for Allocation(line: line, item: item, ..):
            require is_held(item)
            retract Allocation(_, line, item)
        if quantity > 0:
            admit Ticket(new Subject(), line)
    admit Closed(order)
";

/// A figure called from a gate, a rule, a derived value and another
/// figure's body, with a condition's call inside its sum: every walker
/// must follow the value call into the body as it follows a condition's.
const FIGURE_ACROSS_POSITIONS: &str = "\
program figure_across_positions
predicate Stock(item: Subject, quantity: Decimal)
predicate Allocation(allocation: Subject, item: Subject, quantity: Decimal)
predicate Counted(allocation: Subject)
predicate Allocated(item: Subject, quantity: Decimal)
define counted(a):
    Counted(a)
define allocated(item) = (sum(q | Allocation(a, item, q) and counted(a)))
define headroom(item, on_hand) = (on_hand - allocated(item))
invariant fits:
    Stock(item, on_hand) implies allocated(item) <= on_hand
transformation receive(item, quantity):
    admit Stock(item, quantity)
transformation count(allocation):
    admit Counted(allocation)
transformation allocate(allocation, item, quantity):
    bind Stock(item, on_hand)
    require fits: quantity <= headroom(item, on_hand)
    admit Allocation(allocation, item, quantity)
derived Allocated(item):
    over Stock(item: item, ..)
    value quantity = allocated(item)
";

/// A condition that calls itself, reached from a gate and a rule through
/// a plain condition, from an antecedent directly and from a derived
/// domain: every walker must enter its body once, keep its footprint and
/// come back out.
const RECURSIVE_DEFINITION: &str = "\
program recursive_definition
predicate Parent(part: Subject, parent: Subject)
predicate Line(line: Subject, part: Subject)
predicate Filled(line: Subject, part: Subject)
predicate Lineage(part: Subject, ancestor: Subject, links: Decimal)
define descends_from(part, ancestor):
    Parent(part, ancestor) or (Parent(part, between) and descends_from(between, ancestor))
define fits(item_part, line_part):
    item_part = line_part or descends_from(item_part, line_part)
invariant fills_fit:
    Filled(line, part) and Line(line, line_part) implies fits(part, line_part)
invariant no_part_descends_from_itself:
    descends_from(part, ancestor) implies part != ancestor
transformation link(part, parent):
    admit Parent(part, parent)
transformation fill(line, part):
    bind Line(line, line_part)
    require fits: fits(part, line_part)
    admit Filled(line, part)
derived Lineage(part, ancestor):
    over descends_from(part, ancestor)
    value links = 1
";

/// A rule ranging over a grid built from a claim's bounds, with a
/// definition called inside the grid's body and a sum over it: every
/// walker must take the grid as `in`'s source and descend the body.
const GRID_IN_A_RULE: &str = "\
program grid_in_a_rule
predicate Day(day: Date, starts_at: Timestamp, ends_at: Timestamp)
predicate Published(day: Date)
predicate Price(day: Date, hour: Timestamp, price: Decimal)
define priced(d, h):
    Price(d, h, _)
invariant a_published_day_is_priced:
    Published(day)
    implies Day(day, starts_at, ends_at)
    and ends_at - starts_at no_longer_than duration(PT25H)
    and (forall h in periods(starts_at, ends_at, duration(PT1H)): priced(day, h))
transformation declare(day, starts_at, ends_at):
    admit Day(day, starts_at, ends_at)
transformation price(day, hour, price):
    admit Price(day, hour, price)
transformation publish(day):
    admit Published(day)
";

/// A grid whose points reach a sum through a definition under `not`,
/// and a `max` inside a conditional: the cost walk must follow the call
/// and take both children. A sum over two grids at once ranges over
/// their product.
const GRID_WITH_NESTED_FIGURES: &str = "\
program grid_with_nested_figures
predicate Day(day: Date, starts_at: Timestamp, ends_at: Timestamp)
predicate Load(day: Date, hour: Timestamp, mw: Decimal)
predicate Cap(mw: Decimal)
define load_at(d, h) = (sum(m | Load(d, h, m)))
invariant within_cap:
    Day(day, starts_at, ends_at) and Cap(cap)
    implies ends_at - starts_at no_longer_than duration(PT25H)
    and (forall h in periods(starts_at, ends_at, duration(PT1H)): not (load_at(day, h) > cap) and if(Load(day, h, _), max(m | Load(day, h, m)), 0) <= cap)
transformation declare(day, starts_at, ends_at):
    admit Day(day, starts_at, ends_at)
transformation load(day, hour, mw):
    admit Load(day, hour, mw)
transformation cap(mw):
    admit Cap(mw)
transformation spread(day, starts_at, ends_at):
    require ends_at - starts_at no_longer_than duration(PT2H)
    let hours = periods(starts_at, ends_at, duration(PT1H))
    let quarters = periods(starts_at, ends_at, duration(PT15M))
    require sum(load_at(day, h) + load_at(day, q) | h in hours and q in quarters) <= 100
    admit Day(day, starts_at, ends_at)
";

/// A digest in a rule and in a gate, with a literal, case variables and
/// a figure among its arguments: every walker must descend a variadic
/// call and read its result as a subject.
const DIGEST_IN_RULE_AND_GATE: &str = "\
program digest_in_rule_and_gate
predicate Sealed(lot: Subject, bidder: Subject, commitment: Subject)
predicate Bid(lot: Subject, bidder: Subject, amount: Decimal, salt: Subject)
define doubled(a) = (a * 2)
invariant a_revealed_bid_hashes_to_its_commitment:
    Bid(lot, bidder, amount, salt) and Sealed(lot, bidder, commitment)
    implies digest(#sealed_bid_v1, lot, bidder, doubled(amount), salt) = commitment
transformation reveal(lot, amount, salt):
    bind sealed: Sealed(lot, actor, commitment)
    require matches: digest(#sealed_bid_v1, lot, actor, doubled(amount), salt) = commitment
    admit Bid(lot, actor, amount, salt)
";

/// Rows given whole to `digest_set`, nested in `digest`, beside a loop
/// over the same rows: every walker must accept the rows as an argument
/// and read the call as a subject.
const DIGEST_SET_OVER_ROWS: &str = "\
program digest_set_over_rows
predicate Delivery(org: Subject, delivery: Subject)
predicate Window(delivery: Subject, starts: Timestamp, ends: Timestamp)
transformation declare(org, delivery, windows: Collection(starts: Timestamp, ends: Timestamp)):
    require content: delivery = digest(#delivery_v1, org, digest_set(windows))
    admit Delivery(org, delivery)
    for (s, e) in windows:
        admit Window(delivery, s, e)
";

const UNSUPPLIED_THROUGH_DEFINED: &str = "\
program unsupplied_through_defined
predicate Ghost(g: Subject)
predicate Real(r: Subject)
define haunted(g):
    Ghost(g)
invariant haunting_is_real:
    haunted(g) implies Real(g)
transformation materialise(r):
    admit Real(r)
";

/// A define body opening with `let` lines. They are substituted at parse
/// time, so every walker must see the same body as the hand-expanded form.
const LET_SUGARED_DEFINE: &str = "\
program let_sugared_define
predicate Line(l: Subject, rate: Decimal, volume: Decimal, net: Decimal)
define rounded_net(rate, volume, net):
    let raw = ((rate * volume) / 100)
    let shifted = ((raw) + 0.005)
    net = ((shifted) - ((shifted) % 0.01))
invariant net_is_the_rounded_recompute:
    Line(_, rate, volume, net) implies rounded_net(rate, volume, net)
transformation post(l, rate, volume, net):
    admit Line(l, rate, volume, net)
";

/// `round` nested in arithmetic inside a let-sugared invariant, plus a
/// literal-quantum boundary, as the billing example uses it.
const ROUND_IN_LET_SUGARED_BODY: &str = "\
program round_in_let_sugared_body
predicate Line(l: Subject, rate: Decimal, volume: Decimal, net: Decimal)
invariant net_is_the_rounded_recompute:
    let raw = ((rate * volume) / 100)
    Line(_, rate, volume, net) implies net = round(raw, 0.01)
transformation post(l, rate, volume, net):
    admit Line(l, rate, volume, net)
";

/// A programme-level `const` used in an invariant, a define, and a
/// transformation. It is inlined at parse time, so every walker must see
/// the same bodies as the hand-inlined form.
const CONST_ACROSS_BODY_SORTS: &str = "\
program const_across_body_sorts
const penny = (0.01)
predicate Line(l: Subject, net: Decimal)
define rounded(net):
    net = round(net, penny)
invariant nets_are_rounded:
    Line(_, net) implies rounded(net)
transformation post(l, net):
    require penny <= net
    admit Line(l, net)
";

/// A `span(P3M)` literal and a date subtraction in a let-sugared invariant,
/// reached through a defined call, as the covenant example uses them.
const SPAN_IN_DATE_ARITHMETIC: &str = "\
program span_in_date_arithmetic
predicate Period(p: Subject, ends_on: Date)
predicate Notice(p: Subject, as_of: Date, days_late: Decimal)
define lateness_exact(as_of, ends_on, days_late):
    days_late = as_of - (ends_on + span(P45D))
invariant lateness_is_the_records_own_count:
    Notice(p, as_of, days_late) and Period(p, ends_on) implies lateness_exact(as_of, ends_on, days_late)
invariant notices_come_after_the_deadline:
    let deadline = (ends_on + span(P45D))
    Notice(p, as_of, _) and Period(p, ends_on) implies deadline before as_of
transformation notice(p, as_of, days_late):
    require Period(p, ends_on) and (ends_on + span(P45D)) before as_of
    admit Notice(p, as_of, days_late)
";

/// `if(...)` in a let-sugared invariant, with a defined call in the
/// condition and a `sum` in a branch, as the scoped-charges example uses
/// it. Each child reads a predicate the others do not, so a walker that
/// skips one fails the targeted footprint test below.
const COND_ACROSS_CHILDREN: &str = "\
program cond_across_children
predicate OnlyWhen(w: Subject)
predicate OnlyThen(t: Subject, amount: Decimal[kWh])
predicate OnlyOtherwise(o: Subject, fallback: Decimal[kWh])
predicate Out(x: Subject, v: Decimal[kWh])
define armed(w):
    OnlyWhen(w)
invariant picked_is_lawful:
    let fallback_total = (sum(f | OnlyOtherwise(_, f)))
    Out(x, v) implies v = if(armed(x), sum(a | OnlyThen(_, a)), fallback_total)
transformation record(x, v):
    admit Out(x, v)
";

/// `period_index` in a let-sugared invariant, reached through a defined
/// call. Each argument reads a predicate the others do not, so a walker
/// that skips one fails the targeted footprint test.
const PERIOD_INDEX_ACROSS_CONTEXTS: &str = "\
program period_index_across_contexts
predicate AnchorDate(d: Date)
predicate AnnualMode(m: Subject)
predicate ObservationDate(r: Subject, d: Date)
predicate Run(r: Subject, starts_on: Date, ends_on: Date, year: Decimal)
predicate Waived(r: Subject)
define same_year(a, b):
    period_index(@2000-04-01, span(P1Y), a) = period_index(@2000-04-01, span(P1Y), b)
invariant runs_stay_inside_one_year:
    Run(_, starts_on, ends_on, _) implies same_year(starts_on, ends_on)
invariant recorded_year_is_the_records_own:
    let anchored = (period_index(value AnchorDate(_), if(AnnualMode(#on), span(P1Y), span(P1M)), value ObservationDate(r, _)))
    Run(r, starts_on, _, year) implies year = if(Waived(r), 0 - 1, anchored)
transformation open_run(r, starts_on, ends_on, year):
    admit Run(r, starts_on, ends_on, year)
transformation waive(r):
    admit Waived(r)
";

/// `period_start_of` with each argument reading a predicate the others do
/// not, its date compared inside a let-sugared consequent. A walker that
/// skips an argument fails the targeted footprint test.
const PERIOD_START_OF_ACROSS_CONTEXTS: &str = "\
program period_start_of_across_contexts
predicate AnchorDate(d: Date)
predicate AnnualMode(m: Subject)
predicate RecordedIndex(r: Subject, i: Decimal)
predicate Sheet(r: Subject, starts_on: Date)
invariant sheets_start_on_their_periods_boundary:
    let boundary = (period_start_of(value AnchorDate(_), if(AnnualMode(#on), span(P1Y), span(P1M)), value RecordedIndex(r, _)))
    Sheet(r, starts_on) implies starts_on = boundary
transformation record_sheet(r, starts_on, i):
    admit RecordedIndex(r, i)
    admit Sheet(r, starts_on)
";

/// A sum whose target multiplies a quantity by a `value` lookup whose
/// predicate appears nowhere else, inside a let-sugared consequent. A walker
/// that treats the target as a leaf loses that predicate from the
/// footprint; a seed pass that stops at arithmetic loses the unit.
const EXPRESSION_TARGET_SUM: &str = "\
program expression_target_sum
predicate Holding(h: Subject, qty: Decimal[t])
predicate Haircut(factor: Decimal)
predicate Limit(cap: Decimal[t])
invariant weighted_book_within_limit:
    let weighted = (sum(qty * (value Haircut(_)) | Holding(_, qty)))
    Limit(cap) implies weighted <= cap
transformation set_haircut(factor):
    admit Haircut(factor)
transformation set_limit(cap):
    require Haircut(_)
    admit Limit(cap)
transformation hold(h, qty):
    require Limit(_)
    admit Holding(h, qty)
";

/// A derived claim whose domain binds more than its head carries, with a
/// named `value` lookup extracting a non-first field inside a sum's
/// arithmetic. Several lookup rules must hold at once, two constructs deep.
const PROJECTED_DERIVED_NAMED_HOLE: &str = "\
program projected_derived_named_hole
predicate Reading(meter: Subject, read_on: Date, figure: Decimal)
predicate Tariff(period_end: Date, meter: Subject, rate: Decimal)
predicate MeterBill(meter: Subject, billed: Decimal)
derived MeterBill(meter):
    over Reading(meter, read_on, figure)
    value billed = sum(f * (value Tariff(meter: meter, rate: _, ..)) | Reading(meter, _, f))
transformation record(meter, read_on, figure):
    admit Reading(meter, read_on, figure)
transformation set_tariff(period_end, meter, rate):
    admit Tariff(period_end, meter, rate)
";

/// The decision time in every position a body offers: a defined-call
/// argument, a `let` with arithmetic, a quantifier body, an admitted
/// field, an intent payload, and inside a `for`.
const DECIDED_AT_ACROSS_BODY_POSITIONS: &str = "\
program decided_at_across_body_positions
predicate Lot(lot: Subject, closes: Timestamp)
predicate Bid(lot: Subject, at: Timestamp)
predicate Late(lot: Subject, at: Timestamp)
intent BidPlaced(lot: Subject, at: Timestamp)
define open_at(lot, moment):
    Lot(lot, closes) and moment strictly_before closes
transformation list(lot, closes):
    admit Lot(lot, closes)
transformation bid(lot):
    require open_at(lot, decided_at)
    let grace = (decided_at + duration(PT1H))
    require not (exists l: (Lot(l, c) and grace strictly_before c))
    admit Bid(lot, decided_at)
    emit BidPlaced(lot, decided_at)
transformation sweep(lots):
    for lot in lots:
        bind Lot(lot, closes)
        require closes at_or_before decided_at
        admit Late(lot, decided_at)
";

/// A Bool literal in every position a literal takes: a claim pattern in a
/// rule and through a definition, a comparison, a conditional's branches,
/// a `value` default and an `admit`.
const BOOL_LITERAL_ACROSS_POSITIONS: &str = "\
program bool_literal_across_positions
predicate Flag(order: Subject, on: Bool)
predicate Hold(order: Subject, held: Bool)
predicate Done(order: Subject)
define flagged(order):
    Flag(order, true)
invariant done_needs_a_flag:
    Done(o) implies flagged(o)
invariant a_held_order_is_not_done:
    Hold(o, true) implies not Done(o)
transformation set(order, on):
    let held = if(on = true, false, true)
    admit Flag(order, on)
    admit Hold(order, held)
transformation complete(order, allow):
    require allowed: allow = true
    require not_held: value Hold(order: order, held: _) default false = false
    admit Hold(order, false)
    admit Flag(order, allow)
    admit Done(order)
";

fn corpus() -> Vec<(&'static str, &'static str)> {
    vec![
        ("sum_through_defined_chain", SUM_THROUGH_DEFINED_CHAIN),
        ("extremum_target_reads", EXTREMUM_TARGET_READS),
        ("pre_around_defined", PRE_AROUND_DEFINED),
        ("chain_in_forall_and_defined", CHAIN_IN_FORALL_AND_DEFINED),
        ("named_patterns", NAMED_PATTERNS),
        ("date_chain", DATE_CHAIN),
        ("xor_in_implies", XOR_IN_IMPLIES),
        ("qty_chain_in_and", QTY_CHAIN_IN_AND),
        ("valueof_sum_default", VALUEOF_SUM_DEFAULT),
        ("for_with_defined_require", FOR_WITH_DEFINED_REQUIRE),
        ("retract_in_nested_for", RETRACT_IN_NESTED_FOR),
        ("if_across_branches", IF_ACROSS_BRANCHES),
        ("for_over_rows", FOR_OVER_ROWS),
        ("for_over_a_pattern", FOR_OVER_A_PATTERN),
        ("figure_across_positions", FIGURE_ACROSS_POSITIONS),
        ("recursive_definition", RECURSIVE_DEFINITION),
        ("grid_in_a_rule", GRID_IN_A_RULE),
        ("grid_with_nested_figures", GRID_WITH_NESTED_FIGURES),
        ("digest_in_rule_and_gate", DIGEST_IN_RULE_AND_GATE),
        ("digest_set_over_rows", DIGEST_SET_OVER_ROWS),
        ("unsupplied_through_defined", UNSUPPLIED_THROUGH_DEFINED),
        ("let_sugared_define", LET_SUGARED_DEFINE),
        ("round_in_let_sugared_body", ROUND_IN_LET_SUGARED_BODY),
        ("const_across_body_sorts", CONST_ACROSS_BODY_SORTS),
        ("span_in_date_arithmetic", SPAN_IN_DATE_ARITHMETIC),
        ("cond_across_children", COND_ACROSS_CHILDREN),
        ("period_index_across_contexts", PERIOD_INDEX_ACROSS_CONTEXTS),
        (
            "period_start_of_across_contexts",
            PERIOD_START_OF_ACROSS_CONTEXTS,
        ),
        ("expression_target_sum", EXPRESSION_TARGET_SUM),
        ("projected_derived_named_hole", PROJECTED_DERIVED_NAMED_HOLE),
        (
            "decided_at_across_body_positions",
            DECIDED_AT_ACROSS_BODY_POSITIONS,
        ),
        (
            "bool_literal_across_positions",
            BOOL_LITERAL_ACROSS_POSITIONS,
        ),
    ]
}

/// The extractor's three slots each carry a predicate the others do
/// not; a per-slot walker omission fails here, where the generic
/// sweep's non-empty check would still pass.
#[test]
fn the_period_index_footprint_carries_all_three_slots() {
    let program = parsed("period_index_across_contexts", PERIOD_INDEX_ACROSS_CONTEXTS);
    let invariant = program
        .invariants
        .iter()
        .find(|i| i.name.as_str() == "recorded_year_is_the_records_own")
        .expect("the fragment's invariant");
    let mut refs = std::collections::BTreeSet::new();
    morpholog_core::predicates_referenced_by_prop(&invariant.body, &program.definitions, &mut refs);
    for expected in ["AnchorDate", "AnnualMode", "ObservationDate"] {
        assert!(
            refs.iter().any(|p| p.as_str() == expected),
            "`{expected}` must be in the footprint (slot-specific); got {refs:?}"
        );
    }
}

/// The boundary form's three slots each carry a predicate the others
/// do not; a per-slot walker omission fails here, where the generic
/// sweep's non-empty check would still pass.
#[test]
fn the_period_start_of_footprint_carries_all_three_slots() {
    let program = parsed(
        "period_start_of_across_contexts",
        PERIOD_START_OF_ACROSS_CONTEXTS,
    );
    let invariant = program
        .invariants
        .iter()
        .find(|i| i.name.as_str() == "sheets_start_on_their_periods_boundary")
        .expect("the fragment's invariant");
    let mut refs = std::collections::BTreeSet::new();
    morpholog_core::predicates_referenced_by_prop(&invariant.body, &program.definitions, &mut refs);
    for expected in ["AnchorDate", "AnnualMode", "RecordedIndex"] {
        assert!(
            refs.iter().any(|p| p.as_str() == expected),
            "`{expected}` must be in the footprint (slot-specific); got {refs:?}"
        );
    }
}

/// The conditional's three children each read a predicate the others do
/// not; a walker that skips one fails here, where the generic sweep's
/// non-empty check would still pass.
#[test]
fn the_conditional_footprint_carries_all_three_children() {
    let program = parsed("cond_across_children", COND_ACROSS_CHILDREN);
    let invariant = program
        .invariants
        .iter()
        .find(|i| i.name.as_str() == "picked_is_lawful")
        .expect("the fragment's invariant");
    let mut refs = std::collections::BTreeSet::new();
    morpholog_core::predicates_referenced_by_prop(&invariant.body, &program.definitions, &mut refs);
    for expected in ["OnlyWhen", "OnlyThen", "OnlyOtherwise"] {
        assert!(
            refs.iter().any(|p| p.as_str() == expected),
            "`{expected}` must be in the footprint (child-specific); got {refs:?}"
        );
    }
}

/// A sum nested in a conditional branch still receives its typed seed
/// from `lower_sum_seeds` - the lowering descends both branches.
#[test]
fn a_sum_inside_a_branch_receives_its_seed() {
    use morpholog_core::{Prop, SumSeed, ValueExpr};
    let program = parsed("cond_across_children", COND_ACROSS_CHILDREN);
    let invariant = program
        .invariants
        .iter()
        .find(|i| i.name.as_str() == "picked_is_lawful")
        .expect("the fragment's invariant");
    // Walk to the `then` branch by the fragment's known shape
    // (Implies { Out(..), v = if(..) }).
    let Prop::Implies { right, .. } = &invariant.body else {
        panic!("fragment shape: implies; got {:?}", invariant.body);
    };
    let Prop::Eq(_, rhs) = right.as_ref() else {
        panic!("fragment shape: v = if(..); got {right:?}");
    };
    let ValueExpr::Cond { then, .. } = rhs.as_ref() else {
        panic!("fragment shape: a conditional; got {rhs:?}");
    };
    let ValueExpr::Sum { seed, .. } = then.as_ref() else {
        panic!("the then branch is a sum; got {then:?}");
    };
    // Decimal is the unlowered default; the kWh seed appears only if
    // lowering reached the branch.
    assert_eq!(*seed, SumSeed::Quantity("kWh".into()));
}

/// The cost walk reaches the sum through the call under `not` and the
/// `max` in the conditional's branch, and multiplies two grids one sum
/// ranges over.
#[test]
fn the_grid_cost_reaches_every_nested_figure() {
    let program = parsed("grid_with_nested_figures", GRID_WITH_NESTED_FIGURES);
    assert_eq!(
        grid_costs(&program),
        [
            (
                "transformation `spread`, statement 4".to_string(),
                "up to 3 x 9 points x 2 sums over Load".to_string()
            ),
            (
                "invariant `within_cap`".to_string(),
                "up to 26 points x 1 sum and 1 max over Load".to_string()
            )
        ]
    );
}

/// A sum in an extremum's target runs once for each point the body takes.
#[test]
fn the_grid_cost_of_an_extremums_target_is_multiplied_by_its_points() {
    let program = parsed(
        "peak_hour",
        "program peak_hour
predicate Load(at: Timestamp, load: Decimal)
predicate Peak(day: Subject, load: Decimal)
transformation peak(day, starts_at, ends_at):
    require ends_at - starts_at no_longer_than duration(PT2H)
    let hours = periods(starts_at, ends_at, duration(PT1H))
    let worst = max(sum(m | Load(h, m)) | h in hours)
    admit Peak(day, worst)
",
    );
    let costs = grid_costs(&program);
    assert_eq!(costs.len(), 1, "{costs:?}");
    assert!(costs[0].1.contains("1 sum over Load"), "{costs:?}");
}

fn parsed(name: &str, source: &str) -> Program {
    let program =
        parse_program(source).unwrap_or_else(|e| panic!("corpus `{name}` must parse: {e:?}"));
    program
        .validate()
        .unwrap_or_else(|e| panic!("corpus `{name}` must validate: {e:?}"));
    program
}

#[test]
fn every_fragment_survives_every_walker_deterministically() {
    let mut named_gates = 0;
    for (name, source) in corpus() {
        let program = parsed(name, source);

        // Format round-trip: the formatter's walk and the parser's
        // lowering passes agree on the whole tree, nesting included.
        let reparsed = parse_program(&format_program(&program))
            .unwrap_or_else(|e| panic!("corpus `{name}` must re-parse its rendering: {e:?}"));
        assert_eq!(program, reparsed, "`{name}`: format round-trip drifted");

        // The analysis-grade walkers run, and run the same way twice.
        let prepared = PreparedProgram::new(program.clone())
            .unwrap_or_else(|e| panic!("corpus `{name}` must compile: {e:?}"));
        assert_eq!(lints(&prepared), lints(&prepared), "`{name}`: lints drift");
        assert_eq!(
            grid_costs(&program),
            grid_costs(&program),
            "`{name}`: grid costs drift"
        );
        assert_eq!(
            controls(&prepared),
            controls(&prepared),
            "`{name}`: controls drift"
        );
        // CoverageReport is a pinned envelope without PartialEq; its
        // serialization is the comparable form.
        assert_eq!(
            serde_json::to_value(
                CoverageTracker::new(&morpholog_test_support::validated(&program)).into_report()
            )
            .unwrap(),
            serde_json::to_value(
                CoverageTracker::new(&morpholog_test_support::validated(&program)).into_report()
            )
            .unwrap(),
            "`{name}`: coverage shapes drift"
        );

        // Footprints are transitive: every invariant reaches at least
        // one predicate, however deeply the reference is nested.
        for inv in &program.invariants {
            let mut footprint = std::collections::BTreeSet::new();
            predicates_referenced_by_prop(&inv.body, &program.definitions, &mut footprint);
            assert!(
                !footprint.is_empty(),
                "`{name}`: invariant `{}` has an empty footprint - a walker \
                 stopped short of a nested reference",
                inv.name
            );
        }

        // Every named gate's related parameters resolve, and are the
        // act's own parameters in their order, however deeply the gate
        // nests in `for`, `if` and the bindings before it.
        for t in &program.transformations {
            let mut gates = Vec::new();
            for stmt in &t.body {
                morpholog_core::fold::walk_stmt(stmt, &mut |node| {
                    if let morpholog_core::fold::Node::Stmt(
                        Stmt::Require { name: Some(n), .. } | Stmt::BindOne { name: Some(n), .. },
                    ) = node
                    {
                        gates.push(n.as_str().to_string());
                    }
                });
            }
            for gate in gates {
                named_gates += 1;
                let related = related_parameters(t, &gate).unwrap_or_else(|| {
                    panic!("`{name}`: `{}`'s gate `{gate}` has no entry", t.name)
                });
                let positions: Vec<usize> = related
                    .iter()
                    .map(|p| {
                        t.parameters
                            .iter()
                            .position(|q| q.as_str() == p)
                            .unwrap_or_else(|| panic!("`{name}`: `{p}` is no parameter"))
                    })
                    .collect();
                assert!(
                    positions.windows(2).all(|w| w[0] < w[1]),
                    "`{name}`: `{gate}` names parameters out of order: {related:?}"
                );
            }
        }

        // Parameter-kind inference is total over the corpus.
        let validated = program.validated().expect("validated above");
        for t in &program.transformations {
            transformation_param_kinds(&validated, &t.name).unwrap_or_else(|e| {
                panic!("`{name}`: param kinds for `{}` must resolve: {e:?}", t.name)
            });
        }
    }
    assert!(named_gates > 0, "anti-vacuity: the corpus names no gate");
}

#[test]
fn nested_references_reach_the_footprint() {
    // The transitivity bites: predicates reachable ONLY through
    // defined calls (and through `pre`) are in the footprint.
    let program = parsed("sum_through_defined_chain", SUM_THROUGH_DEFINED_CHAIN);
    let inv = &program.invariants[0];
    let mut footprint = std::collections::BTreeSet::new();
    predicates_referenced_by_prop(&inv.body, &program.definitions, &mut footprint);
    assert!(
        footprint.contains(&PredicateName::from("Parcel")),
        "the sum's predicate is two defined calls deep: {footprint:?}"
    );

    let program = parsed("pre_around_defined", PRE_AROUND_DEFINED);
    let inv = &program.invariants[0];
    let mut footprint = std::collections::BTreeSet::new();
    predicates_referenced_by_prop(&inv.body, &program.definitions, &mut footprint);
    assert!(
        footprint.contains(&PredicateName::from("Sealed")),
        "the predicate behind pre(defined_call) is in the footprint: {footprint:?}"
    );
}

#[test]
fn the_sum_seed_resolves_through_the_defined_chain() {
    use morpholog_core::{Prop, SumSeed, ValueExpr};
    let program = parsed("sum_through_defined_chain", SUM_THROUGH_DEFINED_CHAIN);
    let Prop::Implies { right, .. } = &program.invariants[0].body else {
        panic!("implication expected");
    };
    let Prop::Compare { left, .. } = right.as_ref() else {
        panic!("comparison expected");
    };
    let ValueExpr::Sum { seed, .. } = left.as_ref() else {
        panic!("sum expected");
    };
    assert_eq!(
        *seed,
        SumSeed::Quantity("t".into()),
        "the summed variable's kind is two call frames away"
    );
}

#[test]
fn the_expression_target_keeps_its_lookup_in_the_footprint() {
    // `Haircut` is read ONLY inside the sum's target expression; a
    // footprint walker that treats the target as a leaf would let
    // scoped loading omit its claims.
    let program = parsed("expression_target_sum", EXPRESSION_TARGET_SUM);
    let inv = &program.invariants[0];
    let mut footprint = std::collections::BTreeSet::new();
    predicates_referenced_by_prop(&inv.body, &program.definitions, &mut footprint);
    assert!(
        footprint.contains(&PredicateName::from("Haircut")),
        "the lookup inside the target is in the footprint: {footprint:?}"
    );
}

#[test]
fn an_extremums_target_is_read_and_its_empty_sum_keeps_its_unit() {
    let program = parsed("extremum_target_reads", EXTREMUM_TARGET_READS);
    let mut footprint = std::collections::BTreeSet::new();
    predicates_referenced_by_prop(
        &program.invariants[0].body,
        &program.definitions,
        &mut footprint,
    );
    for predicate in ["Leg", "Factor", "Topping"] {
        assert!(
            footprint.contains(&PredicateName::from(predicate)),
            "{predicate}: {footprint:?}"
        );
    }
    let ex = morpholog_test_support::Example::new(&program);
    let tonnes = |n: i64| EvalValue::Quantity {
        amount: n.into(),
        unit: "t".into(),
    };
    let subj = morpholog_test_support::subj;
    let declared = ex.must_accept(
        &program.transformations[0],
        vec![
            subj("leg"),
            tonnes(3),
            subj("wet"),
            morpholog_test_support::dec(2),
            tonnes(7),
        ],
        State::default(),
    );
    let top_up = |n| {
        ex.propose(
            &program.transformations[1],
            vec![subj("leg"), tonnes(n)],
            &declared,
        )
    };
    assert!(matches!(top_up(1), Ok(Outcome::Accepted { .. })));
    assert!(matches!(top_up(2), Ok(Outcome::Rejected { .. })));
}

#[test]
fn the_expression_target_seed_resolves_through_the_arithmetic() {
    // `qty * (value Haircut(_))`: the left side is `Decimal[t]` and the
    // right unknown, yet the result is still tonnes, so the empty sum is
    // `0 t`, not a bare decimal.
    use morpholog_core::{Prop, SumSeed, ValueExpr};
    let program = parsed("expression_target_sum", EXPRESSION_TARGET_SUM);
    let Prop::Implies { right, .. } = &program.invariants[0].body else {
        panic!("implication expected");
    };
    let Prop::Compare { left, .. } = right.as_ref() else {
        panic!("comparison expected");
    };
    let ValueExpr::Sum { seed, .. } = left.as_ref() else {
        panic!("sum expected");
    };
    assert_eq!(
        *seed,
        SumSeed::Quantity("t".into()),
        "the seed resolves through the arithmetic target"
    );
}

#[test]
fn the_chained_comparison_desugars_identically_in_both_contexts() {
    // The chain inside the forall body and the chain inside the
    // defined body lower to the same flat conjunction shape.
    use morpholog_core::Prop;
    let program = parsed("chain_in_forall_and_defined", CHAIN_IN_FORALL_AND_DEFINED);
    let Prop::Forall { body, .. } = &program.invariants[0].body else {
        panic!("forall expected");
    };
    let Prop::And(in_forall) = body.as_ref() else {
        panic!("the chain desugars to a flat And inside the forall: {body:?}");
    };
    let Some(Prop::And(in_defined)) = program.definitions[0].body.as_prop() else {
        panic!(
            "the chain composes flat inside the defined body's conjunction: {:?}",
            program.definitions[0].body
        );
    };
    assert_eq!(in_forall.len(), 2);
    // The defined body is `Reading(...) and <chain>` - one claim plus
    // the chain's two links, spliced flat.
    assert_eq!(in_defined.len(), 3);
}

#[test]
fn the_pre_detector_sees_through_the_wrapping() {
    // Coverage replay evaluates only antecedents, so needs_pre_state looks
    // only there: `pre(defined_call(...))` in an antecedent must set it.
    // `invariants_using_pre` scans whole bodies and sees both positions.
    // The xor fragment has no `pre` at all.
    let program = parsed("pre_around_defined", PRE_AROUND_DEFINED);
    assert!(CoverageTracker::new(&morpholog_test_support::validated(&program)).needs_pre_state());
    assert_eq!(
        morpholog_core::invariants_using_pre(&program),
        vec![
            "opening_needs_a_prior_seal".to_string(),
            "a_prior_seal_is_logged".to_string(),
        ]
    );
    let no_pre = parsed("xor_in_implies", XOR_IN_IMPLIES);
    assert!(!CoverageTracker::new(&morpholog_test_support::validated(&no_pre)).needs_pre_state());
}

#[test]
fn the_statement_read_footprint_descends_the_loop_and_the_call() {
    // The predicate consulted by `require is_approved(item)` inside the
    // `for` body is read through both a statement nesting AND a defined
    // call - scoped loading that misses it evaluates against claims
    // that were never loaded.
    let program = parsed("for_with_defined_require", FOR_WITH_DEFINED_REQUIRE);
    let ship_all = program
        .transformations
        .iter()
        .find(|t| t.name.as_str() == "ship_all")
        .unwrap();
    let mut read = std::collections::BTreeSet::new();
    for stmt in &ship_all.body {
        morpholog_core::predicates_read_by_stmt(stmt, &program.definitions, &mut read);
    }
    assert!(
        read.contains(&PredicateName::from("Approved")),
        "the read footprint stops short of the nested require: {read:?}"
    );
}

#[test]
fn a_for_over_a_pattern_is_read_keyed_and_what_it_binds_keys_the_body() {
    // The pattern is keyed by the parameter, and the fields it binds key
    // the nested pattern, the defined call inside it and the retraction:
    // nothing in the act reads a predicate whole.
    use morpholog_core::{ReadFilter, ReadPlan};
    let program = parsed("for_over_a_pattern", FOR_OVER_A_PATTERN);
    let close = program.transformation("close").unwrap();
    assert!(
        ReadPlan::whole_reads(close, &program.definitions).is_empty(),
        "every read in the act is keyed"
    );
    let plan = ReadPlan::of(close, &program.definitions);
    for predicate in ["Line", "Allocation", "Held"] {
        assert!(
            matches!(plan.reads[&predicate.into()], ReadFilter::Keyed(_)),
            "{predicate} is read keyed: {plan:?}"
        );
    }
}

#[test]
fn parameter_kinds_resolve_exactly_through_the_chain() {
    // Not merely Ok: the flow into a quantity-kinded claim position
    // must surface the unit. An inference that answered Subject for
    // everything would still "resolve".
    use morpholog_core::ParamKind;
    let program = parsed("qty_chain_in_and", QTY_CHAIN_IN_AND);
    let validated = program.validated().expect("validated in parsed()");
    let kinds = transformation_param_kinds(&validated, &"commission".into()).unwrap();
    let rendered: Vec<(String, ParamKind)> =
        kinds.into_iter().map(|(v, k)| (v.to_string(), k)).collect();
    assert_eq!(
        rendered,
        vec![
            (
                "t".to_string(),
                ParamKind::Concrete(morpholog_core::PredicateArgKind::Subject)
            ),
            (
                "cap".to_string(),
                ParamKind::Concrete(morpholog_core::PredicateArgKind::Quantity("L".into()))
            ),
        ]
    );
}

#[test]
fn the_implication_shape_is_recognised_through_the_xor_consequent() {
    // With nothing observed, an implication-shaped invariant reports
    // never-fired; only a walker that failed to see the implication
    // through its xor consequent would classify it always-on.
    use morpholog_core::CoverageVerdict;
    let program = parsed("xor_in_implies", XOR_IN_IMPLIES);
    let report = CoverageTracker::new(&morpholog_test_support::validated(&program)).into_report();
    let inv = report
        .invariants
        .iter()
        .find(|i| i.invariant == "a_decided_case_went_exactly_one_way")
        .unwrap();
    assert!(
        matches!(inv.verdict, CoverageVerdict::NeverFired),
        "implication through xor mis-classified: {:?}",
        inv.verdict
    );
}

#[test]
fn the_unsupplied_antecedent_lint_descends_the_definition() {
    // The antecedent's dependence on the never-admitted predicate is
    // visible only inside the definition body: an empty lint report
    // here means the lint walker stopped at the call.
    use morpholog_core::Lint;
    let program = parsed("unsupplied_through_defined", UNSUPPLIED_THROUGH_DEFINED);
    let prepared = PreparedProgram::new(program).unwrap();
    let findings = lints(&prepared);
    assert!(
        findings.iter().any(|l| matches!(
            l,
            Lint::UnsuppliedAntecedent { invariant, missing }
                if invariant == "haunting_is_real"
                    && missing.contains(&"Ghost".to_string())
        )),
        "the lint never descended into the definition: {findings:?}"
    );
}

/// The write-set walker reaches a retraction two `for` bodies deep, and
/// a gate inside a `for` is not an admission gate: the two properties
/// the shared-writer lint stands on.
#[test]
fn write_set_reaches_a_nested_retraction_and_a_nested_gate_is_not_admission() {
    let program = parsed("retract_in_nested_for", RETRACT_IN_NESTED_FOR);
    let release_all = program
        .transformations
        .iter()
        .find(|t| t.name.as_str() == "release_all")
        .unwrap();
    let written = morpholog_core::predicates_written_by(release_all);
    assert!(
        written.contains(&PredicateName::from("Held")),
        "the write set stops short of the nested retraction: {written:?}"
    );
    assert!(
        !written.contains(&PredicateName::from("Batch")),
        "a required predicate is read, never written: {written:?}"
    );
    assert!(
        !morpholog_core::has_admission_gate(release_all),
        "a require inside a for is an iteration condition, not an admission gate"
    );
}

/// A split name is found wherever a proposition can stand, and once: the
/// walk descends every construct, and a loop's or a pattern's own name is
/// bound for what follows it.
#[test]
fn the_split_name_lint_reaches_every_place_a_proposition_stands() {
    use morpholog_core::Lint;
    const SPLIT: &str = "(not A(x) implies not B(x))";
    let found = |rest: &str| -> usize {
        let source = format!(
            "program places\npredicate A(k: Subject)\npredicate B(k: Subject)\n\
             predicate Q(k: Subject, q: Decimal)\npredicate Out(k: Subject, q: Decimal)\n\
             transformation put(k, q: Decimal):\n    admit A(k)\n    admit B(k)\n    admit Q(k, q)\n{rest}\n"
        );
        let program = parsed("places", &source);
        let prepared = PreparedProgram::new(program).unwrap();
        lints(&prepared)
            .iter()
            .filter(|l| matches!(l, Lint::NameNotShared { name, .. } if name == "x"))
            .count()
    };
    for place in [
        "invariant r: Q(k, _) implies {}",
        "invariant r: {} implies Q(_, _)",
        "invariant r: not {}",
        "invariant r: Q(_, _) xor {}",
        "invariant r: Q(k, _) implies pre({})",
        "invariant r: Q(k, _) implies (exists q: Q(k, q) and {})",
        "invariant r: forall k in Q(k, _): {}",
        "invariant r: Q(k, _) implies sum(q | Q(k, q) and {}) <= 5",
        "invariant r: Q(k, _) implies max(q | Q(k, q) and {}) <= 5",
        "invariant r: Q(k, _) implies max(q + if({}, 1, 2) | Q(k, q)) <= 5",
        "invariant r: Q(k, q) implies if({}, q, 1) <= abs(5)",
        "invariant r: Q(k, q) implies q <= 5 + abs(sum(p | Q(k, p) and {}))",
        "define d(k): Q(k, _) and {}",
        "define f(k) = (if({}, value Q(k, _) default 1, 2))",
        "derived Out(k):\n    over Q(k, _) and {}\n    value q = 1",
        "derived Out(k):\n    over Q(k, _)\n    value q = if({}, 1, 2)",
        "transformation t(k):\n    require {}\n    admit A(k)",
        "transformation t(k):\n    let n = if({}, 1, 2)\n    admit Q(k, n)",
        "transformation t(k):\n    if {}:\n        admit A(k)",
        "transformation t(k):\n    if A(k):\n        require {}\n        admit B(k)",
        "transformation t(ks: Collection):\n    for k in ks:\n        require {}\n        admit A(k)",
        "transformation t(p):\n    for Q(k, _):\n        require {}\n        admit B(p)",
    ] {
        assert_eq!(found(&place.replace("{}", SPLIT)), 1, "{place}");
        assert_eq!(
            found(&place.replace("{}", "(B(x) implies A(x))")),
            0,
            "{place}, tied"
        );
    }
    for binds_first in [
        "transformation t(x):\n    require {}\n    admit A(x)",
        "transformation t(p):\n    bind B(x)\n    require {}\n    admit A(p)",
        "transformation t(p):\n    let x = new Subject()\n    require {}\n    admit A(x)",
        "transformation t(xs: Collection):\n    for x in xs:\n        require {}\n        admit A(x)",
        "transformation t(p):\n    for Q(x, _):\n        require {}\n        admit B(p)",
        "derived Out(x):\n    over Q(x, _)\n    value q = if({}, 1, 2)",
        "define d(x): Q(x, _) and {}",
        "invariant r: Q(x, _) implies {}",
        "invariant r: forall x in Q(x, _): {}",
    ] {
        assert_eq!(found(&binds_first.replace("{}", SPLIT)), 0, "{binds_first}");
    }
}
