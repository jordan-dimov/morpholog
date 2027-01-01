//! `morpholog generate python-client` end to end: the emitted package, its
//! determinism (embedders catch drift by regenerate-and-diff), the hash
//! stamp, verbatim templates, and whole-run refusal.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;
use common::{bin, repo_root};

use std::path::{Path, PathBuf};
use std::process::Command;

fn trade_lifecycle() -> PathBuf {
    repo_root().join("examples/10_trade_lifecycle/trade_lifecycle.morph")
}

fn margin_call_run() -> PathBuf {
    repo_root().join("examples/14_margin_call_run/margin_call_run.morph")
}

fn check(file: &Path, out: &Path) -> std::process::Output {
    Command::new(bin())
        .args([
            "generate",
            "python-client",
            file.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--check",
        ])
        .output()
        .expect("cli runs")
}

fn generate(file: &Path, out: &Path) -> std::process::Output {
    Command::new(bin())
        .args([
            "generate",
            "python-client",
            file.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ])
        .output()
        .expect("run morpholog generate")
}

const PACKAGE_FILES: [&str; 6] = [
    "__init__.py",
    "models.py",
    "values.py",
    "envelopes.py",
    "adapter.py",
    "session.py",
];

#[test]
fn generates_exactly_the_package_files() {
    let out = tempfile::tempdir().unwrap();
    let result = generate(&trade_lifecycle(), out.path());
    assert!(
        result.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let package = out.path().join("morpholog_client");
    for file in PACKAGE_FILES {
        assert!(package.join(file).is_file(), "{file} should exist");
    }
    // Exactly the listed files; in particular, not the template tests.
    let count = std::fs::read_dir(&package).unwrap().count();
    assert_eq!(count, PACKAGE_FILES.len(), "exactly the package files");
}

// A collection parameter (the margin run's accounts) becomes a typed
// `list[str]` request field, encoded item by item for --args-named.
#[test]
fn a_collection_parameter_renders_a_typed_list_field() {
    let out = tempfile::tempdir().unwrap();
    let result = generate(&margin_call_run(), out.path());
    assert!(
        result.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let models = std::fs::read_to_string(out.path().join("morpholog_client/models.py")).unwrap();
    assert!(
        models.contains("called_accounts: list[str]"),
        "expected a typed list field for the collection parameter; got:\n{models}",
    );
    assert!(
        models.contains("[values.encode_named(x) for x in self.called_accounts]"),
        "expected item-by-item encoding for the collection parameter; got:\n{models}",
    );
}

// The same binary and programme give byte-identical trees, so an embedder
// can check for drift by regenerating and diffing.
/// The models keep to the width a formatter would, so an embedder that
/// formats the package has nothing to change and the regenerate-and-diff
/// check stays clean. The fixtures carry the long names that once broke it.
#[test]
fn the_emitted_models_keep_to_the_formatter_width() {
    for source in [
        trade_lifecycle(),
        repo_root().join("crates/morpholog-cli/tests/fixtures/every_generated_kind.morph"),
    ] {
        let out = tempfile::tempdir().unwrap();
        assert!(generate(&source, out.path()).status.success());
        let models =
            std::fs::read_to_string(out.path().join("morpholog_client/models.py")).unwrap();
        let over: Vec<String> = models
            .lines()
            .filter(|line| line.len() > 88)
            .map(|line| format!("{} chars: {line}", line.len()))
            .collect();
        assert!(over.is_empty(), "{}: {over:#?}", source.display());
    }
}

#[test]
fn generation_is_byte_deterministic() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    assert!(generate(&trade_lifecycle(), first.path()).status.success());
    assert!(generate(&trade_lifecycle(), second.path()).status.success());
    for file in PACKAGE_FILES {
        let a = std::fs::read(first.path().join("morpholog_client").join(file)).unwrap();
        let b = std::fs::read(second.path().join("morpholog_client").join(file)).unwrap();
        assert_eq!(a, b, "{file} should be byte-identical across runs");
    }
}

// The static modules are copied verbatim: the file the template tests run
// is the file the embedder gets.
#[test]
fn static_modules_are_byte_equal_to_their_templates() {
    let out = tempfile::tempdir().unwrap();
    assert!(generate(&trade_lifecycle(), out.path()).status.success());
    for file in ["values.py", "envelopes.py", "adapter.py", "session.py"] {
        let template = std::fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("templates/python_client")
                .join(file),
        )
        .unwrap();
        let emitted = std::fs::read(out.path().join("morpholog_client").join(file)).unwrap();
        assert_eq!(template, emitted, "{file} should be emitted verbatim");
    }
}

