# Morpholog

**Make business rules explicit. Enforce them independently.**

AI can build the application around the rules. Morpholog keeps its important business decisions under rules you control.

Business software is full of rules. Who may approve a payment? How much stock can be allocated? When can a trade settle? What happens when a figure is corrected?

Today those rules are spread across application code, database queries, validation layers and background jobs. The same rule is often written in several places, so the copies drift apart. When something goes wrong, it is hard to find out why a decision was made.

Morpholog is an open-source language and runtime for governing business records and decisions, built on Rust and PostgreSQL. You describe what the business allows, requires and forbids. People, applications and AI agents propose actions. Morpholog checks each one against the rules and the current record. If it is allowed, the change is saved in one transaction and recorded. If not, the business record does not change, and Morpholog says why.

The aim is less business logic scattered through your software, and decisions that can be checked without trusting the application that proposed them.

## A small example

Here is part of a double-entry ledger:

```morph
predicate JournalEntry(entry_id: Subject, posting_date: Date, period: Date)
    unique by (entry_id)
predicate JournalLine(entry_id: Subject, line_no: Decimal, account: Subject, debit_amount: Decimal, credit_amount: Decimal)
predicate PeriodClosed(period: Date)

invariant balanced_posted_entry:
    let debits = (sum(d | JournalLine(entry_id: entry, debit_amount: d, ..)))
    let credits = (sum(c | JournalLine(entry_id: entry, credit_amount: c, ..)))
    JournalEntry(entry, _, _) implies debits = credits

transformation post_simple_entry(
    entry_id, posting_date,
    debit_account, credit_account, amount
):
    require entry_id_unused: not JournalEntry(entry_id, _, _)
    let period = month_of(posting_date)
    require period_is_open: not PeriodClosed(period)
    admit JournalEntry(entry_id, posting_date, period)
    admit JournalLine(entry_id, 1, debit_account, amount, 0)
    admit JournalLine(entry_id, 2, credit_account, 0, amount)
    emit JournalEntryPosted(entry_id)
```

Read it line by line:

