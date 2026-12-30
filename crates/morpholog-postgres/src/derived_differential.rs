//! Proves a live derived view computes the kernel's rows. For every
//! programme whose derived claims the renderer can all express, the view
//! is applied to a database holding a generated state, and its rows are
//! held to `enumerate_derived` over the same state: the same key tuples,
//! the same values, no error named; and where the kernel's enumeration
//! errors, a row names the class of failure. Built states reach what
//! generation seldom does: a key matched by several domain rows, an
//! empty domain, an empty sum, a sum over a value of another kind, a sum
//! past the decimal range. A governed history, reached through accepted
//! proposals, is compared after every commit, which is also the freshness
//! the cache cannot give. `DATABASE_URL`-gated.

use morpholog_core::{
    ClaimInstance, EvalValue, PredicateArgKind, Program, State, Transition, ValidatedProgram,
};
use morpholog_test_support::differential::sample_state;
use morpholog_test_support::{claim_instance, coll, dec, subj, test_actor, ts};
use sqlx::{PgPool, Row};

use crate::attestation::Proposal;
use crate::compiled_differential::test_pool;
use crate::history_reference::Dice;
use crate::load_differential::seed;
use crate::program::PgProgram;
use crate::propose::propose_against_pg;
use crate::sql_views::tests::render_all_it_can;
use crate::sql_views::{RenderedViews, render_views};

pub(crate) const SCHEMA: &str = "live_views";