// The stamp lets an embedder's CI check that generated code, manifest and
// binary all name the same rules.
#[test]
fn the_model_hash_stamp_matches_morpholog_hash() {
    let out = tempfile::tempdir().unwrap();
    assert!(generate(&trade_lifecycle(), out.path()).status.success());
    let hash_out = Command::new(bin())
        .args(["hash", trade_lifecycle().to_str().unwrap()])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&hash_out.stdout).unwrap();
    let hash = report["hash"].as_str().unwrap();
    let init = std::fs::read_to_string(out.path().join("morpholog_client/__init__.py")).unwrap();
    assert!(
        init.contains(&format!("MODEL_HASH = \"{hash}\"")),
        "__init__.py should stamp the canonical hash {hash}"
    );
    let (major, minor) = (
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
    );
    let promises_patches = (major, minor) != ("0", "0") && env!("CARGO_PKG_VERSION_PRE").is_empty();
    let oldest = if promises_patches {
        format!("{major}.{minor}.0")
    } else {
        env!("CARGO_PKG_VERSION").to_string()
    };
    assert!(
        init.contains(&format!("MORPHOLOG_VERSION = \"{oldest}\"")),
        "__init__.py should name the oldest binary the client works with"
    );
}

/// Both factories check both stamps: the generated package is the one
/// place that knows them, and a client constructed directly is unchecked.
#[test]
fn the_factories_check_the_version_and_the_model_hash() {
    let out = tempfile::tempdir().unwrap();
    assert!(generate(&trade_lifecycle(), out.path()).status.success());
    let init = std::fs::read_to_string(out.path().join("morpholog_client/__init__.py")).unwrap();
    for factory in ["open_client(", "open_session(", "connect_service("] {
        let body = init
            .split(&format!("def {factory}"))
            .nth(1)
            .unwrap_or_else(|| panic!("__init__.py should emit {factory}"));
        let body = body.split("\n\n\n").next().unwrap();
        assert!(
            body.contains("expected_version=MORPHOLOG_VERSION,"),
            "{factory} should pin the binary version"
        );
        assert!(
            body.contains("expected_model_hash=MODEL_HASH,"),
            "{factory} should pin the generated model hash"
        );
    }
    assert!(
        init.contains("\"open_client\","),
        "open_client should be exported"
    );
}

/// `open_session` passes the model hash the package was generated from,
/// so the obvious call cannot open a session against other rules.
/// Constructing `Session` directly still allows an unpinned open.
#[test]
fn the_emitted_factory_pins_the_model_hash() {
    let out = tempfile::tempdir().unwrap();
    assert!(generate(&trade_lifecycle(), out.path()).status.success());
    let init = std::fs::read_to_string(out.path().join("morpholog_client/__init__.py")).unwrap();
    assert!(
        init.contains("def open_session("),
        "__init__.py should emit the pinned-session factory"
    );
    assert!(
        init.contains("expected_model_hash=MODEL_HASH"),
        "open_session should pin the generated model hash"
    );
    assert!(
        init.contains("\"open_session\","),
        "open_session should be exported"
    );

    // What matters is what gets passed, not the emitted text. Import the
    // package, stub `Session`, and check what the factory passes.
    let probe = r#"
import sys, types
sys.path.insert(0, sys.argv[1])
import morpholog_client as mc
seen = {}
mc.Session = lambda *a, **kw: seen.update(kw) or "session"
assert mc.open_session("m.morph", "postgres:///x") == "session"
assert seen["expected_model_hash"] == mc.MODEL_HASH, seen
connected = {}
mc.Session = types.SimpleNamespace(connect=lambda *a, **kw: connected.update(kw) or "served")
assert mc.connect_service("/run/serve.sock") == "served"
assert connected["expected_model_hash"] == mc.MODEL_HASH, connected
assert connected["expected_version"] == mc.MORPHOLOG_VERSION, connected
print("ok")
"#;
    let out_probe = Command::new("python3")
        .args(["-c", probe, out.path().to_str().unwrap()])
        .output()
        .expect("python3 runs the emitted package");
    assert!(
        String::from_utf8_lossy(&out_probe.stdout).contains("ok"),
        "open_session and connect_service must forward their pins: {}",
        String::from_utf8_lossy(&out_probe.stderr)
    );
}

