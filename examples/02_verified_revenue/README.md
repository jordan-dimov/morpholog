# Verified revenue

A bank relied on a figure in June. In July the figure was corrected. Was the June decision wrong?

This example keeps a revenue figure, the permissions to use it, and the decisions that relied on it. You will:

1. see a decision refused because nobody approved the figure *for that use*;
2. correct the figure, and see what the correction withdraws and what it leaves alone;
3. try a stricter rule that sounds right, and find what it would have stopped.

## Why this matters

A large battery earns money by storing power when it is cheap and selling it when it is dear. Several parties care about what it earned in a quarter. The bank that lent the money tests it against the loan's conditions, which is called a *covenant test*. Investor relations puts it in a report. An independent verifier signs it off, and sometimes corrects it weeks later.

The figure is the same for everyone. What differs is what each party may do with it. The usual record is a set of emails and spreadsheets, and someone has to piece together who approved what, and when. Here each step is a claim on one record: a statement Morpholog agreed to accept because it broke no rule.

- A **figure** is never edited. A correction is a new figure, linked to the old one.
- An **approval** lets a figure be used for one purpose. It can be withdrawn. The programme calls it *standing*, and `AdmissibleFor` is the claim that one is in force.
- A **decision** names the figure it relied on. It stays on the record for good.

[`verified_revenue.morph`](verified_revenue.morph) explains every rule in plain comments.

## Try it

You need:

- a `morpholog` binary;
- a checkout of this repository at the same version;
- PostgreSQL 18 or later.

[`docs/install.md`](../../docs/install.md) shows how to get them. You don't need Rust. Run every command from the root of the checkout.

### 1. Make a new database

Use a new, empty database. Never use one you care about.

```sh
createdb morpholog_revenue
export DATABASE_URL=postgres:///morpholog_revenue
morpholog init
M=examples/02_verified_revenue/verified_revenue.morph
```

`init` notes that the database is open: anyone who can log in may act under any name. That is fine for practice.

### 2. Record the verified figure

The verifier signs off 92,000 for the first quarter. The figure gets an id of its own, `v1`:

```sh
morpholog propose "$M" admit_independent_verification --actor verifier --args-named '{"asset": "battery_1", "period": "2026_q1", "amount": "92000", "verification_id": "v1"}'
```

The answer says `"status": "committed"`. It also queues a message, so that other systems can hear about the figure.

### 3. Rely on it too early

Investor relations approves the figure for its report:

```sh
morpholog propose "$M" grant_standing --actor investor_relations --args-named '{"verification_id": "v1", "purpose": "investor_reporting", "authority": "investor_relations", "grant_id": "g1"}'
```

The figure is verified, and it has an approval. Can the bank use it for its June test?

```sh
morpholog propose "$M" admit_debt_service_revenue --actor bank --args-named '{"asset": "battery_1", "period": "2026_q1", "amount": "92000", "decision_id": "june_test", "verification_id": "v1"}'
```

No. The answer says `"status": "rejected"` and names `live_standing_for_debt_service`. The approval was for another purpose. No decision was recorded, and no message was queued:

```sh
morpholog inspect claims --named "$M" --predicate DebtServiceRevenue
```

This prints an empty list. The bank's credit committee has to approve the figure for the bank's own use. Then the same test goes through:

```sh
morpholog propose "$M" grant_standing --actor credit_committee --args-named '{"verification_id": "v1", "purpose": "bank_debt_service", "authority": "credit_committee", "grant_id": "g2"}'
morpholog propose "$M" admit_debt_service_revenue --actor bank --args-named '{"asset": "battery_1", "period": "2026_q1", "amount": "92000", "decision_id": "june_test", "verification_id": "v1"}'
```

Keep the `transition_id` from the second answer. You need it in step 5.

### 4. Correct the figure

In July the verifier finds a mistake. The figure should be 91,000:

```sh
morpholog propose "$M" correct_independent_verification --actor verifier --args-named '{"asset": "battery_1", "period": "2026_q1", "new_amount": "91000", "new_verification_id": "v2", "prior_verification_id": "v1"}'
```

Look at the approvals now in force, then at the bank's decisions:

```sh
morpholog inspect claims --named "$M" --predicate AdmissibleFor
morpholog inspect claims --named "$M" --predicate DebtServiceRevenue
```

The first list is empty. The correction withdrew both approvals in the same step, because they were given to the old figure. The second list still has `june_test`, with 92,000 and `v1`. The bank did rely on that figure, and it was allowed to.

Can the bank run a new test on the corrected figure?

```sh
morpholog propose "$M" admit_debt_service_revenue --actor bank --args-named '{"asset": "battery_1", "period": "2026_q1", "amount": "91000", "decision_id": "july_test", "verification_id": "v2"}'
```

