//! Scoring a candidate programme against committed history.
//!
//! The committed programme's invariants held on every commit, since they
//! gated it. A candidate's invariants were never enforced, so history can
//! break them. For each candidate invariant this asks: which commits would
//! it have refused?
//!
//! A commit counts as refused exactly when the commit gate would refuse
//! it: the cases its effective delta could affect are checked on the
//! post-state. A rule is not charged again for a violation left over from
//! earlier state, but a new violation beside an old one still counts.
//!
//! Invariants using `pre(...)` are not scored yet; the scorer refuses
//! them.

use serde::Serialize;

use crate::admission::EffectiveDelta;
use crate::derive::{eval_invariant, eval_invariant_cases};
use crate::eval::EvalError;
use crate::fold::mentions_pre;
use crate::format::canonical_hash;
use crate::impact::{Impact, ImpactPlan};
use crate::ir::{Definition, Invariant, Program};
use crate::state::State;

/// Bumped when the report shape or the scoring semantics change
/// incompatibly, so a stored result is never misread. New optional fields
/// do not bump it. Version 6: a timestamp boundary selects by each row's
/// instant, `ordered_at` or `committed_at` before the order, where 5
/// selected by `committed_at`.
pub const SCORE_FORMAT_VERSION: u32 = 6;
/// Names the exact scoring rule, so the report is self-describing.
pub const SCORE_SEMANTICS: &str = "case_bound_admission_v7";

/// A candidate the scorer cannot evaluate.
#[derive(Debug, thiserror::Error)]
pub enum ScoreError {
    /// One or more candidate invariants use `pre(...)`, which scoring
    /// does not support.
    #[error(
        "`evaluate` scores state invariants only; these use pre(...) \
         (transition-relational, deferred): {}",
        .0.join(", ")
    )]
    PreUnsupported(Vec<String>),
    /// A kernel evaluation error while seeding the scorer.
    #[error(transparent)]
    Eval(#[from] EvalError),
}

/// The candidate invariants that use `pre(...)`, by name, so a caller can
/// refuse early, before opening a database connection.
pub fn invariants_using_pre(program: &Program) -> Vec<String> {
    program
        .invariants
        .iter()
        .filter(|inv| mentions_pre(&inv.body))
        .map(|inv| inv.name.to_string())
        .collect()
}

/// The fitness of a candidate programme over committed history. The JSON
/// is the contract; the version, semantics and hash header make a stored
/// result reproducible.
#[derive(Debug, Clone, Serialize)]
pub struct CandidateScore {
    pub score_format_version: u32,
    pub semantics: String,
    pub program: String,
    /// The candidate's rules hash, as `morpholog hash` prints it.
    pub program_hash: String,
    pub transitions_replayed: u64,
    pub invariants: Vec<InvariantScore>,
    /// Per-slice results when the replay was split into training and
    /// test slices; absent otherwise. The totals above cover both.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split: Option<SplitScore>,
}

/// The train/test split of one continuous replay. The test slice starts
/// from the state the training slice built. Each refusal belongs to the
/// slice holding the refused transition.
#[derive(Debug, Clone, Serialize)]
pub struct SplitScore {
    pub boundary: SplitBoundaryReport,
    pub train: SliceScore,
    pub test: SliceScore,
}

/// The boundary the split actually used, which may differ in form from
/// the request (a timestamp resolves to a transition).
#[derive(Debug, Clone, Serialize)]
pub struct SplitBoundaryReport {
    /// The boundary as requested, in canonical form.
    pub requested: String,
    /// The last training transition it resolved to.
    pub resolved_transition_id: String,
    /// That transition's commit instant (RFC 3339).
    pub resolved_committed_at: String,
}

/// One slice's share of the replay.
#[derive(Debug, Clone, Serialize)]
pub struct SliceScore {
    pub transitions_replayed: u64,
    pub invariants: Vec<SliceInvariantScore>,
}

/// One candidate invariant's refusals inside one slice. `initially_holds`
/// is only on the whole-history entry, since no slice owns the empty
/// initial state.
#[derive(Debug, Clone, Serialize)]
pub struct SliceInvariantScore {
    pub invariant: String,
    pub version: u32,
    pub would_refuse: u64,
    pub refused_transitions: Vec<String>,
}

