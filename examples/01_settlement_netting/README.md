# Settlement netting: many payments into one

Two firms that trade with each other all day owe each other many small amounts, in
both directions. They can *net* them: add everything up, with a minus sign for what
goes the other way, and make one payment for the difference. That is safe only if
every amount was approved, the single payment is exactly the sum, and no amount is
counted in two payments. This example holds all three.

Say lines `l1` of 60 and `l2` of 40 are approved, and both are between the same two
parties. Netting them makes one settlement of 100 and marks both lines as netted.
These are refused, and the settlement record stays as it was:

| Proposed | Refused by |
|---|---|
| Netting `l1` again, after it is marked as netted | the check in `create_net_settlement` |
| Netting `l1` when old data has it in another settlement, and nobody marked it as netted | the rule `no_double_netting` |

The second row shows why there is a rule as well as a check. The check asks whether
the line is marked. The rule looks at the record as it would be after the change, and
finds `l1` in two settlements. So a mistake already in the data cannot be made worse.

## The programme at a glance

| Claim | Meaning |
|---|---|
| `LineAmount(line_id, amount)`, `Between(line_id, party_a, party_b)` | One amount owed, and the two parties it is between. |
| `ApprovedSettlementLine(line_id)` | The line is approved. |
| `NetSettlement(net_id, party_a, party_b, amount)` | One payment that replaces many lines. |
| `SettlementLine(line_id, net_id, amount)` | A line that is part of a settlement. |
| `Netted(line_id)` | The line has been netted. |

| Rule | What it refuses |
|---|---|
| `net_settlement_has_lines` | A settlement with no lines. |
| `net_amount_equals_lines` | A settlement whose amount is not the sum of its lines. |
| `no_double_netting` | A line in two settlements. |

The one act, `create_net_settlement(party_a, party_b, lines)`, takes a list of lines.
It checks that each is approved, is between the two parties and is not yet netted. It
then works out the total, records the settlement and its lines, and queues a
`NetSettlementCreated` notification for an outbox worker to deliver.

[`netting.morph`](netting.morph) explains the domain and each rule from scratch.

## Run it

`check` reads the rules and needs no database:

```bash
morpholog check examples/01_settlement_netting/netting.morph
```

No act here records or approves a line, so the whole scenario is in the tests, which
need Rust. These run the cases above in memory:

```bash
cargo test -p morpholog-examples --test settlement_netting
```

These run them against PostgreSQL, and check that a refusal leaves the claims, the
history and the notifications as they were. [CONTRIBUTING](../../CONTRIBUTING.md)
shows how to set up the test database:

```bash
DATABASE_URL='postgres:///morpholog_dev?port=55432' \
  cargo test -p morpholog-postgres --test integration -- \
    settlement_netting require_failure invariant_violation
```

## What it does not cover

- **Who may net.** [Approval controls](../04_approval_controls/) checks authority.
- **Correcting a settlement.** [Verified revenue](../02_verified_revenue/) replaces a
  figure and keeps the old one.
- **A limit on a running total.** See [insurance claim
  settlement](../05_insurance_claim_settlement/).
