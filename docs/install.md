# Installing Morpholog from a release

Fresh machine to a running worked example, no Rust toolchain. Prebuilt
binaries exist for linux (x86_64 and arm64) and macOS (Apple Silicon).
Intel Macs build from source. This prints the asset name for your
machine, or STOP if there is none (it does not `exit`, which would close
an interactive shell):

```bash
TARGET=$(case "$(uname -s)/$(uname -m)" in
  Linux/x86_64)              echo x86_64-unknown-linux-musl ;;
  Linux/aarch64|Linux/arm64) echo aarch64-unknown-linux-musl ;;
  Darwin/arm64)              echo aarch64-apple-darwin ;;
esac)
[ -n "$TARGET" ] && echo "$TARGET" \
  || echo "STOP: no prebuilt binary for $(uname -s)/$(uname -m) - build from source instead (README)" >&2
```

If it says STOP, none of the download steps below apply to this
machine; the README's source build is the path. Otherwise `$TARGET`
now names your asset, and the steps below use it as they are.

Morpholog runs against a system PostgreSQL. This guide assumes no
Docker; containerising the database is your own choice.

## 1. PostgreSQL 18+

Skip this section if `psql --version` already reports 18 or newer.
PostgreSQL 19.0 works, but plans each statement more slowly as provisioned
indexes grow (#964). For latency-sensitive deployments with many indexes,
18 is the recommendation.

Otherwise, the PGDG apt repository has current packages for every
supported Ubuntu:

```bash
sudo apt install -y postgresql-common
sudo /usr/share/postgresql-common/pgdg/apt.postgresql.org.sh -y
sudo apt install -y postgresql-18
pg_isready   # the cluster answers before anything else is worth debugging
```

Give your login user the right to create databases (the trial-friendly
local setup; production wants narrower roles - see `init
--least-privilege`):

```bash
sudo -u postgres createuser --createdb "$USER"
```

## 2. The binary

From the [releases page](https://github.com/jordan-dimov/morpholog/releases),
download the tarball and its checksum. Check both before you unpack or run
anything. The checksum shows that the download is intact:

```bash
sha256sum -c morpholog-*-"$TARGET".tar.gz.sha256   # macOS: shasum -a 256 -c
```

The signed provenance shows where the file came from. It needs the
[GitHub CLI](https://cli.github.com), logged in:

```bash
gh attestation verify morpholog-*-"$TARGET".tar.gz --repo jordan-dimov/morpholog \
  --signer-workflow jordan-dimov/morpholog/.github/workflows/release.yml \
  --source-ref refs/tags/vX.Y.Z      # the release you meant to install
```

It passes only for a file that this repository's release workflow built from
that tag. Keep the last flag: without it an older release passes too. Releases
after v0.0.23 carry this; for an earlier one the command fails with `HTTP 404`.
It says where the file was built, not that the code is right.

Then unpack and install it:

```bash
tar xzf morpholog-*-"$TARGET".tar.gz
mkdir -p ~/.local/bin                              # install -D is GNU-only
install morpholog-*-"$TARGET"/morpholog ~/.local/bin/morpholog
export PATH="$HOME/.local/bin:$PATH"   # add to ~/.bashrc or ~/.profile to keep it
morpholog --version
```

## 3. The examples

The tarball carries only the binary; the worked examples live in the
source tree (no toolchain needed, just the files). Fetch the tree at
the release tag, so the examples and generated client match the binary
you installed rather than whatever `main` has moved on to:

```bash
VERSION="$(morpholog --version | awk '{print $2}')"
git clone --branch "v$VERSION" --depth 1 https://github.com/jordan-dimov/morpholog.git
cd morpholog
```

(or download and unpack the "Source code" archive attached to the same
release - it is the identical coordinate).

**Tracking unreleased work instead?** Every merge to main recreates
the rolling `main-latest` prerelease (stable URL:
`releases/download/main-latest/morpholog-main-$TARGET.tar.gz`).
Its binary reports the last tagged workspace version regardless of
later commits, so the recipe above does NOT apply - take the commit
SHA from the `main-latest` release notes and clone at it instead:

```bash
git clone https://github.com/jordan-dimov/morpholog.git
cd morpholog && git checkout <sha from the main-latest release notes>
```

Pin a `v*` tag for anything durable; `main-latest` is recreated on
every merge.

## 4. First contact

```bash
morpholog check examples/01_settlement_netting/netting.morph   # parse + validate, no database

createdb morpholog_intro
export DATABASE_URL=postgres:///morpholog_intro
morpholog init                                                 # provisions the schema embedded in the binary

morpholog propose examples/03_double_entry_ledger/ledger.morph post_simple_entry \
  --actor you \
  --args-named '{"entry_id":"entry_001","posting_date":"2026-04-15",
                 "debit_account":"account_cash","credit_account":"account_revenue","amount":"100"}'
morpholog inspect derived examples/03_double_entry_ledger/ledger.morph TrialBalanceRow
```

## 5. The worked embedder (optional, ~5 minutes)

An external Python system driving a governed trade lifecycle through the
generated client. Needs Python 3.12+ and `psql` on `PATH`, and a
disposable database, since the script resets the schema each run:

```bash
createdb morpholog_scratch
DATABASE_URL=postgres:///morpholog_scratch python3 examples/etrm_embedder/etrm_lifecycle.py
```

## Upgrading an existing database

A verifier reads its own evidence-pack format, and the format before it when that one holds rows written before the log had one order: v0.0.17 to v0.0.26 write format 19 and still verify the format 17 packs v0.0.15 and v0.0.16 wrote. A pack in any older format is refused as `unsupported_pack`; export it again from the upgraded database. Keep the old packs, and a binary of the release that wrote them: anyone who holds a pack without the database cannot export it again, and only that release verifies it. This holds even when little changed. A prefix pack from v0.0.14 (format 13) and a v0.0.15 export of the same record differ only in their first line, and v0.0.15 still refuses the older one. The other way round, v0.0.14 reports a format 17 pack as `malformed_pack`, with a detail that says to upgrade. The generated client's pack models, such as `PrefixPackManifest`, read the current format only. That does not change the semantics version an older receipt was decided under: its integrity can verify while the current release reports `not_re_evaluated` for its answer (see [semantics versions](runtime-semantics.md#semantics-versions)).

`morpholog init` provisions a schema; it never migrates one. That is
deliberate - it means running `init` against a live database cannot alter
it. Upgrading is its own verb, and it sits in a sequence that stops every
process on the database first and starts them on the new binary last. The
steps, one line each, are [the upgrade checklist](operating.md#upgrading-to-a-new-release);
this section explains them.

Each migration is saved with its own record. If `migrate` is interrupted,
run `migrate --check`: it says how far the database got, and `migrate`
does the rest. A process that died is no proof that its last step failed;
the database is the record. One `migrate` runs at a time on a database; a
second is refused while the first runs.

To try the migration first, migrate a copy, as [the checklist](operating.md#upgrading-to-a-new-release) does. A copy holds the same grants as its source, so `migrate` on it warns that this deployment's roles also hold privileges in the source database. For a copy that is expected, and no reason to move roles. Drop the copy before you migrate the live database, or that migrate warns about the copy too.

When a release moves the semantics version, the release notes say which decisions moved. `morpholog rehearse <programme>` with the programme you serve, after `migrate`, lists every committed proposal this binary would decide differently, so the ones a moved decision touches are found before anyone proposes again.

After the migration, `provision indexes` names every programme in one call. `provision indexes --check` asks the same question and changes nothing, so it belongs at deployment, before the first write is accepted: a programme running unprovisioned is refused there instead of found by its latency. It fails on stale indexes too, and an upgrade keeps the old binary's until you prune, so a service that checks when it starts uses [the start check](operating.md#checking-indexes-when-a-service-starts), which passes on those.

Stopping first is not ceremony. A resident session and an outbox worker
ask whether the database is theirs once, when they start, so one still
running when the migration lands keeps writing until it is restarted;
and a backup taken while processes write does not hold what they wrote
after it.

The migrations are compiled into the binary, like the schema itself, so the
released artifact is all you need. `migrate` applies whatever your database
has not recorded, in order, re-applies the privilege floor to the roles the
database records, and otherwise leaves an already-current one alone. A fresh
`morpholog init` needs none of them: it provisions at the head, and the
schema records that it is.

**A database from before v0.0.17 needs an intermediate release.** This
binary starts from migration 28. Its `migrate --check` reports
`below_baseline.upgrade_with` until it can take over.

- For v0.0.14, v0.0.15 or v0.0.16, run v0.0.24's `migrate`, then this one's.
- For an older database, run v0.0.14's `migrate` first, then v0.0.24's,
  then this one's.

Rehearse the whole sequence on a copy first. Only after the intermediate
upgrades can this binary list the views to drop. Before each `migrate`,
run the same binary's `migrate --check`. When migration 27 is pending,
v0.0.24 reports `activation_preflight`. Clear any `refusals` before
continuing, including prepared transactions and sessions your login
cannot see.

Run the live migrations in one window after the checkpoint and backup,
with every process stopped. Between releases, repeat
[step 3 of the checklist](operating.md#upgrading-to-a-new-release).
If `recorded_version_before` is 41, v0.0.24 has saved its migrations.
It can still report an error if the deployment has roles of its own and
someone dropped its `morpholog_read` schema, which v0.0.16's guide allowed:
it saves every migration, then fails granting on that schema with
`schema "morpholog_read" does not exist`. This binary's `migrate` makes the
grants.

### A database that was prepared

The old `migrate --prepare` could leave a database at migration 26. An
interrupted `migrate` can also leave it at 26 or 27. Check
`below_baseline.recorded` with this binary's `migrate --check`. No released
binary can take a checkpoint or verify the database at either version.

1. Keep all processes stopped. Preserve the backup and checkpoint from
   before the first migration. Export their directory as `UPGRADE_DIR`.
   Step 7 expects the original checkpoint in `before-upgrade.json`.
2. Dump the interrupted database into a fresh directory and restore to an
   empty trial database. Set `TRIAL_URL` as in
   [step 4](operating.md#upgrading-to-a-new-release). Skip the old binary's
   verification on this copy.

   ```bash
   (
     trial=$(mktemp -d "$PWD/recovery.XXXXXXXX") || exit 1
     pg_dump --exclude-table-data=morpholog.audit_order_txn "$DATABASE_URL" \
       > "$trial/interrupted.sql" || exit 1
     : "${TRIAL_URL:?set the URL of an empty trial database}"
     if test "$TRIAL_URL" = "$DATABASE_URL"; then echo "Trial URL is live" >&2; exit 1; fi
     export DATABASE_URL="$TRIAL_URL"
     psql -X -v ON_ERROR_STOP=1 -f "$trial/interrupted.sql" "$DATABASE_URL" &&
       bash --norc   # steps 5 to 12 except 6, then exit
   )
   ```

3. In the trial shell, start step 5 with v0.0.24. At 26 its check must
   show no activation refusals. At 27 it omits `activation_preflight`.
   Verify against the original checkpoint in step 7. If there is no
   original checkpoint, omit `--anchor-file` and its path. That checks
   only the record's internal consistency.
4. After a successful trial, drop the trial database and run steps 5
   onwards on the live database. To go back instead, restore the backup
   from before the first migration and start the original binary.

### Going back, and who may migrate

Rollback is restoring the backup. It is never running an older binary
against a migrated database: every command that opens the database refuses
one ahead of the binary that asks, by name, before its first query, and one
behind it the same way, naming `morpholog migrate`. Only `migrate --check`
reports the state and `init` and `migrate` still reach such a database,
since they are what make it current.

When several processes share one database - a web service and a nightly
job, say - the sequence is the same for all of them at once: stop them,
migrate once, start them on the new binary. The refusal is the net under
the sequence, not the sequence: a command that runs on the old binary
after the migration is refused by name, and one that runs on the new
binary before it refuses until the migration runs, so a process someone
forgot writes nothing.

**Migrating needs ownership of the schema, not the runtime login.** If you
provisioned with `--least-privilege`, the writer role deliberately cannot
run DDL, so `migrate` connects as the role that owns the tables - the one
that ran `init`. `--check` only reads, and every deployment role is granted
`SELECT` on the record, so a readiness step can ask without holding the privileges
to act. `migrate` re-applies the privilege floor on every run, since a `GRANT`
cannot reach a table that did not exist when it ran. A role whose grants you
made by hand is not in that floor: from migration 042, one that proposes needs
`SELECT` on `morpholog.program_fit` and `EXECUTE` on
`morpholog.fit_program(text, jsonb)`, and one that proposes, explains or runs
`session` or `serve` needs `EXECUTE` on `morpholog.program_misfits(text, jsonb)`.

## Several projects on one machine

A `morpholog` on `PATH` serves every project on the machine. Migrate one
project's database with a newer binary and the older projects' binary
refuses that database, by name, until they upgrade too. So keep one binary
per version, side by side, and point each project at the one its generated
client was built for:

```bash
mkdir -p ~/.local/lib/morpholog/v0.0.26
tar -xzf "morpholog-v0.0.26-$TARGET.tar.gz" --strip-components=1 -C ~/.local/lib/morpholog/v0.0.26
export MORPHOLOG_BIN=~/.local/lib/morpholog/v0.0.26/morpholog   # per project
```

The generated Python client reads `MORPHOLOG_BIN` before `PATH`, and its
`open_client()` and `open_session()` refuse a binary of a version
the client does not work with, by name, before the first call. Only
the client reads it: a shell script, Makefile or cron job that runs
`morpholog` gets whatever is first on `PATH`, so give those the pinned
path too. Upgrade
the binary and regenerate the client together; between the two, the
refusal names both versions. From 0.1.0, a later patch of the same minor
release needs no new client.

## Several deployments on one cluster

PostgreSQL roles belong to the whole cluster, not to one database, so
each deployment provisioned with `--least-privilege` needs roles of its
own:

```bash
morpholog init --least-privilege --role-prefix acme_ --database-url postgres:///acme
```

The generated client takes the same prefix:
`init(least_privilege=True, role_prefix="acme_")`.

This creates `acme_writer`, `acme_reader` and `acme_executor`, grants them
privileges in this database only, and records them there. A prefix is at
most 55 characters, so every name fits PostgreSQL's limit. Before the
executor it could be 57, and a deployment with a 56- or 57-character prefix
cannot add the executor under it: [move it](#moving-a-deployment-to-its-own-roles)
to a shorter prefix, which creates all three roles. `migrate` re-applies the
grants to the recorded roles and to no others. It never creates a role,
and it refuses if a recorded role is gone.

Two owner-only shapes are supported. Recorded roles with no members
mean Morpholog manages a privilege floor that no login currently holds;
keep it if the deployment uses the least-privilege model, since an
application connecting as the owner of the tables stands behind no such
floor. An empty `morpholog.deployment_roles` means no managed floor, and
`migrate` re-applies none. Neither says anything about which PostgreSQL
privileges exist: a grant made outside Morpholog is not in the record.

`init` creates a deployment's roles itself and refuses a role name that
already exists, unless this database already records it: choose another
prefix. `init --reset --least-privilege` binds the roles the database
recorded before the reset again. With or without `--reset`, `init
--least-privilege` refuses before it creates or drops anything whatever it
could not provision afterwards: another prefix than the recorded one, a
recorded role that no longer exists, a role that exists but this database
does not record, a connecting role that may not create roles, and a
schema behind or ahead of the binary (behind: run `morpholog migrate`
first). A reset without
`--least-privilege` drops the record and leaves the roles on the cluster,
so their prefix is refused until you drop them or choose another. `migrate` warns when this deployment's roles also hold privileges
in, or on, another database. A deployment can be in that state.

A login granted two deployments' writers holds both, so grant each login
the roles of one deployment. A `pg_dump` restore carries grants by role
name: restore onto a cluster where those roles exist and belong to this
deployment alone. If they don't, the next `migrate` warns.

### Restoring onto another cluster

Take the backup without the rows of one table:

```bash
pg_dump --exclude-table-data=morpholog.audit_order_txn "$DATABASE_URL" > backup.sql
```

`audit_order_txn` holds the place in the audit order of each open
transaction, by its PostgreSQL transaction id. Those ids belong to one
cluster. Up to v0.0.24, a restored row made the new cluster refuse the act
that reached the same id, with `duplicate key value violates unique
constraint "audit_order_txn_pkey"`, perhaps long after the restore. Nothing
wrong was saved, and `audit verify` passes on such a database.

- **A database at the current schema** needs no care: a restored row
  matches nothing, and is soon removed. Leaving the rows out is only
  tidier.
- **A database from v0.0.17 to v0.0.24, already restored:** `migrate` cures
  it. To stay on the old release, stop every process and run
  `DELETE FROM morpholog.audit_order_txn` as the schema's owner, before
  the first act.

On a restored database that nothing has written to, any row in the table is
a leftover. On a running one, rows are normal.

Restore the whole dump. A restore cut short, or a dump of the schema alone,
leaves `morpholog.audit_order_generation` empty, and every act is refused
until it is filled: `materialized view "audit_order_generation" has not been
populated`. Restore again from a whole dump.

Data loaded alone, into a database `init` made, is not a supported restore.
With the triggers off it goes in and verifies, and the new cluster can still
refuse acts later. If you have done it, run this as the schema's owner before
the first act:

```sql
REFRESH MATERIALIZED VIEW morpholog.audit_order_generation;
```

A dump of the data alone names each part of the claims table, and a new
database has only the shared one. Where a predicate was given
[a part of its own](embedder-integration.md#a-predicate-with-a-part-of-its-own),
make the dump with `--load-via-partition-root`.

A backup is proved by using it: restore it, `audit verify` against a
checkpoint you kept elsewhere, propose an act, and verify again.

A closed deployment holds its root login by OID as well as by name, so a
role dropped and made again under the same name is not the root. A
`pg_dump` restore onto another cluster usually looks the same: the roles
you recreate there by name get new OIDs, and the root actor is refused.
`migrate` and `check --database-url` warn about it before the first act.
The warning sees an OID that no longer matches. It cannot tell whether
the database moved: a recreated role that happens to get the old OID is
taken for the root.

Check that the role of that name is the principal you mean to trust.
Then, as the owner, rebind the root to it:

```sql
UPDATE morpholog.deployment_identity AS d
SET root_login_oid = r.oid FROM pg_catalog.pg_roles AS r
WHERE d.closed AND r.rolname = d.root_login
AND d.root_login_oid IS DISTINCT FROM r.oid;
```

A `createdb -T` copy on the same cluster keeps its root, because roles
belong to the whole cluster. A managed provider that recreates roles does
not keep them, so check after it has.

Only the root needs this. Grants to other logins are claims about actors,
and a login is matched by name when it proposes. Once new acts are
recorded and checkpointed, `audit verify` lists each login seen under both
OIDs as a `role_rebindings` finding, never a failure: after a move that is
expected. `pg_upgrade` keeps role OIDs (checked from PostgreSQL 18 to 19),
so an upgraded cluster needs no rebind.

### Moving a deployment to its own roles

A deployment provisioned before v0.0.14 was recorded with the shared pair
`morpholog_writer` and `morpholog_reader` when it granted them the floor by
name, and `migrate` warns while that pair reaches another database. If it
warns, give one of the deployments roles of its own. Stop its writers, then,
as the role that owns its tables:

```bash
morpholog roles move --role-prefix acme_ --login acme_app --database-url postgres:///acme
```

In one transaction this creates `acme_writer`, `acme_reader` and
`acme_executor`, grants them the floor, makes each `--login` a member of the new role of every kind it
held (with the same inherit and `SET ROLE` settings), revokes the floor from
the old pair in this database, and records the new pair. It prints a report:
the logins moved, the old pair's other direct members, which no longer hold
anything here through it, and the other databases the old pair still
reaches. What those members hold directly or through other roles is not
read.

It changes nothing when it cannot move faithfully: a named login that is
not a direct member of the old pair, cannot log in, or holds it with the
admin option; a new role name that already exists; an old role that is
itself a member of another role, which may reach this database however the
move revokes; a privilege PUBLIC holds on Morpholog's schemas or tables,
which granting the floor would revoke; or anything the old pair holds here
beyond Morpholog's floor - a privilege granted by hand, an object it owns, a
policy or default privilege naming it, a privilege on the database. It lists
what it found; remove it, or keep the old roles. The old
roles, and every membership in them, stay: they belong to the whole
cluster, and another deployment may still use them. Remove a login's old
membership only once no deployment needs it.

If the connection drops while the move commits, the report never arrives
and either outcome is possible. Reconnect as the owner and read
`morpholog.deployment_roles`: the new pair recorded means the move
committed; the old pair means it did not, and nothing changed.

The generated client has no method for this: it is run by the role that
owns the tables, which an application's login is not.

From here: the [developer introduction](developer-intro.md) builds a
governed model from scratch; [`embedder-integration.md`](embedder-integration.md)
is the integration contract.
