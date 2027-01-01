# The surface syntax on one page

What a `.morph` file can say, each form once, inside programmes small
enough to read whole. Every block on this page is parsed, validated and
held lint-clean by a test, and the modelling claims the prose makes are
proposed through the kernel by a second one, so what it shows is what
the runtime does. What each form *means* is in
[runtime semantics](runtime-semantics.md); this page is for the hand that
is writing the file.

Three words first. A **claim** is a statement the record has accepted,
`Account(#acct_1, #alice, 100)`. A **transformation** is an act that proposes
claims to admit or retract. An **invariant** is a condition every
accepted change must leave true. Claims are admitted and retracted,
never edited: `admit` adds a claim, it does not update one.

## A programme

```morph
program sheet

-- Declarations: a claim's fields and their kinds; an intent is what
-- the outside world is asked to do after a commit; a constant is
-- written out in place before the rules take effect.
predicate Account(account: Subject, owner: Subject, balance: Decimal)
    unique by (account)
intent AccountOpened(account: Subject)
const opening_minimum = (100)

-- A rule: a condition every accepted change leaves true.
invariant accounts_open_in_credit:
    Account(a, _, balance) implies opening_minimum <= balance

-- An act: a gate on the state as it is, then the claims it proposes.
transformation open(account, owner, deposit):
    require not Account(account, _, _)
    admit Account(account, owner, deposit)
    emit AccountOpened(account)
```

A claim is replaced by retracting it and admitting another, never edited
in place; `rebalance` under declarations below shows the shape.

A programme is one file, or the files a `.parts` manifest lists in
order, read as one text; declarations, rules and acts may come in any
order. Only the first part holds `program`, and each part ends with a
newline, closes its parentheses, and starts with a declaration at
column 1. Comments start with `--`. Indentation is layout: a body is the
lines indented under its head, and parentheses switch layout off, so a
long expression may break across lines inside them.

Kinds: `Subject`, `Decimal`, `Bool`, `Date`, `Timestamp`, `Duration`,
`Collection`, `Any`, and a quantity `Decimal[USD]` whose unit is a label
of your own. A subject literal is `#name`; a variable is bare. `true` and
`false` are the `Bool` literals. A Bool is compared, never used as a
condition on its own: `require allow = true`.

## Acts: the statements, and what they read

```morph
program acts

predicate Desk(desk: Subject)
predicate Mandate(trader: Subject, desk: Subject, cap: Decimal)
    unique by (trader, desk)
predicate Order(order: Subject, trader: Subject, qty: Decimal)
    unique by (order)
    append only
predicate Flagged(order: Subject)
intent Placed(order: Subject)

transformation place(desk, qty):
    -- A gate: yes or no on the state as it is. It keeps none of what it
    -- matched, so name it, and read its bindings in the same line.
    require within_mandate: Mandate(actor, desk, cap) and 0 < qty and qty <= cap
    -- A lookup that must match exactly one claim, keeping its bindings.
    bind the_desk: Desk(desk)
    -- A value read from one claim; a computed value; a fresh identifier
    -- nobody chose.
    let cap = value Mandate(actor, desk, _)
    let half = min(qty, cap) / 2
    let order = new Subject()
    admit Order(order, actor, half)
    emit Placed(order)

transformation flag_all(orders):
    for o in orders:
        require Order(o, _, _)
        admit Flagged(o)

transformation flag_desk(desk):
    -- A loop over the claims a pattern matches: one pass per claim, in
    -- the order of the claims themselves, binding what the pattern
    -- leaves open for that pass alone. Nothing is passed in.
    for Mandate(trader, desk, _):
        for Order(order, trader, _):
            admit Flagged(order)

transformation place_or_flag(desk, qty):
    -- A test that chooses instead of refusing. The branch taken runs;
    -- the other does not, and a name bound in a branch stays in it.
    if Mandate(actor, desk, cap) and qty <= cap:
        admit Order(new Subject(), actor, qty)
    else:
        admit Flagged(new Subject())

transformation unflag(order, confirmed: Bool):
    -- A parameter may declare its kind. This flag reaches no claim, so
    -- nothing else would give it one for the schema and the client; the
    -- argument is held to the declaration before the act runs.
    require confirmed = true
    require Flagged(order)
    retract Flagged(order)

transformation place_all(desk, orders: Collection(id: Subject, qty: Decimal)):
    -- A parameter may declare its rows: the fields a caller sends for
    -- each. The loop takes a row apart by place, or by field name with
    -- `..` for the rest. A refusal inside says which row it was at.
    require within_mandate: Mandate(actor, desk, _)
    for (id, qty) in orders:
        require whole: qty % 1 = 0
        admit Order(id, actor, qty)
    for (id: placed, ..) in orders:
        require unflagged: not Flagged(placed)

transformation withdraw_mandate(trader, desk):
    -- A retract takes a pattern: name the key, elide the rest with `..`.
    -- Every claim that matches goes; none matching is a no-op, so the
    -- `require` is what refuses when there is nothing to withdraw.
    require held: Mandate(trader: trader, desk: desk, ..)
    retract Mandate(trader: trader, desk: desk, ..)
```

