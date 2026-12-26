//! End-to-end tests for `morpholog session`, the resident stdio process.
//! The conversation is pinned as a golden transcript
//! (`tests/golden/session/transcript.ndjson`): the ready line, then
//! alternating requests and responses, with the values that change per
//! run or per machine normalised. The generated Python client's tests read the same
//! transcript, so both sides answer to one conversation.
//!
//! Regenerate after a deliberate protocol change:
//! `UPDATE_GOLDENS=1 cargo test -p morpholog-cli --test session_e2e`

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;
use common::{OwnDatabase, database_url, reset_db};

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};

/// A programme of its own, so the transcript does not change when the
/// worked examples do.
const FIXTURE: &str = "\
program session_fixture

predicate Account(account: Subject, opened_on: Date)
    unique by (account)
predicate Balance(account: Subject, figure: Decimal)
predicate BookTotal(account: Subject, total: Decimal)

invariant balances_name_an_account:
    Balance(a, _) implies Account(a, _)

derived BookTotal(account):
    over Balance(account, _)
    value total = sum(f | Balance(account, f))

transformation open_account(account, opened_on):
    admit Account(account, opened_on)

transformation post_balance(account, figure):
    admit Balance(account, figure)

transformation restate(account, figure):
    bind Balance(account, prior)
    retract Balance(account, prior)
    admit Balance(account, figure)
";

/// The requests of the pinned conversation, in order: the exact bytes the
/// generated client must emit.
const REQUESTS: &[&str] = &[
    r#"{"actor":"teller","args_named":{"account":"acct_1","opened_on":"2026-01-15"},"op":"propose","transformation":"open_account"}"#,
    r#"{"actor":"teller","args_named":{"account":"acct_1","figure":"100"},"op":"propose","transformation":"post_balance"}"#,
    r#"{"actor":"teller","args_named":{"account":"ghost","figure":"5"},"explain_on_reject":true,"op":"propose","transformation":"post_balance"}"#,
    // A rehearsal between proposals: admissible, refused with its
    // witness, and a malformed one, none of them recorded.
    r#"{"actor":"teller","args_named":{"account":"acct_1","figure":"7"},"op":"explain","transformation":"post_balance"}"#,
    r#"{"actor":"teller","args_named":{"account":"ghost","figure":"5"},"op":"explain","transformation":"post_balance"}"#,
    r#"{"actor":"teller","args_named":{"account":"acct_1"},"op":"explain","transformation":"post_balance"}"#,
    r#"{"named":true,"op":"claims","predicates":["Account"]}"#,
    r#"{"named":true,"op":"claims","predicates":["Balance"],"where":{"figure":"100"}}"#,
    r#"{"name":"BookTotal","named":true,"op":"derived"}"#,
    r#"{"actor":"teller","args_named":{},"op":"propose","transformation":"no_such_act"}"#,
    r#"{"as_of":"not-a-coordinate","op":"claims"}"#,
    // Reads between two proposals: the resident loop's shape.
    r#"{"named":true,"op":"audit"}"#,
    r#"{"limit":1,"op":"audit"}"#,
    r#"{"limit":100,"op":"rejections"}"#,
    r#"{"op":"ping"}"#,
    r#"{"after":"00000000-0000-0000-0000-000000000000","op":"audit"}"#,
    r#"{"actor":"teller","args_named":{"account":"acct_2","opened_on":"2026-02-01"},"op":"propose","transformation":"open_account"}"#,
];

fn spawn_session(file: &std::path::Path) -> std::process::Child {
    Command::new(common::bin())
        .args(["session"])
        .arg(file)
        .args(["--database-url", &database_url()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn morpholog session")
}

/// The fields that change per run, per machine or per release, wherever
/// they sit: ids, instants, the login that proposed, and the version.
fn stable(key: &str) -> Option<serde_json::Value> {
    match key {
        "transition_id" | "rejection_id" | "asserted_in" => {
            Some(serde_json::json!("00000000-0000-0000-0000-000000000000"))
        }
        "committed_at" | "ordered_at" | "rejected_at" | "decided_at" => {
            Some(serde_json::json!("2000-01-01T00:00:00Z"))
        }
        "authenticated_by" => Some(serde_json::json!("login")),
        "authenticated_by_oid" => Some(serde_json::json!(0)),
        "morpholog_version" => Some(serde_json::json!("0.0.0")),
        _ => None,
    }
}

fn normalised(line: &str) -> String {
    fn walk(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(obj) => {
                for (key, v) in obj.iter_mut() {
                    match stable(key) {
                        Some(replacement) => *v = replacement,
                        None => walk(v),
                    }
                }
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(walk),
            _ => {}
        }
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(line) else {
        return line.to_string();
    };
    walk(&mut value);
    serde_json::to_string(&value).unwrap()
}

fn transcript_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/session")
}

#[tokio::test]
async fn the_pinned_transcript_is_the_conversation() {
    reset_db().await;
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();
    for request in REQUESTS {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin); // EOF: the clean shutdown.
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "session should exit 0 on EOF; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    let responses: Vec<&str> = stdout.lines().collect();
    // One ready line, then exactly one response per request, in order.
    assert_eq!(responses.len(), REQUESTS.len() + 1, "{stdout}");

    let mut conversation = String::new();
    conversation.push_str(&normalised(responses[0]));
    conversation.push('\n');
    for (request, response) in REQUESTS.iter().zip(&responses[1..]) {
        conversation.push_str(request);
        conversation.push('\n');
        conversation.push_str(&normalised(response));
        conversation.push('\n');
    }
    // Error prose may name the programme's temp path, which changes each
    // run.
    let conversation = conversation.replace(&fixture.path.display().to_string(), "<fixture>");

    let path = transcript_path().join("transcript.ndjson");
    if std::env::var_os("UPDATE_GOLDENS").is_some() {
        std::fs::create_dir_all(transcript_path()).unwrap();
        std::fs::write(&path, &conversation).unwrap();
        return;
    }
    let pinned = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing transcript golden ({e}); run with UPDATE_GOLDENS=1"));
    assert_eq!(
        pinned, conversation,
        "the session conversation drifted from the pinned transcript; if the \
         protocol change is deliberate, regenerate with UPDATE_GOLDENS=1 and \
         update the Python session tests to match"
    );
}

#[tokio::test]
async fn the_ready_line_arrives_before_any_request_and_matches_hash() {
    reset_db().await;
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let mut child = spawn_session(&fixture.path);
    // Read the ready line before writing anything: it must arrive
    // unprompted and flushed, or a lockstep client would deadlock.
    let stdout = child.stdout.take().unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        let _ = send.send(line);
    });
    let ready_line = recv
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the ready line must arrive unprompted");
    let ready: serde_json::Value = serde_json::from_str(&ready_line).unwrap();
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["protocol"], 1);
    assert_eq!(ready["program"], "session_fixture");

    // The staleness token is the same hash `morpholog hash` reports.
    let hash_out = Command::new(common::bin())
        .args(["hash"])
        .arg(&fixture.path)
        .output()
        .unwrap();
    let hash: serde_json::Value =
        serde_json::from_str(&String::from_utf8(hash_out.stdout).unwrap()).unwrap();
    assert_eq!(ready["model_hash"], hash["hash"]);

    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
