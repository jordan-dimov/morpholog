//! Integration tests for the `morpholog check` subcommand.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;
use common::{bin, repo_root};

use std::process::Command;
use tempfile::NamedTempFile;

/// Write `source` to a uniquely named temp file, deleted when the handle
/// drops. Keep the handle alive while the subprocess runs.
fn temp_morph(source: &str) -> NamedTempFile {
    let f = NamedTempFile::new().expect("create temp .morph file");
    std::fs::write(f.path(), source).expect("write temp .morph file");
    f
}

#[test]
fn check_clean_program_exits_zero_with_no_output() {
    let out = offline()
        .arg("check")
        .arg(repo_root().join("examples/01_settlement_netting/netting.morph"))
        .output()
        .expect("morpholog check should run");
    assert!(
        out.status.success(),
        "expected exit 0; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // A clean programme is silent on both streams.
    assert!(
        out.stdout.is_empty(),
        "clean check should be silent on stdout; got:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.stderr.is_empty(),
        "clean check should be silent on stderr; got:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn check_verbose_clean_program_prints_summary() {
    // Its own fixture, so the counts do not change when an example grows.
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject)\n\
         intent Bar(x: Subject)\n\
         invariant always: Foo(x) implies Foo(x)\n\
         transformation t(x):\n    admit Foo(x)\n    emit Bar(x)\n",
    );

    let out = offline()
        .arg("check")
        .arg("--verbose")
        .arg(tmp.path())
        .output()
        .expect("morpholog check should run");
    assert!(
        out.status.success(),
        "expected exit 0; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = format!(
        "ok: {}\nprogram: demo\n  predicates: 1\n  definitions: 0\n  invariants: 1\n  transformations: 1\n  intents: 1\n  derived claims: 0\n  invariant checks: compiled\n  invariant cases: all bound\n  body read plan: all keyed\n",
        tmp.path().display()
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        expected,
        "verbose summary shape is part of the contract"
    );
    assert!(
        out.stderr.is_empty(),
        "verbose clean check should not write to stderr; got:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A programme with an invariant that cannot compile to SQL runs
/// interpreted, and the summary names that invariant and why.
/// One invariant outside the fragment no longer costs the programme the
/// compiled route: the plan says which are checked where.
#[test]
fn check_verbose_reports_a_mixed_programme_with_its_counts() {
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject)\n\
         predicate Amount(x: Subject, v: Decimal)\n\
         invariant sticky: pre(Foo(x)) implies Foo(x)\n\
         invariant small: forall a in Amount(x, v): v <= 10\n\
         transformation t(x):\n    admit Foo(x)\n",
    );
    let out = offline()
        .arg("check")
        .arg("--verbose")
        .arg(tmp.path())
        .output()
        .expect("morpholog check should run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("  invariant checks: mixed, 1 compiled, 1 interpreted\n    sticky: "),
        "got: {stdout}"
    );
    assert!(
        stdout.ends_with(
            "  invariant cases: 1 may check whole\n    sticky: `pre`\n  body read plan: all keyed\n"
        ),
        "got: {stdout}"
    );
}

/// A limit gate that sums the terms in force through the selector
/// `effective by` generates reads every organisation's terms: the
/// selector is keyed by the item, which the gate binds as it runs, so the
/// read is whole and every capture conflicts with every other. The same
/// rule through a definition keyed by the organisation, a parameter, is
/// keyed. The summary names the first, with its gate and the selector it
/// went through, and is silent on the second.
#[test]
fn check_verbose_names_a_gate_that_reads_a_predicate_whole() {
    const HEAD: &str = "program limits\n\
         predicate Limit(org: Subject, cap: Decimal)\n    unique by (org)\n\
         predicate Held(org: Subject, item: Subject)\n\
         predicate Terms(org: Subject, item: Subject, version: Subject, qty: Decimal, from: Date)\n    \
         unique by (version)\n    effective by (item) on (from) partial\n";
    let gate = |selector: &str| {
        format!(
            "transformation capture(org, item, version, qty, on):\n    \
             require within_limit: forall cap in Limit(org, cap): \
             sum(q | {selector} and Held(org: org, item: i)) + qty <= cap\n    \
             admit Held(org, item)\n    admit Terms(org, item, version, qty, on)\n"
        )
    };
    let verbose = |source: String| {
        let tmp = temp_morph(&source);
        let out = offline()
            .args(["check", "--verbose"])
            .arg(tmp.path())
            .output()
            .expect("morpholog check should run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let generated = verbose(format!(
        "{HEAD}{}",
        gate("terms_in_force_on(item: i, as_of: on, qty: q, ..)")
    ));
    assert!(
        generated.ends_with(
            "  body read plan: 1 whole\n    capture reads Terms whole: statement 1 `within_limit`, through terms_in_force_on; capture also writes Terms, so concurrent capture proposals can conflict even on different records\n"
        ),
        "got: {generated}"
    );

    let keyed = verbose(format!(
        "{HEAD}define terms_in_org(org, item, as_of, qty):\n    \
         Terms(org: org, item: item, qty: qty, from: f1, ..)\n    \
         and f1 on_or_before as_of\n    \
         and not (exists f2: Terms(org: org, item: item, from: f2, ..) and f1 before f2 and f2 on_or_before as_of)\n{}",
        gate("terms_in_org(org, i, on, q)")
    ));
    assert!(
        keyed.ends_with("  body read plan: all keyed\n"),
        "got: {keyed}"
    );
}

/// A definition that looks a claim up again by a key bound inside a sum
/// reads its predicate whole. When the act also writes that predicate,
/// two copies of it can conflict on different records, and the line says
/// so; a whole read of a predicate the act never writes is listed plain.
/// Reads keyed by a value an earlier `bind` found are keyed, two links
/// down and through a retract pattern, so the spike's ship act reports
/// none whole; a `let` in between still makes its read whole.
#[test]
fn check_verbose_keys_a_read_by_what_an_earlier_bind_found() {
    const HEAD: &str = "program shipping\n\n\
         predicate Allocation(a: Subject, shipment: Subject, item: Subject)\n\
         predicate Shipment(shipment: Subject, order: Subject)\n\
         predicate Order(order: Subject, customer: Subject)\n\
         predicate Stock(item: Subject, on_hand: Decimal)\n\
         predicate Good(customer: Subject)\n\n";
    let verbose = |body: &str| {
        let tmp = temp_morph(&format!("{HEAD}{body}"));
        let out = offline()
            .args(["check", "--verbose"])
            .arg(tmp.path())
            .output()
            .expect("morpholog check should run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let keyed = verbose(
        "transformation ship(a):\n    \
         bind Allocation(a, shipment, item)\n    \
         bind Shipment(shipment, order)\n    \
         bind Order(order, customer)\n    \
         require Good(customer)\n    \
         bind Stock(item, on_hand)\n    \
         require on_hand >= 1\n    \
         let left = on_hand - 1\n    \
         retract Stock(item, on_hand)\n    \
         admit Stock(item, left)\n",
    );
    assert!(
        keyed.ends_with("  body read plan: all keyed\n"),
        "got: {keyed}"
    );

    let through_let = verbose(
        "transformation ship(a):\n    \
         bind Allocation(a, shipment, item)\n    \
         let order = value Shipment(shipment, _)\n    \
         bind Order(order, customer)\n    \
         admit Good(customer)\n",
    );
    assert!(
        through_let
            .ends_with("  body read plan: 1 whole\n    ship reads Order whole: statement 3\n"),
        "got: {through_let}"
    );
}

/// Reads keyed by an element of a collection parameter are keyed: a
/// `for` over it, a `forall ... in` over it, and a membership test beside
/// a pattern, the merge act's three shapes. A membership test behind a
/// conjunct that can raise leaves its read whole.
#[test]
fn check_verbose_keys_a_read_by_a_collection_parameter_s_elements() {
    const HEAD: &str = "program merging\n\n\
         predicate Stock(item: Subject, n: Decimal)\n\
         predicate Alloc(a: Subject, item: Subject)\n\
         predicate Out(t: Subject)\n\n";
    let verbose = |body: &str| {
        let tmp = temp_morph(&format!("{HEAD}{body}"));
        let out = offline()
            .args(["check", "--verbose"])
            .arg(tmp.path())
            .output()
            .expect("morpholog check should run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let keyed = verbose(
        "transformation merge(t, others, listed):\n    \
         require all_stocked: forall o in others: Stock(o, _)\n    \
         require every_listed: not (exists a: Alloc(a, i) and i in others and not (a in listed))\n    \
         let added = sum(q | Stock(o, q) and o in others)\n    \
         for o in others:\n        \
         retract Stock(o, _)\n    \
         admit Out(t)\n",
    );
    assert!(
        keyed.ends_with("  body read plan: all keyed\n"),
        "got: {keyed}"
    );

    let raising = verbose(
        "transformation check(t, others):\n    \
         require exists x: Stock(x, q) and 1 / q > 0 and x in others\n    \
         admit Out(t)\n",
    );
    assert!(
        raising.ends_with("  body read plan: 1 whole\n    check reads Stock whole: statement 1\n"),
        "got: {raising}"
    );
}

/// A rule a declaration adds is counted with the declared ones, and the
/// summary says how many the author wrote, so the total can be matched
/// against the source.
#[test]
fn check_verbose_counts_declared_invariants_apart_from_generated_ones() {
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject, n: Decimal)\n    unique by (x)\n\
         invariant positive: Foo(x, n) implies n > 0\n\
         transformation t(x, n):\n    admit Foo(x, n)\n",
    );
    let out = offline()
        .args(["check", "--verbose"])
        .arg(tmp.path())
        .output()
        .expect("morpholog check should run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\n  invariants: 2 (1 declared, 1 from declarations)\n"),
        "{stdout}"
    );
}

#[test]
fn check_verbose_marks_a_whole_read_of_a_predicate_the_act_writes() {
    let tmp = temp_morph(
        "program reads\n\n\
         predicate Alloc(alloc: Subject, item: Subject, qty: Decimal)\n    unique by (alloc)\n\
         predicate Item(item: Subject, part: Subject)\n    unique by (item)\n\
         predicate Shipped(item: Subject)\n\n\
         define allocated(a, q):\n    Alloc(a, _, q)\n\n\
         transformation allocate(alloc, item, qty):\n    \
         require within_capacity: sum(q | allocated(a, q)) + qty <= 10\n    \
         admit Alloc(alloc, item, qty)\n\n\
         transformation ship(alloc):\n    \
         bind the_alloc: Alloc(alloc, _, _)\n    \
         bind the_item: Item(_, _)\n    \
         admit Shipped(alloc)\n",
    );
    let out = offline()
        .args(["check", "--verbose"])
        .arg(tmp.path())
        .output()
        .expect("morpholog check should run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.ends_with(
            "  body read plan: 2 whole\n    \
             allocate reads Alloc whole: statement 1 `within_capacity`, through allocated; \
             allocate also writes Alloc, so concurrent allocate proposals can conflict even on different records\n    \
             ship reads Item whole: statement 2 `the_item`\n"
        ),
        "got: {stdout}"
    );
}

