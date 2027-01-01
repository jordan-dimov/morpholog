//! A backup is good when the restored database verifies and carries on.
//! Each test starts PostgreSQL servers of its own, since a transaction id
//! belongs to one server: a dump goes from a server that has counted far to
//! one that has not, and acts are proposed as the new server reaches the
//! ids of the rows the dump brought.
//!
//! The attacker capability modelled is none: an operator with `pg_dump`.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

const NOTES: &str = "program notes
predicate Note(n: Subject)
transformation note(n):
    admit Note(n)
";

const NEW: &str = env!("CARGO_BIN_EXE_morpholog");

/// The directory of the server's programs: `PG_BINDIR`, or where Debian and
/// Ubuntu put version 18. Without it the tests are skipped, except in CI.
fn pg_bindir() -> Option<PathBuf> {
    let dir = std::env::var_os("PG_BINDIR")
        .map_or_else(|| "/usr/lib/postgresql/18/bin".into(), PathBuf::from);
    if dir.join("initdb").exists() {
        return Some(dir);
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "no initdb in {}",
        dir.display()
    );
    eprintln!("skipped: no initdb in {}; set PG_BINDIR", dir.display());
    None
}

fn ok(command: &mut Command) -> String {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// A server on a socket of its own, stopped when dropped.
struct Server {
    bin: PathBuf,
    dir: TempDir,
}

impl Server {
    fn start(bin: &Path) -> Self {
        let server = Self {
            bin: bin.to_path_buf(),
            dir: TempDir::new().unwrap(),
        };
        let data = server.dir.path().join("data");
        ok(server
            .program("initdb")
            .args(["-A", "trust", "-U", "postgres", "--no-sync", "-D"])
            .arg(&data));
        ok(server
            .program("pg_ctl")
            .args(["-w", "start", "-D"])
            .arg(&data)
            .arg("-l")
            .arg(server.dir.path().join("log"))
            .arg("-o")
            .arg(format!(
                "-c listen_addresses='' -c fsync=off -c max_prepared_transactions=1 -k {}",
                server.dir.path().display()
            )));
        ok(server.program("createdb").arg("notes"));
        server
    }

    fn program(&self, name: &str) -> Command {
        let mut command = Command::new(self.bin.join(name));
        command
            .env("PGHOST", self.dir.path())
            .env("PGPORT", "5432")
            .env("PGUSER", "postgres");
        command
    }

    fn url(&self) -> String {
        format!(
            "postgresql:///notes?host={}&user=postgres",
            self.dir.path().display()
        )
    }

    fn sql(&self, sql: &str) -> String {
        ok(self
            .program("psql")
            .args(["-XAtq", "-v", "ON_ERROR_STOP=1", "-d", "notes", "-c", sql]))
        .trim()
        .to_string()
    }

    fn number(&self, sql: &str) -> i64 {
        self.sql(sql).parse().unwrap()
    }

    /// Use up transaction ids until the next is `to`, or do nothing if the
    /// server is past it.
    fn count_up_to(&self, to: i64) {
        self.sql(&format!(
            "DO $$ BEGIN
                 WHILE pg_current_xact_id()::text::bigint < {to} - 1 LOOP COMMIT; END LOOP;
             END $$"
        ));
    }

    fn dump(&self, format: &str, to: &Path) {
        ok(self
            .program("pg_dump")
            .args(["-d", "notes", "-F", format, "-f"])
            .arg(to));
    }

    fn restore(&self, format: &str, jobs: &str, from: &Path) {
        if format == "p" {
            ok(self
                .program("psql")
                .args(["-Xq", "-v", "ON_ERROR_STOP=1", "-d", "notes", "-f"])
                .arg(from));
        } else {
            ok(self
                .program("pg_restore")
                .args(["-e", "-j", jobs, "-d", "notes"])
                .arg(from));
        }
    }

    fn morpholog(&self, binary: &Path) -> Command {
        let mut command = Command::new(binary);
        command.env("DATABASE_URL", self.url());
        command
    }

    /// Propose `count` notes as one batch and say what each answer was.
    fn act(&self, binary: &Path, prefix: &str, count: usize) -> Vec<serde_json::Value> {
        let programme = self.dir.path().join("notes.morph");
        std::fs::write(&programme, NOTES).unwrap();
        let rows: String = (0..count)
            .map(|i| {
                format!(
                    "{{\"transformation\":\"note\",\"actor\":\"clerk\",\"args_named\":{{\"n\":\"{prefix}{i}\"}}}}\n"
                )
            })
            .collect();
        let batch = self.dir.path().join("batch.ndjson");
        std::fs::write(&batch, rows).unwrap();
        let output = self
            .morpholog(binary)
            .arg("propose")
            .arg(&programme)
            .arg("--batch")
            .arg(&batch)
            .output()
            .unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn acts_commit(&self, binary: &Path, prefix: &str, count: usize) {
        let answers = self.act(binary, prefix, count);
        assert_eq!(answers.len(), count);
        for (i, answer) in answers.iter().enumerate() {
            assert_eq!(answer["status"], "committed", "act {i}: {answer}");
        }
    }

    /// A checkpoint kept outside the database.
    fn checkpoint(&self, binary: &Path) -> PathBuf {
        let kept = self.dir.path().join("checkpoint.json");
        let said = ok(self.morpholog(binary).args(["audit", "checkpoint"]));
        std::fs::write(&kept, said).unwrap();
        kept
    }

    fn verifies_against(&self, binary: &Path, anchor: &Path) {
        let said = ok(self
            .morpholog(binary)
            .args(["audit", "verify", "--anchor-file"])
            .arg(anchor));
        let verdict: serde_json::Value = serde_json::from_str(&said).unwrap();
        assert_eq!(verdict["passes"], true, "{said}");
    }

    /// Leftover rows, the least and the greatest of their ids.
    fn leftovers(&self) -> (i64, i64, i64) {
        (
            self.number("SELECT count(*) FROM morpholog.audit_order_txn"),
            self.number("SELECT min(xid::text::bigint) FROM morpholog.audit_order_txn"),
            self.number("SELECT max(xid::text::bigint) FROM morpholog.audit_order_txn"),
        )
    }
}

/// Plain, archived and restored in parallel; then the restored database is
/// itself dumped and restored.
#[test]
fn a_restored_database_carries_on_in_every_format() {
    let Some(bin) = pg_bindir() else { return };
    let new = Path::new(NEW);
    let origin = Server::start(&bin);
    ok(origin.morpholog(new).arg("init"));
    origin.count_up_to(6000);
    origin.acts_commit(new, "origin", 80);
    let storage = |args: &[&str]| {
        ok(origin
            .morpholog(new)
            .args(["provision", "storage"])
            .args(args))
    };
    assert_eq!(
        storage(&[]).split_whitespace().collect::<Vec<_>>(),
        ["shared", "80", "Note"]
    );
    let said = storage(&["Note", "--dry-run"]);
    assert!(
        said.contains("would move 80 claims of Note") && said.contains("nothing changed"),
        "{said}"
    );
    assert!(storage(&["Note"]).starts_with("moved 80 claims of Note"));
    assert!(storage(&["Note"]).contains("already; nothing to do"));
    origin.acts_commit(new, "apart", 20);
    let anchor = origin.checkpoint(new);
    let dump = origin.dir.path().join("dump");

    let carry_on = |from: &Server, format: &str, jobs: &str| {
        from.dump(format, &dump);
        let server = Server::start(&bin);
        server.restore(format, jobs, &dump);
        let (rows, least, greatest) = server.leftovers();
        assert!(rows > 5, "the dump carries finished rows: {rows}");
        server.verifies_against(new, &anchor);
        server.count_up_to(least - 5);
        let reached = server.number("SELECT pg_current_xact_id()");
        assert!(reached < least, "{reached} is short of {least}");
        server.acts_commit(new, &format!("{format}{jobs}"), 150);
        let after = server.number("SELECT pg_current_xact_id()");
        assert!(after > greatest, "{after} is past {greatest}");
        server.verifies_against(new, &anchor);
        server
    };
    carry_on(&origin, "p", "1");
    carry_on(&origin, "c", "4");
    let restored = carry_on(&origin, "c", "1");
    // Its new rows must be ahead of the next server too.
    restored.count_up_to(12_000);
    restored.acts_commit(new, "again", 20);
    carry_on(&restored, "c", "1");
}

/// A dump of the data alone does not compute the generation. Loaded with
/// the triggers off into a database `init` made, it verifies and still
/// holds rows of the generation in force, so the guide asks for a refresh.
#[test]
fn data_loaded_alone_carries_on_once_the_generation_is_refreshed() {
    let Some(bin) = pg_bindir() else { return };
    let new = Path::new(NEW);
    let origin = Server::start(&bin);
    ok(origin.morpholog(new).arg("init"));
    origin.count_up_to(6000);
    origin.acts_commit(new, "origin", 80);
    ok(origin.morpholog(new).args(["provision", "storage", "Note"]));
    origin.acts_commit(new, "apart", 20);
    let anchor = origin.checkpoint(new);
    let dump = origin.dir.path().join("data.sql");
    ok(origin
        .program("pg_dump")
        .args(["-d", "notes", "--data-only", "--disable-triggers"])
        .args(["--load-via-partition-root", "-f"])
        .arg(&dump));

    let server = Server::start(&bin);
    ok(server.morpholog(new).arg("init"));
    // The rows `init` wrote are refused a second time, and the rest go in.
    let loaded = server
        .program("psql")
        .args(["-Xq", "-d", "notes", "-f"])
        .arg(&dump)
        .output()
        .unwrap();
    assert!(loaded.status.success());
    let said = String::from_utf8(loaded.stderr).unwrap();
    // The dump also switches off the triggers of the predicate's own part,
    // which the new database has not, and which has none.
    let errors: Vec<_> = said
        .lines()
        .filter_map(|line| line.split_once("ERROR:  "))
        .map(|(_, error)| error)
        .filter(|error| !(error.contains("claims_of_") && error.ends_with("does not exist")))
        .collect();
    assert_eq!(
        errors,
        ["deployment_identity_pkey", "schema_migrations_pkey"]
            .map(|key| format!("duplicate key value violates unique constraint \"{key}\"")),
        "{said}"
    );
    server.verifies_against(new, &anchor);
    let behind =
        "SELECT count(*) FROM morpholog.audit_order_txn t, morpholog.audit_order_generation g
         WHERE t.generation = g.generation";
    let (rows, least, _) = server.leftovers();
    assert!(rows > 5, "the dump carries finished rows: {rows}");
    assert_eq!(server.number(behind), rows);

    server.sql("REFRESH MATERIALIZED VIEW morpholog.audit_order_generation");
    assert_eq!(server.number(behind), 0);
    server.count_up_to(least - 5);
    server.acts_commit(new, "after", 150);
    server.verifies_against(new, &anchor);
}

/// The objects of the schema that do not belong to its owner.
fn divided(server: &Server) -> String {
    server.sql(
        "SELECT string_agg(name, ', ') FROM (
             SELECT relname::text AS name, relowner AS owner FROM pg_class
              WHERE relnamespace = 'morpholog'::regnamespace
             UNION ALL
             SELECT proname::text, proowner FROM pg_proc
              WHERE pronamespace = 'morpholog'::regnamespace) AS made
          WHERE owner <> '\"Key-Keeper\"'::regrole",
    )
}

/// A database the previous release wrote: backed up, restored elsewhere,
/// verified by the release that wrote it, upgraded, and carried on. The
/// previous release cannot carry on by itself, which shows the acts here do
/// meet the leftover rows. The schema belongs to a role of its own, and the
/// upgrade is run by a superuser who is not that role.
#[test]
fn a_backup_of_the_previous_release_is_restored_upgraded_and_carries_on() {
    let Some(bin) = pg_bindir() else { return };
    let Some(old) = common::v0_0_24() else { return };
    let new = Path::new(NEW);
    let origin = Server::start(&bin);
    origin.sql("CREATE ROLE \"Key-Keeper\" SUPERUSER");
    ok(origin
        .morpholog(&old)
        .env("PGOPTIONS", "-c role=Key-Keeper")
        .arg("init"));
    origin.count_up_to(6000);
    origin.acts_commit(&old, "origin", 100);
    let anchor = origin.checkpoint(&old);
    let dump = origin.dir.path().join("dump");
    origin.dump("c", &dump);

    let server = Server::start(&bin);
    server.sql("CREATE ROLE \"Key-Keeper\"; CREATE ROLE \"On-Call\" SUPERUSER");
    server.restore("c", "1", &dump);
    assert_eq!(
        server.sql("SELECT nspowner::regrole FROM pg_namespace WHERE nspname = 'morpholog'"),
        "\"Key-Keeper\""
    );
    server.verifies_against(&old, &anchor);
    let (rows, least, _) = server.leftovers();
    assert!(rows > 5, "the dump carries finished rows: {rows}");
    server.count_up_to(least - 5);
    let refused = server
        .act(&old, "old", 20)
        .into_iter()
        .find(|a| a["status"] != "committed")
        .unwrap();
    assert!(
        refused.to_string().contains("audit_order_txn_pkey"),
        "{refused}"
    );

    let upgrade = || {
        let mut command = server.morpholog(new);
        command
            .env("PGOPTIONS", "-c role=On-Call")
            .arg("migrate")
            .output()
            .unwrap()
    };
    // Only the change of owner alters a materialised view, so this stops
    // the last migration there. It must then not be recorded.
    server.sql(
        "CREATE FUNCTION public.stop() RETURNS event_trigger LANGUAGE plpgsql
             AS $$ BEGIN RAISE EXCEPTION 'stopped here'; END $$;
         CREATE EVENT TRIGGER stop ON ddl_command_start
             WHEN TAG IN ('ALTER MATERIALIZED VIEW') EXECUTE FUNCTION public.stop()",
    );
    let stopped = upgrade();
    assert!(
        !stopped.status.success()
            && String::from_utf8_lossy(&stopped.stderr).contains("stopped here"),
        "{stopped:?}"
    );
    assert_eq!(
        server.number("SELECT max(version) FROM morpholog.schema_migrations"),
        44
    );
    assert_eq!(
        server.sql("SELECT to_regclass('morpholog.audit_order_generation')"),
        ""
    );
    assert_eq!(divided(&server), "", "what is recorded has its owner");
    server.sql("DROP EVENT TRIGGER stop");

    let upgraded = upgrade();
    assert!(upgraded.status.success(), "{upgraded:?}");
    assert_eq!(divided(&server), "", "what the upgrade made has its owner");
    let owner = |arguments: &[&str]| {
        let mut command = server.morpholog(new);
        command
            .env("PGOPTIONS", "-c role=Key-Keeper")
            .args(arguments);
        ok(&mut command)
    };
    owner(&["migrate"]);
    // A database that an earlier release left divided, already current.
    server.sql("ALTER TABLE morpholog.deployment_identity OWNER TO \"On-Call\"");
    ok(server
        .morpholog(new)
        .env("PGOPTIONS", "-c role=On-Call")
        .arg("migrate"));
    owner(&["migrate"]);
    server.verifies_against(new, &anchor);
    server.acts_commit(new, "new", 150);
    server.verifies_against(new, &anchor);
}

/// Attacker capability: the writer's login, with SQL of its own. The
/// generation is the owner's alone.
#[test]
fn the_writer_cannot_touch_the_generation() {
    let Some(bin) = pg_bindir() else { return };
    let server = Server::start(&bin);
    ok(server.morpholog(Path::new(NEW)).args([
        "init",
        "--least-privilege",
        "--role-prefix",
        "mtest_restore_",
    ]));
    for statement in [
        "SELECT * FROM morpholog.audit_order_generation",
        "REFRESH MATERIALIZED VIEW morpholog.audit_order_generation",
        "DROP MATERIALIZED VIEW morpholog.audit_order_generation",
        "SELECT * FROM morpholog.audit_order_txn",
    ] {
        let output = server
            .program("psql")
            .args(["-Xq", "-v", "ON_ERROR_STOP=1", "-d", "notes"])
            .args(["-c", "SET ROLE mtest_restore_writer", "-c", statement])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(
            said.contains("permission denied for") || said.contains("must be owner"),
            "{statement}: {said}"
        );
    }
}

/// A prepared transaction still needs its row, so the migration that
/// replaces the key waits for it, and changes nothing if it gives up.
#[test]
fn the_new_key_waits_for_a_prepared_transaction() {
    const ACT: &str = "INSERT INTO morpholog.audit (
            transition_id, transformation_name, arguments, actor, invariant_epoch,
            invariants_checked, asserted_claims, retracted_claims, emitted_intents, attestation,
            parameters, model_hash, semantics_version, drawn_subjects, operations)
         VALUES (gen_random_uuid(), 'probe', '[]', '{\"type\": \"subject\", \"value\": \"w\"}', 1,
            '[]', '[]', '[]', '[]', '{\"mode\": \"gateway\", \"authenticated_by\": \"w\"}', '[]',
            (SELECT DISTINCT model_hash FROM morpholog.audit WHERE transformation_name = 'note'),
            1, '[]', '[]')";
    const KEY: &str = "SELECT pg_get_constraintdef(oid) FROM pg_constraint
         WHERE conname = 'audit_order_txn_pkey'";
    let Some(bin) = pg_bindir() else { return };
    let Some(old) = common::v0_0_24() else { return };
    let new = Path::new(NEW);
    let before = Server::start(&bin);
    ok(before.morpholog(&old).arg("init"));
    let trigger = before.sql("SELECT pg_get_functiondef('morpholog.audit_order_assign'::regproc)");

    let server = Server::start(&bin);
    ok(server.morpholog(new).arg("init"));
    server.acts_commit(new, "n", 1);
    server.sql(&format!(
        "DROP MATERIALIZED VIEW morpholog.audit_order_generation;
         ALTER TABLE morpholog.audit_order_txn DROP COLUMN generation,
             ADD CONSTRAINT audit_order_txn_pkey PRIMARY KEY (xid);
         ALTER TABLE morpholog.claims DETACH PARTITION morpholog.claims_shared;
         DROP TABLE morpholog.claims;
         ALTER TABLE morpholog.claims_shared RENAME TO claims;
         ALTER TABLE morpholog.index_requirement DROP COLUMN predicate_name;
         DELETE FROM morpholog.schema_migrations WHERE version >= 45;
         {trigger}"
    ));
    server.sql(&format!("BEGIN; {ACT}; PREPARE TRANSACTION 'held'"));

    let refused = server
        .morpholog(new)
        .env("PGOPTIONS", "-c lock_timeout=300ms")
        .arg("migrate")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && said.contains("lock timeout"),
        "{said}"
    );
    assert_eq!(server.sql(KEY), "PRIMARY KEY (xid)");

    server.sql("COMMIT PREPARED 'held'");
    ok(server.morpholog(new).arg("migrate"));
    assert_eq!(server.sql(KEY), "PRIMARY KEY (generation, xid)");
    server.sql(ACT);
    assert_eq!(server.number("SELECT count(*) FROM morpholog.audit"), 3);
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self
            .program("pg_ctl")
            .args(["-m", "immediate", "-D"])
            .arg(self.dir.path().join("data"))
            .arg("stop")
            .output();
    }
}
