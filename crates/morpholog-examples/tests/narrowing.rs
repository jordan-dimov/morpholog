//! Admission judges only the cases an act touches. Over generated rules,
//! records and acts, that decides as judging the whole record does, and
//! the names an author gives to variables and parameters decide nothing.
//!
//! The whole-record answer uses the same evaluator, so this is about what
//! is judged, not about what a rule means.

use morpholog_core::{Bounding, ClaimInstance, Outcome, PreparedProgram};
use morpholog_core::{State, Subject, Transition};
use morpholog_surface::parse_program;
use morpholog_test_support::narrowing::{Act, SPELLINGS, act, programme};

const RULES: u64 = 300;
const ACTS_A_RULE: usize = 30;

#[derive(Debug, PartialEq)]
enum Answer {
    Accepted,
    Refused,
    Error(&'static str),
}

fn prepared(source: &str) -> Option<PreparedProgram> {
    PreparedProgram::new(parse_program(source).ok()?).ok()
}

/// What the whole rule says of a record; `None` when it cannot be decided.
fn holds(program: &PreparedProgram, claims: &[ClaimInstance]) -> Option<bool> {
    let state = State::from_claims(claims.to_vec());
    let judged = program.validated().eval_invariant("rule", &state, None);
    judged.ok().flatten()
}

fn decided(program: &PreparedProgram, n: usize, act: &Act) -> Answer {
    let transition = Transition {
        transformation_name: format!("act_{n}").as_str().into(),
        args: act.args.clone(),
        actor: Subject::from("tester"),
        decided_at: None,
    };
    let state = State::from_claims(act.before.clone());
    match program.propose(&transition, &state, &mut std::iter::empty()) {
        Ok(Some(Outcome::Accepted { .. })) => Answer::Accepted,
        Ok(Some(Outcome::Rejected { .. })) => Answer::Refused,
        Ok(None) => unreachable!("the act is declared"),
        Err(e) => Answer::Error(e.kind()),
    }
}

#[test]
fn judging_the_touched_cases_decides_as_the_whole_record_whatever_the_names() {
    let (mut rules, mut by_case, mut accepted, mut refused) = (0, 0, 0, 0);
    for seed in 0..RULES {
        let acts: [Act; ACTS_A_RULE] =
            std::array::from_fn(|n| act(seed * ACTS_A_RULE as u64 + n as u64));
        let sources = SPELLINGS.map(|names| programme(seed, &names, &acts));
        let spelled = sources.each_ref().map(|source| prepared(source));
        // Some rules are refused by the checks, under every spelling alike.
        let [Some(program), Some(apart), Some(crossed)] = &spelled else {
            assert!(spelled.iter().all(Option::is_none), "{sources:#?}");
            continue;
        };
        rules += 1;
        let bound = program.impact_plans()[0].bounding() == Bounding::Bound;
        for (n, act) in acts.iter().enumerate() {
            let answer = decided(program, n, act);
            for (renamed, source) in [(apart, &sources[1]), (crossed, &sources[2])] {
                assert_eq!(
                    decided(renamed, n, act),
                    answer,
                    "rule {seed}: the names changed the decision.\n{}\n{source}\n{act:?}",
                    sources[0],
                );
            }
            // A bounded check says nothing of a record already broken.
            if holds(program, &act.before) != Some(true) {
                continue;
            }
            let expected = match holds(program, &act.after) {
                Some(true) => Answer::Accepted,
                Some(false) => Answer::Refused,
                None => continue,
            };
            by_case += usize::from(bound);
            accepted += usize::from(expected == Answer::Accepted);
            refused += usize::from(expected == Answer::Refused);
            assert_eq!(
                answer, expected,
                "rule {seed}: the whole record says otherwise.\n{}\n{act:?}",
                sources[0],
            );
        }
    }
    let seen = format!("{rules} rules, {by_case} by case, {accepted} accepted, {refused} refused");
    println!("{seen}");
    assert!(rules == RULES && by_case > 3_000, "{seen}");
    assert!(accepted > 1_000 && refused > 500, "{seen}");
}