#[test]
fn check_verbose_names_the_invariant_that_keeps_a_programme_interpreted() {
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject)\n\
         invariant sticky: pre(Foo(x)) implies Foo(x)\n\
         transformation t(x):\n    admit Foo(x)\n",
    );
    let out = offline()
        .arg("check")
        .arg("--verbose")
        .arg(tmp.path())
        .output()
        .expect("morpholog check should run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("  invariant checks: interpreted\n    sticky: "),
        "got: {stdout}"
    );
    assert!(
        stdout.contains("outside the compiled fragment"),
        "got: {stdout}"
    );
}

#[test]
fn check_verbose_on_invalid_program_prints_no_summary() {
    // The summary is for success only: a failing check keeps stdout empty
    // even under --verbose.
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject)\n\
         invariant test: UndeclaredPred(x)\n",
    );

    let out = offline()
        .arg("check")
        .arg("-v")
        .arg(tmp.path())
        .output()
        .expect("morpholog check should run");
    assert!(!out.status.success(), "expected non-zero exit");
    assert!(
        out.stdout.is_empty(),
        "failed check must not print a summary; got:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn check_undeclared_predicate_reports_validation_error() {
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject)\n\
         invariant test: UndeclaredPred(x)\n",
    );

    let out = offline()
        .arg("check")
        .arg(tmp.path())
        .output()
        .expect("morpholog check should run");
    assert!(!out.status.success(), "expected non-zero exit");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("undeclared predicate") && stderr.contains("UndeclaredPred"),
        "expected validation diagnostic; got:\n{stderr}"
    );
}

#[test]
fn check_arity_mismatch_reports_validation_error() {
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject, y: Subject)\n\
         invariant test: Foo(x)\n",
    );

    let out = offline().arg("check").arg(tmp.path()).output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("declared with arity 2") && stderr.contains("Foo"),
        "expected arity-mismatch diagnostic; got:\n{stderr}"
    );
}

#[test]
fn check_parse_failure_renders_ariadne_diagnostic() {
    let tmp = temp_morph("predicate Foo(x: Subject)\n");

    let out = offline().arg("check").arg(tmp.path()).output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("program") || stderr.contains("Error"),
        "expected parse-error rendering; got:\n{stderr}"
    );
    // Diagnostics go to stderr; stdout stays empty for scripts.
    assert!(
        out.stdout.is_empty(),
        "parse failure should not write to stdout; got:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn check_kind_mismatch_reports_predicate_arg_kind_diagnostic() {
    // A decimal literal in a Subject slot: the diagnostic names the
    // expected and actual kinds.
    let tmp = temp_morph(
        "program demo\n\
         predicate Owner(id: Subject)\n\
         invariant bad: Owner(100)\n",
    );

    let out = offline().arg("check").arg(tmp.path()).output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Owner") && stderr.contains("Subject") && stderr.contains("Decimal"),
        "expected kind-mismatch diagnostic naming Owner/Subject/Decimal; got:\n{stderr}"
    );
}

/// A derived claim's values in two orders: the predicate's, and swapped.
fn figures(first: &str, second: &str) -> NamedTempFile {
    let value = |name: &str| match name {
        "small" => "value small = sum(q | Thing(thing, q))",
        _ => "value large = sum(q | Thing(thing, q)) * 100",
    };
    temp_morph(&format!(
        "program order\n\
         predicate Thing(thing: Subject, size: Decimal)\n    unique by (thing)\n\
         predicate Figures(thing: Subject, small: Decimal, large: Decimal)\n\
         derived Figures(thing):\n    over Thing(thing: thing, ..)\n    {}\n    {}\n\
         transformation make(size):\n    admit Thing(new Subject(), size)\n",
        value(first),
        value(second)
    ))
}

#[test]
fn check_refuses_a_derived_value_out_of_its_column_s_place() {
    // Values fill the columns in order. Swapped, `large` would fill
    // `small`, and the name on the line would say otherwise.
    let tmp = figures("large", "small");
    let out = offline().arg("check").arg(tmp.path()).output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "value `large` of derived claim `Figures` stands where `Figures` declares `small`"
        ) && stderr.contains(
            "value `small` of derived claim `Figures` stands where `Figures` declares `large`"
        ),
        "expected both values refused, each naming its column; got:\n{stderr}"
    );
}

#[test]
fn check_passes_derived_values_in_column_order() {
    let tmp = figures("small", "large");
    let out = offline()
        .args(["check", "--strict"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "expected a clean check; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn check_date_le_with_decimal_literal_reports_operand_kind_diagnostic() {
    // A decimal on either side of the date comparator `on_or_before`: the
    // diagnostic names the operator and both kinds.
    let tmp = temp_morph(
        "program demo\n\
         predicate Limit(amount: Decimal)\n\
         invariant bad: 100 on_or_before 200\n",
    );

    let out = offline().arg("check").arg(tmp.path()).output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("on_or_before") && stderr.contains("Date") && stderr.contains("Decimal"),
        "expected operand-kind diagnostic naming on_or_before/Date/Decimal; got:\n{stderr}"
    );
}

#[test]
fn check_le_over_date_variables_refuses_and_names_the_date_comparator() {
    // `<=` does not order dates. Refuse it at check time, not at
    // evaluation, and name the comparator that does.
    let tmp = temp_morph(
        "program demo\n\
         predicate Window(w: Subject, opens_on: Date)\n\
         transformation act(w, asked_on):\n\
         \x20   bind Window(w, opens_on)\n\
         \x20   require asked_on <= opens_on\n\
         \x20   admit Window(w, asked_on)\n",
    );

    let out = offline().arg("check").arg(tmp.path()).output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("<=") && stderr.contains("Date") && stderr.contains("use `on_or_before`"),
        "expected the decimal comparator to refuse Date operands and suggest on_or_before; got:\n{stderr}"
    );
}

#[test]
fn developer_intro_complete_program_checks() {
    // The developer introduction embeds a complete `revenue.morph` for
    // readers to paste. Check that block as-is, so a doc edit cannot
    // break it silently.
    let doc = std::fs::read_to_string(repo_root().join("docs/developer-intro.md"))
        .expect("read developer intro");
    let section = doc
        .split("### The complete `revenue.morph`")
        .nth(1)
        .expect("complete-file section present");
    let fence = "```morph\n";
    let start = section.find(fence).expect("morph fence opens") + fence.len();
    let end = section[start..].find("```").expect("morph fence closes") + start;
    let tmp = temp_morph(&section[start..end]);

    let out = offline()
        .arg("check")
        .arg("-v")
        .arg(tmp.path())
        .output()
        .expect("morpholog check should run");
    assert!(
        out.status.success(),
        "tutorial's complete revenue.morph failed check; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The doc says the summary reports one derived claim; pin that too.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("derived claims: 1"),
        "tutorial promises `derived claims: 1`; got:\n{stdout}"
    );
}

#[test]
fn check_all_worked_examples_are_well_formed() {
    // Every worked example must parse and validate. The list is the
    // generated registry behind `all_programs()`, so a new example is
    // covered as soon as the build finds it.
    let examples = morpholog_examples::all_examples();
    assert!(!examples.is_empty(), "the registry discovered no examples");
    for example in examples {
        let path = repo_root().join("examples").join(example.rel_path);
        let out = offline()
            .arg("check")
            .arg(&path)
            .output()
            .expect("morpholog check should run");
        assert!(
            out.status.success(),
            "{} ({}) failed check; stderr:\n{}",
            example.name,
            path.display(),
            String::from_utf8_lossy(&out.stderr),
        );
    }
}

const LINT_TRIP: &str = r#"
program trip

predicate Decision(decision_id: Subject, doc: Subject)
    append only
predicate CurrentMandate(doc: Subject, mandate_id: Subject)
    current pointer by (doc)

invariant decisions_need_live_mandate:
    Decision(d, doc) implies CurrentMandate(doc, _)
"#;

// A lint is advisory by default: a hint on stderr, exit 0, silent stdout.
// The hint points at its invariant, here at 9:1.
#[test]
fn check_prints_a_located_hint_and_passes_without_strict() {
    let f = temp_morph(LINT_TRIP);
    let out = offline()
        .arg("check")
        .arg(f.path())
        .output()
        .expect("spawn morpholog");
    assert!(out.status.success(), "lints alone must not fail the check");
    assert!(out.stdout.is_empty(), "stdout stays silent");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        !stderr.contains('\u{1b}'),
        "no colour when stderr is not a terminal: {stderr:?}"
    );
    assert!(
        stderr.contains("hint:") && stderr.contains("decisions_need_live_mandate"),
        "got: {stderr}"
    );
    assert!(
        stderr.contains(":9:1") && stderr.contains("invariant decisions_need_live_mandate:"),
        "the hint carets the invariant's source line; got: {stderr}"
    );
}

// A re-match hint carets the statement that matches afresh, here 8:5, and
// --strict makes it an error.
#[test]
fn a_require_rematch_hint_points_at_the_second_match() {
    let f = temp_morph(
        "program contest

predicate RoundOpen(contest: Subject, round_id: Subject)
predicate Enrolled(contest: Subject, participant: Subject)

transformation enter(round_id):
    require RoundOpen(contest, round_id)
    require Enrolled(contest, actor)
",
    );
    let out = offline().arg("check").arg(f.path()).output().unwrap();
    assert!(out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("hint:") && stderr.contains(":8:5") && stderr.contains("`contest`"),
        "got: {stderr}"
    );
    let strict = offline()
        .arg("check")
        .arg(f.path())
        .arg("--strict")
        .output()
        .unwrap();
    assert!(!strict.status.success(), "--strict promotes it");
}

// A bind-only-to-retract hint carets the bind, here 8:5, spells the
// pattern form, and --strict makes it an error.
#[test]
fn a_bind_only_to_retract_hint_points_at_the_bind() {
    let f = temp_morph(
        "program rows

predicate Row(row: Subject, a: Decimal, b: Decimal, c: Decimal)
    unique by (row)

transformation drop_row(row):
    require present: Row(row: row, ..)
    bind the_row: Row(row, a, b, c)
    retract Row(row, a, b, c)
",
    );
    let out = offline().arg("check").arg(f.path()).output().unwrap();
    assert!(out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("hint:")
            && stderr.contains(":8:5")
            && stderr.contains("`retract Row(row: row, ..)`"),
        "got: {stderr}"
    );
    let strict = offline()
        .arg("check")
        .arg(f.path())
        .arg("--strict")
        .output()
        .unwrap();
    assert!(!strict.status.success(), "--strict promotes it");
}

