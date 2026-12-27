//! `count(body)` and `avg(x | body)` are spellings of sums: each parses to the IR of its long
//! form, so nothing past the parser knows them, and the formatter prints them back only where
//! that gives the same programme.

#![expect(
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::Program;
use morpholog_core::format::{canonical_hash, format_program, format_prop_inline};
use morpholog_surface::{parse_expression, parse_program};

fn parsed(rest: &str) -> Program {
    parse_program(&format!(
        "program prices\n\n\
         predicate Price(hour: Subject, price: Decimal)\n\
         predicate Fee(hour: Subject, fee: Decimal[GBP])\n\
         predicate Summary(day: Subject, figure: Decimal)\n\
         predicate Day(day: Subject)\n\n{rest}"
    ))
    .expect("parses")
}

fn refusals(rest: &str) -> Vec<String> {
    parse_program(&format!(
        "program prices\n\npredicate Price(hour: Subject, price: Decimal)\n\n{rest}"
    ))
    .expect_err("refused")
    .into_iter()
    .map(|d| d.message)
    .collect()
}

const PAIRS: [(&str, &str); 6] = [
    ("count(Price(_, _))", "sum(1 | Price(_, _))"),
    (
        "count(Price(h, p) and 0 < p) <= 24",
        "sum(1 | Price(h, p) and 0 < p) <= 24",
    ),
    (
        "avg(p | Price(_, p)) <= 100",
        "sum(p | Price(_, p)) / sum(1 | Price(_, p)) <= 100",
    ),
    (
        "10 / avg(2 * p | Price(_, p)) - 1 <= 100",
        "10 / (sum(2 * p | Price(_, p)) / sum(1 | Price(_, p))) - 1 <= 100",
    ),
    (
        "avg(f | Fee(_, f)) <= 5 GBP",
        "sum(f | Fee(_, f)) / sum(1 | Fee(_, f)) <= 5 GBP",
    ),
    (
        "avg(p | Price(h, p) and count(Fee(h, _)) = 1) <= 100",
        "sum(p | Price(h, p) and sum(1 | Fee(h, _)) = 1) / sum(1 | Price(h, p) and sum(1 | Fee(h, _)) = 1) <= 100",
    ),
];

#[test]
fn each_spelling_is_its_long_form() {
    for (short, long) in PAIRS {
        let (short, long) = if short.contains("<=") {
            (short.to_string(), long.to_string())
        } else {
            (format!("{short} = 1"), format!("{long} = 1"))
        };
        let rule = |body: &str| parsed(&format!("invariant r:\n    {body}\n"));
        let (a, b) = (rule(&short), rule(&long));
        assert_eq!(a, b, "{short}");
        assert_eq!(canonical_hash(&a), canonical_hash(&b), "{short}");
        a.validate().expect("validates");
    }
}

#[test]
fn both_stand_wherever_a_value_does() {
    let programme = |count: &str, average: &str| {
        parsed(&format!(
            "define prices() = ({count})\n\n\
             define usual() = ({average})\n\n\
             invariant steady:\n    let mean = ({average})\n    Price(_, p) implies p <= 2 * mean and mean <= {count}\n\n\
             transformation close(day):\n    \
                 require some: 0 < {count}\n    \
                 let figure = round({average}, 0.01)\n    \
                 admit Summary(day, figure)\n\n\
             derived Summary(day):\n    over Day(day)\n    value figure = {average}\n"
        ))
    };
    let short = programme("count(Price(_, _))", "avg(p | Price(_, p))");
    let long = programme(
        "sum(1 | Price(_, _))",
        "sum(p | Price(_, p)) / sum(1 | Price(_, p))",
    );
    assert_eq!(short, long);
    let text = format_program(&long);
    assert!(!text.contains("sum("), "{text}");
    assert_eq!(parse_program(&text).expect("reparses"), long);
}

/// The formatter shortens only what reparses to the very same IR.
#[test]
fn a_near_miss_keeps_its_long_form() {
    for kept in [
        "sum(1.0 | Price(h, _))",
        "sum(2 | Price(h, _))",
        "sum(p | Price(h, p)) / sum(1.0 | Price(h, p))",
        "sum(p | Price(h, p)) * sum(p | Price(h, p))",
    ] {
        let p = parsed(&format!("invariant r:\n    {kept} <= 100\n"));
        assert!(format_program(&p).contains(kept), "{}", format_program(&p));
    }
    // Two bodies that count the same rows and are not the same: only the
    // denominator is shortened.
    for (written, printed) in [
        (
            "sum(p | Price(_, p)) / sum(1 | Price(h, _))",
            "sum(p | Price(_, p)) / count(Price(h, _))",
        ),
        (
            "sum(p | Price(h, p) and 0 < p) / sum(1 | 0 < p and Price(h, p))",
            "sum(p | Price(h, p) and (0 < p)) / count((0 < p) and Price(h, p))",
        ),
        (
            "sum(p | Price(h, p) and p < 1.0) / sum(1 | Price(h, p) and p < 1)",
            "sum(p | Price(h, p) and (p < 1.0)) / count(Price(h, p) and (p < 1))",
        ),
    ] {
        let p = parsed(&format!("invariant r:\n    {written} <= 100\n"));
        let text = format_program(&p);
        assert!(text.contains(printed), "{text}");
        let again = parse_program(&text).expect("reparses");
        assert_eq!(again, p);
        assert_eq!(canonical_hash(&again), canonical_hash(&p));
    }
}