- Each `predicate` declares a kind of record: an entry, a line of an entry, a closed period. `unique by` says an entry id names one entry. A line is numbered within its entry, so two lines with the same account and amount stay two lines.
- The `invariant` is a rule about the records: for every entry, the debits add up to the credits. Every change is checked against it.
- The `transformation` is an action, and the only way records change. It `require`s that the entry is new. It takes the period from the posting date (`month_of`, defined in the whole ledger, gives the first day of the date's month), so no one can file an entry in a month other than its own. It `require`s that month to be open, `admit`s the entry and its two numbered lines, and `emit`s a notification for other systems.

Rules and actions are Morpholog's two building blocks, and everything else is built from them.

An entry that does not balance is refused, and the business record stays as it was. Here the refusal names the rule, the entry and the figures that disagreed:

```json
{
  "status": "rejected",
  "rule": "balanced_posted_entry",
  "witness": [{ "var": "entry", "value": { "type": "subject", "value": "entry_002" } }],
  "compared": { "op": "=", "left": { "type": "decimal", "value": "100" }, "right": { "type": "decimal", "value": "90" } }
}
```

Morpholog calls a record a **claim**: something stated under someone's authority at a moment, not a neutral fact. So a correction is a new claim that replaces the old one, not an edit that erases it.

The [whole ledger](examples/03_double_entry_ledger/) also closes months and corrects entries after their month is closed. Its trial balance counts each correction in place of the entry it corrects, and can be rebuilt at any past moment.

## Where it fits

Morpholog is not a general-purpose language, and you do not write your application in it. Your application stays in Python, Rust or whatever it is written in, and proposes actions. Morpholog decides which of them are accepted, and keeps the record of why.

```text
   person, application, optimiser, AI agent
                     |
                     |  proposes an action
                     v
             +----------------+
             |   Morpholog    |   rules and the record
             +----------------+
                |            |
       accepted |            |  refused
                v            v
         the record,      the reason, with the rule
       and notifications  and values where it has them;
                |         the record does not change
                v
      ETRM, ERP, ledger, workflow
```

It runs beside the systems you have. Its tables can sit in your existing PostgreSQL database, in their own schema. It differs from what is already in your stack:

- A database `CHECK` constraint sees one row. A Morpholog rule can span many records, and its refusal says which case broke it.
- A policy engine such as OPA or Cedar answers a question about the inputs it is given. Morpholog decides over the record itself, as part of the change, and keeps the history that results.
- A workflow engine orders steps. Morpholog decides whether each step that changes the record is allowed.

You reach it through the command line, a typed Python client generated from your rules, Rust libraries, and SQL views. [How embedding works](docs/embedder-integration.md).

## Why it matters

**The rules hold whoever proposes the change.** A Morpholog programme describes the rules, the actions and the figures they compute. Every change made through Morpholog is checked against that programme, whichever application or agent proposed it.

Morpholog generates SQL views, history views and a typed Python client from the programme. An application may still repeat a check to help its user, and some business logic stays outside the programme. The application is still yours to write, but the rules Morpholog enforces do not depend on it being written correctly.

**A broken state is refused, not repaired later.** A trade past its limit, a payment without authority, a shipment that allocates more stock than exists: each is refused inside the transaction that would have saved it. An optimiser or an AI agent can propose anything. Through Morpholog it cannot save what the rules forbid, and there is no flag that turns the rules off.

**The past stays explainable.** Prices are corrected, authority is withdrawn, contracts are amended. A decision made yesterday still has to make sense in terms of what was known yesterday. Morpholog records each change, who made it and the rules it passed. You can rebuild the record at any past moment, and export a tamper-evident history that someone else can check.

**Change the rules without guessing.** Before you tighten a limit, `rehearse` re-decides every change accepted so far under the new rules. It reports each one whose outcome would differ, and names the rule when a change would now be refused. It covers only accepted changes, so it does not show what the new rules would now let in.

## See it in real applications

Each example's rules are tested against PostgreSQL; nothing is mocked.

| Example | What Morpholog takes care of |
|---|---|
| [Stock allocation](examples/25_stock_allocation/) | One `ship` action visits every allocation on a shipment, splits an item or ships it whole, keeps stock conserved, and follows the product tree. |
| [Trade lifecycle](examples/10_trade_lifecycle/) | Desk authority, a net position limit, settlement against the official price in force, and price corrections that leave earlier settlements standing. |
| [Margin call run](examples/14_margin_call_run/) | A risk engine's day of calls is refused if it misses an account, includes one it should not, or gets an amount wrong. |
| [Verified revenue](examples/02_verified_revenue/) | A figure is approved for a use, relied on, then corrected, and every decision along the way stays defensible. |

[All the examples](examples/README.md), by business problem, by domain, and by what you want to write.

## Get started

Download the binary for Linux (x86_64 or arm64) or macOS (Apple Silicon) from the [releases page](https://github.com/jordan-dimov/morpholog/releases), or [build from source](docs/install.md). Then:

```bash
git clone https://github.com/jordan-dimov/morpholog.git
cd morpholog
morpholog check examples/03_double_entry_ledger/ledger.morph
```

`check` validates a programme without a database and points at the exact line of any problem. To save changes, read the record as it stood, and see refusals, follow [the developer introduction](docs/developer-intro.md). It builds a small governed ledger end to end, for someone who knows Python and SQL. You will need PostgreSQL 18 or later.

## What it is, and what it is not

Morpholog is under active development. It does not replace PostgreSQL, a user interface, a workflow engine or an AI model.

Its guarantees hold for changes made through it. Ordinary database permissions let only Morpholog's role write its tables. A superuser can still edit them directly, as with any database. `audit verify` catches an edit that leaves the records and the history disagreeing, and one that rewrites both, if you shared a fingerprint of the history beforehand.

Speed depends on the rules, the data and the indexes. A saved change takes about 9ms at worked-example scale. Where rules compile to SQL and their indexes are in place, a change checks only the records it touches, and stays under 10ms from 1,000 to 100,000 records. Other rules are checked in memory and grow with the data, to about 1.5s per change at 100,000 records.

[Common questions](docs/developer-intro.md#questions-you-are-probably-asking) · [Documentation](docs/README.md) · [How it works](docs/computational-model.md) · [Scope and ambition](docs/scope-and-ambition.md) · [Roadmap](docs/roadmap.md)

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
