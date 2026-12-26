# The worked examples

Every example is tested: its rules run against PostgreSQL in the
gallery-wide suites, and most examples also run a scenario of their own.
New to Morpholog? Take the three steps below. Otherwise find an example
by the business problem you have, by domain, or by what you want to write
in a `.morph` file.

## Learn, build, explore

### 1. Learn: watch a rule refuse something

Pick one of these pages and follow it in a terminal. You need the
[installed binary](../docs/install.md), a checkout of this repository and
PostgreSQL. You don't need Rust.

| Page | What gets refused | The rule that refuses it |
|---|---|---|
| [Double-entry ledger](03_double_entry_ledger/) | an entry of 3,000 against 2,900 | `balanced_posted_entry` |
| [Verified revenue](02_verified_revenue/) | a bank relying on a figure nobody approved for its use | `live_standing_for_debt_service` |
| [Chess](07_chess_transition_invariants/) | a bishop moving to the wrong colour of square | `bishops_on_opposite_square_colors` |

Each page also shows changes being accepted, and says what its rules do not
guarantee. [A test](../crates/morpholog-cli/tests/tutorials_e2e.rs) runs
every `morpholog` command on them.

Three things are easy to mix up:

- **A rule for the whole record** (`invariant`) must hold after every
  change. In every ledger entry, debits equal credits.
- **A check on one action** (`require`) must hold when that action happens.
  The month is open when an entry is posted, and may be closed later.
- **What a decision relied on** stays as it was. The bank's June test still
  names the figure it used, after that figure is corrected.

### 2. Build: call it from Python