A subject that is only written down can be minted where it is used:
`admit Order(new Subject(), actor, half)` is the two lines above in one,
and reads as them, with a name of the parser's choosing. Only an `admit`
or `emit` argument takes it; a fresh subject matches nothing, so a
`bind`, `retract` or `require` names one with `let` first.

A computed value can be written there too: `admit Order(order, actor,
qty * 2)` reads as `let` of a generated name, then the `admit`. Give a
value a name of your own when the name explains it, or when it is used
twice. A `bind` or `retract` matches its arguments, so it takes no
computed value.

An `if` tests its condition as a `require` does, keeps nothing it
matched, and runs one block or the other. The `else:` block may be
left out. A `for` over a pattern runs its block once per claim the
pattern matches, as `for o in orders` runs it once per element, and
`for (id, qty) in orders` once per row of a parameter that declares its
rows. A gate
inside holds for every match. No match is no pass. Every statement
reads the state as it was when the act began: a claim admitted two
lines up is not visible to a `require` below it, and every branch and
every pass reads the same record. The rules
then judge the state the act proposes. `actor` is the identity supplied
with the proposal; the record can check what it may do against claims,
and who it really is must be settled at the integration boundary.

## Rules: the propositions

The forms: `implies`, `and`, `or`, `not`, `xor`, `forall x in source:
body` (the source a claim pattern, a collection, or a `periods(...)`
grid, with a bound on the window in a conjunct before it), `exists x:
body`, `pre(...)` for the state before the change,
`x in xs` for membership, `x in (#open, #held)` for one of a list
written out, and the comparators. `exists` names one
variable: in `exists r: Report(r, t, o) and ...` the pattern binds `t`
and `o` as well, because a claim pattern binds every free variable it
meets, so `exists r, t, o:` is not a form. A side of a `xor` may
not bind a name: bind it before, as in
`Order(o) implies (Paid(o) xor Shipped(o))`, or write `exists` or `_`
in the side. After an `or`, a name
bound in every branch is bound; one that only some branches bind may
not be matched again, so bind it in every branch or before the `or`.

A name means one thing across a rule only once a claim pattern has bound
it. `not`, `exists`, `forall`, `implies` and a `sum` keep the names they
bind to themselves. So `Shipped(o) implies Paid(o)` asks each shipped
order for its payment, and `not Paid(o) implies not Shipped(o)` does not:
its left side asks whether no order at all is paid for, and one payment
satisfies the rule for every order. `not (not Paid(o) and Shipped(o))`
and `not Shipped(o) or Paid(o)` go wrong the same way. Bind the name
first, on the left of the `implies`. `check` hints where two parts of a
rule only seem to share a name.

A rule may open with
`let` lines naming a figure, as `invoices_follow_signing` does under
dates below.

