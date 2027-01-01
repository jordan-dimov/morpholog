//! Shared helpers for the CLI integration suites: the binary path, the
//! repo root, temp `.morph` writers, the connecting role, and released
//! binaries for upgrade tests.

#![allow(
    dead_code,
    reason = "each test binary uses a different subset of these helpers"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

pub(crate) fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_morpholog")
}

pub(crate) fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root resolves")
}

/// A temp `.morph` fixture that owns its directory, removed when dropped.
pub(crate) struct Fixture {
    pub path: PathBuf,
    _dir: tempfile::TempDir,
}

impl std::ops::Deref for Fixture {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.path
    }
}

/// Write `content` to a fresh temp `.morph`.
pub(crate) fn write_fixture(name: &str, content: &str) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(format!("{name}.morph"));
    std::fs::write(&path, content).expect("write fixture");
    Fixture { path, _dir: dir }
}

/// The suites' connection string, from `DATABASE_URL`, with the default
/// user applied as the binary applies it.
pub(crate) fn database_url() -> String {
    let url = std::env::var("DATABASE_URL").expect(
        "DATABASE_URL must be set for morpholog-cli integration tests \
         (e.g. postgres:///morpholog_dev)",
    );
    morpholog_postgres::with_connection_defaults(&url)
}

/// The same connection string, naming another database.
pub(crate) fn with_database(url: &str, name: &str) -> String {
    let (base, query) = url
        .split_once('?')
        .map_or((url, None), |(b, q)| (b, Some(q)));
    let swapped = match base.rsplit_once('/') {
        Some((prefix, _)) => format!("{prefix}/{name}"),
        None => base.to_string(),
    };
    match query {
        Some(q) => format!("{swapped}?{q}"),
        None => swapped,
    }
}

/// Truncate the schema before a test, so the suites run serially
/// without crosstalk.
pub(crate) async fn reset_db() {
    let pool = morpholog_postgres::PgPool::connect(&database_url())
        .await
        .expect("connect to test DB");
    morpholog_postgres::testing::reset_database(&pool)
        .await
        .expect("truncate");
}

/// A database of the test's own, with the schema, so a test can break it
/// without touching the shared one. Dropped by [`OwnDatabase::drop_it`].
pub(crate) struct OwnDatabase {
    admin: morpholog_postgres::PgPool,
    pub name: String,
    pub url: String,
}

