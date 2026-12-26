//! What `count` and `avg` come to when an act is decided: nothing is
//! rounded on the way, a count of nothing is nought, and an average of
//! nothing is a division by zero.

mod common;

use common::{Example, dec, dec_str, has_claim, refused_by, subj};
use morpholog_core::{EvalError, EvalValue, Outcome, State};
use morpholog_surface::parse_program;

const PROGRAMME: &str = "program readings

predicate Reading(sensor: Subject, seen: Subject, level: Decimal)
predicate Summary(sensor: Subject, readings: Decimal, mean: Decimal)
predicate Tally(sensor: Subject, readings: Decimal)

invariant the_mean_stays_low:
    Reading(sensor, _, _) implies avg(l | Reading(sensor, _, l)) <= 2

transformation read(sensor, seen, level):
    admit Reading(sensor, seen, level)

transformation tally(sensor):
    let n = count(Reading(sensor, _, _))
    admit Tally(sensor, n)

transformation summarise(sensor):
    let n = count(Reading(sensor, _, _))
    let mean = avg(l | Reading(sensor, _, l))
    admit Summary(sensor, n, mean)

transformation summarise_rounded(sensor):
    let n = count(Reading(sensor, _, _))
    let mean = round(avg(l | Reading(sensor, _, l)), 0.01)
    admit Summary(sensor, n, mean)
";

#[test]
fn an_average_is_exact_until_it_is_rounded() {
    let program = parse_program(PROGRAMME).unwrap();
    let ex = Example::new(&program);
    let act = |name: &str| {
        program
            .transformations
            .iter()
            .find(|t| t.name.as_str() == name)
            .unwrap()
    };
    let sensor = || vec![subj("s")];
    let reading =
        |seen: &str, level: i64| -> Vec<EvalValue> { vec![subj("s"), subj(seen), dec(level)] };

    let nothing = ex.must_accept(act("tally"), sensor(), State::default());
    assert!(has_claim(&nothing, "Tally", &[subj("s"), dec(0)]));
    assert!(matches!(
        ex.propose(act("summarise"), sensor(), &State::default()),
        Err(EvalError::DivisionByZero)
    ));

    // 1, 1, 2: two equal levels are two readings.
    let three = [("a", 1), ("b", 1), ("c", 2)]
        .into_iter()
        .fold(State::default(), |state, (seen, level)| {
            ex.must_accept(act("read"), reading(seen, level), state)
        });
    let unrounded = ex
        .propose(act("summarise"), sensor(), &three)
        .expect_err("4/3 is no decimal");
    assert!(unrounded.to_string().contains("round"), "{unrounded}");
    let rounded = ex.must_accept(act("summarise_rounded"), sensor(), three.clone());
    assert!(has_claim(
        &rounded,
        "Summary",
        &[subj("s"), dec(3), dec_str("1.33")]
    ));

    // The rule holds the mean at 2 exactly: 1, 1, 2, 4 meets it, and 5
    // for the last would pass it.
    ex.must_accept(act("read"), reading("d", 4), three.clone());
    let Ok(Outcome::Rejected { reason }) = ex.propose(act("read"), reading("d", 5), &three) else {
        panic!("a mean of 2.25 is refused");
    };
    refused_by(&reason, "the_mean_stays_low");
}