/// The spike's three shapes and an act that admits and one that retracts.
const SPIKE: &str = "program spike_shapes
predicate Part(part: Subject)
predicate StockItem(item: Subject, part: Subject, quantity: Decimal)
predicate SalesLine(line: Subject, order: Subject, part: Subject, quantity: Decimal)
predicate OrderStatus(order: Subject, status: Subject)
predicate ShipmentShipped(shipment: Subject, shipped_at: Timestamp)
predicate SalesAllocation(allocation: Subject, line: Subject, shipment: Subject, item: Subject, quantity: Decimal)
predicate BuildAllocation(allocation: Subject, item: Subject, quantity: Decimal)
predicate TransferAllocation(allocation: Subject, order: Subject, item: Subject, quantity: Decimal)
predicate TransferOrderOpen(order: Subject)
predicate LineAllocated(line: Subject, quantity: Decimal)
predicate PartSalesAllocated(part: Subject, quantity: Decimal)
predicate Allocated(item: Subject, quantity: Decimal)
define order_open(order):
    OrderStatus(order, s) and s in (#pending, #on_hold, #in_progress, #shipped)
define line_counts(line, shipment):
    SalesLine(line, order, _, _) and order_open(order) and not ShipmentShipped(shipment, _)
define counted_allocation(allocation, item, quantity):
    (SalesAllocation(allocation, l, sh, item, quantity) and line_counts(l, sh)) or BuildAllocation(allocation, item, quantity) or (TransferAllocation(allocation, o, item, quantity) and TransferOrderOpen(o))
derived Allocated(item):
    over StockItem(item: item, ..)
    value quantity = sum(q | counted_allocation(a, item, q))
derived LineAllocated(line):
    over SalesLine(line: line, ..)
    value quantity = sum(q | SalesAllocation(_, line, _, _, q))
derived PartSalesAllocated(part):
    over Part(part: part)
    value quantity = sum(q | SalesAllocation(_, l, sh, i, q) and StockItem(i, part, _) and line_counts(l, sh))
transformation allocate(allocation, line, shipment, item, quantity):
    admit SalesAllocation(allocation, line, shipment, item, quantity)
transformation deallocate(allocation):
    retract SalesAllocation(allocation: allocation, ..)
transformation ship(shipment):
    admit ShipmentShipped(shipment, decided_at)
transformation build_allocate(allocation, item, quantity):
    admit BuildAllocation(allocation, item, quantity)
";

/// Edge shapes: a key the domain matches several times, two values, a
/// value computed by arithmetic over two sums.
const EDGES: &str = "program edge_shapes
predicate Entry(account: Subject, side: Subject, amount: Decimal)
predicate Balance(account: Subject, debits: Decimal, net: Decimal)
derived Balance(account):
    over Entry(account: account, ..)
    value debits = sum(a | Entry(account, #debit, a))
    value net = sum(a | Entry(account, #debit, a)) - sum(a | Entry(account, #credit, a))
transformation post(account, side, amount):
    admit Entry(account, side, amount)
";

/// An `or` that only tests names already found, in each place a live view
/// reads as a test: written in the `over` line, inside a call after the
/// claims, with sums in a branch, with a name of one branch's own, before
/// another condition, under `not` and `exists`, and under both inside a
/// sum. A key can hold through two branches, and every comparison can
/// raise.
const TESTS: &str = "program or_tests
predicate Entry(order: Subject, size: Decimal)
predicate Fill(order: Subject, fill: Subject, qty: Decimal)
predicate Exit(order: Subject, exit: Subject, qty: Decimal)
predicate Cancel(order: Subject)
predicate Review(order: Subject, by: Subject)
predicate Senior(by: Subject)
predicate Open(order: Subject, size: Decimal)
predicate Written(order: Subject)
predicate Reviewed(order: Subject)
predicate Clear(order: Subject)
predicate Counted(order: Subject, fills: Decimal)
define exit_beyond(o, size):
    (Cancel(o) and size > 5) or (Exit(o, _, q) and q >= size) or size < sum(q | Fill(o, _, q))
define open_order(o):
    Entry(o, _) and ((not Fill(order: o, ..) and not Cancel(o)) or sum(q | Exit(o, _, q)) < sum(q | Fill(o, _, q)))
define seen(o):
    Cancel(o) or (Review(o, r) and Senior(r))
derived Open(order):
    over open_order(order)
    value size = sum(q | Entry(order, q))
derived Written(order):
    over Entry(order, size) and (Cancel(order) or size > 5 or Fill(order, _, size)) and not Review(order, _)
derived Reviewed(order):
    over Entry(order, size) and seen(order) and exit_beyond(order, size)
derived Clear(order):
    over Entry(order, size) and not (Cancel(order) or size > 5) and (exists f: (Fill(order, f, q) and (q = size or q < 3)))
derived Counted(order):
    over Entry(order, _)
    value fills = sum(1 | Fill(order, f, q) and not (q > 5 or Exit(order, f, _)))
transformation enter(order, size):
    admit Entry(order, size)
transformation fill(order, fill, qty):
    admit Fill(order, fill, qty)
transformation exit(order, exit, qty):
    admit Exit(order, exit, qty)
transformation cancel(order):
    admit Cancel(order)
transformation review(order, by):
    admit Review(order, by)
transformation promote(by):
    admit Senior(by)
";

/// Many claims behind each key (#1011): a key of two fields, one named
/// after a field the other claims share, four figures over the key, one
/// of them often over nothing, and a domain that compares, so a key can
/// hold a certain row and an undecided one.
const STATEMENTS: &str = "program statements
predicate Entry(entry: Subject, account: Subject, currency: Subject, amount: Decimal, on: Date)
predicate Refund(refund: Subject, account: Subject, currency: Subject, amount: Decimal)
predicate Statement(account: Subject, currency: Subject, total: Decimal, entries: Decimal, refunded: Decimal, net: Decimal)
derived Statement(account, currency):
    over Entry(_, account, currency, _, _)
    value total = sum(a | Entry(_, account, currency, a, _))
    value entries = sum(1 | Entry(_, account, currency, _, _))
    value refunded = sum(a | Refund(_, account, currency, a))
    value net = sum(a | Entry(_, account, currency, a, _)) - sum(a | Refund(_, account, currency, a))
predicate Settled(currency: Subject, account: Subject, total: Decimal)
derived Settled(currency, account):
    over Entry(_, account, currency, _, day) and day after @2026-01-01
    value total = sum(a | Entry(_, account, currency, a, _))
transformation enter(entry, account, currency, amount: Decimal, day: Date):
    admit Entry(entry, account, currency, amount, day)
";

/// InvenTree's order progress (#802): the lines that pass a comparison,
/// the lines whose own allocations, a sum under the sum, pass one, and
/// the lines a condition with an `or` holds for, through a call the sum
/// reads as a truth test. Each raises where a stored value is not a
/// decimal.
const ORDERS: &str = "program order_progress
predicate SalesOrder(order: Subject)
predicate SalesLine(line: Subject, order: Subject, part: Subject, quantity: Decimal)
predicate VirtualPart(part: Subject)
predicate LineShipped(line: Subject, shipped: Decimal)
predicate SalesAllocation(allocation: Subject, line: Subject, quantity: Decimal)
predicate OrderProgress(order: Subject, completed_lines: Decimal, overallocated_lines: Decimal, allocated_lines: Decimal)
define line_ready(l):
    SalesLine(l, _, p, q) and (VirtualPart(p) or (LineShipped(l, s) and q <= s) or q <= sum(a | SalesAllocation(_, l, a)))
derived OrderProgress(order):
    over SalesOrder(order: order)
    value completed_lines = sum(1 | SalesLine(l, order, _, q) and LineShipped(l, s) and q <= s)
    value overallocated_lines = sum(1 | SalesLine(l, order, _, q) and q < sum(a | SalesAllocation(_, l, a)))
    value allocated_lines = sum(1 | SalesLine(l, order, _, _) and line_ready(l))
transformation open_order(order):
    admit SalesOrder(order)
transformation add_line(line, order, part, quantity):
    admit SalesLine(line, order, part, quantity)
transformation mark_virtual(part):
    admit VirtualPart(part)
transformation ship(line, shipped):
    admit LineShipped(line, shipped)
transformation allocate(allocation, line, quantity):
    admit SalesAllocation(allocation, line, quantity)
";

/// InvenTree's reads of the rows that meet a condition (#787), with no
/// computed column: one row per distinct key tuple, a negation, and a
/// head that keeps fewer variables than its domain binds.
const MEMBERS: &str = "program members
predicate Alloc(alloc: Subject, item: Subject, quantity: Decimal)
predicate Shipped(alloc: Subject)
predicate Unshipped(alloc: Subject, item: Subject)
predicate ItemsAllocated(item: Subject)
derived Unshipped(alloc, item):
    over Alloc(alloc, item, _) and not Shipped(alloc)
derived ItemsAllocated(item):
    over Alloc(_, item, _)
transformation allocate(alloc, item, quantity):
    admit Alloc(alloc, item, quantity)
transformation ship(alloc):
    admit Shipped(alloc)
";

/// InvenTree's line flags and floors (#788): a choice of three, a flag,
/// a floor at zero, and a choice whose branches read different claims,
/// so only the chosen one can raise.
const CHOICES: &str = "program choices
predicate Line(line: Subject, quantity: Decimal)
predicate Alloc(alloc: Subject, line: Subject, quantity: Decimal)
predicate Note(line: Subject, amount: Decimal)
predicate Shortfall(line: Subject, quantity: Decimal)
predicate Progress(line: Subject, state: Subject)
predicate Full(line: Subject, full: Bool)
predicate Unallocated(line: Subject, quantity: Decimal)
predicate Guarded(line: Subject, quantity: Decimal)
derived Shortfall(line):
    over Line(line, _)
    value quantity = if(sum(q | Alloc(_, line, q)) >= sum(n | Line(line, n)), 0, sum(n | Line(line, n)) - sum(q | Alloc(_, line, q)))
derived Progress(line):
    over Line(line, _)
    value state = if(sum(q | Alloc(_, line, q)) >= sum(n | Line(line, n)), #full, if(sum(q | Alloc(_, line, q)) > 0, #partial, #none))
derived Full(line):
    over Line(line, _)
    value full = if(sum(q | Alloc(_, line, q)) >= sum(n | Line(line, n)), true, false)
derived Unallocated(line):
    over Line(line, _)
    value quantity = max(sum(n | Line(line, n)) - sum(q | Alloc(_, line, q)), 0)
derived Guarded(line):
    over Line(line, _)
    value quantity = if(sum(n | Line(line, n)) > 0, sum(n | Line(line, n)), sum(a | Note(line, a)))
transformation add(line, quantity):
    admit Line(line, quantity)
transformation allocate(alloc, line, quantity):
    admit Alloc(alloc, line, quantity)
transformation note(line, amount):
    admit Note(line, amount)
";

/// InvenTree's roles (#874): a domain that calls a condition whose body
/// is an `or`, read with every key the call binds and with fewer.
const ROLES: &str = "program roles
predicate UserAccount(user: Subject, active: Bool, superuser: Bool)
predicate Member(user: Subject, group: Subject)
predicate RoleGrant(group: Subject, role: Subject, perm: Subject)
predicate RolePerm(role: Subject, perm: Subject)
predicate UserRole(user: Subject, role: Subject, perm: Subject)
predicate RoleHolder(user: Subject)
define has_role(user, role, perm):
    (UserAccount(user, true, true) and RolePerm(role, perm)) or (Member(user, g) and RoleGrant(g, role, perm))
derived UserRole(user, role, perm):
    over has_role(user, role, perm)
derived RoleHolder(user):
    over has_role(user, role, perm)
transformation join(user, group):
    admit Member(user, group)
";

/// InvenTree's highest serial (#878): a max guarded by a count, a min
/// left bare so an empty body raises, and a max through a join.
const EXTREMA: &str = "program extrema
predicate Part(part: Subject)
predicate VariantOf(variant: Subject, part: Subject)
predicate Serial(part: Subject, n: Decimal)
predicate Highest(part: Subject, highest: Decimal)
predicate Lowest(part: Subject, lowest: Decimal)
predicate TreeHighest(part: Subject, highest: Decimal)
predicate Lot(lot: Subject, part: Subject, n: Decimal)
predicate LotFloor(lot: Subject, floor: Decimal)
predicate LotHighest(part: Subject, highest: Decimal)
derived Highest(part):
    over Part(part: part)
    value highest = if(sum(1 | Serial(part, n)) > 0, max(n | Serial(part, n)), 0)
derived Lowest(part):
    over Part(part: part)
    value lowest = min(n | Serial(part, n))
derived TreeHighest(part):
    over Part(part: part)
    value highest = if(sum(1 | VariantOf(v, part) and Serial(v, n)) > 0, max(n | VariantOf(v, part) and Serial(v, n)), 0)
derived LotHighest(part):
    over Part(part: part)
    value highest = max(n | Lot(l, part, n) and LotFloor(l, f) and n > f)
transformation add(part):
    admit Part(part)
transformation serial(part, n):
    admit Serial(part, n)
";

/// Extrema whose target is computed: a loss at a probe, a target that can
/// fail, one from outside the body, a call, a unit and a rounded fraction.
const WORST: &str = "program worst
predicate Probe(run: Subject, k: Decimal)
predicate Line(run: Subject, id: Subject, a: Decimal, b: Decimal)
predicate Price(run: Subject, id: Subject, price: Decimal[EUR], lots: Decimal)
predicate Most(run: Subject, k: Decimal, r: Decimal)
predicate Least(run: Subject, k: Decimal, r: Decimal)
predicate Reduced(run: Subject, k: Decimal, r: Decimal)
predicate Kept(run: Subject, k: Decimal, r: Decimal)
predicate Outside(run: Subject, k: Decimal, r: Decimal)
predicate Called(run: Subject, k: Decimal, r: Decimal)
predicate Argued(run: Subject, k: Decimal, r: Decimal)
predicate Dearest(run: Subject, k: Decimal, r: Decimal[EUR])
predicate Branch(run: Subject, k: Decimal, r: Decimal)
define loss_at(a, b, k) = (a + b * k)
define ratio(a, b) = (round(a / b, 0.0001))
define any_line(r, k) = (max(k | Line(r, _, _, _) and k > -1000))
derived Most(run, k):
    over Probe(run, k)
    value r = max(a + b * k | Line(run, _, a, b))
derived Least(run, k):
    over Probe(run, k)
    value r = min(a + b * k | Line(run, _, a, b))
derived Reduced(run, k):
    over Probe(run, k)
    value r = max(round(a / b, 0.01) | Line(run, _, a, b))
derived Kept(run, k):
    over Probe(run, k)
    value r = max(ratio(a, b) | Line(run, _, a, b) and not (b = 0))
derived Outside(run, k):
    over Probe(run, k)
    value r = min(k * 2 + 1 | Line(run, _, _, _))
derived Called(run, k):
    over Probe(run, k)
    value r = max(loss_at(a, b, k) | Line(run, _, a, b))
derived Argued(run, k):
    over Probe(run, k)
    value r = any_line(run, k + 1)
derived Dearest(run, k):
    over Probe(run, k)
    value r = max(p * n | Price(run, _, p, n))
derived Branch(run, k):
    over Probe(run, k)
    value r = if(Line(run, _, _, _), min(a - b | Line(run, _, a, b)), 0)
transformation probe(run, k):
    admit Probe(run, k)
transformation line(run, id, a, b):
    admit Line(run, id, a, b)
transformation price(run, id, price, lots):
    admit Price(run, id, price, lots)
";

/// InvenTree's order total (#886): a sum whose target is computed from
/// each line, a division that does not terminate, and a body that can
/// raise beside a target that can.
const TOTALS: &str = "program totals
predicate Order(order: Subject)
predicate SalesLine(line: Subject, order: Subject, part: Subject, quantity: Decimal)
predicate LinePrice(line: Subject, price: Decimal, currency: Subject, discount: Decimal)
predicate LineGuard(line: Subject, floor: Decimal)
predicate OrderTotal(order: Subject, total: Decimal)
predicate OrderThird(order: Subject, third: Decimal)
predicate GuardedRatio(order: Subject, ratio: Decimal)
predicate OrderNet(order: Subject, net: Decimal)
define net(unit_price, qty, discount) = (qty * unit_price * (1 - discount / 100))
derived OrderTotal(order):
    over Order(order: order)
    value total = sum(q * price * (1 - d / 100) | SalesLine(l, order, _, q) and LinePrice(l, price, _, d))
derived OrderThird(order):
    over Order(order: order)
    value third = round(sum(price / 3 | SalesLine(l, order, _, q) and LinePrice(l, price, _, d)), 0.0001)
derived GuardedRatio(order):
    over Order(order: order)
    value ratio = sum(q / d | SalesLine(l, order, _, q) and LinePrice(l, _, _, d) and LineGuard(l, f) and q > f)
derived OrderNet(order):
    over Order(order: order)
    value net = sum(net(price, q, d) | SalesLine(l, order, _, q) and LinePrice(l, price, _, d))
transformation open(order):
    admit Order(order)
transformation line(line, order, part, quantity: Decimal):
    admit SalesLine(line, order, part, quantity)
transformation price(line, price: Decimal, currency, discount: Decimal):
    admit LinePrice(line, price, currency, discount)
transformation guard(line, floor: Decimal):
    admit LineGuard(line, floor)
";

/// Totals and extremes of a value their own body does not bind (#1086).
const OUTSIDE: &str = "program outside
predicate Order(order: Subject, price: Decimal, fee: Decimal[EUR])
predicate Line(order: Subject, line: Subject)
predicate Plain(order: Subject, price: Decimal, total: Decimal)
predicate Fees(order: Subject, fee: Decimal[EUR], total: Decimal[EUR])
predicate Doubled(order: Subject, price: Decimal, total: Decimal)
predicate Third(order: Subject, price: Decimal, total: Decimal)
predicate Named(order: Subject, price: Decimal, total: Decimal)
predicate Highest(order: Subject, price: Decimal, highest: Decimal)
predicate Lowest(order: Subject, price: Decimal, lowest: Decimal)
define twice(p) = (p * 2)
derived Plain(order, price):
    over Order(order, price, _)
    value total = sum(price | Line(order, _))
derived Fees(order, fee):
    over Order(order, _, fee)
    value total = sum(fee | Line(order, _))
derived Doubled(order, price):
    over Order(order, price, _)
    value total = sum(price * 2 | Line(order, _))
derived Third(order, price):
    over Order(order, price, _)
    value total = round(sum(price / 3 | Line(order, _)), 0.01)
derived Named(order, price):
    over Order(order, price, _)
    value total = sum(twice(price) | Line(order, _))
derived Highest(order, price):
    over Order(order, price, _)
    value highest = max(price | Line(order, _))
derived Lowest(order, price):
    over Order(order, price, _)
    value lowest = min(price | Line(order, _))
transformation open(order, price: Decimal, fee: Decimal[EUR]):
    admit Order(order, price, fee)
transformation line(order, line):
    admit Line(order, line)
";

/// A figure chosen by a named condition, one branch of which compares a
/// sum.
const WAIVED: &str = "program waived
predicate Order(order: Subject)
predicate Line(order: Subject, amount: Decimal)
predicate Waived(order: Subject)
predicate Fee(order: Subject, fee: Decimal)
define free(o):
    Waived(o) or sum(a | Line(o, a)) < 100
derived Fee(order):
    over Order(order)
    value fee = if(free(order), 0, 5)
transformation open(order):
    admit Order(order)
transformation line(order, amount):
    admit Line(order, amount)
transformation waive(order):
    admit Waived(order)
";

/// CTENEX's order status and InvenTree's line figures (#895): views a
/// host reads one key at a time, and a decimal key that two claims spell
/// with different scales.
const KEYED: &str = "program keyed
predicate Order(order: Subject, qty: Decimal)
predicate Fill(fill: Subject, order: Subject, qty: Decimal)
predicate Filled(order: Subject, filled: Decimal)
predicate Offer(level: Decimal, qty: Decimal)
predicate AtLevel(level: Decimal, qty: Decimal)
derived Filled(order):
    over Order(order, _)
    value filled = sum(q | Fill(_, order, q))
derived AtLevel(level):
    over Offer(level, _)
    value qty = sum(q | Offer(level, q))
transformation place(order, qty: Decimal):
    admit Order(order, qty)
transformation fill(fill, order, qty: Decimal):
    admit Fill(fill, order, qty)
";

/// Keys whose column can spell one value key two ways: a key of any kind,
/// and a collection of decimals, whose columns are raw JSON; a subject key
/// read from a position of any kind; one read through
/// a condition whose first branch binds a subject and whose second any
/// kind, with a parameter that is no key; and a subject key over a
/// position declared a subject, holding decimals admitted before
/// admission held each claim to its kinds. Their columns are not the
/// kernel's text, so rows are counted, not compared.
const ANY_KEYED: &str = "program any_keyed
predicate Tag(thing: Any)
predicate Basket(items: Collection)
predicate Baskets(items: Collection)
predicate Source(thing: Subject)
predicate FromSource(thing: Subject)
predicate Label(thing: Subject, by: Subject)
predicate Mark(thing: Any, by: Subject)
predicate Tagged(thing: Any)
predicate Named(thing: Subject)
predicate Marked(thing: Subject)
define marked(x, by):
    Label(x, by) or Mark(x, by)
derived Tagged(thing):
    over Tag(thing)
derived Named(thing):
    over Tag(thing)
derived Marked(thing):
    over marked(thing, by)
derived FromSource(thing):
    over Source(thing)
derived Baskets(items):
    over Basket(items)
";

/// A sum through a call that binds the rate in force, whose body compares
/// instants: a converted order total.
const RATES: &str = "program rates
predicate Order(order: Subject)
predicate Rate(currency: Subject, effective: Timestamp, rate: Decimal)
predicate Line(line: Subject, order: Subject, quantity: Decimal, price: Decimal, currency: Subject)
predicate OrderInBase(order: Subject, total: Decimal)
define current_rate(c, r):
    Rate(c, e, r) and not (Rate(c, later, _) and e strictly_before later)
derived OrderInBase(order):
    over Order(order: order)
    value total = sum(q * p / r | Line(_, order, q, p, c) and current_rate(c, r))
";

/// A sum through a call with two branches, each binding a weight and
/// each able to raise: a stored instant of another kind cannot be
/// compared with the cut-off.
const BRANCHES: &str = "program branches
predicate Order(order: Subject)
predicate Line(line: Subject, order: Subject, quantity: Decimal, tag: Subject)
predicate A(tag: Subject, at: Timestamp, weight: Decimal)
predicate B(tag: Subject, at: Timestamp, weight: Decimal)
predicate Cut(at: Timestamp)
predicate Skip(tag: Subject)
predicate Weighed(order: Subject, total: Decimal)
define weight(t, w):
    (A(t, at, w) and Cut(cut) and at strictly_before cut) or (B(t, at, w) and Cut(cut) and at strictly_before cut)
derived Weighed(order):
    over Order(order: order)
    value total = sum(q * w | Line(_, order, q, t) and weight(t, w) and not Skip(t))
";

/// A call that names every argument of its claim, and whose comparison can
/// raise on one.
const DATED: &str = "program dated_weights
predicate Order(order: Subject)
predicate Line(line: Subject, order: Subject, tag: Subject)
predicate Weight(tag: Subject, at: Timestamp, weight: Decimal)
predicate Skip(tag: Subject)
predicate Weighed(order: Subject, total: Decimal)
define early_weight(t, at, w):
    Weight(t, at, w) and at strictly_before @2026-06-01T00:00:00Z
derived Weighed(order):
    over Order(order: order)
    value total = sum(w | Line(_, order, t) and early_weight(t, at, w) and not Skip(t))
";

/// Values of every kind a claim holds (#984): a field looked up, with a
/// default and without, the latest of each ordered kind, a literal, and a
/// figure a definition names.
const FIELDS: &str = "program fields
predicate Deal(deal: Subject)
predicate Terms(deal: Subject, trader: Subject, firm: Bool, placed_on: Date, at: Timestamp, lasting: Duration, size: Decimal[MW], lots: Decimal)
predicate Fallback(deal: Subject, trader: Subject)
predicate Looked(deal: Subject, trader: Subject, firm: Bool, placed_on: Date, at: Timestamp, lasting: Duration, size: Decimal[MW], lots: Decimal)
predicate Defaulted(deal: Subject, trader: Subject, firm: Bool, placed_on: Date, at: Timestamp, size: Decimal[MW], lots: Decimal)
predicate Twice(deal: Subject, trader: Subject)
predicate Latest(deal: Subject, placed_on: Date, at: Timestamp, lasting: Duration, size: Decimal[MW], lots: Decimal)
predicate Guarded(deal: Subject, placed_on: Date)
predicate Carried(deal: Subject, size: Decimal[MW], doubled: Decimal[MW], placed_on: Date)
define size_of(d) = (value Terms(deal: d, size: _, ..) default 0 MW)
derived Looked(deal):
    over Deal(deal: deal)
    value trader = value Terms(deal: deal, trader: _, ..)
    value firm = value Terms(deal: deal, firm: _, ..)
    value placed_on = value Terms(deal: deal, placed_on: _, ..)
    value at = value Terms(deal: deal, at: _, ..)
    value lasting = value Terms(deal: deal, lasting: _, ..)
    value size = value Terms(deal: deal, size: _, ..)
    value lots = value Terms(deal: deal, lots: _, ..)
derived Defaulted(deal):
    over Deal(deal: deal)
    value trader = value Terms(deal: deal, trader: _, ..) default #nobody
    value firm = value Terms(deal: deal, firm: _, ..) default false
    value placed_on = value Terms(deal: deal, placed_on: _, ..) default @2026-01-31
    value at = value Terms(deal: deal, at: _, ..) default @2026-01-31T10:00:00.1234567Z
    value size = size_of(deal)
    value lots = value Terms(deal: deal, lots: _, ..) default sum(q | Terms(lots: q, ..))
derived Twice(deal):
    over Deal(deal: deal)
    value trader = value Terms(deal: deal, trader: _, ..) default value Fallback(deal, _)
derived Latest(deal):
    over Terms(deal: deal, ..)
    value placed_on = max(d | Terms(deal: deal, placed_on: d, ..))
    value at = max(a | Terms(deal: deal, at: a, ..))
    value lasting = min(l | Terms(deal: deal, lasting: l, ..))
    value size = max(q | Terms(deal: deal, size: q, ..))
    value lots = min(q | Terms(deal: deal, lots: q, ..))
derived Guarded(deal):
    over Deal(deal: deal)
    value placed_on = if(Terms(deal: deal, ..), max(d | Terms(deal: deal, placed_on: d, ..)), @2026-01-31)
derived Carried(deal, size):
    over Terms(deal: deal, size: size, ..)
    value doubled = size * 2
    value placed_on = max(d | Terms(deal: deal, size: size, placed_on: d, ..))
transformation agree(deal, trader, firm, placed_on, at, lasting, size, lots):
    admit Deal(deal)
    admit Terms(deal, trader, firm, placed_on, at, lasting, size, lots)
";

/// Money (#984): every figure carries its unit, alone, in arithmetic, as
/// a sum's computed target and compared.
const MONEY: &str = "program money
predicate Account(account: Subject)
predicate Entry(account: Subject, side: Subject, amount: Decimal[GBP])
predicate Line(account: Subject, units: Decimal, price: Decimal[GBP])
predicate Statement(account: Subject, debits: Decimal[GBP], net: Decimal[GBP], half: Decimal[GBP], rate: Decimal, large: Decimal[GBP])
predicate Invoiced(account: Subject, total: Decimal[GBP], plain: Decimal)
predicate Overdrawn(account: Subject, overdrawn: Bool)
derived Statement(account):
    over Account(account: account)
    value debits = sum(a | Entry(account, #debit, a))
    value net = sum(a | Entry(account, #debit, a)) - sum(a | Entry(account, #credit, a))
    value half = sum(a | Entry(account, _, a)) / 2
    value rate = sum(a | Entry(account, _, a)) / 3 GBP * 3
    value large = max(sum(a | Entry(account, _, a)), 100 GBP)
derived Invoiced(account):
    over Account(account: account)
    value total = sum(u * p | Line(account, u, p))
    value plain = sum(u * p / 1 GBP | Line(account, u, p))
derived Overdrawn(account):
    over Account(account: account)
    value overdrawn = if(sum(a | Entry(account, #debit, a)) < sum(a | Entry(account, #credit, a)), true, false)
transformation post(account, side, amount, units, price):
    admit Account(account)
    admit Entry(account, side, amount)
    admit Line(account, units, price)
";

/// Figures an application calculates from conditions that compare
/// (#1009): what is in stock less what is allocated, never below zero; an
/// average over the rows that pass; a score whose `if` sits inside the
/// arithmetic, its test a condition with an `or`; a choice between sums
/// that can each raise; two choices compared; choices in money, one
/// inside another; and a
/// choice alone, whose test is that condition.
const CALCULATIONS: &str = "program calculations
predicate Part(part: Subject)
predicate Item(item: Subject, part: Subject, quantity: Decimal)
predicate Held(item: Subject)
predicate Allocated(item: Subject, part: Subject, quantity: Decimal)
predicate Limit(part: Subject, side: Subject, level: Decimal)
predicate Owed(part: Subject, side: Subject, amount: Decimal[GBP])
predicate Available(part: Subject, quantity: Decimal)
predicate Average(part: Subject, quantity: Decimal)
predicate Score(part: Subject, points: Decimal)
predicate Chosen(part: Subject, quantity: Decimal)
predicate Agreed(part: Subject, points: Decimal)
predicate Due(part: Subject, amount: Decimal[GBP])
predicate Settled(part: Subject, amount: Decimal[GBP])
predicate Standing(part: Subject, standing: Subject)
define in_stock(i):
    Item(i, _, q) and not Held(i) and 0 < q
define breaks_limit(part):
    (Limit(part, #above, level) and Item(_, part, q) and q > level)
    or (Limit(part, #below, level) and Item(_, part, q) and q < level)
derived Available(part):
    over Part(part)
    value quantity = max(0, sum(q | Item(i, part, q) and in_stock(i)) - sum(q | Allocated(_, part, q)))
derived Average(part):
    over Part(part)
    value quantity = sum(q | Item(_, part, q) and 0 < q) / sum(1 | Item(_, part, q) and 0 < q) * 3
derived Score(part):
    over Part(part)
    value points = 100 - 200 * (1 - if(breaks_limit(part), 1, 0)) * if(sum(q | Allocated(_, part, q)) > 1, 1 / 4, 2)
derived Chosen(part):
    over Part(part)
    value quantity = 1 + if(breaks_limit(part), sum(q | Item(_, part, q) and 0 < q), sum(q | Allocated(_, part, q) and 0 < q))
derived Agreed(part):
    over Part(part)
    value points = if(if(breaks_limit(part), 1, 0) = if(sum(q | Allocated(_, part, q) and 0 < q) > 1, 1, 0), 5, 7)
derived Due(part):
    over Part(part)
    value amount = sum(a | Owed(part, #in, a)) - if(breaks_limit(part), sum(a | Owed(part, #out, a)), 1 GBP)
derived Settled(part):
    over Part(part)
    value amount = if(breaks_limit(part), if(sum(a | Owed(part, #in, a)) > 2 GBP, sum(a | Owed(part, #in, a)) / 3 * 3, 2 GBP), sum(a | Owed(part, #out, a))) - 1 GBP
derived Standing(part):
    over Part(part)
    value standing = if(breaks_limit(part), #over, #within)
transformation stock(item, part, quantity):
    admit Item(item, part, quantity)
";

/// Named conditions under a sum: one whose arguments are its claim's own,
/// called with every one named and with one hidden, one that leaves the
/// line's number out, so two lines can be one match, one that calls that
/// one, one that joins two claims, and one that reads the claim beside it
/// under an `exists`.
const NAMED: &str = "program named_conditions
predicate Account(account: Subject)
predicate Line(entry: Subject, number: Decimal, account: Subject, debit: Decimal, credit: Decimal)
predicate Superseded(entry: Subject)
predicate Share(entry: Subject, holder: Subject, part: Decimal)
predicate Desk(holder: Subject, city: Subject, floor: Decimal)
predicate Balance(account: Subject, net: Decimal, debits: Decimal, hidden: Decimal, unnumbered: Decimal, nested: Decimal, joined: Decimal, seated: Decimal)
define current_line(entry, number, account, d, c):
    Line(entry, number, account, d, c) and not Superseded(entry)
define current_debit(entry, account, d):
    Line(entry, _, account, d, _) and not Superseded(entry)
define large_debit(entry, account, d):
    current_debit(entry, account, d) and d > 60
define shared_line(entry, number, account, d, c, holder, part):
    Line(entry, number, account, d, c) and Share(entry, holder, part)
define sits_in(holder, city):
    Desk(holder, city, _)
derived Balance(account):
    over Account(account)
    value net = sum(d - c | current_line(e, n, account, d, c))
    value debits = sum(d | current_line(e, n, account, d, c))
    value hidden = sum(d | current_line(e, n, account, d, _))
    value unnumbered = sum(d | current_debit(e, account, d))
    value nested = sum(d | large_debit(e, account, d))
    value joined = sum(d * p | shared_line(e, n, account, d, c, h, p))
    value seated = sum(d | Line(e, n, account, d, _) and (exists city: Share(e, h, _) and sits_in(h, city)))
transformation post(entry, number, account, d, c):
    admit Line(entry, number, account, d, c)
";

/// Figures called with a computed argument: a caller's names meeting the
/// figure's the other way round, an argument read twice, one read only in
/// a branch, a call in a branch, calls inside calls, a
/// fraction, a sum, a quantity, and the argument inside a sum's body, as
/// its target, in a test and alone.
const ARGUMENTS: &str = "program arguments
predicate Line(run: Subject, a: Decimal, b: Decimal)
predicate Part(run: Subject, id: Subject, q: Decimal)
predicate Price(run: Subject, price: Decimal[EUR])
predicate Height(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Turned(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Squared(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Unread(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Picked(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Guarded(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Within(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Crossing(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Thirds(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Signed(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Summed(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Above(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Repeated(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Tested(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Alone(run: Subject, a: Decimal, b: Decimal, r: Decimal)
predicate Owed(run: Subject, price: Decimal[EUR], r: Decimal[EUR])
define height(x, y) = (x * y)
define less(a, b) = (a * 1 - b)
define in_euros(x) = (x + 0 EUR)
define square(x) = (x * x)
define pick(x, y) = (if(x > 0, x, y))
define quotient(x, y) = ((x - x % y) / y)
define first_change(a, b, cap, last) = (if(b > 0, 1 + quotient(cap - a, b), last - quotient(cap - a - b * last, -b)))
define tripled(x) = (x * 3)
define same(x) = (if(x = x, x, 0))
define sign(x) = (if(x > 0, 1, 0))
define above(r, k) = (sum(q | Part(r, _, q) and q > k))
define for_each(r, k) = (sum(k | Part(r, _, _)))
derived Height(run, a, b):
    over Line(run, a, b)
    value r = height(a + 1, b)
derived Turned(run, a, b):
    over Line(run, a, b)
    value r = less(b + 1, a * 2)
derived Squared(run, a, b):
    over Line(run, a, b)
    value r = square(a - b)
derived Unread(run, a, b):
    over Line(run, a, b)
    value r = pick(a, 1 / b)
derived Picked(run, a, b):
    over Line(run, a, b)
    value r = 1 + pick(a, 1 / b)
derived Guarded(run, a, b):
    over Line(run, a, b)
    value r = if(b = 0, a, pick(a, 1 / b))
derived Within(run, a, b):
    over Line(run, a, b)
    value r = 1 + if(b = 0, a, pick(a, 1 / b))
derived Crossing(run, a, b):
    over Line(run, a, b)
    value r = if(b = 0, 0, first_change(a, b, 10, 4))
derived Thirds(run, a, b):
    over Line(run, a, b)
    value r = tripled(a / 3)
derived Signed(run, a, b):
    over Line(run, a, b)
    value r = 1 + sign(a / 3)
derived Summed(run, a, b):
    over Line(run, a, b)
    value r = less(sum(q | Part(run, _, q)), b)
derived Above(run, a, b):
    over Line(run, a, b)
    value r = above(run, a + 1)
derived Repeated(run, a, b):
    over Line(run, a, b)
    value r = for_each(run, a + 1)
derived Tested(run, a, b):
    over Line(run, a, b)
    value r = if(pick(a, 1 / b) > 3, 1, 0)
derived Alone(run, a, b):
    over Line(run, a, b)
    value r = same(a + 1)
derived Owed(run, price):
    over Price(run, price)
    value r = in_euros(price * 2)
transformation line(run, a, b):
    admit Line(run, a, b)
transformation part(run, id, q):
    admit Part(run, id, q)
transformation price(run, price):
    admit Price(run, price)
";

fn programs() -> Vec<Program> {
    let mut out: Vec<Program> = [
        SPIKE,
        EDGES,
        STATEMENTS,
        ORDERS,
        MEMBERS,
        CHOICES,
        ROLES,
        EXTREMA,
        TOTALS,
        KEYED,
        RATES,
        BRANCHES,
        FIELDS,
        MONEY,
        CALCULATIONS,
        NAMED,
        DATED,
        TESTS,
        WAIVED,
        ARGUMENTS,
        WORST,
    ]
    .iter()
    .map(|s| morpholog_surface::parse_program(s).expect("fragment parses"))
    .collect();
    out.extend(morpholog_examples::all_programs());
    out
}

/// Apply the views of `validated`, every derived claim among them, and
/// name the derived ones; `None` where the run is refused.
pub(crate) async fn apply(pool: &PgPool, validated: &ValidatedProgram<'_>) -> Option<Vec<String>> {
    let model_hash = format!("sha256:{}", "0".repeat(64));
    let rendered = render_views(validated, SCHEMA, &model_hash, &Default::default(), false).ok()?;
    Some(put_in_place(pool, rendered).await)
}

/// Replace the test's views with `rendered`, and name the derived ones.
async fn put_in_place(pool: &PgPool, rendered: RenderedViews) -> Vec<String> {
    // Safe: the schema name is this test's constant.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"
    )))
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(rendered.sql))
        .execute(pool)
        .await
        .unwrap();
    rendered
        .surface
        .views
        .iter()
        .filter(|v| v.kind == "derived")
        .map(|v| v.predicate.clone())
        .collect()
}

/// A row of a live view as the kernel would print it: each key and value
/// as text, decimals normalised, plus the error class.
pub(crate) async fn live_rows(
    pool: &PgPool,
    validated: &ValidatedProgram<'_>,
    predicate: &str,
) -> Vec<(Vec<String>, Option<String>)> {
    let head = validated
        .as_program()
        .predicates
        .iter()
        .find(|p| p.name.as_str() == predicate)
        .unwrap();
    let view = crate::sql_views::view_name(predicate);
    let columns: Vec<String> = head
        .args
        .iter()
        .map(|a| {
            let column = crate::sql_quote::quote_ident(&a.name);
            match a.kind {
                // A column keeps microseconds; its text follows the
                // session's time zone and interval style.
                PredicateArgKind::Timestamp | PredicateArgKind::Duration => {
                    format!("extract(epoch FROM {column})::text")
                }
                _ => format!("{column}::text"),
            }
        })
        .collect();
    // Safe: identifiers are quoted, the schema is this test's constant.
    let sql = format!(
        "SELECT {}, _morpholog_error FROM {SCHEMA}.{}",
        columns.join(", "),
        crate::sql_quote::quote_ident(&view)
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
        .unwrap();
    rows.iter()
        .map(|row| {
            let cells: Vec<String> = head
                .args
                .iter()
                .enumerate()
                .map(|(i, arg)| normalise(&arg.kind, row.try_get::<Option<String>, _>(i).unwrap()))
                .collect();
            (
                cells,
                row.try_get::<Option<String>, _>(head.args.len()).unwrap(),
            )
        })
        .collect()
}

/// A column's text as the kernel's row would print it: a decimal
/// normalised, by the declared kind, so a subject such as `001` is never
/// read as a number.
fn normalise(kind: &PredicateArgKind, text: Option<String>) -> String {
    match (kind, text) {
        (_, None) => "NULL".to_string(),
        (
            PredicateArgKind::Decimal
            | PredicateArgKind::Quantity(_)
            | PredicateArgKind::Timestamp
            | PredicateArgKind::Duration,
            Some(t),
        ) => t
            .parse::<rust_decimal::Decimal>()
            .map(|d| d.normalize().to_string())
            .unwrap_or(t),
        (_, Some(t)) => t,
    }
}

/// A count of nanoseconds in seconds, to the microsecond a column keeps.
fn seconds(nanos: i128) -> String {
    (rust_decimal::Decimal::from_i128_with_scale(nanos, 9))
        .round_dp(6)
        .normalize()
        .to_string()
}

fn kernel_rows(rows: &[ClaimInstance]) -> Vec<(Vec<String>, Option<String>)> {
    rows.iter()
        .map(|c| {
            (
                c.args
                    .iter()
                    .map(|v| match v {
                        EvalValue::Subject(s) => s.to_string(),
                        EvalValue::Decimal(d) => d.normalize().to_string(),
                        EvalValue::Bool(b) => b.to_string(),
                        EvalValue::Quantity { amount, .. } => amount.normalize().to_string(),
                        EvalValue::Date(d) => d.to_string(),
                        EvalValue::Timestamp(t) => seconds(t.as_nanosecond()),
                        EvalValue::Duration(d) => seconds(d.as_nanos()),
                        other => format!("{other:?}"),
                    })
                    .collect(),
                None,
            )
        })
        .collect()
}

/// A filter on a key, which PostgreSQL applies before it computes a
/// figure, keeps the rows it would keep of the whole view.
async fn filters_keep_the_views_own_rows(
    pool: &PgPool,
    validated: &ValidatedProgram<'_>,
    predicate: &str,
    label: &str,
) {
    let program = validated.as_program();
    let keys = program
        .derived_claims
        .iter()
        .find(|d| d.predicate.as_str() == predicate)
        .map_or(0, |d| d.keys.len());
    let head = program
        .predicates
        .iter()
        .find(|p| p.name.as_str() == predicate)
        .unwrap();
    let view = format!(
        "{SCHEMA}.{}",
        crate::sql_quote::quote_ident(&crate::sql_views::view_name(predicate))
    );
    for arg in &head.args[..keys] {
        let column = crate::sql_quote::quote_ident(&arg.name);
        // Safe: identifiers are quoted, the schema is this test's constant.
        let values: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT DISTINCT {column}::text FROM {view} WHERE {column} IS NOT NULL ORDER BY 1 LIMIT 3"
        )))
        .fetch_all(pool)
        .await
        .unwrap();
        for value in values {
            let test = format!("{column} = {}", crate::sql_quote::quote_literal(&value));
            let (filtered, kept): (Vec<String>, Vec<String>) =
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT ARRAY(SELECT v::text FROM {view} v WHERE {test} ORDER BY 1),
                            ARRAY(SELECT w::text FROM (SELECT * FROM {view} OFFSET 0) w WHERE {test} ORDER BY 1)"
                )))
                .fetch_one(pool)
                .await
                .unwrap();
            assert!(!kept.is_empty(), "{label}: {predicate} where {test}");
            assert_eq!(filtered, kept, "{label}: {predicate} where {test}");
        }
    }
}

/// Hold every live view of `validated` to the kernel over `state`. A claim
/// SQL cannot compute is left out, and the rest are still compared.
async fn agree(
    pool: &PgPool,
    validated: &ValidatedProgram<'_>,
    state: &State,
    label: &str,
) -> usize {
    let model_hash = format!("sha256:{}", "0".repeat(64));
    let Ok(rendered) = render_all_it_can(validated, SCHEMA, &model_hash, false) else {
        return 0;
    };
    let derived = put_in_place(pool, rendered).await;
    crate::testing::reset_database(pool).await.unwrap();
    let mut claims = state.claims().to_vec();
    claims.sort_by_key(|c| format!("{c:?}"));
    claims.dedup();
    seed(pool, &claims).await;
    // A generated state can hold one claim twice; admitted state is a set,
    // so the kernel reads the claims the database holds.
    let state = &State::from_claims(claims);
    for predicate in &derived {
        let mut live = live_rows(pool, validated, predicate).await;
        live.sort();
        filters_keep_the_views_own_rows(pool, validated, predicate, label).await;
        match validated.enumerate_derived(predicate, state) {
            Ok(None) => panic!("{label}: nothing derives {predicate}"),
            Ok(Some(rows)) => {
                let mut kernel = kernel_rows(&rows);
                kernel.sort();
                assert_eq!(
                    live, kernel,
                    "{label}: {predicate}: the live view and the kernel disagree"
                );
            }
            Err(e) => {
                assert!(
                    live.iter().any(|(_, error)| error.is_some()),
                    "{label}: {predicate}: the kernel errors ({e}) and no live row names a failure: {live:?}"
                );
            }
        }
    }
    derived.len()
}

/// As [`agree`], over a state where a stored value is of another kind
/// than its column. The kernel gives such a value as it is and the view
/// cannot, so a row may name a failure the kernel does not have; every
/// other row is still the kernel's.
async fn agree_but_for(
    pool: &PgPool,
    validated: &ValidatedProgram<'_>,
    state: &State,
    label: &str,
) {
    let derived = apply(pool, validated).await.expect("renders live");
    crate::testing::reset_database(pool).await.unwrap();
    seed(pool, &state.claims().to_vec()).await;
    for predicate in &derived {
        let Ok(Some(rows)) = validated.enumerate_derived(predicate, state) else {
            continue;
        };
        let kernel = kernel_rows(&rows);
        let live = live_rows(pool, validated, predicate).await;
        assert_eq!(live.len(), kernel.len(), "{label}: {predicate}");
        for row in live.iter().filter(|(_, error)| error.is_none()) {
            assert!(kernel.contains(row), "{label}: {predicate}: {row:?}");
        }
    }
}

#[tokio::test]
async fn live_views_compute_the_kernels_rows_over_generated_states() {
    let pool = test_pool().await;
    let mut compared = 0usize;
    let mut live: Vec<String> = Vec::new();
    for program in programs() {
        let validated = program.validated().unwrap();
        if validated.as_program().derived_claims.is_empty() {
            continue;
        }
        let mut any = false;
        for salt in 0..3u64 {
            let state = sample_state(&program, 2, salt);
            let n = agree(
                &pool,
                &validated,
                &state,
                &format!("{} salt {salt}", program.name),
            )
            .await;
            any |= n > 0;
            compared += n;
        }
        if any {
            live.push(program.name.to_string());
        }
    }
    for fragment in [
        "edge_shapes",
        "statements",
        "members",
        "choices",
        "roles",
        "extrema",
        "totals",
        "rates",
        "branches",
        "fields",
        "money",
        "calculations",
        "named_conditions",
        "dated_weights",
        "or_tests",
        // One of its two claims cannot be a view.
        "operational_information",
    ] {
        assert!(
            live.iter().any(|n| n == fragment),
            "{fragment} renders live and is compared: {live:?}"
        );
    }
    assert!(compared >= 12, "comparisons: {compared}");
}

/// The generated states leave this example's summary empty, so one is
/// built: a coalition with a risk and a gain.
#[tokio::test]
async fn a_summary_beside_a_claim_that_cannot_be_a_view_is_compared() {
    let pool = test_pool().await;
    let program = morpholog_examples::all_programs()
        .into_iter()
        .find(|p| p.name.as_str() == "operational_information")
        .unwrap();
    let validated = program.validated().unwrap();
    let (e, c) = (subj("e"), subj("c"));
    let state = State::from_claims(vec![
        claim_instance("Coalition", &[e.clone(), c.clone()]),
        claim_instance("BayesRisk", &[e.clone(), c.clone(), dec(3)]),
        claim_instance("DecisionValue", &[e, c, dec(7)]),
    ]);
    assert_eq!(agree(&pool, &validated, &state, "a summary").await, 1);
    assert_eq!(
        live_rows(&pool, &validated, "InformationSummary").await,
        [(["e", "c", "3", "7"].map(str::to_string).to_vec(), None)]
    );
}

/// Built states the generator seldom reaches, each compared on both
/// routes: a key matched by several domain rows and an empty sum, the
/// edge programme's two values and arithmetic over two sums, a sum over a
/// value of another kind, and a sum past the decimal range, which the
/// kernel refuses to compute and the view names.
#[tokio::test]
async fn live_views_agree_on_built_edge_states() {
    let pool = test_pool().await;
    let spike = morpholog_surface::parse_program(SPIKE).unwrap();
    let spike_v = spike.validated().unwrap();
    // Two allocations on one line, one on a line of a cancelled order, a
    // part with no stock: a key matched by several domain rows and an
    // empty sum.
    let state = State::from_claims(vec![
        claim_instance("Part", &[subj("w")]),
        claim_instance("Part", &[subj("bare")]),
        claim_instance("Part", &[subj("001")]),
        claim_instance("StockItem", &[subj("i1"), subj("w"), dec(10)]),
        claim_instance("SalesLine", &[subj("l1"), subj("o1"), subj("w"), dec(5)]),
        claim_instance("SalesLine", &[subj("l2"), subj("o2"), subj("w"), dec(5)]),
        claim_instance("OrderStatus", &[subj("o1"), subj("pending")]),
        claim_instance("OrderStatus", &[subj("o2"), subj("cancelled")]),
        claim_instance(
            "SalesAllocation",
            &[subj("a1"), subj("l1"), subj("s1"), subj("i1"), dec(2)],
        ),
        claim_instance(
            "SalesAllocation",
            &[
                subj("a2"),
                subj("l1"),
                subj("s1"),
                subj("i1"),
                morpholog_test_support::dec_str("1.5"),
            ],
        ),
        claim_instance(
            "SalesAllocation",
            &[subj("a3"), subj("l2"), subj("s2"), subj("i1"), dec(7)],
        ),
        // One allocation id in two families with one quantity: one
        // projection, counted once by the kernel and by the view; a
        // transfer allocation on a closed order, not counted.
        claim_instance("BuildAllocation", &[subj("a1"), subj("i1"), dec(2)]),
        claim_instance("BuildAllocation", &[subj("b1"), subj("i1"), dec(4)]),
        claim_instance(
            "TransferAllocation",
            &[subj("t1"), subj("to1"), subj("i1"), dec(8)],
        ),
        claim_instance(
            "TransferAllocation",
            &[subj("t2"), subj("to2"), subj("i1"), dec(16)],
        ),
        claim_instance("TransferOrderOpen", &[subj("to1")]),
    ]);
    assert_eq!(agree(&pool, &spike_v, &state, "spike built").await, 3);
    let allocated = live_rows(&pool, &spike_v, "Allocated").await;
    assert_eq!(
        allocated,
        vec![(vec!["i1".to_string(), "15.5".to_string()], None)],
        "2 + 1.5 counted once with the build row sharing a1, + 4 + 8"
    );

    let edges = morpholog_surface::parse_program(EDGES).unwrap();
    let edges_v = edges.validated().unwrap();
    let state = State::from_claims(vec![
        claim_instance("Entry", &[subj("cash"), subj("debit"), dec(100)]),
        claim_instance("Entry", &[subj("cash"), subj("debit"), dec(50)]),
        claim_instance("Entry", &[subj("cash"), subj("credit"), dec(30)]),
        claim_instance("Entry", &[subj("rent"), subj("credit"), dec(30)]),
    ]);
    assert_eq!(agree(&pool, &edges_v, &state, "edges built").await, 1);

    // A value of another kind where a decimal is summed: the kernel's
    // error, and the view's `sum_kind`.
    let state = State::from_claims(vec![claim_instance(
        "Entry",
        &[subj("cash"), subj("debit"), subj("not_a_number")],
    )]);
    assert!(edges_v.enumerate_derived("Balance", &state).is_err());
    assert_eq!(agree(&pool, &edges_v, &state, "edges kind").await, 1);
    let rows = live_rows(&pool, &edges_v, "Balance").await;
    assert_eq!(rows[0].1.as_deref(), Some("sum_kind"), "{rows:?}");

    // A sum past the decimal range: the kernel's error, and the view's
    // `sum_range`.
    let huge = morpholog_test_support::dec_str("79228162514264337593543950335");
    let state = State::from_claims(vec![
        claim_instance("Entry", &[subj("cash"), subj("debit"), huge.clone()]),
        claim_instance("Entry", &[subj("cash"), subj("debit"), dec(1)]),
    ]);
    assert!(edges_v.enumerate_derived("Balance", &state).is_err());
    assert_eq!(agree(&pool, &edges_v, &state, "edges range").await, 1);
    let rows = live_rows(&pool, &edges_v, "Balance").await;
    assert_eq!(rows[0].1.as_deref(), Some("sum_range"), "{rows:?}");
}

/// A call counts each distinct set of its named arguments once. Two lines
/// that differ only in what a call hides, or in what its condition leaves
/// out, are one match there, and two where every argument is named. A
/// condition that calls another keeps the other's count, and one that joins
/// two claims counts each pair. Under an `exists`, a call that reads the
/// claim beside it stays with that claim.
#[tokio::test]
async fn a_named_condition_counts_what_its_call_names() {
    let pool = test_pool().await;
    let named = morpholog_surface::parse_program(NAMED).unwrap();
    let v = named.validated().unwrap();
    let line = |entry: &str, number: &str, debit: i64, credit: i64| {
        claim_instance(
            "Line",
            &[
                subj(entry),
                morpholog_test_support::dec_str(number),
                subj("cash"),
                dec(debit),
                dec(credit),
            ],
        )
    };
    let state = State::from_claims(vec![
        claim_instance("Account", &[subj("cash")]),
        claim_instance("Account", &[subj("idle")]),
        line("e1", "1", 100, 0),
        line("e1", "2", 100, 0),
        line("e2", "1", 50, 1),
        line("e2", "1", 50, 2),
        line("old", "1", 1000, 0),
        claim_instance("Superseded", &[subj("old")]),
        claim_instance("Share", &[subj("e1"), subj("ann"), dec(2)]),
        claim_instance("Share", &[subj("e1"), subj("bob"), dec(2)]),
        claim_instance("Share", &[subj("e2"), subj("ann"), dec(3)]),
        claim_instance("Desk", &[subj("bob"), subj("leeds"), dec(1)]),
        claim_instance("Desk", &[subj("bob"), subj("leeds"), dec(2)]),
    ]);
    assert_eq!(agree(&pool, &v, &state, "named conditions").await, 1);
    let mut rows = live_rows(&pool, &v, "Balance").await;
    rows.sort();
    let row = |cells: [&str; 8]| (cells.map(str::to_string).to_vec(), None);
    assert_eq!(
        rows,
        [
            row(["cash", "297", "300", "250", "150", "100", "1100", "200"]),
            row(["idle", "0", "0", "0", "0", "0", "0", "0"]),
        ]
    );
}

/// A call read as its claim still raises where the kernel does: for each
/// order with a line that reaches the bad instant, though a later conjunct
/// drops the line, and for no other.
#[tokio::test]
async fn a_raising_call_read_as_its_claim_fails_the_orders_that_reach_it() {
    let pool = test_pool().await;
    let dated = morpholog_surface::parse_program(DATED).unwrap();
    let v = dated.validated().unwrap();
    let order = |order: &str, tag: &str| {
        [
            claim_instance("Order", &[subj(order)]),
            claim_instance(
                "Line",
                &[subj(&format!("{order}_line")), subj(order), subj(tag)],
            ),
        ]
    };
    let weight =
        |tag: &str, at: EvalValue, w: i64| claim_instance("Weight", &[subj(tag), at, dec(w)]);
    let mut claims = vec![
        claim_instance("Order", &[subj("bare")]),
        weight("good", ts("2026-01-01T00:00:00Z"), 2),
        weight("good", ts("2026-02-01T00:00:00Z"), 2),
        weight("good", ts("2026-12-01T00:00:00Z"), 8),
        weight("bad", ts("2026-01-01T00:00:00Z"), 2),
        weight("bad", subj("soon"), 3),
        weight("dropped", subj("soon"), 3),
        claim_instance("Skip", &[subj("dropped")]),
    ];
    claims.extend(order("a", "good"));
    let clean = State::from_claims(claims.clone());
    assert_eq!(
        kernel_rows(&v.enumerate_derived("Weighed", &clean).unwrap().unwrap()).len(),
        2,
        "no order reaches a bad instant yet"
    );
    claims.extend(order("b", "bad"));
    claims.extend(order("c", "dropped"));
    let state = State::from_claims(claims);
    assert!(v.enumerate_derived("Weighed", &state).is_err());
    assert_eq!(agree(&pool, &v, &state, "dated").await, 1);
    let mut rows = live_rows(&pool, &v, "Weighed").await;
    rows.sort();
    let row = |order: &str, total: &str, error: Option<&str>| {
        (
            vec![order.to_string(), total.to_string()],
            error.map(str::to_string),
        )
    };
    assert_eq!(
        rows,
        [
            row("a", "4", None),
            row("b", "NULL", Some("scope")),
            row("bare", "0", None),
            row("c", "NULL", Some("scope")),
        ]
    );
}

/// Entries share an account or a currency, never both, with another key.
/// Where one key cannot be computed, or decided, the kernel gives no
/// rows, and the view gives the other keys' figures and names that one.
#[tokio::test]
async fn a_key_of_many_claims_is_one_row_and_fails_alone() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(STATEMENTS).unwrap();
    let validated = program.validated().unwrap();
    let day = |text: &str| EvalValue::Date(text.parse().unwrap());
    let entry = |id: &str, account: &str, currency: &str, amount: EvalValue, on: EvalValue| {
        claim_instance(
            "Entry",
            &[subj(id), subj(account), subj(currency), amount, on],
        )
    };
    let good = vec![
        entry("e1", "ann", "eur", dec(10), day("2026-02-01")),
        entry("e2", "ann", "eur", dec(10), day("2026-02-02")),
        entry("e3", "ann", "eur", dec(5), day("2025-02-02")),
        entry("e4", "ann", "gbp", dec(7), day("2025-02-02")),
        entry("e5", "bob", "eur", dec(9), day("2026-02-02")),
        claim_instance("Refund", &[subj("r1"), subj("ann"), subj("eur"), dec(3)]),
    ];
    let statement =
        |rows: &[&str]| -> Vec<String> { rows.iter().map(ToString::to_string).collect() };
    let shown = |rows: Vec<(Vec<String>, Option<String>)>| -> Vec<String> {
        let mut out: Vec<String> = rows
            .into_iter()
            .map(|(cells, error)| {
                format!("{} {}", cells.join(" "), error.unwrap_or_default())
                    .trim_end()
                    .to_string()
            })
            .collect();
        out.sort();
        out
    };
    let state = State::from_claims(good.clone());
    assert_eq!(agree(&pool, &validated, &state, "statements").await, 2);
    assert_eq!(
        shown(live_rows(&pool, &validated, "Statement").await),
        statement(&["ann eur 25 3 3 22", "ann gbp 7 1 0 7", "bob eur 9 1 0 9"])
    );

    let mut foreign = good.clone();
    foreign.push(entry("e6", "bob", "eur", subj("lots"), day("2026-02-03")));
    let state = State::from_claims(foreign);
    assert!(validated.enumerate_derived("Statement", &state).is_err());
    agree(
        &pool,
        &validated,
        &state,
        "statements, one amount no number",
    )
    .await;
    let rows = shown(live_rows(&pool, &validated, "Statement").await);
    assert_eq!(
        rows[..2],
        statement(&["ann eur 25 3 3 22", "ann gbp 7 1 0 7"])
    );
    assert!(
        rows[2].starts_with("bob eur") && rows[2].ends_with("sum_kind"),
        "{rows:?}"
    );

    let mut undecided = good;
    undecided.push(entry("e7", "ann", "eur", dec(1), subj("someday")));
    let state = State::from_claims(undecided);
    assert!(validated.enumerate_derived("Settled", &state).is_err());
    agree(&pool, &validated, &state, "statements, one day no date").await;
    let rows = live_rows(&pool, &validated, "Settled").await;
    let errors: Vec<(&str, &str, Option<&str>)> = rows
        .iter()
        .map(|(cells, error)| (&*cells[0], &*cells[1], error.as_deref()))
        .collect();
    assert_eq!(
        errors,
        [("eur", "ann", Some("domain")), ("eur", "bob", None)],
        "{rows:?}"
    );
}

/// A governed history: the spike fragment's acts committed one by one
/// through the adapter, the live views compared with the kernel after
/// every commit, with no refresh between. The figures move with each
/// allocation, retraction and shipment.
#[tokio::test]
async fn live_views_follow_a_governed_history_commit_by_commit() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(SPIKE).unwrap();
    let validated = program.validated().unwrap();
    let derived = apply(&pool, &validated)
        .await
        .expect("the spike shapes render live");
    assert_eq!(
        derived.len(),
        3,
        "all three of the spike's derived claims render live"
    );
    crate::testing::reset_database(&pool).await.unwrap();
    seed(
        &pool,
        &[
            claim_instance("Part", &[subj("w")]),
            claim_instance("StockItem", &[subj("i1"), subj("w"), dec(10)]),
            claim_instance("SalesLine", &[subj("l1"), subj("o1"), subj("w"), dec(5)]),
            claim_instance("OrderStatus", &[subj("o1"), subj("pending")]),
        ],
    )
    .await;
    let pg = PgProgram::new(morpholog_core::PreparedProgram::new(program.clone()).unwrap());
    let acts: Vec<(&str, Vec<EvalValue>)> = vec![
        (
            "allocate",
            vec![subj("a1"), subj("l1"), subj("s1"), subj("i1"), dec(2)],
        ),
        (
            "allocate",
            vec![subj("a2"), subj("l1"), subj("s1"), subj("i1"), dec(3)],
        ),
        ("build_allocate", vec![subj("b1"), subj("i1"), dec(4)]),
        ("deallocate", vec![subj("a1")]),
        ("ship", vec![subj("s1")]),
    ];
    let mut seen_values: Vec<String> = Vec::new();
    for (name, args) in acts {
        let transition = Transition {
            transformation_name: name.into(),
            args,
            actor: test_actor(),
            decided_at: None,
        };
        let outcome = propose_against_pg(&pool, &pg, &Proposal::gateway(&transition))
            .await
            .unwrap();
        assert!(
            matches!(outcome, crate::PgProposalOutcome::Committed { .. }),
            "{name}: {outcome:?}"
        );
        let state = State::from_claims(
            crate::claims::list_claims_for_predicates(
                &pool,
                &validated
                    .as_program()
                    .predicates
                    .iter()
                    .map(|p| p.name.to_string())
                    .collect::<Vec<_>>(),
            )
            .await
            .unwrap(),
        );
        for predicate in &derived {
            let mut live = live_rows(&pool, &validated, predicate).await;
            live.sort();
            let mut kernel = kernel_rows(
                &validated
                    .enumerate_derived(predicate, &state)
                    .unwrap()
                    .unwrap(),
            );
            kernel.sort();
            assert_eq!(live, kernel, "after {name}: {predicate}");
        }
        let part = live_rows(&pool, &validated, "PartSalesAllocated").await;
        seen_values.push(part[0].0[1].clone());
    }
    assert_eq!(
        seen_values,
        ["2", "5", "5", "3", "0"],
        "the figure moved with every commit, with no refresh"
    );
}

/// A call under a sum that binds the rate in force, whose body can raise.
/// The kernel evaluates the call for each line, so a rate it cannot order
/// fails the orders with a line in that currency and no other.
#[tokio::test]
async fn a_raising_call_under_a_sum_fails_the_orders_that_reach_it() {
    let pool = test_pool().await;
    let rates = morpholog_surface::parse_program(RATES).unwrap();
    let v = rates.validated().unwrap();
    let clean = vec![
        claim_instance("Order", &[subj("a")]),
        claim_instance("Order", &[subj("b")]),
        claim_instance("Order", &[subj("c")]),
        claim_instance("Rate", &[subj("x"), ts("2026-01-01T00:00:00Z"), dec(2)]),
        claim_instance("Rate", &[subj("x"), ts("2026-02-01T00:00:00Z"), dec(4)]),
        claim_instance("Rate", &[subj("y"), ts("2026-01-01T00:00:00Z"), dec(5)]),
        claim_instance("Line", &[subj("a1"), subj("a"), dec(2), dec(10), subj("x")]),
        claim_instance("Line", &[subj("a2"), subj("a"), dec(1), dec(5), subj("y")]),
        claim_instance("Line", &[subj("b1"), subj("b"), dec(3), dec(4), subj("y")]),
    ];
    let state = State::from_claims(clean.clone());
    assert_eq!(agree(&pool, &v, &state, "rates clean").await, 1);
    let mut rows = live_rows(&pool, &v, "OrderInBase").await;
    rows.sort();
    let row = |order: &str, total: &str, error: Option<&str>| {
        (
            vec![order.to_string(), total.to_string()],
            error.map(str::to_string),
        )
    };
    assert_eq!(
        rows,
        [
            row("a", "6", None),
            row("b", "2.4", None),
            row("c", "0", None)
        ],
        "each line at its currency's latest rate"
    );

    let mut dirty = clean;
    dirty.push(claim_instance("Rate", &[subj("x"), subj("soon"), dec(3)]));
    let state = State::from_claims(dirty);
    assert!(v.enumerate_derived("OrderInBase", &state).is_err());
    assert_eq!(agree(&pool, &v, &state, "rates dirty").await, 1);
    let mut rows = live_rows(&pool, &v, "OrderInBase").await;
    rows.sort();
    assert_eq!(
        rows,
        [
            row("a", "NULL", Some("scope")),
            row("b", "2.4", None),
            row("c", "0", None)
        ],
        "only the order with a line in x reaches the rate that cannot be ordered"
    );
}

/// One order of the branches fragment: its tag's `A` and `B` rows as
/// (instant, weight), whether a later conjunct drops the tag, and the
/// live row's total, `None` for a failure.
struct Case {
    order: &'static str,
    a: Vec<(EvalValue, i64)>,
    b: Vec<(EvalValue, i64)>,
    skip: bool,
    total: Option<&'static str>,
}

impl Case {
    fn claims(&self) -> Vec<ClaimInstance> {
        let tag = format!("{}_tag", self.order);
        let line = format!("{}_line", self.order);
        let mut claims = vec![
            claim_instance("Order", &[subj(self.order)]),
            claim_instance("Line", &[subj(&line), subj(self.order), dec(5), subj(&tag)]),
        ];
        for (predicate, rows) in [("A", &self.a), ("B", &self.b)] {
            for (at, w) in rows {
                claims.push(claim_instance(
                    predicate,
                    &[subj(&tag), at.clone(), dec(*w)],
                ));
            }
        }
        if self.skip {
            claims.push(claim_instance("Skip", &[subj(&tag)]));
        }
        claims
    }
}

/// Each branch of a binding call raises on its own: a row fails when
/// either branch raises, whether or not the other binds, and a later
/// conjunct cannot hide the failure. Matches that agree count once. Each
/// order is checked against the kernel over its own claims.
#[tokio::test]
async fn each_branch_of_a_raising_call_under_a_sum_raises_on_its_own() {
    let pool = test_pool().await;
    let branches = morpholog_surface::parse_program(BRANCHES).unwrap();
    let v = branches.validated().unwrap();
    let early = || ts("2026-01-01T00:00:00Z");
    let late = || ts("2026-12-01T00:00:00Z");
    let bad = || subj("soon");
    let case = |order, a, b, skip, total| Case {
        order,
        a,
        b,
        skip,
        total,
    };
    let cases = [
        case(
            "first_binds_second_raises",
            vec![(early(), 2)],
            vec![(bad(), 3)],
            false,
            None,
        ),
        case(
            "first_raises_second_binds",
            vec![(bad(), 2)],
            vec![(early(), 3)],
            false,
            None,
        ),
        case(
            "both_bind_the_same",
            vec![(early(), 2)],
            vec![(early(), 2)],
            false,
            Some("10"),
        ),
        case(
            "both_bind_differently",
            vec![(early(), 2)],
            vec![(early(), 3)],
            false,
            Some("25"),
        ),
        case("neither_binds", vec![(late(), 2)], vec![], false, Some("0")),
        case("only_a_failure", vec![(bad(), 2)], vec![], false, None),
        case(
            "dropped_after_the_failure",
            vec![(bad(), 2)],
            vec![],
            true,
            None,
        ),
    ];
    let cut = claim_instance("Cut", &[ts("2026-06-01T00:00:00Z")]);

    let mut all = vec![cut.clone()];
    for case in &cases {
        all.extend(case.claims());
    }
    assert_eq!(
        agree(&pool, &v, &State::from_claims(all), "branches").await,
        1
    );
    let live = live_rows(&pool, &v, "Weighed").await;

    for case in &cases {
        let (order, expected) = (case.order, case.total);
        let mut own = case.claims();
        own.push(cut.clone());
        let kernel = v.enumerate_derived("Weighed", &State::from_claims(own));
        let row = live
            .iter()
            .find(|(cells, _)| cells[0] == order)
            .unwrap_or_else(|| panic!("{order}: no live row"));
        match expected {
            Some(total) => {
                let rows = kernel
                    .unwrap_or_else(|e| panic!("{order}: the kernel fails: {e}"))
                    .unwrap();
                assert_eq!(
                    kernel_rows(&rows),
                    std::slice::from_ref(row),
                    "{order}: the live row is the kernel's"
                );
                assert_eq!(row.0[1], total, "{order}");
            }
            None => {
                assert!(kernel.is_err(), "{order}: the kernel computes a total");
                assert!(
                    row.1.is_some(),
                    "{order}: the live row computes {:?}",
                    row.0[1]
                );
            }
        }
    }
}

/// One order whose lines raise and one whose lines do not (#802). The
/// kernel's enumeration fails whole; the live view answers the clean
/// order exactly and names the failure on the other alone, with its
/// values NULL where they raise. A line two branches hold for counts
/// once, as the kernel counts a call.
#[tokio::test]
async fn a_raising_sum_body_fails_its_own_key_alone() {
    let pool = test_pool().await;
    let orders = morpholog_surface::parse_program(ORDERS).unwrap();
    let orders_v = orders.validated().unwrap();
    let clean = vec![
        claim_instance("SalesOrder", &[subj("a")]),
        // a1: shipped in full, and its part is virtual: two branches.
        claim_instance("SalesLine", &[subj("a1"), subj("a"), subj("v"), dec(5)]),
        // a2: shipped short, allocated short: no branch.
        claim_instance("SalesLine", &[subj("a2"), subj("a"), subj("p"), dec(3)]),
        // a3: allocated 5 against 4: the sum branch.
        claim_instance("SalesLine", &[subj("a3"), subj("a"), subj("p"), dec(4)]),
        claim_instance("VirtualPart", &[subj("v")]),
        claim_instance("LineShipped", &[subj("a1"), dec(5)]),
        claim_instance("LineShipped", &[subj("a2"), dec(1)]),
        claim_instance("SalesAllocation", &[subj("x1"), subj("a3"), dec(3)]),
        claim_instance("SalesAllocation", &[subj("x2"), subj("a3"), dec(2)]),
        claim_instance("SalesOrder", &[subj("b")]),
        claim_instance("SalesLine", &[subj("b1"), subj("b"), subj("p"), dec(2)]),
    ];
    assert_eq!(
        agree(
            &pool,
            &orders_v,
            &State::from_claims(clean.clone()),
            "orders clean"
        )
        .await,
        1
    );
    let rows = live_rows(&pool, &orders_v, "OrderProgress").await;
    let row = |order: &str| {
        rows.iter()
            .find(|(cells, _)| cells[0] == order)
            .cloned()
            .unwrap_or_else(|| panic!("a row for {order}: {rows:?}"))
    };
    assert_eq!(
        row("a"),
        (
            vec![
                "a".to_string(),
                "1".to_string(),
                "1".to_string(),
                "2".to_string()
            ],
            None
        ),
        "a1 shipped in full; a3 allocated 5 against 4; a1 and a3 ready, a1 once"
    );

    // b's shipment holds a subject where a quantity is compared.
    let mut dirty = clean;
    dirty.push(claim_instance("LineShipped", &[subj("b1"), subj("lots")]));
    let state = State::from_claims(dirty);
    assert!(orders_v.enumerate_derived("OrderProgress", &state).is_err());
    assert_eq!(agree(&pool, &orders_v, &state, "orders dirty").await, 1);
    let rows = live_rows(&pool, &orders_v, "OrderProgress").await;
    let row = |order: &str| {
        rows.iter()
            .find(|(cells, _)| cells[0] == order)
            .cloned()
            .unwrap_or_else(|| panic!("a row for {order}: {rows:?}"))
    };
    assert_eq!(
        row("a"),
        (
            vec![
                "a".to_string(),
                "1".to_string(),
                "1".to_string(),
                "2".to_string()
            ],
            None
        ),
        "the clean order keeps its values"
    );
    assert_eq!(
        row("b"),
        (
            vec![
                "b".to_string(),
                "NULL".to_string(),
                "0".to_string(),
                "NULL".to_string()
            ],
            Some("scope".to_string())
        ),
        "the values that compare b1's shipment are NULL, the other is computed, and the row names the failure"
    );
}

/// A choice evaluates its test, then the chosen branch alone: a branch
/// not chosen never raises, the chosen one does, and so does the test.
#[tokio::test]
async fn a_choice_raises_only_in_its_test_or_its_chosen_branch() {
    let pool = test_pool().await;
    let choices = morpholog_surface::parse_program(CHOICES).unwrap();
    let v = choices.validated().unwrap();

    // Allocated in full, in part and not at all; a note of another kind
    // the chosen branch never reads.
    let state = State::from_claims(vec![
        claim_instance("Line", &[subj("full"), dec(5)]),
        claim_instance("Line", &[subj("part"), dec(5)]),
        claim_instance("Line", &[subj("none"), dec(5)]),
        claim_instance("Alloc", &[subj("a1"), subj("full"), dec(5)]),
        claim_instance("Alloc", &[subj("a2"), subj("part"), dec(2)]),
        claim_instance("Note", &[subj("full"), subj("not_a_number")]),
    ]);
    assert_eq!(agree(&pool, &v, &state, "choices built").await, 5);
    let mut progress = live_rows(&pool, &v, "Progress").await;
    progress.sort();
    assert_eq!(
        progress,
        vec![
            (vec!["full".to_string(), "full".to_string()], None),
            (vec!["none".to_string(), "none".to_string()], None),
            (vec!["part".to_string(), "partial".to_string()], None),
        ]
    );
    let guarded = live_rows(&pool, &v, "Guarded").await;
    assert!(
        guarded.contains(&(vec!["full".to_string(), "5".to_string()], None)),
        "the branch not chosen reads the note and does not raise: {guarded:?}"
    );

    // The chosen branch reads the note of another kind.
    let state = State::from_claims(vec![
        claim_instance("Line", &[subj("empty"), dec(0)]),
        claim_instance("Note", &[subj("empty"), subj("not_a_number")]),
    ]);
    assert!(v.enumerate_derived("Guarded", &state).is_err());
    assert_eq!(agree(&pool, &v, &state, "choices chosen raises").await, 5);
    let rows = live_rows(&pool, &v, "Guarded").await;
    assert_eq!(rows[0].1.as_deref(), Some("sum_kind"), "{rows:?}");

    // The test reads a quantity of another kind.
    let state = State::from_claims(vec![claim_instance(
        "Line",
        &[subj("odd"), subj("not_a_number")],
    )]);
    assert!(v.enumerate_derived("Guarded", &state).is_err());
    assert_eq!(agree(&pool, &v, &state, "choices test raises").await, 5);
    let rows = live_rows(&pool, &v, "Guarded").await;
    assert_eq!(rows[0].1.as_deref(), Some("sum_kind"), "{rows:?}");
}

/// A figure called with a computed argument is the kernel's. An argument
/// that cannot be computed fails the call though the branch that reads it is not chosen, and
/// fails nothing where the call itself is in one.
#[tokio::test]
async fn a_figure_called_with_a_computed_argument_is_the_kernels() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(ARGUMENTS).unwrap();
    let v = program.validated().unwrap();
    let line = |run, a, b| claim_instance("Line", &[subj(run), dec(a), dec(b)]);
    let parts = [("p1", 1), ("p2", 3), ("p3", 7)]
        .map(|(id, q)| claim_instance("Part", &[subj("up"), subj(id), dec(q)]));
    let lines = [
        ("up", 2, 3),
        ("down", 30, -7),
        ("whole", 9, 3),
        ("below", -2, 5),
    ];
    let mut claims: Vec<ClaimInstance> = lines.iter().map(|(r, a, b)| line(r, *a, *b)).collect();
    claims.extend(parts);
    claims.push(claim_instance("Price", &[subj("up"), held_in("4", "EUR")]));
    let state = State::from_claims(claims);
    assert_eq!(agree(&pool, &v, &state, "arguments built").await, 16);
    let result = |predicate| live_rows(&pool, &v, predicate);
    for (predicate, expected) in [("Height", "9"), ("Turned", "0"), ("Above", "7")] {
        let rows = result(predicate).await;
        assert!(
            rows.contains(&(["up", "2", "3", expected].map(String::from).to_vec(), None)),
            "{predicate}: {rows:?}"
        );
    }

    let state = State::from_claims(vec![line("zero", 4, 0)]);
    assert_eq!(agree(&pool, &v, &state, "arguments over zero").await, 16);
    for (predicate, error) in [
        ("Height", None),
        ("Unread", Some("value")),
        ("Picked", Some("value")),
        ("Tested", Some("value")),
        ("Guarded", None),
        ("Within", None),
    ] {
        assert_eq!(
            v.enumerate_derived(predicate, &state).is_err(),
            error.is_some()
        );
        assert_eq!(
            errors_of(&pool, &v, predicate).await,
            [("zero".to_string(), error.map(String::from))],
            "{predicate}"
        );
    }
}

/// The largest and smallest of a calculation are the kernel's: ties, a
/// negative figure, no match, and a target that cannot be worked out on a
/// matched row and on an excluded one.
#[tokio::test]
async fn an_extremum_of_a_calculation_is_the_kernels() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(WORST).unwrap();
    let v = program.validated().unwrap();
    let probe = |k| claim_instance("Probe", &[subj("r"), dec(k)]);
    let line = |id, a, b| claim_instance("Line", &[subj("r"), subj(id), dec(a), dec(b)]);
    let price = |id, price, lots| {
        claim_instance(
            "Price",
            &[subj("r"), subj(id), held_in(price, "EUR"), dec(lots)],
        )
    };
    let state = State::from_claims(vec![
        probe(35),
        probe(60),
        probe(-200),
        line("up", 80, 1),
        line("down", 150, -1),
        price("few", "9", 2),
        price("many", "4", 5),
    ]);
    assert_eq!(agree(&pool, &v, &state, "extrema computed").await, 9);
    for (predicate, expected) in [
        ("Most", ["350", "115", "140"]),
        ("Least", ["-120", "115", "90"]),
        ("Outside", ["-399", "71", "121"]),
        ("Dearest", ["20", "20", "20"]),
        ("Reduced", ["80", "80", "80"]),
    ] {
        let mut rows = live_rows(&pool, &v, predicate).await;
        rows.sort_by_key(|(cells, _)| cells[1].parse::<i64>().unwrap());
        let found: Vec<&str> = rows.iter().map(|(cells, _)| cells[2].as_str()).collect();
        assert_eq!(found, expected, "{predicate}");
    }

    // The slope of `flat` is nought, so its ratio cannot be worked out.
    let state = State::from_claims(vec![probe(1), line("flat", 4, 0), line("up", 6, 2)]);
    assert_eq!(agree(&pool, &v, &state, "extrema over zero").await, 9);
    for (predicate, error) in [
        ("Reduced", Some("value")),
        ("Kept", None),
        ("Most", None),
        ("Dearest", Some("extremum_empty")),
    ] {
        assert_eq!(
            v.enumerate_derived(predicate, &state).is_err(),
            error.is_some()
        );
        assert_eq!(
            errors_of(&pool, &v, predicate).await,
            [("r".to_string(), error.map(String::from))],
            "{predicate}"
        );
    }

    // The largest is 7/4, though 8/5 has the larger numerator.
    let state = State::from_claims(vec![
        probe(1),
        line("a", 7, 4),
        line("b", 8, 5),
        line("c", -30, 7),
    ]);
    assert_eq!(agree(&pool, &v, &state, "extrema of ratios").await, 9);
    let kept = live_rows(&pool, &v, "Kept").await;
    assert_eq!(kept[0].0[2], "1.75", "{kept:?}");

    // No decimal holds the largest, though it is worked out exactly.
    let large = "79228162514264337593543950335";
    let state = State::from_claims(vec![
        probe(3),
        claim_instance(
            "Line",
            &[
                subj("r"),
                subj("big"),
                dec(1),
                morpholog_test_support::dec_str(large),
            ],
        ),
    ]);
    assert!(v.enumerate_derived("Most", &state).is_err());
    assert_eq!(agree(&pool, &v, &state, "extrema past a decimal").await, 9);
    assert_eq!(
        errors_of(&pool, &v, "Most").await,
        [("r".to_string(), Some("value".to_string()))]
    );
}

/// The targets a live view cannot compute refuse by name.
#[test]
fn an_extremum_a_view_cannot_compute_is_refused_by_name() {
    for (kind, value, message) in [
        (
            "Decimal",
            "max(a / 3 | Line(run, a, _))",
            "to a written step",
        ),
        (
            "Decimal",
            "max(if(a > 0, a, 0) | Line(run, a, _))",
            "with an `if`",
        ),
        (
            "Decimal",
            "max(a + sum(q | Line(_, q, _)) | Line(run, a, _))",
            "an aggregate of its own",
        ),
        (
            "Date",
            "max(d + span(P1M) | Line(run, _, d))",
            "not an amount",
        ),
    ] {
        let program = morpholog_surface::parse_program(&format!(
            "program refused
predicate Line(run: Subject, a: Decimal, d: Date)
predicate Result(run: Subject, r: {kind})
derived Result(run):
    over Line(run, _, _)
    value r = {value}
transformation line(run, a, d):
    admit Line(run, a, d)
"
        ))
        .unwrap();
        let v = program.validated().unwrap();
        let found = match render_views(&v, SCHEMA, "sha256:0", &Default::default(), false) {
            Ok(_) => panic!("{value}: rendered"),
            Err(e) => format!("{e:?}"),
        };
        assert!(found.contains(message), "{value}: {found}");
        assert!(!found.contains("SumShape"), "{value}: {found}");
    }
}

/// What a computed argument cannot reach yet refuses by name.
#[test]
fn a_computed_argument_is_refused_where_a_claim_is_matched_on_it() {
    let refusals = |figure: &str, value: &str| {
        let program = morpholog_surface::parse_program(&format!(
            "program refused
predicate Line(run: Subject, a: Decimal)
predicate Rate(k: Decimal, rate: Decimal)
predicate Result(run: Subject, a: Decimal, r: Decimal)
define figure(k) = ({figure})
derived Result(run, a):
    over Line(run, a)
    value r = {value}
transformation line(run, a):
    admit Line(run, a)
"
        ))
        .unwrap();
        let v = program.validated().unwrap();
        match render_views(&v, SCHEMA, "sha256:0", &Default::default(), false) {
            Ok(_) => panic!("{figure}: rendered"),
            Err(e) => format!("{e:?}"),
        }
    };
    for figure in ["value Rate(k, _)", "sum(r | Rate(k, r))"] {
        let found = refusals(figure, "figure(a + 1)");
        assert!(found.contains("a claim matched on"), "{figure}: {found}");
    }
    let found = refusals("k * 2", "sum(figure(q + 1) | Rate(_, q))");
    assert!(
        found.contains("a call given a computed argument"),
        "{found}"
    );
}

/// A user holds a grant through either branch of the condition, and one
/// through both: the view keeps each (user, role, perm) once, as the
/// kernel does, and an inactive superuser or a group with no grant holds
/// nothing.
#[tokio::test]
async fn a_domain_over_an_or_condition_keeps_each_key_once() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(ROLES).unwrap();
    let validated = program.validated().unwrap();
    let t = morpholog_test_support::bool_;
    let state = State::from_claims(vec![
        claim_instance("UserAccount", &[subj("admin"), t(true), t(true)]),
        claim_instance("UserAccount", &[subj("retired"), t(false), t(true)]),
        claim_instance("UserAccount", &[subj("both"), t(true), t(true)]),
        claim_instance("RolePerm", &[subj("part"), subj("view")]),
        claim_instance("RolePerm", &[subj("part"), subj("change")]),
        claim_instance("Member", &[subj("clerk"), subj("staff")]),
        claim_instance("Member", &[subj("both"), subj("staff")]),
        claim_instance("Member", &[subj("idle"), subj("empty")]),
        claim_instance("RoleGrant", &[subj("staff"), subj("part"), subj("view")]),
    ]);
    let rows = validated
        .enumerate_derived("UserRole", &state)
        .unwrap()
        .unwrap();
    assert_eq!(
        rows.len(),
        5,
        "admin twice, both twice, clerk once: {rows:?}"
    );
    let holders = validated
        .enumerate_derived("RoleHolder", &state)
        .unwrap()
        .unwrap();
    assert_eq!(holders.len(), 3, "{holders:?}");
    assert_eq!(agree(&pool, &validated, &state, "roles built").await, 2);
}

/// An `or` that finds a key, or a name something later reads, is no test,
/// and one in a sum counts a line once for each branch it meets: each is
/// refused by name.
#[test]
fn an_or_that_does_more_than_test_is_refused() {
    let refusal = |over: &str, value: &str| {
        let source = format!(
            "program or_binds
predicate Entry(order: Subject)
predicate Fill(order: Subject, by: Subject)
predicate Exit(order: Subject, by: Subject)
predicate Senior(by: Subject)
predicate View(order: Subject, n: Decimal)
define touched(o, by):
    Fill(o, by) or Exit(o, by)
derived View(order):
    over {over}
    value n = {value}
transformation enter(order):
    admit Entry(order)
"
        );
        let program = morpholog_surface::parse_program(&source).expect("parses");
        let validated = program.validated().expect("validates");
        let refused = render_views(&validated, SCHEMA, "sha256:0", &Default::default(), false);
        refused.err().map(|r| r[0].to_string())
    };
    for (over, value, reason) in [
        (
            "Fill(order, _) or Exit(order, _)",
            "0",
            "a derived domain whose `or` would bind a key",
        ),
        (
            "Entry(order) and (Fill(order, by) or Exit(order, by)) and Senior(by)",
            "0",
            "a condition after an `or` that binds a name",
        ),
        (
            "Entry(order)",
            "sum(1 | Fill(order, by) and (Exit(order, by) or Senior(by)))",
            "`or` is outside the compiled fragment",
        ),
        (
            "Entry(order)",
            "if(exists by: (touched(order, by) and Senior(by)), 1, 0)",
            "a call whose `or` would bind a parameter",
        ),
    ] {
        let message = refusal(over, value).unwrap_or_else(|| panic!("{over}: renders"));
        assert!(message.contains(reason), "{over} {value}: {message}");
    }
    let named = "Entry(order) and touched(order, by) and Senior(by)";
    assert_eq!(refusal(named, "0"), None);
}

/// Every combination of what an order can hold, decided as the kernel
/// decides it: no branch holding, each alone, and several at once. Then a
/// stored value of another kind, in turn, wherever a branch compares one:
/// the kernel evaluates every branch, so it raises whichever branch holds,
/// and only that order is marked.
#[tokio::test]
async fn an_or_that_only_tests_keeps_the_kernels_rows_and_errors() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(TESTS).unwrap();
    let validated = program.validated().unwrap();
    let mut claims = vec![claim_instance("Senior", &[subj("s")])];
    for case in 0..64u32 {
        let order = subj(&format!("o{case:02}"));
        let holds = |bit: u32| case & (1 << bit) != 0;
        claims.push(claim_instance(
            "Entry",
            &[order.clone(), dec(if holds(0) { 9 } else { 2 })],
        ));
        if holds(1) {
            claims.push(claim_instance("Cancel", std::slice::from_ref(&order)));
        }
        if holds(2) {
            claims.push(claim_instance("Fill", &[order.clone(), subj("f"), dec(2)]));
        }
        if holds(3) {
            claims.push(claim_instance("Fill", &[order.clone(), subj("g"), dec(9)]));
        }
        if holds(4) {
            claims.push(claim_instance("Exit", &[order.clone(), subj("f"), dec(9)]));
        }
        if holds(5) {
            let by = if case % 3 == 0 { "s" } else { "junior" };
            claims.push(claim_instance("Review", &[order, subj(by)]));
        }
    }
    let state = State::from_claims(claims.clone());
    assert_eq!(agree(&pool, &validated, &state, "every case").await, 5);
    for predicate in ["Open", "Written", "Reviewed", "Clear"] {
        let rows = live_rows(&pool, &validated, predicate).await.len();
        assert!((1..64).contains(&rows), "{predicate} keeps {rows} of 64");
    }

    for (predicate, bad) in [
        ("Entry", vec![subj("bad"), subj("lots")]),
        ("Fill", vec![subj("bad"), subj("f"), subj("lots")]),
        ("Exit", vec![subj("bad"), subj("f"), subj("lots")]),
    ] {
        let mut dirty = claims.clone();
        dirty.push(claim_instance("Cancel", &[subj("bad")]));
        dirty.push(claim_instance("Review", &[subj("bad"), subj("s")]));
        if predicate != "Entry" {
            dirty.push(claim_instance("Entry", &[subj("bad"), dec(2)]));
        }
        dirty.push(claim_instance(predicate, &bad));
        let label = format!("{predicate} holds no number");
        agree(&pool, &validated, &State::from_claims(dirty), &label).await;
        let mut marked = 0;
        for figure in ["Open", "Written", "Reviewed", "Clear", "Counted"] {
            for (cells, error) in live_rows(&pool, &validated, figure).await {
                if error.is_some() {
                    assert_eq!(cells[0], "bad", "{label}: {figure}");
                    marked += 1;
                }
            }
        }
        assert!(marked > 0, "{label}: no row is marked");
    }
}

/// A name a call is given twice is one value: a trade between two people
/// is not a trade someone made with themselves, whichever branch finds it,
/// in a domain, under a sum or in a branch of a test, where the call reads
/// as its condition written out.
#[tokio::test]
async fn a_name_given_twice_to_a_call_is_one_value() {
    const SOURCE: &str = "program given_twice
predicate Entry(o: Subject)
predicate Fill(o: Subject, maker: Subject, taker: Subject)
predicate Cross(o: Subject, maker: Subject, taker: Subject)
predicate SelfTraded(o: Subject)
predicate SelfTrades(o: Subject, n: Decimal)
predicate Settled(o: Subject)
predicate WrittenOut(o: Subject)
define traded(o, a, b):
    Fill(o, a, b) or Cross(o, a, b)
derived SelfTraded(o):
    over Entry(o) and traded(o, x, x)
derived SelfTrades(o):
    over Entry(o)
    value n = sum(1 | traded(o, x, x))
derived Settled(o):
    over Entry(o) and (Fill(o, #house, #house) or traded(o, x, x))
derived WrittenOut(o):
    over Entry(o) and (Fill(o, #house, #house) or Fill(o, x, x) or Cross(o, x, x))
transformation enter(o):
    admit Entry(o)
";
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(SOURCE).unwrap();
    let validated = program.validated().unwrap();
    let trade = |kind: &str, o: &str, maker: &str, taker: &str| {
        claim_instance(kind, &[subj(o), subj(maker), subj(taker)])
    };
    let mut claims: Vec<ClaimInstance> = ["apart", "crossed", "fill", "both", "twice", "idle"]
        .iter()
        .map(|o| claim_instance("Entry", &[subj(o)]))
        .collect();
    claims.extend([
        trade("Fill", "apart", "ann", "bob"),
        trade("Cross", "crossed", "ann", "bob"),
        trade("Fill", "fill", "ann", "ann"),
        trade("Fill", "both", "ann", "ann"),
        trade("Cross", "both", "bob", "bob"),
        trade("Fill", "twice", "ann", "ann"),
        trade("Cross", "twice", "ann", "ann"),
        trade("Cross", "twice", "ann", "bob"),
    ]);
    let state = State::from_claims(claims);
    assert_eq!(agree(&pool, &validated, &state, "given twice").await, 4);
    let mut rows = live_rows(&pool, &validated, "SelfTrades").await;
    rows.sort();
    let row = |o: &str, n: &str| (vec![o.to_string(), n.to_string()], None);
    assert_eq!(
        rows,
        [
            row("apart", "0"),
            row("both", "2"),
            row("crossed", "0"),
            row("fill", "1"),
            row("idle", "0"),
            row("twice", "1"),
        ]
    );
}

/// The extremum of each part's serials, as the kernel computes it: a tie
/// counted once, a join through a variant, an empty body guarded to zero.
/// Unguarded, an empty body raises in the kernel and the view names
/// `extremum_empty`; a value of another kind among the serials raises and
/// the view names `extremum_kind`.
#[tokio::test]
async fn an_extremum_is_the_kernels_or_names_why_not() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(EXTREMA).unwrap();
    let validated = program.validated().unwrap();
    let state = State::from_claims(vec![
        claim_instance("Part", &[subj("w")]),
        claim_instance("Part", &[subj("tree")]),
        claim_instance("Serial", &[subj("w"), dec(7)]),
        claim_instance("Serial", &[subj("w"), dec(3)]),
        claim_instance(
            "Serial",
            &[subj("w"), morpholog_test_support::dec_str("7.0")],
        ),
        claim_instance("VariantOf", &[subj("w"), subj("tree")]),
        claim_instance("Serial", &[subj("tree"), dec(2)]),
    ]);
    assert_eq!(agree(&pool, &validated, &state, "extrema built").await, 4);
    let row = |rows: &[(Vec<String>, Option<String>)], key: &str| {
        rows.iter()
            .find(|(cells, _)| cells[0] == key)
            .cloned()
            .unwrap()
    };
    let highest = live_rows(&pool, &validated, "Highest").await;
    assert_eq!(
        row(&highest, "w"),
        (vec!["w".to_string(), "7".to_string()], None)
    );
    let tree = live_rows(&pool, &validated, "TreeHighest").await;
    assert_eq!(
        row(&tree, "tree"),
        (vec!["tree".to_string(), "7".to_string()], None)
    );

    // A part with no serial: zero where guarded, `extremum_empty` where not.
    let state = State::from_claims(vec![claim_instance("Part", &[subj("bare")])]);
    assert!(validated.enumerate_derived("Lowest", &state).is_err());
    assert_eq!(agree(&pool, &validated, &state, "extrema empty").await, 4);
    let lowest = live_rows(&pool, &validated, "Lowest").await;
    assert_eq!(lowest[0].1.as_deref(), Some("extremum_empty"), "{lowest:?}");
    let highest = live_rows(&pool, &validated, "Highest").await;
    assert_eq!(
        highest[0],
        (vec!["bare".to_string(), "0".to_string()], None)
    );

    // A serial of another kind beside a decimal: the kernel cannot order
    // them, and the view says so.
    let state = State::from_claims(vec![
        claim_instance("Part", &[subj("odd")]),
        claim_instance("Serial", &[subj("odd"), dec(4)]),
        claim_instance("Serial", &[subj("odd"), subj("not_a_number")]),
    ]);
    assert!(validated.enumerate_derived("Lowest", &state).is_err());
    assert_eq!(agree(&pool, &validated, &state, "extrema kind").await, 4);
    let lowest = live_rows(&pool, &validated, "Lowest").await;
    assert_eq!(lowest[0].1.as_deref(), Some("extremum_kind"), "{lowest:?}");
}

fn terms(deal: &str, trader: &str, day: &str, size: EvalValue, lots: i64) -> ClaimInstance {
    claim_instance(
        "Terms",
        &[
            subj(deal),
            subj(trader),
            EvalValue::Bool(true),
            EvalValue::Date(day.parse().unwrap()),
            ts(&format!("{day}T09:30:15.1234567Z")),
            EvalValue::Duration(jiff::SignedDuration::from_mins(-90)),
            size,
            dec(lots),
        ],
    )
}

fn held_in(amount: &str, unit: &str) -> EvalValue {
    EvalValue::Quantity {
        amount: amount.parse().unwrap(),
        unit: unit.into(),
    }
}

/// The error each row of `predicate` names, by its first key.
async fn errors_of(
    pool: &PgPool,
    validated: &ValidatedProgram<'_>,
    predicate: &str,
) -> Vec<(String, Option<String>)> {
    let mut rows: Vec<(String, Option<String>)> = live_rows(pool, validated, predicate)
        .await
        .into_iter()
        .map(|(cells, error)| (cells[0].clone(), error))
        .collect();
    rows.sort();
    rows
}

/// A looked-up field is the kernel's where one claim matches. Where none
/// does, the default is computed, and only then can it fail; where
/// several do, or the field is of another kind than its column, the row
/// says so, and the others stand.
#[tokio::test]
async fn a_looked_up_field_is_the_kernels_or_names_why_not() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(FIELDS).unwrap();
    let validated = program.validated().unwrap();
    let deal = |d: &str| claim_instance("Deal", &[subj(d)]);
    let full = vec![
        deal("a"),
        deal("b"),
        terms("a", "ann", "2026-02-01", held_in("10.50", "MW"), 3),
        terms("b", "bob", "2026-03-01", held_in("7", "MW"), 4),
    ];
    let state = State::from_claims(full.clone());
    assert_eq!(agree(&pool, &validated, &state, "fields full").await, 6);
    let twice = errors_of(&pool, &validated, "Twice").await;
    assert_eq!(
        twice,
        [("a".to_string(), None), ("b".to_string(), None)],
        "the default has no claim to read, and is not reached"
    );

    let named = |class: &str| Some(class.to_string());
    let with = |extra: Vec<ClaimInstance>| {
        let mut claims = full.clone();
        claims.extend(extra);
        State::from_claims(claims)
    };
    // No terms for `c`: no field without a default, every default
    // computed.
    let state = with(vec![deal("c")]);
    assert!(validated.enumerate_derived("Looked", &state).is_err());
    assert_eq!(agree(&pool, &validated, &state, "fields none").await, 6);
    for (predicate, class) in [
        ("Looked", named("lookup_none")),
        ("Twice", named("lookup_none")),
        ("Defaulted", None),
        ("Guarded", None),
    ] {
        let rows = errors_of(&pool, &validated, predicate).await;
        assert_eq!(
            rows,
            [
                ("a".to_string(), None),
                ("b".to_string(), None),
                ("c".to_string(), class)
            ],
            "{predicate}"
        );
    }
    // Two terms for `b`, and a field of another kind for `c`.
    let state = with(vec![
        deal("c"),
        terms("b", "bill", "2026-04-01", held_in("8", "MW"), 5),
        terms("c", "cat", "2026-04-01", held_in("8", "GW"), 5),
    ]);
    agree_but_for(&pool, &validated, &state, "fields several").await;
    let carried = live_rows(&pool, &validated, "Carried").await;
    let null = "NULL".to_string();
    assert!(
        carried.contains(&(
            vec![
                "c".to_string(),
                null.clone(),
                null,
                "2026-04-01".to_string()
            ],
            named("value")
        )),
        "neither 8 GW nor its double is shown as MW: {carried:?}"
    );
    for (predicate, b, c) in [
        ("Looked", named("lookup_many"), named("value")),
        ("Defaulted", named("lookup_many"), named("value")),
        ("Twice", named("lookup_many"), None),
        ("Latest", None, named("extremum_kind")),
        ("Guarded", None, None),
    ] {
        let mut rows = errors_of(&pool, &validated, predicate).await;
        rows.dedup();
        assert_eq!(
            rows,
            [
                ("a".to_string(), None),
                ("b".to_string(), b),
                ("c".to_string(), c)
            ],
            "{predicate}"
        );
    }
}

/// A live view of money: the kernel's amounts in the declared unit. An
/// amount in another unit is never added in or shown under the column's
/// unit: the row names it.
#[tokio::test]
async fn an_amount_is_the_kernels_in_its_declared_unit_or_names_why_not() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(MONEY).unwrap();
    let validated = program.validated().unwrap();
    let account = |a: &str| claim_instance("Account", &[subj(a)]);
    let entry = |a: &str, side: &str, amount: EvalValue| {
        claim_instance("Entry", &[subj(a), subj(side), amount])
    };
    let line = |a: &str, units: i64, price: EvalValue| {
        claim_instance("Line", &[subj(a), dec(units), price])
    };
    let full = vec![
        account("a"),
        account("empty"),
        entry("a", "debit", held_in("10.10", "GBP")),
        entry("a", "debit", held_in("0.015", "GBP")),
        entry("a", "credit", held_in("250", "GBP")),
        line("a", 3, held_in("19.99", "GBP")),
        line("a", 2, held_in("0.5", "GBP")),
    ];
    let state = State::from_claims(full.clone());
    assert_eq!(agree(&pool, &validated, &state, "money full").await, 3);

    for (foreign, wrong) in [
        (held_in("5", "EUR"), "euros"),
        (dec(5), "a bare number"),
        (subj("five"), "a subject"),
    ] {
        let mut claims = full.clone();
        claims.extend([
            account("b"),
            entry("b", "debit", foreign.clone()),
            entry("b", "debit", held_in("1", "GBP")),
            line("b", 2, foreign),
            line("b", 2, held_in("1", "GBP")),
        ]);
        let state = State::from_claims(claims);
        assert!(validated.enumerate_derived("Statement", &state).is_err());
        assert_eq!(agree(&pool, &validated, &state, wrong).await, 3);
        for (predicate, class) in [
            ("Statement", "sum_kind"),
            ("Invoiced", "value"),
            ("Overdrawn", "sum_kind"),
        ] {
            let rows = errors_of(&pool, &validated, predicate).await;
            assert_eq!(
                rows,
                [
                    ("a".to_string(), None),
                    ("b".to_string(), Some(class.to_string())),
                    ("empty".to_string(), None)
                ],
                "{predicate} over {wrong}"
            );
        }
    }
}

/// Two lots of one part whose figures are equal but spelled `7` and
/// `7.0`. The kernel keeps the spelling it matches first, so the state's
/// order picks it, and PostgreSQL's `max` keeps the one it scans last.
/// Scale is representation, not value: the view promises the kernel's
/// value, written as one of the tied figures.
#[tokio::test]
async fn a_tie_between_spellings_gives_the_kernels_value() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(EXTREMA).unwrap();
    let validated = program.validated().unwrap();
    let ordered = vec![
        claim_instance("Part", &[subj("w")]),
        claim_instance("Lot", &[subj("l1"), subj("w"), dec(7)]),
        claim_instance(
            "Lot",
            &[
                subj("l2"),
                subj("w"),
                morpholog_test_support::dec_str("7.0"),
            ],
        ),
        claim_instance("LotFloor", &[subj("l1"), dec(0)]),
        claim_instance("LotFloor", &[subj("l2"), dec(0)]),
    ];
    let mut reversed = ordered.clone();
    reversed.swap(1, 2);
    for (label, claims) in [("ordered", ordered), ("reversed", reversed)] {
        let state = State::from_claims(claims);
        assert_eq!(agree(&pool, &validated, &state, label).await, 4);
        let kernel = validated
            .enumerate_derived("LotHighest", &state)
            .unwrap()
            .unwrap();
        let EvalValue::Decimal(kernel) = kernel[0].args[1] else {
            panic!("{label}: {kernel:?}");
        };
        // Safe: the schema name is this test's constant.
        let live: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT highest::text FROM {SCHEMA}.lot_highest"
        )))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(["7", "7.0"].contains(&live.as_str()), "{label}: {live}");
        assert_eq!(
            live.parse::<rust_decimal::Decimal>().unwrap(),
            kernel,
            "{label}"
        );
    }
}

/// A lot whose floor holds a value of another kind: the kernel cannot
/// compare it, so it raises for the part even though another lot clears
/// its floor. The view names the failure, `scope` as in a sum's body,
/// instead of giving that lot's figure as the maximum.
#[tokio::test]
async fn a_raising_body_fails_the_extremum_rather_than_skipping_a_candidate() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(EXTREMA).unwrap();
    let validated = program.validated().unwrap();
    let state = State::from_claims(vec![
        claim_instance("Part", &[subj("p")]),
        claim_instance("Lot", &[subj("l1"), subj("p"), dec(9)]),
        claim_instance("LotFloor", &[subj("l1"), dec(1)]),
        claim_instance("Lot", &[subj("l2"), subj("p"), dec(5)]),
        claim_instance("LotFloor", &[subj("l2"), subj("not_a_number")]),
    ]);
    assert!(validated.enumerate_derived("LotHighest", &state).is_err());
    assert_eq!(
        agree(&pool, &validated, &state, "extrema raising body").await,
        4
    );
    let rows = live_rows(&pool, &validated, "LotHighest").await;
    assert_eq!(
        rows,
        vec![(
            vec!["p".to_string(), "NULL".to_string()],
            Some("scope".to_string())
        )]
    );
}

/// One order's lines, priced, with a guard each.
fn order_lines(
    order: &str,
    lines: &[(&str, EvalValue, EvalValue, EvalValue, EvalValue)],
) -> Vec<ClaimInstance> {
    let mut claims = vec![claim_instance("Order", &[subj(order)])];
    for (line, q, price, d, floor) in lines {
        claims.push(claim_instance(
            "SalesLine",
            &[subj(line), subj(order), subj("part"), q.clone()],
        ));
        claims.push(claim_instance(
            "LinePrice",
            &[subj(line), price.clone(), subj("usd"), d.clone()],
        ));
        claims.push(claim_instance("LineGuard", &[subj(line), floor.clone()]));
    }
    claims
}

/// The live view's own text for one column of one key.
async fn raw(
    pool: &PgPool,
    view: &str,
    column: &str,
    order: &str,
) -> (Option<String>, Option<String>) {
    // Safe: identifiers are this test's constants.
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {column}::text, _morpholog_error FROM {SCHEMA}.{view} WHERE \"order\" = $1"
    )))
    .bind(order)
    .fetch_one(pool)
    .await
    .unwrap();
    (row.try_get(0).unwrap(), row.try_get(1).unwrap())
}

/// An order total computed per line is the kernel's to the last digit,
/// a non-terminating division rounded per row as the kernel rounds it.
/// The kernel normalises a sum's total, so the view's text is compared
/// with its trailing zeros trimmed: that drops no significant digit.
#[tokio::test]
async fn a_computed_target_is_the_kernels_figure() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(TOTALS).unwrap();
    let validated = program.validated().unwrap();
    let state = State::from_claims(order_lines(
        "o1",
        &[
            (
                "l1",
                dec(3),
                dec(10),
                morpholog_test_support::dec_str("12.5"),
                dec(0),
            ),
            ("l2", dec(2), dec(7), dec(5), dec(0)),
        ],
    ));
    assert_eq!(agree(&pool, &validated, &state, "totals built").await, 4);
    for (view, column, predicate, expected) in [
        ("order_total", "total", "OrderTotal", "39.55"),
        ("order_third", "third", "OrderThird", "5.6667"),
        ("guarded_ratio", "ratio", "GuardedRatio", "0.64"),
        ("order_net", "net", "OrderNet", "39.55"),
    ] {
        let rows = validated
            .enumerate_derived(predicate, &state)
            .unwrap()
            .unwrap();
        let EvalValue::Decimal(kernel) = &rows[0].args[1] else {
            panic!("{predicate}: {rows:?}");
        };
        assert_eq!(kernel.to_string(), expected, "{predicate}");
        let (text, error) = raw(&pool, view, column, "o1").await;
        assert_eq!(error, None, "{predicate}");
        let live: rust_decimal::Decimal = text.unwrap().parse().unwrap();
        assert_eq!(live.normalize().to_string(), expected, "{predicate}");
    }
}

/// No line, one line and three, for each figure of a value from outside
/// the lines.
#[tokio::test]
async fn a_figure_of_a_value_from_outside_its_body_is_the_kernels() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(OUTSIDE).unwrap();
    let validated = program.validated().unwrap();
    for lines in [0, 1, 3] {
        let mut claims = vec![claim_instance(
            "Order",
            &[subj("o"), dec(10), held_in("4", "EUR")],
        )];
        claims.extend(
            (0..lines).map(|l| claim_instance("Line", &[subj("o"), subj(&format!("l{l}"))])),
        );
        let state = State::from_claims(claims);
        assert_eq!(
            agree(&pool, &validated, &state, &format!("{lines} lines")).await,
            7
        );
    }
    let total = |predicate| live_rows(&pool, &validated, predicate);
    assert_eq!(total("Plain").await[0].0, ["o", "10", "30"]);
    assert_eq!(total("Doubled").await[0].0, ["o", "10", "60"]);
}

/// The figure is the kernel's whichever branch frees the order, or none.
#[tokio::test]
async fn a_figure_chosen_by_an_or_that_compares_a_sum_is_the_kernels() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(WAIVED).unwrap();
    let validated = program.validated().unwrap();
    let mut claims = vec![claim_instance("Waived", &[subj("waived")])];
    for (order, amount) in [
        ("empty", None),
        ("small", Some(99)),
        ("large", Some(100)),
        ("waived", Some(100)),
    ] {
        claims.push(claim_instance("Order", &[subj(order)]));
        claims.extend(amount.map(|a| claim_instance("Line", &[subj(order), dec(a)])));
    }
    let state = State::from_claims(claims);
    assert_eq!(agree(&pool, &validated, &state, "fees").await, 1);
    let mut fees: Vec<Vec<String>> = live_rows(&pool, &validated, "Fee")
        .await
        .into_iter()
        .map(|row| row.0)
        .collect();
    fees.sort();
    assert_eq!(
        fees,
        [
            ["empty", "0"],
            ["large", "5"],
            ["small", "0"],
            ["waived", "0"]
        ]
    );
}

/// Where the kernel cannot compute a row's target, the view names
/// `value` for that order alone: a zero divisor, an operand of another
/// kind. A product past the decimal range is exact, so a total that is
/// no decimal, from such a product or from rows that are each in range,
/// is `sum_range`. A body that raises on one line
/// outranks a target that raises on another, as the kernel finds the
/// body's matches before it computes a target: `scope`.
#[tokio::test]
async fn a_computed_target_that_raises_names_why() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(TOTALS).unwrap();
    let validated = program.validated().unwrap();
    let huge = morpholog_test_support::dec_str("50000000000000000000000000000");
    let max = morpholog_test_support::dec_str("79228162514264337593543950335");
    let cases: Vec<(&str, Vec<ClaimInstance>, &str, &str, &str)> = vec![
        (
            "a zero divisor",
            order_lines("o", &[("l1", dec(3), dec(10), dec(0), dec(0))]),
            "guarded_ratio",
            "ratio",
            "value",
        ),
        (
            "a product no decimal holds",
            order_lines("o", &[("l1", max.clone(), dec(2), dec(0), dec(0))]),
            "order_total",
            "total",
            "sum_range",
        ),
        (
            "an operand of another kind",
            order_lines("o", &[("l1", dec(3), subj("ten"), dec(0), dec(0))]),
            "order_total",
            "total",
            "value",
        ),
        (
            "a product no decimal holds, through a definition",
            order_lines("o", &[("l1", max.clone(), dec(2), dec(0), dec(0))]),
            "order_net",
            "net",
            "sum_range",
        ),
        (
            "an operand of another kind, through a definition",
            order_lines("o", &[("l1", dec(3), subj("ten"), dec(0), dec(0))]),
            "order_net",
            "net",
            "value",
        ),
        (
            "a total past the range",
            order_lines(
                "o",
                &[
                    ("l1", huge.clone(), dec(1), dec(0), dec(0)),
                    ("l2", huge, dec(1), dec(0), dec(0)),
                ],
            ),
            "order_total",
            "total",
            "sum_range",
        ),
        (
            "a raising body beside a raising target",
            order_lines(
                "o",
                &[
                    ("l1", dec(3), dec(10), dec(5), subj("no_floor")),
                    ("l2", dec(3), dec(10), dec(0), dec(0)),
                ],
            ),
            "guarded_ratio",
            "ratio",
            "scope",
        ),
    ];
    for (label, claims, view, column, class) in cases {
        let state = State::from_claims(claims);
        let predicate = match view {
            "order_total" => "OrderTotal",
            "order_net" => "OrderNet",
            _ => "GuardedRatio",
        };
        assert!(
            validated.enumerate_derived(predicate, &state).is_err(),
            "{label}: the kernel raises"
        );
        assert_eq!(agree(&pool, &validated, &state, label).await, 4);
        let (text, error) = raw(&pool, view, column, "o").await;
        assert_eq!((text, error.as_deref()), (None, Some(class)), "{label}");
    }
}

/// One part's claims, small amounts and now and then one of another
/// kind.
fn part_claims(dice: &mut Dice, part: &str) -> Vec<ClaimInstance> {
    let amount = |dice: &mut Dice| match dice.roll(9) {
        0 => subj("plenty"),
        n => dec(i64::try_from(n).unwrap() - 3),
    };
    let side = |dice: &mut Dice, a: &str, b: &str| subj(if dice.roll(2) == 0 { a } else { b });
    let mut claims = vec![claim_instance("Part", &[subj(part)])];
    for i in 0..dice.roll(4) {
        let item = subj(&format!("{part}{i}"));
        let quantity = amount(dice);
        claims.push(claim_instance(
            "Item",
            &[item.clone(), subj(part), quantity],
        ));
        if dice.roll(4) == 0 {
            claims.push(claim_instance("Held", &[item]));
        }
    }
    for i in 0..dice.roll(3) {
        let item = subj(&format!("{part}x{i}"));
        let quantity = amount(dice);
        claims.push(claim_instance("Allocated", &[item, subj(part), quantity]));
    }
    for _ in 0..dice.roll(3) {
        let (side, level) = (side(dice, "above", "below"), amount(dice));
        claims.push(claim_instance("Limit", &[subj(part), side, level]));
    }
    for i in 0..dice.roll(3) {
        let side = side(dice, "in", "out");
        let owed = match dice.roll(7) {
            0 => held_in("4", "EUR"),
            _ => held_in(&format!("{}", i + 2), "GBP"),
        };
        claims.push(claim_instance("Owed", &[subj(part), side, owed]));
    }
    claims
}

/// A calculation is the kernel's, or its row names `value`, part by part;
/// a choice alone names its test's own failure.
/// The kernel is asked about each part alone, where it fails exactly when
/// that part's figure cannot be computed, and the view about both at once.
#[tokio::test]
async fn a_calculation_over_comparing_conditions_fails_its_own_key_alone() {
    const FIGURES: [(&str, &str); 8] = [
        ("Available", "value"),
        ("Average", "value"),
        ("Score", "value"),
        ("Chosen", "value"),
        ("Agreed", "value"),
        ("Due", "value"),
        ("Settled", "value"),
        ("Standing", "scope"),
    ];
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(CALCULATIONS).unwrap();
    let validated = program.validated().unwrap();
    assert_eq!(apply(&pool, &validated).await.expect("live").len(), 8);
    let mut seen = std::collections::BTreeMap::from(FIGURES.map(|(f, _)| (f, (0, 0))));
    for n in 0..200 {
        let mut dice = Dice(n);
        let parts = ["a", "b"].map(|part| {
            let mut claims = part_claims(&mut dice, part);
            claims.sort_by_key(|c| format!("{c:?}"));
            claims.dedup();
            State::from_claims(claims)
        });
        crate::testing::reset_database(&pool).await.unwrap();
        seed(
            &pool,
            &parts
                .iter()
                .flat_map(|p| p.claims().to_vec())
                .collect::<Vec<_>>(),
        )
        .await;
        for (figure, class) in FIGURES {
            let live = live_rows(&pool, &validated, figure).await;
            assert_eq!(live.len(), 2, "state {n}: {figure}");
            for (part, state) in ["a", "b"].iter().zip(&parts) {
                let shown = live.iter().find(|(cells, _)| cells[0] == *part).unwrap();
                let counts = seen.get_mut(figure).unwrap();
                match validated.enumerate_derived(figure, state) {
                    Ok(rows) => {
                        counts.0 += 1;
                        assert_eq!(
                            *shown,
                            kernel_rows(&rows.expect("declared"))[0],
                            "state {n}: {figure} of {part}"
                        );
                    }
                    Err(e) => {
                        counts.1 += 1;
                        let failed = (
                            vec![(*part).to_string(), "NULL".to_string()],
                            Some(class.to_string()),
                        );
                        assert_eq!(*shown, failed, "state {n}: {figure} of {part}: {e}");
                    }
                }
            }
        }
    }
    for (figure, (computed, failed)) in seen {
        assert!(
            computed > 50 && failed > 50,
            "{figure}: {computed} computed, {failed} failed"
        );
    }
}

/// The cases a calculation could get wrong quietly, each against the
/// kernel and against the figure worked out by hand: a branch not chosen
/// that would fail, a third that only times three is a decimal again, and
/// a choice inside a choice where one branch holds another currency.
#[tokio::test]
async fn a_calculation_keeps_an_unchosen_failure_and_an_exact_third_out_of_its_figure() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(CALCULATIONS).unwrap();
    let validated = program.validated().unwrap();
    assert!(apply(&pool, &validated).await.is_some(), "renders live");
    let part = || claim_instance("Part", &[subj("p")]);
    let item = |i: &str, q| claim_instance("Item", &[subj(i), subj("p"), q]);
    let owed =
        |side: &str, a, unit| claim_instance("Owed", &[subj("p"), subj(side), held_in(a, unit)]);
    // Six is above one, so the first choice is taken.
    let over = || {
        vec![
            part(),
            item("i", dec(6)),
            claim_instance("Limit", &[subj("p"), subj("above"), dec(1)]),
        ]
    };
    let with = |mut claims: Vec<ClaimInstance>, more: Vec<ClaimInstance>| {
        claims.extend(more);
        claims
    };
    let cases: [(&str, &str, Vec<ClaimInstance>, Option<&str>); 7] = [
        (
            "the stock not chosen holds no number",
            "Chosen",
            vec![
                part(),
                item("i", subj("plenty")),
                claim_instance("Allocated", &[subj("x"), subj("p"), dec(2)]),
            ],
            Some("3"),
        ),
        (
            "ten thirds, three times",
            "Average",
            vec![
                part(),
                item("i", dec(1)),
                item("j", dec(4)),
                item("k", dec(5)),
            ],
            Some("10"),
        ),
        (
            "the third inside two choices",
            "Settled",
            with(over(), vec![owed("in", "10", "GBP")]),
            Some("9"),
        ),
        (
            "euros where neither choice looks",
            "Settled",
            with(
                over(),
                vec![owed("in", "10", "GBP"), owed("out", "4", "EUR")],
            ),
            Some("9"),
        ),
        (
            "the inner choice not taken",
            "Settled",
            with(over(), vec![owed("in", "1", "GBP")]),
            Some("1"),
        ),
        (
            "euros in the branch not chosen, at the outer choice",
            "Settled",
            vec![part(), owed("in", "4", "EUR"), owed("out", "5", "GBP")],
            Some("4"),
        ),
        (
            "euros in the branch chosen",
            "Settled",
            with(over(), vec![owed("in", "10", "EUR")]),
            None,
        ),
    ];
    for (case, figure, claims, expected) in cases {
        crate::testing::reset_database(&pool).await.unwrap();
        seed(&pool, &claims).await;
        let shown = live_rows(&pool, &validated, figure).await;
        let wanted = match expected {
            Some(value) => (vec!["p".to_string(), value.to_string()], None),
            None => (
                vec!["p".to_string(), "NULL".to_string()],
                Some("value".to_string()),
            ),
        };
        assert_eq!(shown, std::slice::from_ref(&wanted), "{case}");
        match validated.enumerate_derived(figure, &State::from_claims(claims)) {
            Ok(rows) => assert_eq!(kernel_rows(&rows.expect("declared")), [wanted], "{case}"),
            Err(e) => assert!(expected.is_none(), "{case}: {e}"),
        }
    }
}

/// A target that brings in an aggregate of its own is refused by name,
/// not rendered, written out or inside a called definition: the per-row
/// scope has no place for it.
#[test]
fn a_computed_target_with_its_own_aggregate_is_refused() {
    for target in ["q * sum(1 | Order(o))", "weight(q)"] {
        let program = morpholog_surface::parse_program(&format!(
            "program nested
predicate Order(order: Subject)
predicate SalesLine(line: Subject, order: Subject, quantity: Decimal)
predicate Weighted(order: Subject, total: Decimal)
define weight(x) = (x * sum(1 | Order(o)))
derived Weighted(order):
    over Order(order: order)
    value total = sum({target} | SalesLine(l, order, q))
"
        ))
        .unwrap();
        let validated = program.validated().unwrap();
        let Err(refused) = render_views(
            &validated,
            SCHEMA,
            &format!("sha256:{}", "0".repeat(64)),
            &Default::default(),
            false,
        ) else {
            panic!("{target}: a nested aggregate in a target renders");
        };
        let text = format!("{refused:?}");
        assert!(
            text.contains("a computed target with an aggregate of its own"),
            "{target}: {text}"
        );
    }
}

/// Two refusals say what to write instead (#1010). The form each names
/// renders live, and gives the figures the kernel gives the refused one.
/// An order open twice over counts once, and a line whose receipts are in
/// full is left out.
#[tokio::test]
async fn the_form_a_refusal_names_gives_the_refused_figures() {
    let pool = test_pool().await;
    let programme = |short: &str, open: &str| {
        morpholog_surface::parse_program(&format!(
            "program respelled
predicate Part(part: Subject)
predicate Line(line: Subject, part: Subject, quantity: Decimal)
predicate Receipt(id: Subject, line: Subject, quantity: Decimal)
predicate Order(order: Subject)
predicate Status(order: Subject, status: Subject, note: Subject)
predicate Short(part: Subject, quantity: Decimal)
predicate Open(order: Subject, open: Decimal)
define received(line) = (sum(r | Receipt(_, line, r)))
define short(part, line, q): Line(line, part, q) and received(line) < q
define is_open(order): Status(order, #open, _)
derived Short(part):
    over Part(part)
    value quantity = {short}
derived Open(order):
    over Order(order)
    value open = {open}
"
        ))
        .unwrap()
    };
    let refused = programme("sum(q | short(part, line, q))", "sum(1 | is_open(order))");
    let refused = refused.validated().unwrap();
    let Err(reasons) = render_views(
        &refused,
        SCHEMA,
        &format!("sha256:{}", "0".repeat(64)),
        &Default::default(),
        false,
    ) else {
        panic!("both figures are outside the fragment");
    };
    let reasons: Vec<String> = reasons.iter().map(ToString::to_string).collect();
    assert_eq!(reasons.len(), 2, "{reasons:?}");
    assert!(
        reasons[0].contains("write the claim that supplies them first and the call after it"),
        "{reasons:?}"
    );
    assert!(
        reasons[1].contains("write `if(<condition>, <value>, 0)`"),
        "{reasons:?}"
    );

    let named = programme(
        "sum(q | Line(line, part, q) and short(part, line, q))",
        "if(is_open(order), 1, 0)",
    );
    let named = named.validated().unwrap();
    let state = State::from_claims(vec![
        claim_instance("Part", &[subj("p")]),
        claim_instance("Line", &[subj("l1"), subj("p"), dec(5)]),
        claim_instance("Line", &[subj("l2"), subj("p"), dec(5)]),
        claim_instance("Line", &[subj("l3"), subj("p"), dec(7)]),
        claim_instance("Receipt", &[subj("r1"), subj("l1"), dec(2)]),
        claim_instance("Receipt", &[subj("r2"), subj("l3"), dec(7)]),
        claim_instance("Order", &[subj("a")]),
        claim_instance("Order", &[subj("b")]),
        claim_instance("Status", &[subj("a"), subj("open"), subj("first")]),
        claim_instance("Status", &[subj("a"), subj("open"), subj("second")]),
        claim_instance("Status", &[subj("a"), subj("held"), subj("third")]),
        claim_instance("Status", &[subj("b"), subj("held"), subj("first")]),
    ]);
    assert_eq!(agree(&pool, &named, &state, "respelled").await, 2);
    for (predicate, figures) in [
        ("Short", vec![vec!["p", "10"]]),
        ("Open", vec![vec!["a", "1"], vec!["b", "0"]]),
    ] {
        let mut rows = kernel_rows(
            &refused
                .enumerate_derived(predicate, &state)
                .unwrap()
                .unwrap(),
        );
        rows.sort();
        let figures: Vec<(Vec<String>, Option<String>)> = figures
            .into_iter()
            .map(|row| (row.into_iter().map(str::to_string).collect(), None))
            .collect();
        assert_eq!(rows, figures, "{predicate}: the refused form");
        let mut live = live_rows(&pool, &named, predicate).await;
        live.sort();
        assert_eq!(live, figures, "{predicate}: the form the refusal names");
    }
}

/// A quantity stored where a decimal is declared is the attack: no
/// admission puts it there, a direct write can. The kernel's arithmetic
/// keeps its unit, so the row's target is a quantity, which a decimal
/// column cannot hold: the view names `value` for that order rather than
/// summing the bare amount. A quantity over one of the same unit is a
/// bare decimal, so that row computes as the kernel's figure. A value
/// definition's call is the same arithmetic under its arguments.
#[tokio::test]
async fn a_computed_target_that_carries_a_unit_is_not_summed_as_a_decimal() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(
        "program quantities
predicate Order(order: Subject)
predicate Line(line: Subject, order: Subject, quantity: Decimal, price: Decimal)
predicate Weighted(order: Subject, total: Decimal)
predicate Size(order: Subject, total: Decimal)
predicate Ratio(order: Subject, total: Decimal)
predicate Scaled(order: Subject, total: Decimal)
define scaled(x, y) = (x * y)
derived Weighted(order):
    over Order(order: order)
    value total = sum(q * p | Line(l, order, q, p))
derived Size(order):
    over Order(order: order)
    value total = sum(abs(q) | Line(l, order, q, p))
derived Ratio(order):
    over Order(order: order)
    value total = sum(q / p | Line(l, order, q, p))
derived Scaled(order):
    over Order(order: order)
    value total = sum(scaled(q, p) | Line(l, order, q, p))
",
    )
    .unwrap();
    let validated = program.validated().unwrap();
    let kg = |amount: &str| morpholog_test_support::qty(amount, "kg");
    let lines = |q: EvalValue, p: EvalValue| {
        State::from_claims(vec![
            claim_instance("Order", &[subj("o")]),
            claim_instance("Line", &[subj("l1"), subj("o"), q, p]),
        ])
    };
    let reseed = async |state: &State| {
        apply(&pool, &validated).await.unwrap();
        crate::testing::reset_database(&pool).await.unwrap();
        seed(&pool, &state.claims().to_vec()).await;
    };

    let state = lines(kg("-3"), dec(2));
    reseed(&state).await;
    for (predicate, view, kernel) in [
        ("Weighted", "weighted", "-6"),
        ("Size", "size", "3"),
        ("Scaled", "scaled", "-6"),
    ] {
        let rows = validated
            .enumerate_derived(predicate, &state)
            .unwrap()
            .unwrap();
        assert_eq!(
            rows[0].args[1],
            kg(kernel),
            "{predicate}: the kernel keeps the unit"
        );
        let (text, error) = raw(&pool, view, "total", "o").await;
        assert_eq!(
            (text, error.as_deref()),
            (None, Some("value")),
            "{predicate}"
        );
    }

    let state = lines(kg("6"), kg("2"));
    reseed(&state).await;
    let rows = validated
        .enumerate_derived("Ratio", &state)
        .unwrap()
        .unwrap();
    assert_eq!(rows[0].args[1], dec(3), "kg over kg is a bare decimal");
    let (text, error) = raw(&pool, "ratio", "total", "o").await;
    assert_eq!(error, None);
    let live: rust_decimal::Decimal = text.unwrap().parse().unwrap();
    assert_eq!(live.normalize().to_string(), "3");
}

/// A key spelt two ways is one key: a decimal at two scales is one level,
/// in the kernel and in the view, though its column leads the view's
/// `DISTINCT ON`. A key holding a value of another kind than it declares
/// shows NULL, as a history view's field does, so its two spellings are
/// one row too; a key of any kind keeps the value key alone.
#[tokio::test]
async fn a_key_spelt_two_ways_is_one_row() {
    let pool = test_pool().await;
    let one = morpholog_test_support::dec_str("1.0");
    let one_again = morpholog_test_support::dec_str("1.00");
    let keyed = morpholog_surface::parse_program(KEYED).unwrap();
    let keyed_v = keyed.validated().unwrap();
    let state = State::from_claims(vec![
        claim_instance("Offer", &[one.clone(), dec(2)]),
        claim_instance("Offer", &[one_again.clone(), dec(3)]),
        claim_instance("Offer", &[dec(2), dec(1)]),
    ]);
    assert_eq!(agree(&pool, &keyed_v, &state, "keyed built").await, 2);
    let levels = live_rows(&pool, &keyed_v, "AtLevel").await;
    assert_eq!(levels.len(), 2, "{levels:?}");

    let any = morpholog_surface::parse_program(ANY_KEYED).unwrap();
    let any_v = any.validated().unwrap();
    let state = State::from_claims(vec![
        claim_instance("Tag", std::slice::from_ref(&one)),
        claim_instance("Tag", std::slice::from_ref(&one_again)),
        claim_instance("Tag", &[subj("t")]),
        claim_instance("Mark", &[one.clone(), subj("a")]),
        claim_instance("Mark", &[one_again.clone(), subj("b")]),
        claim_instance("Mark", &[subj("t"), subj("a")]),
        // Built, not admitted: as a deployment holds them from before
        // admission held each claim to its declared kinds.
        claim_instance("Source", std::slice::from_ref(&one)),
        claim_instance("Source", std::slice::from_ref(&one_again)),
        claim_instance("Source", &[subj("t")]),
        claim_instance("Basket", &[coll(vec![one.clone()])]),
        claim_instance("Basket", &[coll(vec![one_again.clone()])]),
        claim_instance("Basket", &[coll(vec![subj("t")])]),
    ]);
    apply(&pool, &any_v).await.expect("the view renders");
    crate::testing::reset_database(&pool).await.unwrap();
    seed(&pool, &state.claims().to_vec()).await;
    for predicate in ["FromSource", "Tagged", "Baskets", "Named", "Marked"] {
        let kernel = any_v.enumerate_derived(predicate, &state).unwrap().unwrap();
        let mut live = live_rows(&pool, &any_v, predicate).await;
        assert_eq!((live.len(), kernel.len()), (2, 2), "{predicate}: {live:?}");
        if !["Tagged", "Baskets"].contains(&predicate) {
            live.sort();
            assert_eq!(live[0].0, ["NULL"], "{predicate}: {live:?}");
        }
    }
}

/// A read of one key computes that key alone (#895): the filter on the
/// key column reaches the scan of the domain, below the step that keeps
/// one row per key, rather than waiting for every key to be computed.
#[tokio::test]
async fn a_read_of_one_key_filters_the_domains_scan() {
    let pool = test_pool().await;
    let keyed = morpholog_surface::parse_program(KEYED).unwrap();
    let keyed_v = keyed.validated().unwrap();
    let mut claims = Vec::new();
    for i in 0..50 {
        claims.push(claim_instance("Order", &[subj(&format!("o{i}")), dec(10)]));
        claims.push(claim_instance(
            "Fill",
            &[subj(&format!("f{i}")), subj(&format!("o{i}")), dec(1)],
        ));
    }
    let state = State::from_claims(claims);
    assert_eq!(agree(&pool, &keyed_v, &state, "keyed seek").await, 2);
    let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (FORMAT JSON) SELECT * FROM {SCHEMA}.filled WHERE \"order\" = 'o7'"
    )))
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut scans = Vec::new();
    domain_scans(&plan[0]["Plan"], &mut scans);
    assert_eq!(scans.len(), 1, "one scan of the domain: {plan}");
    assert!(
        scans[0].contains("'o7'"),
        "the key filter reaches the domain's scan: {plan}"
    );
}

/// The filter and index condition of every plan node that scans the
/// domain's claims, `t0`.
fn domain_scans(node: &serde_json::Value, out: &mut Vec<String>) {
    if node["Alias"] == "t0" {
        out.push(format!("{} {}", node["Filter"], node["Index Cond"]));
    }
    if let Some(children) = node["Plans"].as_array() {
        for child in children {
            domain_scans(child, out);
        }
    }
}

/// A live value through a quotient is the kernel's,
/// exactly. Kept rounded, it is the kernel's decimal; kept unrounded, it
/// fails where no decimal holds it; past the denominator budget it fails
/// in every order, though it totals zero. The attacker modelled writes
/// the shares and chooses the order they are stored in.
const EXACT: &str = "program exact_live
predicate Book(book: Subject)
predicate Share(share: Subject, book: Subject, num: Decimal, den: Decimal)
predicate Rounded(book: Subject, total: Decimal)
predicate Unrounded(book: Subject, total: Decimal)
derived Rounded(book):
    over Book(book: book)
    value total = round(sum(n / d | Share(s, book, n, d)), 0.0001)
derived Unrounded(book):
    over Book(book: book)
    value total = sum(n / d | Share(s, book, n, d))
transformation share(s, book, num: Decimal, den: Decimal):
    admit Share(s, book, num, den)
";

fn shares(book: &str, terms: &[(i64, i64)], prefix: &str) -> Vec<ClaimInstance> {
    let mut claims = vec![claim_instance("Book", &[subj(book)])];
    for (i, (n, d)) in terms.iter().enumerate() {
        claims.push(claim_instance(
            "Share",
            &[
                subj(&format!("{prefix}{i:05}")),
                subj(book),
                dec(*n),
                dec(*d),
            ],
        ));
    }
    claims
}

#[tokio::test]
async fn a_live_value_through_a_quotient_is_the_kernels_exactly() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(EXACT).unwrap();
    let validated = program.validated().unwrap();
    let primes: Vec<i64> = (2..4000)
        .filter(|n: &i64| (2..).take_while(|f: &i64| f * f <= *n).all(|f| n % f != 0))
        .collect();
    let grouped: Vec<(i64, i64)> = primes
        .iter()
        .map(|&p| (1, p))
        .chain(primes.iter().map(|&p| (-1, p)))
        .collect();
    let paired: Vec<(i64, i64)> = primes.iter().flat_map(|&p| [(1, p), (-1, p)]).collect();
    let mut reversed = grouped.clone();
    reversed.reverse();
    // (label, shares, Rounded, Unrounded): None where the row fails.
    type Case<'a> = (&'a str, Vec<(i64, i64)>, Option<&'a str>, Option<&'a str>);
    let cases: Vec<Case<'_>> = vec![
        ("thirds", vec![(1, 3), (1, 3), (1, 3)], Some("1"), Some("1")),
        ("a third", vec![(1, 3)], Some("0.3333"), None),
        ("seventeen thirds", vec![(17, 3)], Some("5.6667"), None),
        ("halves", vec![(1, 2), (1, 4)], Some("0.75"), Some("0.75")),
        ("a zero divisor", vec![(1, 3), (1, 0)], None, None),
        ("primes grouped", grouped, None, None),
        ("primes paired", paired, None, None),
        ("primes reversed", reversed, None, None),
    ];
    for (label, terms, rounded, unrounded) in cases {
        let state = State::from_claims(shares("b", &terms, "s"));
        assert_eq!(agree(&pool, &validated, &state, label).await, 2, "{label}");
        for (view, predicate, expected) in [
            ("rounded", "Rounded", rounded),
            ("unrounded", "Unrounded", unrounded),
        ] {
            let kernel = validated.enumerate_derived(predicate, &state);
            // Safe: identifiers are this test's constants.
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT total::text, _morpholog_error FROM {SCHEMA}.{view} WHERE book = $1"
            )))
            .bind("b")
            .fetch_one(&pool)
            .await;
            let (text, error): (Option<String>, Option<String>) = match &row {
                Ok(r) => (r.try_get(0).unwrap(), r.try_get(1).unwrap()),
                Err(e) => panic!("{label} {predicate}: {e}"),
            };
            match expected {
                Some(value) => {
                    let Ok(Some(rows)) = kernel else {
                        panic!("{label} {predicate}: kernel {kernel:?}");
                    };
                    let EvalValue::Decimal(k) = &rows[0].args[1] else {
                        panic!("{label} {predicate}: {rows:?}");
                    };
                    assert_eq!(k.normalize().to_string(), value, "{label} {predicate}");
                    assert_eq!(error, None, "{label} {predicate}");
                    let live: rust_decimal::Decimal = text.unwrap().parse().unwrap();
                    assert_eq!(live.normalize().to_string(), value, "{label} {predicate}");
                }
                None => {
                    assert!(kernel.is_err(), "{label} {predicate}: kernel {kernel:?}");
                    assert!(error.is_some(), "{label} {predicate}: live {text:?}");
                    assert_eq!(text, None, "{label} {predicate}");
                }
            }
        }
    }
}

/// A quotient compared, or passed to `abs`, `min` or `max`, in a live
/// view is the kernel's exact comparison, not one over a rounded decimal.
const COMPARED: &str = "program compared
predicate Book(book: Subject)
predicate Share(share: Subject, book: Subject, num: Decimal, den: Decimal)
predicate Large(book: Subject, total: Decimal)
predicate Third(book: Subject, total: Decimal)
predicate Other(book: Subject, total: Decimal)
predicate Small(book: Subject, total: Decimal)
predicate Least(book: Subject, total: Decimal)
predicate Most(book: Subject, total: Decimal)
predicate Spread(book: Subject, total: Decimal)
derived Large(book):
    over Book(book: book)
    value total = sum(n | Share(s, book, n, d) and n / d > 1)
derived Third(book):
    over Book(book: book)
    value total = sum(n | Share(s, book, n, d) and n / d = 2 / 6)
derived Other(book):
    over Book(book: book)
    value total = sum(n | Share(s, book, n, d) and n / d != 0.3333333333333333333333333333)
derived Small(book):
    over Book(book: book)
    value total = sum(n | Share(s, book, n, d) and abs(n / d) <= 1 / 3)
derived Least(book):
    over Book(book: book)
    value total = round(min(sum(n / d | Share(s, book, n, d)), 5 / 3), 0.0001)
derived Most(book):
    over Book(book: book)
    value total = round(max(sum(n / d | Share(s, book, n, d)), 1 / 7), 0.0001)
derived Spread(book):
    over Book(book: book)
    value total = round(abs(sum(n / d | Share(s, book, n, d))), 0.0001)
";

#[tokio::test]
async fn a_quotient_compared_in_a_live_view_is_the_kernels_exact_comparison() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(COMPARED).unwrap();
    let validated = program.validated().unwrap();
    let cases: Vec<(&str, Vec<(i64, i64)>)> = vec![
        ("a third", vec![(1, 3)]),
        ("a third written twice over", vec![(2, 6)]),
        ("minus a third", vec![(-1, 3)]),
        ("four thirds", vec![(4, 3)]),
        (
            "just past one",
            vec![(1_000_000_000_000_000_001, 1_000_000_000_000_000_000)],
        ),
        ("a seventh", vec![(1, 7)]),
        ("halves", vec![(1, 2), (1, 2)]),
        (
            "thirds summing past five thirds",
            vec![(1, 3), (4, 3), (1, 3)],
        ),
        ("a zero divisor", vec![(1, 3), (1, 0)]),
        ("none", vec![]),
    ];
    for (label, terms) in cases {
        let state = State::from_claims(shares("b", &terms, "s"));
        assert_eq!(agree(&pool, &validated, &state, label).await, 7, "{label}");
    }
}

/// A live value whose intermediate leaves the decimal
/// range and comes back is the kernel's. A live view has no kernel to
/// hand the binding to, so the SQL itself must keep the exact value.
const CANCELLING: &str = "program cancelling
predicate Book(book: Subject)
predicate Amount(a: Subject, book: Subject, v: Decimal)
predicate Back(book: Subject, total: Decimal)
predicate Halved(book: Subject, total: Decimal)
predicate Adjusted(book: Subject, total: Decimal)
predicate Past(book: Subject, total: Decimal)
derived Back(book):
    over Book(book: book)
    value total = (sum(v | Amount(a, book, v)) + 1) - 1
derived Halved(book):
    over Book(book: book)
    value total = (sum(v | Amount(a, book, v)) * 2) / 2
derived Adjusted(book):
    over Book(book: book)
    value total = sum(v | Amount(a, book, v)) - 79228162514264337593543950335
derived Past(book):
    over Book(book: book)
    value total = sum(v | Amount(a, book, v)) + 1
transformation amount(a, book, v: Decimal):
    admit Amount(a, book, v)
";

#[tokio::test]
async fn a_live_value_leaving_the_decimal_range_and_coming_back_is_the_kernels() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(CANCELLING).unwrap();
    let validated = program.validated().unwrap();
    let max = "79228162514264337593543950335";
    // One MAX: back to MAX, halved back to MAX, adjusted to 0, and MAX + 1
    // kept is no decimal. Two MAX: the sum itself leaves the range.
    type Case<'a> = (&'a str, Vec<&'a str>, [Option<&'a str>; 4]);
    let cases: Vec<Case<'_>> = vec![
        (
            "one max",
            vec![max],
            [Some(max), Some(max), Some("0"), None],
        ),
        ("two max", vec![max, max], [None, None, Some(max), None]),
    ];
    for (label, amounts, expected) in cases {
        let mut claims = vec![claim_instance("Book", &[subj("b")])];
        for (i, v) in amounts.iter().enumerate() {
            claims.push(claim_instance(
                "Amount",
                &[
                    subj(&format!("a{i}")),
                    subj("b"),
                    morpholog_test_support::dec_str(v),
                ],
            ));
        }
        let state = State::from_claims(claims);
        assert_eq!(agree(&pool, &validated, &state, label).await, 4, "{label}");
        for (predicate, want) in ["Back", "Halved", "Adjusted", "Past"]
            .into_iter()
            .zip(expected)
        {
            assert_total(&pool, &validated, &state, label, predicate, want).await;
        }
    }
}

