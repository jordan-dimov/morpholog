# Borrowing base: a loan limited by its collateral

A lender lends against assets the borrower pledges, its collateral. It does not
lend their full value. It sets an *advance rate*, such as 80%, and the total drawn
must stay within that share of the collateral. In this example that limit is a rule
of the record, so a drawdown that would break it cannot be saved.

Say facility `f1` has an advance rate of 80% and collateral worth 100:

| Step | Limit | Total drawn | Answer |
|---|---|---|---|
| Draw 80 | 80 | 80 | accepted, exactly at the limit |
| Draw 40 more | 80 | 120 | refused by `outstanding_within_advance_limit` |
| Pledge another 50 of collateral | 120 | 80 | accepted |
| Draw 40 again | 120 | 120 | accepted |

The refused drawdown adds no drawdown record and queues no payment request.

## Exact rules and rounded reports

The limit is written with a multiplication, `drawn <= advance_rate * collateral`.
Written with a division, `drawn / collateral <= advance_rate`, it would depend on how
the division is rounded. So the decision uses the first form and is exact.

`FacilityUtilisation` is a view of how much of the collateral's value has been drawn.
It divides, so its figure may be rounded. That suits a report, and no rule uses it.
It is worked out each time it is read and never stored.

## The programme at a glance

| Claim | Meaning |
|---|---|
| `Facility(facility, advance_rate)` | The loan and its advance rate, a fraction such as `0.80`. |
| `EligibleCollateral(facility, asset, collateral_value)` | One pledged asset and its value. An asset can be pledged once. |
| `Drawdown(facility, draw_id, amount)` | One amount of money drawn. |

| View | What it shows |
|---|---|
| `FacilityUtilisation(facility, utilisation)` | The total drawn divided by the total collateral, for each facility that has collateral. |
| `AssetValue(asset, figure)` | The value of each pledged asset, without naming the facility. |

| Rule | What it refuses |
|---|---|
| `outstanding_within_advance_limit` | Drawing more in total than the advance rate times the collateral. |
| `advance_rate_within_unit_interval` | An advance rate outside 0 to 1. |
| `collateral_value_is_positive` | Collateral worth nothing or less. This also means the view never divides by zero. |
| `drawdown_amount_is_non_negative` | A negative drawdown, which would be a repayment. |
| `facility_unique_by_facility`, `eligible_collateral_unique_by_asset` | A second facility under one id, and a second pledge of one asset. |

| Act | What it does |
|---|---|
| `open_facility` | Records a facility and its advance rate. |
| `pledge_collateral` | Adds an asset, which raises the limit. |
| `draw` | Records a drawdown and asks another system for the payment. The rule above holds the limit. |

## Run it

With `morpholog` and PostgreSQL installed as in [the install guide](../../docs/install.md),
make a database for this example. Don't reuse one from another example, because two
examples can use the same name for different claims.

```bash
createdb morpholog_borrowing_base
export DATABASE_URL=postgres:///morpholog_borrowing_base
morpholog init
```

Then check the programme and propose the changes:

```bash
morpholog check examples/11_borrowing_base/borrowing_base.morph
morpholog propose examples/11_borrowing_base/borrowing_base.morph open_facility \
  --actor lender --args-named '{"facility":"f1","advance_rate":"0.80"}'
morpholog propose examples/11_borrowing_base/borrowing_base.morph pledge_collateral \
  --actor lender --args-named '{"facility":"f1","asset":"warehouse","collateral_value":"100"}'
morpholog propose examples/11_borrowing_base/borrowing_base.morph draw \
  --actor borrower --args-named '{"facility":"f1","draw_id":"d1","amount":"80"}'
morpholog propose examples/11_borrowing_base/borrowing_base.morph draw \
  --actor borrower --args-named '{"facility":"f1","draw_id":"d2","amount":"40"}'
morpholog propose examples/11_borrowing_base/borrowing_base.morph pledge_collateral \
  --actor lender --args-named '{"facility":"f1","asset":"stock","collateral_value":"50"}'
morpholog propose examples/11_borrowing_base/borrowing_base.morph draw \
  --actor borrower --args-named '{"facility":"f1","draw_id":"d2","amount":"40"}'
morpholog inspect derived examples/11_borrowing_base/borrowing_base.morph FacilityUtilisation
```

The first draw of 40 is refused. The second is accepted, after the new pledge.

[`borrowing_base.morph`](borrowing_base.morph) explains the domain and each rule from
scratch. With Rust installed, `cargo test -p morpholog-examples --test borrowing_base`
runs the example's tests.

## What it does not cover

- **A limit on how much of the collateral one customer may make up,** such as 10% of
  the total. As a plain rule it would refuse the first pledge, which is always 100%
  of the total. The usual answer counts only part of a large customer's assets, with
  `min`, as [insurance claim settlement](../05_insurance_claim_settlement/) does.
- **Repayments.** Here the total drawn only grows.
- **Which assets are eligible,** such as no invoices past their due date. That would
  be a check in `pledge_collateral`.
