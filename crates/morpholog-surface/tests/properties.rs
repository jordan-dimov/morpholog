//! The surface pipeline over source nobody meant to write: arbitrary
//! text, token soup, and gallery programmes cut, doubled and re-indented.
//! Attacker capability: whoever writes a `.morph` file, or a tool that
//! writes one for them. For any source, parsing returns rather than
//! panics, answers the same twice, puts every diagnostic span inside the
//! source on character boundaries, renders every diagnostic, and hands
//! any programme it builds to validation, which returns too. And a broken
//! declaration is reported as itself: it blames neither the declaration
//! before it nor the body of the one after, and does not hide a second
//! broken one.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use std::path::PathBuf;

use morpholog_surface::{Diagnostic, SourceText, Span, parse_program, parse_program_with_sources};
use proptest::prelude::*;

/// Every check one source must pass, whatever it holds.
fn holds_for(source: &str) -> Result<(), TestCaseError> {
    let first = parse_program(source);
    let again = parse_program(source);
    prop_assert_eq!(format!("{first:?}"), format!("{again:?}"), "the same twice");
    match parse_program_with_sources(source) {
        Ok((program, map)) => {
            if let Err(errors) = program.validate() {
                for error in &errors {
                    if let Some(place) = map.place_error(error) {
                        within(source, &place.span)?;
                    }
                }
            }
        }
        Err(diagnostics) => {
            let text = SourceText::file("fuzz.morph", source);
            for d in &diagnostics {
                spans_within(source, d)?;
                let _ = text.render(d, false);
            }
        }
    }
    Ok(())
}

fn within(source: &str, span: &Span) -> Result<(), TestCaseError> {
    prop_assert!(
        span.start <= span.end && span.end <= source.len(),
        "span {span:?} outside a source of {} bytes",
        source.len()
    );
    prop_assert!(
        source.is_char_boundary(span.start) && source.is_char_boundary(span.end),
        "span {span:?} splits a character"
    );
    Ok(())
}

fn spans_within(source: &str, d: &Diagnostic) -> Result<(), TestCaseError> {
    within(source, &d.primary)?;
    for (span, _) in &d.secondary {
        within(source, span)?;
    }
    Ok(())
}

/// The pieces source is made of, broken ones included.
const PIECES: &[&str] = &[
    "program",
    "predicate",
    "invariant",
    "transformation",
    "define",
    "derived",
    "intent",
    "const",
    "require",
    "admit",
    "retract",
    "emit",
    "bind",
    "let",
    "for",
    "if",
    "else",
    "not",
    "and",
    "or",
    "implies",
    "xor",
    "forall",
    "exists",
    "in",
    "sum",
    "min",
    "max",
    "value",
    "default",
    "new Subject()",
    "pre",
    "unique by",
    "append only",
    "actor",
    "decided_at",
    "x",
    "y",
    "Claim",
    "Other",
    "caf\u{e9}",
    "\u{3c0}",
    "Subject",
    "Decimal",
    "Timestamp",
    "Decimal[USD]",
    "#tag",
    "1",
    "1.50",
    "-0",
    "2026-03-01",
    "PT1H",
    "\"s\"",
    "(",
    ")",
    "[",
    "]",
    ":",
    ",",
    "..",
    "|",
    "=",
    "!=",
    "<=",
    ">=",
    "<",
    ">",
    "+",
    "-",
    "*",
    "/",
    "%",
    "_",
    "--",
    "-- \u{2615} note",
    " ",
    "    ",
    "        ",
    "\t",
    "\n",
    "\n    ",
    "\n        ",
    "transf",
    "1.",
    "2026-0",
    "#",
    "\"",
    "(((",
    ")))",
];

fn soup() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(PIECES), 0..60).prop_map(|pieces| pieces.join(" "))
}

fn gallery() -> Vec<String> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut sources: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .flat_map(|dir| {
            std::fs::read_dir(dir.path())
                .into_iter()
                .flatten()
                .flatten()
        })
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "morph"))
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    sources.sort();
    assert!(sources.len() > 10, "the gallery's programmes were found");
    sources
}

