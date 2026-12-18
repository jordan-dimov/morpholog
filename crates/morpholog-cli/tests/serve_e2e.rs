//! End-to-end tests for `morpholog serve`, the resident runtime behind a
//! Unix socket.
//!
//! The attacker modelled here is a process on the same host that can
//! connect to the socket and send any bytes it likes, but holds no
//! database login and cannot change the service's arguments or files. It
//! may present under an unmapped uid, ask for operations it was not
//! granted, name a programme of its own, open many connections, and send
//! lines of any length. Every test runs as one OS user, so a second uid is
//! modelled by mapping only a uid that is not the test's own; the
//! several-users deployment is the auth proof recorded on #475.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;
use common::{OwnDatabase, database_url, reset_db};

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const FIXTURE: &str = "\
program serve_fixture

predicate Account(account: Subject, opened_on: Date)
    unique by (account)

transformation open_account(account, opened_on):
    admit Account(account, opened_on)
";

const OPEN: &str = r#"{"actor":"teller","args_named":{"account":"acct_1","opened_on":"2026-01-15"},"op":"propose","transformation":"open_account"}"#;

/// The uid this test runs as, read from a file it just created.
fn own_uid() -> u32 {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::metadata(file.path()).unwrap().uid()
}

fn model_hash(file: &Path) -> String {
    let out = Command::new(common::bin())
        .arg("hash")
        .arg(file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    value["hash"].as_str().unwrap().to_string()
}

/// A directory for the socket that only this user can change, as the
/// service requires: `tempfile` alone follows the umask, which may leave
/// it group-writable.
fn socket_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

/// A running service, killed when dropped.
struct Served {
    child: Child,
    socket: PathBuf,
    _dir: tempfile::TempDir,
    fixture: common::Fixture,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Served {
    fn connect(&self) -> (BufReader<UnixStream>, UnixStream) {
        let stream = UnixStream::connect(&self.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        (BufReader::new(stream.try_clone().unwrap()), stream)
    }

    /// Connect and read the ready line.
    fn open(&self) -> (BufReader<UnixStream>, UnixStream) {
        let (mut read, write) = self.connect();
        let ready = read_json(&mut read).expect("a ready line");
        assert_eq!(ready["status"], "ready", "{ready}");
        (read, write)
    }

    /// SIGTERM, then the exit status, the service's stderr, and whether
    /// the socket outlived it (read before the temp directory goes).
    fn stop(mut self) -> (std::process::ExitStatus, String, bool) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let status = self.child.wait().unwrap();
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        (status, stderr, self.socket.exists())
    }
}

fn command(fixture: &Path, hash: &str, socket: &Path, extra: &[String], url: &str) -> Command {
    let mut command = Command::new(common::bin());
    command
        .arg("serve")
        .arg(fixture)
        .args(["--expect-hash", hash])
        .arg("--socket")
        .arg(socket)
        .args(extra)
        .args(["--database-url", url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

/// Start the service and wait for its socket to exist. The service opens
/// the socket to others, and listens for SIGTERM, a moment later: a test of
/// either waits for an answer first, with [`Served::open`].
fn serve(extra: &[String]) -> Served {
    serve_on(extra, &raw_url(), None)
}

/// [`serve`] on another database, with the password its logins share.
fn serve_on(extra: &[String], url: &str, password: Option<&str>) -> Served {
    let fixture = common::write_fixture("serve_fixture", FIXTURE);
    let hash = model_hash(&fixture);
    let dir = socket_dir();
    let socket = dir.path().join("serve.sock");
    let mut command = command(&fixture, &hash, &socket, extra, url);
    if let Some(password) = password {
        command.env("PGPASSWORD", password);
    }
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !socket.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            let mut stderr = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            panic!("serve exited with {status} before listening: {stderr}");
        }
        assert!(Instant::now() < deadline, "serve did not listen in time");
        std::thread::sleep(Duration::from_millis(20));
    }
    Served {
        child,
        socket,
        _dir: dir,
        fixture,
    }
}

/// Run the service expecting it to refuse to start: it must exit non-zero
/// within the deadline. One still running then has started, so it is
/// killed and the test fails, rather than waiting on it forever.
fn refused_start(fixture: &Path, hash: &str, socket: &Path, extra: &[String], url: &str) -> String {
    let mut child = command(fixture, hash, socket, extra, url).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("serve started when it should not have");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success(), "serve exited zero instead of refusing");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    stderr
}

/// `DATABASE_URL` as given: with no user in it, serve sets each
/// presenter's login itself.
fn raw_url() -> String {
    std::env::var("DATABASE_URL").expect("DATABASE_URL must be set")
}

async fn login() -> String {
    common::session_user(&database_url()).await
}

fn presenter(uid: u32, login: &str) -> Vec<String> {
    vec!["--presenter".into(), format!("{uid}={login}")]
}

fn read_json(read: &mut impl BufRead) -> Option<serde_json::Value> {
    let mut line = String::new();
    if read.read_line(&mut line).unwrap() == 0 {
        return None;
    }
    Some(serde_json::from_str(&line).unwrap())
}

fn ask(conn: &mut (BufReader<UnixStream>, UnixStream), request: &str) -> serde_json::Value {
    writeln!(conn.1, "{request}").unwrap();
    read_json(&mut conn.0).expect("a response line")
}

/// True when the service closed the connection without writing a line. A
/// close with unread input can reach this side as a reset.
fn closed_unanswered(read: &mut BufReader<UnixStream>) -> bool {
    let mut line = String::new();
    match read.read_line(&mut line) {
        Ok(n) => n == 0,
        Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
    }
}

fn without_transition_id(mut value: serde_json::Value) -> serde_json::Value {
    if let Some(id) = value.get_mut("transition_id") {
        *id = serde_json::json!("<id>");
    }
    value
}

#[tokio::test]
async fn a_presenter_proposes_and_the_audit_names_its_login() {
    let login = login().await;

    reset_db().await;
    let fixture = common::write_fixture("serve_fixture", FIXTURE);
    let mut session = Command::new(common::bin())
        .arg("session")
        .arg(&fixture.path)
        .args(["--database-url", &database_url()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(session.stdout.take().unwrap());
    let session_ready = read_json(&mut out).unwrap();
    writeln!(session.stdin.as_mut().unwrap(), "{OPEN}").unwrap();
    let session_receipt = read_json(&mut out).unwrap();
    drop(session.stdin.take());
    session.wait().unwrap();

    reset_db().await;
    let served = serve(&presenter(own_uid(), &login));
    let (mut read, write) = served.connect();
    let ready = read_json(&mut read).unwrap();
    assert_eq!(
        ready, session_ready,
        "the same programme, the same ready line"
    );
    let mut conn = (read, write);
    let receipt = ask(&mut conn, OPEN);
    assert_eq!(receipt["status"], "committed", "{receipt}");
    assert_eq!(
        without_transition_id(receipt),
        without_transition_id(session_receipt),
        "serve answers a proposal exactly as session does"
    );

    let pool = morpholog_postgres::PgPool::connect(&database_url())
        .await
        .unwrap();
    let (by,): (String,) =
        sqlx::query_as("SELECT attestation->>'authenticated_by' FROM morpholog.audit")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(by, login, "the audit row names the presenter's login");
}

#[tokio::test]
async fn an_unmapped_uid_is_closed_unanswered() {
    let login = login().await;
    let served = serve(&presenter(own_uid().wrapping_add(1), &login));
    let (mut read, _write) = served.connect();
    assert!(
        closed_unanswered(&mut read),
        "no ready line for an unmapped uid"
    );
    let (_, stderr, _) = served.stop();
    assert!(stderr.contains("not a presenter"), "{stderr}");
}

#[tokio::test]
async fn reads_and_explanations_need_a_grant() {
    let login = login().await;
    let uid = own_uid();
    let served = serve(&presenter(uid, &login));
    let mut conn = served.open();
    for op in [
        "explain",
        "explain_acts",
        "claims",
        "derived",
        "audit",
        "rejections",
    ] {
        let answer = ask(&mut conn, &format!(r#"{{"op":"{op}"}}"#));
        assert_eq!(answer["code"], "unknown_operation", "{op}: {answer}");
        assert!(
            answer["error"].as_str().unwrap().contains("not granted"),
            "{answer}"
        );
    }
    let with_explanation = OPEN.replace(r#""op""#, r#""explain_on_reject":true,"op""#);
    let answer = ask(&mut conn, &with_explanation);
    assert_eq!(answer["code"], "invalid_request", "{answer}");
    assert_eq!(ask(&mut conn, r#"{"op":"ping"}"#)["status"], "ready");
    drop(conn);
    drop(served);

    let mut extra = presenter(uid, &login);
    extra.extend(["--grant".into(), format!("{uid}=claims,explain")]);
    let served = serve(&extra);
    let mut conn = served.open();
    assert!(ask(&mut conn, r#"{"op":"claims"}"#).is_array());
    let explanation = ask(
        &mut conn,
        &OPEN.replace(r#""op":"propose""#, r#""op":"explain""#),
    );
    assert!(explanation.get("code").is_none(), "{explanation}");
    let act = OPEN.replace(r#","op":"propose""#, "");
    let explained = ask(
        &mut conn,
        &format!(r#"{{"op":"explain_acts","acts":[{act}]}}"#),
    );
    assert!(explained["acts"].is_array(), "{explained}");
    let answer = ask(&mut conn, r#"{"op":"audit"}"#);
    assert_eq!(answer["code"], "unknown_operation", "audit was not granted");
}

#[tokio::test]
async fn a_request_cannot_choose_the_programme() {
    let login = login().await;
    let served = serve(&presenter(own_uid(), &login));
    let mut conn = served.open();
    for field in [
        r#""program":"/tmp/weaker.morph""#,
        r#""model_hash":"sha256:00""#,
    ] {
        let request = OPEN.replace(r#""op""#, &format!(r#"{field},"op""#));
        let answer = ask(&mut conn, &request);
        assert_eq!(answer["code"], "invalid_request", "{field}: {answer}");
    }
}

#[tokio::test]
async fn a_wrong_hash_refuses_before_the_socket_exists() {
    let login = login().await;
    let fixture = common::write_fixture("serve_fixture", FIXTURE);
    let dir = socket_dir();
    let socket = dir.path().join("serve.sock");
    let stderr = refused_start(
        &fixture,
        "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        &socket,
        &presenter(own_uid(), &login),
        &raw_url(),
    );
    assert!(stderr.contains("hashes to"), "{stderr}");
    assert!(!socket.exists(), "nothing listened");
}

#[tokio::test]
async fn an_existing_socket_path_refuses_to_start() {
    let login = login().await;
    let fixture = common::write_fixture("serve_fixture", FIXTURE);
    let hash = model_hash(&fixture);
    let dir = socket_dir();
    let socket = dir.path().join("serve.sock");
    std::fs::write(&socket, "").unwrap();
    let stderr = refused_start(
        &fixture,
        &hash,
        &socket,
        &presenter(own_uid(), &login),
        &raw_url(),
    );
    assert!(stderr.contains("binding"), "{stderr}");
}

#[tokio::test]
async fn a_login_the_connection_did_not_get_refuses_to_start() {
    let fixture = common::write_fixture("serve_fixture", FIXTURE);
    let hash = model_hash(&fixture);
    let dir = socket_dir();
    let socket = dir.path().join("serve.sock");
    // The URL names the test's own login, so the connection logs in as
    // that and not as the mapped one.
    let stderr = refused_start(
        &fixture,
        &hash,
        &socket,
        &presenter(own_uid(), "someone_else"),
        &database_url(),
    );
    assert!(stderr.contains("logged in as"), "{stderr}");
    assert!(!socket.exists(), "nothing listened");
}

#[tokio::test]
async fn a_uid_or_a_login_mapped_twice_refuses_to_start() {
    let login = login().await;
    let fixture = common::write_fixture("serve_fixture", FIXTURE);
    let hash = model_hash(&fixture);
    let dir = socket_dir();
    let socket = dir.path().join("serve.sock");
    let uid = own_uid();

    let mut twice = presenter(uid, &login);
    twice.extend(presenter(uid, "another_login"));
    let stderr = refused_start(&fixture, &hash, &socket, &twice, &raw_url());
    assert!(stderr.contains("mapped twice"), "{stderr}");

    let mut shared = presenter(uid, &login);
    shared.extend(presenter(uid.wrapping_add(1), &login));
    let stderr = refused_start(&fixture, &hash, &socket, &shared, &raw_url());
    assert!(stderr.contains("two uids"), "{stderr}");
}

#[tokio::test]
async fn a_presenter_holds_a_bounded_number_of_connections() {
    let login = login().await;
    let served = serve(&presenter(own_uid(), &login));
    let held: Vec<_> = (0..4).map(|_| served.open()).collect();
    let (mut read, _write) = served.connect();
    assert!(closed_unanswered(&mut read), "a fifth connection is closed");
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (mut read, _write) = served.connect();
        if read_json(&mut read).is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "closed connections free their slots"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test]
async fn an_overlong_line_closes_only_its_connection() {
    let login = login().await;
    let served = serve(&presenter(own_uid(), &login));
    let (mut read, mut write) = served.open();
    let _ = write.write_all(&vec![b'a'; 1024 * 1024 + 1]);
    assert!(
        closed_unanswered(&mut read),
        "the long line closed its connection"
    );
    let mut conn = served.open();
    assert_eq!(ask(&mut conn, r#"{"op":"ping"}"#)["status"], "ready");
}

#[tokio::test]
async fn sigterm_removes_the_socket() {
    let login = login().await;
    let served = serve(&presenter(own_uid(), &login));
    let _answered = served.open();
    let (status, _, socket_left) = served.stop();
    assert!(status.success(), "{status}");
    assert!(!socket_left, "the socket outlived the service");
}

#[tokio::test]
async fn the_socket_is_open_to_every_user_and_the_map_decides() {
    let login = login().await;
    let served = serve(&presenter(own_uid(), &login));
    let _answered = served.open();
    let mode = std::fs::metadata(&served.socket).unwrap().mode() & 0o777;
    assert_eq!(
        mode, 0o666,
        "another user can reach the socket only if it may write it"
    );
}

#[tokio::test]
async fn a_directory_others_could_change_refuses_to_start() {
    let login = login().await;
    let fixture = common::write_fixture("serve_fixture", FIXTURE);
    let hash = model_hash(&fixture);
    let dir = socket_dir();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let socket = dir.path().join("serve.sock");
    let stderr = refused_start(
        &fixture,
        &hash,
        &socket,
        &presenter(own_uid(), &login),
        &raw_url(),
    );
    assert!(stderr.contains("could replace the socket"), "{stderr}");
    assert!(!socket.exists(), "the refused socket was removed");
}

#[tokio::test]
async fn a_caller_that_keeps_connecting_cannot_flood_the_log() {
    let login = login().await;
    let served = serve(&presenter(own_uid().wrapping_add(1), &login));
    for _ in 0..50 {
        let (mut read, _write) = served.connect();
        assert!(closed_unanswered(&mut read));
    }
    let (_, stderr, _) = served.stop();
    let lines = stderr.matches("not a presenter").count();
    assert_eq!(lines, 1, "one line for fifty refusals: {stderr}");
}

/// The generated package's `connect_service` against a real service: it
/// pins the stamps the package was generated with, proposes, and closing
/// its connection ends that conversation only, so the next one connects.
#[tokio::test]
async fn the_generated_client_proposes_over_the_socket() {
    let login = login().await;
    reset_db().await;
    let served = serve(&presenter(own_uid(), &login));
    let package = tempfile::tempdir().unwrap();
    let generated = Command::new(common::bin())
        .args(["generate", "python-client"])
        .arg(&served.fixture.path)
        .arg("--out")
        .arg(package.path())
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let probe = r#"
import sys
sys.path.insert(0, sys.argv[1])
import morpholog_client as mc
with mc.connect_service(sys.argv[2], timeout=10) as s:
    receipt = s.propose("open_account", "teller", {"account": "acct_1", "opened_on": "2026-01-15"})
    print(type(receipt).__name__)
with mc.connect_service(sys.argv[2], timeout=10) as s:
    print(s.ping() == s.ready)
"#;
    let out = Command::new("python3")
        .args(["-I", "-c", probe])
        .arg(package.path())
        .arg(&served.socket)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Committed\nTrue\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A caller that sends a proposal and hangs up at once. The service still
/// decides the proposal: it commits exactly once, not half and not twice,
/// which is why the caller may only call it unknown. The service goes on
/// serving its other callers. When exactly the hang-up lands against the
/// commit is not controlled here; the client's side of that is pinned
/// against a stand-in service in the client's own tests.
#[tokio::test]
async fn a_caller_that_hangs_up_mid_proposal_leaves_one_decision() {
    let login = login().await;
    reset_db().await;
    let uid = own_uid();
    let mut args = presenter(uid, &login);
    args.extend(["--grant".into(), format!("{uid}=claims")]);
    let served = serve(&args);
    {
        let (_read, mut write) = served.open();
        writeln!(write, "{OPEN}").unwrap();
    }
    let mut conn = served.open();
    let read = r#"{"op":"claims","predicates":["Account"]}"#;
    let deadline = Instant::now() + Duration::from_secs(10);
    let rows = loop {
        let rows = ask(&mut conn, read);
        let rows = rows.as_array().expect("claim rows").clone();
        if !rows.is_empty() || Instant::now() >= deadline {
            break rows;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        rows.len(),
        1,
        "the abandoned proposal committed once: {rows:?}"
    );
    let pong = ask(&mut conn, r#"{"op":"ping"}"#);
    assert_eq!(pong["status"], "ready", "the service still serves: {pong}");
}

/// Over the socket an argument refusal names its parameter, and no answer
/// names the service's file or a command the peer cannot run.
#[tokio::test]
async fn an_argument_refusal_names_its_parameter_and_not_the_services_file() {
    let login = login().await;
    reset_db().await;
    let served = serve(&presenter(own_uid(), &login));
    let mut conn = served.open();
    let refused = ask(&mut conn, &OPEN.replace("2026-01-15", "15 January"));
    assert_eq!(refused["code"], "invalid_arguments", "{refused}");
    assert_eq!(refused["parameter"], "opened_on", "{refused}");
    let unknown = ask(&mut conn, &OPEN.replace("open_account", "no_such_act"));
    assert_eq!(unknown["code"], "unknown_transformation", "{unknown}");
    assert!(unknown.get("parameter").is_none(), "{unknown}");
    let file = served.fixture.to_str().unwrap().to_string();
    for answer in [&refused, &unknown] {
        let text = answer.to_string();
        assert!(
            !text.contains(&file),
            "the file's path is on the wire: {text}"
        );
        assert!(!text.contains("morpholog schema"), "{text}");
    }
}

/// The fixture with `opened_on` a Subject, so it does not fit an account
/// the fixture opened.
const MISFITTING: &str = "\
program serve_fixture

predicate Account(account: Subject, opened_on: Subject)

transformation open_account(account, opened_on):
    admit Account(account, opened_on)
";

/// A service refuses a programme that does not fit the stored claims, and
/// one it cannot hold to them because the claims cannot be read. Neither
/// leaves a socket, and only the first blames the programme.
#[tokio::test]
async fn a_service_starts_only_on_claims_its_programme_fits() {
    let login = login().await;
    let db = OwnDatabase::new("serve_fit").await;
    let fits = common::write_fixture("serve_fixture", FIXTURE);
    let misfits = common::write_fixture("misfitting", MISFITTING);
    let opened = Command::new(common::bin())
        .arg("propose")
        .arg(&fits.path)
        .args(["open_account", "--actor", "teller", "--args-named"])
        .arg(r#"{"account":"acct_1","opened_on":"2026-01-15"}"#)
        .args(["--database-url", &db.url])
        .output()
        .unwrap();
    assert!(opened.status.success());

    let dir = socket_dir();
    let socket = dir.path().join("serve.sock");
    let who = presenter(own_uid(), &login);
    let stderr = refused_start(&misfits, &model_hash(&misfits), &socket, &who, &db.url);
    assert!(
        stderr.contains("field `opened_on` of predicate `Account` is declared Subject"),
        "{stderr}"
    );
    assert!(!socket.exists(), "nothing listened");

    let (_holder, locked) = db.with_claims_locked().await;
    let stderr = refused_start(&fits, &model_hash(&fits), &socket, &who, &locked);
    assert!(
        stderr.contains("could not read the stored claims"),
        "{stderr}"
    );
    assert!(!stderr.contains("does not fit"), "{stderr}");
    assert!(!socket.exists(), "nothing listened");
    db.drop_it().await;
}

async fn claims_scans(pool: &morpholog_postgres::PgPool) -> i64 {
    let (scans,): (i64,) = sqlx::query_as(
        "SELECT seq_scan + coalesce(idx_scan, 0) FROM pg_stat_user_tables \
         WHERE relid = 'morpholog.claims'::regclass",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    scans
}

/// The check at start scans the claims table, so a service makes it once
/// and not for every presenter. PostgreSQL counts the scans.
#[tokio::test]
async fn a_service_checks_the_claims_once_for_all_its_presenters() {
    const PASSWORD: &str = "postgres";
    let db = OwnDatabase::new("serve_scans").await;
    let pool = morpholog_postgres::PgPool::connect(&db.url).await.unwrap();
    let mut presenters = Vec::new();
    let mut logins = Vec::new();
    for i in 0..3 {
        let name = format!("{}_p{i}", db.name);
        db.run(&format!(
            "DROP ROLE IF EXISTS {name}; CREATE ROLE {name} LOGIN PASSWORD '{PASSWORD}'"
        ))
        .await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "GRANT USAGE ON SCHEMA morpholog TO {name}; \
             GRANT SELECT ON ALL TABLES IN SCHEMA morpholog TO {name}"
        )))
        .execute(&pool)
        .await
        .unwrap();
        presenters.extend(presenter(own_uid() + i, &name));
        logins.push(name);
    }

    // Each presenter brings its own login, so the URL names none, and it
    // reaches the cluster over TCP: a socket would want an OS user each.
    let raw = raw_url();
    let host = match raw.split_once('@') {
        Some((_, rest)) => rest.split('/').next().unwrap().to_string(),
        None => {
            let (port,): (String,) = sqlx::query_as("SHOW port").fetch_one(&pool).await.unwrap();
            format!("localhost:{port}")
        }
    };
    let url = format!("postgres://{host}/{}", db.name);
    let before = claims_scans(&pool).await;
    let served = serve_on(&presenters, &url, Some(PASSWORD));
    let (connection, _) = served.connect();
    drop(connection);
    served.stop();

    // A backend adds its counts as it ends, so wait for all three to go.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (open,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = $1 AND usename = ANY($2)",
        )
        .bind(&db.name)
        .bind(&logins)
        .fetch_one(&pool)
        .await
        .unwrap();
        if open == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "the service left connections");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let scans = claims_scans(&pool).await - before;
    pool.close().await;
    let name = db.name.clone();
    let admin = morpholog_postgres::PgPool::connect(&database_url())
        .await
        .unwrap();
    db.drop_it().await;
    for i in 0..3 {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP ROLE {name}_p{i}")))
            .execute(&admin)
            .await
            .unwrap();
    }
    assert_eq!(scans, 1, "one scan for three presenters");
}