// --strict promotes the same finding to an error and a failing exit.
#[test]
fn check_strict_promotes_the_hint_to_an_error() {
    let f = temp_morph(LINT_TRIP);
    let out = offline()
        .arg("check")
        .arg(f.path())
        .arg("--strict")
        .output()
        .expect("spawn morpholog");
    assert!(!out.status.success(), "--strict fails on a finding");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("error:") && stderr.contains("belongs in the admitting"),
        "got: {stderr}"
    );
}

// A validation error carets the declaration that contains it.
#[test]
fn check_validation_error_carets_the_declaration() {
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject)\n\
         invariant test: UndeclaredPred(x)\n",
    );
    let out = offline().arg("check").arg(tmp.path()).output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains(":3:1") && stderr.contains("invariant test: UndeclaredPred(x)"),
        "the error carets the invariant's source line; got: {stderr}"
    );
}

/// Run `check --json` and parse the stdout object.
fn check_json(path: &std::path::Path, strict: bool) -> (serde_json::Value, bool) {
    let mut cmd = offline();
    cmd.arg("check").arg("--json").arg(path);
    if strict {
        cmd.arg("--strict");
    }
    let out = cmd.output().expect("spawn morpholog");
    let payload: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout is one JSON object");
    (payload, out.status.success())
}

#[test]
fn check_json_clean_program_reports_no_diagnostics() {
    let (payload, ok) = check_json(
        &repo_root().join("examples/01_settlement_netting/netting.morph"),
        false,
    );
    assert!(ok);
    assert_eq!(payload["diagnostics"], serde_json::json!([]));
    assert!(
        payload["file"].as_str().unwrap().ends_with("netting.morph"),
        "got: {payload}"
    );
}

#[test]
fn check_json_validation_error_carries_line_and_column() {
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject)\n\
         invariant test: UndeclaredPred(x)\n",
    );
    let (payload, ok) = check_json(tmp.path(), false);
    assert!(!ok, "validation failure exits non-zero under --json too");
    let d = &payload["diagnostics"][0];
    assert_eq!(d["severity"], "error");
    assert_eq!(d["code"], "undeclared");
    assert_eq!(
        d["subject"],
        serde_json::json!({"kind": "invariant", "name": "test"})
    );
    assert_eq!(d["line"], 3);
    assert_eq!(d["column"], 1);
    assert!(
        d["message"]
            .as_str()
            .unwrap()
            .contains("undeclared predicate"),
        "got: {payload}"
    );
    let (start, end) = (
        d["start"].as_u64().unwrap() as usize,
        d["end"].as_u64().unwrap() as usize,
    );
    assert!(start < end, "byte span is well-formed: {payload}");
}

#[test]
fn check_json_lint_is_a_hint_and_strict_promotes_it() {
    let f = temp_morph(LINT_TRIP);
    let (payload, ok) = check_json(f.path(), false);
    assert!(ok, "a hint alone passes");
    let d = &payload["diagnostics"][0];
    assert_eq!(d["severity"], "hint");
    assert_eq!(d["line"], 9);

    let (payload, ok) = check_json(f.path(), true);
    assert!(!ok, "--strict fails on the same finding");
    let strict = &payload["diagnostics"][0];
    assert_eq!(strict["severity"], "error");
    assert_eq!(strict["code"], d["code"], "--strict changes only severity");
    assert_eq!(strict["subject"], d["subject"]);
}

#[test]
fn check_json_parse_error_is_reported_in_band() {
    let tmp = temp_morph("predicate Foo(x: Subject)\n");
    let (payload, ok) = check_json(tmp.path(), false);
    assert!(!ok);
    let diags = payload["diagnostics"].as_array().unwrap();
    assert!(!diags.is_empty(), "parse errors appear in the JSON");
    assert_eq!(diags[0]["severity"], "error");
    assert_eq!(diags[0]["code"], "syntax_error");
    assert!(diags[0].get("subject").is_none(), "{payload}");
}

/// The rule is generated, so the finding names the predicate whose clause implies it.
#[test]
fn check_json_names_the_predicate_behind_a_generated_rule() {
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject)\n    unique by (ghost)\n",
    );
    let (payload, ok) = check_json(tmp.path(), false);
    assert!(!ok);
    let d = &payload["diagnostics"][0];
    assert_eq!(d["code"], "discipline_unknown_field", "{payload}");
    assert_eq!(
        d["subject"],
        serde_json::json!({"kind": "predicate", "name": "Foo"})
    );
}

// A lint-clean programme is identical under --strict.
#[test]
fn check_strict_on_a_clean_program_exits_zero() {
    let out = offline()
        .arg("check")
        .arg(repo_root().join("examples/02_verified_revenue/verified_revenue.morph"))
        .arg("--strict")
        .output()
        .expect("spawn morpholog");
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
}

/// A reserved actor-policy name declared in a shape the runtime cannot
/// match is an error, not a hint: the restriction would silently never
/// apply, and the programme would look protected while protecting nothing.
const MISSHAPEN_POLICY: &str = "program p
predicate ActorAssertionRestricted(actor: Subject, note: Decimal)
predicate Thing(id: Subject)
transformation add(id):
    admit Thing(id)
";

#[test]
fn a_misshapen_actor_policy_declaration_is_refused_by_check() {
    let f = temp_morph(MISSHAPEN_POLICY);
    let out = offline()
        .args(["check", f.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success(), "check must refuse it");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("ActorAssertionRestricted") && stderr.contains("reserved"),
        "the refusal must name the predicate and why: {stderr}"
    );
}