/// An unnamed gate is recorded in the rejection log by its text, so the
/// text a reader finds there does not change with the spelling.
#[test]
fn text_for_the_record_keeps_the_long_form() {
    for (short, long) in [
        ("count(Price(_, _))", "sum(1 | Price(_, _))"),
        (
            "avg(p | Price(_, p))",
            "sum(p | Price(_, p)) / sum(1 | Price(_, p))",
        ),
    ] {
        let gate = parse_expression(&format!("{short} <= 100")).expect("parses");
        let written_out = parse_expression(&format!("{long} <= 100")).expect("parses");
        let text = format_prop_inline(&gate);
        assert!(text.contains(long), "{text}");
        assert_eq!(text, format_prop_inline(&written_out));
    }
}

#[test]
fn count_and_avg_stay_ordinary_names() {
    let p = parsed(
        "predicate Held(count: Decimal, avg: Decimal)\n\n\
         transformation count_stock(count, avg):\n    \
             require not_negative: 0 <= count\n    \
             require more_than_seen: count(Price(_, _)) <= count and avg <= count\n    \
             admit Held(count, avg)\n",
    );
    p.validate().expect("validates");
    assert_eq!(parse_program(&format_program(&p)).expect("reparses"), p);
}

#[test]
fn a_definition_of_either_name_is_refused() {
    for name in ["count", "avg"] {
        let p = parsed(&format!("define {name}(h) = (sum(p | Price(h, p)))\n"));
        let errors = p.validate().expect_err("refused");
        assert!(
            errors.iter().any(|e| e
                .to_string()
                .starts_with(&format!("definition `{name}` is named like the builtin"))),
            "{errors:?}"
        );
    }
}

#[test]
fn a_const_may_hold_neither() {
    for value in [
        "count(Price(_, _))",
        "sum(1 | Price(_, _))",
        "avg(p | Price(_, p))",
        "sum(p | Price(_, p)) / sum(1 | Price(_, p))",
    ] {
        let messages = refusals(&format!(
            "const usual = ({value})\n\ninvariant r:\n    Price(_, p) implies p <= usual\n"
        ));
        assert!(
            messages
                .iter()
                .all(|m| m.contains("const `usual` reads state (`sum`)")),
            "{value}: {messages:?}"
        );
    }
}

#[test]
fn an_average_of_nothing_nameable_is_refused() {
    for (target, message) in [
        ("_", "`_` cannot be an average target"),
        ("actor", "`actor` cannot be an average target"),
    ] {
        let messages = refusals(&format!(
            "invariant r:\n    avg({target} | Price(_, p)) <= 1\n"
        ));
        assert!(
            messages.iter().any(|m| m.contains(message)),
            "{target}: {messages:?}"
        );
    }
}

/// `levels` averages, each in the condition of the next.
fn nested(levels: usize) -> String {
    (0..levels).fold("Price(h, p)".to_string(), |body, _| {
        format!("Price(h, p) and p <= avg(p | {body})")
    })
}

/// An average writes its condition twice, so each one nested in another's
/// condition doubles it. The budget that bounds a chain of `let`s bounds
/// this too. A quotient written out in full may still pass the budget, and
/// the formatter then leaves it so: printed as `avg` it would be refused.
#[test]
fn averages_nested_past_the_budget_are_refused_and_never_printed() {
    let rule = |body: &str| format!("invariant r:\n    {body}\n");
    parsed(&rule(&nested(10)));
    for levels in [11, 16] {
        let messages = refusals(&rule(&nested(levels)));
        assert!(
            messages.iter().any(|m| m.contains("expression budget")),
            "{messages:?}"
        );
    }

    let inner = nested(10);
    let past = parsed(&rule(&format!(
        "Price(h, p) and p <= sum(p | {inner}) / sum(1 | {inner})"
    )));
    let text = format_program(&past);
    assert_eq!(text.matches("avg(").count(), 20, "{text}");
    assert_eq!(parse_program(&text).expect("reparses"), past);
}