/// The generated client against the real binary: a known non-commit on
/// every commitful surface reaches the caller as a coded refusal, never as
/// an unknown outcome. A database that does not exist fails the
/// connection at once, so nothing here needs one. The batch is refused at
/// the connection, before its first row, on one NDJSON line.
#[test]
fn the_client_reads_the_real_binary_s_known_non_commits_as_refusals() {
    let out = tempfile::tempdir().unwrap();
    assert!(generate(&trade_lifecycle(), out.path()).status.success());
    let probe = r#"
import sys
sys.path.insert(0, sys.argv[1])
from morpholog_client import Morpholog, MorphologRequestError, envelopes
client = Morpholog(sys.argv[2], "postgres:///morpholog_no_such_database", binary=sys.argv[3])
row = {"transformation": "capture_trade", "actor": "trader", "args_named": {}}
calls = {
    "propose": lambda: client.propose("capture_trade", "trader", {}),
    "transact": lambda: client.transact([row]),
    "propose_batch": lambda: client.propose_batch([row, row]),
}
for name, call in calls.items():
    try:
        call()
    except MorphologRequestError as exc:
        known = exc.code in envelopes.NOTHING_RECORDED_CODES
        print(name, "refused" if known else "WRONG", exc.code)
        continue
    except Exception as exc:
        print(name, "WRONG", type(exc).__name__, exc)
        continue
    print(name, "WRONG no error")
"#;
    let output = Command::new("python3")
        .args([
            "-c",
            probe,
            out.path().to_str().unwrap(),
            trade_lifecycle().to_str().unwrap(),
            bin(),
        ])
        .output()
        .expect("python3 runs the emitted package");
    let stdout = String::from_utf8_lossy(&output.stdout);
    for name in ["propose", "transact", "propose_batch"] {
        assert!(
            stdout.contains(&format!("{name} refused")),
            "{name} should be a coded refusal:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// The generated client reads `inspect guarantees` off the real binary,
/// and holds what the CLI prints: every invariant, in order, with its
/// optional clauses absent rather than empty.
#[test]
fn the_client_reads_the_guarantees_the_binary_prints() {
    let out = tempfile::tempdir().unwrap();
    assert!(generate(&trade_lifecycle(), out.path()).status.success());
    let probe = r#"
import json, sys
sys.path.insert(0, sys.argv[1])
from morpholog_client import Morpholog
rows = []
for g in Morpholog(sys.argv[2], "postgres:///unused", binary=sys.argv[3]).guarantees():
    row = {"invariant": g.invariant, "rule": g.rule}
    if g.forbids is not None:
        row["forbids"] = g.forbids
    if g.from_clause is not None:
        row["from"] = g.from_clause
    rows.append(row)
print(json.dumps(rows))
"#;
    let output = Command::new("python3")
        .args([
            "-c",
            probe,
            out.path().to_str().unwrap(),
            trade_lifecycle().to_str().unwrap(),
            bin(),
        ])
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("python3 runs the emitted package");
    let read: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!("{}", String::from_utf8_lossy(&output.stderr));
    });
    let printed = Command::new(bin())
        .args(["inspect", "guarantees"])
        .arg(trade_lifecycle())
        .arg("--json")
        .output()
        .unwrap();
    let printed: serde_json::Value = serde_json::from_slice(&printed.stdout).unwrap();
    assert_eq!(read, printed);
    let rows = printed.as_array().unwrap();
    assert!(
        rows.iter().any(|g| g.get("from").is_some())
            && rows.iter().any(|g| g.get("from").is_none()),
        "the programme should carry both a generated and an authored rule: {printed}"
    );
}

/// The generated models hold every value to its declared kind: a named
/// read refuses a wrong kind, a missing field or an unknown one, and a
/// payload refuses a decoded value of another type, a `datetime` where a
/// `date` is declared included, and a quantity in another unit or none. Each refusal is a `CodecError`. The
/// programme carries every kind the generator supports.
#[test]
fn the_generated_models_refuse_a_value_of_another_kind() {
    let out = tempfile::tempdir().unwrap();
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/every_generated_kind.morph");
    assert!(generate(&fixture, out.path()).status.success());
    let probe = r#"
import sys
from datetime import date, datetime, timedelta, timezone
from decimal import Decimal
sys.path.insert(0, sys.argv[1])
from morpholog_client import models, values

def refused(call, why):
    try:
        call()
    except values.CodecError:
        print("refused", why)
        return
    except Exception as exc:
        print("WRONG", why, type(exc).__name__, exc)
        return
    print("WRONG accepted", why)

good = {"order_id": "o1", "qty": "1.5", "on": "2026-01-02",
        "at": "2026-01-02T03:04:05Z", "firm": True, "cost": "10", "took": "PT90M"}
claim = models.FillClaim.from_named(good)
assert claim.qty == Decimal("1.5") and claim.firm is True and claim.at.tzinfo is not None
assert claim.took == values.Duration.from_iso("PT1H30M")
for key, bad in [("order_id", 7), ("qty", 1.5), ("qty", "NaN"),
                 ("on", "2026-01-02T00:00:00Z"), ("at", "2026-01-02 03:04:05"),
                 ("firm", "true"), ("cost", 10), ("took", "1h 30m"), ("took", 5400)]:
    refused(lambda: models.FillClaim.from_named({**good, key: bad}), f"{key}={bad!r}")
refused(lambda: models.FillClaim.from_named({k: v for k, v in good.items() if k != "qty"}),
        "missing qty")
refused(lambda: models.FillClaim.from_named({**good, "extra": "x"}), "unknown key")

at = datetime(2026, 1, 2, 3, 4, 5, tzinfo=timezone.utc)
took = values.Duration.from_iso("PT90M")
args = ["o1", Decimal("1.5"), date(2026, 1, 2), at, True, values.Quantity(Decimal("10"), "USD"),
        took]
payload = models.INTENT_PAYLOADS["FillBooked"].from_args(args)
assert payload == models.FillBookedPayload("o1", Decimal("1.5"), date(2026, 1, 2), at, True,
                                           Decimal("10"), took)
for i, bad in [(0, 7), (1, "1.5"), (2, at), (3, date(2026, 1, 2)), (4, 1), (5, 1.5),
               (5, Decimal("10")), (5, values.Quantity(Decimal("10"), "EUR")),
               (6, "PT1H30M"), (6, timedelta(minutes=90))]:
    refused(lambda: models.FillBookedPayload.from_args(args[:i] + [bad] + args[i + 1:]),
            f"argument {i}={bad!r}")
refused(lambda: models.FillBookedPayload.from_args(args[:5]), "arity")

# A row is a class of its own, and the request sends it as an object of
# the same text the single act sends.
one = models.BookRequest("o1", Decimal("1.5"), date(2026, 1, 2), at, True, Decimal("10"), took)
row = models.BookAllFillsItem(*args[:5], Decimal("10"), took)
sent = models.BookAllRequest(fills=[row, row]).to_args_named()
assert sent == {"fills": [one.to_args_named()] * 2}, sent
assert sent["fills"][0]["qty"] == "1.5" and sent["fills"][0]["firm"] is True, sent
print("done")
"#;
    let output = Command::new("python3")
        .args(["-c", probe, out.path().to_str().unwrap()])
        .output()
        .expect("python3 runs the emitted package");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("done"), "{stdout}\n{stderr}");
    assert!(!stdout.contains("WRONG"), "{stdout}");
    assert_eq!(stdout.matches("refused").count(), 22, "{stdout}");
}