#[test]
fn a_misshapen_actor_policy_declaration_is_refused_by_check_json() {
    // `check --json` is a separate path and must refuse too.
    let f = temp_morph(MISSHAPEN_POLICY);
    let out = offline()
        .args(["check", "--json", f.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success(), "check --json must refuse it");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let found = report["diagnostics"]
        .as_array()
        .expect("diagnostics array")
        .iter()
        .any(|d| {
            d["severity"] == "error"
                && d["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("ActorAssertionRestricted"))
        });
    assert!(found, "expected an error diagnostic naming it: {report}");
}

/// The kind names are reserved the same way: a wrong arity or a non-Subject
/// field is refused, by name.
#[test]
fn a_misshapen_actor_kind_declaration_is_refused_by_check() {
    for declaration in [
        "ActorKind(actor: Subject)",
        "ActorKind(actor: Subject, kind: Decimal)",
        "ActorKindAuthority(kind: Subject, login_role: Subject, note: Subject)",
        "ActorKindEnrolment(kind: Date, actor: Subject)",
    ] {
        let f = temp_morph(&format!(
            "program p\npredicate {declaration}\npredicate Thing(id: Subject)\n\
             transformation add(id):\n    admit Thing(id)\n"
        ));
        let out = offline()
            .args(["check", f.path().to_str().unwrap()])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let name = declaration.split('(').next().unwrap();
        assert!(!out.status.success(), "{declaration}: check must refuse it");
        assert!(
            stderr.contains(name) && stderr.contains("reserved"),
            "{declaration}: the refusal names it and why: {stderr}"
        );
    }
}

#[test]
fn a_well_shaped_actor_policy_declaration_passes() {
    // The acceptance side: the contract still admits what it promises.
    let f = temp_morph(
        "program p
predicate ActorAssertionRestricted(actor: Subject)
predicate ActorAssertionAuthority(actor: Subject, login_role: Subject)
predicate ActorKind(actor: Subject, kind: Subject)
predicate ActorKindAuthority(kind: Subject, login_role: Subject)
predicate ActorKindEnrolment(kind: Subject, actor: Subject)
predicate Thing(id: Subject)
transformation add(id):
    admit Thing(id)
",
    );
    let out = offline()
        .args(["check", f.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "the recognised shape must pass: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------
// `--against`: shared writers across programmes.
// ---------------------------------------------------------------

const SECURE_MORPH: &str = r#"program secure
predicate AuditSigningKey(key_id: Subject, purpose: Subject, public_key: Subject)
predicate KeyAdmin(person: Subject)
transformation register(key_id, purpose, public_key):
    require KeyAdmin(actor)
    admit AuditSigningKey(key_id, purpose, public_key)
"#;

const ROGUE_MORPH: &str = r#"program rogue
predicate AuditSigningKey(key_id: Subject, purpose: Subject, public_key: Subject)
transformation bring_own_key(key_id, purpose, public_key):
    admit AuditSigningKey(key_id, purpose, public_key)
"#;

const READER_MORPH: &str = r#"program reader
predicate AuditSigningKey(key_id: Subject, purpose: Subject, public_key: Subject)
predicate Seen(key_id: Subject)
transformation note(key_id):
    require AuditSigningKey(key_id, _, _)
    admit Seen(key_id)
"#;

/// The binary with no `DATABASE_URL`, which the suite's own environment
/// sets and a passing `check` remarks on.
fn offline() -> Command {
    let mut command = Command::new(bin());
    command.env_remove("DATABASE_URL");
    command
}

fn check_against(
    file: &std::path::Path,
    against: &[&std::path::Path],
    extra: &[&str],
) -> std::process::Output {
    let mut cmd = offline();
    cmd.arg("check").arg(file);
    for a in against {
        cmd.arg("--against").arg(a);
    }
    for e in extra {
        cmd.arg(e);
    }
    cmd.output().expect("spawn morpholog")
}

#[test]
fn against_reports_a_shared_writer_as_a_hint_on_the_local_transformation() {
    let secure = temp_morph(SECURE_MORPH);
    let rogue = temp_morph(ROGUE_MORPH);
    let out = check_against(secure.path(), &[rogue.path()], &[]);
    assert!(
        out.status.success(),
        "a hint keeps exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "stdout stays script-silent");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("hint:")
            && stderr.contains(&format!("against {}", rogue.path().display()))
            && stderr.contains("`bring_own_key`: ungated")
            && stderr.contains("`register` here also writes it and has an admission gate")
            && stderr.contains(":4:1"),
        "the finding names the other file and its ungated writer, anchored on `register`: {stderr}"
    );

    let out = check_against(secure.path(), &[rogue.path()], &["--strict"]);
    assert!(!out.status.success(), "--strict promotes the finding");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("error:"), "{stderr}");
}

#[test]
fn against_json_places_each_finding_in_the_file_it_points_into() {
    let secure = temp_morph(SECURE_MORPH);
    let rogue = temp_morph(ROGUE_MORPH);
    let out = check_against(secure.path(), &[rogue.path()], &["--json"]);
    assert!(out.status.success());
    let payload: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let diagnostics = payload["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1, "{payload}");
    assert_eq!(diagnostics[0]["severity"], "hint");
    assert_eq!(
        diagnostics[0]["line"], 4,
        "anchored on `register`: {payload}"
    );
    assert_eq!(
        diagnostics[0]["file"],
        secure.path().display().to_string(),
        "{payload}"
    );
    assert!(
        diagnostics[0]["message"]
            .as_str()
            .unwrap()
            .starts_with(&format!("against {}: ", rogue.path().display())),
        "{payload}"
    );

    // A broken --against file is an error naming the path, placed in that
    // file, which the finding's `file` names.
    let broken = temp_morph("program broken\npredicate P(x: Subject)\ninvariant t: Nope(x)\n");
    let out = check_against(secure.path(), &[broken.path()], &["--json"]);
    assert!(!out.status.success());
    let payload: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let d = &payload["diagnostics"].as_array().unwrap()[0];
    assert_eq!(d["severity"], "error");
    assert_eq!(d["file"], broken.path().display().to_string(), "{payload}");
    assert_eq!(d["line"], 3, "{payload}");
    assert!(
        d["message"]
            .as_str()
            .unwrap()
            .starts_with(&format!("against {}: ", broken.path().display())),
        "{payload}"
    );
}

#[test]
fn against_a_broken_file_carets_that_file_in_plain_mode() {
    let secure = temp_morph(SECURE_MORPH);
    let broken = temp_morph("program broken\npredicate P(x: Subject)\ninvariant t: Nope(x)\n");
    let out = check_against(secure.path(), &[broken.path()], &[]);
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    let broken_path = broken.path().display().to_string();
    assert!(
        stderr.contains(&format!("against {broken_path}"))
            && stderr.contains(&format!("{broken_path}:3:1"))
            && stderr.contains("invariant t: Nope(x)"),
        "the other file's own source and caret, named as the against file: {stderr}"
    );
}

/// Two programmes on one ledger that declare a predicate differently each
/// miss the other's claims. Caught with no database, before any exist.
#[test]
fn against_refuses_a_predicate_declared_with_other_fields() {
    let narrow = temp_morph(
        "program narrow\npredicate Limit(book: Subject, cap: Decimal)\n\
         transformation set(book, cap):\n    admit Limit(book, cap)\n",
    );
    let wide = temp_morph(
        "program wide\npredicate Limit(book: Subject, cap: Decimal, currency: Subject)\n\
         transformation set(book, cap, currency):\n    admit Limit(book, cap, currency)\n",
    );
    let out = check_against(narrow.path(), &[wide.path()], &["--json"]);
    assert!(!out.status.success(), "an error without --strict");
    let payload: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let conflict = payload["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["message"].as_str().unwrap().contains("declared"))
        .unwrap_or_else(|| panic!("{payload}"));
    assert_eq!(conflict["severity"], "error");
    assert_eq!(conflict["line"], 2, "on the local declaration: {payload}");
    assert!(
        conflict["message"].as_str().unwrap().contains(
            "predicate `Limit` is declared (book: Subject, cap: Decimal) here and \
             (book: Subject, cap: Decimal, currency: Subject) there"
        ),
        "{payload}"
    );

    // `Any` is a different contract from `Decimal`.
    let open = temp_morph(
        "program open\npredicate Limit(book: Subject, cap: Any)\n\
         transformation peek(book):\n    require Limit(book, _)\n    admit Limit(book, 1)\n",
    );
    let out = check_against(narrow.path(), &[open.path()], &[]);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        !out.status.success() && stderr.contains("(book: Subject, cap: Any) there"),
        "{stderr}"
    );

    // Two fields exchanged: the kinds agree, and each would read the
    // other's approver as the one who asked.
    let approvals = |fields: &str| {
        temp_morph(&format!(
            "program approvals\npredicate Approval(request: Subject, {fields})\n\
             transformation approve(request, a, b):\n    admit Approval(request, a, b)\n"
        ))
    };
    let one = approvals("approved_by: Subject, requested_by: Subject");
    let other = approvals("requested_by: Subject, approved_by: Subject");
    let out = check_against(one.path(), &[other.path()], &[]);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        !out.status.success() && stderr.contains("only one of them can commit here"),
        "{stderr}"
    );

    // Another name for the same position: nothing here can tell it from an
    // exchange under fresh names, so it is one too.
    let renamed = temp_morph(
        "program renamed\npredicate Limit(desk: Subject, ceiling: Decimal)\n\
         predicate Seen(desk: Subject)\n\
         transformation note(desk):\n    require Limit(desk, _)\n    admit Seen(desk)\n",
    );
    let out = check_against(narrow.path(), &[renamed.path()], &[]);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        !out.status.success() && stderr.contains("only one of them can commit here"),
        "{stderr}"
    );
}

/// `check` reads the database only when told to by flag: a shell's
/// `DATABASE_URL` is not enough, even one that leads nowhere. A check that
/// passes says so, on stderr, whatever goes to stdout.
#[test]
fn check_never_connects_through_the_environment_and_says_so() {
    let secure = temp_morph(SECURE_MORPH);
    let broken = temp_morph("program p\ninvariant test: Nowhere(x)\n");
    let check = |file: &std::path::Path, extra: &[&str]| {
        offline()
            .arg("check")
            .arg(file)
            .args(extra)
            .env("DATABASE_URL", "postgres:///no_such_database?port=1")
            .output()
            .unwrap()
    };
    let note =
        "note: not compared with a database; add --database-url \"$DATABASE_URL\" to do that\n";
    for extra in [&[][..], &["--json"], &["--strict"]] {
        let out = check(secure.path(), extra);
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stderr).unwrap(), note, "{extra:?}");
    }
    let json: serde_json::Value =
        serde_json::from_slice(&check(secure.path(), &["--json"]).stdout).unwrap();
    assert_eq!(json["diagnostics"], serde_json::json!([]));
    // Nobody reading stderr is no reason to fail.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let unread = offline()
        .arg("check")
        .arg(secure.path())
        .arg("--json")
        .env("DATABASE_URL", "postgres:///no_such_database?port=1")
        .stderr(writer)
        .output()
        .unwrap();
    assert_eq!(unread.status.code(), Some(0));
    assert!(serde_json::from_slice::<serde_json::Value>(&unread.stdout).is_ok());
    // A programme that fails has its own findings to read first.
    let failed = check(broken.path(), &[]);
    assert!(!failed.status.success());
    assert!(!String::from_utf8(failed.stderr).unwrap().contains("note:"));
}

/// The missing step is to declare the predicate a derived claim fills, so
/// the message names its fields. Its code is the one every undeclared name
/// has.
#[test]
fn a_derived_claim_with_no_predicate_names_the_fields_to_declare() {
    let file = temp_morph(
        "program totals\n\
         predicate Line(account: Subject, amount: Decimal)\n\
         derived Total(a):\n\
         \x20   over Line(a, _)\n\
         \x20   value q = sum(n | Line(a, n))\n",
    );
    let out = check_against(file.path(), &[], &["--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let finding = &report["diagnostics"][0];
    assert_eq!(finding["code"], "undeclared", "{report}");
    assert_eq!(
        finding["message"],
        "undeclared predicate `Total` referenced in derived claim `Total`; a derived claim needs \
         its predicate declared too, with these fields in this order: a, q"
    );
}

/// A key and a value may share a name, but no predicate can declare it
/// twice, so the message lists nothing it would then refuse.
#[test]
fn a_derived_claim_whose_names_repeat_is_not_told_to_declare_them() {
    let derived = "predicate Line(account: Subject, amount: Decimal)\n\
         derived Total(a):\n\
         \x20   over Line(a, _)\n\
         \x20   value a = sum(n | Line(a, n))\n";
    let file = temp_morph(&format!("program totals\n{derived}"));
    let out = check_against(file.path(), &[], &["--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["diagnostics"][0]["message"],
        "undeclared predicate `Total` referenced in derived claim `Total`"
    );
    // The key's field can be called something else.
    let file = temp_morph(&format!(
        "program totals\npredicate Total(account: Subject, a: Decimal)\n{derived}"
    ));
    assert!(check_against(file.path(), &[], &[]).status.success());
}

#[test]
fn against_a_reader_is_silent_and_against_itself_is_refused() {
    let secure = temp_morph(SECURE_MORPH);
    let reader = temp_morph(READER_MORPH);
    let out = check_against(secure.path(), &[reader.path()], &["--strict"]);
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "a reader is not a collision"
    );

    let out = check_against(secure.path(), &[secure.path()], &[]);
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("cannot collide with itself"), "{stderr}");

    // Under --json the refusal is still one object on stdout.
    let out = check_against(secure.path(), &[secure.path()], &["--json"]);
    assert!(!out.status.success());
    let payload: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let d = &payload["diagnostics"].as_array().unwrap()[0];
    assert_eq!(d["severity"], "error");
    assert!(
        d["message"]
            .as_str()
            .unwrap()
            .contains("cannot collide with itself")
            && d.get("line").is_none(),
        "{payload}"
    );
}

/// A rule that rounds a quantity by its own unit is valid, so every form
/// of `check` reports it, on the compiled route.
#[test]
fn rounding_a_quantity_by_its_unit_is_reported_as_compiled() {
    let tmp = temp_morph(
        "program roundq\n\
         predicate Lot(a: Subject, q: Decimal[MWh], step: Decimal[MWh], r: Decimal[MWh])\n\
         invariant rounded: Lot(a, q, step, r) implies round(q, step) = r\n\
         invariant thirds: Lot(a, q, step, r) implies round(q / 3, step) <= r\n\
         transformation book(a, q, step, r):\n    admit Lot(a, q, step, r)\n",
    );
    let check = |mode: &str| {
        let out = offline()
            .args(["check", mode])
            .arg(tmp.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{mode}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(check("--verbose").contains("  invariant checks: compiled\n"));
    let report: serde_json::Value = serde_json::from_str(&check("--json")).unwrap();
    let invariants = report["invariants"].as_array().unwrap();
    assert_eq!(invariants.len(), 2, "{report}");
    assert!(
        invariants.iter().all(|i| i["route"] == "compiled"),
        "{report}"
    );
}

/// The verdict line and refusal lines `check -v` prints, rebuilt from the
/// JSON routes alone.
fn verbose_lines_from_routes(invariants: &[serde_json::Value]) -> String {
    let refused: Vec<String> = invariants
        .iter()
        .filter(|i| i["route"] == "interpreted")
        .map(|i| {
            format!(
                "    {}: {}\n",
                i["name"].as_str().unwrap(),
                i["refusal"]["message"].as_str().unwrap()
            )
        })
        .collect();
    let compiled = invariants.len() - refused.len();
    let verdict = if refused.is_empty() {
        "  invariant checks: compiled\n".to_string()
    } else if compiled == 0 {
        "  invariant checks: interpreted\n".to_string()
    } else {
        format!(
            "  invariant checks: mixed, {compiled} compiled, {} interpreted\n",
            refused.len()
        )
    };
    let whole: Vec<String> = invariants
        .iter()
        .filter(|i| i["cases"]["kind"] == "whole")
        .map(|i| {
            format!(
                "    {}: {}\n",
                i["name"].as_str().unwrap(),
                i["cases"]["because"].as_str().unwrap()
            )
        })
        .collect();
    let cases = if whole.is_empty() {
        "  invariant cases: all bound\n".to_string()
    } else {
        format!("  invariant cases: {} may check whole\n", whole.len())
    };
    verdict + &refused.concat() + &cases + &whole.concat()
}

/// `check --json` and `check -v` report one plan. For every worked
/// example the JSON names each invariant in programme order, and the
/// verbose text is exactly what its routes imply.
#[test]
fn check_json_routes_agree_with_the_verbose_summary_for_every_worked_example() {
    let schema = offline()
        .args(["schema", "--result"])
        .output()
        .expect("morpholog schema should run");
    let schema: serde_json::Value = serde_json::from_slice(&schema.stdout).unwrap();
    let published_kinds = schema["$defs"]["check_refusal"]["properties"]["kind"]["enum"]
        .as_array()
        .expect("the result schema lists the refusal kinds")
        .clone();
    let (mut compiled_seen, mut mixed_seen) = (false, false);
    for example in morpholog_examples::all_examples() {
        let path = repo_root().join("examples").join(example.rel_path);
        let (payload, ok) = check_json(&path, false);
        assert!(ok, "{} failed check --json: {payload}", example.name);
        let invariants = payload["invariants"]
            .as_array()
            .unwrap_or_else(|| panic!("{}: no invariant routes: {payload}", example.name));
        let names: Vec<&str> = invariants
            .iter()
            .map(|i| i["name"].as_str().unwrap())
            .collect();
        let program = (example.program)();
        let declared: Vec<String> = program
            .invariants
            .iter()
            .map(|i| i.name.to_string())
            .collect();
        assert_eq!(names, declared, "{}: names or order differ", example.name);
        for refusal in invariants.iter().filter_map(|i| i.get("refusal")) {
            assert!(
                published_kinds.contains(&refusal["kind"]),
                "{}: kind {} is not in the published schema",
                example.name,
                refusal["kind"]
            );
        }

        let out = offline()
            .arg("check")
            .arg("--verbose")
            .arg(&path)
            .output()
            .expect("morpholog check should run");
        let stdout = String::from_utf8_lossy(&out.stdout);
        // The body reads that follow are not in the JSON report.
        let tail = stdout
            .find("  invariant checks: ")
            .map(|at| &stdout[at..])
            .and_then(|tail| tail.find("  body read plan: ").map(|end| &tail[..end]))
            .unwrap_or_else(|| panic!("{}: no verdict in: {stdout}", example.name));
        assert_eq!(
            tail,
            verbose_lines_from_routes(invariants),
            "{}: check -v and check --json disagree",
            example.name
        );
        compiled_seen |= tail.starts_with("  invariant checks: compiled");
        mixed_seen |= tail.starts_with("  invariant checks: mixed");
    }
    assert!(
        compiled_seen && mixed_seen,
        "the gallery no longer exercises both a compiled and a mixed plan"
    );
}

/// A mixed programme: each invariant in order, the compiled one without a
/// refusal, the interpreted one with its kind and the verbose message.
#[test]
fn check_json_names_each_invariants_route_and_refusal() {
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject)\n\
         predicate Amount(x: Subject, v: Decimal)\n\
         invariant sticky: pre(Foo(x)) implies Foo(x)\n\
         invariant small: forall a in Amount(x, v): v <= 10\n\
         transformation t(x):\n    admit Foo(x)\n",
    );
    let (payload, ok) = check_json(tmp.path(), false);
    assert!(ok, "{payload}");
    let invariants = payload["invariants"].as_array().unwrap();
    assert_eq!(invariants.len(), 2, "{payload}");
    assert_eq!(invariants[0]["name"], "sticky");
    assert_eq!(invariants[0]["route"], "interpreted");
    assert_eq!(invariants[0]["refusal"]["kind"], "construct");
    assert!(
        invariants[0]["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("`pre`"),
        "{payload}"
    );
    assert_eq!(
        invariants[1],
        serde_json::json!({"cases": {"kind": "bound"}, "name": "small", "route": "compiled"})
    );
}

/// No invariants is a plan with nothing in it, not a missing plan; a
/// parse or validation failure leaves no plan at all.
#[test]
fn check_json_distinguishes_an_empty_plan_from_no_plan() {
    let empty = temp_morph("program demo\npredicate Foo(x: Subject)\n");
    let (payload, ok) = check_json(empty.path(), false);
    assert!(ok, "{payload}");
    assert_eq!(payload["invariants"], serde_json::json!([]));

    let unparsed = temp_morph("predicate Foo(x: Subject)\n");
    let (payload, ok) = check_json(unparsed.path(), false);
    assert!(!ok);
    assert!(payload.get("invariants").is_none(), "{payload}");

    let invalid = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject)\n\
         invariant test: UndeclaredPred(x)\n",
    );
    let (payload, ok) = check_json(invalid.path(), false);
    assert!(!ok);
    assert!(payload.get("invariants").is_none(), "{payload}");
}

/// A run that fails on a promoted lint still had a programme to plan,
/// so the report carries it.
#[test]
fn check_json_keeps_the_plan_when_strict_fails_the_run() {
    let f = temp_morph(LINT_TRIP);
    let (payload, ok) = check_json(f.path(), true);
    assert!(!ok, "--strict fails on the lint");
    assert!(
        payload["invariants"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "{payload}"
    );
}

/// An `--against` programme that fails its own floor fails the run, but
/// the checked file was still planned.
#[test]
fn check_json_keeps_the_plan_when_an_against_file_fails_the_run() {
    let checked = temp_morph(LINT_TRIP);
    let broken = temp_morph("predicate Foo(x: Subject)\n");
    let out = offline()
        .arg("check")
        .arg("--json")
        .arg(checked.path())
        .arg("--against")
        .arg(broken.path())
        .output()
        .expect("spawn morpholog");
    assert!(
        !out.status.success(),
        "a broken --against file fails the run"
    );
    let payload: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        payload["invariants"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "{payload}"
    );
}

/// The name the generator refuses is hinted at `check`, before anything
/// is hashed or provisioned; `--strict` makes it the error it will be.
#[test]
fn check_hints_a_name_the_python_client_would_refuse() {
    let f = temp_morph(
        "program refusals\n\
         predicate Keyword(id: Subject, class: Decimal)\n\
         transformation t(id, class):\n    admit Keyword(id, class)\n",
    );
    let out = offline()
        .arg("check")
        .arg(f.path())
        .output()
        .expect("morpholog check should run");
    assert!(out.status.success(), "a hint passes the check");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("hint:")
            && stderr.contains("`class` (a field of predicate `Keyword`)")
            && stderr.contains("`generate python-client` refuses"),
        "{stderr}"
    );
    let strict = offline()
        .args(["check", "--strict"])
        .arg(f.path())
        .output()
        .expect("morpholog check should run");
    assert!(!strict.status.success(), "--strict promotes the hint");
}

/// The report says which cases admission checks beside where it checks
/// them, and the two are independent: a compiled rule can be whole.
#[test]
fn check_json_reports_the_cases_beside_the_route() {
    let tmp = temp_morph(
        "program demo\n\
         predicate Foo(x: Subject)\n\
         predicate Open(o: Subject)\n\
         predicate Amount(x: Subject, v: Decimal)\n\
         invariant cap: Amount(x, v) implies v <= 10\n\
         invariant while_open: Foo(x) and Open(_) implies Amount(x, _)\n\
         invariant sticky: pre(Foo(x)) implies Foo(x)\n\
         transformation t(x):\n    admit Foo(x)\n",
    );
    let (payload, ok) = check_json(tmp.path(), false);
    assert!(ok, "got: {payload}");
    let rows: Vec<(String, String, serde_json::Value)> = payload["invariants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["name"].as_str().unwrap().to_string(),
                i["route"].as_str().unwrap().to_string(),
                i["cases"].clone(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                "cap".to_string(),
                "compiled".to_string(),
                serde_json::json!({ "kind": "bound" })
            ),
            (
                "while_open".to_string(),
                "compiled".to_string(),
                serde_json::json!({ "because": "`Open` binds no case variable", "kind": "whole" })
            ),
            (
                "sticky".to_string(),
                "interpreted".to_string(),
                serde_json::json!({ "because": "`pre`", "kind": "whole" })
            ),
        ],
        "got: {payload}"
    );
}