impl OwnDatabase {
    pub(crate) async fn new(tag: &str) -> Self {
        let base = database_url();
        let name = format!("morpholog_cli_{tag}_{}", std::process::id());
        let admin = morpholog_postgres::PgPool::connect(&with_database(&base, "postgres"))
            .await
            .expect("connect to the cluster");
        let db = OwnDatabase {
            url: with_database(&base, &name),
            admin,
            name,
        };
        db.run(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", db.name))
            .await;
        db.run(&format!("CREATE DATABASE {}", db.name)).await;
        let init = std::process::Command::new(bin())
            .args(["init", "--database-url", &db.url])
            .output()
            .expect("run init");
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        db
    }

    /// Run `sql` on the cluster, outside the database.
    pub(crate) async fn run(&self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(&self.admin)
            .await
            .expect("run on the cluster");
    }

    /// Lock the record of fitted programmes for as long as the transaction
    /// lives, and the URL of connections that soon give up waiting for it:
    /// a database that answers, at the right schema, but not on whether a
    /// programme fits.
    pub(crate) async fn with_fit_locked(
        &self,
    ) -> (sqlx::Transaction<'static, sqlx::Postgres>, String) {
        let pool = morpholog_postgres::PgPool::connect(&self.url)
            .await
            .expect("connect to the test's database");
        let mut holder = pool.begin().await.expect("begin");
        sqlx::raw_sql("LOCK TABLE morpholog.program_fit IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *holder)
            .await
            .expect("lock the fitted programmes");
        let separator = if self.url.contains('?') { '&' } else { '?' };
        let url = format!("{}{separator}options=-c%20lock_timeout%3D100ms", self.url);
        (holder, url)
    }

    pub(crate) async fn drop_it(self) {
        self.run(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ))
        .await;
    }
}

/// The connecting role's name, via a throwaway pool.
pub(crate) async fn session_user(database_url: &str) -> String {
    let pool = morpholog_postgres::PgPool::connect(database_url)
        .await
        .expect("connect");
    let (name,): (String,) = sqlx::query_as("SELECT session_user::text")
        .fetch_one(&pool)
        .await
        .expect("session_user");
    name
}

/// A released binary for this platform, downloaded once into the target
/// directory and checked on every run against `assets`, its published
/// digests: architecture, OS, target triple and the archive's sha256.
/// With no network and no copy yet, the test is skipped, except in CI,
/// where it must run.
pub(crate) fn release_binary(
    release: &str,
    assets: &[(&str, &str, &str, &str)],
) -> Option<PathBuf> {
    let (arch, os) = (std::env::consts::ARCH, std::env::consts::OS);
    let Some(&(_, _, target, digest)) = assets.iter().find(|a| a.0 == arch && a.1 == os) else {
        panic!("no {release} release asset for {arch} {os}");
    };
    let name = format!("morpholog-{release}-{target}");
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(&name);
    std::fs::create_dir_all(&dir).expect("release directory");
    // Tests run at once, so each works in a directory of its own and moves
    // the finished file into place.
    let own = tempfile::TempDir::new_in(&dir).expect("a directory of its own");
    let archive = dir.join(format!("{name}.tar.gz"));
    if !archive.exists() {
        let url = format!(
            "https://github.com/jordan-dimov/morpholog/releases/download/{release}/{name}.tar.gz"
        );
        let partial = own.path().join("download");
        let status = std::process::Command::new("curl")
            .args(["-fsSL", "--retry", "3"])
            .args(["--connect-timeout", "20", "--max-time", "60", "-o"])
            .arg(&partial)
            .arg(&url)
            .status()
            .expect("spawn curl");
        if !status.success() {
            assert!(std::env::var_os("CI").is_none(), "download {url}");
            eprintln!("skipped: could not download {url}");
            return None;
        }
        std::fs::rename(&partial, &archive).expect("keep the download");
    }
    use sha2::{Digest as _, Sha256};
    let actual: String = Sha256::digest(std::fs::read(&archive).expect("read the archive"))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        actual,
        digest,
        "{} is not the published asset",
        archive.display()
    );
    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(own.path())
        .status()
        .expect("spawn tar");
    assert!(status.success(), "unpack {}", archive.display());
    let binary = dir.join("morpholog");
    std::fs::rename(own.path().join(&name).join("morpholog"), &binary).expect("keep the binary");
    Some(binary)
}

/// The v0.0.24 release: the one that takes a database from before v0.0.17
/// forward, and the last that kept copies of derived claims.
pub(crate) fn v0_0_24() -> Option<PathBuf> {
    const ASSETS: &[(&str, &str, &str, &str)] = &[
        (
            "x86_64",
            "linux",
            "x86_64-unknown-linux-musl",
            "385bb37ff10550830d7d859478ccd762961848e0fbed2df401e234d1db947568",
        ),
        (
            "aarch64",
            "linux",
            "aarch64-unknown-linux-musl",
            "50bfd37e6ef51fcea37e04b7661529e4b0d0c7d893106037b821a8d354ee492a",
        ),
        (
            "aarch64",
            "macos",
            "aarch64-apple-darwin",
            "9aabfdde620accffc36ac4cfe492d18acfe87d8dc02c7406cce01560772d469c",
        ),
    ];
    release_binary("v0.0.24", ASSETS)
}

/// A resident process of one release on one file.
pub(crate) struct Session {
    child: Child,
    requests: Option<ChildStdin>,
    answers: BufReader<ChildStdout>,
}

#[expect(
    clippy::unwrap_used,
    reason = "a broken process fails the test that started it"
)]
impl Session {
    pub(crate) fn open(binary: &Path, url: &str, file: &Path) -> Self {
        let mut child = Command::new(binary)
            .arg("session")
            .arg(file)
            .env("DATABASE_URL", url)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn a session");
        let requests = child.stdin.take();
        let answers = BufReader::new(child.stdout.take().unwrap());
        let mut session = Self {
            child,
            requests,
            answers,
        };
        assert_eq!(session.answer()["status"], "ready");
        session
    }

    fn answer(&mut self) -> Value {
        let mut line = String::new();
        self.answers.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("no answer: {line:?}"))
    }

    pub(crate) fn act(&mut self, name: &str, args: Value) -> Value {
        let request = json!({
            "op": "propose", "transformation": name, "actor": "clerk", "args_named": args,
        });
        writeln!(self.requests.as_mut().unwrap(), "{request}").unwrap();
        self.answer()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.requests.take());
        let _ = self.child.wait();
    }
}