```morph
program rules

predicate Period(period: Subject, status: Subject)
    unique by (period)
predicate Entry(entry: Subject, period: Subject, amount: Decimal)
    unique by (entry)
    append only
predicate Outcome(entry: Subject, verdict: Subject)
    unique by (entry)
predicate Counter(counter: Subject, count: Decimal)
    unique by (counter)
predicate Allowed(verdicts: Collection)

transformation open_period(period):
    admit Period(period, #open)

-- Whether the period is open is checked at the moment of posting: a
-- gate. A rule saying no entry sits in a closed period would refuse
-- the closing of a period with entries lawfully posted while it was
-- open, which is the wrong question to ask of history.
transformation post(entry, period, amount):
    require Period(period, #open)
    admit Entry(entry, period, amount)

transformation close_period(period):
    require Period(period, #open)
    retract Period(period, #open)
    admit Period(period, #closed)

transformation decide(entry, verdict):
    require Entry(entry, _, _)
    admit Outcome(entry, verdict)

transformation count(counter, before, after):
    retract Counter(counter, before)
    admit Counter(counter, after)

transformation allow(verdicts):
    admit Allowed(verdicts)

invariant entries_are_positive:
    Entry(e, _, amount) implies 0 < amount < 1000000

-- A rule must describe a state the acts can reach: requiring a verdict
-- before a large entry may exist would leave `post` and `decide`
-- waiting on each other.
invariant outcomes_have_entries:
    Outcome(e, _) implies (exists amount: Entry(e, _, amount))

invariant one_verdict_or_the_other:
    Outcome(e, v) implies (v = #accepted xor v = #rejected)

invariant verdicts_are_allowed:
    Outcome(e, v) and Allowed(vs) implies v in vs

invariant every_allowed_verdict_is_a_symbol:
    Allowed(vs) implies (forall v in vs: v != #none)

invariant the_counter_only_rises:
    Counter(c, after) and pre(Counter(c, before)) implies before <= after
```

## Values

```morph
program values

predicate Rate(tariff: Subject, pence_per_kwh: Decimal)
    unique by (tariff)
predicate Reading(meter: Subject, reading: Subject, kwh: Decimal)
    unique by (reading)
predicate Line(line: Subject, meter: Subject, tariff: Subject, net: Decimal, source: Subject)
    unique by (line)
predicate Limit(account: Subject, cap: Decimal)
    unique by (account)
predicate Exposure(position: Subject, account: Subject, amount: Decimal)
    unique by (position)
predicate Sealed(lot: Subject, bidder: Subject, commitment: Subject)
predicate Bid(lot: Subject, bidder: Subject, amount: Decimal, salt: Subject)
predicate Delivery(org: Subject, delivery: Subject)

const penny = (0.01)

transformation register_rate(tariff, pence_per_kwh):
    require not Rate(tariff, _)
    admit Rate(tariff, pence_per_kwh)

transformation read_meter(meter, reading, kwh):
    admit Reading(meter, reading, kwh)

transformation set_limit(account, cap):
    require not Limit(account, _)
    admit Limit(account, cap)

transformation expose(position, account, amount):
    admit Exposure(position, account, amount)

transformation bill(line, meter, reading, tariff, net, source, proposed):
    -- A missing rate refuses the bill; `default` would bill at nothing.
    bind Rate(tariff, rate)
    let used = if(source = #meter, value Reading(meter, reading, _), proposed)
    require net = round(used * rate * penny, penny)
    admit Line(line, meter, tariff, net, source)

invariant exposure_within_limit:
    Limit(a, cap) implies sum(amount | Exposure(_, a, amount)) <= cap

-- A sum of nothing is zero; the largest of nothing is an error, so the
-- extremum is guarded by the exposure that makes it answerable.
invariant largest_position_within_limit:
    Limit(a, cap) and (exists p: Exposure(p, a, _)) implies max(amount | Exposure(_, a, amount)) <= cap

invariant exposure_is_bounded_either_way:
    Exposure(p, _, amount) implies abs(amount) <= 1000000 and min(amount, 0) <= 0

-- A reveal held to a commitment made before it: `digest` hashes its
-- arguments in order, each as the record stores it, so a bid revealed
-- as 100.0 opens an envelope sealed over 100. The first argument names
-- the protocol; the salt is the bidder's own.
invariant a_revealed_bid_hashes_to_its_commitment:
    Bid(lot, bidder, amount, salt) and Sealed(lot, bidder, commitment)
    implies digest(#sealed_bid_v1, lot, bidder, amount, salt) = commitment

-- A delivery named by its windows, sent in any order: `digest_set`
-- hashes the distinct rows of a list, each row with its fields in order.
transformation declare_delivery(org, delivery, windows: Collection(starts: Timestamp, ends: Timestamp)):
    require delivery_is_its_content: delivery = digest(#delivery_v1, org, digest_set(windows))
    admit Delivery(org, delivery)

transformation seal(lot, commitment):
    admit Sealed(lot, actor, commitment)

transformation reveal(lot, amount, salt):
    admit Bid(lot, actor, amount, salt)
```

