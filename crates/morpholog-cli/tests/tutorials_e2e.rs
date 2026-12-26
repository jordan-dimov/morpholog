//! The example pages that teach by commands, run as they are printed.
//!
//! A page is its own script: each test takes the `morpholog` commands from
//! the page in order, runs them, and checks what they answer. A command
//! added, changed or moved on the page alone fails here. The page's
//! `createdb` and `init` are the test's own database.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;
use common::{OwnDatabase, bin, repo_root};

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::process::Command;

struct Page {
    text: String,
    /// Commands not yet run, as printed.
    commands: VecDeque<String>,
    /// Stands in for the page's `/tmp`.
    tmp: tempfile::TempDir,
    programme: &'static str,
    db: OwnDatabase,
}

struct Answer {
    ok: bool,
    raw: String,
    json: Value,
}

impl Page {
    async fn open(tag: &str, readme: &str, programme: &'static str) -> Page {
        let text = std::fs::read_to_string(repo_root().join(readme)).unwrap();
        assert!(
            text.contains(&format!("\nM={programme}\n")),
            "the page works on another programme"
        );
        let mut commands = VecDeque::new();
        let mut in_shell = false;
        for line in text.lines() {
            match line {
                "```sh" => in_shell = true,
                "```" => in_shell = false,
                _ if in_shell && line.starts_with("morpholog ") && line != "morpholog init" => {
                    assert!(!line.ends_with('\\'), "one line per command: {line}");
                    commands.push_back(line.to_string());
                }
                _ => {}
            }
        }
        Page {
            text,
            commands,
            tmp: tempfile::tempdir().unwrap(),
            programme,
            db: OwnDatabase::new(tag).await,
        }
    }

    /// Run the page's next command, which must be about `what`. `kept` is
    /// the transition id the page tells its reader to keep.
    fn next_with(&mut self, what: &str, kept: &str) -> Answer {
        let command = self
            .commands
            .pop_front()
            .unwrap_or_else(|| panic!("the page has no command left for `{what}`"));
        assert!(
            command.contains(what),
            "the page's next command is not `{what}`: {command}"
        );
        let command = command
            .replacen("morpholog ", "\"$BIN\" ", 1)
            .replace("/tmp/", "\"$COPIES\"/")
            .replace("<transition_id>", kept);
        let output = Command::new("bash")
            .args(["-c", &command])
            .env("BIN", bin())
            .env("COPIES", self.tmp.path())
            .env("M", self.programme)
            .env("DATABASE_URL", &self.db.url)
            .current_dir(repo_root())
            .output()
            .unwrap();
        let raw = String::from_utf8(output.stdout).unwrap();
        Answer {
            ok: output.status.success(),
            json: serde_json::from_str(&raw).unwrap_or_else(|_| {
                Value::String(String::from_utf8_lossy(&output.stderr).into_owned())
            }),
            raw,
        }
    }

    fn next(&mut self, what: &str) -> Answer {
        self.next_with(what, "")
    }

    /// The next command commits; its transition id.
    fn commits(&mut self, what: &str) -> String {
        let v = self.next(what).json;
        assert_eq!(v["status"], "committed", "{what}: {v}");
        v["transition_id"].as_str().unwrap().to_string()
    }

    /// The next command is refused by `rule`, which the page names.
    fn refused(&mut self, what: &str, rule: &str) -> Value {
        let v = self.next(what).json;
        assert_eq!(v["status"], "rejected", "{what}: {v}");
        assert_eq!(v["rule"], rule, "{what}: {v}");
        assert!(self.text.contains(&format!("`{rule}`")), "{rule}");
        v
    }

    /// The next command checks a copy and finds nothing to say.
    fn checks_clean(&mut self, what: &str) {
        let answer = self.next(what);
        assert!(answer.ok && answer.raw.is_empty(), "{}", answer.json);
    }

    /// Make the copy the page asks for, with its edit applied.
    fn copy(&self, name: &str, edit: impl FnOnce(&str) -> String) {
        assert!(self.text.contains(&format!("\ncp \"$M\" /tmp/{name}\n")));
        let source = std::fs::read_to_string(repo_root().join(self.programme)).unwrap();
        std::fs::write(self.tmp.path().join(name), edit(&source)).unwrap();
    }

