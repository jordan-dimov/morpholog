//! A delivery identified by its content: `digest_set(windows)` is the
//! same whatever order the windows are sent in and however often one is
//! repeated, a window that changes is another delivery, and a row keeps
//! its fields in order. A calendar span inside a list is refused when the
//! act runs, since nothing stores one.

#![expect(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::digest::{digest, digest_set};
use morpholog_core::{EvalValue, Program, State, TracedProposal};
use morpholog_surface::parse_program;
use morpholog_test_support::{
    cal_span, coll, fresh, must_accept, must_reject, propose_with_trace, subj, test_transition, ts,
};

const DELIVERIES: &str = "\
program deliveries
predicate Delivery(org: Subject, delivery: Subject, market: Subject)
    unique by (org, delivery)
predicate DeliveryWindow(org: Subject, delivery: Subject, starts: Timestamp, ends: Timestamp)
transformation declare_delivery(org, delivery, market, windows: Collection(starts: Timestamp, ends: Timestamp)):
    require delivery_is_its_content: delivery = digest(#delivery_v1, org, market, digest_set(windows))
    admit Delivery(org, delivery, market)
    for (s, e) in windows:
        admit DeliveryWindow(org, delivery, s, e)
transformation stamp(lot, xs: Collection):
    require stamped: digest(lot, xs) != lot
    admit Delivery(lot, lot, lot)
transformation note(lot, x: Any):
    require noted: digest(lot, x) != lot
    admit Delivery(lot, lot, lot)
";

fn programme() -> Program {
    let p = parse_program(DELIVERIES).expect("parses");
    p.validate().expect("validates");
    p
}

fn window(starts: &str, ends: &str) -> EvalValue {
    coll(vec![ts(starts), ts(ends)])
}

fn morning() -> EvalValue {
    window("2027-03-01T07:00:00Z", "2027-03-01T12:00:00Z")
}

fn evening() -> EvalValue {
    window("2027-03-01T15:00:00Z", "2027-03-01T19:00:00Z")
}

/// The id a client would compute before sending the act.
fn id(windows: &[EvalValue]) -> EvalValue {
    let set = digest_set(windows).unwrap();
    subj(&digest(&[subj("delivery_v1"), subj("org"), subj("de"), subj(&set)]).unwrap())
}

fn declare(windows: Vec<EvalValue>, delivery: EvalValue) -> Vec<EvalValue> {
    vec![subj("org"), delivery, subj("de"), coll(windows)]
}

#[test]
fn one_set_of_windows_is_one_delivery_in_any_order() {
    let p = programme();
    let t = p.transformation("declare_delivery").unwrap();
    let delivery = id(&[morning(), evening()]);
    for windows in [
        vec![morning(), evening()],
        vec![evening(), morning()],
        vec![evening(), morning(), evening()],
    ] {
        let after = must_accept(t, declare(windows, delivery.clone()), State::default(), &p);
        assert_eq!(after.claims().len(), 3, "one delivery and its two windows");
    }
}

#[test]
fn another_window_or_a_row_out_of_order_is_another_delivery() {
    let p = programme();
    let t = p.transformation("declare_delivery").unwrap();
    let delivery = id(&[morning(), evening()]);
    let later = window("2027-03-01T15:00:00Z", "2027-03-01T20:00:00Z");
    let swapped = window("2027-03-01T12:00:00Z", "2027-03-01T07:00:00Z");
    for windows in [
        vec![morning()],
        vec![morning(), later],
        vec![swapped, evening()],
    ] {
        must_reject(t, declare(windows, delivery.clone()), &State::default(), &p);
    }
}

#[test]
fn a_calendar_span_in_a_list_is_refused_at_any_depth() {
    let p = programme();
    let t = p.transformation("stamp").unwrap();
    for xs in [
        coll(vec![cal_span("P1M")]),
        coll(vec![coll(vec![subj("a"), cal_span("P1M")])]),
    ] {
        let traced = propose_with_trace(
            &p,
            &test_transition(t, vec![subj("lot"), xs]),
            &State::default(),
            &mut fresh(),
        );
        let TracedProposal::Errored { error, .. } = traced else {
            panic!("a calendar span has no stored form: {traced:?}");
        };
        assert!(error.to_string().contains("calendar span"), "{error}");
    }
}

// A list reaches `digest` through an argument of any kind, which the
// checker cannot see. Before semantics version 12 that act failed with a
// type error; now the list is hashed and the act is admitted.
#[test]
fn a_list_through_an_argument_of_any_kind_is_hashed() {
    let p = programme();
    let t = p.transformation("note").unwrap();
    let after = must_accept(
        t,
        vec![subj("lot"), coll(vec![subj("a"), morning()])],
        State::default(),
        &p,
    );
    assert_eq!(after.claims().len(), 1);
}