async fn blank_lines_are_skipped_and_the_session_keeps_answering() {
    reset_db().await;
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();
    // Blank, malformed, then a valid request. The blank gets no receipt
    // but uses a line number; the malformed one gets an error receipt; the
    // session still answers afterwards.
    writeln!(stdin).unwrap();
    writeln!(stdin, "this is not json").unwrap();
    writeln!(stdin, r#"{{"op":"nonsense"}}"#).unwrap();
    writeln!(
        stdin,
        r#"{{"actor":"teller","args_named":{{"account":"a1","opened_on":"2026-01-15"}},"op":"propose","transformation":"open_account"}}"#
    )
    .unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 4, "{stdout}");
    assert_eq!(lines[0]["status"], "ready");
    assert_eq!(lines[1]["status"], "error");
    assert_eq!(lines[1]["code"], "invalid_request");
    assert_eq!(lines[1]["row"], 2, "the blank line consumed row 1");
    assert_eq!(lines[2]["status"], "error");
    assert_eq!(lines[2]["code"], "unknown_operation");
    assert_eq!(lines[3]["status"], "committed");
    assert_eq!(lines[3]["row"], 4);
}

#[tokio::test]
async fn requests_are_answered_lockstep_not_only_at_eof() {
    reset_db().await;
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let _ = send.send(line.unwrap());
        }
    });
    let timeout = std::time::Duration::from_secs(30);
    let ready = recv.recv_timeout(timeout).expect("ready line");
    assert!(ready.contains("\"ready\""));
    // Write one request with stdin still open: the response must arrive
    // anyway, or a lockstep client deadlocks.
    writeln!(
        stdin,
        r#"{{"actor":"teller","args_named":{{"account":"a1","opened_on":"2026-01-15"}},"op":"propose","transformation":"open_account"}}"#
    )
    .unwrap();
    let first = recv
        .recv_timeout(timeout)
        .expect("a response before EOF: every line is flushed");
    assert!(first.contains("\"committed\""), "{first}");
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
async fn operational_failure_aborts_with_a_nonzero_exit_not_a_receipt() {
    reset_db().await;
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let _ = send.send(line.unwrap());
        }
    });
    let timeout = std::time::Duration::from_secs(30);
    let _ready = recv.recv_timeout(timeout).expect("ready line");

    // Break the database mid-session, then restore it before any
    // assertion can fail, since the suite shares it.
    let pool = morpholog_postgres::PgPool::connect(&database_url())
        .await
        .expect("second connection");
    sqlx::query("ALTER TABLE morpholog.claims RENAME TO claims_hidden")
        .execute(&pool)
        .await
        .expect("hide the claims table");
    writeln!(stdin, r#"{{"op":"claims"}}"#).unwrap();
    let status = child.wait();
    let leftover: Vec<String> = recv.try_iter().collect();
    sqlx::query("ALTER TABLE morpholog.claims_hidden RENAME TO claims")
        .execute(&pool)
        .await
        .expect("restore the claims table");

    let status = status.expect("session exits");
    assert!(
        !status.success(),
        "an operational failure must abort with a non-zero exit"
    );
    assert!(
        leftover.is_empty(),
        "no receipt for an operational failure; got {leftover:?}"
    );
}

/// The fixture's `Account` with `opened_on` declared a Subject, though
/// the fixture stores a Date there, and a derived claim that carries it.
const SKEWED_FIXTURE: &str = "\
program session_fixture

predicate Account(account: Subject, opened_on: Subject)
predicate Opened(account: Subject, opened_on: Subject)

derived Opened(account, opened_on):
    over Account(account, opened_on)
";

/// The programme is held to the stored claims when the session starts, and
/// another programme can write after that. A session's named reads then
/// refuse a stored field of another kind than the programme declares, as
/// the one-shot reads do: the session aborts, and the client gets no rows
/// to decode.
#[tokio::test]
async fn a_named_read_of_a_field_of_another_kind_aborts_the_session() {
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let skewed = common::write_fixture("session_skewed", SKEWED_FIXTURE);
    for request in [
        r#"{"named":true,"op":"claims","predicates":["Account"]}"#,
        r#"{"name":"Opened","named":true,"op":"derived"}"#,
        r#"{"named":true,"op":"audit"}"#,
    ] {
        reset_db().await;
        let mut child = spawn_session(&skewed.path);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        stdout.read_line(&mut ready).unwrap();
        assert!(ready.contains("ready"), "{ready}");

        let mut writer = spawn_session(&fixture.path);
        writeln!(writer.stdin.take().unwrap(), "{}", REQUESTS[0]).unwrap();
        let opened = writer.wait_with_output().unwrap();
        assert!(
            String::from_utf8(opened.stdout)
                .unwrap()
                .contains("committed"),
            "the account opens"
        );

        writeln!(stdin, "{request}").unwrap();
        drop(stdin);
        let mut rest = String::new();
        stdout.read_to_string(&mut rest).unwrap();
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{request} must abort: {rest}");
        assert_eq!(rest, "", "the ready line only");
        assert!(
            stderr.contains("field `opened_on` of claim")
                && stderr.contains("holds Date")
                && stderr.contains("declares it Subject"),
            "{request} names the field and both kinds: {stderr}"
        );
    }
}

/// A programme whose actor policy allows one login only. The grant is a
/// claim compared with `session_user` as text, so naming some other login
/// makes this connection unauthorised, with no role switching.
const POLICY_FIXTURE: &str = "program policy_demo

predicate ActorAssertionRestricted(actor: Subject)
predicate ActorAssertionAuthority(actor: Subject, login_role: Subject)
predicate Noted(id: Subject)

transformation arm(person, login_role):
    admit ActorAssertionRestricted(person)
    admit ActorAssertionAuthority(person, login_role)

transformation note(id):
    admit Noted(id)
";

fn request(op: &str, transformation: &str, actor: &str, args: serde_json::Value) -> String {
    serde_json::json!({
        "op": op,
        "transformation": transformation,
        "actor": actor,
        "args_named": args,
    })
    .to_string()
}