/// A rule over a condition that calls itself is checked whole and by the
/// kernel, and the report names the call for both, whether the rule
/// calls the condition itself or reaches it through another.
#[test]
fn check_json_names_a_condition_that_calls_itself() {
    let tmp = temp_morph(
        "program tree
predicate Parent(part: Subject, parent: Subject)
predicate Filled(line_part: Subject, item_part: Subject)
define descends_from(part, ancestor):
    Parent(part, ancestor) or (Parent(part, between) and descends_from(between, ancestor))
define fits(item_part, line_part):
    item_part = line_part or descends_from(item_part, line_part)
invariant no_loop:
    Parent(p, _) implies not descends_from(p, p)
invariant still_fits:
    Filled(l, i) implies fits(i, l)
transformation link(part, parent):
    admit Parent(part, parent)
transformation fill(l, i):
    require fits(i, l)
    admit Filled(l, i)
",
    );
    let (payload, ok) = check_json(tmp.path(), false);
    assert!(ok, "got: {payload}");
    for (row, name) in payload["invariants"]
        .as_array()
        .unwrap()
        .iter()
        .zip(["no_loop", "still_fits"])
    {
        assert_eq!(row["name"], name, "got: {payload}");
        assert_eq!(row["route"], "interpreted", "got: {payload}");
        assert_eq!(row["refusal"]["kind"], "construct", "got: {payload}");
        assert_eq!(
            row["refusal"]["message"],
            "`a definition that calls itself` is outside the compiled fragment",
            "got: {payload}"
        );
        assert_eq!(
            row["cases"],
            serde_json::json!({ "because": "`descends_from` calls itself", "kind": "whole" }),
            "got: {payload}"
        );
    }
}

/// The undercount hint carets the rule that holds the sum and names the
/// wildcarded parameter; `--strict` makes it an error.
#[test]
fn a_wildcarded_call_under_a_sum_is_hinted_at_its_rule() {
    let f = temp_morph(
        "program collapse

predicate Alloc(allocation: Subject, item: Subject, q: Decimal)
predicate Stock(item: Subject, on_hand: Decimal)

define alloc(allocation, item, q):
    Alloc(allocation, item, q)

transformation allocate(allocation, item, q):
    require within: sum(x | alloc(_, item, x)) + q <= value Stock(item, _)
    admit Alloc(allocation, item, q)
",
    );
    let out = offline().arg("check").arg(f.path()).output().unwrap();
    assert!(out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("hint:")
            && stderr.contains("called with `_` for `allocation`")
            && stderr.contains(":9:1"),
        "got: {stderr}"
    );
    let strict = offline()
        .arg("check")
        .arg(f.path())
        .arg("--strict")
        .output()
        .unwrap();
    assert!(!strict.status.success(), "--strict promotes it");
}

