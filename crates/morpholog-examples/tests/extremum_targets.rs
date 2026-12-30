//! `max` and `min` over a calculation: the target is worked out for each
//! match and the results compared, so the answer is one row's own figure,
//! never one row's intercept beside another's slope.

#![allow(
    clippy::expect_used,
    reason = "a helper that cannot build its programme has nothing to test"
)]

mod common;

use common::{Example, dec, has_claim, refused_by, subj};
use morpholog_core::{
    EvalError, EvalValue, Outcome, Program, ReadPlan, State, Transformation, format::format_program,
};
use morpholog_surface::parse_program;
use morpholog_test_support::{claim_instance, dec_str};

const PROGRAMME: &str = "program risk

predicate Line(run: Subject, id: Subject, a: Decimal, b: Decimal)
predicate Limit(run: Subject, k: Decimal, most: Decimal)
predicate Loss(run: Subject, k: Decimal, least: Decimal, most: Decimal)
predicate Figure(run: Subject, figure: Decimal)
define loss_at(a, b, k) = (a + b * k)

invariant within_the_limit:
    Limit(run, k, most) implies max(a + b * k | Line(run, _, a, b)) <= most

transformation limit(run, k, most):
    admit Limit(run, k, most)

transformation line(run, id, a, b):
    admit Line(run, id, a, b)

transformation measure(run, k):
    let least = min(a + b * k | Line(run, _, a, b))
    let most = max(loss_at(a, b, k) | Line(run, _, a, b))
    admit Loss(run, k, least, most)

transformation ratio(run):
    let highest = max(a / b | Line(run, _, a, b))
    let shown = round(highest, 0.01)
    admit Figure(run, shown)

transformation ratio_where_it_can(run):
    let highest = max(a / b | Line(run, _, a, b) and not (b = 0))
    let shown = round(highest, 0.01)
    admit Figure(run, shown)

transformation outside(run, k):
    let same = max(k * 2 + 1 | Line(run, _, _, _))
    admit Figure(run, same)
";

fn lines(rows: &[(&str, i64, i64)]) -> State {
    State::from_claims(
        rows.iter()
            .map(|(id, a, b)| claim_instance("Line", &[subj("r"), subj(id), dec(*a), dec(*b)]))
            .collect(),
    )
}

fn act<'p>(program: &'p Program, name: &str) -> &'p Transformation {
    let found = program
        .transformations
        .iter()
        .find(|t| t.name.as_str() == name);
    found.expect("the act is declared")
}

fn propose(name: &str, args: Vec<EvalValue>, state: &State) -> Result<Outcome, EvalError> {
    let program = parse_program(PROGRAMME).expect("the programme parses");
    Example::new(&program).propose(act(&program, name), args, state)
}

fn admits(name: &str, args: Vec<EvalValue>, state: &State, claim: &str, fields: &[EvalValue]) {
    let program = parse_program(PROGRAMME).expect("the programme parses");
    let after = Example::new(&program).must_accept(act(&program, name), args, state.clone());
    assert!(has_claim(&after, claim, fields), "{name}: {after:?}");
}

/// `80 + k` and `150 - k` meet at 35 and cross there. The largest
/// intercept beside the largest slope, `150 + k`, is no line's loss.
#[test]
fn the_answer_is_one_rows_own_figure() {
    let two = lines(&[("up", 80, 1), ("down", 150, -1)]);
    for (k, least, most) in [(35, 115, 115), (60, 90, 140), (-200, -120, 350)] {
        admits(
            "measure",
            vec![subj("r"), dec(k)],
            &two,
            "Loss",
            &[subj("r"), dec(k), dec(least), dec(most)],
        );
    }
    admits(
        "outside",
        vec![subj("r"), dec(4)],
        &two,
        "Figure",
        &[subj("r"), dec(9)],
    );
}

#[test]
fn a_rule_over_the_worst_figure_refuses_what_passes_it() {
    let two = lines(&[("up", 80, 1), ("down", 150, -1)]);
    let held = |most| propose("limit", vec![subj("r"), dec(60), dec(most)], &two);
    assert!(matches!(held(140), Ok(Outcome::Accepted { .. })));
    let Ok(Outcome::Rejected { reason }) = held(139) else {
        panic!("140 is past 139");
    };
    refused_by(&reason, "within_the_limit");

    let mut claims = lines(&[("up", 80, 1)]).claims().to_vec();
    claims.push(claim_instance("Limit", &[subj("r"), dec(60), dec(140)]));
    let limited = State::from_claims(claims);
    let add = |a| {
        propose(
            "line",
            vec![subj("r"), subj("new"), dec(a), dec(-1)],
            &limited,
        )
    };
    assert!(matches!(add(200), Ok(Outcome::Accepted { .. })));
    assert!(matches!(add(201), Ok(Outcome::Rejected { .. })));
}