Arithmetic is `+ - * / %` over decimals, same-unit quantities and the
date and time forms below; `-x` is `0 - x`, so `max(-100, score)` floors
a decimal. It is exact: `(1 / 3) * 3` is `1`. A value no decimal holds,
such as `1 / 3`, compares and sums like any number, but a claim, an
intent or a derived value keeps only a decimal, so round it there:
`round(total / 3, 0.01)`. `sum(target | body)` adds a target over every
binding of the body and is the typed zero when nothing matches, so
`count(body)` counts the bindings and `avg(target | body)` divides the
sum by that count: they are `sum(1 | body)` and
`sum(target | body) / sum(1 | body)` written short, so an average over
nothing divides by zero, and one that is stored is rounded first;
`max(target | body)` and `min(target | body)` pick an end, of a field or
of a calculation as in `max(a + b * k | Line(run, _, a, b))`, and have no
answer for nothing. `value P(args)` reads one field of one claim, `_`
marking the field wanted, with an optional `default expr` for when there
is none. `if(test, then, otherwise)` evaluates only the branch it
selects.

## Dates, instants, durations, spans and quantities

```morph
program time

predicate Contract(contract: Subject, signed_on: Date, starts_at: Timestamp, notice: Duration, cargo: Decimal[t])
    unique by (contract)
predicate Delivery(delivery: Subject, contract: Subject, delivered_at: Timestamp, tonnes: Decimal[t])
    unique by (delivery)
predicate Invoice(invoice: Subject, contract: Subject, issued_on: Date, charging_year: Decimal, year_starts_on: Date)
    unique by (invoice)

const epoch = (@2000-04-01)

transformation sign(contract, signed_on, starts_at, notice, cargo):
    admit Contract(contract, signed_on, starts_at, notice, cargo)

transformation deliver(delivery, contract, delivered_at, tonnes):
    bind Contract(contract, _, starts_at, notice, cargo)
    require starts_at at_or_before delivered_at
    require delivered_at - starts_at no_shorter_than notice
    require tonnes <= cargo
    admit Delivery(delivery, contract, delivered_at, tonnes)

transformation invoice(invoice, contract, issued_on):
    bind Contract(contract: contract, signed_on: signed_on, ..)
    require signed_on on_or_before issued_on
    require issued_on before signed_on + span(P1Y)
    let index = period_index(epoch, span(P1Y), issued_on)
    let year_starts_on = period_start_of(epoch, span(P1Y), index)
    let year = 2000 + index
    admit Invoice(invoice, contract, issued_on, year, year_starts_on)

invariant delivered_within_the_hold:
    Contract(contract: c, cargo: cargo, ..) implies sum(t | Delivery(_, c, _, t)) <= cargo

invariant notice_is_at_least_a_day:
    Contract(contract: c, notice: notice, ..) implies duration(PT24H) no_longer_than notice

invariant invoices_follow_signing:
    let deadline = (signed_on + span(P1Y))
    Contract(contract: c, signed_on: signed_on, ..) and Invoice(i, c, issued_on, _, _) implies signed_on on_or_before issued_on and issued_on before deadline
```