/// A name two sides of a rule only seem to share is hinted at the rule,
/// under a stable code, and `--strict` refuses it.
#[test]
fn a_split_name_is_a_hint_at_its_rule_and_an_error_under_strict() {
    let f = temp_morph(
        "program orders

predicate Paid(order: Subject)
predicate Shipped(order: Subject)

invariant shipped_is_paid:
    not Paid(o) implies not Shipped(o)

transformation ship(o):
    admit Paid(o)
    admit Shipped(o)
",
    );
    let run = |flag: &str| {
        let out = offline().arg("check").arg(f.path()).arg(flag).output();
        let out = out.unwrap();
        let shown = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        (out.status.success(), shown)
    };
    let (passes, json) = run("--json");
    assert!(
        passes && json.contains("\"name_not_shared\"") && json.contains("\"hint\""),
        "got: {json}"
    );
    let (passes, strict) = run("--strict");
    assert!(
        !passes && strict.contains("write `Shipped(o) implies Paid(o)`") && strict.contains(":6:1"),
        "got: {strict}"
    );
}

/// A wildcarded call that only tests rows a claim pattern supplies
/// collapses nothing, so `--strict` has nothing to refuse.
#[test]
fn a_wildcarded_call_that_only_tests_a_row_passes_strict() {
    let f = temp_morph(
        "program filter

predicate Alloc(allocation: Subject, item: Subject, q: Decimal)
predicate Perm(grant: Subject, item: Subject)
predicate Stock(item: Subject, on_hand: Decimal)

define permitted(grant, item):
    Perm(grant, item)

transformation allocate(allocation, item, q):
    require within: sum(x | Alloc(_, item, x) and permitted(_, item)) + q <= value Stock(item, _)
    admit Alloc(allocation, item, q)

transformation receive(item, on_hand):
    admit Stock(item, on_hand)

transformation permit(grant, item):
    admit Perm(grant, item)
",
    );
    let strict = offline()
        .arg("check")
        .arg(f.path())
        .arg("--strict")
        .output()
        .unwrap();
    assert!(
        strict.status.success(),
        "got: {}",
        String::from_utf8_lossy(&strict.stderr)
    );
}

/// The overcount hint carets the rule that holds the sum and names the
/// `or`; `--strict` makes it an error.
#[test]
fn an_overlapping_or_under_a_sum_is_hinted_at_its_rule() {
    let f = temp_morph(
        "program overcount

predicate Amount(x: Subject, q: Decimal)
predicate Cap(x: Subject, most: Decimal)

transformation note(x, q):
    require within: sum(a | Amount(x, a) and (a > 0 or a < 10)) + q <= value Cap(x, _)
    admit Amount(x, q)
",
    );
    let out = offline().arg("check").arg(f.path()).output().unwrap();
    assert!(out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("hint:")
            && stderr.contains("sums over `(a > 0) or (a < 10)`")
            && stderr.contains(":6:1"),
        "got: {stderr}"
    );
    let strict = offline()
        .arg("check")
        .arg(f.path())
        .arg("--strict")
        .output()
        .unwrap();
    assert!(!strict.status.success(), "--strict promotes it");
}