#[tokio::test]
async fn an_unauthorised_actor_is_a_coded_receipt_and_the_session_stays_usable() {
    reset_db().await;
    let fixture = common::write_fixture("session_policy", POLICY_FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();

    // Arm `restricted_actor` for a login this connection is not.
    writeln!(
        stdin,
        "{}",
        request(
            "propose",
            "arm",
            "bootstrap",
            serde_json::json!({"person": "restricted_actor", "login_role": "somebody_else"}),
        )
    )
    .unwrap();
    // Refused: well-formed request, unauthorised assertion.
    writeln!(
        stdin,
        "{}",
        request(
            "propose",
            "note",
            "restricted_actor",
            serde_json::json!({"id": "n1"}),
        )
    )
    .unwrap();
    // The session stays healthy: the refusal is about authority, not the
    // conversation.
    writeln!(
        stdin,
        "{}",
        request(
            "propose",
            "note",
            "anyone_else",
            serde_json::json!({"id": "n2"})
        ),
    )
    .unwrap();
    drop(stdin);

    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "ready plus one response each: {stdout}");

    let armed: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(armed["status"], "committed", "{}", lines[1]);

    let refused: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(refused["status"], "error", "{}", lines[2]);
    assert_eq!(
        refused["code"], "actor_assertion_unauthorised",
        "the code is the stable surface a caller branches on: {}",
        lines[2]
    );

    let after: serde_json::Value = serde_json::from_str(lines[3]).unwrap();
    assert_eq!(
        after["status"], "committed",
        "the session must survive an unauthorised request: {}",
        lines[3]
    );
    assert!(output.status.success(), "session should exit 0 on EOF");
}

/// A session `where` resolves as the one-shot read does: without the named
/// read there is nothing to resolve field names against. The refusal is a
/// coded receipt, and the session carries on.
#[tokio::test]
async fn a_where_clause_without_the_named_read_is_a_coded_receipt() {
    reset_db().await;
    let fixture = common::write_fixture("session_where", FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"named":false,"op":"claims","predicates":["Balance"],"where":{{"figure":"100"}}}}"#
    )
    .unwrap();
    writeln!(
        stdin,
        r#"{{"named":true,"op":"claims","predicates":["Balance"],"where":{{"figure":"100"}}}}"#
    )
    .unwrap();
    drop(stdin);

    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "ready plus one response each: {stdout}");

    let refused: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(refused["status"], "error", "{}", lines[1]);
    assert_eq!(refused["code"], "invalid_arguments", "{}", lines[1]);
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("needs the named read"),
        "{}",
        lines[1]
    );
    let after: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
    assert!(after.is_array(), "the named read answers: {}", lines[2]);
    assert!(output.status.success(), "session should exit 0 on EOF");
}

/// The session's `transact`: one decision with this request's row, and the
/// session still in step after a refusal and after an empty batch.
#[tokio::test]
async fn transact_answers_with_the_one_decision_and_the_session_stays_in_step() {
    reset_db().await;
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();

    let act = |transformation: &str, args: serde_json::Value| serde_json::json!({"transformation": transformation, "actor": "teller", "args_named": args});
    // Refused at act 2: the balance names no account.
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"op": "transact", "acts": [
            act("open_account", serde_json::json!({"account": "acct_1", "opened_on": "2026-01-15"})),
            act("post_balance", serde_json::json!({"account": "ghost", "figure": "5"})),
        ]})
    )
    .unwrap();
    // Empty: one invalid request.
    writeln!(stdin, r#"{{"op":"transact","acts":[]}}"#).unwrap();
    // Committed: both acts, in order.
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"op": "transact", "acts": [
            act("open_account", serde_json::json!({"account": "acct_1", "opened_on": "2026-01-15"})),
            act("post_balance", serde_json::json!({"account": "acct_1", "figure": "100"})),
        ]})
    )
    .unwrap();
    writeln!(stdin, r#"{{"op":"claims","predicates":["Balance"]}}"#).unwrap();
    drop(stdin);

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 5, "ready plus four answers: {lines:?}");
    assert_eq!(lines[1]["status"], "rejected", "{}", lines[1]);
    assert_eq!(lines[1]["act"], 2);
    assert_eq!(lines[1]["row"], 1);
    assert_eq!(lines[2]["code"], "invalid_request", "{}", lines[2]);
    assert_eq!(lines[2]["row"], 2);
    assert_eq!(lines[3]["status"], "committed", "{}", lines[3]);
    assert_eq!(lines[3]["row"], 3);
    assert_eq!(lines[3]["acts"].as_array().unwrap().len(), 2);
    assert_eq!(
        lines[4].as_array().unwrap().len(),
        1,
        "the balance is on the record"
    );
}

/// A commit through the resident session names the programme the session
/// loaded: the hash on its ready line.
#[tokio::test]
async fn a_session_commit_names_the_programme_the_session_loaded() {
    reset_db().await;
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"actor":"teller","args_named":{{"account":"a1","opened_on":"2026-01-15"}},"op":"propose","transformation":"open_account"}}"#
    )
    .unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut lines = stdout.lines();
    let ready: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let receipt: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(receipt["status"], "committed", "{receipt}");

    let tail = Command::new(common::bin())
        .args(["inspect", "audit", "--database-url", &database_url()])
        .output()
        .unwrap();
    let row: serde_json::Value = serde_json::from_str(
        String::from_utf8(tail.stdout)
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(row["model_hash"], ready["model_hash"]);
}

/// `--expect-hash` names the programme a deployment authorised. A file
/// that hashes to anything else is refused before the session connects:
/// the database here does not exist, and the refusal names the hashes,
/// not the connection.
#[test]
fn a_session_refuses_to_start_under_another_hash() {
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let expected = format!("sha256:{}", "0".repeat(64));
    let output = Command::new(common::bin())
        .arg("session")
        .arg(&fixture.path)
        .args(["--expect-hash", &expected])
        .args([
            "--database-url",
            &common::with_database(&database_url(), "no_such_database_for_expect_hash"),
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success(), "a mismatched hash must refuse");
    assert!(
        output.stdout.is_empty(),
        "no ready line under a refused hash: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    let actual = hash_of(&fixture.path);
    assert!(
        stderr.contains(&expected),
        "names the expected hash: {stderr}"
    );
    assert!(
        stderr.contains(&actual),
        "names the programme's hash: {stderr}"
    );
    assert!(stderr.contains("nothing was started"), "{stderr}");
    assert!(
        !stderr.contains("failed to connect"),
        "refused before connecting: {stderr}"
    );
}

/// The hash `morpholog hash` reports is the one the session accepts and
/// prints on its ready line.
#[test]
fn a_session_starts_under_its_own_hash() {
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let expected = hash_of(&fixture.path);
    let mut child = Command::new(common::bin())
        .arg("session")
        .arg(&fixture.path)
        .args(["--expect-hash", &expected])
        .args(["--database-url", &database_url()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let ready: serde_json::Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["model_hash"], expected);
}

fn hash_of(file: &std::path::Path) -> String {
    let output = Command::new(common::bin())
        .arg("hash")
        .arg(file)
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    report["hash"].as_str().unwrap().to_string()
}

/// Lines from a running session, read on a thread so a test can wait
/// with a deadline.
fn lines_of(child: &mut std::process::Child) -> std::sync::mpsc::Receiver<String> {
    let stdout = child.stdout.take().unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let _ = send.send(line.unwrap());
        }
    });
    recv
}

