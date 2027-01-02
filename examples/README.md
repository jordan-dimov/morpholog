# The worked examples

These are small, complete sets of business rules you can read, run and copy
from. If you are new to Morpholog, take the three steps below. Otherwise find
an example by [business problem](#find-an-example-by-business-problem), by
[domain](#find-an-example-by-domain), or by [what you want to
write](#find-an-example-by-what-you-want-to-write) in a `.morph` file.

Every example's rules are tested against PostgreSQL, and most examples have a
test that plays out a scenario of their own.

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
- **The figure a decision relied on** stays as it was. The bank's June test still
  names the figure it used, after that figure is corrected.

### 2. Build: call it from Python

[The introduction for developers](../docs/developer-intro.md) takes about
half an hour. You write a small programme, see it refuse a change, and call
it from Python. Then run
[a trading system's side of a trade](etrm_embedder/): a Python script that
captures, confirms and settles through a client Morpholog generated from the
rules. Its second settlement is refused, and the script handles the refusal as
an ordinary answer.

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

Use the tables below. Most of the pages explain the rules and show a few
commands. The full scenario is usually a test, which needs Rust to run.

[Margin call run](14_margin_call_run/) is a good next one. It refuses a whole
day's batch because one account is *missing* from it. It judges one run against
one set of figures, and its page says what a second day would need.

## Find an example by business problem

| The problem | Start with |
|---|---|
| Let an AI or an optimiser propose, without trusting it | [Operational information](20_operational_information/), [Margin call run](14_margin_call_run/) |
| Find out, from the other side's own records, whether an action got past the system | [Closed-loop execution](21_closed_loop_execution/) |
| Keep what the record checked itself apart from what an outside checker reported | [Residue classes](22_residue_classes/) |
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

- [Trade lifecycle](10_trade_lifecycle/): a commodity trade from capture to settlement. Only a desk with authority for the commodity can confirm it, and each settlement must name the official price in force. A price correction changes the price the next settlement must name, and leaves the earlier settlements standing.
- [Adding Morpholog to an existing trading system](etrm_embedder/): a Python program, standing in for a trading system, takes a trade through the trade lifecycle example with a client generated from its rules. The trading system keeps doing its job, and Morpholog decides whether each step may be saved.
- [Margin call run](14_margin_call_run/): a risk engine proposes the whole day's margin calls at once. The run is accepted only if every account that should be called is in it, no other account is, and every amount is exact.
- [Verified revenue](02_verified_revenue/): a figure is approved for a particular use, relied on, then corrected. The record still shows what each decision relied on.
- [Biometric identification oversight](13_biometric_identification_oversight/): the EU AI Act asks for two people to verify an AI's biometric match. Here the match counts for nothing until two different people, each authorised at the time, have confirmed it.

**Money and markets**

- [Double-entry ledger](03_double_entry_ledger/): debits equal credits, periods close, entries are restated, and the trial balance can be read as of any past moment.
- [Settlement netting](01_settlement_netting/): two settlements may each be fine alone and still be refused together.
- [Insurance claim settlement](05_insurance_claim_settlement/): the total paid under a policy can never exceed its limit.
- [Borrowing base](11_borrowing_base/): a loan can never be drawn beyond what its collateral supports.
- [Metered billing](15_metered_billing/): every line of a bill is worked out again and rounded to the penny in the agreed way.
- [Covenant reporting](17_covenant_reporting/): a loan's reporting dates, three calendar months apart, and overdue notices that must count the days late correctly.
- [Laytime and demurrage](12_laytime_demurrage/): what a ship's charterer owes for taking too long to load or discharge, with exact times, computed deadlines, tonnes and dollars.
- [Gas day cash-out](27_gas_day_cash_out/): the gas day in Great Britain, which starts at 05:00 London time. A nomination is judged by when the network received it. A late trade changes the cash-out price, so the statement that used the old price is flagged, and corrected beside the original.
- [Published prices](28_published_prices/): a day's half-hourly power prices, accepted as one document, all of them or none. There are 46 or 50 when the clocks change. A later correction revises only the prices it changed.
- [Order blotter](24_order_blotter/): a cancellation recorded by mistake is marked as an error by someone appointed to do so, and never removed. The fill it blocked can then be recorded.

**Evidence, authority and regulation**

- [Approval controls](04_approval_controls/): authority is checked when someone approves, and can be withdrawn later without undoing approvals already given. Whether a ceiling applies depends on the amount on record, not on what the approver says.
- [Clinical trial enrolment](06_clinical_trial_enrolment/): the protocol, the consent and the eligibility check must all be valid on the day a patient is enrolled.
- [KYC sanctions screening](08_kyc_sanctions_screening/): a customer cannot be taken on while their sanctions screening is out of date or a possible match is unresolved.
- [Carbon-credit provenance](09_carbon_credit_provenance/): no green claim without evidence behind it, and no credit counted twice.

**Operations**

- [Operational information](20_operational_information/): the figures of an optimiser nobody has to trust are worked out again before any of them is accepted.
- [Release governance](16_release_governance/): this project's own release checklist. A release whose checks have not passed cannot be recorded as tagged.
- [Closed-loop execution](21_closed_loop_execution/): an untrusted agent's orders reach the market only through an executor that holds the credential, and an order nobody authorised shows up when the market's own reports are recorded.
- [Residue classes](22_residue_classes/): two textbook theorems about all whole numbers, turned into finite checks. The record does the finite part itself and keeps a proof assistant's report as a separate claim. A conclusion needs both.
- [Delivery-hour limits](23_delivery_hour_limits/): a limit on a power book that holds in every hour a trade touches. The hours are computed from the trade, and a day is as long as the published calendar says.
- [Stock allocation](25_stock_allocation/): a warehouse sends a shipment by visiting every allocation on it, and ships each item whole or splits it. The stock adds up across every split.
- [Sealed bids](26_sealed_bids/): bidders commit to a bid before the close and reveal it after. A reveal that does not match its commitment is refused.

**Language features**

- [Scoped charges](18_scoped_charges/): each charge takes its quantity from the source its tariff names, and a line that uses the other source's figure cannot be saved.
- [Charging years](19_charging_years/): a billing period may not cross 1 April, when a new charging year starts, and each run records the price list it used.
- [Chess](07_chess_transition_invariants/): a toy, with rules that compare the board before a move with the board after it.

## Find an example by what you want to write

The examples are named after their business, which may not tell you what they
show. The one that admits a whole set of records in one act is a margin call
run. This table goes from what you want to do to the example that does it.

| To ...do this | look here | and for this |
|---|---|---|
| admit a whole set of records in one act, all or nothing | [14_margin_call_run](14_margin_call_run/) | a collection parameter, plus `for x in c: admit ...` |
| take a document of many rows in one act, each row with named fields | [28_published_prices](28_published_prices/) | a parameter declared `Collection(slot: Decimal, price: Decimal[GBP])`, then `for (slot, price) in prices:` |
| find the version of a rate or term in force on a date | [10_trade_lifecycle](10_trade_lifecycle/) | `effective by (keys) on (date)` |
| promise that a dated record always exists where a rule needs one | [10_trade_lifecycle](10_trade_lifecycle/) | `total over P` on the invariant that guarantees it |
| correct a figure without rewriting what was decided on the old one | [02_verified_revenue](02_verified_revenue/) | `current pointer by` plus `superseded via` |
| flag every figure that relied on evidence which has since changed, however many steps back | [27_gas_day_cash_out](27_gas_day_cash_out/) | a two-parameter `define` that calls itself, read by a `derived` view |
| judge a deadline by when the outside system received a message, not when anyone acts | [27_gas_day_cash_out](27_gas_day_cash_out/) | a receipt only the receiving side may admit, compared with a published deadline |
| use a day that starts at a local hour, such as a gas day from 05:00 London | [27_gas_day_cash_out](27_gas_day_cash_out/) | `generate local-days --at 05:00`, its rows admitted as claims |
| stop a record ever being retracted | [04_approval_controls](04_approval_controls/) | `append only` |
| require that the person acting holds the authority | [04_approval_controls](04_approval_controls/) | `actor` in a `require` |
| name a check, so a refusal says which one failed | [05_insurance_claim_settlement](05_insurance_claim_settlement/) | `require some_name: ...` |
| find out what evidence a refusal is missing, and which act could supply it | [09_carbon_credit_provenance](09_carbon_credit_provenance/) | `explain` |
| hold a running total under a limit, exactly, whenever a claim is added | [05_insurance_claim_settlement](05_insurance_claim_settlement/) | `sum(... ) + amount <= limit` |
| hold a figure between two limits | [05_insurance_claim_settlement](05_insurance_claim_settlement/) | `min(a, b)` and `max(a, b)` |
| write a rule about the state before a change and after it | [07_chess_transition_invariants](07_chess_transition_invariants/) | `pre(...)` |
| find out which past decisions a changed rule would have refused | [07_chess_transition_invariants](07_chess_transition_invariants/) | `rehearse` |
| remove whatever a key holds, if anything, without naming it | [07_chess_transition_invariants](07_chess_transition_invariants/) | `retract Pred(key: k, ..)` |
| count claims before a change and after it, in one rule | [07_chess_transition_invariants](07_chess_transition_invariants/) | `pre(...)` inside `count(...)` |
| insist a document was valid *on* a particular date | [06_clinical_trial_enrolment](06_clinical_trial_enrolment/) | `on_or_before` / `before` over `Date` |
| reuse one condition in several rules | [06_clinical_trial_enrolment](06_clinical_trial_enrolment/) | `define name(params): body` |
| work with exact instants and exact spans of time | [12_laytime_demurrage](12_laytime_demurrage/) | `Timestamp`, `Duration`, `at_or_before`, `no_longer_than` |
| put a unit on an amount, so tonnes cannot be added to dollars | [12_laytime_demurrage](12_laytime_demurrage/) | `Decimal[t]`, `Decimal[USD]` |
| round money to the penny, the way the contract says | [15_metered_billing](15_metered_billing/) | `round(x, quantum)` |
| name a figure the whole programme shares | [15_metered_billing](15_metered_billing/) | `const name = (value)` |
| match a claim with many fields by naming the ones you read, not by counting underscores | [15_metered_billing](15_metered_billing/) | `ChargeLine(invoice: invoice, net_gbp: n, ..)` |
| reverse a billed figure with its sign turned, never re-rounded | [15_metered_billing](15_metered_billing/) | `let credit_net = -net_gbp` |
| hold a ratio, a rate or an advance limit | [11_borrowing_base](11_borrowing_base/) | multiplication and division, cross-multiplied for exactness |
| compute a view from admitted claims | [03_double_entry_ledger](03_double_entry_ledger/) | `derived ... over ... value ...` |
| show several fields of a join in one view | [10_trade_lifecycle](10_trade_lifecycle/) | a `derived` head with more fields than the key |
| key a view by what identifies it, leaving out the fields it only joins on | [11_borrowing_base](11_borrowing_base/) | a `derived` head keeping fewer variables than its `over` domain binds |
| read one figure of a claim by naming its field, wherever it sits in the declaration | [11_borrowing_base](11_borrowing_base/) | `collateral_value: _` in a `value` lookup |
| record evidence *about* a claim, and refuse a claim without it | [09_carbon_credit_provenance](09_carbon_credit_provenance/) | claims whose subjects are other claims |
| expire a check, and ask for a new one when something changes | [08_kyc_sanctions_screening](08_kyc_sanctions_screening/) | claims with an expiry date |
| hand work to the outside world after a commit | [08_kyc_sanctions_screening](08_kyc_sanctions_screening/) | `intent` plus `emit` |
| refuse a combination that is fine one at a time | [01_settlement_netting](01_settlement_netting/) | `forall x in source: body` over the proposed set |
| show that a rule comes from a named statute | [13_biometric_identification_oversight](13_biometric_identification_oversight/) | the article-to-rule table in its README |
| let only an authorised login act under a name | [13_biometric_identification_oversight](13_biometric_identification_oversight/) | `ActorAssertionRestricted` + `ActorAssertionAuthority` |
| date a record by when it was decided, not by what the proposer says | [13_biometric_identification_oversight](13_biometric_identification_oversight/) | `decided_at` in an `admit` and a `require` |
| watch a limit on a net position, long minus short | [10_trade_lifecycle](10_trade_lifecycle/) | `abs(...)` |
| refuse a release, or any process, when one of its steps was skipped | [16_release_governance](16_release_governance/) | `require name: ...` gates, one per checklist step |
| list the records one source has that another lacks | [21_closed_loop_execution](21_closed_loop_execution/) | `not` over a claim pattern in a `derived` domain |
| allow an act only when nothing in a declared set is missing | [16_release_governance](16_release_governance/) | `forall p in PlatformDeclared(p): ...` inside a `require` |
| move a date forward by calendar months, with month ends handled | [17_covenant_reporting](17_covenant_reporting/) | `span(P3M)` shifting a `Date` |
| count the days between two dates and refuse any other figure | [17_covenant_reporting](17_covenant_reporting/) | date subtraction, `as_of - deadline` |
| record one value or another, depending on what the record says | [18_scoped_charges](18_scoped_charges/) | `if(condition, a, b)` |
| keep a period inside one year that starts on a date you choose | [19_charging_years](19_charging_years/) | `period_index(anchor, span, at)` |
| compute a period's start date back from its number | [19_charging_years](19_charging_years/) | `period_start_of(anchor, span, index)` |
| recompute an expected value exactly, and refuse any other figure | [20_operational_information](20_operational_information/) | an expression, probability times loss, as the target of `sum` |
| check a statement for every member of a finite set, and refuse it if one is missing | [22_residue_classes](22_residue_classes/) | `sum` counting the domain, and `%` in the rule |
| hold a cap in every hour a trade touches, with the hours computed from the trade | [23_delivery_hour_limits](23_delivery_hour_limits/) | `periods(starts_at, ends_at, duration(PT1H))` |
| limit how long a period may be before the rules list its hours | [23_delivery_hour_limits](23_delivery_hour_limits/) | `require ends_at - starts_at no_longer_than duration(PT744H)` |
| hold a rule in every hour of a period that a claim declares | [23_delivery_hour_limits](23_delivery_hour_limits/) | `forall h in periods(starts_at, ends_at, duration(PT1H))` |
| mark an append-only claim as recorded in error, without removing it | [24_order_blotter](24_order_blotter/) | an `append only` claim naming another claim's identity, read through a `define` that says which claims still stand |
| choose between two changes inside one act, by a condition on the record | [25_stock_allocation](25_stock_allocation/) | `if quantity < on_hand:` with an `else:` block |
| do something once for each claim a pattern matches | [25_stock_allocation](25_stock_allocation/) | `for Allocation(allocation, line, shipment, item, quantity):` |
| name a figure once and use it in a check, a rule and a view | [25_stock_allocation](25_stock_allocation/) | `define allocated(item) = (sum(q | Allocation(item: item, quantity: q, ..)))` |
| declare a parameter's kind where the body gives it none | [25_stock_allocation](25_stock_allocation/) | `force: Bool` |
| follow a tree any number of steps, with only each single step on record | [25_stock_allocation](25_stock_allocation/) | a condition that calls itself: `descends_from(between, ancestor)` |
| hold a reveal to a commitment made before it | [26_sealed_bids](26_sealed_bids/) | `digest(#sealed_bid_v1, lot, bidder, amount, salt) = commitment` |
| call Morpholog from an application | [etrm_embedder](etrm_embedder/) | the generated Python client |

## If you can't find what you want

It may exist under another name. [The surface syntax on one
page](../docs/surface-syntax.md) shows how every form is written, and
[`docs/runtime-semantics.md`](../docs/runtime-semantics.md) says what each one
means. `morpholog --help` lists the commands.

If it is missing, [open an
issue](https://github.com/jordan-dimov/morpholog/issues) and tell us **what you
searched for**. Three of the first four features people asked us for already
existed, and they had not been able to find them. Your search term tells us
whether this index needs a new line or an example needs a better name.
