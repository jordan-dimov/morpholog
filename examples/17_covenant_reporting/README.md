# Covenant reporting: a loan's dates, checked by rule

A company that borrows a large sum promises to keep its finances within limits,
called covenants. Every three months it must test them, and send the bank a signed
certificate within 45 days. If the certificate is late, the loan often costs more
for each day it is missing. So the dates and the number of days late are worth
money, and if people work them out by hand, a mistake of one day is easy to miss.

Here the record works them out. Whoever proposes a date or a day count still
states it, and it is refused unless it is exactly right.

Say the first test period ends on 30 November 2026. Three calendar months later is
28 February 2027, because February has no 30th:

| | Proposed | The record's own figure | Answer |
|---|---|---|---|
| The next period's end | 2 March 2027 | 28 February 2027 | refused by `periods_follow_three_month_anniversaries` |
| The next period's end | 28 February 2027 | 28 February 2027 | accepted |
| Days late on 20 January 2027 | 5 | 6, since the deadline was 14 January | refused by `overdue_notices_state_the_records_own_lateness` |
| Days late on 20 January 2027 | 6 | 6 | accepted |

Two parts of the language do this. `span(P3M)` moves a date by calendar months,
stopping at the last day of a shorter month. Taking one date from another gives
the number of days between them.

## The programme at a glance

| Claim | Meaning |
|---|---|
| `Facility(facility, first_period_ends)` | The loan, with the date its first test period ends. |
| `TestPeriod(facility, period, ends_on)` | One test period. Never removed. |
| `Follows(next, prior)` | Which period comes after which. Each period has at most one before it and one after it. |
| `Certificate(facility, period, delivered_on)` | A certificate the bank received. Never removed. |
| `Timely(period)` | The certificate arrived in time. |
| `Overdue(period, as_of, days_late)` | A notice that nothing had arrived by a date, with the number of days late. |

| Rule | What it refuses |
|---|---|
| `periods_follow_three_month_anniversaries` | A next period that does not end exactly three calendar months after the one before. |
| `follows_links_periods_of_one_facility` | A link between periods of two loans, or to a period that is not on record. |
| `certificates_name_their_period`, `overdue_notices_name_a_period` | A certificate or a notice for a period that is not on record. |
| `timely_certificates_landed_inside_the_window`, `timely_standing_names_a_certificate` | Calling a period timely when its certificate came after day 45, is dated before the period ended, or does not exist. |
| `overdue_notices_state_the_records_own_lateness` | A notice whose `days_late` is not the number of days from the deadline to the notice. |
| `overdue_notices_follow_the_deadline` | A notice before the deadline has passed. |
| `overdue_notices_precede_any_delivery` | A notice dated on or after the day the certificate arrived. It works the other way too: once a notice stands, a certificate cannot be dated on or before its day. |

| Act | What it does |
|---|---|
| `open_facility` | Records the loan and its first period. |
| `schedule_next_period` | Adds the next period. |
| `submit_certificate` | Records a certificate, on time or late. |
| `accept_timely` | Marks a period's certificate as on time. |
| `declare_overdue` | Records an overdue notice. |

## Run it

With `morpholog` and PostgreSQL installed as in [the install guide](../../docs/install.md),
make a database for this example. Don't reuse one from another example, because two
examples can use the same name for different claims.

```bash
createdb morpholog_covenant_reporting
export DATABASE_URL=postgres:///morpholog_covenant_reporting
morpholog init
```

Then check the programme and propose the changes:

```bash
morpholog check examples/17_covenant_reporting/covenant_reporting.morph
morpholog propose examples/17_covenant_reporting/covenant_reporting.morph open_facility \
  --actor agent_bank \
  --args-named '{"facility":"fac_2026_rcf","first_period":"fp_1","first_period_ends":"2026-11-30"}'
morpholog propose examples/17_covenant_reporting/covenant_reporting.morph schedule_next_period \
  --actor agent_bank \
  --args-named '{"facility":"fac_2026_rcf","prior":"fp_1","next":"fp_2","ends_on":"2027-03-02"}'
```

The last one is refused. Change `ends_on` to `2027-02-28` and it is accepted.

[`covenant_reporting.morph`](covenant_reporting.morph) explains the domain and each
rule from scratch.

## What it does not cover

- **Whether the borrower met its covenants.** A certificate that reports a broken
  covenant is still a valid certificate, so it is recorded. What the bank does
  about it is another decision.
- **Working days and holidays.** They change over time, so they would be recorded
  as claims, from someone with the authority to publish them.
- **Fixed quarter ends.** Three months after 30 September is 30 December, so this
  rule cannot produce 31 March, 30 June, 30 September and 31 December. A loan with
  those dates would record them, and replace the three-month rule.
- **Correcting a notice sent by mistake.** [Verified
  revenue](../02_verified_revenue/) shows how to replace a figure and keep the old
  one.
