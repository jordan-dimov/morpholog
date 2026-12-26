//! Arithmetic in and around a lookup's `default`. `(value Fee(o, _) default
//! 10) - 2` and `value Fee(o, _) default (10 - 2)` decide differently, and
//! were printed and hashed as one text, but for a side of a comparison
//! (#1096).

use morpholog_core::format::{canonical_hash, format_program};
use morpholog_core::{Outcome, Program, State};
use morpholog_surface::parse_program;
use morpholog_test_support::{claim_instance, dec, fresh, propose, subj, test_transition};

const OPERATORS: [&str; 5] = ["+", "-", "*", "/", "%"];

/// The lookup first, and the arithmetic inside the default.
fn spellings(op: &str) -> [String; 2] {
    [
        format!("(value Fee(o, _) default 10) {op} 3"),
        format!("value Fee(o, _) default (10 {op} 3)"),
    ]
}

/// `rest` is what declares and uses `value`: one place a figure can stand.
fn programme(rest: &str) -> Program {
    let source = format!(
        "program orders\n\npredicate Order(order: Subject)\npredicate Fee(order: Subject, \
         amount: Decimal)\n\n{rest}\n"
    );
    let program = parse_program(&source).unwrap_or_else(|e| panic!("{source}\n{e:?}"));
    program
        .validate()
        .unwrap_or_else(|e| panic!("{source}\n{e:?}"));
    program
}

/// Every place the two spellings can stand.
fn places(value: &str) -> [String; 7] {
    [
        format!(
            "transformation t(o):\n    let fee = ({value})\n    require fee <= 19\n    admit Order(o)"
        ),
        format!("transformation t(o):\n    require {value} <= 19\n    admit Order(o)"),
        format!("invariant capped:\n    Order(o) implies {value} <= 19"),
        format!(
            "define fee(o) = ({value})\n\ninvariant capped:\n    Order(o) implies fee(o) <= 19"
        ),
        format!("invariant capped:\n    sum({value} | Order(o)) <= 19"),
        format!(
            "predicate Billed(order: Subject, amount: Decimal)\n\nderived Billed(o):\n    over Order(o)\n    value amount = {value}"
        ),
        format!(
            "invariant capped:\n    Order(o) implies (value Fee(o, _) default ({value})) <= 19"
        ),
    ]
}

#[test]
fn arithmetic_around_a_default_reads_back_and_has_its_own_hash() {
    for op in OPERATORS {
        let [first, second] = spellings(op);
        for (a, b) in places(&first).iter().zip(places(&second)) {
            let (a, b) = (programme(a), programme(&b));
            assert_ne!(canonical_hash(&a), canonical_hash(&b), "{a:?}");
            for program in [a, b] {
                let printed = format_program(&program);
                assert_eq!(parse_program(&printed).as_ref(), Ok(&program), "{printed}");
            }
        }
    }
}

#[test]
fn nested_defaults_and_negative_ones_read_back_and_have_their_own_hashes() {
    let all = [
        "value Fee(o, _) default (value Fee(o, _) default (10 - 2))",
        "value Fee(o, _) default ((value Fee(o, _) default 10) - 2)",
        "(value Fee(o, _) default (value Fee(o, _) default 10)) - 2",
        "value Fee(o, _) default (0 - 5)",
        "(value Fee(o, _) default 0) - 5",
        "2 - (value Fee(o, _) default (10 - 3))",
        "2 - ((value Fee(o, _) default 10) - 3)",
        "(2 - (value Fee(o, _) default 10)) - 3",
    ];
    let mut hashes = std::collections::BTreeSet::new();
    for value in all {
        let program = programme(&places(value)[2]);
        let printed = format_program(&program);
        assert_eq!(parse_program(&printed).as_ref(), Ok(&program), "{printed}");
        assert!(hashes.insert(canonical_hash(&program)), "{value}");
    }
}

/// The hash both spellings had under encoding 2, as v0.0.24 prints it for
/// either. An old pin on it must select neither.
#[test]
fn neither_spelling_keeps_the_hash_they_shared() {
    const SHARED: &str = "sha256:38a0a8a032a93525a00e1811d0a08ac42646d423bee765b9e0f623da48a065ae";
    for value in spellings("-") {
        assert_ne!(canonical_hash(&programme(&places(&value)[0])), SHARED);
    }
}

/// With no fee on record both give 7. With a fee of 20 the first gives 17
/// and the second 20, over the limit of 19.
#[test]
fn the_two_spellings_decide_differently_only_when_a_fee_is_there() {
    let fee = claim_instance("Fee", &[subj("a"), dec(20)]);
    for (value, admitted_with_a_fee) in spellings("-").iter().zip([true, false]) {
        let program = programme(&places(value)[0]);
        let act = test_transition(&program.transformations[0], vec![subj("a")]);
        let admitted = |state: State| {
            matches!(
                propose(&program, &act, &state, &mut fresh()).unwrap(),
                Outcome::Accepted { .. }
            )
        };
        assert!(admitted(State::default()), "{value}");
        let state = State::from_claims(vec![fee.clone()]);
        assert_eq!(admitted(state), admitted_with_a_fee, "{value}");
    }
}
