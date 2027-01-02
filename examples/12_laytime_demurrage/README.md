# Laytime and demurrage: paying for a ship's delay

When a company charters a ship for a voyage, it gets a fixed time to load or unload,
called *laytime*. If it takes longer, it pays the owner for the delay by the day,
which is called *demurrage*. So the bill depends on exact times: when the clock
started, which hours count, and how many of them went past the allowance. The two
sides often disagree about it weeks later.

This example records each of those times and works out the delay and its price from
them. Say the charter allows 120 hours, and the agreed demurrage is 25,000 dollars a
day:

| | |
|---|---|
| The ship gives notice that it is ready | 1 March, 06:00 |
| The clock starts, 6 hours after the notice | 1 March, 12:00 |
| Time counted | 252 hours |
| Time past the allowance | 132 hours, which is 5.5 days |
| Owed | 137,500.00 dollars |

Nobody states the last three figures. `record_counting_interval` works out the length
of each stretch of time from its two ends, and the views `TimeOnDemurrage` and
`DemurrageDue` work out the rest when you read them. A settlement of 137,500.01 is
refused by `settlements_within_due`.

Going past the allowance breaks no rule. It is an ordinary outcome that the charter
puts a price on, so the record has to be able to hold it.

## Times, tonnes and dollars

A `Timestamp` is an exact moment, in UTC. A `Duration` is an exact length of time,
such as `PT120H`. Taking one moment from another gives a length, and adding a length
to a moment gives a moment. Comparisons read as words: `commenced_at at_or_before starts_at`.

An amount can carry a unit. Cargo is `Decimal[t]` and money is `Decimal[USD]`, so
tonnes cannot be added to dollars or compared with them. A unit is only a label.
Morpholog knows no exchange rates and no conversions. There is no "dollars per day"
unit either, so the price is the daily amount times a number of days, and the number
of days is `excess / duration(PT24H)`.

## The programme at a glance

| Claim | Meaning |
|---|---|
| `VoyageFixture(voyage, vessel, port, allowed)` | What was agreed: the ship, the port and the time allowed. |
| `NorTendered(nor, voyage, tendered_at)` | The ship's Notice of Readiness, and when it was given. One for each voyage. |
| `LaytimeCommenced(voyage, commenced_at)` | When the clock started. Once for each voyage. |
| `CountingInterval(interval, voyage, starts_at, ends_at, len)` | One stretch of time that counts, and its length. |
| `CargoOpsCompleted(voyage, completed_at)` | When loading or unloading finished. |
| `VesselCapacity(voyage, capacity)`, `CargoParcel(parcel, voyage, qty)` | How much the ship can carry, and each load, in tonnes. |
| `DemurrageRate(voyage, daily)`, `DemurrageSettled(settlement, voyage, amount)` | The agreed price of a day's delay, and each payment, in dollars. |

| Rule | What it refuses |
|---|---|
| `interval_length_is_its_span` | A stretch of time whose length is not its end minus its start. |
| `counted_time_follows_commencement` | Counting time before the clock has started. |
| `cargo_within_capacity` | More cargo than the ship can carry. |
| `settlements_within_due` | Settling more in total than the delay is worth. |
| `settlement_requires_rate` | A settlement before a daily price is agreed. |

| Act | What it does |
|---|---|
| `fix_voyage` | Records what was agreed. |
| `tender_nor`, `commence_laytime` | Records the notice, then starts the clock 6 hours after it. The caller cannot choose another time. |
| `record_counting_interval`, `complete_cargo_ops` | Records time that counts, then the end of the work. |
| `declare_capacity`, `load_parcel` | Records what the ship can carry, then each load. |
| `agree_demurrage_rate`, `settle_demurrage` | Records the daily price, then a payment. A payment needs the work finished and a price agreed. |

## Run it

With `morpholog` and PostgreSQL installed as in [the install guide](../../docs/install.md),
make a database for this example. Don't reuse one from another example, because two
examples can use the same name for different claims.

```bash
createdb morpholog_laytime
export DATABASE_URL=postgres:///morpholog_laytime
morpholog init
```

Then check the programme and propose the changes:

```bash
morpholog check examples/12_laytime_demurrage/laytime.morph
morpholog propose examples/12_laytime_demurrage/laytime.morph fix_voyage --actor broker \
  --args-named '{"voyage":"v1","vessel":"aurora","port":"rotterdam","allowed":"PT120H"}'
morpholog propose examples/12_laytime_demurrage/laytime.morph agree_demurrage_rate --actor broker \
  --args-named '{"voyage":"v1","daily":"25000"}'
morpholog propose examples/12_laytime_demurrage/laytime.morph tender_nor --actor master \
  --args-named '{"nor":"nor_1","voyage":"v1","tendered_at":"2026-03-01T06:00:00Z"}'
morpholog propose examples/12_laytime_demurrage/laytime.morph commence_laytime --actor agent \
  --args-named '{"voyage":"v1"}'
morpholog propose examples/12_laytime_demurrage/laytime.morph record_counting_interval --actor agent \
  --args-named '{"interval":"i1","voyage":"v1","starts_at":"2026-03-01T12:00:00Z","ends_at":"2026-03-12T00:00:00Z"}'
morpholog propose examples/12_laytime_demurrage/laytime.morph complete_cargo_ops --actor agent \
  --args-named '{"voyage":"v1","completed_at":"2026-03-12T00:00:00Z"}'
morpholog inspect derived examples/12_laytime_demurrage/laytime.morph DemurrageDue
morpholog propose examples/12_laytime_demurrage/laytime.morph settle_demurrage --actor owner \
  --args-named '{"settlement":"s1","voyage":"v1","amount":"137500.01"}'
```

`DemurrageDue` shows 137,500 dollars, and the settlement of one cent more is refused.
Change `amount` to `137500.00` and it is accepted.

[`laytime.morph`](laytime.morph) explains the domain and each rule from scratch. With
Rust installed, `cargo test -p morpholog-examples --test laytime_demurrage` runs the
example's tests.

## What it does not cover

- **Local time at the port.** Every time here is in UTC. Rules such as "working days
  when the weather allows" need a local calendar, recorded as claims from someone who
  publishes one. [Gas day cash-out](../27_gas_day_cash_out/) does this for the gas
  day.
- **Corrected times.** If the port corrects its times after a settlement, the
  settlement should stand and later figures should use the correction. [Verified
  revenue](../02_verified_revenue/) and [trade lifecycle](../10_trade_lifecycle/) show
  how.
- **Converting units.** A conversion factor comes from somewhere and applies from some
  date, so it would be recorded as a claim.