/// A live `round` is the kernel's exact nearest multiple,
/// a decimal or not; only the value kept must be a decimal.
const ROUNDED: &str = "program rounded
predicate Book(book: Subject)
predicate Amount(a: Subject, book: Subject, v: Decimal)
predicate Tenths(book: Subject, total: Decimal)
predicate Thirds(book: Subject, total: Decimal)
predicate Kept(book: Subject, total: Decimal)
derived Tenths(book):
    over Book(book: book)
    value total = round(sum(v | Amount(a, book, v)) * 10 + 1, 5) / 10
derived Thirds(book):
    over Book(book: book)
    value total = round(sum(v | Amount(a, book, v)) / 7, 1 / 3) * 3
derived Kept(book):
    over Book(book: book)
    value total = round(sum(v | Amount(a, book, v)) / 7, 1 / 3)
";

#[tokio::test]
async fn a_live_round_is_the_kernels_exact_multiple() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(ROUNDED).unwrap();
    let validated = program.validated().unwrap();
    let max = "79228162514264337593543950335";
    // (label, amount, [Tenths, Thirds, Kept]): None where the row fails.
    let cases: Vec<(&str, &str, [Option<&str>; 3])> = vec![
        (
            "the largest decimal",
            max,
            [
                Some(max),
                Some("33954926791827573254375978715"),
                Some("11318308930609191084791992905"),
            ],
        ),
        ("two", "2", [Some("2"), Some("1"), None]),
        ("three quarters", "0.75", [Some("1"), Some("0"), Some("0")]),
    ];
    for (label, amount, expected) in cases {
        let state = State::from_claims(vec![
            claim_instance("Book", &[subj("b")]),
            claim_instance(
                "Amount",
                &[
                    subj("a"),
                    subj("b"),
                    morpholog_test_support::dec_str(amount),
                ],
            ),
        ]);
        assert_eq!(agree(&pool, &validated, &state, label).await, 3, "{label}");
        for (predicate, want) in ["Tenths", "Thirds", "Kept"].into_iter().zip(expected) {
            let kernel = validated.enumerate_derived(predicate, &state);
            match want {
                Some(value) => {
                    let Ok(Some(rows)) = &kernel else {
                        panic!("{label} {predicate}: kernel {kernel:?}");
                    };
                    let EvalValue::Decimal(k) = &rows[0].args[1] else {
                        panic!("{label} {predicate}: {rows:?}");
                    };
                    assert_eq!(k.normalize().to_string(), value, "{label} {predicate}");
                }
                None => assert!(kernel.is_err(), "{label} {predicate}: kernel {kernel:?}"),
            }
        }
    }
}