Literals: a date `@2026-05-22`; an instant `@2026-10-24T14:00:00Z`, or
with an offset, `@2026-10-24T16:00:00+02:00`, which names the same
instant; a duration `duration(PT6H)`; a calendar span `span(P3M)`, months
then days with month ends clamped, allowed in expressions and never
stored; a quantity `25000 USD` or `0 t`. The comparators are spelled per
kind: decimals and quantities `<= < >= >`; dates `on_or_before`,
`before`, `on_or_after`, `after`; instants `at_or_before`,
`strictly_before`, `at_or_after`, `strictly_after`; durations
`no_longer_than`, `shorter_than`, `no_shorter_than`, `longer_than`; and
`a <= x <= b` chains. A date minus a date is days as a decimal; an
instant minus an instant is a duration. `period_index(anchor, span, at)`
counts periods from an anchor and `period_start_of(anchor, span, index)`
goes back. `periods(from, until, duration(PT1H))` is the start of every
hour a window touches, for a rule that must hold in each one; a
transformation bounds the window first, `require until - from
no_longer_than duration(PT744H)`, then ranges over the grid with `let
hours = periods(...)` and `forall h in hours`, or directly with `for`.

```morph
program decided

predicate Lot(lot: Subject, closes: Timestamp)
    unique by (lot)
predicate Bid(lot: Subject, bidder: Subject, at: Timestamp)
    unique by (lot, bidder)

transformation list_lot(lot, closes):
    admit Lot(lot, closes)

transformation bid(lot):
    bind Lot(lot, closes)
    require decided_at strictly_before closes
    admit Bid(lot, actor, decided_at)
```

`decided_at` is the instant an act is decided at. The runtime gives it,
like `actor`: the start of the transaction deciding the act, which the
act's audit row records and a replay gives back. No proposal can name
it. Only a transformation body reads it; for a rule to read a time,
admit the time. A retry is a new decision at a new instant, and a gate
on time is not a seal against a race: runtime-semantics.md says what is.

```morph
program horizon

predicate BusinessDay(date: Date, authority: Subject, version: Subject)
    unique by (date)
predicate LocalDay(local_date: Date, starts_at: Timestamp, ends_at: Timestamp, tzdb_version: Subject)
    unique by (local_date)
predicate Forecast(forecast: Subject, frozen_on: Date)
    unique by (forecast)
predicate Outcome(forecast: Subject, observed: Decimal)
    unique by (forecast)

transformation business_day(date, authority, version):
    admit BusinessDay(date, authority, version)

transformation local_day(local_date, starts_at, ends_at, tzdb_version):
    admit LocalDay(local_date, starts_at, ends_at, tzdb_version)

transformation freeze(forecast, frozen_on):
    admit Forecast(forecast, frozen_on)

transformation record_outcome(forecast, observed):
    bind Forecast(forecast, frozen_on)
    require five_business_days: count(BusinessDay(d, _, _) and frozen_on before d and LocalDay(d, s, _, _) and s at_or_before decided_at) >= 5
    admit Outcome(forecast, observed)
```

A horizon in business days counts calendar claims. `generate
business-days` and `generate local-days` publish them as proposal rows;
the gate counts the business days after the freeze whose local day has
begun by `decided_at`, so the record's clock decides, not the caller.

## Declarations that promise something

