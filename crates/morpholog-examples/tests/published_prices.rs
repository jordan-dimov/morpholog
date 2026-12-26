//! Example 28, and the declared rows it forced: a document of many rows is
//! one act. What a row must look like, what a refusal says about it, and
//! what does and does not depend on the rows' order.

mod common;

use std::collections::BTreeSet;

use common::{
    Example, coll, date, dec, enumerate_derived, has_claim, qty, refused_by, subj, validated,
};
use morpholog_core::{
    EvalError, EvalValue, Outcome, Program, RejectionReason, State, Transformation,
    format::format_program, transformation_arg_schema,
};
use morpholog_examples::published_prices::{
    self, appoint, correct, day_average, declare_day, program, publish,
};
use morpholog_surface::parse_program;

const DAY: &str = "2026-10-25";

fn ex() -> &'static Example {
    static EX: std::sync::OnceLock<Example> = std::sync::OnceLock::new();
    EX.get_or_init(|| Example::new(&published_prices::program()))
}

fn row(slot: i64, price: &str) -> EvalValue {
    coll(vec![dec(slot), qty(price, "GBP")])
}

fn rows(prices: &[(i64, &str)]) -> EvalValue {
    coll(prices.iter().map(|(s, p)| row(*s, p)).collect())
}

fn document(name: &str, prices: EvalValue) -> Vec<EvalValue> {
    vec![subj(name), date(DAY), prices]
}

/// A day of four slots, so that a test can name every row.
fn declared() -> State {
    let state = ex().must_accept(&appoint(), vec![subj("test_actor")], State::default());
    ex().must_accept(&declare_day(), vec![date(DAY), dec(4)], state)
}

const FIRST: [(i64, &str); 4] = [(1, "60"), (2, "55"), (3, "58"), (4, "90")];

fn published() -> State {
    ex().must_accept(&publish(), document("first", rows(&FIRST)), declared())
}