/// A live view rounds a quantity by its own unit and keeps the unit, at
/// the halves either side of zero, by a quantum no decimal holds, and
/// fails the row where the quantum is not positive.
#[tokio::test]
async fn a_live_round_keeps_a_quantitys_unit() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(
        "program rounded_units
predicate Lot(lot: Subject, q: Decimal[MWh], step: Decimal[MWh])
predicate Plain(lot: Subject, q: Decimal[MWh], step: Decimal[MWh], r: Decimal[MWh])
predicate Thirds(lot: Subject, q: Decimal[MWh], step: Decimal[MWh], r: Decimal[MWh])
derived Plain(lot, q, step):
    over Lot(lot, q, step)
    value r = round(q, step)
derived Thirds(lot, q, step):
    over Lot(lot, q, step)
    value r = round(q / 3, step / 3) * 3
",
    )
    .unwrap();
    let validated = program.validated().unwrap();
    let mwh = |n: &str| morpholog_test_support::qty(n, "MWh");
    for (q, step, rounded) in [
        ("6.9", "2", Some("6")),
        ("5", "2", Some("6")),
        ("-5", "2", Some("-6")),
        ("0.125", "0.01", Some("0.13")),
        ("7", "0", None),
        ("7", "-2", None),
    ] {
        let label = format!("{q} by {step}");
        let lot = claim_instance("Lot", &[subj("l"), mwh(q), mwh(step)]);
        let state = State::from_claims(vec![lot]);
        assert_eq!(agree(&pool, &validated, &state, &label).await, 2, "{label}");
        for predicate in ["Plain", "Thirds"] {
            let kernel = validated.enumerate_derived(predicate, &state);
            match rounded {
                Some(want) => {
                    let rows = kernel.unwrap().unwrap();
                    assert_eq!(rows[0].args[3], mwh(want), "{label} {predicate}");
                }
                None => assert!(kernel.is_err(), "{label} {predicate}: {kernel:?}"),
            }
        }
    }
}

