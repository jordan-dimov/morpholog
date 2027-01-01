# Operating a deployment: the checklist

The sequences an operator runs, each step one line, in the order it
happens. Nothing is explained here; every step links to the paragraph that
explains it. `$DATABASE_URL` is the deployment's connection string
throughout, and `a.morph b.morph` stands for every programme the database
serves.

## Upgrading to a new release

The binary moves, the programmes do not. The full account is
[upgrading an existing database](install.md#upgrading-an-existing-database).

**Before anything stops,** if you generate views, generate each
programme's script and description once, with the new binary:
`morpholog generate views a.morph --schema <schema> --out a.sql --describe a.json`.
This needs no database. Keep the options you deploy with: another
`--schema` makes a second set of views, and without `--history` the script
drops the history views and their lookups. A derived claim SQL cannot
compute refuses here, not in the window. Either respell it, or name it with
`--allow-unsupported-derived` and read it with `inspect derived`
([derived views](embedder-integration.md#derived-views)). Compare both files
with the ones in place. Step 12 applies this same `a.sql`, on the trial and
on the live database.

**From v0.0.24 or before,** also:

- Leave out `--derived` and `--derived-source`: every derived view is now
  computed when it is read, and the run refuses them.
- A derived view that read the stored copies loses `_morpholog_refreshed_at`,
  `_morpholog_source_snapshot_transition_id`,
  `_morpholog_source_snapshot_committed_at`, `_morpholog_arguments` and
  `_morpholog_shape_matches`, and gains `_morpholog_error`. Stop reading
  the ones that go. Where `_morpholog_arguments` told rows apart, use the
  columns `a.json` lists as the view's `identity`. Where it lists none, two
  claims can show the same row, so read them with `inspect derived` if you
  must tell them apart. Read `_morpholog_error`: a row that could not be
  computed stands beside the good ones.
- Take `morpholog refresh derived`, and the client's `refresh_derived()`,
  out of your code and schedules. Search for `morpholog_read` too:
  `migrate` finds the views that read it, not a query in an application.

1. Stop every process on the database: resident sessions, `serve`, outbox
   workers, the service. A process that keeps running writes under the old schema
   until it restarts.
2. With the old binary, save a checkpoint for step 7, then back up. The
   dump must include the checkpoint. Use a fresh directory each time so a
   failed command leaves the previous pair together.

   ```bash
   unset UPGRADE_DIR
   attempt=$(mktemp -d "$PWD/upgrade.XXXXXXXX") &&
     morpholog audit checkpoint --database-url "$DATABASE_URL" > "$attempt/before-upgrade.json" &&
     pg_dump --exclude-table-data=morpholog.audit_order_txn "$DATABASE_URL" \
       > "$attempt/before-upgrade.sql" &&
     export UPGRADE_DIR="$attempt" &&
     printf '%s\n' "$UPGRADE_DIR"
   ```

   The table left out holds notes about open transactions, of no use in a
   backup ([why](install.md#restoring-onto-another-cluster)).
   Stop on failure. Keep the printed path and export it as `UPGRADE_DIR`
   again if you change shells. If you sign checkpoints, sign this one too.
   Keep a copy of the checkpoint away from the database's host. If the old
   binary refuses, check the recorded migration with the new binary's
   `migrate --check`. For 26 or 27, keep the original files and follow
   [the recovery steps](install.md#a-database-that-was-prepared).
3. With the new binary, `morpholog migrate --check --database-url "$DATABASE_URL"`.
   It only reads. Exit 1 until the schema is current. `below_baseline`
   means the database is from before v0.0.17 and needs another release
   first ([upgrade path](install.md#upgrading-an-existing-database)). This
   binary then cannot yet say which views stand in the way: `drop_first` is
   absent, whatever reads those tables.
   From v0.0.24 or before it may report `drop_first`: the statements
   that drop the views still reading a table this release removes, most
   often the stored copies of derived claims. They name every such view,
   your own over a generated one included. Save the definition and the grants of each view
   that is yours.
4. Try the release on a copy first. Required when step 3 reports
   `below_baseline` or `drop_first`, and when the release notes say the semantics version
   moved, since what changes on the copy changes on the live database too.
   Otherwise optional, to time the migration of a large record. Make an
   empty database on the same server, since the backup names its roles, and
   put its URL in `TRIAL_URL`. Run the whole trial in one subshell, where
   `$DATABASE_URL` is the trial's:

   ```bash
   (
     export UPGRADE_DIR="${UPGRADE_DIR:?set the path printed in step 2}"
     : "${TRIAL_URL:?set the URL of an empty trial database}"
     if test "$TRIAL_URL" = "$DATABASE_URL"; then echo "Trial URL is live" >&2; exit 1; fi
     export DATABASE_URL="$TRIAL_URL"
     psql -X -v ON_ERROR_STOP=1 -f "$UPGRADE_DIR/before-upgrade.sql" "$DATABASE_URL" &&
       old-morpholog audit verify --anchor-file "$UPGRADE_DIR/before-upgrade.json" \
         --database-url "$DATABASE_URL" &&
       bash --norc   # steps 5 to 12 but 6, and the acts, then `exit`
   )
   ```

   `--norc` keeps your shell's start-up file from setting the live URL
   again. Use the new binary for the steps, and `old-morpholog`, the
   binary you are leaving, for the first check. That it verifies the
   restored backup is your way back, so see it work. Under `drop_first` the
   trial includes your own views, recreated with their grants, and a read
   of each as the role that reads it live. After step 12, propose one act
   of each kind you depend on, and one that must be refused. Run no outbox
   worker on the trial: the backup's undelivered intents, and any these
   acts add, would be delivered for real. Drop the trial database before
   you go on
   ([why it warns about roles](install.md#upgrading-an-existing-database)).
   Restore as a superuser if the database has an extension the schema's
   owner does not own, such as TimescaleDB: the owner's restore stops at
   `must be owner of extension`.
   In the trial, `migrate` warns that your roles also hold privileges in
   the live database. That is expected.
   Skip step 6 in the trial, and any `roles move`: a role belongs to the
   whole server, so one made there outlives the trial database, and the live
   step 6 then refuses it. To rehearse role creation as well, use a
   disposable server with the same roles.
   Steps 2 to 4 change nothing in the live database but the checkpoint, so
   the trial can come days before the window, with everything still
   running. Take a new checkpoint and backup in the window.
5. While step 3 reports `below_baseline`, use the release named by
   `below_baseline.upgrade_with`. Run its `migrate --check` before its
   `migrate`. Stop if it warns of other sessions. When migration 27 is
   pending in v0.0.24, require `activation_preflight` with no `refusals`.
   A prepared transaction can stop the upgrade at 26, leaving the old
   binary unable to open the database. Once 27 is recorded, the check
   omits `activation_preflight`.

   Repeat step 3 with the new binary after each intermediate release.
   Once it can list `drop_first`, save the views and grants and run the
   listed statements, if any. A refusal here leaves earlier migrations in
   place. To return to the original release, restore its backup.
   Step 12 brings the generated views back. Then
   `morpholog migrate --database-url "$DATABASE_URL"`, as the schema's
   owner. A superuser can run it too: what it makes goes to the owner. If
   the owner is refused with `permission denied`, someone else ran an
   earlier upgrade. Run `migrate` once with that login, and the owner gets
   what it made. It re-applies the
   privilege floor, so a narrowed grant takes effect here. It may note that
   the deployment is open: that is not new, and closing it is
   [a separate decision](embedder-integration.md#closing-a-deployment), not
   part of the upgrade. It always ends
   with a hint to run `provision indexes --check`: it cannot see the
   programmes, and a new binary can change what indexes they need with no
   migration at all. Step 10 is where you answer it.
   Migration 46 puts the claims table in parts, and remakes each view over
   it from its own definition: the view keeps its owner, its grants and
   its seal. It refuses, changes nothing and names what it cannot carry
   over: a materialised view, a function with a parsed body, a foreign
   key, a trigger, a policy or a publication on `morpholog.claims` (one of
   all tables, or of its schema, included), a view that reads `ONLY` the
   table, a function, column or domain that uses the type of its rows, a
   grant on it that someone other than its owner made, and a view of
   another role when the owner migrates. Save what it names, drop or
   revoke it, migrate, and make it again; for another role's view, run
   `migrate` as a superuser instead.
   A process of v0.0.26 that was left running can save no claim after it,
   but it can still retract one and emit an intent: stop them all first.
6. When the release notes name a new least-privilege role:
   `morpholog init --skip-if-exists --least-privilege --role-prefix <prefix> --database-url "$DATABASE_URL"`
   with the deployment's own prefix. It creates and records only the
   missing role, and prints the grant to make
   ([the executor](embedder-integration.md#running-the-action-outside-the-proposer)).
   A prefix longer than 55 characters is refused here; move the
   deployment to a shorter one with `roles move` instead
   ([install](install.md#moving-a-deployment-to-its-own-roles)).
   Leaving the executor role out is a valid end state: a programme that
   declares no intents has nothing for it to deliver, and a worker on a
   writer login still delivers, since the writer keeps `UPDATE` on the
   delivery columns. The executor is for when no process that can
   propose should hold the external credential.
7. `morpholog audit verify --anchor-file "${UPGRADE_DIR:?}/before-upgrade.json" --database-url "$DATABASE_URL"`.
   `passes` true: the record still agrees with itself, and the upgrade
   changed none of the history before it. `tree_size` counts every
   audit row, the migration's control rows included. If you signed the
   checkpoint, add `--require-signing-key <key.pub>`, the public key
   `audit keygen` wrote, so the signature must be by the key you expect;
   add `--require-signatures-from <tree_size>` if earlier checkpoints are
   unsigned.
8. On the upgrade from v0.0.24 or before, once, as the role that ran
   `migrate`: `morpholog provision baseline old.morph a.morph b.morph
   --database-url "$DATABASE_URL"`, with every programme file that
   admitted claims the database still holds, old versions included. A
   database that has only ever run one version of one programme can skip
   this if the programme's hash is unchanged and all its remaining
   claims were admitted under that hash. Otherwise ask step 9's
   `check --database-url`: where it fails, that programme's proposals are
   refused until this is done. The refusal names the missing hashes, and says when the record
   is older than the hashes and it takes `--declare <reason>` as well.
   It takes `--declare` too for a programme whose hash the release
   moved, since no file gives the old one: run `morpholog hash a.morph`
   with the old binary and the new, and compare
   ([a programme must fit to commit](embedder-integration.md#a-programme-must-fit-to-commit)).
9. On every upgrade, `morpholog check` each programme you serve,
   unchanged, on the copy, and each one a receipt you keep was decided
   under. A release can refuse a programme the last one accepted without
   moving the semantics version (v0.0.25 refuses a `xor` with a side that
   binds a name), and a programme it refuses cannot be
   prepared by it again: verify that programme's receipts with the
   release that accepted it. When the release notes say the semantics
   version moved, run the rest of the table too. Each check answers a
   different question, and none answers another's:

   | Check | What it shows |
   |---|---|
   | `morpholog check a.morph --database-url "$DATABASE_URL"` | The programme is still valid, and the stored claims still fit it. `check --verbose` names what still compiles. |
   | `morpholog rehearse a.morph --database-url "$DATABASE_URL"` | Every past proposal re-decided: a `would_error` row is one that errors under this binary when re-decided against the prefix before it ([what each row class means](embedder-integration.md#when-the-programme-changes-and-the-ledger-stays)). |
   | `morpholog inspect derived a.morph <Derived> --database-url "$DATABASE_URL"`, for every derived claim | Each derived claim still computes from today's state. A rehearsal re-decides proposals and never reads a derived claim, so it cannot show this. |
   | step 12, the views | Each live view still reads. |
   | step 7, `audit verify` | The record still agrees with itself, and the history before the upgrade is unchanged. |

   A derived claim that errors errs whole: `inspect derived` without
   `--where` returns no rows, only the error, because the kernel computes
   the claim as one answer. Its live view reports the same failure row by row, in
   `_morpholog_error`, beside the rows that compute.
10. `morpholog provision indexes a.morph b.morph --database-url "$DATABASE_URL"`,
    with the new binary, naming every programme the database serves, and
    without `--prune`. A new binary can need different indexes with no
    migration at all. It must exit zero: the report is `applied` and has
    no `conflict`. Without the indexes every answer is still right, only
    slow, so nothing later will tell you this was skipped.
    What only the old binary needs is reported `stale` and kept for as
    long as you may go back. From here until step 14
    `provision indexes --check` fails under either binary, each calling
    the other's indexes `stale`. A service that runs it at start, the old
    ones included, needs [the start check](#checking-indexes-when-a-service-starts)
    in its place before this step.
    When step 3 finds the schema current, this step can come before the
    window, while the old binary serves: the builds do not block writes.
11. Regenerate every generated client package:
    `morpholog generate python-client a.morph --out <package> --check`,
    then without `--check`. On every upgrade, not only one that lists
    contract changes: a client pins the binary version and refuses
    another before its first call
    ([the generated client](embedder-integration.md#the-generated-python-client-generate-python-client)).
    A client reads what its own binary writes. A transcript or report
    saved under an older binary may carry what the new client refuses,
    such as the error kind `round_out_of_range`, gone from semantics
    version 9; read it with the client generated then.
12. Apply every view script you generated before the start, where it
    differs from the one in place:
    `psql -v ON_ERROR_STOP=1 -f a.sql "$DATABASE_URL"`.
    Generate it from the programme you trust, never from the views in the
    database: the seal records whatever is applied, so it would vouch for
    a view someone had altered. A view computes in SQL as the binary that
    generated it did. When the semantics version moved, a view generated
    before may disagree with `inspect derived`; one the release retires
    fails naming this step.
    A derived view generated without `--derived live` by v0.0.24 or before
    reads a cache, and has to be dropped before the script applies
    ([derived views](embedder-integration.md#derived-views)). Then
    recreate your own views over the generated ones, and give again every
    grant on a view that was dropped.
13. Start every process on the new binary. To see one decide without
    adding to the record, ask `morpholog explain` about an act you depend
    on: it judges the act against the live record and writes nothing. Test
    acts belong on the trial in step 4.
14. Once you will not go back to the old binary:
    `morpholog provision indexes --prune a.morph b.morph --database-url "$DATABASE_URL"`,
    then `morpholog provision indexes --check` with the same files, which
    must now exit zero. After a prune the old binary still answers
    correctly, and slowly. Its start check fails, as it should: to go
    back, provision with it first.

**Going back.** Each migration is saved on its own, so once one has been
applied the old binary no longer opens the database, even if a later one
failed. Going back is then restoring the backup from step 2 and starting
the old binary. That loses nothing only while nothing has been written
since: keep every writer and outbox worker stopped until steps 7 to 12
pass. An intent delivered after the backup would be delivered again.

### Checking indexes when a service starts

A service can refuse to start while an index it needs is missing. An index
it does not need should not stop it, and during an upgrade there are some:
each binary's own, beside the other's. So let the start check pass on
`stale`, and on nothing else that is outstanding:

```sh
morpholog provision indexes --dry-run --json a.morph b.morph --database-url "$DATABASE_URL" |
  jq -e '[.indexes[], .statistics[], (.history // empty)] | all(.action | IN("keep", "satisfied_externally", "stale"))'
```

`jq` decides the exit code: zero when every index the named programmes need
under this binary is in place. A run that prints no report, because it
could not reach the database, say, is not zero either. It asks for
`--dry-run` because `--check` itself fails on `stale`, and a shell with
`pipefail` set would take that for the answer. The command is the same
under v0.0.25, so put it in place before you upgrade, and leave it there:

| When | The old binary's start check | The new binary's |
|---|---|---|
| Before step 10 | passes | fails: its indexes are not built |
| Steps 10 to 13 | passes | passes |
| After the prune in step 14 | fails: its indexes are gone | passes |

Keep plain `--check` for the end of a deployment, where a stale index is
one somebody forgot to prune.

## Deploying a changed programme

The binary stays, a programme changes. The ledger stays too; the full
account is [when the programme changes and the ledger
stays](embedder-integration.md#when-the-programme-changes-and-the-ledger-stays).

1. `morpholog check --strict new.morph`. Lints become errors; `-v` lists
   which invariants are checked whole.
2. `morpholog check --strict --database-url "$DATABASE_URL" new.morph --against b.morph`,
   one run, with `--against` once for every other programme the database
   serves and none when there is none. The new programme must fit the
   claims stored now and agree with the others on every shared
   predicate; under `--strict` a stored predicate that no programme on
   the line declares is a failure, so every other one must be named
   ([`check --database-url`](embedder-integration.md#morpholog-check---database-url)).
3. `morpholog evaluate new.morph --database-url "$DATABASE_URL"`. For
   each invariant: whether it held on the empty state, and which past
   commits it would have refused. Invariants only; a programme using
   `pre(...)` is not scored.
4. `morpholog rehearse new.morph --database-url "$DATABASE_URL"`. Every
   committed proposal re-decided under the whole new programme, gates
   included. A `require` added since the commit is the usual finding,
   and `evaluate` does not see it. The exit code says a report was
   produced; `totals` is the verdict. All `same` does not show that the
   change is safe: a limit raised by mistake from 50 to 500 reads `same`,
   because the orders it would now let in were refused and are not
   replayed. So also `explain` an act that must still be refused, just
   past each limit you changed.
5. `morpholog hash new.morph`. The hash moves with the rules, and a
   generated client pinned to the old hash refuses the new programme:
   `morpholog generate python-client new.morph --out <package> --check`,
   then without `--check`.
6. `morpholog provision indexes --check new.morph b.morph --database-url "$DATABASE_URL"`,
   naming every programme the database serves, the new file in place of
   the one it replaces (two files with one programme name are refused),
   then without `--check` if it exits non-zero. A new rule can need a new
   index.
7. If you read state as SQL, with the `--schema`, `--history` and
   exceptions you already deploy with:
   `morpholog generate views new.morph --out new.sql &&
   psql -v ON_ERROR_STOP=1 -f new.sql "$DATABASE_URL"`.
   In a pipe, `psql` would exit zero after a refusal to generate. Without
   `ON_ERROR_STOP`, `psql` continues past a failed statement and
   exits zero while the transaction rolled back
   ([reading governed state as SQL](embedder-integration.md#reading-governed-state-as-sql-generate-views)).
8. Restart every resident session and worker that holds the old
   programme. `serve` restarts with the new hash in `--expect-hash`.
   Both refuse to start on claims the new programme does not fit, which
   step 2 finds while the old one is still serving
   ([the ways on](embedder-integration.md#the-resident-session-morpholog-session)).
   A worker does not ask at start. A compensation by a programme that
   does not fit is refused when it is proposed, and its row becomes
   `compensation_failed` and waits for you, so if a worker compensates,
   run step 2 for the compensating programme too.

## Closing a day

A close that someone outside the deployment can later place in time. The
full recipe, with what it does and does not prove, is under [stability and
what is not pinned](embedder-integration.md#stability-and-what-is-not-pinned),
"sealing a deadline with a witness".

1. The close is an ordinary proposal. Its committed envelope carries the
   `transition_id`; that is the id to cover. No tail read is needed.
2. `morpholog audit checkpoint --covering <transition_id> --database-url "$DATABASE_URL"`.
   A coded `transition_not_covered` means the close is not yet in the
   stable prefix: retry, or add `--wait 30s` to have the command ask
   again until it is. Without `--covering`, `audit checkpoint` covers
   everything settled at that moment.
3. For a witnessed close:
   `morpholog audit witness --tree-size <returned tree_size> --witness rfc3161:<url> --database-url "$DATABASE_URL"`,
   repeated until every authority the record needs has answered.
4. `morpholog audit export --database-url "$DATABASE_URL" > close.ndjson`,
   then `morpholog audit verify-pack close.ndjson` offline; for a
   witnessed close add `--trusted-tsa-file <cas.pem>` with authorities
   you trust independently, and read the witness verdicts on the
   covering head: `passes` stays true for `unverified` and `untrusted`,
   so `passes` alone is not a trusted time. Keep the pack and a binary
   of the release that wrote it: only that release's verifiers read its
   format.

`audit verify` keeps the claims held now in memory, so it needs more as
they grow: about 730 MB at 1.3 million short claims, and 0.4 GB for each
million more. Large acts add to that, since it reads the log 1,024 rows at
a time. It can run on any machine that reaches the database.
`audit verify-pack` reads one line at a time and stays small.

## Keeping as-of reads fast

An as-of read replays the audit log up to its target, so it slows as the
log grows. `morpholog refresh snapshots --database-url "$DATABASE_URL"`
keeps the admitted state after every 10,000 rows of the log (`--every`
to change it), and a read then replays only the rows after the nearest
one. On a log of 146,000 rows with a few thousand live claims, a read at
the end fell from about 4.8 seconds to at most 0.34.

- Run it on a schedule, as often as the log grows by an interval. Each
  run builds only what is missing, each snapshot from the one before, and
  stops at the first row a writer may still be placing before. It still
  numbers every row of the log to find where the snapshots go, reading
  only each row's place, so a run is not free on a long log even when
  nothing is new.
- A read running beside a refresh is not changed by it: it loads the
  snapshot it chose as it was, even if the refresh deletes it meanwhile.
- It keeps exactly one snapshot per interval and deletes the rest,
  including any from an earlier `--every`. Storage is the live claims
  times the number kept: about 9 MB for the log above.
- The snapshots are a cache. A read with none, or with one it cannot use,
  replays the whole log and answers the same. `audit verify`, packs,
  `rehearse`, `evaluate` and receipts never read them, so they are not
  evidence; deleting them is always safe.
- It reads at READ COMMITTED and writes only its own tables, so it adds no
  serialization conflicts to proposals running beside it.

## Finding a slow rule

Each compiled rule's SQL starts with a comment naming the rule, and
PostgreSQL's log keeps it. So log the statements that take long:

```sql
ALTER DATABASE mydb SET log_min_duration_statement = '50ms';
```

```text
duration: 62.114 ms  execute sqlx_s_8: /* morpholog compiled invariant cash_not_negative v1 stage2 */
```

New connections follow the setting. Keep the limit high and reset it when
done (`ALTER DATABASE mydb RESET log_min_duration_statement`): logging
every statement slows a busy server, and the log then holds values from
your claims.

`pg_stat_statements` cannot answer this. It drops the comment, and two
rules of the same shape share one entry. A rule checked by the kernel has
no SQL of its own; `morpholog check -v` says which those are.

## Serving callers you do not trust

The caller holds a socket; the service holds the logins and the
programme. The full account is [serving callers you do not
trust](embedder-integration.md#serving-callers-you-do-not-trust-morpholog-serve).

1. One database login per caller, a member of the writer role:
   `CREATE ROLE m_agent LOGIN IN ROLE morpholog_writer`.
2. In `pg_hba.conf`, ahead of every general rule, the writer role's two
   lines; in `pg_ident.conf`, one line per login from the service's OS
   user. Set `listen_addresses` explicitly.
3. Migrate and provision. Then, before the socket opens, make the
   programme's trust-root acts as the service's OS user with the
   operator's login (`morpholog propose ... --database-url '...?user=m_operator'`).
4. The socket's directory, owned by the service's OS user and writable by
   no one else: `install -d -m 755 -o <service user> /run/morpholog`.
5. `morpholog hash rules.morph`, then start `morpholog serve` with that
   hash, one `--presenter` per caller, and a `--grant` only for the reads
   a caller needs.
6. A new programme: SIGTERM, then [deploy it](#deploying-a-changed-programme),
   then start again with the new hash.

## Running the executor

The executor holds the external credential and places what the record
admitted. The full account is [running the action outside the
proposer](embedder-integration.md#running-the-action-outside-the-proposer).
A deployment recorded before v0.0.18 has none until step 6 of
[upgrading](#upgrading-to-a-new-release) adds it, and one with no
executor is a valid choice, as that step says.

1. One login for the executor, a member of the executor role and of no
   other: `CREATE ROLE m_executor LOGIN IN ROLE morpholog_executor`.
2. In `pg_hba.conf`, ahead of every general rule, the executor role's two
   lines; in `pg_ident.conf`, one line from the executor's OS user.
3. The credential readable by the executor's OS user alone, and the
   adapter's target fixed in its own configuration, never read from an
   intent.
4. Check the floor took: `SELECT has_column_privilege('m_executor',
   'morpholog.outbox', 'arguments', 'UPDATE')` is false, and
   `has_table_privilege('m_executor', 'morpholog.claims', 'SELECT')` is
   false.
5. Start the worker as that login, one per intent type, with no
   compensation spec. A failed row waits for a writer.
6. Moving an existing worker off a writer login: stop it, provision the
   executor (step 6 of [upgrading](#upgrading-to-a-new-release)), check the
   floor, switch its login, start it.

## What has an exit code, and what does not

- Exit codes are the verdict: `check --strict`, `migrate --check`,
  `provision indexes --check`, `generate python-client --check`,
  `audit verify`, `audit verify-pack` (`passes` and the exit code are the
  same predicate).
- The report is the verdict: `evaluate` and `rehearse` exit zero when
  they produced a report; read `totals` and the per-invariant counts.
- A single `propose` exits 1 on a business rejection, and also when
  another transaction got in its way and the same act should be sent
  again: [only stdout tells them apart](embedder-integration.md#morpholog-propose).
  It exits 3, only 3, when the commit outcome is unknown; a batch exits zero when every row was
  processed, whatever each row decided
  ([batch proposals](embedder-integration.md#batch-proposals-propose---batch)).