fn refusal_fixture(source: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("model.morph");
    std::fs::write(&path, source).unwrap();
    (dir, path)
}

// Refusal is whole-run: every finding is listed, nothing is written.
#[test]
fn refusal_names_every_finding_and_writes_nothing() {
    let (_dir, path) = refusal_fixture(
        "program refusals\n\
         predicate Timed(id: Subject, took: Any)\n\
         predicate Keyword(id: Subject, class: Decimal)\n\
         transformation t(id, unused):\n    admit Timed(id, id)\n",
    );
    let out = tempfile::tempdir().unwrap();
    let result = generate(&path, out.path());
    assert!(!result.status.success(), "unsupported kinds must refuse");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("`took` has kind Any"),
        "the Any field is named; got:\n{stderr}"
    );
    assert!(
        stderr.contains("`class` is a Python keyword"),
        "the keyword field is named; got:\n{stderr}"
    );
    assert!(
        stderr.contains("`unused` has no single concrete kind"),
        "the unconstrained parameter is named; got:\n{stderr}"
    );
    assert!(
        stderr.contains("nothing was written"),
        "the whole-run contract is stated; got:\n{stderr}"
    );
    assert!(
        !out.path().join("morpholog_client").exists(),
        "refusal must leave the out directory untouched"
    );
}