/// `x` multiplied by itself `n` times, as a balanced product so its depth
/// stays small.
fn power(x: &str, n: u32) -> String {
    if n == 1 {
        return x.to_string();
    }
    format!("({} * {})", power(x, n / 2), power(x, n - n / 2))
}

/// The 4096-bit budget in a live view is the kernel's, where the
/// value's size is not its magnitude. `1e-28` to the 45th has a
/// denominator past the budget though it is tiny; `1 + 1e-28` to the
/// 45th is near 1 with a numerator and a denominator past it; both pass
/// at the 44th. Multiplied by zero after the 45th, the value still
/// fails, as the kernel fails it. A sum of decimal terms each within the
/// budget fails when the terms' common denominator passes it: `2^-1260`
/// and `5^-1260` together need `10^1260` (4186 bits); at the 44th power,
/// `10^1232` (4093 bits) holds.
fn budgeted() -> String {
    let mut text = String::from(
        "program budgeted
predicate Book(book: Subject)
predicate Base(t: Subject, book: Subject, x: Decimal)
predicate Term(t: Subject, book: Subject, x: Decimal, s: Decimal)
predicate Back44(book: Subject, total: Decimal)
predicate Back45(book: Subject, total: Decimal)
predicate Above44(book: Subject, total: Decimal)
predicate Above45(book: Subject, total: Decimal)
predicate Within(book: Subject, total: Decimal)
predicate Over(book: Subject, total: Decimal)
",
    );
    for (name, n) in [("Back44", 44), ("Back45", 45)] {
        text.push_str(&format!(
            "derived {name}(book):\n    over Book(book: book)\n    value total = sum({} * 0 + 1 | Base(t, book, x))\n",
            power("x", n)
        ));
    }
    for (name, n) in [("Above44", 44), ("Above45", 45)] {
        text.push_str(&format!(
            "derived {name}(book):\n    over Book(book: book)\n    value total = sum(1 | Base(t, book, x) and {} > 0)\n",
            power("x", n)
        ));
    }
    for (name, n) in [("Within", 44), ("Over", 45)] {
        text.push_str(&format!(
            "derived {name}(book):\n    over Book(book: book)\n    value total = sum(s * {} | Term(t, book, x, s)) * 0 + 1\n",
            power("x", n)
        ));
    }
    text
}