Not yet. It is refused by the same gate as before. Someone has to approve the new figure first.

### 5. Defend the June decision

Someone asks: was the June test allowed? Today's record has no approval for `v1`. Ask what the record said when the test was made, with the `transition_id` you kept:

```sh
morpholog inspect claims --named "$M" --predicate AdmissibleFor --as-of <transition_id>
```

Both approvals are there. The test was made while its approval was in force.

### 6. Try a stricter rule

The June test now stands on the record with no approval in force behind it. That may look like a gap. A tempting fix is a rule for the whole record: *every covenant test must have an approval in force*.

Copy the programme, so the original stays as it is:

```sh
cp "$M" /tmp/revenue_strict.morph
```

An `invariant` is a rule that must hold for the whole record, after every change. Add this one at the end of the copy:

```
invariant every_test_has_live_standing:
    DebtServiceRevenue(verification_id: v, ..) implies AdmissibleFor(v, #bank_debt_service)
```

It reads: if there is a covenant test on figure `v`, then `v` has an approval for the bank's use. The `..` stands for the fields the rule doesn't care about, and `#bank_debt_service` is a fixed name.

Before you go on, make a guess. The record has five committed actions: the figure, two approvals, the June test and the correction. `rehearse` decides each one again under the new rules, and changes nothing. Which would the stricter rule refuse?

```sh
morpholog check /tmp/revenue_strict.morph
morpholog rehearse /tmp/revenue_strict.morph
```

Its answer includes:

```text
"transitions_replayed": 5,
"totals": {
  "same": 4,
  "different_delta": 0,
  "would_reject": 1,
```

The June test is not the one refused. It had its approval. The refused action, under `"differences"`, is `correct_independent_verification`. Under this rule, once a bank has relied on a figure, the verifier *can never correct it*. The rule meant to protect the decision would protect the mistake. (`final_record` says the same of the record as it stands: it already breaks this rule.)

That is why the programme checks the approval with a `require` instead: a gate on one action, at the moment it happens. Whether the bank was allowed to rely on the figure was settled in June.

## What this guarantees, and what it doesn't

**It guarantees** that each decision saved through Morpholog named a figure on the record, with its right amount, and that an approval for that purpose was in force at that moment. A correction withdraws every approval of the figure it replaces, leaves the figure and the decisions as they were, and always brings a new figure, never an old one back. An approval withdrawn with `revoke_standing` cannot be given again for that figure.

**It assumes** that people are who they say they are, and this example checks *none* of it. `--actor` is who sends the action, and `authority` is who the record names as approving. In step 3 you typed `credit_committee` for both, and it was accepted. The record says which authority was *named*, not that the authority agreed. Anyone may also verify a figure or correct one. A real system has to decide who may do each of these. [Approval controls](../04_approval_controls/) shows how. It also assumes that every change is proposed under this file. Someone who can log in to the database can use a file with weaker rules, unless [`morpholog serve`](../../docs/embedder-integration.md#serving-callers-you-do-not-trust-morpholog-serve) stands between them.

**It does not guarantee** that the figure is true. It records what the verifier said. It doesn't rerun the June test on the corrected figure or tell you that the result would change. It keeps one figure in force for each asset and period, and records when a statement was made, not the date it applies from ([trade lifecycle](../10_trade_lifecycle/) shows that).

## The rules

These are the main ones. `morpholog inspect guarantees "$M"` prints what all of them make impossible.

| Rule | What it says |
| --- | --- |
| `admissibility_has_provenance` | Every approval in force has a record of the grant behind it. |
| `admissibility_excludes_revocation` | An approval withdrawn with `revoke_standing` is not in force. |
| `current_verification_unique_by_asset_period` | An asset and period have one current figure. |
| `supersedes_unique_by_prior_verification_id` | A figure is replaced at most once, so a chain of corrections never splits. |

| Action | What it does |
| --- | --- |
| `admit_independent_verification` | Records the first figure for an asset and period. |
| `correct_independent_verification` | Records a new figure, links it to the old one, and withdraws every approval of the old one. |
| `grant_standing` | Approves the current figure for one purpose. |
| `revoke_standing` | Withdraws one approval, for good. |
| `admit_debt_service_revenue` | Records a covenant test that relied on a figure. |
| `admit_investor_reported_revenue` | Records an investor report that relied on a figure. |

Each action also queues a message, such as `VerificationCorrected`, for the systems that need to know.

## How this page is checked

A test runs every `morpholog` command on this page, in order, and checks what each one answers. Running it needs Rust.

```sh
cargo test -p morpholog-cli --test tutorials_e2e
```