fn answer(
    stdin: &mut std::process::ChildStdin,
    recv: &std::sync::mpsc::Receiver<String>,
    request: &serde_json::Value,
) -> serde_json::Value {
    writeln!(stdin, "{request}").unwrap();
    let line = recv
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap_or_else(|e| panic!("no answer to {request}: {e}"));
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
async fn an_audit_read_resumes_after_its_last_row_and_bad_arguments_are_receipts() {
    reset_db().await;
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();
    let recv = lines_of(&mut child);
    let ready: serde_json::Value = serde_json::from_str(
        &recv
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap(),
    )
    .unwrap();
    for account in ["a1", "a2", "a3"] {
        let receipt = answer(
            &mut stdin,
            &recv,
            &serde_json::json!({"op": "propose", "transformation": "open_account",
                "actor": "teller", "args_named": {"account": account, "opened_on": "2026-01-15"}}),
        );
        assert_eq!(receipt["status"], "committed", "{receipt}");
    }

    let first = answer(
        &mut stdin,
        &recv,
        &serde_json::json!({"op": "audit", "limit": 2}),
    );
    let first = first.as_array().unwrap();
    assert_eq!(first.len(), 2, "the limit caps the answer");
    let cursor = first[1]["transition_id"].as_str().unwrap();
    let rest = answer(
        &mut stdin,
        &recv,
        &serde_json::json!({"op": "audit", "after": cursor}),
    );
    let rest = rest.as_array().unwrap();
    assert_eq!(rest.len(), 1, "the next read resumes after the last row");
    assert_eq!(rest[0]["arguments"][0]["value"], "a3");
    let end = rest[0]["transition_id"].as_str().unwrap();
    let none = answer(
        &mut stdin,
        &recv,
        &serde_json::json!({"op": "audit", "after": end}),
    );
    assert_eq!(none, serde_json::json!([]));
    let mentioning = answer(
        &mut stdin,
        &recv,
        &serde_json::json!({"op": "audit", "mentions": "a2"}),
    );
    assert_eq!(mentioning.as_array().unwrap().len(), 1, "{mentioning}");

    // Each of these the caller can correct, so each is a coded receipt
    // and the session keeps answering.
    for bad in [
        serde_json::json!({"op": "audit", "after": "not-an-id"}),
        serde_json::json!({"op": "audit", "after": "00000000-0000-0000-0000-000000000000"}),
        serde_json::json!({"op": "audit", "mentions": ""}),
        serde_json::json!({"op": "audit", "limit": 0}),
        serde_json::json!({"op": "rejections", "mentions": ""}),
    ] {
        let receipt = answer(&mut stdin, &recv, &bad);
        assert_eq!(receipt["code"], "invalid_arguments", "{bad}: {receipt}");
    }
    for misspelt in [
        serde_json::json!({"op": "audit", "afer": "x"}),
        // The watermark needs no writer assertion any more.
        serde_json::json!({"op": "audit", "writer_roles": ["morpholog_writer"]}),
        serde_json::json!({"op": "ping", "deep": true}),
    ] {
        let receipt = answer(&mut stdin, &recv, &misspelt);
        assert_eq!(receipt["code"], "invalid_request", "{misspelt}: {receipt}");
    }
    let pong = answer(&mut stdin, &recv, &serde_json::json!({"op": "ping"}));
    assert_eq!(pong, ready, "a ping answers with the ready line");
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// A session on `url` that has answered one ping, with its ready line.
fn pinged_session(
    url: &str,
) -> (
    std::process::Child,
    std::process::ChildStdin,
    std::sync::mpsc::Receiver<String>,
) {
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let mut child = Command::new(common::bin())
        .arg("session")
        .arg(&fixture.path)
        .args(["--database-url", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let recv = lines_of(&mut child);
    let ready: serde_json::Value = serde_json::from_str(
        &recv
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap(),
    )
    .unwrap();
    let pong = answer(&mut stdin, &recv, &serde_json::json!({"op": "ping"}));
    assert_eq!(pong, ready, "a ping answers with the ready line");
    (child, stdin, recv)
}

/// Send `request`, then wait for the session to end without answering.
/// An answer or a hang is the error.
fn expecting_abort(
    mut child: std::process::Child,
    mut stdin: std::process::ChildStdin,
    recv: &std::sync::mpsc::Receiver<String>,
    request: &str,
) -> Result<(), String> {
    writeln!(stdin, "{request}").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    loop {
        if let Ok(line) = recv.try_recv() {
            child.kill().unwrap();
            return Err(format!(
                "the session answered a request it could not make: {line}"
            ));
        }
        if let Some(status) = child.try_wait().unwrap() {
            if status.success() {
                return Err("the session exited 0 on a failed request".to_string());
            }
            let leftover: Vec<String> = recv.try_iter().collect();
            return match leftover.is_empty() {
                true => Ok(()),
                false => Err(format!("no answer to the request; got {leftover:?}")),
            };
        }
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            return Err("the session hung on a failed request".to_string());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// A ping reaches the database, so a session whose database stops
/// accepting connections aborts on it rather than answering. Ending the
/// session's connection alone is not enough, because the pool reconnects;
/// the database is also closed to new ones.
#[tokio::test]
async fn a_ping_aborts_the_session_when_the_database_is_unreachable() {
    let db = OwnDatabase::new("ping_closed").await;
    let (child, stdin, recv) = pinged_session(&db.url);
    db.run(&format!(
        "ALTER DATABASE {} ALLOW_CONNECTIONS false",
        db.name
    ))
    .await;
    db.run(&format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{}'",
        db.name
    ))
    .await;
    let outcome = expecting_abort(child, stdin, &recv, r#"{"op":"ping"}"#);
    db.drop_it().await;
    outcome.unwrap_or_else(|e| panic!("{e}"));
}

/// A ping also checks the schema, so a database migrated past this binary
/// under a running session aborts it on the next ping.
#[tokio::test]
async fn a_ping_aborts_the_session_when_the_database_moved_past_its_binary() {
    let db = OwnDatabase::new("ping_ahead").await;
    let (child, stdin, recv) = pinged_session(&db.url);
    let pool = morpholog_postgres::PgPool::connect(&db.url).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO morpholog.schema_migrations (version, name) \
         VALUES (9999, 'from_a_later_binary')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let outcome = expecting_abort(child, stdin, &recv, r#"{"op":"ping"}"#);
    db.drop_it().await;
    outcome.unwrap_or_else(|e| panic!("{e}"));
}

/// Rows in each record that a proposal can write.
async fn record_counts(pool: &morpholog_postgres::PgPool) -> Vec<(&'static str, i64)> {
    let mut counts = Vec::new();
    for (table, count) in [
        ("claims", "SELECT count(*) FROM morpholog.claims"),
        ("audit", "SELECT count(*) FROM morpholog.audit"),
        ("rejections", "SELECT count(*) FROM morpholog.rejections"),
        ("outbox", "SELECT count(*) FROM morpholog.outbox"),
    ] {
        let n: i64 = sqlx::query_scalar(count).fetch_one(pool).await.unwrap();
        counts.push((table, n));
    }
    counts
}

/// The one-shot `explain --json` for the same act, as a value.
fn one_shot_explain(file: &std::path::Path, act: &serde_json::Value) -> serde_json::Value {
    let output = Command::new(common::bin())
        .arg("explain")
        .arg(file)
        .arg(act["transformation"].as_str().unwrap())
        .args(["--actor", act["actor"].as_str().unwrap()])
        .args(["--args-named", &act["args_named"].to_string()])
        .arg("--json")
        .args(["--database-url", &database_url()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "one-shot explain: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// `explain --acts --json` for the same acts, as a value.
fn one_shot_explain_acts(file: &std::path::Path, acts: &[serde_json::Value]) -> serde_json::Value {
    let ndjson: String = acts.iter().map(|act| format!("{act}\n")).collect();
    let mut child = Command::new(common::bin())
        .arg("explain")
        .arg(file)
        .args(["--acts", "-", "--json", "--database-url", &database_url()])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), ndjson.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "one-shot explain --acts: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Several acts explained through the session are the one-shot
/// `explain --acts`: each act against what the acts before it would
/// leave, one decision time, ending at the first refusal, nothing
/// recorded; an empty batch is an invalid request, as for `transact`.
#[tokio::test]
async fn explain_acts_records_nothing_and_answers_as_the_one_shot_command() {
    reset_db().await;
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();
    let recv = lines_of(&mut child);
    recv.recv_timeout(std::time::Duration::from_secs(30))
        .expect("ready line");
    let pool = morpholog_postgres::PgPool::connect(&database_url())
        .await
        .unwrap();
    let before = record_counts(&pool).await;
    let act = |transformation: &str, args: serde_json::Value| serde_json::json!({"transformation": transformation, "actor": "teller", "args_named": args});
    let open = act(
        "open_account",
        serde_json::json!({"account": "acct_1", "opened_on": "2026-01-15"}),
    );
    let post = |account: &str| {
        act(
            "post_balance",
            serde_json::json!({"account": account, "figure": "5"}),
        )
    };

    // The second act's balance names the account the first opens; the
    // third's names none, and the fourth is never reached.
    let batches = [
        (vec![open.clone(), post("acct_1")], 2),
        (vec![open.clone(), post("ghost"), post("acct_1")], 2),
    ];
    for (row, (acts, answered)) in batches.iter().enumerate() {
        let mut explained = answer(
            &mut stdin,
            &recv,
            &serde_json::json!({"op": "explain_acts", "acts": acts}),
        );
        assert_eq!(
            record_counts(&pool).await,
            before,
            "explain_acts recorded something"
        );
        assert_eq!(explained["row"], serde_json::json!(row + 1), "{explained}");
        explained.as_object_mut().unwrap().remove("row");
        let mut one_shot = one_shot_explain_acts(&fixture.path, acts);
        for answer in [&mut explained, &mut one_shot] {
            let acts = answer["acts"].as_array_mut().unwrap();
            assert_eq!(acts.len(), *answered, "{acts:?}");
            let times: std::collections::BTreeSet<String> = acts
                .iter_mut()
                .map(|a| {
                    let at = a["transition"]
                        .as_object_mut()
                        .unwrap()
                        .remove("decided_at");
                    at.unwrap().as_str().unwrap().to_string()
                })
                .collect();
            assert_eq!(times.len(), 1, "one decision time: {times:?}");
        }
        assert_eq!(
            explained, one_shot,
            "the session's answer is the one-shot command's"
        );
    }
    let empty = answer(
        &mut stdin,
        &recv,
        &serde_json::json!({"op": "explain_acts", "acts": []}),
    );
    assert_eq!(empty["code"], "invalid_request", "{empty}");
    let after = answer(
        &mut stdin,
        &recv,
        &serde_json::json!({"op": "propose", "transformation": "open_account", "actor": "teller", "args_named": {"account": "acct_1", "opened_on": "2026-01-15"}}),
    );
    assert_eq!(
        after["status"], "committed",
        "the session is in step: {after}"
    );
    assert_eq!(after["row"], 4, "{after}");
}

/// An explain is the one-shot command through the session: one read of
/// the state, the kernel in memory, nothing recorded whatever the verdict.
/// Its answer is the one-shot explanation plus the row; a kernel error is
/// a verdict inside it, as on the one-shot command, and the session keeps
/// answering.
#[tokio::test]
async fn an_explain_records_nothing_and_answers_as_the_one_shot_command() {
    reset_db().await;
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();
    let recv = lines_of(&mut child);
    recv.recv_timeout(std::time::Duration::from_secs(30))
        .expect("ready line");
    for (act, args) in [
        (
            "open_account",
            serde_json::json!({"account": "acct_1", "opened_on": "2026-01-15"}),
        ),
        (
            "post_balance",
            serde_json::json!({"account": "acct_1", "figure": "100"}),
        ),
        (
            "post_balance",
            serde_json::json!({"account": "acct_1", "figure": "50"}),
        ),
    ] {
        let receipt = answer(
            &mut stdin,
            &recv,
            &serde_json::json!({"op": "propose", "transformation": act, "actor": "teller", "args_named": args}),
        );
        assert_eq!(receipt["status"], "committed", "{receipt}");
    }
    let pool = morpholog_postgres::PgPool::connect(&database_url())
        .await
        .unwrap();
    let before = record_counts(&pool).await;

    // Admissible, refused by an invariant, and a kernel error: the bind
    // in `restate` meets two balances.
    let acts = [
        (
            serde_json::json!({"transformation": "post_balance", "actor": "teller", "args_named": {"account": "acct_1", "figure": "7"}}),
            serde_json::json!("admissible"),
        ),
        (
            serde_json::json!({"transformation": "post_balance", "actor": "teller", "args_named": {"account": "ghost", "figure": "5"}}),
            serde_json::json!({"rejected": {
                "kind": "invariant",
                "name": "balances_name_an_account",
                "rule": "Balance(a, _) implies Account(a, _)",
                "witness": [{"var": "a", "value": {"type": "subject", "value": "ghost"}}]
            }}),
        ),
        (
            serde_json::json!({"transformation": "restate", "actor": "teller", "args_named": {"account": "acct_1", "figure": "9"}}),
            serde_json::json!({"rejected": {
                "kind": "error",
                "message": "type mismatch: bind_one matched 2 candidates; expected exactly one: Balance(account, prior)"
            }}),
        ),
    ];
    for (row, (act, verdict)) in acts.iter().enumerate() {
        let mut request = act.clone();
        request["op"] = serde_json::json!("explain");
        let mut explained = answer(&mut stdin, &recv, &request);
        assert_eq!(
            record_counts(&pool).await,
            before,
            "an explain recorded something: {explained}"
        );
        assert_eq!(explained["verdict"], *verdict, "{explained}");
        assert_eq!(explained["row"], serde_json::json!(row + 4), "{explained}");
        explained.as_object_mut().unwrap().remove("row");
        // Each reads in its own transaction, so each names its own instant.
        let mut one_shot = one_shot_explain(&fixture.path, act);
        for answer in [&mut explained, &mut one_shot] {
            let at = answer["transition"]
                .as_object_mut()
                .unwrap()
                .remove("decided_at");
            assert!(at.is_some_and(|at| at.is_string()), "{answer}");
        }
        assert_eq!(
            explained, one_shot,
            "the session's explanation is the one-shot command's"
        );
    }

    // The session is in step: the next proposal commits with the next row.
    let after = answer(
        &mut stdin,
        &recv,
        &serde_json::json!({"op": "propose", "transformation": "open_account", "actor": "teller", "args_named": {"account": "acct_2", "opened_on": "2026-02-01"}}),
    );
    assert_eq!(after["status"], "committed", "{after}");
    assert_eq!(after["row"], serde_json::json!(7));
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// A programme whose actor policy the runtime would not recognise is
/// refused an explanation, as it is refused a proposal, and the session
/// goes on.
#[tokio::test]
async fn an_explain_of_a_programme_no_proposal_can_use_is_a_receipt() {
    reset_db().await;
    let fixture = common::write_fixture(
        "misshapen_policy",
        "program misshapen_policy\n\n\
         predicate ActorKind(who: Subject)\n\
         predicate Thing(id: Subject)\n\n\
         transformation add(id):\n    admit Thing(id)\n",
    );
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();
    let recv = lines_of(&mut child);
    recv.recv_timeout(std::time::Duration::from_secs(30))
        .expect("the ready line");
    for (row, op) in ["explain", "propose", "explain"].into_iter().enumerate() {
        let refused = answer(
            &mut stdin,
            &recv,
            &serde_json::json!({"op": op, "transformation": "add", "actor": "x", "args_named": {"id": "a"}}),
        );
        assert_eq!(refused["code"], "not_committed", "{op}: {refused}");
        assert_eq!(refused["row"], row + 1, "{refused}");
        assert!(
            refused["error"].as_str().unwrap().contains("ActorKind"),
            "{refused}"
        );
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// An explain reads the database, so a session whose database stops
/// accepting connections aborts on it: no explanation, no receipt.
#[tokio::test]
async fn an_explain_aborts_the_session_when_the_database_is_unreachable() {
    let db = OwnDatabase::new("explain_closed").await;
    let (child, stdin, recv) = pinged_session(&db.url);
    db.run(&format!(
        "ALTER DATABASE {} ALLOW_CONNECTIONS false",
        db.name
    ))
    .await;
    db.run(&format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{}'",
        db.name
    ))
    .await;
    let outcome = expecting_abort(
        child,
        stdin,
        &recv,
        r#"{"actor":"teller","args_named":{"account":"acct_1","figure":"7"},"op":"explain","transformation":"post_balance"}"#,
    );
    db.drop_it().await;
    outcome.unwrap_or_else(|e| panic!("{e}"));
}

const REFUSALS_FIXTURE: &str = "\
program refusals_fixture

predicate Balance(account: Subject, figure: Decimal)
predicate Seen(item: Subject)

transformation post_balance(account, figure):
    admit Balance(account, figure)

transformation see(items):
    for item in items:
        admit Seen(item)
";

/// An argument refusal names the one request key it can point at, as a
/// field read off the decoder's typed error. Nothing on the wire names
/// the programme's file or a command the caller cannot run.
#[tokio::test]
async fn an_argument_refusal_names_its_parameter_and_never_the_servers_file() {
    reset_db().await;
    let fixture = common::write_fixture("refusals_fixture", REFUSALS_FIXTURE);
    let mut child = spawn_session(&fixture.path);
    let mut stdin = child.stdin.take().unwrap();

    let post = |args: serde_json::Value| request("propose", "post_balance", "teller", args);
    let cases: Vec<(String, &str, Option<&str>)> = vec![
        // The codec refused one value.
        (
            post(serde_json::json!({"account": "a", "figure": "1e10"})),
            "invalid_arguments",
            Some("figure"),
        ),
        (
            post(serde_json::json!({"account": 7, "figure": "1"})),
            "invalid_arguments",
            Some("account"),
        ),
        (
            post(serde_json::json!({"account": "a", "figure": null})),
            "invalid_arguments",
            Some("figure"),
        ),
        // A collection element names its parameter, not a path.
        (
            request(
                "propose",
                "see",
                "teller",
                serde_json::json!({"items": ["a", 7]}),
            ),
            "invalid_arguments",
            Some("items"),
        ),
        (
            post(serde_json::json!({"account": "a"})),
            "invalid_arguments",
            Some("figure"),
        ),
        // One unknown key is named; two are not one answer.
        (
            post(serde_json::json!({"account": "a", "figure": "1", "figur": "1"})),
            "invalid_arguments",
            Some("figur"),
        ),
        (
            post(serde_json::json!({"account": "a", "figure": "1", "x": "1", "y": "1"})),
            "invalid_arguments",
            None,
        ),
        // The tagged body names no key.
        (
            serde_json::json!({"op": "propose", "transformation": "post_balance",
                "actor": "teller", "args": [{"type": "decimal", "value": "1e10"}]})
            .to_string(),
            "invalid_arguments",
            None,
        ),
        // The same refusal inside an atomic batch, and in a rehearsal.
        (
            serde_json::json!({"op": "transact", "acts": [
                {"transformation": "post_balance", "actor": "teller",
                 "args_named": {"account": "a", "figure": "1"}},
                {"transformation": "post_balance", "actor": "teller",
                 "args_named": {"account": "a", "figure": "1e10"}},
            ]})
            .to_string(),
            "invalid_arguments",
            Some("figure"),
        ),
        (
            request(
                "explain",
                "post_balance",
                "teller",
                serde_json::json!({"account": "a", "figure": "1e10"}),
            ),
            "invalid_arguments",
            Some("figure"),
        ),
        // Another code never carries the field.
        (
            request("propose", "no_such_act", "teller", serde_json::json!({})),
            "unknown_transformation",
            None,
        ),
    ];
    for (line, _, _) in &cases {
        writeln!(stdin, "{line}").unwrap();
    }
    drop(stdin);

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let answers: Vec<serde_json::Value> = stdout
        .lines()
        .skip(1)
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(answers.len(), cases.len(), "{stdout}");
    for (answer, (line, code, parameter)) in answers.iter().zip(&cases) {
        assert_eq!(answer["code"], *code, "{line} -> {answer}");
        assert_eq!(
            answer.get("parameter").and_then(|p| p.as_str()),
            *parameter,
            "{line} -> {answer}"
        );
    }
    let file = fixture.path.to_str().unwrap();
    assert!(
        !stdout.contains(file),
        "the file's path is on the wire: {stdout}"
    );
    assert!(!stdout.contains("morpholog schema"), "{stdout}");

    // Nothing a refused request named was recorded.
    let pool = morpholog_postgres::PgPool::connect(&database_url())
        .await
        .unwrap();
    let counts = record_counts(&pool).await;
    assert!(counts.iter().all(|(_, n)| *n == 0), "{counts:?}");
}

/// The ledger as it was declared up to v0.0.23, reduced to what closes a
/// period: its dates and periods were Subjects.
const LEDGER_OF_SUBJECTS: &str = "\
program double_entry_ledger

predicate JournalEntry(entry_id: Subject, posting_date: Subject, period: Subject)
predicate PeriodClosed(period: Subject)

transformation post(entry_id, posting_date, period):
    require period_is_open: not PeriodClosed(period)
    admit JournalEntry(entry_id, posting_date, period)

transformation close_period(period):
    admit PeriodClosed(period)
";

/// Commit one act through the one-shot command.
fn commit(url: &str, file: &std::path::Path, transformation: &str, args: &str) {
    let out = Command::new(common::bin())
        .arg("propose")
        .arg(file)
        .args([transformation, "--actor", "you", "--args-named", args])
        .args(["--database-url", url])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{transformation}: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Start a session on `url` and send it `request`. It must end without
/// printing a line; the answer is what it said on stderr.
fn refused_session(file: &std::path::Path, url: &str, request: &str) -> String {
    let mut child = Command::new(common::bin())
        .arg("session")
        .arg(file)
        .args(["--database-url", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // It may already have gone, so the write may fail.
    let _ = writeln!(child.stdin.take().unwrap(), "{request}");
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!out.status.success(), "the session started: {stdout}");
    assert_eq!(stdout, "", "no ready line and no answer");
    String::from_utf8(out.stderr).unwrap()
}

/// What the generated client's `open_session` says when the session does
/// not start. Backtraces are on, because one is longer than the stderr the
/// client keeps, and the reason must survive it.
fn client_refusal(file: &std::path::Path, url: &str) -> String {
    let package = tempfile::tempdir().unwrap();
    let generated = Command::new(common::bin())
        .args(["generate", "python-client"])
        .arg(file)
        .arg("--out")
        .arg(package.path())
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let probe = "
import sys
sys.path.insert(0, sys.argv[1])
import morpholog_client as mc
try:
    mc.open_session(sys.argv[2], sys.argv[3], binary=sys.argv[4], timeout=30)
except mc.MorphologError as e:
    print(type(e).__name__, e)
";
    let client = Command::new("python3")
        .args(["-I", "-c", probe])
        .arg(package.path())
        .arg(file)
        .arg(url)
        .arg(common::bin())
        .env("RUST_BACKTRACE", "1")
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&client.stdout),
        String::from_utf8_lossy(&client.stderr)
    )
}

/// The messages of the errors `check --json` reports against `url`.
fn check_errors(file: &std::path::Path, url: &str) -> Vec<String> {
    let out = Command::new(common::bin())
        .arg("check")
        .arg(file)
        .args(["--json", "--database-url", url])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["severity"] == "error")
        .map(|d| d["message"].as_str().unwrap().to_string())
        .collect()
}

/// Two figures of an account: one always in range, one that leaves the
/// decimal range past a balance of 1, and one over every account.
const RETURNING_FIXTURE: &str = "\
program session_returning
predicate Posted(posting: Subject, account: Subject, figure: Decimal)
predicate Total(account: Subject, total: Decimal)
predicate Scaled(account: Subject, scaled: Decimal)
predicate Share(account: Subject, everything: Decimal)
derived Total(account):
    over Posted(_, account, _)
    value total = sum(f | Posted(_, account, f))
derived Scaled(account):
    over Posted(_, account, _)
    value scaled = sum(f | Posted(_, account, f)) * 79228162514264337593543950335
derived Share(account):
    over Posted(_, account, _)
    value everything = sum(f | Posted(_, _, f))
transformation post(posting, account, figure):
    require positive: figure > 0
    admit Posted(posting, account, figure)
";

/// The generated client asks for derived rows with its act and gets them
/// with the commit. A figure that cannot be worked out is an error beside
/// the commit; what cannot be asked is refused with a code, and nothing is
/// recorded.
#[tokio::test]
async fn a_proposal_gets_the_rows_it_asked_for_with_its_commit() {
    let db = OwnDatabase::new("returning").await;
    let fixture = common::write_fixture("session_returning", RETURNING_FIXTURE);
    let package = tempfile::tempdir().unwrap();
    let generated = Command::new(common::bin())
        .args(["generate", "python-client"])
        .arg(&fixture.path)
        .arg("--out")
        .arg(package.path())
        .output()
        .unwrap();
    assert!(generated.status.success());
    let probe = r#"
import subprocess, sys
sys.path.insert(0, sys.argv[1])
import morpholog_client as mc
file, url, binary = sys.argv[2:]

def post(s, posting, figure, returning):
    args = {"posting": posting, "account": "a", "figure": figure}
    try:
        outcome = s.propose("post", "teller", args, returning=returning)
    except mc.MorphologRequestError as e:
        return e.code, str(e)
    if isinstance(outcome, mc.envelopes.Rejected):
        return outcome.rule
    if outcome.returned is None:
        return None
    return [e.kind if isinstance(e, mc.envelopes.ReturnedError) else [r.args for r in e.rows]
            for e in outcome.returned]

total, scaled = ("Total", {"account": "a"}), ("Scaled", {"account": "a"})
with mc.open_session(file, url, binary=binary, timeout=30) as s:
    code, message = post(s, "p0", "1", [total])
    print(code, "morpholog provision indexes" in message)
    subprocess.run([binary, "provision", "indexes", file, "--database-url", url],
                   check=True, capture_output=True)
    print(post(s, "p1", "1", [total, scaled]))
    print(post(s, "p2", "2", [scaled, total]))
    print(post(s, "p3", "0", [total]))
    print(post(s, "p4", "4", None), post(s, "p5", "5", []))
    print(post(s, "p6", "6", [("Total", {"account": "elsewhere"})]))
    for asked in [("Nothing", {"account": "a"}), ("Total", {"acount": "a"}),
                  ("Total", {}), ("Share", {"account": "a"})]:
        print(post(s, "p7", "7", [asked])[0])
"#;
    let client = Command::new("python3")
        .args(["-I", "-c", probe])
        .arg(package.path())
        .arg(&fixture.path)
        .arg(&db.url)
        .arg(common::bin())
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&client.stdout),
        "\
index_missing True
[[{'account': 'a', 'total': '1'}], [{'account': 'a', 'scaled': '79228162514264337593543950335'}]]
['arith_out_of_range', [{'account': 'a', 'total': '3'}]]
positive
None []
[[]]
invalid_arguments
invalid_arguments
invalid_arguments
invalid_arguments
",
        "{}",
        String::from_utf8_lossy(&client.stderr)
    );
    assert_eq!(audit_rows(&db.url).await, 5, "the five that committed");
    db.drop_it().await;
}

async fn audit_rows(url: &str) -> i64 {
    let pool = morpholog_postgres::PgPool::connect(url).await.unwrap();
    let (rows,): (i64,) = sqlx::query_as("SELECT count(*) FROM morpholog.audit")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    rows
}

/// The case that asked for the check at start. April is closed under the
/// ledger of v0.0.23, where a period was a Subject. Under today's ledger
/// the rule looks for a Date, so it would miss that close and let an April
/// entry in. The session refuses to start instead, in the words of
/// `check`, and so does the generated client's `open_session`.
#[tokio::test]
async fn a_session_refuses_a_ledger_that_would_miss_a_closed_period() {
    let db = OwnDatabase::new("closed_period").await;
    let old = common::write_fixture("ledger_of_subjects", LEDGER_OF_SUBJECTS);
    let new = common::repo_root().join("examples/03_double_entry_ledger/ledger.morph");
    commit(
        &db.url,
        &old,
        "post",
        r#"{"entry_id":"e1","posting_date":"2026-04-15","period":"p_2026_04"}"#,
    );
    commit(&db.url, &old, "close_period", r#"{"period":"p_2026_04"}"#);
    let before = audit_rows(&db.url).await;

    let post = r#"{"op":"propose","transformation":"post_simple_entry","actor":"you","args_named":{"entry_id":"e2","posting_date":"2026-04-20","debit_account":"cash","credit_account":"revenue","amount":"50"}}"#;
    let stderr = refused_session(&new, &db.url, post);
    let errors = check_errors(&new, &db.url);

    let client = client_refusal(&new, &db.url);
    let after = audit_rows(&db.url).await;
    db.drop_it().await;

    assert_eq!(errors.len(), 3, "{errors:?}");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("field `period` of predicate `PeriodClosed` is declared Date")),
        "{errors:?}"
    );
    for error in &errors {
        assert!(stderr.contains(error), "`{error}` is missing from {stderr}");
        assert!(client.contains(error), "`{error}` is missing from {client}");
    }
    assert!(stderr.contains("nothing was started"), "{stderr}");
    assert!(client.starts_with("MorphologError "), "{client}");
    assert!(!client.contains("backtrace"), "{client}");
    assert_eq!(after, before, "nothing was decided");
}

/// The session holds a programme to the rule `check` uses: another number
/// of fields and another unit are refused, and claims of a predicate the
/// programme does not declare are another programme's business.
#[tokio::test]
async fn a_session_is_held_to_what_check_reports() {
    let db = OwnDatabase::new("fit").await;
    let quotes = common::write_fixture(
        "quotes",
        "program quotes
predicate Quote(id: Subject, price: Decimal[USD])
transformation quote(id, price: Decimal[USD]):
    admit Quote(id, price)
",
    );
    commit(&db.url, &quotes, "quote", r#"{"id":"q1","price":"5"}"#);
    let ping = r#"{"op":"ping"}"#;
    for (name, declaration, says) in [
        (
            "arity",
            "Quote(id: Subject, price: Decimal[USD], day: Date)",
            "declares 3 fields",
        ),
        (
            "unit",
            "Quote(id: Subject, price: Decimal[EUR])",
            "Decimal[USD] there",
        ),
    ] {
        let file =
            common::write_fixture(name, &format!("program quotes\npredicate {declaration}\n"));
        let errors = check_errors(&file, &db.url);
        assert_eq!(errors.len(), 1, "{name}: {errors:?}");
        assert!(errors[0].contains(says), "{name}: {errors:?}");
        let stderr = refused_session(&file, &db.url, ping);
        assert!(stderr.contains(&errors[0]), "{name}: {stderr}");
    }

    for file in [&quotes, &common::write_fixture("session_fixture", FIXTURE)] {
        let mut child = Command::new(common::bin())
            .arg("session")
            .arg(&file.path)
            .args(["--database-url", &db.url])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert!(child.wait().unwrap().success());
        assert!(ready.contains(r#""status":"ready""#), "{ready}");
    }
    db.drop_it().await;
}

/// The refusal lists the first twenty misfits and counts the rest. The
/// client keeps only the last lines of stderr, and the list must fit.
#[tokio::test]
async fn a_refusal_to_start_lists_twenty_misfits_and_counts_the_rest() {
    let db = OwnDatabase::new("many_misfits").await;
    let fields = |kind: &str| {
        (1..=23)
            .map(|i| format!("f{i:02}: {kind}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let names = (1..=23)
        .map(|i| format!("f{i:02}"))
        .collect::<Vec<_>>()
        .join(", ");
    let wide = common::write_fixture(
        "wide",
        &format!(
            "program wide\npredicate Wide({})\ntransformation add({names}):\n    admit Wide({names})\n",
            fields("Subject")
        ),
    );
    let args: serde_json::Map<String, serde_json::Value> = (1..=23)
        .map(|i| (format!("f{i:02}"), serde_json::json!("s")))
        .collect();
    commit(
        &db.url,
        &wide,
        "add",
        &serde_json::Value::Object(args).to_string(),
    );
    let dated = common::write_fixture(
        "wide_dated",
        &format!("program wide\npredicate Wide({})\n", fields("Date")),
    );
    let stderr = refused_session(&dated, &db.url, r#"{"op":"ping"}"#);
    db.drop_it().await;
    assert_eq!(stderr.matches("is declared Date").count(), 20, "{stderr}");
    assert!(stderr.contains("field `f01`"), "{stderr}");
    assert!(stderr.contains("and 3 more"), "{stderr}");
}

/// When the question cannot be asked, nobody knows whether the programme
/// fits, so the session does not start, and it does not say that the
/// programme is at fault.
#[tokio::test]
async fn a_session_that_cannot_ask_whether_it_fits_does_not_start() {
    let db = OwnDatabase::new("fit_unknown").await;
    let fixture = common::write_fixture("session_fixture", FIXTURE);
    let (_holder, url) = db.with_fit_locked().await;
    let stderr = refused_session(&fixture, &url, r#"{"op":"ping"}"#);
    let client = client_refusal(&fixture, &url);
    db.drop_it().await;
    for said in [&stderr, &client] {
        assert!(
            said.contains("could not compare the programme with the stored claims"),
            "{said}"
        );
        assert!(said.contains("lock timeout"), "{said}");
        assert!(!said.contains("does not fit"), "{said}");
    }
}