#[tokio::test]
async fn a_live_value_past_the_budget_fails_as_the_kernel_fails_it() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(&budgeted()).unwrap();
    let validated = program.validated().unwrap();
    if let Err(e) = render_views(
        &validated,
        SCHEMA,
        &format!("sha256:{}", "0".repeat(64)),
        &Default::default(),
        false,
    ) {
        panic!("the live views must compile: {e:?}");
    }
    let base = |x: &str| {
        claim_instance(
            "Base",
            &[subj("t"), subj("b"), morpholog_test_support::dec_str(x)],
        )
    };
    let term = |t: &str, x: &str, s: &str| {
        claim_instance(
            "Term",
            &[
                subj(t),
                subj("b"),
                morpholog_test_support::dec_str(x),
                morpholog_test_support::dec_str(s),
            ],
        )
    };
    // 2^-28 and 5^-28, each a decimal of 28 places.
    let (half, fifth) = (
        "0.0000000037252902984619140625",
        "0.0000000000000000000268435456",
    );
    let views = ["Back44", "Back45", "Above44", "Above45", "Within", "Over"];
    type Case<'a> = (&'a str, Vec<ClaimInstance>, [Option<&'a str>; 6]);
    let cases: Vec<Case<'_>> = vec![
        (
            "tiny",
            vec![base("0.0000000000000000000000000001")],
            [Some("1"), None, Some("1"), None, Some("1"), Some("1")],
        ),
        (
            "near one",
            vec![base("1.0000000000000000000000000001")],
            [Some("1"), None, Some("1"), None, Some("1"), Some("1")],
        ),
        (
            "common denominator",
            vec![
                term("t1", half, "1"),
                term("t2", fifth, "1"),
                term("t3", fifth, "-1"),
            ],
            [Some("0"), Some("0"), Some("0"), Some("0"), Some("1"), None],
        ),
    ];
    for (label, claims, expected) in cases {
        let mut claims = claims;
        claims.push(claim_instance("Book", &[subj("b")]));
        let state = State::from_claims(claims);
        assert_eq!(agree(&pool, &validated, &state, label).await, 6, "{label}");
        for (predicate, want) in views.into_iter().zip(expected) {
            assert_total(&pool, &validated, &state, label, predicate, want).await;
        }
    }
}