```morph
program disciplines

-- One claim per key: the keys determine the whole claim.
predicate Balance(account: Subject, amount: Decimal)
    unique by (account)

-- Never retracted: an event that happened stays on the record.
predicate Posting(posting: Subject, account: Subject, amount: Decimal)
    unique by (posting)
    append only

-- The current one of a lineage, replaced through a lineage claim that
-- may not fork. It may loop, so an act that names the replacement's id
-- also needs a gate that the id is unused.
predicate CurrentPrice(trade: Subject, price_id: Subject)
    current pointer by (trade)
    superseded via PriceSupersedes
predicate PriceSupersedes(successor: Subject, prior: Subject)

-- A pointer with no lineage to keep: move it by retracting whatever is
-- there (a no-op when nothing is) and admitting the new one, in one act.
-- `superseded via` is for when the chain of replacements must itself be
-- on the record.
predicate RateFloor(status: Subject, gbp_day: Decimal)
    current pointer by (status)

-- Versions dated from a day. "The one in force on a date" becomes a
-- definition the declaration writes for you, `terms_in_force_on`, taking
-- the keys, the date as `as_of`, then the other fields in declared order.
-- Call it positionally, or name the parameters you use and leave the
-- rest to `..`, as a claim pattern does with fields. Without `partial`,
-- a rule must vouch that a version exists wherever one is read; with it,
-- the gaps are intended.
predicate Terms(trade: Subject, version: Subject, qty: Decimal, effective_from: Date)
    effective by (trade) on (effective_from)
predicate Discount(trade: Subject, pct: Decimal, effective_from: Date)
    effective by (trade) on (effective_from) partial
predicate Settled(trade: Subject, on: Date, qty: Decimal)

transformation post(posting, account, amount):
    admit Posting(posting, account, amount)

transformation rebalance(account, old_amount, new_amount):
    require Balance(account, old_amount)
    retract Balance(account, old_amount)
    admit Balance(account, new_amount)

transformation set_price(trade, price_id):
    require not CurrentPrice(trade, _)
    admit CurrentPrice(trade, price_id)

transformation correct_price(trade, prior, successor):
    require CurrentPrice(trade, prior)
    retract CurrentPrice(trade, prior)
    admit CurrentPrice(trade, successor)
    admit PriceSupersedes(successor, prior)

transformation set_rate_floor(status, gbp_day):
    retract RateFloor(status, _)
    admit RateFloor(status, gbp_day)

transformation agree_terms(trade, version, qty, effective_from):
    admit Terms(trade, version, qty, effective_from)

transformation discount(trade, pct, effective_from):
    admit Discount(trade, pct, effective_from)

transformation settle(trade, on, qty):
    require Terms(trade: trade, ..)
    admit Settled(trade, on, qty)

invariant settlements_have_terms total over Terms:
    Settled(t, on, _) implies (exists v: Terms(t, v, _, from) and from on_or_before on)

invariant settled_within_terms:
    Settled(t, on, q) and terms_in_force_on(trade: t, as_of: on, qty: qty, ..) implies q <= qty
```

## Definitions and reads

```morph
program definitions_and_reads

predicate Form(form: Subject, valid_from: Date, valid_to: Date)
predicate Consent(participant: Subject, form: Subject, on: Date)
predicate Enrolled(participant: Subject, on: Date)
predicate Journal(entry: Subject, account: Subject, debit: Decimal, credit: Decimal)
    unique by (entry)
    append only

-- One condition, named once, used by a gate and a rule. A body is
-- context-free: no `actor` and no `pre(...)` inside it.
define consented_on(participant, day):
    Consent(participant, form, given_on) and given_on on_or_before day and Form(form, from, to) and from on_or_before day and day on_or_before to

-- One figure, named once, read wherever a value stands: `=` names a
-- value as `let` does, where `:` names a condition. Every parameter is
-- an input.
define balance_of(account) = (sum(d | Journal(_, account, d, _)) - sum(c | Journal(_, account, _, c)))

transformation issue_form(form, valid_from, valid_to):
    admit Form(form, valid_from, valid_to)

transformation consent(participant, form, on):
    admit Consent(participant, form, on)

transformation enrol(participant, on):
    require consented_on(participant, on)
    admit Enrolled(participant, on)

transformation post(entry, account, debit, credit):
    require in_credit: balance_of(account) + debit - credit >= 0
    admit Journal(entry, account, debit, credit)

invariant every_enrolment_was_consented:
    Enrolled(p, on) implies consented_on(p, on)

-- A read computed from the claims whenever asked, never stored: the
-- head lists the keys, one row per distinct key tuple the domain binds,
-- and each `value` clause computes a field. With no `value` clause the
-- rows are the keys alone: the claims that meet a condition.
predicate TrialBalance(account: Subject, balance: Decimal)
predicate ActiveAccount(account: Subject)

derived TrialBalance(account):
    over Journal(account: account, ..)
    value balance = balance_of(account)

derived ActiveAccount(account):
    over Journal(account: account, ..) and balance_of(account) != 0
```

