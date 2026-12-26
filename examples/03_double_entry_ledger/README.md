# Double-entry ledger

What if the books balance perfectly, and are still wrong?

This example is a small set of accounting books built from Morpholog rules. It refuses an entry that does not balance and an entry in a month that is closed. A mistake is corrected without erasing what was reported. You will:

1. watch a rule refuse an entry;
2. close a month, then correct a mistake in it;
3. break the report in a way that no rule notices;
4. ask what the books said before the correction.

You don't need to know accounting.

## How the books work

A business writes down each transaction as an *entry*. An entry is made of *lines*, usually two or more. A line puts an amount into an account (a *debit*) or takes it out of one (a *credit*). Buy a laptop for 100 in cash, and you debit equipment 100 and credit cash 100. Money you owe is a credit too: an account below zero is a debt.

One rule is about five hundred years old: inside each entry, debits equal credits.

Accountants work in months. At the end of a month they close it and report the figures. After that, nobody may slip a new entry into that month. If an entry turns out to be wrong, it is not edited. A new entry *replaces* it, and both stay on the record.

The report they rely on is the *trial balance*: for each account, its debits less its credits, over all months so far.

Morpholog stores *claims*: statements it has agreed to accept. An entry is a claim, and so is each of its lines. The trial balance is not stored. It is worked out from the lines each time you ask. [`ledger.morph`](ledger.morph) explains every rule in plain comments.

## Try it

You need:

- a `morpholog` binary;
- a checkout of this repository at the same version;
- PostgreSQL 18 or later.

[`docs/install.md`](../../docs/install.md) shows how to get them. You don't need Rust. Run every command from the root of the checkout.

### 1. Make a new database

Use a new, empty database. Never use one you care about.

```sh
createdb morpholog_ledger
export DATABASE_URL=postgres:///morpholog_ledger
morpholog init
M=examples/03_double_entry_ledger/ledger.morph
```

`init` notes that the database is open: anyone who can log in may act under any name. That is fine for practice.

### 2. Post an entry

A laptop, bought for 100 in cash on 10 April:

```sh
morpholog propose "$M" post_simple_entry --actor you --args-named '{"entry_id": "laptop", "posting_date": "2026-04-10", "debit_account": "equipment", "credit_account": "cash", "amount": "100"}'
```

The answer says `"status": "committed"`. It lists three claims: the entry and its two lines. It also queues a message, so that other systems can hear about the entry. You gave one amount, and the action wrote both lines from it. You didn't say which month the entry belongs to either. The ledger took it from the date.

### 3. Watch a rule work

Salaries of 3,000 are paid on 20 April: 2,400 to staff, and the rest is owed as tax. The rest is 600, but suppose someone types 500:

```sh
morpholog propose "$M" post_split_entry --actor you --args-named '{"entry_id": "salaries", "posting_date": "2026-04-20", "debit_account": "salaries", "debit_amount": "3000", "credit_a_account": "cash", "credit_a_amount": "2400", "credit_b_account": "tax_owed", "credit_b_amount": "500"}'
```

The answer says `"status": "rejected"` and names the rule, `balanced_posted_entry`. Under `compared` it shows the two totals: 3000 and 2900. This rule is an `invariant`: it must hold for every entry, always. Nothing was added to the books, and no message was queued. Look at the entries:

```sh
morpholog inspect claims --named "$M" --predicate JournalEntry
```

Only the laptop is there. Now post it with the right figure:

```sh
morpholog propose "$M" post_split_entry --actor you --args-named '{"entry_id": "salaries", "posting_date": "2026-04-20", "debit_account": "salaries", "debit_amount": "3000", "credit_a_account": "cash", "credit_a_amount": "2400", "credit_b_account": "tax_owed", "credit_b_amount": "600"}'
```

### 4. Close the month

A month is named by its first day:

```sh
morpholog propose "$M" close_period --actor you --args-named '{"period": "2026-04-01"}'
```

The answer has a `transition_id`. Keep it: you need it in step 7.

Now try to add an April entry after the close:

```sh
morpholog propose "$M" post_simple_entry --actor you --args-named '{"entry_id": "mouse", "posting_date": "2026-04-28", "debit_account": "equipment", "credit_account": "cash", "amount": "20"}'
```

It is refused by `period_is_open`. This check is a `require`: a gate on one action, at the moment it happens. It cannot be an invariant. If "no entry may be in a closed month" had to hold always, the entries already in April would break it, and you could never close April.

### 5. Correct a mistake

