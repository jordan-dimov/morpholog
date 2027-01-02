# Charging years: a bill that stays inside one year

In Great Britain, the charges for using the local electricity network change on 1
April each year. Each charging year, 1 April to 31 March, has its own published sheet
of rates. A billing run uses one sheet, so a run that crosses 1 April would price
some days at the wrong year's rates. If only the billing code checks this, a run that
skips the check is on the books.

Here the record refuses it:

| Run | Sheet named | Answer |
|---|---|---|
| 10 April to 9 July 2026 | the sheet from 1 April 2026 | accepted, and recorded under charging year 2026 |
| 10 March to 9 April 2027 | the sheet from 1 April 2026 | refused by `the_period_stays_inside_one_charging_year` |
| 10 April to 9 July 2026 | the sheet from 1 April 2025 | refused by `the_sheet_is_the_years_sheet` |

The last row is an engine that loaded last year's file. The record cannot see which
file the engine read, so the run has to name it, and the rules then check that it is
the sheet for the run's own year. The charging year itself is worked out by the act,
and the caller cannot state it.

Two functions do this:

- `period_index(anchor, span, at)` says which period a date falls in, counted from
  a starting date. With yearly periods counted from 1 April 2000, 10 April 2026 is
  in period 26.
- `period_start_of(anchor, span, index)` goes the other way. Period 26 starts on 1
  April 2026, which is the date on the sheet the run must name.

The year 2000 is only where the counting starts. The record shows the year as 2026.

## The programme at a glance

| Claim | Meaning |
|---|---|
| `RateSheet(sheet, year_starts_on)` | A published sheet of rates, and the day its year starts. |
| `BillingRun(run, starts_on, ends_on, charging_year, rate_sheet)` | One run: its first and last day, the charging year, and the sheet it used. Never removed. |

| Rule | What it refuses |
|---|---|
| `the_period_stays_inside_one_charging_year`, a check in `open_run`, and `runs_stay_inside_one_charging_year` | A run that crosses 1 April. |
| `runs_record_their_own_charging_year` | A run recorded under a year other than its own. |
| `the_date_is_an_anniversary`, a check in `publish_rates` | A sheet whose year does not start on 1 April. |
| `the_sheet_is_the_years_sheet`, a check in `open_run`, and `runs_price_from_their_years_sheet` | A run that names another year's sheet, or one nobody published. |
| `the_period_runs_forwards`, a check in `open_run`, and `runs_run_forwards` | A run that ends before it starts. |

Three of these appear twice. The check in the act refuses the proposal and names the
problem. The rule holds for every saved run, so no other act could save one that
breaks it.

The acts are `publish_rates`, which records a sheet, and `open_run`, which records a
run.

## Run it

With `morpholog` and PostgreSQL installed as in [the install guide](../../docs/install.md),
make a database for this example. Don't reuse one from another example, because two
examples can use the same name for different claims.

```bash
createdb morpholog_charging_years
export DATABASE_URL=postgres:///morpholog_charging_years
morpholog init
```

Then check the programme and propose the changes:

```bash
morpholog check examples/19_charging_years/charging_years.morph
morpholog propose examples/19_charging_years/charging_years.morph publish_rates \
  --actor regulator --args-named '{"sheet":"sheet_2026","year_starts_on":"2026-04-01"}'
morpholog propose examples/19_charging_years/charging_years.morph open_run \
  --actor billing_engine \
  --args-named '{"run":"r1","starts_on":"2026-04-10","ends_on":"2026-07-09","rate_sheet":"sheet_2026"}'
morpholog propose examples/19_charging_years/charging_years.morph open_run \
  --actor billing_engine \
  --args-named '{"run":"r2","starts_on":"2027-03-10","ends_on":"2027-04-09","rate_sheet":"sheet_2026"}'
```

The last one is refused, because the run crosses 1 April 2027.

[`charging_years.morph`](charging_years.morph) explains the domain and each rule from
scratch.

## What it does not cover

- **The rates themselves, and money.** The sheet has only an id and a start date.
  [Metered billing](../15_metered_billing/) has prices and rounding, and [scoped
  charges](../18_scoped_charges/) has charges that take their quantity from
  different sources.
- **Splitting a run that crosses 1 April into two.** That is for the application to
  do before it proposes them.
- **Other period rules.** The same two functions work with monthly periods, counted
  from the 1st, or from the 15th if that is what the contract says.
