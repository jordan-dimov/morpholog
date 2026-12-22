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

A verifier reads its own evidence-pack format, and the format before it when that one holds rows written before the log had one order: v0.0.17 to v0.0.24 write format 19 and still verify the format 17 packs v0.0.15 and v0.0.16 wrote. A pack in any older format is refused as `unsupported_pack`; export it again from the upgraded database. Keep the old packs, and a binary of the release that wrote them: anyone who holds a pack without the database cannot export it again, and only that release verifies it. This holds even when little changed. A prefix pack from v0.0.14 (format 13) and a v0.0.15 export of the same record differ only in their first line, and v0.0.15 still refuses the older one. The other way round, v0.0.14 reports a format 17 pack as `malformed_pack`, with a detail that says to upgrade. The generated client's pack models, such as `PrefixPackManifest`, read the current format only. That does not change the semantics version an older receipt was decided under: its integrity can verify while the current release reports `not_re_evaluated` for its answer (see [semantics versions](runtime-semantics.md#semantics-versions)).

`morpholog init` provisions a schema; it never migrates one. That is
deliberate - it means running `init` against a live database cannot alter
it. Upgrading is its own verb, and it sits in a sequence that stops every
process on the database first and starts them on the new binary last. The
steps, one line each, are [the upgrade checklist](operating.md#upgrading-to-a-new-release);
this section explains them.

One migration, the canonical audit order, does most of its work before
the step that pauses writers: new columns, constraints and indexes are
added with the database in service, in steps that resume if interrupted,
and only the last transaction holds a lock, one that waits for writers and
lets readers carry on. The history's Merkle root is built in that service
too, in passes over the rows every writer has finished with, so the pause
covers only the rows written since the last pass and the live claims.
`migrate --check` reports it beforehand under `activation_preflight`: where
the preparation stands, how many rows the root already holds, the
estimated preparation time and writer pause, and anything that refuses the
cutover now (a prepared transaction left open, or a session this login
cannot see). The live claims are written as chunk rows of bounded size, so
no register is too large to activate, and the runner's memory does not
grow with them. A database activated by a development build from before
those chunks is not read; recreate it. One `migrate` runs at a time
on a database; a second is refused while the first holds its lock. To take the long part out of
the window, run `migrate --prepare` ahead of it; it stops with the
migration still pending and `--check` saying `ready`, and the plain
`migrate` in the window does only the cutover.

To try the migration first, migrate a copy (`createdb -T live trial`). A copy holds the same grants as its source, so `migrate` on it warns that this deployment's roles also hold privileges in the source database. For a copy that is expected, and no reason to move roles. Drop the copy before you migrate the live database, or that migrate warns about the copy too.

When a release moves the semantics version, the release notes say which decisions moved. `morpholog rehearse <programme>` with the programme you serve, after `migrate`, lists every committed proposal this binary would decide differently, so the ones a moved decision touches are found before anyone proposes again.

After the migration, `provision indexes` names every programme in one call. `provision indexes --check` asks the same question and changes nothing, so it belongs at deployment or service start, before the first write is accepted: a programme running unprovisioned is refused there instead of found by its latency.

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

The baseline is the schema v0.0.14 provisioned. A database from an older
release does not record it, and every command refuses it by name: bring it
to v0.0.14 with that release's binary first, then run this one. `migrate
--check` reports it instead, with `below_baseline` naming the release to
upgrade with.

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

### Running the migration to the canonical order

Migration 027 is the one that pauses writers, so it has a procedure. The
numbers are from a laptop with a history of three million audit rows and
three hundred thousand live claims; a server does better.

1. Back the database up, as before any migration.
2. `morpholog migrate --check`. It reports `activation_preflight`: how
   many legacy rows there are, the estimated preparation time, the
   estimated pause, and anything that refuses the cutover now.
3. `morpholog migrate --prepare`, ahead of the window, with the database
   in service. It adds the columns, constraints and indexes in steps and
   builds the history's Merkle root in passes over the rows every writer
   has finished with (about 13 microseconds per row: forty seconds for
   three million). Interrupted, it resumes from its last saved page; run
   it again. Run it again before the window too, so the cutover has only
   the rows written since to hash. `--check` then says `ready`.
4. `morpholog migrate` in the window. It waits for the writers that have
   already written, then holds every writer for the cutover. Measured:
   3.6 seconds at three hundred thousand live claims, 11 seconds at a
   million, 22 seconds at two million, about 0.5 seconds plus 11
   microseconds per claim. Readers are never held. Its memory stays near
   60 MB whatever the table holds.
5. `morpholog audit verify`, then `morpholog audit checkpoint`. Measured
   at two million live claims: the checkpoint takes 19 seconds and
   116 MB, `audit export` 20 seconds and 49 MB, `audit verify` 46 seconds
   and 2.4 GB, since it holds every live claim twice to compare the
   replay with the table; `audit verify-pack` on the exported pack needs
   about 21 MB. An `--as-of` read at the activation holds the whole
   state it rebuilds, 1.5 GB at a million claims.

If `migrate` is refused, the message says why: a prepared transaction
left open, a session this login cannot see, another `migrate` holding
the lock, or an object of another shape under one of the migration's
names. Fix that and run it again.

If `migrate` is interrupted, or the process dies before it reports, run
`migrate --check` first. The cutover is one transaction: either it
committed, and `--check` reports the database current with the
activation in place, in which case a second `migrate` changes nothing;
or it did not, and the database is still at the migration before, with
the preparation intact, in which case `migrate` runs the cutover again.
A dead process is not proof that the transaction failed; the database
is the record.

## Several projects on one machine

A `morpholog` on `PATH` serves every project on the machine. Migrate one
project's database with a newer binary and the older projects' binary
refuses that database, by name, until they upgrade too. So keep one binary
per version, side by side, and point each project at the one its generated
client was built for:

```bash
mkdir -p ~/.local/lib/morpholog/v0.0.24
tar -xzf "morpholog-v0.0.24-$TARGET.tar.gz" --strip-components=1 -C ~/.local/lib/morpholog/v0.0.24
export MORPHOLOG_BIN=~/.local/lib/morpholog/v0.0.24/morpholog   # per project
```

The generated Python client reads `MORPHOLOG_BIN` before `PATH`, and its
`open_client()` and `open_session()` refuse a binary of another version
than the client was generated for, by name, before the first call. Only
the client reads it: a shell script, Makefile or cron job that runs
`morpholog` gets whatever is first on `PATH`, so give those the pinned
path too. Upgrade
the binary and regenerate the client together; between the two, the
refusal says which side is behind.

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