#[test]
fn check_passes_an_antecedent_that_calls_a_definition_calling_itself_through_an_or() {
    // The governing-selection hint walks antecedents through definitions.
    // It once forgot, at every `or`, which definitions it had entered, and
    // overflowed its stack on this programme.
    let tmp = temp_morph(
        "program closure\n\
         predicate Parent(l: Subject, p: Subject)\n\
         predicate Above(l: Subject, a: Subject)\n\
         define below(l, a):\n    Parent(l, a) or (Parent(l, m) and below(m, a))\n\
         invariant tree_in_closure:\n    below(l, a) implies Above(l, a)\n\
         transformation link(l, p):\n    admit Parent(l, p)\n    admit Above(l, p)\n",
    );

    let out = offline()
        .args(["check", "--strict"])
        .arg(tmp.path())
        .output()
        .expect("morpholog check should run");
    assert!(
        out.status.success(),
        "expected exit 0, got {:?}; stderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty() && out.stderr.is_empty(),
        "expected a silent check; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The ordering rule of an exchange's book: by price, then by an instant.
/// A decimal `<` on the instants sat in one branch of an `or` inside a
/// definition, and `check` let it through; the first decision then failed
/// on it (#907). An `or` keeps no kind for what one branch alone refines,
/// but the caller's argument is a timestamp the branch can only refuse.
const ORDERING: &str = "program ts\n\
     predicate Order(order: Subject, price: Decimal, at: Timestamp)\n\
     predicate First(order: Subject)\n\
     define earlier(p, s, p2, s2):\n    p < p2 or WHEN\n\
     transformation mark(o, p):\n    bind Order(o, a, s)\n    bind Order(p, a2, s2)\n    \
     require first: earlier(a2, s2, a, s)\n    admit First(o)\n";

fn check_ordering(when: &str) -> std::process::Output {
    let tmp = temp_morph(&ORDERING.replace("WHEN", when));
    offline()
        .arg("check")
        .arg(tmp.path())
        .output()
        .expect("morpholog check should run")
}

#[test]
fn check_refuses_a_decimal_comparison_of_instants_in_one_branch_of_an_or() {
    for when in ["s < s2", "(p = p2 and s < s2)"] {
        let out = check_ordering(when);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{when}: check passed");
        assert!(
            stderr.contains("first constrained to Timestamp but later used as Decimal"),
            "{when}: {stderr}"
        );
    }
}

#[test]
fn check_accepts_an_or_whose_branches_order_decimals_and_instants_each_their_way() {
    for when in ["s strictly_before s2", "(p = p2 and s strictly_before s2)"] {
        let out = check_ordering(when);
        assert!(
            out.status.success(),
            "{when}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// A running total in a fixed order, and an `exists` asking whether
/// anything comes first in one, is named where it is written, with the
/// order, so an edit that makes it ineligible shows. Eligibility is
/// read from the text: a call whose bindings or values do not fit still
/// takes the direct path. A sum with no order condition is not listed,
/// and a programme with none prints no such section.
#[test]
fn check_verbose_names_the_running_totals_it_answers_from_one_sorted_group() {
    const SOURCE: &str = "program walk\n\
         predicate Resting(order: Subject, side: Subject, price: Decimal, seq: Decimal, qty: Decimal)\n\
         predicate Want(want: Subject, rank: Decimal, qty: Decimal)\n\
         predicate Seen(order: Subject, ahead: Decimal)\n\
         define before(side, p, s, p2, s2):\n    \
         (side = #buy and p < p2) or (side = #sell and p > p2) or (p = p2 and s < s2)\n\
         define ahead_of(side, p, s) = (sum(q2 | Resting(r2, side, p2, s2, q2) and before(side, p2, s2, p, s)))\n\
         define everything(side) = (sum(q | Resting(_, side, _, _, q)))\n\
         define first_in_walk(side, p, s):\n    \
         not (exists r2: Resting(r2, side, p2, s2, _) and before(side, p2, s2, p, s))\n\
         transformation walk(side):\n    \
         for Resting(r, side, p, s, q):\n        \
         let ahead = ahead_of(side, p, s)\n        \
         let wanted = sum(w | Want(_, k, w) and k < q)\n        \
         let all = everything(side)\n        \
         let total = ahead + wanted + all\n        \
         if first_in_walk(side, p, s):\n            \
         admit Seen(r, total)\n";
    let tmp = temp_morph(SOURCE);
    let out = offline()
        .args(["check", "--verbose"])
        .arg(tmp.path())
        .output()
        .expect("morpholog check should run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.ends_with(
            "  eligible ordered sums and tests:\n    \
             definition ahead_of: a guarded order\n    \
             definition first_in_walk: exists, a guarded order\n    \
             transformation walk: one comparison\n"
        ),
        "got: {stdout}"
    );
}

/// `check -v` prints the shape of the work over a grid: the most points
/// the grid's bound allows, and the distinct aggregates each point
/// reaches. A figure a `let` copies counts once, since one
/// evaluation computes identical copies once. One definition called with
/// two different arguments counts twice, and a grid inside a grid
/// multiplies. A rule with no grid adds no section.
#[test]
fn check_verbose_prints_what_a_grid_can_cost() {
    let verbose = |path: &std::path::Path| {
        let out = offline()
            .args(["check", "--verbose"])
            .arg(path)
            .output()
            .expect("morpholog check should run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let example =
        verbose(&repo_root().join("examples/23_delivery_hour_limits/delivery_hour_limits.morph"));
    assert!(
        example.ends_with(
            "  grid costs:\n    \
             transformation `capture`, statement 7 `hour_within_limit`: up to 745 points x 1 sum over Trade\n    \
             transformation `capture_day`, statement 7 `hour_within_limit`: up to 26 points x 1 sum over Trade\n"
        ),
        "got: {example}"
    );

    const HEAD: &str = "program grid_costs\n\
        predicate Trade(book: Subject, trade: Subject, mw: Decimal, starts_at: Timestamp, ends_at: Timestamp)\n\
        predicate Limit(book: Subject, cap_mw: Decimal)\n\
        define position_at(book, h) = (sum(m | Trade(book, _, m, s, e) and s at_or_before h and h strictly_before e))\n";
    let grids = temp_morph(&format!(
        "{HEAD}define three_times(book, h, cap):\n    \
         let p = (position_at(book, h))\n    \
         p + p + p <= cap\n\
         transformation copies(book, trade, mw, starts_at, ends_at):\n    \
         bind Limit(book, cap_mw)\n    \
         require ends_at - starts_at no_longer_than duration(PT744H)\n    \
         let hours = periods(starts_at, ends_at, duration(PT1H))\n    \
         require copied: forall h in hours: three_times(book, h, cap_mw)\n    \
         require two_books: forall h in hours: position_at(book, h) + position_at(trade, h) <= cap_mw\n    \
         for q in periods(starts_at, ends_at, duration(PT15M)):\n        \
         require forall h in hours: max(m | Trade(book, _, m, q, _)) + position_at(book, h) <= cap_mw\n    \
         admit Trade(book, trade, mw, starts_at, ends_at)\n"
    ));
    let grids = verbose(grids.path());
    assert!(
        grids.ends_with(
            "  grid costs:\n    \
             transformation `copies`, statement 4 `copied`: up to 745 points x 1 sum over Trade\n    \
             transformation `copies`, statement 5 `two_books`: up to 745 points x 2 sums over Trade\n    \
             transformation `copies`, statement 6: up to 2977 x 745 points x 1 sum and 1 max over Trade\n"
        ),
        "got: {grids}"
    );

    let plain = temp_morph(&format!(
        "{HEAD}transformation plain(book, trade, mw, starts_at, ends_at):\n    \
         bind Limit(book, cap_mw)\n    \
         require position_at(book, starts_at) + mw <= cap_mw\n    \
         admit Trade(book, trade, mw, starts_at, ends_at)\n"
    ));
    let plain = verbose(plain.path());
    assert!(!plain.contains("grid costs"), "got: {plain}");
}

/// The grid's size never comes out smaller than the bound that holds. A
/// tighter bound inside an `if` holds only on that branch, so the largest
/// bound naming the window counts. A window bound written through a
/// `let` alias is not read, so that grid's size is unknown rather than
/// taken from a bound that may not hold. Two grids one sum ranges over
/// multiply, and an `exists` over a grid counts its points. A grid name
/// two branches each bind with a `let` has an unknown size, since each
/// branch's grid differs.
#[test]
fn check_verbose_grid_costs_never_understate_the_points() {
    let costs = |body: &str| {
        let tmp = temp_morph(&format!(
            "program grid_bounds\n\
             predicate Trade(book: Subject, mw: Decimal, starts_at: Timestamp, ends_at: Timestamp)\n\
             transformation t(book, mw, starts_at, ends_at, short: Bool):\n\
             {body}    \
             admit Trade(book, mw, starts_at, ends_at)\n"
        ));
        let out = offline()
            .args(["check", "--verbose"])
            .arg(tmp.path())
            .output()
            .expect("morpholog check should run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        stdout
            .split_once("  grid costs:\n")
            .map(|(_, costs)| costs.to_string())
            .unwrap_or_else(|| panic!("no grid costs in: {stdout}"))
    };
    const POSITION: &str =
        "sum(m | Trade(book, m, s, e) and s at_or_before h and h strictly_before e)";

    assert_eq!(
        costs(&format!(
            "    if short = true:\n        \
             require ends_at - starts_at no_longer_than duration(PT1H)\n    \
             require ends_at - starts_at no_longer_than duration(PT744H)\n    \
             let hours = periods(starts_at, ends_at, duration(PT1H))\n    \
             require forall h in hours: {POSITION} <= 10\n"
        )),
        "    transformation `t`, statement 4: up to 745 points x 1 sum over Trade\n"
    );
    assert_eq!(
        costs(&format!(
            "    let from = starts_at\n    \
             require ends_at - from no_longer_than duration(PT744H)\n    \
             if short = true:\n        \
             require ends_at - starts_at no_longer_than duration(PT1H)\n    \
             let hours = periods(starts_at, ends_at, duration(PT1H))\n    \
             require forall h in hours: {POSITION} <= 10\n"
        )),
        "    transformation `t`, statement 5: up to an unknown number of points x 1 sum over Trade\n"
    );
    assert_eq!(
        costs(
            "    require ends_at - starts_at no_longer_than duration(PT24H)\n    \
             let hours = periods(starts_at, ends_at, duration(PT1H))\n    \
             let quarters = periods(starts_at, ends_at, duration(PT15M))\n    \
             require sum(sum(m | Trade(book, m, h, q)) | h in hours and q in quarters) <= 10\n    \
             require not (exists h: h in hours and not (sum(m | Trade(book, m, h, _)) <= 10))\n"
        ),
        "    transformation `t`, statement 4: up to 25 x 97 points x 1 sum over Trade\n    \
         transformation `t`, statement 5: up to 25 points x 1 sum over Trade\n"
    );
    assert_eq!(
        costs(&format!(
            "    require ends_at - starts_at no_longer_than duration(PT24H)\n    \
             if short = true:\n        \
             let grid = periods(starts_at, ends_at, duration(PT1H))\n        \
             require forall h in grid: {POSITION} <= 10\n    \
             else:\n        \
             let grid = periods(starts_at, ends_at, duration(PT15M))\n        \
             require forall h in grid: {POSITION} <= 10\n"
        )),
        "    transformation `t`, statement 2: up to an unknown number of points x 1 sum over Trade\n    \
         transformation `t`, statement 2: up to an unknown number of points x 1 sum over Trade\n"
    );
}

/// A definition whose body uses a parameter before it binds it needs that
/// argument from its caller. Evaluation has no value for it otherwise, so
/// `check` refuses the call, however the use is written; a caller that binds
/// the argument first is accepted (#987).
#[test]
fn check_refuses_a_call_that_leaves_free_a_parameter_its_body_uses_first() {
    const HEAD: &str = "program p\n\n\
        predicate Num(x: Subject, n: Decimal)\npredicate Edge(a: Subject, b: Subject)\n\
        predicate Ok(x: Subject)\n\n\
        define total(z) = (sum(n | Num(z, n)))\n\n\
        define busy(p):\n    10 < total(p) and Ok(p)\n\n\
        define outer(q):\n    busy(q)\n\n\
        define big(n):\n    10 < n and Num(_, n)\n\n\
        define up(a, b):\n    10 < total(a) and Edge(a, b) or Edge(a, m) and up(m, b)\n\n\
        define down(a, b):\n    10 < total(a) and Edge(a, b) or Edge(a, m) and down(b, m)\n\n\
        define turn(a, b, c):\n    10 < total(a) and Edge(a, b) and Edge(b, c) \
        or Edge(a, m) and Edge(m, k) and turn(b, c, k)\n\n";
    let refused = [
        ("busy(f) and Ok(f) implies Ok(f)", "f"),
        ("outer(f) and Ok(f) implies Ok(f)", "f"),
        ("big(m) implies Ok(#one)", "m"),
        ("big(_) implies Ok(#one)", "n"),
        ("up(f, g) implies Ok(g)", "f"),
        ("Ok(f) and down(f, g) implies Ok(g)", "g"),
        ("Ok(g) implies sum(1 | busy(f)) = 0", "f"),
        ("Ok(a) and Ok(b) and turn(a, b, c) implies Ok(c)", "c"),
    ];
    for (body, name) in refused {
        let tmp = temp_morph(&format!("{HEAD}invariant r:\n    {body}\n"));
        let (payload, ok) = check_json(tmp.path(), false);
        assert!(!ok, "refused:\n{body}\n{payload}");
        let d = &payload["diagnostics"][0];
        assert_eq!(d["code"], "unbound_variable", "{body}\n{payload}");
        let message = d["message"].as_str().unwrap();
        assert!(message.contains(&format!("`{name}`")), "{body}\n{message}");
    }
    for body in [
        "Ok(f) and busy(f) implies Ok(f)",
        "Ok(f) and outer(f) implies Ok(f)",
        "Num(_, m) and big(m) implies Ok(#one)",
        "Ok(f) and up(f, g) implies Ok(g)",
        "Ok(f) and Ok(g) and down(f, g) implies Ok(g)",
        "Ok(a) and Ok(b) and Ok(c) and turn(a, b, c) implies Ok(c)",
        "Ok(f) implies not busy(f)",
        "busy(#one) implies Ok(#one)",
    ] {
        let tmp = temp_morph(&format!("{HEAD}invariant r:\n    {body}\n"));
        let (payload, ok) = check_json(tmp.path(), false);
        assert!(ok, "accepted:\n{body}\n{payload}");
    }
}

/// A `require` says what kind a parameter is, though its matches do not
/// export. An equality between two kinds it settled can never hold, so
/// `check` refuses it. A later line may not contradict the kind either, and
/// a parameter's kind is free while nothing but an equality has used it
/// (#988).
#[test]
fn check_refuses_an_equality_between_kinds_an_earlier_require_settled() {
    const HEAD: &str = "program p\n\n\
        predicate Old(day: Date, txt: Subject)\npredicate Reading(day: Date, gbp: Decimal)\n\n\
        transformation t(day, a, b):\n";
    for (body, code) in [
        (
            "    require Old(day, a)\n    require Reading(day, b)\n    require a = b\n",
            "equality_kind_mismatch",
        ),
        (
            "    require Old(day, a)\n    require not Reading(day, b)\n    require a != b\n",
            "equality_kind_mismatch",
        ),
        (
            "    require Old(day, a)\n    admit Reading(day, a)\n    emit Seen(b)\n",
            "variable_kind_conflict",
        ),
    ] {
        let tmp = temp_morph(&format!(
            "{}{body}",
            HEAD.replace(
                "\n\ntransformation",
                "\nintent Seen(b: Any)\n\ntransformation"
            )
        ));
        let (payload, ok) = check_json(tmp.path(), false);
        assert!(!ok, "refused:\n{body}\n{payload}");
        assert_eq!(payload["diagnostics"][0]["code"], code, "{body}\n{payload}");
    }
    for body in [
        "    require Old(day, a)\n    require Old(day, b)\n    require a = b\n",
        "    require a = b\n    require Old(day, _)\n",
        "    require Old(day, x)\n    require Reading(day, x)\n    require a = b\n",
    ] {
        let tmp = temp_morph(&format!("{HEAD}{body}"));
        let (payload, ok) = check_json(tmp.path(), false);
        assert!(ok, "accepted:\n{body}\n{payload}");
    }
}

/// A quantifier whose name already has a value is matched against that
/// value instead of ranging, so a `forall` over a list that lacks it
/// passes having looked at nothing (#996). Each is refused, whatever gave
/// the name its value, and the same text under a name of its own is not.
#[test]
fn check_refuses_a_quantifier_over_a_name_already_in_use() {
    const HEAD: &str = "program p\n\n\
        predicate Approved(person: Subject)\npredicate Paid(person: Subject)\n\
        predicate Slot(at: Timestamp)\n\n";
    for (body, quantifier) in [
        (
            "transformation pay(x, others):\n    require forall x in others: Approved(x)\n    admit Paid(x)\n",
            "forall",
        ),
        (
            "transformation pay(y, others):\n    bind Approved(x)\n    require forall x in others: Paid(x)\n    admit Paid(y)\n",
            "forall",
        ),
        (
            "transformation pay(others):\n    for x in others:\n        require forall x in others: Approved(x)\n        admit Paid(x)\n",
            "forall",
        ),
        (
            "transformation pay(x):\n    require forall x in Approved(x): Paid(x)\n    admit Paid(x)\n",
            "forall",
        ),
        (
            "transformation pay(x):\n    require not (exists x: Approved(x))\n    admit Paid(x)\n",
            "exists",
        ),
        (
            "transformation pay(p, others):\n    require forall x in others: (exists x: Approved(x))\n    admit Paid(p)\n",
            "exists",
        ),
        (
            "define all_of(x, others): (forall x in others: Approved(x)) and Paid(x)\n",
            "forall",
        ),
        (
            "invariant r:\n    Paid(x) implies not (exists x: Approved(x))\n",
            "exists",
        ),
        // A name only some branches of an `or` give a value.
        (
            "invariant r:\n    Paid(y) implies ((Paid(x) or Approved(y)) and (exists x: Approved(x)))\n",
            "exists",
        ),
        (
            "invariant r:\n    Slot(x) implies (forall x in periods(x, x, duration(PT1H)): Slot(x))\n",
            "forall",
        ),
    ] {
        let tmp = temp_morph(&format!("{HEAD}{body}"));
        let (payload, ok) = check_json(tmp.path(), false);
        assert!(!ok, "refused:\n{body}\n{payload}");
        let found = payload["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["code"] == "quantifier_name_in_use")
            .unwrap_or_else(|| panic!("{body}\n{payload}"));
        let message = found["message"].as_str().unwrap();
        assert!(message.contains(&format!("`{quantifier} x`")), "{message}");
    }
    for body in [
        "transformation pay(x, others):\n    require forall y in others: Approved(y)\n    admit Paid(x)\n",
        "transformation pay(x, others):\n    require x in others and Approved(x)\n    admit Paid(x)\n",
        // One name in two gates of its own is two names.
        "transformation pay(p, others):\n    require forall x in others: Approved(x)\n    \
         require exists x: Paid(x)\n    admit Paid(p)\n",
        "invariant r:\n    (exists x: Approved(x)) implies (exists x: Paid(x))\n\n\
         transformation pay(x):\n    admit Paid(x)\n    admit Approved(x)\n",
    ] {
        let tmp = temp_morph(&format!("{HEAD}{body}"));
        let (payload, ok) = check_json(tmp.path(), false);
        assert!(ok, "allowed:\n{body}\n{payload}");
    }
}

/// `xor` asks its sides again together, with what the first asking bound, so
/// a side that binds a name could let both hold. `check` refuses it wherever
/// it stands, however little of the side binds the name, and through a call.
/// Names bound before, closed off inside, or written `_` are fine (#1095).
#[test]
fn check_refuses_a_xor_whose_side_binds_a_name() {
    const HEAD: &str = "program p\n\n\
        predicate Order(o: Subject)\npredicate Paid(o: Subject)\n\
        predicate Shipped(o: Subject)\npredicate Line(o: Subject, q: Decimal)\n\
        predicate Next(a: Subject, b: Subject)\n\n\
        define one(a):\n    Paid(a) xor Shipped(a)\n\n\
        define half(a):\n    not Shipped(a) xor Paid(a)\n\n\
        define outer(b):\n    one(b)\n\n\
        define after(a, b):\n    Next(a, b) and (Paid(b) xor Shipped(b))\n\n\
        define paid(a):\n    Paid(a)\n\n\
        define reach(a, b):\n    (Paid(a) xor Shipped(a)) and Next(a, b) \
        or Next(a, m) and reach(m, b)\n\n\
        define turn(a, b):\n    (Paid(a) xor Shipped(a)) and Next(a, b) \
        or Next(a, m) and turn(b, m)\n\n";
    let refused = [
        ("invariant r:\n    Paid(o) xor Shipped(o)\n", "o"),
        ("invariant r:\n    not Shipped(o) xor Paid(o)\n", "o"),
        ("invariant r:\n    Paid(o) xor not Shipped(o)\n", "o"),
        ("invariant r:\n    Paid(o) xor Shipped(_)\n", "o"),
        (
            "invariant r:\n    Order(o) implies (Paid(o) xor Line(o, q))\n",
            "q",
        ),
        (
            "invariant r:\n    Order(o) implies (Paid(o) xor (Paid(o) or Line(o, q)))\n",
            "q",
        ),
        (
            "invariant r:\n    Order(o) implies (Paid(o) xor (Line(o, q) and q > 5))\n",
            "q",
        ),
        ("invariant r:\n    exists o: Paid(o) xor Shipped(o)\n", "o"),
        (
            "invariant r:\n    sum(1 | Paid(o) xor Shipped(o)) <= 1\n",
            "o",
        ),
        (
            "invariant r:\n    Order(o) implies ((Paid(k) xor Paid(o)) and Shipped(k))\n",
            "k",
        ),
        ("invariant r:\n    paid(o) xor Shipped(_)\n", "o"),
        ("invariant r:\n    one(o) implies Order(o)\n", "o"),
        ("invariant r:\n    one(_) implies Order(#a)\n", "_"),
        ("invariant r:\n    half(o) implies Order(o)\n", "o"),
        ("invariant r:\n    outer(o) implies Order(o)\n", "o"),
        ("invariant r:\n    outer(_) implies Order(#a)\n", "_"),
        ("invariant r:\n    reach(a, b) implies Order(b)\n", "a"),
        (
            "invariant r:\n    Order(a) and turn(a, b) implies Order(b)\n",
            "b",
        ),
        (
            "define bad(o):\n    Order(o) and (Paid(k) xor Paid(o))\n",
            "k",
        ),
        (
            "transformation t(o, xs: Collection):\n    require k in xs xor Paid(o)\n    admit Order(o)\n",
            "k",
        ),
        (
            "transformation t(o):\n    if Paid(k) xor Paid(o):\n        admit Order(o)\n",
            "k",
        ),
        (
            "predicate Out(o: Subject, n: Decimal)\n\nderived Out(o):\n    over Paid(o) xor Shipped(o)\n    value n = 1\n",
            "o",
        ),
    ];
    for (body, name) in refused {
        let tmp = temp_morph(&format!("{HEAD}{body}"));
        let (payload, ok) = check_json(tmp.path(), false);
        assert!(!ok, "refused:\n{body}\n{payload}");
        let found = payload["diagnostics"].as_array().unwrap();
        let errors: Vec<_> = found.iter().filter(|d| d["severity"] == "error").collect();
        assert_eq!(errors.len(), 1, "one error:\n{body}\n{payload}");
        assert_eq!(errors[0]["code"], "xor_binds_name", "{body}\n{payload}");
        let message = errors[0]["message"].as_str().unwrap();
        assert!(message.contains(&format!("`{name}`")), "{body}\n{message}");
    }
    for body in [
        "invariant r:\n    Order(o) implies (Paid(o) xor Shipped(o))\n",
        "invariant r:\n    (exists o: Paid(o)) xor (exists o: Shipped(o))\n",
        "invariant r:\n    Paid(_) xor Shipped(_)\n",
        "invariant r:\n    paid(_) xor Shipped(_)\n",
        "invariant r:\n    sum(1 | Order(o) and (Paid(o) xor Shipped(o))) <= 1\n",
        "invariant r:\n    Order(o) implies (sum(q | Line(o, q)) > 5 xor Paid(o))\n",
        "invariant r:\n    Order(o) implies ((Paid(k) implies Shipped(k)) xor Paid(o))\n",
        "invariant r:\n    Order(o) implies (one(o) xor half(o))\n",
        "invariant r:\n    after(a, b) implies Order(b)\n",
        "invariant r:\n    Order(a) and reach(a, b) implies Order(b)\n",
        "transformation t(o):\n    require Paid(o) xor Shipped(o)\n    admit Order(o)\n",
    ] {
        let tmp = temp_morph(&format!("{HEAD}{body}"));
        let (payload, ok) = check_json(tmp.path(), false);
        assert!(ok, "accepted:\n{body}\n{payload}");
    }
}

/// An `or` that binds a name in some branches and not others leaves it
/// neither bound nor free: evaluation keeps whichever branch matched. A
/// later match on that name would filter after one branch and bind afresh
/// after another, so `check` refuses it, and leaves alone the shapes
/// where the name means one thing whichever branch matched.
#[test]
fn check_refuses_a_match_on_a_name_some_branches_of_an_or_bind() {
    const HEAD: &str = "program p\n\n\
        predicate A(a: Subject)\npredicate B(a: Subject)\n\
        predicate C(a: Subject)\npredicate D(a: Subject)\n\
        predicate Bag(xs: Collection)\n\n\
        define bd(y):\n    B(y)\n\n\
        define eligible(y):\n    (B(y) or C(#one)) and D(y)\n\n\
        define outer(z):\n    eligible(z)\n\n\
        define pair(a, b):\n    B(a) and ((B(b) or C(#one)) and D(b))\n\n\
        define apart(a, b):\n    B(a) and not D(b)\n\n";
    let refused = [
        "invariant r:\n    A(x) implies ((B(y) or C(x)) and D(y))\n\n\
         transformation seed():\n    admit B(#two)\n    admit D(#three)\n\n\
         transformation start():\n    admit A(#one)\n",
        "invariant r:\n    A(x) implies ((B(y) or C(x)) and not D(y))\n",
        "invariant r:\n    A(x) implies ((((B(y) or C(x)) and A(x)) or C(x)) and D(y))\n",
        "invariant r:\n    A(x) implies sum(1 | (B(y) or C(x)) and D(y)) >= 0\n",
        "invariant r:\n    A(x) implies ((B(y) or C(x)) and bd(y))\n",
        "invariant r:\n    A(x) and Bag(xs) implies ((B(y) or C(x)) and y in xs)\n",
        "invariant r:\n    A(x) implies eligible(y)\n",
        "invariant r:\n    A(x) implies eligible(_)\n",
        "invariant r:\n    A(x) implies outer(y)\n",
        "invariant r:\n    A(x) implies pair(y, y)\n",
        "transformation t(x):\n    require (B(y) or C(x)) and D(y)\n    admit A(x)\n",
        "transformation t(x):\n    if (B(y) or C(x)) and D(y):\n        admit A(x)\n",
    ];
    for body in refused {
        let tmp = temp_morph(&format!("{HEAD}{body}"));
        let (payload, ok) = check_json(tmp.path(), false);
        assert!(!ok, "refused:\n{body}\n{payload}");
        let d = &payload["diagnostics"][0];
        assert_eq!(d["code"], "bound_in_some_branches", "{body}\n{payload}");
        let message = d["message"].as_str().unwrap();
        assert!(
            message.contains("`y`") && message.contains("some branches"),
            "the message names the variable and the cause: {message}"
        );
    }
    let allowed = [
        "invariant r:\n    A(x) implies ((B(y) or C(y)) and D(y))\n",
        "invariant r:\n    A(y) and (B(y) or C(x)) and D(y)\n",
        "invariant r:\n    A(x) implies (B(y) or C(x))\n",
        "invariant r:\n    A(y) implies (eligible(y) and outer(y))\n",
        "invariant r:\n    A(y) implies (pair(y, y) and apart(y, y))\n",
        "invariant r:\n    A(x) implies ((B(y) or C(x)) and A(x))\n",
        "invariant r:\n    A(x) implies (((B(y) and D(y)) or C(x)) and A(x))\n",
        "transformation t(x):\n    require B(y) or C(x)\n    bind D(y)\n    admit A(y)\n",
    ];
    for body in allowed {
        let tmp = temp_morph(&format!("{HEAD}{body}"));
        let (payload, ok) = check_json(tmp.path(), false);
        assert!(ok, "allowed:\n{body}\n{payload}");
    }
    // A call's arguments arrive together: one the first argument binds
    // is still free when the second reaches the body.
    let tmp = temp_morph(&format!(
        "{HEAD}invariant r:\n    A(x) implies apart(y, y)\n"
    ));
    let (payload, ok) = check_json(tmp.path(), false);
    assert!(!ok, "{payload}");
    assert_eq!(
        payload["diagnostics"][0]["code"], "unbound_variable",
        "{payload}"
    );
}