#[test]
fn a_matched_row_that_cannot_be_worked_out_is_an_error_and_an_excluded_one_is_nothing() {
    let state = lines(&[("third", 1, 3), ("half", 1, 2), ("none", 9, 0)]);
    assert!(matches!(
        propose("ratio", vec![subj("r")], &state),
        Err(EvalError::DivisionByZero)
    ));
    admits(
        "ratio_where_it_can",
        vec![subj("r")],
        &state,
        "Figure",
        &[subj("r"), dec_str("0.50")],
    );
    let nothing = propose("measure", vec![subj("r"), dec(1)], &State::default());
    assert!(
        matches!(nothing, Err(EvalError::EmptyExtremum { op: "min", .. })),
        "{nothing:?}"
    );
}

/// The nearest decimal below 1/3 is not 1/3, in either order of the rows.
#[test]
fn fractions_are_compared_exactly() {
    let program = parse_program(
        "program thirds
predicate Pair(id: Subject, n: Decimal, d: Decimal)
predicate Found(yes: Bool)
transformation find():
    require max(n / d | Pair(_, n, d)) > 0.3333333333333333333333333333
    require max(n / d | Pair(_, n, d)) = 1 / 3
    admit Found(true)
",
    )
    .unwrap();
    let near = dec_str("0.3333333333333333333333333333");
    let mut claims = vec![
        claim_instance("Pair", &[subj("third"), dec(1), dec(3)]),
        claim_instance("Pair", &[subj("near"), near, dec(1)]),
    ];
    for _ in 0..2 {
        Example::new(&program).must_accept(
            &program.transformations[0],
            vec![],
            State::from_claims(claims.clone()),
        );
        claims.reverse();
    }
}

/// The loader fetches what an act's read plan names, so a claim only the
/// target reads must be in it, a condition called there included.
#[test]
fn an_act_reads_what_only_the_target_looks_up() {
    let program = parse_program(
        "program haircuts
predicate Pledge(id: Subject, worth: Decimal, class: Subject)
predicate Haircut(class: Subject, factor: Decimal)
predicate Frozen(id: Subject)
predicate Best(worth: Decimal)
define is_frozen(x): Frozen(x)
transformation pick():
    let best = max(if(is_frozen(p), 0, w * value Haircut(c, _)) | Pledge(p, w, c))
    admit Best(best)
",
    )
    .unwrap();
    let plan = ReadPlan::of(&program.transformations[0], &program.definitions);
    let read: Vec<&str> = plan
        .reads
        .keys()
        .map(morpholog_core::PredicateName::as_str)
        .collect();
    assert_eq!(read, ["Frozen", "Haircut", "Pledge"]);
    let state = State::from_claims(vec![
        claim_instance("Pledge", &[subj("bond"), dec(10), subj("safe")]),
        claim_instance("Pledge", &[subj("share"), dec(90), subj("safe")]),
        claim_instance("Haircut", &[subj("safe"), dec(1)]),
        claim_instance("Frozen", &[subj("share")]),
    ]);
    let after = Example::new(&program).must_accept(&program.transformations[0], vec![], state);
    assert!(has_claim(&after, "Best", &[dec(10)]));
}

fn rule_over(target: &str) -> String {
    format!(
        "program p\npredicate Q(q: Decimal)\ninvariant r: Q(k) implies max({target} | Q(q)) <= 5\n"
    )
}

/// The text is what the programme hash is taken of.
#[test]
fn a_calculated_target_reads_back_as_it_was_written() {
    let program = parse_program(PROGRAMME).unwrap();
    let text = format_program(&program);
    assert!(
        text.contains("max(a + (b * k) | Line(run, _, a, b))"),
        "{text}"
    );
    assert_eq!(parse_program(&text).unwrap(), program);
    assert_eq!(
        parse_program(&rule_over("(q)")).unwrap(),
        parse_program(&rule_over("q")).unwrap()
    );
}

#[test]
fn a_target_that_is_no_value_is_refused_by_name() {
    for (target, message) in [
        ("_", "name the value to compare"),
        ("actor", "`actor` cannot"),
    ] {
        let found = format!("{:?}", parse_program(&rule_over(target)).unwrap_err());
        assert!(found.contains(message), "{target}: {found}");
    }
}

/// The first operand is read once, whichever shape the call turns out to
/// be. Read twice, each level would double the work.
#[test]
fn nested_calls_are_read_once() {
    let depth = 24;
    let text = format!(
        "program p\npredicate Q(q: Decimal)\ninvariant r: Q(k) implies {}k{} <= 5\n",
        "max(".repeat(depth),
        ", 0)".repeat(depth)
    );
    parse_program(&text).unwrap();
}