/// One candidate invariant: the commits it would have refused. Only the
/// invariant is checked; the candidate's gates and transformations are not
/// replayed.
#[derive(Debug, Clone, Serialize)]
pub struct InvariantScore {
    pub invariant: String,
    pub version: u32,
    /// Whether the invariant held on the empty initial state. With
    /// `would_refuse: 0`, `false` means violated from the start, not
    /// vacuously held; the count alone cannot tell them apart.
    pub initially_holds: bool,
    pub would_refuse: u64,
    /// The `transition_id`s that would have been refused, in replay order.
    /// Unbounded.
    pub refused_transitions: Vec<String>,
}

/// One candidate scored over many cases in a single call (`evaluate
/// --packs`), saving a process per case. The candidate's identity appears
/// once; each case carries only its own result.
#[derive(Debug, Clone, Serialize)]
pub struct BatchScore {
    pub score_format_version: u32,
    pub semantics: String,
    pub program: String,
    pub program_hash: String,
    pub cases: Vec<CaseResult>,
}

/// The outcome for one case (pack) in a batch. A failing case (such as a
/// pack that does not verify) is recorded and the batch carries on.
#[derive(Debug, Clone, Serialize)]
pub struct CaseResult {
    pub pack: String,
    #[serde(flatten)]
    pub outcome: CaseOutcome,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CaseOutcome {
    Scored {
        transitions_replayed: u64,
        invariants: Vec<InvariantScore>,
    },
    Failed {
        error: String,
    },
}

/// Scores one candidate programme over a replayed history. The driver
/// calls [`observe_transition`] for each commit, in audit order, then
/// [`into_report`].
///
/// [`observe_transition`]: CandidateScorer::observe_transition
/// [`into_report`]: CandidateScorer::into_report
pub struct CandidateScorer<'p> {
    program_name: String,
    program_hash: String,
    invariants: &'p [Invariant],
    definitions: &'p [Definition],
    /// Whether each invariant held on the empty initial state, reported as
    /// `initially_holds`.
    initially_held: Vec<bool>,
    /// One impact plan per invariant, built once.
    plans: Vec<ImpactPlan>,
    refused: Vec<Vec<String>>,
    transitions: u64,
    /// Where the training slice ended: the boundary, the transition count
    /// and each invariant's refusal count at that point.
    split_mark: Option<(SplitBoundaryReport, u64, Vec<usize>)>,
}

impl<'p> CandidateScorer<'p> {
    pub fn new(program: &crate::ValidatedProgram<'p>) -> Result<Self, ScoreError> {
        let program = program.as_program();
        let pre = invariants_using_pre(program);
        if !pre.is_empty() {
            return Err(ScoreError::PreUnsupported(pre));
        }
        let empty = State::from_claims(Vec::new());
        let held = program
            .invariants
            .iter()
            .map(|inv| eval_invariant(inv, &empty, None, &program.definitions))
            .collect::<Result<Vec<_>, _>>()?;
        let refused = vec![Vec::new(); program.invariants.len()];
        Ok(Self {
            program_name: program.name.clone(),
            program_hash: canonical_hash(program),
            invariants: &program.invariants,
            definitions: &program.definitions,
            initially_held: held,
            plans: program
                .invariants
                .iter()
                .map(|inv| ImpactPlan::with_definitions(inv, &program.definitions))
                .collect(),
            refused,
            transitions: 0,
            split_mark: None,
        })
    }

    /// Mark the train/test boundary: transitions observed so far are the
    /// training slice, later ones the test slice. The replay does not
    /// restart. Panics if called twice.
    pub fn mark_split(&mut self, boundary: SplitBoundaryReport) {
        assert!(
            self.split_mark.is_none(),
            "mark_split called twice: one boundary per replay"
        );
        self.split_mark = Some((
            boundary,
            self.transitions,
            self.refused.iter().map(Vec::len).collect(),
        ));
    }