    /// The page prints `snippet` as a block of its own.
    fn prints(&self, snippet: &str) {
        assert!(
            self.text.contains(&format!("\n```\n{snippet}```\n")),
            "the page does not print:\n{snippet}"
        );
    }

    /// The page's one excerpt of output is what `answer` printed.
    fn excerpt_is_from(&self, answer: &Answer) {
        let (_, rest) = self.text.split_once("\n```text\n").unwrap();
        let (excerpt, _) = rest.split_once("```\n").unwrap();
        let trimmed = |s: &str| s.lines().map(str::trim).collect::<Vec<_>>().join("\n");
        assert!(
            trimmed(&answer.raw).contains(&trimmed(excerpt)),
            "the page prints\n{excerpt}\nand the answer is\n{}",
            answer.raw
        );
    }

    async fn messages(&self) -> i64 {
        let pool = morpholog_postgres::PgPool::connect(&self.db.url)
            .await
            .unwrap();
        sqlx::query_scalar("SELECT count(*) FROM morpholog.outbox")
            .fetch_one(&pool)
            .await
            .unwrap()
    }

    /// Nothing on the page is left to run.
    async fn finish(self) {
        assert!(self.commands.is_empty(), "not run: {:?}", self.commands);
        self.db.drop_it().await;
    }
}

/// `line`, which occurs once in `source`, replaced by `by`.
fn replace_once(source: &str, line: &str, by: &str) -> String {
    assert_eq!(source.matches(line).count(), 1, "{line}");
    source.replace(line, by)
}

