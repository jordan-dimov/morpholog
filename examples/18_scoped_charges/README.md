# Scoped charges: a quantity from the right source

Some charges on an energy bill use the quantity a meter recorded. Others use a
quantity that somebody states, such as an agreed monthly amount. The tariff says
which source each charge uses. If an `if` in the billing engine makes that choice,
a mistake there can put a stated figure on a metered charge, and nothing refuses it.

In this example the choice is a rule of the record. Say the tariff prices
`energy` from the meter, and meter `m1` recorded 480. The engine proposes a line
for 500:

| | |
|---|---|
| The rule | `applied_quantity_follows_the_declared_source` |
| Proposed | 500, for the charge `energy` on meter `m1` |
| Saved | `proposed_qty` 500, `applied_qty` 480 |

The act works out `applied_qty` itself, so the caller cannot set it. The proposed
figure is kept beside it. The rule checks every saved line again, so no other act
could save a line with the wrong source's figure.

Without the meter reading, the same line is refused by `the_selected_source_exists`.
A charge that uses a stated quantity needs no reading at all.

The choice is written once, as `if(source = #meter, value MeterReading(meter, _), proposed_qty)`.
Only the side that applies is worked out. So one act serves both kinds of charge,
and a new source adds a case to it where it would otherwise need another act.

## The programme at a glance

| Claim | Meaning |
|---|---|
| `TariffCharge(charge, source)` | The source a charge uses, `#meter` or `#caller`. One for each charge, never changed. |
| `MeterReading(meter, qty)` | What a meter recorded. One reading for each meter, never removed. |
| `ChargeLine(line, charge, meter, proposed_qty, applied_qty)` | One line, with the quantity proposed and the quantity used. |

| Rule | What it refuses |
|---|---|
| `applied_quantity_follows_the_declared_source` | A line whose `applied_qty` is not the figure from the charge's own source. |
| `lines_name_a_declared_charge` | A line for a charge that is not in the tariff. Without this rule, the rule above would have nothing to check such a line against and would pass it. |
| `sources_are_the_known_two` | A charge with a source other than the two the rules know. |
| `the_selected_source_exists`, a check in `record_line` | A line for a metered charge when the meter has no reading. |

| Act | What it does |
|---|---|
| `declare_charge` | Adds a charge and its source to the tariff. |
| `read_meter` | Records a meter reading. |
| `record_line` | Adds a line, taking the quantity from the charge's source. |

## Run it

With `morpholog` and PostgreSQL installed as in [the install guide](../../docs/install.md),
make a database for this example. Don't reuse one from another example, because two
examples can use the same name for different claims.

```bash
createdb morpholog_scoped_charges
export DATABASE_URL=postgres:///morpholog_scoped_charges
morpholog init
```

Then check the programme and propose the changes:

```bash
morpholog check examples/18_scoped_charges/scoped_charges.morph
morpholog propose examples/18_scoped_charges/scoped_charges.morph declare_charge \
  --actor tariff_desk --args-named '{"charge":"energy","source":"meter"}'
morpholog propose examples/18_scoped_charges/scoped_charges.morph read_meter \
  --actor meter_reader --args-named '{"meter":"m1","qty":"480"}'
morpholog propose examples/18_scoped_charges/scoped_charges.morph record_line \
  --actor billing_engine \
  --args-named '{"line":"line_1","charge":"energy","meter":"m1","proposed_qty":"500"}'
```

The answer to the last one shows the line saved with 500 proposed and 480 used.

[`scoped_charges.morph`](scoped_charges.morph) explains the domain and each rule
from scratch.

## What it does not cover

- **Different steps for different cases.** Here only a value depends on the
  source. [Stock allocation](../25_stock_allocation/) has an act that takes
  different steps.
- **Corrected readings, and several readings for one meter.** The example covers one
  period. A real system would give each reading an id, and each line would name the
  reading it used.
- **Billing periods, prices and money.** [Metered billing](../15_metered_billing/)
  has prices and rounding.