fn refusal(t: &Transformation, args: Vec<EvalValue>, state: &State) -> RejectionReason {
    match ex().propose(t, args, state) {
        Ok(Outcome::Rejected { reason }) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The rows a refusal names, by the place each holds in the document.
fn rows_named(reason: &RejectionReason) -> BTreeSet<usize> {
    reason.witness().iter().filter_map(|b| b.index).collect()
}

fn claims(state: &State) -> BTreeSet<String> {
    state.claims().iter().map(|c| format!("{c:?}")).collect()
}

#[test]
fn a_whole_day_is_one_act() {
    let state = published();
    assert_eq!(state.claims_for("PriceInForce").count(), 4);
    assert!(has_claim(
        &state,
        "SlotPrice",
        &[date(DAY), dec(4), dec(1), qty("90", "GBP"), subj("first")]
    ));
    let average = enumerate_derived(&program(), &day_average(), &state).unwrap();
    assert_eq!(average[0].args[1], qty("65.75", "GBP"));
}

/// A short document, an empty one and one with a slot twice are each
/// refused by a rule about the rows together, which names no row.
#[test]
fn a_day_that_is_not_whole_is_refused_whole() {
    let state = declared();
    for short in [rows(&FIRST[..3]), coll(vec![])] {
        let reason = refusal(&publish(), document("first", short), &state);
        refused_by(&reason, "a_published_day_is_whole");
        assert_eq!(rows_named(&reason), BTreeSet::new());
    }
    let twice = rows(&[(1, "60"), (2, "55"), (2, "56"), (3, "58"), (4, "90")]);
    let reason = refusal(&publish(), document("first", twice), &state);
    refused_by(&reason, "document_price_unique_by_document_slot");
}

/// One bad row refuses the document wherever it sits, and the refusal
/// says which row, counted from 0 as in the JSON that was sent.
#[test]
fn a_bad_row_is_named_by_its_place() {
    let state = declared();
    for at in [0, 1, 3] {
        let mut sent = FIRST;
        sent[at].0 = 9;
        let reason = refusal(&publish(), document("first", rows(&sent)), &state);
        refused_by(&reason, "slot_is_in_the_day");
        assert_eq!(rows_named(&reason), BTreeSet::from([at]));
        let names: Vec<&str> = reason.witness().iter().map(|b| b.var.as_str()).collect();
        assert!(
            names.contains(&"slot") && names.contains(&"price"),
            "{names:?}"
        );
        assert!(
            !names.contains(&"prices"),
            "the list is the act's own argument"
        );
    }
}

#[test]
fn a_correction_revises_only_what_changed() {
    let whole_day_again = rows(&[(1, "60"), (2, "55"), (3, "61"), (4, "90.00")]);
    let Ok(Outcome::Accepted {
        candidate_state,
        emitted_intents,
        ..
    }) = ex().propose(
        &correct(),
        document("second", whole_day_again),
        &published(),
    )
    else {
        panic!("a correction stands");
    };
    assert_eq!(emitted_intents.len(), 1, "90.00 is 90: one slot changed");
    assert_eq!(candidate_state.claims_for("SlotPrice").count(), 5);
    assert!(has_claim(
        &candidate_state,
        "PriceInForce",
        &[date(DAY), dec(3), dec(2), qty("61", "GBP")]
    ));
    assert!(has_claim(
        &candidate_state,
        "SlotPrice",
        &[date(DAY), dec(3), dec(1), qty("58", "GBP"), subj("first")]
    ));
}

/// Rows about different slots: one document leaves the prices in force
/// that a document for each row would leave.
#[test]
fn independent_rows_end_where_separate_acts_end() {
    let changes = [(1, "61"), (3, "59"), (4, "91")];
    let together = ex().must_accept(&correct(), document("second", rows(&changes)), published());
    let apart = changes.iter().fold(published(), |state, change| {
        let name = format!("slot_{}", change.0);
        ex().must_accept(&correct(), document(&name, rows(&[*change])), state)
    });
    let in_force = |state: &State| -> BTreeSet<String> {
        state
            .claims_for("PriceInForce")
            .map(|c| format!("{c:?}"))
            .collect()
    };
    assert_eq!(in_force(&together), in_force(&apart));
}

/// Rows about one slot are not separate acts: a row cannot see an earlier
/// row of its own act, so each case has an answer of its own.
#[test]
fn rows_about_one_slot_are_judged_on_the_record_as_the_act_began() {
    // Two prices for one slot: one document has said two things, and it
    // makes no difference that one of them is the price in force.
    for (one, other) in [("60", "61"), ("61", "60"), ("61", "62")] {
        let reason = refusal(
            &correct(),
            document("second", rows(&[(1, one), (1, other)])),
            &published(),
        );
        refused_by(&reason, "document_price_unique_by_document_slot");
    }

    // The same change twice would tell the outside world twice.
    let reason = refusal(
        &correct(),
        document("second", rows(&[(2, "57"), (1, "61"), (1, "61")])),
        &published(),
    );
    assert!(
        matches!(reason, RejectionReason::RepeatedIntent { .. }),
        "{reason:?}"
    );
    assert_eq!(rows_named(&reason), BTreeSet::from([2]));

    // The same unchanged row twice does nothing, twice.
    let state = ex().must_accept(
        &correct(),
        document("second", rows(&[(1, "60"), (1, "60")])),
        published(),
    );
    assert_eq!(state.claims_for("SlotPrice").count(), 4);
}

/// A copy of an old document arrives after a newer one. Taking it again
/// would put the old price back, and so would the day's first document sent
/// as a correction. A new document may say the old price again.
#[test]
fn a_document_is_taken_once_and_cannot_undo_a_newer_one() {
    let state = [("a", "61"), ("b", "62")]
        .into_iter()
        .fold(published(), |state, (name, price)| {
            ex().must_accept(&correct(), document(name, rows(&[(1, price)])), state)
        });
    let sent_before = [
        document("a", rows(&[(1, "61")])),
        document("first", rows(&FIRST)),
        document("a", rows(&[(2, "70")])),
    ];
    for again in sent_before {
        refused_by(&refusal(&correct(), again, &state), "document_is_new");
    }
    let restored = ex().must_accept(&correct(), document("c", rows(&[(1, "61")])), state);
    assert!(has_claim(
        &restored,
        "PriceInForce",
        &[date(DAY), dec(1), dec(4), qty("61", "GBP")]
    ));
}

/// An empty correction corrects nothing. Taken, it would use up its name,
/// before the day is published or after, and the document that was meant
/// would be refused.
#[test]
fn an_empty_correction_is_refused_and_leaves_its_name_free() {
    for state in [declared(), published()] {
        let reason = refusal(&correct(), document("second", coll(vec![])), &state);
        refused_by(&reason, "a_document_gives_a_price");
    }
    let next_day = ex().must_accept(
        &declare_day(),
        vec![date("2026-10-26"), dec(4)],
        published(),
    );
    let reused = vec![subj("first"), date("2026-10-26"), rows(&FIRST)];
    refused_by(&refusal(&publish(), reused, &next_day), "document_is_new");
}

/// Two rows that take from one item each work from what it held when the
/// act began. The two remainders are equal, so they are one claim and
/// nothing is refused: 15 becomes 19. Separate acts leave 15. The guide
/// warns of this.
#[test]
fn equal_figures_from_two_rows_are_one_claim_and_the_first_change_is_lost() {
    let programme = parse_program(
        "program stock
predicate Item(item: Subject, quantity: Decimal)
    unique by (item)
transformation receive(item, quantity):
    admit Item(item, quantity)
transformation split(rows: Collection(item: Subject, taken: Decimal)):
    for (item, taken) in rows:
        bind Item(item, held)
        let left = held - taken
        retract Item(item, held)
        admit Item(item, left)
        admit Item(new Subject(), taken)
",
    )
    .unwrap();
    let ex = Example::new(&programme);
    let [receive, split] = &programme.transformations[..] else {
        panic!("two transformations");
    };
    let taken = |n: i64| coll(vec![subj("crate"), dec(n)]);
    let held = || ex.must_accept(receive, vec![subj("crate"), dec(15)], State::default());

    let together = ex.must_accept(split, vec![coll(vec![taken(4), taken(4)])], held());
    assert!(has_claim(&together, "Item", &[subj("crate"), dec(11)]));
    assert_eq!(together.claims_for("Item").count(), 3);

    let apart = (0..2).fold(held(), |state, _| {
        ex.must_accept(split, vec![coll(vec![taken(4)])], state)
    });
    assert!(has_claim(&apart, "Item", &[subj("crate"), dec(7)]));
    assert_eq!(apart.claims_for("Item").count(), 3);

    let Ok(Outcome::Rejected { reason }) =
        ex.propose(split, vec![coll(vec![taken(4), taken(5)])], &held())
    else {
        panic!("two different remainders must be refused");
    };
    refused_by(&reason, "item_unique_by_item");
}

/// Every order of the same rows ends in the same claims and intents, and
/// the statements keep the order the rows were sent in.
#[test]
fn the_order_of_rows_changes_the_log_and_not_the_result() {
    let mut orders = vec![vec![]];
    for change in [(1, "61"), (3, "59"), (4, "91")] {
        orders = orders
            .into_iter()
            .flat_map(|order: Vec<(i64, &str)>| {
                (0..=order.len()).map(move |at| {
                    let mut next = order.clone();
                    next.insert(at, change);
                    next
                })
            })
            .collect();
    }
    assert_eq!(orders.len(), 6);
    let mut ends = BTreeSet::new();
    for order in orders {
        let Ok(Outcome::Accepted {
            candidate_state,
            emitted_intents,
            ..
        }) = ex().propose(&correct(), document("second", rows(&order)), &published())
        else {
            panic!("{order:?} stands");
        };
        let told: Vec<EvalValue> = emitted_intents.iter().map(|i| i.args[1].clone()).collect();
        let sent: Vec<EvalValue> = order.iter().map(|(slot, _)| dec(*slot)).collect();
        assert_eq!(told, sent);
        ends.insert(claims(&candidate_state));
    }
    assert_eq!(ends.len(), 1);

    // Several rows at fault: the first one sent is the one reported.
    for (sent, expected) in [([(8, "1"), (9, "1")], 8), ([(9, "1"), (8, "1")], 9)] {
        let reason = refusal(&correct(), document("second", rows(&sent)), &published());
        assert!(
            matches!(reason, RejectionReason::BindNone { .. }),
            "{reason:?}"
        );
        let slot = reason.witness().iter().find(|b| b.var.as_str() == "slot");
        assert_eq!(slot.map(|b| &b.value), Some(&dec(expected)));
    }
}

/// A row that is not what the act declares is refused before the body
/// runs, as any argument of the wrong kind is, with the row's place.
#[test]
fn a_row_of_another_shape_never_reaches_the_body() {
    let bad: [(EvalValue, &str); 4] = [
        (
            coll(vec![dec(3)]),
            "it has 1 value(s), and a row has 2: slot, price",
        ),
        (
            coll(vec![dec(3), qty("1", "GBP"), dec(0)]),
            "it has 3 value(s), and a row has 2: slot, price",
        ),
        (
            coll(vec![dec(3), dec(58)]),
            "`price` is declared Decimal[GBP], but the value passed there is Decimal",
        ),
        (dec(3), "it is Decimal, not a list of a row's values"),
    ];
    for (bad, expected) in bad {
        let sent = coll(vec![row(1, "60"), row(2, "55"), bad, row(4, "90")]);
        match ex().propose(&publish(), document("first", sent), &declared()) {
            Err(EvalError::ArgumentRowMismatch {
                parameter,
                row,
                problem,
                ..
            }) => {
                assert_eq!(
                    (parameter.as_str(), row, problem.as_str()),
                    ("prices", 2, expected)
                );
            }
            other => panic!("expected the row to be refused, got {other:?}"),
        }
    }
}

/// The names in a loop are the act's own: two loops over the same rows
/// need not agree on them, and other names change neither what a caller
/// sends nor any decision. The named form reads a field wherever it
/// stands in the declaration.
#[test]
fn a_loops_names_are_not_part_of_the_contract() {
    let source = |first: &str, second: &str| {
        format!(
            "program two_loops\n\n\
             predicate Cost(day: Date, amount: Decimal)\n\n\
             transformation record(costs: Collection(day: Date, amount: Decimal)):\n    \
                 for {first} in costs:\n        require positive: a > 0\n    \
                 for ({second}, a) in costs:\n        admit Cost({second}, a)\n"
        )
    };
    let by_name = parse_program(&source("(amount: a, ..)", "d")).unwrap();
    let by_place = parse_program(&source("(_, a)", "when")).unwrap();
    assert_ne!(format_program(&by_name), format_program(&by_place));

    let contract =
        |p: &Program| transformation_arg_schema(&validated(p), &"record".into()).unwrap();
    assert_eq!(contract(&by_name), contract(&by_place));

    let cost = |day: &str, amount| coll(vec![date(day), dec(amount)]);
    let good = coll(vec![cost("2026-01-01", 5), cost("2026-01-02", 6)]);
    let bad = coll(vec![cost("2026-01-01", 5), cost("2026-01-02", -6)]);
    for p in [&by_name, &by_place] {
        let (example, record) = (Example::new(p), &p.transformations[0]);
        let state = example.must_accept(record, vec![good.clone()], State::default());
        assert!(has_claim(&state, "Cost", &[date("2026-01-02"), dec(6)]));
        assert_eq!(state.claims_for("Cost").count(), 2);
        let reason = example.must_reject(record, vec![bad.clone()], &State::default());
        refused_by(&reason, "positive");
        assert_eq!(rows_named(&reason), BTreeSet::from([1]));
    }
}
