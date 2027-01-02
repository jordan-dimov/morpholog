# Metered billing: a bill correct to the penny

An energy supplier bills a customer by multiplying a measured volume by a rate,
and the answer is almost never a whole number of pennies. How it is rounded is a
convention. If it lives only in the billing engine's code, a later change can alter
it without anyone noticing. In this example the convention is a rule of the record. The engine proposes each figure, Morpholog works it out again, and a
figure that is a penny out is refused.

Take 137 kWh at 24.5p. That is 3,356.5p, or 33.565 pounds. The rule rounds to the
nearest penny, with exact halves away from zero, so the line must say 33.57. An
engine that rounds down proposes 33.56 and is refused:

| | |
|---|---|
| The rule | `line_net_is_the_rounded_recompute`: `net_gbp = round(raw, penny)`, where `raw` is `(rate_p_per_kwh * volume_kwh) / 100` |
| Proposed | `net_gbp` 33.56 |
| Refused with | `33.56 = 33.57` |

VAT is rounded in the same way, from a rate declared on the record. An invoice is
sealed at the sum of its rounded lines, VAT included. A credit note takes the line's own figures
with the sign turned, so nobody can round them a second time.

## The programme at a glance

| Claim | Meaning |
|---|---|
| `VatRate(rate_id, rate)` | A VAT rate, under its own id. |
| `ChargeLine(line, invoice, rate_p_per_kwh, volume_kwh, net_gbp, vat_rate_id, vat_gbp)` | One line of an invoice, with the figures the engine worked out. |
| `InvoiceSealed(invoice, total_gbp)` | The invoice is closed at this total. |
| `CreditNote(credit, reverses, net_gbp, vat_gbp)` | A billed line reversed. A line can be credited once. |

| Rule | What it refuses |
|---|---|
| `line_net_is_the_rounded_recompute` | A net figure other than `round((rate * volume) / 100, 0.01)`. |
| `line_vat_is_the_rounded_recompute` | A VAT figure other than the rounded net times the rate the line names. |
| `every_line_names_a_declared_rate` | A line whose VAT rate nobody declared. Without this rule, the VAT rule would have nothing to check such a line against and would pass it. |
| `vat_rate_is_a_fraction`, `charge_inputs_are_non_negative` | A VAT rate outside 0 to 1, and a negative tariff or volume. A credit has a claim of its own, so a negative line cannot pass as one. |
| `sealed_total_is_the_sum_of_its_lines` | A total that is not the sum of the rounded lines and their VAT. Adding first and rounding once gives another answer: two lines of 0.4p come to 0.00 line by line, and to 0.01 if added first. |
| `a_credit_copy_negates_its_line`, `every_credit_reverses_a_line` | A credit whose figures are not the line's own with the sign turned, and a credit for no line. |

| Act | What it does |
|---|---|
| `declare_vat_rate` | Records a VAT rate. |
| `add_charge_line` | Adds a line to an open invoice. |
| `seal_invoice` | Closes an invoice that has at least one line. |
| `credit_line` | Reverses a line of a sealed invoice. The caller names the line, and the act works out the figures. |

## Run it

With `morpholog` and PostgreSQL installed as in [the install guide](../../docs/install.md),
make a database for this example. Don't reuse one from another example, because two
examples can use the same name for different claims.

```bash
createdb morpholog_metered_billing
export DATABASE_URL=postgres:///morpholog_metered_billing
morpholog init
```

Then check the programme and propose the changes:

```bash
morpholog check examples/15_metered_billing/metered_billing.morph
morpholog propose examples/15_metered_billing/metered_billing.morph declare_vat_rate \
  --actor tax_admin --args-named '{"rate_id":"vat_reduced","rate":"0.05"}'
morpholog propose examples/15_metered_billing/metered_billing.morph add_charge_line \
  --actor billing_engine \
  --args-named '{"line":"line_1","invoice":"inv_1","rate_p_per_kwh":"24.5","volume_kwh":"137",
                 "net_gbp":"33.56","vat_rate_id":"vat_reduced","vat_gbp":"1.68"}'
```

The last one is refused. Change `net_gbp` to `33.57` and it is accepted.

[`metered_billing.morph`](metered_billing.morph) explains the domain and each rule
from scratch.

## What it does not cover

- Correcting an invoice after it is sealed. [Verified
  revenue](../02_verified_revenue/) shows how to replace a figure and keep the old
  one.
- Which billing period a volume belongs to.