A `bind` may name a condition as well as a claim. `bind
consented_on(p, day)` refuses when no form covers the day. A parameter
the body binds through a claim pattern is handed to the statements
after the `bind`, as a claim's fields are. A parameter fixed by `=` is
an input, not a result. A value a condition chooses is a figure, with
`if(...)` in its body.

A definition, like a rule, may open with `let` lines naming a figure:
`let owed = (balance_of(account))`. A condition's arguments are plain
terms, as a claim's are: a name, a literal or a parameter, never a
computed value. So a figure a condition would take is named with `let`
in the body that needs it, and compared there.

**A tree the rules follow.** A condition may call itself. `descends_from`
below holds when the record says so directly, or when the part's parent
descends from the ancestor. It follows the tree as far as the tree goes
and reads only the single steps the record holds, so nothing keeps a list
of every ancestor of every part.

```morph
program variant_tree

-- Each part's parent, as the host records it.
predicate VariantOf(part: Subject, parent: Subject)
    unique by (part)

define descends_from(part, ancestor):
    VariantOf(part, ancestor)
    or (VariantOf(part, between) and descends_from(between, ancestor))

-- The one act that changes the tree, one step at a time. The step
-- closes a loop only if the new parent is the part, or already
-- descends from it.
transformation set_parent(part, parent):
    require not_its_own_parent: part != parent
    require no_loop: not descends_from(parent, part)
    retract VariantOf(part, _)
    admit VariantOf(part, parent)
```

A condition that calls itself means the smallest set of answers its body
allows over the admitted claims. `check` holds it to a shape that keeps
that set finite, and refuses anything else by name:

- it calls itself once in a branch, as one of the conditions an `and`
  joins, never under `not`, `exists`, `forall` or a `sum`;
- every branch takes every parameter from a claim pattern or from the
  call to itself, so a branch like `part = ancestor` goes to the caller:
  `part = wanted or descends_from(part, wanted)`;
- what it passes itself is a parameter, or a variable a claim pattern
  earlier in the branch bound;
- two definitions that call each other are still refused.

The two gates keep the tree free of loops as long as `set_parent` is the
only act that writes it and the tree started without one. Where other
acts write the tree, or the record was imported, state it as a rule:
`VariantOf(p, _) implies not descends_from(p, p)`. The rule is the
stronger promise and the dearer one. Any change to the tree checks it
for every part, one walk each, where the gate walks once.

A call yields each distinct projection of its named arguments once. So a `sum` over a call with `_` for an argument counts claims that differ only there as one: `sum(q | alloc(_, item, q))` counts two allocations of the same quantity on one item once. Name the argument when each claim must count; `check` hints when a sum takes a variable from such a call. A condition can leave the name out itself, as `define charge(invoice, amount): Line(line, invoice, amount)` does with `line`: two lines of 10 then count as one. `check` hints at that too, where the declared keys do not settle it; pass the name on when each claim must count. A call that only tests rows a claim pattern supplies collapses nothing and is not hinted: `sum(q | Alloc(a, item, q) and permitted(_, item))` counts every allocation of a permitted item. The other way round, an `or` keeps every branch's matches, so a sum over `q > 0 or q < 10` counts an amount of 5 twice; `check` hints when a sum holds an `or` whose branches can hold together, and is silent for equalities of one variable against distinct literals, the `in (a, b)` form.

