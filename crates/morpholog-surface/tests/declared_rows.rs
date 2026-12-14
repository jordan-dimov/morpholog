//! `rows: Collection(day: Date, amount: Decimal[GBP])`, and the loops that take a row apart by
//! place or by name.

#![expect(
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::format::format_program;
use morpholog_core::{DeclaredKind, LoopBinding, Stmt};
use morpholog_surface::parse_program;

fn source(rows: &str, body: &str) -> String {
    format!(
        "program costs\n\n\
         predicate Cost(run: Subject, day: Date, amount: Decimal[GBP])\n\
         predicate Seen(run: Subject)\n\n\
         transformation record(run, rows: Collection({rows})):\n{body}"
    )
}

const FIELDS: &str = "day: Date, amount: Decimal[GBP]";
const BY_PLACE: &str = "    for (d, a) in rows:\n        admit Cost(run, d, a)\n";

fn binding(source: &str) -> LoopBinding {
    let program = parse_program(source).expect("parses");
    match &program.transformations[0].body[0] {
        Stmt::For { binding, .. } => binding.clone(),
        other => panic!("a loop over rows, not {other:?}"),
    }
}

fn refusal(source: &str) -> String {
    match parse_program(source) {
        Err(diagnostics) => format!("{diagnostics:?}"),
        Ok(program) => match program.validate() {
            Err(errors) => errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
            Ok(_) => panic!("should be refused:\n{source}"),
        },
    }
}

#[test]
fn the_declaration_parses_formats_and_reparses() {
    let program = parse_program(&source(FIELDS, BY_PLACE)).expect("parses");
    assert!(program.validate().is_ok());
    let Some(DeclaredKind::Rows(fields)) = &program.transformations[0].declared_kinds[1] else {
        panic!("rows are declared");
    };
    assert_eq!(fields[0].name, "day");
    assert_eq!(fields[1].kind.to_string(), "Decimal[GBP]");
    let formatted = format_program(&program);
    assert!(
        formatted.contains("record(run, rows: Collection(day: Date, amount: Decimal[GBP])):\n"),
        "{formatted}"
    );
    assert!(formatted.contains("for (d, a) in rows:\n"), "{formatted}");
    assert_eq!(parse_program(&formatted).unwrap(), program);
}

#[test]
fn fields_by_name_land_in_the_declared_order() {
    let named = "    for (amount: a, day: d) in rows:\n        admit Cost(run, d, a)\n";
    assert_eq!(
        binding(&source(FIELDS, named)),
        binding(&source(FIELDS, BY_PLACE))
    );
    let one = "    for (amount: a, ..) in rows:\n        require a > 0\n        admit Seen(run)\n";
    assert_eq!(binding(&source(FIELDS, one)).to_string(), "(_, a)");
}

/// Two transformations may call their rows the same and declare them differently: each loop reads
/// its own, whichever is written first.
#[test]
fn each_transformation_reads_its_own_declaration() {
    let both = format!(
        "{}\ntransformation other(run, rows: Collection(amount: Decimal[GBP], day: Date)):\n    \
         for (day: d, amount: a) in rows:\n        admit Cost(run, d, a)\n",
        source(
            FIELDS,
            "    for (day: d, amount: a) in rows:\n        admit Cost(run, d, a)\n"
        )
    );
    let program = parse_program(&both).expect("parses");
    assert!(program.validate().is_ok());
    let names: Vec<String> = program
        .transformations
        .iter()
        .map(|t| match &t.body[0] {
            Stmt::For { binding, .. } => binding.to_string(),
            other => panic!("a loop, not {other:?}"),
        })
        .collect();
    assert_eq!(names, ["(d, a)", "(a, d)"]);
}

#[test]
fn what_is_refused_and_why() {
    let place = |pattern: &str| {
        refusal(&source(
            FIELDS,
            &format!("    for {pattern} in rows:\n        admit Seen(run)\n"),
        ))
    };
    let gate = |test: &str| {
        refusal(&source(
            FIELDS,
            &format!("    require fits: {test}\n{BY_PLACE}"),
        ))
    };
    let cases = [
        // A whole row equals no value a gate would test, so each of these
        // would pass whatever the rows hold.
        (
            gate("forall r in rows: not Seen(r)"),
            "rows are only looped over",
        ),
        (
            gate("not (exists r: r in rows and Seen(r))"),
            "rows are only looped over",
        ),
        (gate("rows = rows"), "rows are only looped over"),
        (
            refusal(&source(
                FIELDS,
                &format!("    let held = rows\n    admit Seen(held)\n{BY_PLACE}"),
            )),
            "rows are only looped over",
        ),
        // Swapped names would pass every other check where the kinds agree.
        (
            place("(amount, day)"),
            "put the names in the declared order",
        ),
        (
            place("(d)"),
            "names 1 place(s), and a row has 2: day, amount",
        ),
        (place("(d, d)"), "names `d` twice"),
        (place("(d, 5)"), "gives each place a name or `_`"),
        (place("(cost: c, ..)"), "declares no field `cost`"),
        (place("(day: d)"), "missing: amount"),
        (place("row"), "name the fields: `for (day, amount) in rows`"),
        (place("(rows, a)"), "give this another name"),
        (
            refusal(&source(FIELDS, "    admit Seen(rows)\n")),
            "rows are only looped over",
        ),
        (
            refusal(&source(FIELDS, "    let rows = 5\n    admit Seen(run)\n")),
            "give this another name",
        ),
        (
            refusal(&source("day: Date, day: Date", BY_PLACE)),
            "field `day` is declared twice",
        ),
        (
            refusal(&source("day: Date, amount: Collection", BY_PLACE)),
            "a field of a row is one value of one kind",
        ),
        (refusal(&source("", BY_PLACE)), "at least one field"),
        // A field's kind reaches every use of the name a loop gives it.
        (
            refusal(&source("day: Date, amount: Decimal[USD]", BY_PLACE)),
            "Decimal[USD]",
        ),
        (
            refusal(
                "program costs\n\npredicate Day(day: Date)\n\n\
                 transformation record(days):\n    for (d, _) in days:\n        admit Day(d)\n",
            ),
            "needs a parameter that declares its rows",
        ),
        // The shape belongs to a parameter and to nothing else.
        (
            refusal("program costs\n\npredicate Costs(rows: Collection(day: Date))\n"),
            "found",
        ),
    ];
    for (said, expected) in &cases {
        assert!(said.contains(expected), "wanted `{expected}` in:\n{said}");
    }
}