/// The kernel's `total` for book `b` and its live view's: the same
/// decimal, or both fail.
async fn assert_total(
    pool: &PgPool,
    validated: &ValidatedProgram<'_>,
    state: &State,
    label: &str,
    predicate: &str,
    want: Option<&str>,
) {
    let kernel = validated.enumerate_derived(predicate, state);
    let view = predicate.to_lowercase();
    // Safe: identifiers are the tests' constants.
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT total::text, _morpholog_error FROM {SCHEMA}.{view} WHERE book = $1"
    )))
    .bind("b")
    .fetch_one(pool)
    .await
    .unwrap();
    let (text, error): (Option<String>, Option<String>) =
        (row.try_get(0).unwrap(), row.try_get(1).unwrap());
    match want {
        Some(value) => {
            let Ok(Some(rows)) = &kernel else {
                panic!("{label} {predicate}: kernel {kernel:?}");
            };
            let EvalValue::Decimal(k) = &rows[0].args[1] else {
                panic!("{label} {predicate}: {rows:?}");
            };
            assert_eq!(k.normalize().to_string(), value, "{label} {predicate}");
            assert_eq!(error, None, "{label} {predicate}: live {text:?}");
            let live: rust_decimal::Decimal = text.unwrap().parse().unwrap();
            assert_eq!(live.normalize().to_string(), value, "{label} {predicate}");
        }
        None => {
            assert!(kernel.is_err(), "{label} {predicate}: kernel {kernel:?}");
            assert!(error.is_some(), "{label} {predicate}: live {text:?}");
        }
    }
}