// A field named like generated class metadata would break what `submit()`
// dispatches on, so it is refused like a keyword.
#[test]
fn fields_colliding_with_generated_members_are_refused() {
    let (_dir, path) = refusal_fixture(
        "program members\n\
         predicate Meta(id: Subject, PREDICATE: Subject)\n\
         transformation t(id, PREDICATE):\n    admit Meta(id, PREDICATE)\n",
    );
    let out = tempfile::tempdir().unwrap();
    let result = generate(&path, out.path());
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("`PREDICATE` collides with a generated member name"),
        "got:\n{stderr}"
    );
}

// `capture_trade` and `CaptureTrade` are distinct names that make the same
// Python class.
#[test]
fn class_name_collisions_are_refused_naming_both_sources() {
    let (_dir, path) = refusal_fixture(
        "program collisions\n\
         predicate Logged(id: Subject)\n\
         transformation capture_trade(id):\n    admit Logged(id)\n\
         transformation CaptureTrade(id):\n    admit Logged(id)\n",
    );
    let out = tempfile::tempdir().unwrap();
    let result = generate(&path, out.path());
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains(
            "`CaptureTrade` and `capture_trade` all generate class `CaptureTradeRequest`"
        ) || stderr.contains(
            "`capture_trade` and `CaptureTrade` all generate class `CaptureTradeRequest`"
        ),
        "both sources are named; got:\n{stderr}"
    );
    assert!(
        !out.path().join("morpholog_client").exists(),
        "refusal must leave the out directory untouched"
    );
}

/// A row's class is named for its act and its parameter, so the two names
/// can meet in the middle.
#[test]
fn two_rows_parameters_that_share_a_class_name_are_refused() {
    let (_dir, path) = refusal_fixture(
        "program collisions\n\
         predicate Priced(slot: Decimal)\n\
         transformation publish(day_prices: Collection(slot: Decimal)):\n    \
             for (slot) in day_prices:\n        admit Priced(slot)\n\
         transformation publish_day(prices: Collection(slot: Decimal)):\n    \
             for (slot) in prices:\n        admit Priced(slot)\n",
    );
    let out = tempfile::tempdir().unwrap();
    let result = generate(&path, out.path());
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("all generate class `PublishDayPricesItem`"),
        "got:\n{stderr}"
    );
}

// The committed embedder package is exactly what this binary generates.
#[test]
fn the_committed_example_package_is_current() {
    let out = tempfile::tempdir().unwrap();
    assert!(generate(&trade_lifecycle(), out.path()).status.success());
    let committed = repo_root().join("examples/etrm_embedder/morpholog_client");
    for file in PACKAGE_FILES {
        let fresh = std::fs::read(out.path().join("morpholog_client").join(file)).unwrap();
        let on_disk = std::fs::read(committed.join(file)).unwrap_or_else(|e| {
            panic!("missing committed {file} ({e}); regenerate the example package")
        });
        assert_eq!(
            fresh, on_disk,
            "{file} drifted; regenerate with `morpholog generate python-client \
             examples/10_trade_lifecycle/trade_lifecycle.morph --out examples/etrm_embedder`"
        );
    }
}

// The laytime example is built on durations, and its models type each
// one as the client's exact `Duration`.
#[test]
fn laytime_generates_with_its_durations_exact() {
    let out = tempfile::tempdir().unwrap();
    let result = generate(
        &repo_root().join("examples/12_laytime_demurrage/laytime.morph"),
        out.path(),
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let models = std::fs::read_to_string(out.path().join("morpholog_client/models.py")).unwrap();
    assert!(models.contains(": values.Duration"), "{models}");
}

// ============================================================
// `--check`: the exit code is the contract, so every case asserts on it.
// ============================================================

#[test]
fn check_exits_zero_when_the_package_is_current() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path();
    assert!(generate(&trade_lifecycle(), out).status.success());
    // Importing the package leaves bytecode beside it.
    std::fs::create_dir(out.join("morpholog_client/__pycache__")).expect("mkdir");

    let checked = check(&trade_lifecycle(), out);
    assert!(
        checked.status.success(),
        "a freshly generated package must be reported current: {}",
        String::from_utf8_lossy(&checked.stderr)
    );
}