It is 10 May. The laptop cost 90, not 100. April is closed, so the ledger replaces the entry:

```sh
morpholog propose "$M" restate_entry --actor you --args-named '{"new_entry_id": "laptop_corrected", "prior_entry_id": "laptop", "posting_date": "2026-05-10", "debit_account": "equipment", "credit_account": "cash", "amount": "90"}'
```

The first entry is still on the record, with a link from the new one. The trial balance counts only the new one:

```sh
morpholog inspect derived "$M" TrialBalanceRow --named
```

| Account | Balance |
| --- | ---: |
| `cash` | -2490 |
| `equipment` | 90 |
| `salaries` | 3000 |
| `tax_owed` | -600 |

Add the four figures and you get zero, as you should.

### 6. Break the report

There is a tempting shortcut. Every line is on the record, so why not add up every line?

Copy the programme, so the original stays as it is:

```sh
cp "$M" /tmp/ledger_all_lines.morph
```

In the copy, find `define line_in_force`. It says which lines count. Replace the line below it with this one:

```
    JournalLine(entry, line, account, debit, credit)
```

You have taken off `and in_force(entry)`, so a replaced entry counts again. Before you go on, make a guess. What will the trial balance say for equipment? Will the four figures still add up to zero? Will any rule complain?

```sh
morpholog check /tmp/ledger_all_lines.morph
morpholog inspect derived /tmp/ledger_all_lines.morph TrialBalanceRow --named
```

`check` prints nothing, which means the programme fits together. The report now says:

| Account | Balance |
| --- | ---: |
| `cash` | -2590 |
| `equipment` | 190 |
| `salaries` | 3000 |
| `tax_owed` | -600 |

One laptop, counted twice. And the four figures *still add up to zero*. Both laptop entries balance, so adding both keeps the total at zero. Every rule in the programme still holds.

So a report that balances is not proof that it is right. Which entries count is a decision, and no total will make it for you. This ledger writes that decision down once, in `line_in_force`, and the report uses it everywhere.

### 7. Ask what was reported

What did the books say when April was closed? Use the `transition_id` you kept in step 4:

```sh
morpholog inspect derived "$M" TrialBalanceRow --named --as-of <transition_id>
```

Equipment is 100 and cash is -2500: the figures as they stood that day, mistake included. The correction changed the books from then on. It did not change what was reported.

## What this guarantees, and what it doesn't

**It guarantees** that every entry saved through Morpholog has at least one line and balances, that nothing but a correction was added to a month already closed, and that an entry is replaced at most once. A refused entry changes nothing in the books. The books can be read as they stood at any past moment.

**It assumes** that every change is proposed under this file. You just ran an edited copy on the same books. That copy only changed a report, but a copy without the balance rule could have posted an entry that does not balance. [`morpholog serve`](../../docs/embedder-integration.md#serving-callers-you-do-not-trust-morpholog-serve) keeps the file and the database out of the caller's hands. It assumes that `--actor you` is honest: it is a name you typed, and nobody checked it. It also assumes that the amounts, dates and accounts are the real ones. A laptop posted at 100 balances whether or not it cost 100.

**It does not guarantee** sensible accounting. Nothing stops an amount of zero or less, a correction dated in the past, or a misspelt account name, which becomes a new account. Anyone may post, close a month or correct an entry ([approval controls](../04_approval_controls/) shows how to decide who may). A closed month cannot be opened again, and you may close May before April. A correction always has two lines, whatever it replaces. And step 6 is the largest limit: the rules cannot tell you that your report counts the right things.

## The rules

`morpholog inspect guarantees "$M"` prints what the rules make impossible.

| Rule | What it says |
| --- | --- |
| `balanced_posted_entry` | In every entry, debits equal credits. |
| `journal_entry_has_lines` | Every entry has at least one line. Without this, an entry with no lines would balance. |
| `journal_entry_unique_by_entry_id` | An entry id names one entry. |
| `supersedes_unique_by_prior_entry_id` | An entry is replaced at most once, so a chain of corrections never splits. |

| Action | What it does |
| --- | --- |
| `post_simple_entry` | One debit and one credit of the same amount. |
| `post_split_entry` | One debit and two credits, each with its own amount. |
| `close_period` | Closes a month, named by its first day. |
| `restate_entry` | Replaces an entry. The new one belongs to the month of the entry it replaces. It works whether or not that month is closed. |

## How this page is checked

A test runs every `morpholog` command on this page, in order, and checks what each one answers. Running it needs Rust.

```sh
cargo test -p morpholog-cli --test tutorials_e2e
```