[The introduction for developers](../docs/developer-intro.md) takes about
half an hour. You write a small programme, see it refuse a change, and call
it from Python. Then run
[a trading system's side of a trade](etrm_embedder/): a Python script that
captures, confirms and settles through a client Morpholog generated from the
rules. Its second settlement is refused, and the script handles that as an
ordinary answer, not a crash.

| Your application | Morpholog |
|---|---|
| Decides which action to propose, and with what values | Decides whether the change may be saved |
| Knows who the user is, and names them | Records who was named, and which database login asked |
| Turns a refusal into a message or a 422 | Names the rule that refused, and the values that broke it |
| Delivers messages to other systems, with the outbox worker or its own | Saves each message together with the change it reports |
| Keeps screens, market data and analytics | Keeps the record, and what it said at any past moment |

Neither can tell whether a value is true. A laptop entered at 100 balances
whether or not it cost 100.

### 3. Explore: find the shape of your own problem

Use the tables below. Most of these pages explain the rules and show a few
commands. The full scenario is usually a test, which needs Rust to run.

[Margin call run](14_margin_call_run/) is a good next one: a whole day's
batch is refused because one account is *missing* from it. It judges one run
against one set of figures. Its page says what a second day would need.

## Find an example by business problem

| The problem | Start with |
|---|---|
| Let an AI or an optimiser propose, without trusting it | [Operational information](20_operational_information/), [Margin call run](14_margin_call_run/) |
| Find out, from the outside world's own record, whether an action got past the system | [Closed-loop execution](21_closed_loop_execution/) |
| Let an explorer change how a problem is represented, and keep what the record verified apart from what a checker told it | [Residue classes](22_residue_classes/) |
| Govern a trade from capture to settlement | [Trade lifecycle](10_trade_lifecycle/) |
| Accept a batch only if it is complete, not just correct line by line | [Margin call run](14_margin_call_run/), [Published prices](28_published_prices/) |
| Check authority at the moment someone acts, and withdraw it later | [Trade lifecycle](10_trade_lifecycle/), [Approval controls](04_approval_controls/) |
| Correct a figure without rewriting decisions made on the old one | [Verified revenue](02_verified_revenue/), [Trade lifecycle](10_trade_lifecycle/) |
| Find which decisions late evidence affects, and correct them beside the originals | [Gas day cash-out](27_gas_day_cash_out/) |
| Say a recorded line was a mistake, on a record that never forgets | [Order blotter](24_order_blotter/) |
| Hold a running total under a limit | [Insurance claim settlement](05_insurance_claim_settlement/), [Borrowing base](11_borrowing_base/) |
| Show what the record said at a past moment | [Double-entry ledger](03_double_entry_ledger/), [Trade lifecycle](10_trade_lifecycle/) |
| Require human oversight of an AI's output | [Biometric identification oversight](13_biometric_identification_oversight/) |
| Hold someone to a commitment made before the outcome was known | [Sealed bids](26_sealed_bids/) |
| Add Morpholog to an application you already run | [Adding Morpholog to an existing trading system](etrm_embedder/) |

## Find an example by domain

**Whole processes**

- [Trade lifecycle](10_trade_lifecycle/) - a commodity trade from capture to settlement. Only a desk with authority for the commodity can confirm it. Each settlement must name the official price in force. A price correction changes the price the next settlement must name, and leaves the earlier settlements standing.
- [Adding Morpholog to an existing trading system](etrm_embedder/) - a Python program standing in for a trading system drives the trade lifecycle through the client Morpholog generates from its rules. The trading system keeps doing its job; Morpholog decides the steps that must be defensible.
- [Margin call run](14_margin_call_run/) - a risk engine proposes the whole day's run. It is accepted only if every account that should be called is in it, no other account is, and every amount is exact. A margin call the engine forgot is refused, not just a wrong one.
- [Verified revenue](02_verified_revenue/) - a figure is approved for a particular use, relied on, then corrected. Every decision made along the way stays defensible.
- [Biometric identification oversight](13_biometric_identification_oversight/) - the EU AI Act's two-person verification, enforced: an AI's match counts for nothing until two distinct verifiers, each authorised when they verified, confirm it.

**Money and markets**

- [Double-entry ledger](03_double_entry_ledger/) - debits equal credits; closing a period; restating; a trial balance at any past moment.
- [Settlement netting](01_settlement_netting/) - settlements that are fine alone but forbidden together are refused.
- [Insurance claim settlement](05_insurance_claim_settlement/) - total payouts can never exceed the policy limit.
- [Borrowing base](11_borrowing_base/) - a loan can never be drawn beyond what its collateral supports.
- [Metered billing](15_metered_billing/) - a bill correct to the penny, every line recomputed and rounded the agreed way.
- [Covenant reporting](17_covenant_reporting/) - a loan's reporting calendar, three calendar months at a time, with overdue notices that must count the days correctly.
- [Laytime and demurrage](12_laytime_demurrage/) - shipping's argument about minutes: exact times, computed deadlines, tonnes of cargo and dollars of delay.
- [Gas day cash-out](27_gas_day_cash_out/) - the GB gas day from 05:00 London time, a nomination judged on when the network received it, and a cash-out price that a late trade makes stale, with the statement that used it flagged and corrected beside the original.
- [Published prices](28_published_prices/) - a day's half-hourly power prices taken as one document: all of them or none, 46 or 50 when the clocks change, and a later correction that revises only the prices it changed.
- [Order blotter](24_order_blotter/) - a cancel recorded by mistake on an append-only blotter: marked in error by an appointed corrector, never removed, and the fill it blocked admitted afterwards.

**Evidence, authority and regulation**

- [Approval controls](04_approval_controls/) - authority checked at the moment someone approves, and withdrawn later; approvals given while it held stay valid, and the document's recorded amount, not the approver, decides whether a ceiling applies.
- [Clinical trial enrolment](06_clinical_trial_enrolment/) - protocol, consent and eligibility must all be valid on the day a patient is enrolled.
- [KYC sanctions screening](08_kyc_sanctions_screening/) - onboarding blocked by an out-of-date screening or an unresolved match.
- [Carbon-credit provenance](09_carbon_credit_provenance/) - no green claim without evidence behind it, and no credit counted twice.

**Operations**

- [Operational information](20_operational_information/) - an untrusted optimiser's figures are recomputed and checked before any of them is accepted.
- [Release governance](16_release_governance/) - this project's own release checklist: a release tagged before its checks passed cannot be recorded.
- [Closed-loop execution](21_closed_loop_execution/) - an untrusted agent's orders reach the venue only through a custodied executor, and the venue's own report exposes any order nobody authorised.
- [Residue classes](22_residue_classes/) - two textbook theorems made finite by a change of representation: the record verifies the finite part itself, keeps a proof assistant's report apart as testimony, and lets a conclusion stand only on both.
- [Delivery-hour limits](23_delivery_hour_limits/) - a power book's cap that holds in every hour a trade touches, the hours computed from the trade, and a day product as long as the published calendar day says.
- [Stock allocation](25_stock_allocation/) - a warehouse ships a shipment by visiting every allocation on it, splitting the item or sending it whole, the act deciding which, and stock is conserved across every split.
- [Sealed bids](26_sealed_bids/) - bidders commit to a bid before the close and reveal it after, and the record refuses a reveal that does not hash to its commitment.

**Language features**

- [Scoped charges](18_scoped_charges/) - each charge takes its figure from the right source, and a line with the wrong source's figure cannot be saved.
- [Charging years](19_charging_years/) - a billing period may not cross the 1 April anniversary, and each run records the price list it used.
- [Chess](07_chess_transition_invariants/) - a toy: rules that compare the board before a move with the board after it.

## Find an example by what you want to write

The examples are named by domain, so a capability can hide behind a name
that does not suggest it: the example that admits a whole set of records in
one act is a margin-call run.

| ...do this | ...look here | the construct |
|---|---|---|
| admit a whole set of records in one act, all or nothing | [14_margin_call_run](14_margin_call_run/) | a collection parameter, plus `for x in c: admit ...` |
| take a document of many rows in one act, each row with named fields | [28_published_prices](28_published_prices/) | a parameter declared `Collection(slot: Decimal, price: Decimal[GBP])`, then `for (slot, price) in prices:` |
| find the version of a rate or term in force on a date | [10_trade_lifecycle](10_trade_lifecycle/) | `effective by (keys) on (date)` |
| promise that a dated record always exists where a rule needs one | [10_trade_lifecycle](10_trade_lifecycle/) | `total over P` on the invariant that guarantees it |
| correct a figure without rewriting what was decided on the old one | [02_verified_revenue](02_verified_revenue/) | `current pointer by` plus `superseded via` |
| flag every figure that leaned on evidence which has since changed, however far back | [27_gas_day_cash_out](27_gas_day_cash_out/) | a two-parameter `define` that calls itself, read by a `derived` view |
| judge a deadline by when the outside system received a message, not when anyone acts | [27_gas_day_cash_out](27_gas_day_cash_out/) | a receipt only its boundary's receiver may admit, compared with a published deadline row |
| use a day that starts at a local hour, such as a gas day from 05:00 London | [27_gas_day_cash_out](27_gas_day_cash_out/) | `generate local-days --at 05:00`, its rows admitted as claims |
| stop a record ever being retracted | [04_approval_controls](04_approval_controls/) | `append only` |
| require that the person acting holds the authority | [04_approval_controls](04_approval_controls/) | `actor` in a `require` |
| name a gate, so a refusal says which rule said no | [05_insurance_claim_settlement](05_insurance_claim_settlement/) | `require some_name: ...` |
| find out what evidence a refusal is missing, and which act could supply it | [09_carbon_credit_provenance](09_carbon_credit_provenance/) | `explain` |
| cap a running total exactly, at the moment of admission | [05_insurance_claim_settlement](05_insurance_claim_settlement/) | `sum(... ) + amount <= limit` |
| bound a figure from both sides | [05_insurance_claim_settlement](05_insurance_claim_settlement/) | `min(a, b)` and `max(a, b)` |
| write a rule about the state before a change and after it | [07_chess_transition_invariants](07_chess_transition_invariants/) | `pre(...)` |
| find out which past decisions a changed rule would have refused | [07_chess_transition_invariants](07_chess_transition_invariants/) | `rehearse` |
| remove whatever a key holds, if anything, without naming it | [07_chess_transition_invariants](07_chess_transition_invariants/) | `retract Pred(key: k, ..)` |
| count claims before a change and after it, in one rule | [07_chess_transition_invariants](07_chess_transition_invariants/) | `pre(...)` inside `count(...)` |
| insist a document was valid *on* a particular date | [06_clinical_trial_enrolment](06_clinical_trial_enrolment/) | `on_or_before` / `before` over `Date` |
| reuse one condition in several rules | [06_clinical_trial_enrolment](06_clinical_trial_enrolment/) | `define name(params): body` |
| work with exact instants and exact spans of time | [12_laytime_demurrage](12_laytime_demurrage/) | `Timestamp`, `Duration`, `at_or_before`, `no_longer_than` |
| put a unit on an amount, so tonnes cannot be added to dollars | [12_laytime_demurrage](12_laytime_demurrage/) | `Decimal[t]`, `Decimal[USD]` |
| round money to the penny, the way the contract says | [15_metered_billing](15_metered_billing/) | `round(x, quantum)` |
| name a figure the whole rulebook shares | [15_metered_billing](15_metered_billing/) | `const name = (value)` |
| match a wide claim by naming the fields it reads, not by counting underscores | [15_metered_billing](15_metered_billing/) | `ChargeLine(invoice: invoice, net_gbp: n, ..)` |
| reverse a billed figure with its sign turned, never re-rounded | [15_metered_billing](15_metered_billing/) | `let credit_net = -net_gbp` |
| hold a ratio, a rate or an advance limit | [11_borrowing_base](11_borrowing_base/) | multiplication and division, cross-multiplied for exactness |
| compute a read-side view from admitted claims | [03_double_entry_ledger](03_double_entry_ledger/) | `derived ... over ... value ...` |
| project several coordinates of a join into one view | [10_trade_lifecycle](10_trade_lifecycle/) | a `derived` head binding more than the key |
| key a view by what identifies it, dropping the coordinates it joins through | [11_borrowing_base](11_borrowing_base/) | a `derived` head keeping fewer variables than its `over` domain binds |
| extract a figure by naming its field, wherever it sits in the declaration | [11_borrowing_base](11_borrowing_base/) | the named extraction hole `collateral_value: _` in a `value` lookup |
| record evidence *about* a claim, and refuse a claim without it | [09_carbon_credit_provenance](09_carbon_credit_provenance/) | claims whose subjects are other claims |
| expire a check, and re-flag when the world changes | [08_kyc_sanctions_screening](08_kyc_sanctions_screening/) | currentness with an expiry date |
| hand work to the outside world after a commit | [08_kyc_sanctions_screening](08_kyc_sanctions_screening/) | `intent` plus `emit` |
| refuse a combination that is fine one at a time | [01_settlement_netting](01_settlement_netting/) | `forall x in source: body` over the proposed set |
| show that a rule comes from a named statute | [13_biometric_identification_oversight](13_biometric_identification_oversight/) | the article-to-rule table in its README |
| let only an authorised login act under a name | [13_biometric_identification_oversight](13_biometric_identification_oversight/) | `ActorAssertionRestricted` + `ActorAssertionAuthority` |
| date a record by when it was decided, not by what the proposer says | [13_biometric_identification_oversight](13_biometric_identification_oversight/) | `decided_at` in an `admit` and a `require` |
| watch a limit on a net position, long minus short | [10_trade_lifecycle](10_trade_lifecycle/) | `abs(...)` |
| make a skipped process step uncommittable, not just reviewable | [16_release_governance](16_release_governance/) | `require name: ...` gates, one per checklist step |
| list the records one source has that another lacks | [21_closed_loop_execution](21_closed_loop_execution/) | `not` over a claim pattern in a `derived` domain |
| gate an act on completeness over a declared set | [16_release_governance](16_release_governance/) | `forall p in PlatformDeclared(p): ...` inside a `require` |
| roll a date forward by calendar months, month-end safe | [17_covenant_reporting](17_covenant_reporting/) | `span(P3M)` shifting a `Date` |
| count the days between two dates and refuse any other figure | [17_covenant_reporting](17_covenant_reporting/) | date subtraction, `as_of - deadline` |
| record a value that follows which case the record shows | [18_scoped_charges](18_scoped_charges/) | `if(condition, a, b)` |
| keep a period inside one anniversary-anchored year | [19_charging_years](19_charging_years/) | `period_index(anchor, span, at)` |
| compute a period's start date back from its number | [19_charging_years](19_charging_years/) | `period_start_of(anchor, span, index)` |
| recompute an expected value exactly, and refuse any other figure | [20_operational_information](20_operational_information/) | an expression, probability times loss, as the target of `sum` |
| verify a statement over a finite domain, and refuse it over an incomplete one | [22_residue_classes](22_residue_classes/) | `sum` counting the domain, and `%` in the rule |
| hold a cap in every hour a trade touches, with the hours computed from the trade | [23_delivery_hour_limits](23_delivery_hour_limits/) | `periods(starts_at, ends_at, duration(PT1H))` |
| say how long a window may be before the record builds a grid over it | [23_delivery_hour_limits](23_delivery_hour_limits/) | `require ends_at - starts_at no_longer_than duration(PT744H)` |
| hold a rule for every period of a window a claim declares | [23_delivery_hour_limits](23_delivery_hour_limits/) | `forall h in periods(starts_at, ends_at, duration(PT1H))` |
| mark an append-only claim as recorded in error, without removing it | [24_order_blotter](24_order_blotter/) | an `append only` claim naming another claim's identity, read through a `define` of standing |
| choose between two changes inside one act, by a condition on the record | [25_stock_allocation](25_stock_allocation/) | `if quantity < on_hand:` with an `else:` block |
| range over the claims a pattern matches, one pass per claim | [25_stock_allocation](25_stock_allocation/) | `for Allocation(allocation, line, shipment, item, quantity):` |
| name a figure once and read it from a gate, a rule and a view | [25_stock_allocation](25_stock_allocation/) | `define allocated(item) = (sum(q | Allocation(item: item, quantity: q, ..)))` |
| declare a parameter's kind where the body gives it none | [25_stock_allocation](25_stock_allocation/) | `force: Bool` |
| follow a tree any number of steps, with only each single step on record | [25_stock_allocation](25_stock_allocation/) | a condition that calls itself: `descends_from(between, ancestor)` |
| hold a reveal to a commitment made before it | [26_sealed_bids](26_sealed_bids/) | `digest(#sealed_bid_v1, lot, bidder, amount, salt) = commitment` |
| call Morpholog from an application | [etrm_embedder](etrm_embedder/) | the generated Python client |

## If the thing you want is not here

Two possibilities, and they are worth telling apart before you design around
the gap.

It may exist and be spelled differently:
[`docs/runtime-semantics.md`](../docs/runtime-semantics.md) has the full
surface-to-IR table, which says what each form compiles into; [the surface syntax on one page](../docs/surface-syntax.md) shows how each is written.
`morpholog --help` is the same for the tooling.

Or it may genuinely be missing, in which case the useful thing to send us is
**what you searched for**. Three of the first four capability requests we
received turned out to be features the asker could not find, and the search
term is what tells us whether an index like this one fixes it or whether an
example is misnamed.
