//! A computed value written straight into an `admit` or `emit` argument. The short form and
//! the long form it stands for are one `Program`, so everything after the parser, the order of
//! evaluation and the errors included, is the long form's.

#![expect(
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::Program;
use morpholog_core::format::{canonical_hash, format_program};
use morpholog_surface::parse_program;

fn parsed(transformation: &str) -> Program {
    parse_program(&format!(
        "program demo
predicate Pos(book: Subject, qty: Decimal)
predicate Lot(lot: Subject, qty: Decimal, cost: Decimal)
intent Moved(lot: Subject, qty: Decimal)
define twice(x) = (x * 2)
{transformation}"
    ))
    .expect(transformation)
}

/// `short` is `long`, which is also what the formatter prints for it.
fn stands_for(short: &str, long: &str) {
    let [short, long] = [parsed(short), parsed(long)];
    assert_eq!(short, long);
    assert_eq!(canonical_hash(&short), canonical_hash(&long));
    assert_eq!(short.validate(), Ok(()));
    let printed = format_program(&short);
    assert_eq!(parse_program(&printed).expect(&printed), short);
}

#[test]
fn an_admit_and_an_emit_take_a_computed_value() {
    stands_for(
        "transformation t(book, a: Decimal):
    admit Pos(book, a + 1)
    emit Moved(book, twice(a))
",
        "transformation t(book, a: Decimal):
    let _value_1 = a + 1
    admit Pos(book, _value_1)
    let _value_2 = twice(a)
    emit Moved(book, _value_2)
",
    );
}

#[test]
fn every_kind_of_value_a_let_takes_is_taken() {
    for value in [
        "-a",
        "(a + 1) * 2",
        "round(a / 3, 0.01)",
        "min(a, 1)",
        "abs(a)",
        "sum(q | Pos(_, q))",
        "count(Pos(_, _))",
        "value Pos(book, _) default 0",
        "if(a > 1, a, 1)",
    ] {
        stands_for(
            &format!("transformation t(book, a: Decimal):\n    admit Pos(book, {value})\n"),
            &format!(
                "transformation t(book, a: Decimal):\n    let _value_1 = {value}\n    admit Pos(book, _value_1)\n"
            ),
        );
    }
}

#[test]
fn a_plain_argument_gets_no_let() {
    stands_for(
        "transformation t(book, a: Decimal):\n    admit Pos((book), (a))\n",
        "transformation t(book, a: Decimal):\n    admit Pos(book, a)\n",
    );
}

/// Subjects are drawn and values computed in the order the predicate declares its fields.
#[test]
fn computed_values_and_new_subjects_keep_the_declared_order() {
    let long = "transformation t(a: Decimal):
    let _subject_1 = new Subject()
    let _value_1 = a + 1
    let _value_2 = a * 3
    admit Lot(_subject_1, _value_1, _value_2)
";
    for short in [
        "admit Lot(new Subject(), a + 1, a * 3)",
        "admit Lot(cost: a * 3, qty: a + 1, lot: new Subject())",
    ] {
        stands_for(
            &format!("transformation t(a: Decimal):\n    {short}\n"),
            long,
        );
    }
}

#[test]
fn a_let_is_written_inside_the_loop_or_branch_that_needs_it() {
    stands_for(
        "transformation t(book, a: Decimal):
    for Lot(lot, q, _):
        if q > a:
            emit Moved(lot, q - a)
        else:
            emit Moved(lot, a - q)
    admit Pos(book, a * 2)
",
        "transformation t(book, a: Decimal):
    for Lot(lot, q, _):
        if q > a:
            let _value_1 = q - a
            emit Moved(lot, _value_1)
        else:
            let _value_2 = a - q
            emit Moved(lot, _value_2)
    let _value_3 = a * 2
    admit Pos(book, _value_3)
",
    );
}

#[test]
fn a_generated_name_is_never_one_the_transformation_has() {
    stands_for(
        "transformation t(book, _value_1: Decimal):
    let _value_3 = 5
    admit Pos(book, _value_1 + _value_3)
    emit Moved(book, _value_1 - 1)
",
        "transformation t(book, _value_1: Decimal):
    let _value_3 = 5
    let _value_2 = _value_1 + _value_3
    admit Pos(book, _value_2)
    let _value_4 = _value_1 - 1
    emit Moved(book, _value_4)
",
    );
}
