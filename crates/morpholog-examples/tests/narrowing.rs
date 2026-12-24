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

const RULES: u64 = 1_000;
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

/// What a run covered, so that agreement cannot come of nothing asked.
#[derive(Debug, Default)]
struct Seen {
    rules: u64,
    by_case: usize,
    accepted: usize,
    refused: usize,
}

#[test]
fn judging_the_touched_cases_decides_as_the_whole_record_whatever_the_names() {
    // Preparing the programmes is most of the time, so the rules are shared
    // out over the cores.
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get() as u64);
    let seen = std::thread::scope(|scope| {
        let shares: Vec<_> = (0..threads)
            .map(|first| {
                scope.spawn(move || {
                    let mut seen = Seen::default();
                    for seed in (first..RULES).step_by(threads as usize) {
                        agree(seed, &mut seen);
                    }
                    seen
                })
            })
            .collect();
        shares.into_iter().fold(Seen::default(), |all, share| {
            let share = share
                .join()
                .unwrap_or_else(|e| std::panic::resume_unwind(e));
            Seen {
                rules: all.rules + share.rules,
                by_case: all.by_case + share.by_case,
                accepted: all.accepted + share.accepted,
                refused: all.refused + share.refused,
            }
        })
    });
    println!("{seen:?}");
    assert!(seen.rules == RULES && seen.by_case > 10_000, "{seen:?}");
    assert!(seen.accepted > 10_000 && seen.refused > 2_000, "{seen:?}");
}

/// One rule and its acts, under each spelling.
fn agree(seed: u64, seen: &mut Seen) {
    let acts: [Act; ACTS_A_RULE] =
        std::array::from_fn(|n| act(seed * ACTS_A_RULE as u64 + n as u64));
    let sources = SPELLINGS.map(|names| programme(seed, &names, &acts));
    let spelled = sources.each_ref().map(|source| prepared(source));
    let [Some(program), Some(apart), Some(crossed)] = &spelled else {
        panic!("rule {seed} is refused by the checks: {}", sources[0]);
    };
    seen.rules += 1;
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
        seen.by_case += usize::from(bound);
        seen.accepted += usize::from(expected == Answer::Accepted);
        seen.refused += usize::from(expected == Answer::Refused);
        assert_eq!(
            answer, expected,
            "rule {seed}: the whole record says otherwise.\n{}\n{act:?}",
            sources[0],
        );
    }
}
