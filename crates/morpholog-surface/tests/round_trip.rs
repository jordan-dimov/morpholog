//! Round-trip property test: every worked-example `.morph` source parses,
//! formats back to canonical `.morph` text, and re-parses to the same IR.
//!
//! The contract being tested:
//!
//! ```text
//! let p = parse_program(src).unwrap();   // the source must parse first
//! parse_program(&format_program(&p)) == Ok(p)
//! ```
//!
//! Any drift between formatter and parser shows up as an exact `Program` inequality. The
//! examples are read from disk, so a new `.morph` example is covered automatically.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use std::fs;
use std::path::{Path, PathBuf};

use morpholog_core::format::format_program;
use morpholog_core::{Stmt, Term, Value, ValueExpr};
use morpholog_surface::parse_program;

/// Collect every `examples/*/*.morph` source, relative to this crate.
fn example_sources() -> Vec<(PathBuf, String)> {
    let examples_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut sources = Vec::new();
    for entry in fs::read_dir(&examples_dir).expect("examples/ directory must exist") {
        let dir = entry.unwrap().path();
        if !dir.is_dir() {
            continue;
        }
        for file in fs::read_dir(&dir).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_some_and(|e| e == "morph") {
                let src = fs::read_to_string(&path).unwrap();
                sources.push((path, src));
            }
        }
    }
    sources
}

#[test]
fn every_worked_example_round_trips() {
    let sources = example_sources();
    assert!(
        !sources.is_empty(),
        "expected to find worked-example .morph sources under examples/"
    );

    let mut failures: Vec<String> = Vec::new();

    for (path, src) in &sources {
        let name = path.display();
        let program = match parse_program(src) {
            Ok(p) => p,
            Err(diagnostics) => {
                let msgs: Vec<String> = diagnostics.iter().map(|d| d.message.clone()).collect();
                failures.push(format!("{name}: source did not parse\n{}", msgs.join("\n")));
                continue;
            }
        };
        let formatted = format_program(&program);
        match parse_program(&formatted) {
            Ok(reparsed) => {
                if reparsed != program {
                    failures.push(format!(
                        "{name}: round-trip changed the IR\n--- formatted ---\n{formatted}\n--- expected ---\n{program:#?}\n--- got ---\n{reparsed:#?}",
                    ));
                }
            }
            Err(diagnostics) => {
                let msgs: Vec<String> = diagnostics.iter().map(|d| d.message.clone()).collect();
                failures.push(format!(
                    "{name}: parse failed on formatted output\n--- formatted ---\n{formatted}\n--- diagnostics ---\n{}",
                    msgs.join("\n"),
                ));
            }
        }
    }

    if !failures.is_empty() {
        panic!(
            "round-trip failed for {} worked example(s):\n\n{}",
            failures.len(),
            failures.join("\n\n=====\n\n"),
        );
    }
}

/// A statement that ends in a number, and an `if` on the next line. The
/// `if` was read as the number's unit (#1094).
#[test]
fn an_if_after_a_number_is_a_statement_and_round_trips() {
    for before in [
        "let rate = 1",
        "let rate = (1)",
        "let rate = 1 + 2",
        "let rate = 5 EUR",
        "let rate = 5 if",
        "let rate = value Rate(o, _) default 1",
        "require few: sum(1 | Priority(o)) < 5",
        "require Rate(o, r) and r != 1",
        "if Order(o):\n        let rate = 1",
    ] {
        let source = format!(
            "program orders\n\npredicate Order(order: Subject)\npredicate Priority(order: \
             Subject)\npredicate Rate(order: Subject, rate: Decimal)\n\ntransformation \
             place(o):\n    {before}\n    if Priority(o):\n        admit Order(o)\n    else:\n        \
             admit Priority(o)\n"
        );
        let program = parse_program(&source).unwrap_or_else(|e| panic!("{before}: {e:?}"));
        assert!(
            matches!(
                program.transformations[0].body.as_slice(),
                [_, Stmt::If { .. }]
            ),
            "{before}: {:?}",
            program.transformations[0].body
        );
        let printed = format_program(&program);
        assert_eq!(parse_program(&printed).as_ref(), Ok(&program), "{printed}");
    }
}

/// `if` is not reserved, so it can be a unit. Only an `if` that opens a line is a statement, so a
/// unit left alone on the line after its number, which v0.0.24 read, is refused.
#[test]
fn a_unit_named_if_is_still_a_unit() {
    let source = "program price\n\npredicate Price(order: Subject, rate: \
                  Decimal[if])\n\ntransformation put(o):\n    let base = 1 if\n    admit \
                  Price(o, 1 if)\n    admit Price(o, base)\n";
    let program = parse_program(source).unwrap_or_else(|e| panic!("{e:?}"));
    let one_if = Value::quantity("1", "if".into()).unwrap();
    let [Stmt::Let { value, .. }, Stmt::Assert(claim), _] =
        program.transformations[0].body.as_slice()
    else {
        panic!("{:?}", program.transformations[0].body);
    };
    assert_eq!(*value, ValueExpr::Term(Term::Literal(one_if.clone())));
    assert_eq!(claim.args[1], Term::Literal(one_if));
    let printed = format_program(&program);
    assert_eq!(parse_program(&printed).as_ref(), Ok(&program), "{printed}");

    let split = source.replace("1 if\n    admit", "1\n    if\n    admit");
    assert_ne!(split, source);
    assert!(parse_program(&split).is_err());
}