    /// Observe one committed transition: the state it left and the
    /// effective delta it made. An invariant is charged with it exactly
    /// when the commit gate would have refused it.
    pub fn observe_transition(
        &mut self,
        post: &State,
        effective: &EffectiveDelta,
        transition_id: &str,
    ) -> Result<(), EvalError> {
        self.transitions += 1;
        for (i, (inv, plan)) in self.invariants.iter().zip(&self.plans).enumerate() {
            let held = match plan.classify(&effective.asserted, &effective.retracted) {
                Impact::Untouched => continue,
                Impact::Unbounded => eval_invariant(inv, post, None, self.definitions)?,
                Impact::Bounded(cases) => {
                    eval_invariant_cases(inv, post, None, self.definitions, &cases)?
                }
            };
            if !held {
                self.refused[i].push(transition_id.to_string());
            }
        }
        Ok(())
    }

    pub fn into_report(self) -> CandidateScore {
        let split = self
            .split_mark
            .as_ref()
            .map(|(boundary, train_n, train_counts)| {
                let slice = |take_train: bool| SliceScore {
                    transitions_replayed: if take_train {
                        *train_n
                    } else {
                        self.transitions - train_n
                    },
                    invariants: self
                        .invariants
                        .iter()
                        .zip(&self.refused)
                        .zip(train_counts)
                        .map(|((inv, refused), &k)| {
                            let ids = if take_train {
                                &refused[..k]
                            } else {
                                &refused[k..]
                            };
                            SliceInvariantScore {
                                invariant: inv.name.to_string(),
                                version: inv.version,
                                would_refuse: ids.len() as u64,
                                refused_transitions: ids.to_vec(),
                            }
                        })
                        .collect(),
                };
                SplitScore {
                    boundary: boundary.clone(),
                    train: slice(true),
                    test: slice(false),
                }
            });
        let invariants = self
            .invariants
            .iter()
            .zip(self.initially_held)
            .zip(self.refused)
            .map(|((inv, initially_holds), refused)| InvariantScore {
                invariant: inv.name.to_string(),
                version: inv.version,
                initially_holds,
                would_refuse: refused.len() as u64,
                refused_transitions: refused,
            })
            .collect();
        CandidateScore {
            score_format_version: SCORE_FORMAT_VERSION,
            semantics: SCORE_SEMANTICS.to_string(),
            program: self.program_name,
            program_hash: self.program_hash,
            transitions_replayed: self.transitions,
            invariants,
            split,
        }
    }
}

