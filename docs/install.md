# Installing Morpholog

This page takes you from a fresh machine to your first accepted and refused
change. You need PostgreSQL 18 or later and one binary. You don't need Rust
or Docker. If you run Morpholog already, go to
[upgrading](#upgrading-an-existing-database),
[several projects on one machine](#several-projects-on-one-machine) or
[several deployments on one cluster](#several-deployments-on-one-cluster).

## 1. PostgreSQL 18 or later

Skip this step if `psql --version` already reports 18 or newer. PostgreSQL 19.0
works, but it plans each statement more slowly as the number of indexes
Morpholog has built grows (#964). If you have many indexes and need fast
answers, use 18.

On Ubuntu, the PostgreSQL project's own apt repository has current packages for
every supported release:

```bash
sudo apt install -y postgresql-common
sudo /usr/share/postgresql-common/pgdg/apt.postgresql.org.sh -y
sudo apt install -y postgresql-18
pg_isready   # reports "accepting connections" once the server is up
```

Let your own login create databases:

```bash
sudo -u postgres createuser --createdb "$USER"
```

That suits a trial on your own machine. In production, give each login only
what it needs, with [`init --least-privilege`](#several-deployments-on-one-cluster).

## 2. The binary

Releases have a binary for Linux (x86_64 and arm64) and for macOS on Apple
Silicon. On any other machine, including an Intel Mac, [build from
source](developer-intro.md#setup) and go on to [your first
change](#4-your-first-change).

This sets `TARGET` to the name of your machine's file, or says STOP if there is
none:

```bash
TARGET=$(case "$(uname -s)/$(uname -m)" in
  Linux/x86_64)              echo x86_64-unknown-linux-musl ;;
  Linux/aarch64|Linux/arm64) echo aarch64-unknown-linux-musl ;;
  Darwin/arm64)              echo aarch64-apple-darwin ;;
esac)
[ -n "$TARGET" ] && echo "$TARGET" \
  || echo "STOP: no prebuilt binary for $(uname -s)/$(uname -m) - build from source instead" >&2
```

From the [releases page](https://github.com/jordan-dimov/morpholog/releases),
download the `.tar.gz` file with that name in it, and the `.sha256` file beside
it. Check the download before you unpack or run anything. The checksum shows
that the file arrived intact:

```bash
sha256sum -c morpholog-*-"$TARGET".tar.gz.sha256   # macOS: shasum -a 256 -c
```

Each release after v0.0.23 is also signed, which shows where the file came
from. To check the signature you need the [GitHub CLI](https://cli.github.com),
logged in:

```bash
gh attestation verify morpholog-*-"$TARGET".tar.gz --repo jordan-dimov/morpholog \
  --signer-workflow jordan-dimov/morpholog/.github/workflows/release.yml \
  --source-ref refs/tags/vX.Y.Z      # the release you meant to install
```

It passes only for a file that this repository's release workflow built from
that tag. Keep the last flag, because without it an older release passes too.
For v0.0.23 and earlier the command fails with `HTTP 404`. The check says where
the file was built, and nothing about whether the code is right.

Then unpack it and put it on your `PATH`:

```bash
tar xzf morpholog-*-"$TARGET".tar.gz
mkdir -p ~/.local/bin
install morpholog-*-"$TARGET"/morpholog ~/.local/bin/morpholog
export PATH="$HOME/.local/bin:$PATH"   # add to ~/.bashrc or ~/.profile to keep it
morpholog --version
```

## 3. The examples

The download holds only the binary. The examples are in the repository, so
fetch it at the tag of the release you installed. The files on `main` may
already use something your binary does not have.

```bash
VERSION="$(morpholog --version | awk '{print $2}')"
git clone --branch "v$VERSION" --depth 1 https://github.com/jordan-dimov/morpholog.git
cd morpholog
```

The "Source code" archive attached to the release holds the same files.

**To try work that is not released yet,** use the `main-latest` build, which is
made again on every merge to `main`
(`releases/download/main-latest/morpholog-main-$TARGET.tar.gz`). Its
`--version` still reports the last release, so the commands above would fetch
the wrong files. Take the commit from the `main-latest` release notes instead:

```bash
git clone https://github.com/jordan-dimov/morpholog.git
cd morpholog && git checkout <sha from the main-latest release notes>
```

Use a `v*` release for anything you mean to keep.

## 4. Your first change

`check` reads a programme and reports any mistake in it. It needs no database:

```bash
morpholog check examples/03_double_entry_ledger/ledger.morph
```

To save changes, make a database and let `init` create Morpholog's tables in it:

```bash
createdb morpholog_intro
export DATABASE_URL=postgres:///morpholog_intro
morpholog init
```

Now post an entry of 100 to the ledger:

```bash
morpholog propose examples/03_double_entry_ledger/ledger.morph post_simple_entry \
  --actor you \
  --args-named '{"entry_id":"entry_001","posting_date":"2026-04-15",
                 "debit_account":"account_cash","credit_account":"account_revenue","amount":"100"}'
```

The answer is JSON with `"status": "committed"` and the claims that were added.
Run the same command again. This time the answer is `"status": "rejected"` with
`"rule": "entry_id_unused"`, because the ledger already has an `entry_001`, and
the ledger stays as it was. The trial balance shows the one entry, 100 in cash and -100 in
revenue:

```bash
morpholog inspect derived examples/03_double_entry_ledger/ledger.morph TrialBalanceRow
```

The [developer introduction](developer-intro.md) goes on from here and builds a
small programme from scratch.

## 5. Calling it from Python (optional, about 5 minutes)

This script stands in for a trading system. It takes a trade from capture to
settlement through a Python client generated from the rules. It needs Python
3.12 or later and `psql` on your `PATH`. Give it a database of its own, because
it deletes and remakes Morpholog's tables on every run:

```bash
createdb morpholog_scratch
DATABASE_URL=postgres:///morpholog_scratch python3 examples/etrm_embedder/etrm_lifecycle.py
```

To add Morpholog to an application of your own, read
[the embedding guide](embedder-integration.md).

## Upgrading an existing database

Follow [the upgrade checklist](operating.md#upgrading-to-a-new-release). It has
every step in order, one line each. This section gives the reasons behind them.

**Stop every process first, and start them on the new binary last.** A resident
session and an outbox worker ask only once, when they start, whether the
database is one they can serve. One left running through the migration can go on
writing until it is restarted. A backup taken while processes write also misses
what they wrote after it.

**`init` never upgrades a database; `migrate` does.** So running `init` against a
live database cannot alter its tables by accident. The migrations are inside the
binary, and `migrate` applies, in order, the ones your database has not recorded.
It then sets the privileges of the deployment's recorded roles again. A database
that is already current is otherwise left alone, and one made by `init` starts
out current.

**If `migrate` is interrupted,** run `migrate --check`. Each migration is saved
together with a record of it, so the check can say how far the database got, and
`migrate` does the rest. Go by that and not by how the process ended: a process
that died may still have saved its last step. Only one `migrate` runs at a time
on a database, and a second is refused while the first runs.

**Try the migration on a copy first.** The copy has the same grants as the
original, so `migrate` on it warns that this deployment's roles also hold
privileges in the source database. That is expected on a copy, and no reason to
move roles. Drop the copy before you migrate the live database, or that run warns
about the copy too.

**Check what the new binary decides differently.** When a release decides some
proposals differently, its notes give the new [semantics
version](runtime-semantics.md#semantics-versions) and say which decisions moved.
After `migrate`, run `morpholog rehearse <programme>` with the programme you
serve. It lists every committed proposal the new binary would decide differently,
so you find them before anyone proposes again.

**Build the indexes the new binary needs.** Run `provision indexes` once, naming
every programme the database serves. `provision indexes --check` asks the same
question and changes nothing. Run it when you deploy, before the first write, and
it fails if an index is missing, which you would otherwise learn from slow
answers. It also fails on indexes only the old binary needed, and an upgrade keeps
those until you prune. A service that checks when it starts should use [the start
check](operating.md#checking-indexes-when-a-service-starts), which passes on them.

### A database from before v0.0.17

This binary can upgrade a database from v0.0.17 or later. An older one needs
another release first, and `migrate --check` names it in
`below_baseline.upgrade_with`.

- From v0.0.14, v0.0.15 or v0.0.16: run v0.0.24's `migrate`, then this one's.
- From anything older: run v0.0.14's `migrate`, then v0.0.24's, then this one's.

Try the whole sequence on a copy first. Before each `migrate`, run the same
binary's `migrate --check`. While migration 27 is pending, v0.0.24 reports
`activation_preflight`. Clear any `refusals` in it before you go on, including
prepared transactions and sessions your login cannot see. This binary can list
the views you have to drop only once the earlier upgrades are done.

On the live database, run all the migrations in one window, after the checkpoint
and the backup, with every process stopped. Between releases, repeat [step 3 of
the checklist](operating.md#upgrading-to-a-new-release).

v0.0.24's `migrate` can save all its migrations and still end with an error:
`schema "morpholog_read" does not exist`. This happens when the deployment has
roles of its own and someone dropped its `morpholog_read` schema, which v0.0.16's
guide allowed. If `recorded_version_before` is 41, the migrations were saved.
Run this binary's `migrate`, which makes the grants.

### A database that was prepared

Earlier releases had a `migrate --prepare`, which could leave a database at
migration 26. An interrupted `migrate` can also leave it at 26 or 27. To find
out, look at `below_baseline.recorded` in this binary's `migrate --check`. No
released binary can take a checkpoint of a database at either version, or verify
it.

1. Keep all processes stopped. Keep the backup and the checkpoint from before the
   first migration, and export their directory as `UPGRADE_DIR`. Step 7 of the
   checklist expects the original checkpoint there, in `before-upgrade.json`.
2. Dump the interrupted database into a fresh directory and restore it to an
   empty trial database. Set `TRIAL_URL` as in [step 4 of the
   checklist](operating.md#upgrading-to-a-new-release). Skip the old binary's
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

3. In the trial shell, start step 5 of the checklist with v0.0.24. At migration
   26 its check must show no activation refusals. At 27 it leaves out
   `activation_preflight`. In step 7, verify against the original checkpoint. If
   you have none, leave out `--anchor-file` and its path: that checks only that
   the record agrees with itself.
4. When the trial has passed, drop the trial database and run the checklist from
   step 5 on the live one. To go back instead, restore the backup from before the
   first migration and start the original binary.

### Going back, and who may migrate

**To go back, restore the backup.** You cannot run an older binary against a
migrated database. Apart from `init` and `migrate`, every command that opens a
database refuses one newer than itself before its first query, and one older than
itself the same way, naming `morpholog migrate`. `migrate` itself upgrades a
database that is behind and refuses one that is ahead, and `migrate --check`
reports the state of either.

Don't use `init` to find out whether a database is current. With `--skip-if-exists`
it succeeds whatever the version, unless you also give `--least-privilege` or
`--root-actor`. With `--reset` and `--i-know-this-deletes-data` it drops the
tables and makes them again.

**If several processes share a database,** such as a web service and a nightly
job, treat them as one: stop them all, migrate once, and start them all on the
new binary. If you forget one and it starts on the wrong binary, it is refused and
writes nothing. That does not protect you from a process that was never stopped.

**Run `migrate` as the role that owns the tables,** the one that ran `init`. With
`--least-privilege`, the writer role your application uses cannot change tables,
so it cannot migrate. `migrate --check` only reads, and every role of the
deployment may read the record, so a deployment script can ask without the rights
to act.

**If you made a role's grants by hand, extend them yourself.** `migrate` renews
the grants of the deployment's recorded roles on every run, because a `GRANT`
cannot cover a table that did not exist when it ran. It does not know about other
roles. From migration 42, a role that proposes needs `SELECT` on
`morpholog.program_fit` and `EXECUTE` on `morpholog.fit_program(text, jsonb)`. One
that proposes, explains, or runs `session` or `serve` needs `EXECUTE` on
`morpholog.program_misfits(text, jsonb)`.

### Evidence packs from an older release

An evidence pack is a copy of the history that someone else can verify without
your database. Its first line names its format, and each release verifies only
some formats:

- v0.0.17 to v0.0.26 write format 19. They also verify the format 17 packs that
  v0.0.15 and v0.0.16 wrote.
- A pack in any older format is refused as `unsupported_pack`. Export it again
  from the upgraded database.
- The other way round, v0.0.14 reports a format 17 pack as `malformed_pack`, with
  a detail that says to upgrade.

The format counts even when little else changed. A v0.0.14 pack of part of the
history (format 13) and v0.0.15's export of the same record differ only in their
first line, and v0.0.15 still refuses the older one.

Keep your old packs, and a binary of the release that wrote them. Someone who
holds a pack but not the database cannot export it again, and only that release
can verify it. The generated client's pack models, such as `PrefixPackManifest`,
read the current format only.

A receipt can verify as unaltered while the current release reports
`not_re_evaluated` for its answer. That means the decision was made under an
earlier [semantics version](runtime-semantics.md#semantics-versions).

## Several projects on one machine

A `morpholog` on your `PATH` serves every project on the machine. If you migrate
one project's database with a newer binary, the other projects' older binary
refuses that database, and the newer binary refuses theirs until they migrate. So
keep one binary for each version, and point each project at the one its generated
client was built for:

```bash
mkdir -p ~/.local/lib/morpholog/v0.0.26
tar -xzf "morpholog-v0.0.26-$TARGET.tar.gz" --strip-components=1 -C ~/.local/lib/morpholog/v0.0.26
export MORPHOLOG_BIN=~/.local/lib/morpholog/v0.0.26/morpholog   # per project
```

The generated Python client uses `MORPHOLOG_BIN` if it is set, and looks on `PATH`
if it is not. Its `open_client()` and `open_session()` refuse a binary of a version
the client does not work with, before the first call, and name both versions.
Upgrade the binary and regenerate the client together. From 0.1.0, a later patch
of the same minor release needs no new client.

Only the client reads `MORPHOLOG_BIN`. A shell script, Makefile or cron job that
runs `morpholog` gets the first one on `PATH`, so give those the full path too.

## Several deployments on one cluster

A PostgreSQL cluster is one running server, which can hold many databases. Its
roles belong to the whole cluster, not to one database. So each deployment you
set up with `--least-privilege` needs roles of its own, and you choose the
beginning of their names:

```bash
morpholog init --least-privilege --role-prefix acme_ --database-url postgres:///acme
```

This creates `acme_writer`, `acme_reader` and `acme_executor`, grants them
privileges in this database only, and records them there. The generated client
takes the same prefix: `init(least_privilege=True, role_prefix="acme_")`.

A prefix is at most 55 characters, so that every name fits PostgreSQL's limit.
Before the executor role existed it could be 57. A deployment with a prefix of 56
or 57 characters cannot add the executor under it, so [move
it](#moving-a-deployment-to-its-own-roles) to a shorter prefix, which creates all
three roles.

**Grant each login the roles of one deployment only.** A login with two
deployments' writer roles can write to both.

**`migrate` renews the grants of the recorded roles, and of no others.** It never
creates a role, and it refuses if a recorded one is gone. It warns when this
deployment's roles also hold privileges in, or on, another database.

**`init --least-privilege` refuses before it creates or drops anything** if it
could not finish. It refuses:

- a prefix other than the one this database has recorded
- a recorded role that no longer exists
- a role name that already exists but that this database has not recorded, for
  which the answer is another prefix
- a login that may not create roles
- a schema that is behind or ahead of the binary; if it is behind, run
  `morpholog migrate` first.

The same holds with `--reset`, which deletes the record and starts again.
`init --reset --least-privilege` gives the new tables to the roles the database
had recorded. A reset without `--least-privilege` forgets them but leaves them on
the cluster, so their prefix is refused until you drop them or choose another.

**If your application connects as the owner of the tables,** these roles do not
limit it. Two such setups are supported. In the first, the roles are recorded and
have no members. Morpholog keeps their privileges up to date, ready for a login
you may add later. In the second, `morpholog.deployment_roles` is empty, and
`migrate` grants nothing. Neither tells you which PostgreSQL privileges exist,
because a grant made outside Morpholog is not in its record.

### Restoring onto another cluster

Take the backup without the rows of one table:

```bash
pg_dump --exclude-table-data=morpholog.audit_order_txn "$DATABASE_URL" > backup.sql
```

Restore the whole dump, onto a cluster where this deployment's roles exist and
belong to it alone. A dump carries its grants by role name, so if another
deployment there uses the same names, the next `migrate` warns. Then prove the
backup by using it: run `audit verify` against a checkpoint you kept elsewhere,
propose an act, and verify again.

**Why one table is left out.** `audit_order_txn` holds the place in the history of
each open transaction, by its PostgreSQL transaction id. Those ids belong to one
cluster. Up to v0.0.24, a restored row made the new cluster refuse the act that
reached the same id, perhaps long after the restore, with `duplicate key value
violates unique constraint "audit_order_txn_pkey"`. Nothing wrong was saved, and
`audit verify` passes on such a database.

- **A database at the current schema** needs no care. A restored row matches
  nothing and is soon removed, so leaving the rows out is only tidier.
- **A database from v0.0.17 to v0.0.24 that is already restored** is cured by
  `migrate`. To stay on the old release, stop every process and run
  `DELETE FROM morpholog.audit_order_txn` as the schema's owner, before the first
  act.

If nothing has written to the restored database, any row in the table is a
leftover. In a running database, rows there are normal.

**If every act is refused after a restore,** with `materialized view
"audit_order_generation" has not been populated`, the restore was cut short or the
dump held the schema alone. Restore again from a whole dump.

**Loading only the data into a database that `init` made is not supported.** With
the triggers off it goes in and verifies, and the new cluster can still refuse
acts later. If you have done it, run this as the schema's owner before the first
act:

```sql
REFRESH MATERIALIZED VIEW morpholog.audit_order_generation;
```

A dump of the data alone also names each part of the claims table, and a new
database has only the shared one. If a predicate was given [a part of its
own](embedder-integration.md#a-predicate-with-a-part-of-its-own), make the dump
with `--load-via-partition-root`.

#### The root login after a restore

A [closed deployment](embedder-integration.md#closing-a-deployment) lets one login
act as its root. It knows that login by name and by PostgreSQL's internal number
for the role, its OID. A role that was dropped and made again under the same name
is therefore not the root. A restore onto another cluster usually looks the same:
the roles you make there get new OIDs, and the root is refused.

`migrate` and `check --database-url` warn about this before the first act. They
warn when the OID does not match. They cannot tell whether the database moved, so
a role that happens to get the old OID is taken for the root.

Check that the role of that name is the one you mean to trust. Then, as the
owner, make it the root again:

```sql
UPDATE morpholog.deployment_identity AS d
SET root_login_oid = r.oid FROM pg_catalog.pg_roles AS r
WHERE d.closed AND r.rolname = d.root_login
AND d.root_login_oid IS DISTINCT FROM r.oid;
```

Only the root needs this. Other logins are matched by name when they propose. Once
new acts are recorded and checkpointed, `audit verify` lists each login it has
seen under two OIDs in `role_rebindings`. That is expected after a move, and it is
never a failure.

You can skip this after a `createdb -T` copy on the same cluster, which keeps its
roles, and after `pg_upgrade`, which keeps role OIDs (checked from PostgreSQL 18
to 19). A managed provider that makes the roles again does not keep them, so check
after it has.

### Moving a deployment to its own roles

Before v0.0.14, `--least-privilege` gave every deployment on a cluster the same two
roles, `morpholog_writer` and `morpholog_reader`. If yours still has them,
`migrate` warns while they also reach another database. In that case, give one of
the deployments roles of its own. Stop its writers, then run this as the role that
owns its tables:

```bash
morpholog roles move --role-prefix acme_ --login acme_app --database-url postgres:///acme
```

In one transaction this:

1. creates `acme_writer`, `acme_reader` and `acme_executor`, and grants them their
   privileges;
2. makes each `--login` a member of the new role of every kind it held, with the
   same inherit and `SET ROLE` settings;
3. takes those privileges in this database away from the old pair, and records the
   new roles.

It prints the logins it moved and the other databases the old pair still reaches.
It also lists the old pair's other direct members, which no longer hold anything
here through it. It does not look at what those members hold directly or through
other roles.

**It changes nothing if it cannot move everything faithfully.** It lists what it
found. Remove that, or keep the old roles. It refuses when:

- a named login is not a direct member of the old pair, cannot log in, or holds
  it with the admin option
- a new role name already exists
- an old role is itself a member of another role, through which it could still
  reach this database
- PUBLIC holds a privilege on Morpholog's schemas or tables, which setting up the
  new roles would revoke
- the old pair holds anything here that Morpholog did not grant: a privilege
  granted by hand or on the database itself, an object it owns, or a policy or
  default privilege that names it.

The old roles and their memberships stay, because another deployment on the
cluster may still use them. Remove a login's old membership only once no
deployment needs it.

If the connection drops while the move is being saved, you get no report, and it
may have gone either way. Connect again as the owner and read
`morpholog.deployment_roles`. If it has the new names, the move was saved. If it
has the old pair, nothing changed.

The generated client has no method for this, because it takes the role that owns
the tables, and an application's login is not that role.