/// A sum's total is held to the budget as any value is. Terms of
/// `2^4095` each fit; two of them total `2^4096`, one bit past, and the
/// total fails before `* 0` or a subtraction could bring it back, as in
/// the kernel. At `2^4096 - 1` it holds, and terms that cancel to
/// within it hold whatever their partial totals.
const SUMMED: &str = "program summed
predicate Book(book: Subject)
predicate Term(t: Subject, book: Subject, x: Decimal, s: Decimal)
predicate Zeroed(book: Subject, total: Decimal)
predicate Cancelled(book: Subject, total: Decimal)
";

#[tokio::test]
async fn a_live_total_past_the_budget_fails_before_it_can_cancel() {
    let pool = test_pool().await;
    let term = format!("s * {}", power("x", 63));
    let text = format!(
        "{SUMMED}derived Zeroed(book):\n    over Book(book: book)\n    value total = sum({term} | Term(t, book, x, s)) * 0 + 1\n\
         derived Cancelled(book):\n    over Book(book: book)\n    value total = sum({term} | Term(t, book, x, s)) - sum({term} | Term(t, book, x, s)) + 1\n"
    );
    let program = morpholog_surface::parse_program(&text).unwrap();
    let validated = program.validated().unwrap();
    // `2^63 * (2^64)^63` is `2^4095`; `-1 * 1^63` is `-1`.
    let term = |t: &str, x: &str, s: &str| {
        claim_instance(
            "Term",
            &[
                subj(t),
                subj("b"),
                morpholog_test_support::dec_str(x),
                morpholog_test_support::dec_str(s),
            ],
        )
    };
    let (x, s) = ("18446744073709551616", "9223372036854775808");
    type Case<'a> = (&'a str, Vec<ClaimInstance>, Option<&'a str>);
    let cases: Vec<Case<'_>> = vec![
        ("one term", vec![term("t1", x, s)], Some("1")),
        (
            "at the budget",
            vec![term("t1", x, s), term("t2", x, s), term("t3", "1", "-1")],
            Some("1"),
        ),
        (
            "one bit past",
            vec![term("t1", x, s), term("t2", x, s)],
            None,
        ),
        (
            "cancelling",
            vec![
                term("t1", x, s),
                term("t2", x, s),
                term("t3", x, "-9223372036854775808"),
            ],
            Some("1"),
        ),
    ];
    for (label, claims, want) in cases {
        let mut claims = claims;
        claims.push(claim_instance("Book", &[subj("b")]));
        let state = State::from_claims(claims);
        assert_eq!(agree(&pool, &validated, &state, label).await, 2, "{label}");
        for predicate in ["Zeroed", "Cancelled"] {
            assert_total(&pool, &validated, &state, label, predicate, want).await;
        }
    }
}

/// Reads of one key (#985): figures that span the keys, a condition the
/// domain calls, and two domains whose answer for one key rests on the
/// others, a `not` met before the claim that binds the key and a sum that
/// ranges over a name the domain binds later.
const ONE_KEY: &str = "program one_key
predicate Trade(trade: Subject, book: Subject, day: Date, size: Decimal)
predicate Limit(book: Subject, level: Decimal)
predicate Halted(book: Subject)
predicate Share(book: Subject, size: Decimal, all: Decimal, above: Decimal)
predicate Recent(book: Subject, trade: Subject, level: Decimal)
predicate Untouched(book: Subject, size: Decimal)
predicate Quiet(book: Subject, trades: Decimal)
define recent(book, trade): Trade(trade, book, day, _) and day after @2026-01-01
derived Share(book):
    over Trade(_, book, _, _)
    value size = sum(s | Trade(_, book, _, s))
    value all = sum(s | Trade(_, _, _, s))
    value above = sum(1 | Limit(other, level) and Limit(book, mine) and level > mine)
derived Recent(book, trade):
    over recent(book, trade)
    value level = value Limit(book, _) default 0
derived Untouched(book):
    over not Halted(book) and Trade(_, book, _, _)
    value size = sum(s | Trade(_, book, _, s))
derived Quiet(book):
    over sum(1 | Halted(book)) < 2 and Trade(_, book, _, _)
    value trades = sum(1 | Trade(_, book, _, _))
transformation enter(trade, book, day: Date, size: Decimal):
    admit Trade(trade, book, day, size)
";

/// The filters to ask of a derived claim over `rows`: each key of some of
/// its rows alone, each whole row's keys together, and a value no row has.
fn one_key_filters(
    keys: usize,
    head: &[PredicateArgKind],
    rows: &[ClaimInstance],
) -> Vec<Vec<(usize, EvalValue)>> {
    let mut out = Vec::new();
    for row in rows.iter().take(4) {
        let each: Vec<(usize, EvalValue)> =
            row.args.iter().take(keys).cloned().enumerate().collect();
        out.extend(each.iter().map(|key| vec![key.clone()]));
        out.push(each);
        // A figure beside a key.
        out.push(vec![
            (0, row.args[0].clone()),
            (row.args.len() - 1, row.args[row.args.len() - 1].clone()),
        ]);
    }
    if matches!(head.first(), Some(PredicateArgKind::Subject)) {
        out.push(vec![(0, subj("nobody"))]);
    }
    out
}

/// A read of one key gives the rows the whole read gives and then drops,
/// and loads every claim they rest on (#985). Where the whole read fails,
/// the one key's read over the claims it loaded does what it does over all
/// of them, so nothing turns on what was left unloaded.
#[tokio::test]
async fn a_read_of_one_key_is_the_whole_read_filtered() {
    let pool = test_pool().await;
    let (mut keyed, mut whole, mut found, mut failed) = (0, 0, 0, 0);
    let mut programmes = programs();
    programmes.push(morpholog_surface::parse_program(ONE_KEY).unwrap());
    for program in programmes {
        let validated = program.validated().unwrap();
        for salt in 0..4u64 {
            if validated.as_program().derived_claims.is_empty() {
                continue;
            }
            let mut claims = sample_state(&program, 5, salt).claims().to_vec();
            claims.sort_by_key(|c| format!("{c:?}"));
            claims.dedup();
            let state = State::from_claims(claims.clone());
            crate::testing::reset_database(&pool).await.unwrap();
            seed(&pool, &claims).await;
            for derived in &validated.as_program().derived_claims {
                let name = derived.predicate.as_str();
                let label = format!("{} salt {salt}: {name}", program.name);
                let decl = validated.as_program().predicate(name).unwrap();
                let kinds: Vec<_> = decl.args.iter().map(|a| a.kind.clone()).collect();
                let all = validated.enumerate_derived(name, &state);
                // With no row to name a key by, the stored claims name some.
                let rows = match &all {
                    Ok(Some(rows)) if !rows.is_empty() => rows.clone(),
                    _ => claims
                        .iter()
                        .filter_map(|c| {
                            let first = c.args.first()?.clone();
                            Some(ClaimInstance {
                                predicate: derived.predicate.clone(),
                                args: vec![first; kinds.len()],
                            })
                        })
                        .take(4)
                        .collect(),
                };
                for filters in one_key_filters(derived.keys.len(), &kinds, &rows) {
                    let label = format!("{label} {filters:?}");
                    if validated.derived_read(name, &filters).is_some() {
                        keyed += 1;
                    } else {
                        whole += 1;
                    }
                    let here = validated.enumerate_derived_where(name, &state, &filters);
                    let loaded = crate::list_derived(&pool, &validated, name, &filters).await;
                    match (&here, &loaded) {
                        (Ok(here), Ok(loaded)) => {
                            assert_eq!(format!("{here:?}"), format!("{loaded:?}"), "{label}");
                        }
                        (Err(_), Err(_)) => {}
                        _ => {
                            panic!("{label}: over every claim {here:?}, over the loaded {loaded:?}")
                        }
                    }
                    if let Ok(Some(all)) = &all {
                        let kept: Vec<_> = all
                            .iter()
                            .filter(|r| filters.iter().all(|(i, v)| r.args[*i] == *v))
                            .cloned()
                            .collect();
                        found += kept.len();
                        assert_eq!(here.unwrap(), Some(kept), "{label}");
                    } else {
                        failed += 1;
                    }
                }
            }
        }
    }
    assert!(
        keyed > 300 && whole > 100 && found > 300 && failed > 20,
        "keyed {keyed}, whole {whole}, rows {found}, whole reads that fail {failed}"
    );
}

/// What a one-key read does about a failure elsewhere. A figure or a match
/// that fails under another key is not met; a total over every key meets
/// it; and where the keys cannot be told apart beforehand, every key is
/// matched, so a failure there is the read's, as it was.
#[tokio::test]
async fn a_read_of_one_key_fails_only_for_what_it_rests_on() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(ONE_KEY).unwrap();
    let validated = program.validated().unwrap();
    let day = EvalValue::Date("2026-03-01".parse().unwrap());
    let trade = |t: &str, book: &str, day: &EvalValue, size| {
        claim_instance("Trade", &[subj(t), subj(book), day.clone(), size])
    };
    let a = || vec![(0, subj("a"))];
    let read = async |claims: &[ClaimInstance], name: &str| {
        crate::testing::reset_database(&pool).await.unwrap();
        seed(&pool, claims).await;
        let one = crate::list_derived(&pool, &validated, name, &a()).await;
        let all = crate::list_derived(&pool, &validated, name, &[]).await;
        (one.map(|rows| rows.unwrap().len()).ok(), all.is_ok())
    };

    // A date that is no date, in book b.
    let odd_date = vec![
        trade("t1", "a", &day, dec(1)),
        trade("t2", "b", &subj("soon"), dec(1)),
    ];
    assert_eq!(read(&odd_date, "Recent").await, (Some(1), false));
    // A size that is no number, in book b: book a's share is of all sizes.
    let odd_size = vec![
        trade("t1", "a", &day, dec(1)),
        trade("t2", "b", &day, subj("large")),
    ];
    assert_eq!(read(&odd_size, "Share").await, (None, false));
    // Every book is matched here, and only book a's figure computed.
    assert_eq!(read(&odd_size, "Untouched").await, (Some(1), false));
    // The asked key's own failure is always met.
    let own = vec![trade("t1", "a", &subj("soon"), dec(1))];
    assert_eq!(read(&own, "Recent").await, (None, false));
    // `not Halted(book)` comes before any book is known, so one halted book
    // leaves no row for any; asked of book a alone it would leave one.
    let halted = vec![
        trade("t1", "a", &day, dec(1)),
        claim_instance("Halted", &[subj("b")]),
    ];
    assert!(validated.derived_read("Untouched", &a()).is_none());
    assert_eq!(read(&halted, "Untouched").await, (Some(0), true));
    let halted_twice = [halted, vec![claim_instance("Halted", &[subj("c")])]].concat();
    assert!(validated.derived_read("Quiet", &a()).is_none());
    assert_eq!(read(&halted_twice, "Quiet").await, (Some(0), true));
}

/// A decimal key is shown as it is stored, however it is asked for.
#[tokio::test]
async fn a_decimal_key_keeps_its_stored_spelling() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(KEYED).unwrap();
    let validated = program.validated().unwrap();
    let number = |text: &str| EvalValue::Decimal(text.parse().unwrap());
    crate::testing::reset_database(&pool).await.unwrap();
    seed(
        &pool,
        &[claim_instance("Offer", &[number("2.50"), number("7")])],
    )
    .await;
    let rows = crate::list_derived(&pool, &validated, "AtLevel", &[(0, number("2.5"))])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&rows[0].args[0]).unwrap(),
        serde_json::json!({"type": "decimal", "value": "2.50"})
    );
}