#[cfg(test)]
mod tests {
    /// The scorer over a test programme, which must validate.
    fn scorer(program: &Program) -> Result<CandidateScorer<'_>, ScoreError> {
        CandidateScorer::new(&program.validated().expect("a test programme must validate"))
    }

    use super::*;
    use crate::ir_builder::{
        and, claim, defined, definition, exists, implies, invariant, not, pre, predicate, var,
    };
    use crate::state::{ClaimInstance, EvalValue};
    use rust_decimal::Decimal;

    /// `NoFlag` holds while no `Flagged(_)` claim exists, and is violated
    /// the moment one does.
    fn no_flag_program() -> Program {
        let inv = invariant("NoFlag", not(exists("x", claim("Flagged", vec![var("x")]))));
        program_with(vec![inv])
    }

    fn program_with(invariants: Vec<Invariant>) -> Program {
        Program {
            name: "candidate".into(),
            predicates: vec![
                predicate("Flagged").any("x").build(),
                predicate("Required").any("x").build(),
            ],
            intents: vec![],
            definitions: vec![],
            invariants,
            transformations: vec![],
            derived_claims: vec![],
        }
    }

    fn flagged() -> State {
        State::from_claims(vec![ClaimInstance {
            predicate: "Flagged".into(),
            args: vec![EvalValue::Decimal(Decimal::new(1, 0))],
        }])
    }

    fn empty() -> State {
        State::from_claims(Vec::new())
    }

    /// Drive the scorer from one state to the next, as the replay
    /// driver does: the effective delta is what changed between them.
    fn step(scorer: &mut CandidateScorer<'_>, pre: &State, post: &State, id: &str) {
        let asserted: Vec<ClaimInstance> = post
            .claims()
            .iter()
            .filter(|c| !pre.claims().iter().any(|p| p == *c))
            .cloned()
            .collect();
        let retracted: Vec<ClaimInstance> = pre
            .claims()
            .iter()
            .filter(|c| !post.claims().iter().any(|p| p == *c))
            .cloned()
            .collect();
        let effective = crate::admission::effective_delta(pre, &asserted, &retracted);
        scorer.observe_transition(post, &effective, id).unwrap();
    }

    #[test]
    fn fresh_violation_counted_once_then_again_when_it_reappears() {
        let program = no_flag_program();
        let mut scorer = scorer(&program).unwrap();
        // holds -> fails -> fails -> holds -> fails: only the two
        // introducing transitions (t1, t4) count, never the inherited t2.
        step(&mut scorer, &empty(), &flagged(), "t1");
        step(&mut scorer, &flagged(), &flagged(), "t2");
        step(&mut scorer, &flagged(), &empty(), "t3");
        step(&mut scorer, &empty(), &flagged(), "t4");
        let report = scorer.into_report();

        assert_eq!(report.transitions_replayed, 4);
        let inv = &report.invariants[0];
        assert_eq!(inv.invariant, "NoFlag");
        assert_eq!(inv.would_refuse, 2);
        assert_eq!(inv.refused_transitions, vec!["t1", "t4"]);
    }

    /// Order 1 is shipped unpaid, order 2 paid for and shipped, and order 3
    /// shipped unpaid. Order 2 is lawful in every spelling of the rule,
    /// though order 1 still breaks it.
    #[test]
    fn an_old_violation_is_not_counted_against_another_case_in_any_spelling() {
        let of = |predicate: &str, order: i64| ClaimInstance {
            predicate: predicate.into(),
            args: vec![EvalValue::Decimal(Decimal::new(order, 0))],
        };
        let at = |name: &str| claim(name, vec![var("o")]);
        let gone_out = definition("gone_out", vec!["o".into()], at("Shipped"));
        let unpaid = || and(vec![at("Shipped"), not(at("Paid"))]);
        let program = Program {
            predicates: vec![
                predicate("Shipped").any("order").build(),
                predicate("Paid").any("order").build(),
                predicate("Trading").build(),
            ],
            definitions: vec![gone_out],
            ..program_with(vec![
                invariant("written_out", implies(at("Shipped"), at("Paid"))),
                invariant(
                    "named",
                    implies(defined("gone_out", vec![var("o")]), at("Paid")),
                ),
                invariant("forbidden", not(unpaid())),
                invariant("forbidden_exists", not(exists("o", unpaid()))),
                invariant(
                    "nested",
                    implies(claim("Trading", vec![]), implies(at("Shipped"), at("Paid"))),
                ),
            ])
        };
        let trading = ClaimInstance {
            predicate: "Trading".into(),
            args: vec![],
        };
        let first = vec![trading, of("Shipped", 1)];
        let second = [first.clone(), vec![of("Paid", 2), of("Shipped", 2)]].concat();
        let third = [second.clone(), vec![of("Shipped", 3)]].concat();
        let [first, second, third] = [first, second, third].map(State::from_claims);

        let mut scorer = scorer(&program).unwrap();
        step(&mut scorer, &empty(), &first, "order_1");
        step(&mut scorer, &first, &second, "order_2");
        step(&mut scorer, &second, &third, "order_3");
        for rule in scorer.into_report().invariants {
            assert_eq!(
                rule.refused_transitions,
                ["order_1", "order_3"],
                "{}",
                rule.invariant
            );
        }
    }

    #[test]
    fn a_split_attributes_each_violation_to_its_introducing_slice() {
        let program = no_flag_program();
        let mut scorer = scorer(&program).unwrap();
        // t1 introduces a violation in the train slice; t2 (inherited)
        // never counts; t3 recovers; t4 introduces one in the test
        // slice. The whole-history totals cover both slices.
        step(&mut scorer, &empty(), &flagged(), "t1");
        step(&mut scorer, &flagged(), &flagged(), "t2");
        scorer.mark_split(SplitBoundaryReport {
            requested: "t2".to_string(),
            resolved_transition_id: "t2".to_string(),
            resolved_committed_at: "2026-01-01T00:00:00Z".to_string(),
        });
        step(&mut scorer, &flagged(), &empty(), "t3");
        step(&mut scorer, &empty(), &flagged(), "t4");
        let report = scorer.into_report();

        assert_eq!(report.transitions_replayed, 4);
        assert_eq!(report.invariants[0].would_refuse, 2);
        let split = report.split.expect("split was marked");
        assert_eq!(split.boundary.resolved_transition_id, "t2");
        assert_eq!(split.train.transitions_replayed, 2);
        assert_eq!(split.test.transitions_replayed, 2);
        assert_eq!(split.train.invariants[0].refused_transitions, vec!["t1"]);
        assert_eq!(split.test.invariants[0].refused_transitions, vec!["t4"]);
    }

    #[test]
    fn an_unsplit_report_serializes_without_a_split_field() {
        let program = no_flag_program();
        let report = scorer(&program).unwrap().into_report();
        let value = serde_json::to_value(&report).unwrap();
        assert!(
            value.get("split").is_none(),
            "unsplit reports must stay byte-identical to before the split existed"
        );
    }

    #[test]
    fn a_candidate_that_always_holds_refuses_nothing() {
        let program = no_flag_program();
        let mut scorer = scorer(&program).unwrap();
        step(&mut scorer, &empty(), &empty(), "t1");
        step(&mut scorer, &empty(), &empty(), "t2");
        let report = scorer.into_report();
        assert_eq!(report.invariants[0].would_refuse, 0);
        assert!(report.invariants[0].refused_transitions.is_empty());
    }

    #[test]
    fn a_vacuous_candidate_over_absent_predicates_refuses_nothing() {
        let program = no_flag_program();
        let other = State::from_claims(vec![ClaimInstance {
            predicate: "Other".into(),
            args: vec![EvalValue::Decimal(Decimal::new(9, 0))],
        }]);
        let mut scorer = scorer(&program).unwrap();
        step(&mut scorer, &empty(), &other, "t1");
        let report = scorer.into_report();
        assert_eq!(report.invariants[0].would_refuse, 0);
    }

    #[test]
    fn a_candidate_using_pre_is_rejected() {
        let inv = invariant(
            "UsesPre",
            pre(exists("x", claim("Flagged", vec![var("x")]))),
        );
        let program = program_with(vec![inv]);
        assert!(invariants_using_pre(&program).contains(&"UsesPre".to_string()));
        match scorer(&program) {
            Err(ScoreError::PreUnsupported(names)) => assert_eq!(names, vec!["UsesPre"]),
            Err(e) => panic!("expected PreUnsupported, got {e:?}"),
            Ok(_) => panic!("expected PreUnsupported, got a scorer"),
        }
    }

    #[test]
    fn initially_holds_distinguishes_violated_from_start_from_vacuous() {
        // `NeedsRequired` is violated on the empty state (nothing Required
        // exists); `NoFlag` holds vacuously. Both can show would_refuse 0,
        // so the flag is what tells them apart.
        let needs = invariant(
            "NeedsRequired",
            exists("x", claim("Required", vec![var("x")])),
        );
        let violated = scorer(&program_with(vec![needs])).unwrap().into_report();
        assert!(!violated.invariants[0].initially_holds);

        let vacuous = scorer(&no_flag_program()).unwrap().into_report();
        assert!(vacuous.invariants[0].initially_holds);
    }

    #[test]
    fn batch_case_outcomes_serialize_with_a_status_tag() {
        let scored = serde_json::to_value(CaseResult {
            pack: "case_1".to_string(),
            outcome: CaseOutcome::Scored {
                transitions_replayed: 1,
                invariants: vec![],
            },
        })
        .unwrap();
        assert_eq!(scored["pack"], "case_1");
        assert_eq!(scored["status"], "scored");
        assert_eq!(scored["transitions_replayed"], 1);

        let failed = serde_json::to_value(CaseResult {
            pack: "case_2".to_string(),
            outcome: CaseOutcome::Failed {
                error: "the pack does not verify".to_string(),
            },
        })
        .unwrap();
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["error"], "the pack does not verify");
    }

    #[test]
    fn report_carries_version_semantics_and_a_stable_hash() {
        let program = no_flag_program();
        let report = scorer(&program).unwrap().into_report();
        assert_eq!(report.score_format_version, SCORE_FORMAT_VERSION);
        assert_eq!(report.semantics, "case_bound_admission_v7");
        assert!(report.program_hash.starts_with("sha256:"));
        // Stable: the same programme hashes identically.
        let again = scorer(&no_flag_program()).unwrap().into_report();
        assert_eq!(report.program_hash, again.program_hash);
    }
}