/// The named arguments of each claim or row, `fields` only.
fn rows(v: &Value, fields: &[&str]) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = v
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {v}"))
        .iter()
        .map(|c| {
            fields
                .iter()
                .map(|f| c["args"][f].as_str().unwrap().to_string())
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

fn witness(v: &Value, var: &str) -> Value {
    v["witness"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["var"] == var)
        .map_or(Value::Null, |w| w["value"]["value"].clone())
}

#[tokio::test(flavor = "current_thread")]
async fn the_chess_page_matches_the_binary() {
    let mut page = Page::open(
        "tut_chess",
        "examples/07_chess_transition_invariants/README.md",
        "examples/07_chess_transition_invariants/chess.morph",
    )
    .await;
    let bishops = |page: &mut Page| rows(&page.next("bishop").json, &["file", "rank"]);

    let started = page.next("start_game").json;
    assert_eq!(started["status"], "committed", "{started}");
    assert_eq!(started["asserted_claims"].as_array().unwrap().len(), 34);

    // The bishop rule refuses c1 to d3 while f1 stands, and nothing moves.
    let refused = page.refused("move_piece", "bishops_on_opposite_square_colors");
    let mut files = [witness(&refused, "f_a"), witness(&refused, "f_b")];
    files.sort_by_key(ToString::to_string);
    assert_eq!(files, ["4", "6"], "{refused}");
    assert_eq!(bishops(&mut page), [["3", "1"], ["6", "1"]]);

    // The hole: with one bishop left, it changes colour.
    for _ in 0..3 {
        page.commits("move_piece");
    }
    assert_eq!(bishops(&mut page), [["4", "3"]]);

    let gate = "  require bishop_keeps_its_colour: piece_type != #bishop or (src_f + src_r) % 2 = (dst_f + dst_r) % 2\n";
    let above = "  require your_own_piece: piece_color = current_turn\n";
    page.prints(gate);
    page.copy("chess_fixed.morph", |source| {
        replace_once(source, above, &format!("{above}{gate}"))
    });
    page.checks_clean("chess_fixed.morph");

    // Four actions, one refused by the new gate: e3 to d3.
    let rehearsed = page.next("rehearse");
    page.excerpt_is_from(&rehearsed);
    let report = &rehearsed.json;
    assert_eq!(report["refusals"].as_array().unwrap().len(), 1, "{report}");
    assert_eq!(report["refusals"][0]["rule"], "bishop_keeps_its_colour");
    let refused = &report["differences"][0];
    assert_eq!(
        ["src_f", "src_r", "dst_f", "dst_r"].map(|v| witness(refused, v)),
        ["5", "3", "4", "3"],
        "{refused}"
    );
    assert_eq!(bishops(&mut page), [["4", "3"]]);
    page.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn the_ledger_page_matches_the_binary() {
    let mut page = Page::open(
        "tut_ledger",
        "examples/03_double_entry_ledger/README.md",
        "examples/03_double_entry_ledger/ledger.morph",
    )
    .await;
    let balances = |answer: &Answer| rows(&answer.json, &["account", "balance"]);
    // A trial balance, as the page's table gives it.
    let table = |rows: &[Vec<String>]| {
        let lines: String = rows
            .iter()
            .map(|r| format!("| `{}` | {} |\n", r[0], r[1]))
            .collect();
        format!("| --- | ---: |\n{lines}\n")
    };

    page.commits("post_simple_entry");
    let sent = page.messages().await;
    let refused = page.refused("post_split_entry", "balanced_posted_entry");
    assert_eq!(
        [
            &refused["compared"]["left"]["value"],
            &refused["compared"]["right"]["value"]
        ],
        ["3000", "2900"]
    );
    let entries = page.next("JournalEntry").json;
    assert_eq!(rows(&entries, &["entry_id"]), [["laptop"]]);
    assert_eq!(page.messages().await, sent, "a refusal sends nothing");
    page.commits("post_split_entry");

    let closed = page.commits("close_period");
    page.refused("post_simple_entry", "period_is_open");

    page.commits("restate_entry");
    let right = balances(&page.next("inspect derived"));
    assert!(page.text.contains(&table(&right)), "{right:?}");

    // The report that counts every line: wrong, and still zero in total.
    let line = "    JournalLine(entry, line, account, debit, credit)\n";
    page.prints(line);
    page.copy("ledger_all_lines.morph", |source| {
        let head = "define line_in_force(entry, line, account, debit, credit):\n";
        let counted = line.replace('\n', " and in_force(entry)\n");
        replace_once(
            source,
            &format!("{head}{counted}"),
            &format!("{head}{line}"),
        )
    });
    page.checks_clean("ledger_all_lines.morph");
    let wrong = balances(&page.next("ledger_all_lines.morph"));
    assert!(page.text.contains(&table(&wrong)), "{wrong:?}");
    for books in [&right, &wrong] {
        let total: i64 = books.iter().map(|r| r[1].parse::<i64>().unwrap()).sum();
        assert_eq!(total, 0, "{books:?}");
    }

    let reported = balances(&page.next_with("--as-of", &closed));
    assert_eq!(reported[0], ["cash", "-2500"]);
    assert_eq!(reported[1], ["equipment", "100"]);
    page.finish().await;
}

#[tokio::test(flavor = "current_thread")]
async fn the_revenue_page_matches_the_binary() {
    let mut page = Page::open(
        "tut_revenue",
        "examples/02_verified_revenue/README.md",
        "examples/02_verified_revenue/verified_revenue.morph",
    )
    .await;
    let gate = "live_standing_for_debt_service";

    page.commits("admit_independent_verification");
    page.commits("investor_reporting");
    let sent = page.messages().await;
    page.refused("june_test", gate);
    assert_eq!(page.next("DebtServiceRevenue").json, json!([]));
    assert_eq!(page.messages().await, sent, "a refusal sends nothing");
    page.commits("bank_debt_service");
    let tested = page.commits("june_test");

    page.commits("correct_independent_verification");
    assert_eq!(page.next("AdmissibleFor").json, json!([]));
    assert_eq!(
        rows(
            &page.next("DebtServiceRevenue").json,
            &["decision_id", "amount", "verification_id"]
        ),
        [["june_test", "92000", "v1"]]
    );
    page.refused("july_test", gate);

    assert_eq!(
        rows(
            &page.next_with("--as-of", &tested).json,
            &["purpose", "verification_id"]
        ),
        [["bank_debt_service", "v1"], ["investor_reporting", "v1"]]
    );

    // The stricter rule stops the correction, not the decision.
    let rule = "invariant every_test_has_live_standing:\n    DebtServiceRevenue(verification_id: v, ..) implies AdmissibleFor(v, #bank_debt_service)\n";
    page.prints(rule);
    page.copy("revenue_strict.morph", |source| format!("{source}\n{rule}"));
    page.checks_clean("revenue_strict.morph");
    let rehearsed = page.next("rehearse");
    page.excerpt_is_from(&rehearsed);
    let differences = rehearsed.json["differences"].as_array().unwrap();
    assert_eq!(differences.len(), 1, "{differences:?}");
    assert_eq!(
        differences[0]["transformation"],
        "correct_independent_verification"
    );
    page.finish().await;
}