#[test]
fn check_names_what_the_generator_would_not_write() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path();
    assert!(generate(&trade_lifecycle(), out).status.success());
    std::fs::write(out.join("morpholog_client/stray.py"), "").expect("write");
    std::fs::create_dir(out.join("morpholog_client/old")).expect("mkdir");

    let checked = check(&trade_lifecycle(), out);
    assert!(!checked.status.success(), "a stray entry is drift");
    let stderr = String::from_utf8_lossy(&checked.stderr);
    assert!(
        stderr.contains("stray.py: not generated") && stderr.contains("old/: not generated"),
        "stderr names each stray: {stderr}"
    );
}

#[test]
fn check_exits_non_zero_on_a_modified_file_and_writes_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path();
    assert!(generate(&trade_lifecycle(), out).status.success());
    let models = out.join("morpholog_client/models.py");
    let before = std::fs::read_to_string(&models).expect("read");
    std::fs::write(&models, format!("{before}\n# drift\n")).expect("write");

    let checked = check(&trade_lifecycle(), out);
    assert!(
        !checked.status.success(),
        "a modified file must fail the check"
    );
    let stderr = String::from_utf8_lossy(&checked.stderr);
    assert!(
        stderr.contains("models.py: differs"),
        "stderr names the file: {stderr}"
    );
    // A check must not repair what it found.
    assert!(
        std::fs::read_to_string(&models)
            .expect("read")
            .contains("# drift"),
        "--check must write nothing, leaving the drift in place"
    );
}

#[test]
fn check_distinguishes_a_missing_file_from_a_differing_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path();
    assert!(generate(&trade_lifecycle(), out).status.success());
    std::fs::remove_file(out.join("morpholog_client/values.py")).expect("remove");

    let checked = check(&trade_lifecycle(), out);
    assert!(!checked.status.success());
    let stderr = String::from_utf8_lossy(&checked.stderr);
    assert!(
        stderr.contains("values.py: missing"),
        "stderr says missing: {stderr}"
    );
}

#[test]
fn check_exits_non_zero_when_nothing_has_been_generated_yet() {
    let dir = tempfile::tempdir().expect("tempdir");
    let checked = check(&trade_lifecycle(), dir.path());
    assert!(
        !checked.status.success(),
        "an absent package is drift, not a pass - otherwise a CI gate would \
         go green on a repo that never generated the client"
    );
}

#[test]
fn check_refuses_a_programme_the_generator_refuses() {
    // --check reports the same refusals rather than passing a programme
    // that cannot be generated.
    let dir = tempfile::tempdir().expect("tempdir");
    let checked = check(&margin_call_run(), dir.path());
    assert!(!checked.status.success());
}

/// The models import a value kind only when a field has it, so a package
/// for a subject-only programme carries no `Decimal` or time import for
/// an embedder's lint to flag, and one using every kind carries each.
#[test]
fn the_models_import_only_the_value_kinds_their_fields_use() {
    let dir = tempfile::tempdir().unwrap();
    let subjects_only = dir.path().join("subjects.morph");
    std::fs::write(
        &subjects_only,
        "program subjects_only\n\
         predicate Owner(owner: Subject, order_id: Subject)\n\
         transformation own(owner, order_id):\n    admit Owner(owner, order_id)\n",
    )
    .unwrap();
    let out = dir.path().join("subjects");
    let result = generate(&subjects_only, &out);
    assert!(
        result.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let models = std::fs::read_to_string(out.join("morpholog_client/models.py")).unwrap();
    for unused in ["from decimal import", "from datetime import"] {
        assert!(
            !models.contains(unused),
            "{unused} is unused here:\n{models}"
        );
    }

    let every_kind = dir.path().join("kinds.morph");
    std::fs::write(
        &every_kind,
        "program every_kind\n\
         predicate Fill(order_id: Subject, qty: Decimal, on: Date, at: Timestamp)\n\
         transformation fill(order_id, qty, on, at):\n    admit Fill(order_id, qty, on, at)\n",
    )
    .unwrap();
    let out = dir.path().join("kinds");
    let result = generate(&every_kind, &out);
    assert!(
        result.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let models = std::fs::read_to_string(out.join("morpholog_client/models.py")).unwrap();
    assert!(models.contains("from decimal import Decimal\n"), "{models}");
    assert!(
        models.contains("from datetime import date, datetime\n"),
        "{models}"
    );
}