## Three things to know before the second week

**Gate or rule.** A `require` checks the moment of one act against the
authority and figures in force then. A rule re-checks every claim it
reads whenever any of them changes, and a rule the runtime cannot bound
to the claims an act touched is checked over the whole record, so one old
breach can refuse every later act. Ask of each rule: does it govern a
decision at a moment, or must it stay true of the whole record forever?
A limit compared against append-only history is usually the first.
`check -v` names the rules a change may check whole and the construct
responsible, so the question can be asked before the first act. It also
names each read in an act that loads a predicate whole, with the rule it
sits in and any definition it goes through. Any concurrent write to
that predicate can conflict with such a read, so when concurrent acts
retry it is the first place to look. A read of a predicate the act
also writes is marked, because two copies of that act can conflict even
on different records. Key it by something the act knows before it runs,
a parameter or `actor`. A read listed as going through a definition is
often the definition looking a claim up again by a key the act has just
found, such as `sum(q | Alloc(a, item, q) and live(a))` where `live`
reads `Alloc(a, ...)` once more. Pass the fields the act already holds
to the definition instead, and the read is keyed.

**Many small claims, never a wider one.** A predicate's shape is part of
every claim ever admitted under it, so a field added later makes every
earlier claim the wrong arity. When a rule needs one more figure, admit
it as a sibling claim keyed the same way, and join them in the rule:

```morph
program sibling

-- The shape the record already holds, with history under it.
predicate Entry(order: Subject, qty: Decimal, price: Decimal)
    unique by (order)
    append only

-- The figure needed later: a sibling keyed by the same subject, not two
-- more fields on `Entry`, and as permanent as the entry it sits beside.
predicate Quote(order: Subject, bid: Decimal, ask: Decimal)
    unique by (order)
    append only

transformation enter(order, qty, price):
    admit Entry(order, qty, price)

transformation quote(order, bid, ask):
    require Entry(order, _, _)
    admit Quote(order, bid, ask)

-- Checks the price where a quote exists; it does not require one.
invariant priced_inside_the_quote:
    Entry(o, _, price) and Quote(o, bid, ask) implies bid <= price <= ask
```

A sibling also stands in for a field that may be absent, such as the
shipment an allocation does not have yet. Key it by the field its parent
is removed by as well as the parent's own key, so one pattern retract
removes both, and tie it to its parent with a rule, so an act that
forgets it is refused by name. The fact added later is governed on its
own, and the claims already admitted keep their shape and meaning.

```morph
program optional_field

predicate Allocation(alloc: Subject, line: Subject, qty: Decimal)
    unique by (alloc)

-- The shipment an allocation may not have yet, keyed by the allocation
-- and by the line an allocation is cancelled by.
predicate OnShipment(alloc: Subject, line: Subject, shipment: Subject)
    unique by (alloc)

invariant a_shipment_names_a_live_allocation:
    OnShipment(a, l, _) implies Allocation(a, l, _)

transformation allocate(alloc, line, qty):
    admit Allocation(alloc, line, qty)

transformation ship(alloc, shipment):
    bind the_allocation: Allocation(alloc, line, _)
    admit OnShipment(alloc, line, shipment)

transformation cancel_line(line):
    retract Allocation(line: line, ..)
    retract OnShipment(line: line, ..)
```

**A reserved word is not a name.** `value`, `from`, `over` and the rest of
the vocabulary cannot name a field; `check` also names the ones the
generated Python client would refuse.

## The tools, by what you are doing

`morpholog check file.morph` parses, validates and hints; `--strict` makes
hints errors; `--json` is the machine shape. `propose` decides and records;
`explain` decides and records nothing, with the same diagnostics, which is
what a dry run and a property test want. `inspect` reads: `claims`,
`derived`, `audit`, `rejections`, `guarantees`, `controls`, `coverage`.
The exact envelopes each prints are in
[embedding Morpholog](embedder-integration.md).