/// One cut to a source, by line: drop some, double one, move one's
/// indentation, push a delimiter into it, or stop part way through it.
#[derive(Debug, Clone)]
enum Cut {
    Drop(usize, usize),
    Double(usize),
    Indent(usize, usize),
    Insert(usize, usize, &'static str),
    Truncate(usize, usize),
}

fn cut() -> impl Strategy<Value = Cut> {
    prop_oneof![
        (any::<usize>(), 1usize..6).prop_map(|(at, n)| Cut::Drop(at, n)),
        any::<usize>().prop_map(Cut::Double),
        (any::<usize>(), 0usize..12).prop_map(|(at, n)| Cut::Indent(at, n)),
        (
            any::<usize>(),
            any::<usize>(),
            prop::sample::select(&["(", ")", ":", "\n", "--"][..])
        )
            .prop_map(|(at, col, s)| Cut::Insert(at, col, s)),
        (any::<usize>(), any::<usize>()).prop_map(|(at, col)| Cut::Truncate(at, col)),
    ]
}

fn apply(source: &str, cuts: &[Cut]) -> String {
    let mut lines: Vec<String> = source.lines().map(str::to_string).collect();
    for c in cuts {
        if lines.is_empty() {
            break;
        }
        let at = |i: usize| i % lines.len();
        match *c {
            Cut::Drop(i, n) => {
                let start = at(i);
                let end = (start + n).min(lines.len());
                lines.drain(start..end);
            }
            Cut::Double(i) => {
                let line = lines[at(i)].clone();
                lines.insert(at(i), line);
            }
            Cut::Indent(i, n) => {
                let i = at(i);
                let line = format!("{}{}", " ".repeat(n), lines[i].trim_start());
                lines[i] = line;
            }
            Cut::Insert(i, col, s) => {
                let i = at(i);
                let line = &lines[i];
                let col = char_index(line, col);
                lines[i] = format!("{}{s}{}", &line[..col], &line[col..]);
            }
            Cut::Truncate(i, col) => {
                let i = at(i);
                let col = char_index(&lines[i], col);
                lines[i].truncate(col);
                lines.truncate(i + 1);
            }
        }
    }
    lines.join("\n")
}

/// A byte offset on a character boundary of the line, chosen by `n`.
fn char_index(line: &str, n: usize) -> usize {
    let boundaries: Vec<usize> = line
        .char_indices()
        .map(|(i, _)| i)
        .chain([line.len()])
        .collect();
    boundaries[n % boundaries.len()]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    #[test]
    fn arbitrary_text_is_answered(source in "\\PC{0,200}") {
        holds_for(&source)?;
    }

    #[test]
    fn token_soup_is_answered(source in soup()) {
        holds_for(&source)?;
        holds_for(&format!("program p\n{source}"))?;
    }

    #[test]
    fn a_cut_gallery_programme_is_answered(
        pick in any::<usize>(),
        cuts in prop::collection::vec(cut(), 1..4),
    ) {
        let sources = gallery();
        let source = apply(&sources[pick % sources.len()], &cuts);
        holds_for(&source)?;
    }
}

/// A file of nothing but whitespace, where the first character is wider
/// than a byte: the empty-file diagnostic must not split it.
#[test]
fn a_file_of_wide_whitespace_is_answered() {
    for source in ["\u{00a0}", "\u{2003}\n", "\u{3000} "] {
        holds_for(source).unwrap();
    }
}

const BEFORE: &str = "program p\n\npredicate A(x: Subject)\n\n";
const BROKEN: &str = "invariant broken:\n    A(x) implies (A(x) and";
const AFTER: &str = "\n\npredicate C(y: Subject)\n";
const AFTER_BROKEN: &str = "\n\npredicate C(y: Subject\n";

/// The broken declaration cut at every character, between a sound one
/// before and one after: the first error falls between the cut
/// declaration's start and the next one's keyword, and no error points
/// into the declaration before it or into the text of the one after. An
/// unclosed bracket may still be reported again at the end of the file,
/// where the layout closes it. With the one after broken too, it is
/// reported as well.
#[test]
fn a_broken_declaration_is_reported_as_itself_and_hides_no_other() {
    let mut cuts = 0;
    for end in BROKEN
        .char_indices()
        .map(|(i, _)| i)
        .skip(1)
        .chain([BROKEN.len()])
    {
        let broken = &BROKEN[..end];
        let start = BEFORE.len();
        let next = start + broken.len() + AFTER.find("predicate").unwrap();
        let after_end = next + "predicate C(y: Subject)".len();
        let source = format!("{BEFORE}{broken}{AFTER}");
        // A cut that ends a whole declaration is not broken.
        let diagnostics = parse_program(&source).err().unwrap_or_default();
        if let Some(first) = diagnostics.first() {
            assert!(
                (start..=next).contains(&first.primary.start),
                "{broken:?}: the first error {first:?} is not the broken declaration's"
            );
        }
        for d in &diagnostics {
            assert!(
                d.primary.start >= start && !(next + 1..after_end).contains(&d.primary.start),
                "{broken:?}: {d:?} blames a sound declaration"
            );
        }

        let source = format!("{BEFORE}{broken}{AFTER_BROKEN}");
        let Err(diagnostics) = parse_program(&source) else {
            panic!("{broken:?} parsed");
        };
        assert!(
            diagnostics.iter().any(|d| d.primary.start > next),
            "{broken:?}: the second broken declaration went unreported: {diagnostics:?}"
        );
        cuts += 1;
    }
    assert!(cuts > 20);
}
