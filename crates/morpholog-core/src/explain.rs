//! The explanation engine: a deterministic, structured account of why a
//! proposed transition was admitted or rejected.
//!
//! Not a second evaluator: it runs [`propose_with_trace`], maps the trace
//! onto an [`Explanation`], and names candidate suppliers via
//! [`transformations_asserting`]. The words come only from predicate and
//! transformation names plus fixed templates, so an explanation is
//! reproducible.
//!
//! It looks one step deep: the positive claims a failing gate needed and
//! did not find. They are called claims, not evidence, because some are
//! authority, standing or prior use. It does not explain a blocker that is
//! present (`not X` where `X` holds), a failed comparison, or `exists` /
//! `or` alternatives, and it suggests no repairs. Those rejections carry
//! the reason with an empty `directly_missing_claims`.

use serde::{Deserialize, Serialize};

use crate::PreparedProgram;
use crate::also_refused::{self, Recording};
use crate::analysis::{related_parameters, transformations_asserting};
use crate::eval::render_eval_value;
use crate::ir::{Program, Transformation};
use crate::propose::{
    BindOneOutcome, Compared, Outcome, RejectionReason, RequireOutcome, SubjectSource, TraceEntry,
    TracedProposal, Transition, Vocabulary, WitnessBinding, propose_with_trace,
};
use crate::state::State;

/// A structured, deterministic explanation of one proposed transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Explanation {
    pub transition: TransitionRef,
    pub verdict: Verdict,
}

/// The transition the explanation is about, with its arguments and actor
/// rendered to short human strings (subjects bare, decimals as text,
/// dates ISO-8601).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionRef {
    pub transformation: String,
    pub args: Vec<String>,
    pub actor: String,
    /// The decision time the explanation used: against a database, the
    /// start of the read transaction its state came from; for a refusal,
    /// the refusing proposal's own. Absent when there was none, where a
    /// body that reads `decided_at` raises.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<jiff::Timestamp>,
}

/// Admissible, or rejected with a structured reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "built once per dry run and never moved in bulk; boxing the rejection would change every consumer's match"
)]
pub enum Verdict {
    Admissible,
    Rejected(Rejection),
}

/// Why a transition was rejected: a `require` / `bind_one` gate did not
/// hold ([`Rejection::Gate`]), the candidate state would violate an
/// invariant ([`Rejection::Invariant`]), or the kernel raised an error
/// first ([`Rejection::Error`], e.g. a multi-match `bind_one`, a type
/// mismatch, an unknown transformation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Rejection {
    Gate(GateRejection),
    Invariant(InvariantRejection),
    Error(ErrorRejection),
}

/// A `require` or `bind_one` gate that did not hold. `gate` is the
/// rendered gate expression; `statement_kind` says which of the two.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRejection {
    pub gate: String,
    /// The gate's stable name, when its author gave it one. Unlike `gate`,
    /// it survives rewording. A dry run has no rejection envelope to carry
    /// it, so it lives here too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    pub statement_kind: GateKind,
    /// The first positive claim the gate needed and did not find. It is
    /// not every claim that would make the gate pass. Empty when the gate
    /// failed on something other than a missing positive claim (a present
    /// blocker, a comparison).
    pub directly_missing_claims: Vec<MissingClaim>,
    /// The bindings the failing part was judged under, as a refusal of
    /// this proposal would carry them. The same walk, so a dry run and
    /// a refusal say the same values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub witness: Vec<WitnessBinding>,
    /// The comparison the diagnosis blamed, with its two values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compared: Option<Compared>,
    /// For a failed `or` of comparisons, each branch's two values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compared_branches: Vec<Compared>,
    /// The act's parameters a named gate reads, as a refusal of this
    /// proposal would carry them: the same walk. Possibly empty; `None`
    /// for an unnamed gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_parameters: Option<Vec<String>>,
    /// The other gates of the act that fail on this state and these
    /// arguments, in the order the body meets them; one that fails for two
    /// rows is here twice. At most 100, and none of them has a list of its
    /// own. Two may fail for one reason, and to mend them all may not be
    /// enough. Empty for a repeated `emit`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_refused: Vec<GateRejection>,
    /// Some of the body was not looked at for those: past the hundredth,
    /// past an error, or past a window longer than its gate allows. It does
    /// not say that more would be found.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub also_refused_cut: bool,
}

/// Which kind of gate rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateKind {
    Require,
    BindOne,
    /// An `emit` that repeats an intent of the same act.
    Emit,
}

/// The candidate state would violate this invariant. `rule` is the
/// rendered invariant body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantRejection {
    pub name: String,
    pub rule: String,
    /// The bindings at the violation, as a refusal of this proposal
    /// would carry them: the same walk, so a dry run and a refusal name
    /// the same case. Empty when the failing part binds nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub witness: Vec<WitnessBinding>,
    /// The comparison the diagnosis blamed, with its two values, as a
    /// refusal of this proposal would carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compared: Option<Compared>,
    /// For a failed `or` of comparisons, each branch's two values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compared_branches: Vec<Compared>,
}

/// The kernel raised an error before reaching a verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorRejection {
    pub message: String,
}

/// A positive claim conjunct the failing gate is directly missing under
/// the current bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingClaim {
    pub predicate: String,
    pub rendered: String,
    /// Transformations that admit this predicate. A candidate only: it may
    /// not be able to supply this exact claim for this actor, arguments or
    /// state, since it has gates of its own.
    pub candidate_supplier_transformations: Vec<String>,
}

/// Explain why `transition` is admissible or rejected against
/// `pre_state`. Pure: it runs the kernel in memory and reads the trace,
/// so for the same state, transition and sequence of `subjects` it gives
/// one explanation.
pub(crate) fn explain(
    prepared: &PreparedProgram,
    transition: &Transition,
    pre_state: &State,
    subjects: &mut dyn SubjectSource,
) -> Explanation {
    explain_step(prepared, transition, pre_state, subjects).0
}

/// Explanations of acts in order, each against the state the acts before
/// it left: the kernel's verdict over the sequence. Ends with the first
/// act that is not admissible.
pub(crate) fn explain_acts(
    prepared: &PreparedProgram,
    transitions: &[Transition],
    pre_state: &State,
    subjects: &mut dyn SubjectSource,
) -> Vec<Explanation> {
    let mut explanations = Vec::with_capacity(transitions.len());
    let mut state = std::borrow::Cow::Borrowed(pre_state);
    for transition in transitions {
        let (explanation, after) = explain_step(prepared, transition, &state, subjects);
        explanations.push(explanation);
        match after {
            Some(after) => state = std::borrow::Cow::Owned(after),
            None => break,
        }
    }
    explanations
}

/// One explanation, and the candidate state when the act is admissible.
fn explain_step(
    prepared: &PreparedProgram,
    transition: &Transition,
    pre_state: &State,
    subjects: &mut dyn SubjectSource,
) -> (Explanation, Option<State>) {
    let program = prepared.program();
    let transition_ref = TransitionRef {
        transformation: transition.transformation_name.to_string(),
        args: transition.args.iter().map(render_eval_value).collect(),
        actor: transition.actor.to_string(),
        decided_at: transition.decided_at,
    };

    let Some(transformation) = prepared.transformation(&transition.transformation_name) else {
        let explanation = Explanation {
            transition: transition_ref,
            verdict: Verdict::Rejected(Rejection::Error(ErrorRejection {
                message: format!(
                    "no transformation named `{}` in program `{}`",
                    transition.transformation_name, program.name
                ),
            })),
        };
        return (explanation, None);
    };

    let mut subjects = Recording::of(subjects);
    let traced = propose_with_trace(
        Vocabulary::of(prepared),
        transformation,
        transition,
        pre_state,
        &prepared.admission(),
        &mut subjects,
    );
    let mut after = None;
    let verdict = match traced {
        TracedProposal::Errored { error, .. } => {
            Verdict::Rejected(Rejection::Error(ErrorRejection {
                message: error.to_string(),
            }))
        }
        TracedProposal::Completed {
            outcome: Outcome::Accepted {
                candidate_state, ..
            },
            ..
        } => {
            after = Some(candidate_state);
            Verdict::Admissible
        }
        TracedProposal::Completed {
            outcome: Outcome::Rejected { reason },
            trace,
        } => {
            let mut rejection = rejection_of(program, transformation, &reason, &trace);
            if let Rejection::Gate(gate) = &mut rejection
                && gate.statement_kind != GateKind::Emit
            {
                let failures = also_refused::failures(
                    Vocabulary::of(prepared),
                    transformation,
                    transition,
                    pre_state,
                    &program.definitions,
                    &mut subjects.replayed(),
                );
                // The first is this refusal, met again.
                gate.also_refused = failures
                    .found
                    .into_iter()
                    .skip(1)
                    .filter_map(|(reason, entry)| {
                        match rejection_of(program, transformation, &reason, &[entry]) {
                            Rejection::Gate(gate) => Some(gate),
                            Rejection::Invariant(_) | Rejection::Error(_) => None,
                        }
                    })
                    .collect();
                gate.also_refused_cut = failures.cut;
            }
            Verdict::Rejected(rejection)
        }
    };

    let explanation = Explanation {
        transition: transition_ref,
        verdict,
    };
    (explanation, after)
}

impl Explanation {
    /// Render this explanation as deterministic prose, built only from
    /// names and fixed templates.
    pub fn render(&self) -> String {
        let mut head = format!(
            "{}({}) proposed by {}",
            self.transition.transformation,
            self.transition.args.join(", "),
            self.transition.actor,
        );
        if let Some(at) = self.transition.decided_at {
            head.push_str(&format!("\nDecision time: {at}"));
        }
        let mut out = match &self.verdict {
            Verdict::Admissible => format!("Admissible: {head}"),
            Verdict::Rejected(rejection) => {
                let mut s = format!("Rejected: {head}\n");
                match rejection {
                    Rejection::Gate(gate) => {
                        push_gate(&mut s, "Gate not satisfied", gate);
                        for other in &gate.also_refused {
                            push_gate(&mut s, "This gate fails too", other);
                        }
                        if gate.also_refused_cut {
                            s.push_str(
                                "\nSome of the act was not looked at for other failing gates.\n",
                            );
                        }
                    }
                    Rejection::Invariant(inv) => {
                        s.push_str(&format!(
                            "\nWould violate invariant `{}`:\n  {}\n",
                            inv.name, inv.rule,
                        ));
                        push_witness(&mut s, &inv.witness);
                        push_compared(&mut s, inv.compared.as_ref(), &inv.compared_branches);
                    }
                    Rejection::Error(err) => {
                        s.push_str(&format!("\nError: {}\n", err.message));
                    }
                }
                s
            }
        };
        // One trailing newline is noise; callers add their own.
        while out.ends_with('\n') {
            out.pop();
        }
        out
    }
}

/// Map the failing trace entry onto a structured rejection. The kernel
/// stops at the first failure, so there is one. The witness comes from
/// the reason itself, the one descent the refusal made; the trace
/// supplies the missing claims. The reason's text is the fallback for
/// the case where no entry is found, which should not happen.
fn rejection_of(
    program: &Program,
    transformation: &Transformation,
    reason: &RejectionReason,
    trace: &[TraceEntry],
) -> Rejection {
    let witness = reason.witness().to_vec();
    let (compared, branches) = reason.compared();
    let (compared, compared_branches) = (compared.cloned(), branches.to_vec());
    let (gate, rule, statement_kind, missing) = match (reason, failing_entry(trace)) {
        (RejectionReason::RepeatedIntent { rendered, .. }, _) => {
            (rendered, None, GateKind::Emit, [].as_slice())
        }
        (
            _,
            Some(TraceEntry::Require {
                expression,
                name,
                outcome:
                    RequireOutcome::Rejected {
                        directly_missing_claims,
                        ..
                    },
            }),
        ) => (
            expression,
            name.as_deref(),
            GateKind::Require,
            directly_missing_claims.as_slice(),
        ),
        (
            _,
            Some(TraceEntry::BindOne {
                expression,
                name,
                outcome:
                    BindOneOutcome::NoMatch {
                        directly_missing_claims,
                        ..
                    },
            }),
        ) => (
            expression,
            name.as_deref(),
            GateKind::BindOne,
            directly_missing_claims.as_slice(),
        ),
        (
            _,
            Some(TraceEntry::InvariantCheck {
                name, expression, ..
            }),
        ) => {
            return Rejection::Invariant(InvariantRejection {
                name: name.to_string(),
                rule: expression.clone(),
                witness,
                compared,
                compared_branches,
            });
        }
        _ => {
            return Rejection::Error(ErrorRejection {
                message: reason.to_string(),
            });
        }
    };
    let directly_missing_claims = missing
        .iter()
        .map(|claim| MissingClaim {
            predicate: claim.predicate.clone(),
            rendered: claim.rendered.clone(),
            candidate_supplier_transformations: transformations_asserting(
                program,
                &claim.predicate,
            ),
        })
        .collect();
    Rejection::Gate(GateRejection {
        gate: gate.clone(),
        rule: rule.map(ToString::to_string),
        statement_kind,
        directly_missing_claims,
        witness,
        compared,
        compared_branches,
        related_parameters: rule.and_then(|rule| related_parameters(transformation, rule)),
        also_refused: Vec::new(),
        also_refused_cut: false,
    })
}

/// Find the trace entry that caused a rejection: a rejecting `Require`, a
/// no-match `BindOne`, or a failed `InvariantCheck`. Scans from the end,
/// where the failure was recorded, into the last iteration of a `For` or a
/// `ForEach` and into the branch an `If` took.
fn failing_entry(trace: &[TraceEntry]) -> Option<&TraceEntry> {
    for entry in trace.iter().rev() {
        match entry {
            TraceEntry::Require {
                outcome: RequireOutcome::Rejected { .. },
                ..
            }
            | TraceEntry::BindOne {
                outcome: BindOneOutcome::NoMatch { .. },
                ..
            }
            | TraceEntry::InvariantCheck { held: false, .. } => return Some(entry),
            TraceEntry::For { iterations, .. } => {
                if let Some(last) = iterations.last()
                    && let Some(inner) = failing_entry(&last.trace)
                {
                    return Some(inner);
                }
            }
            TraceEntry::ForEach { iterations, .. } => {
                if let Some(last) = iterations.last()
                    && let Some(inner) = failing_entry(&last.trace)
                {
                    return Some(inner);
                }
            }
            TraceEntry::If { trace, .. } => {
                if let Some(inner) = failing_entry(trace) {
                    return Some(inner);
                }
            }
            TraceEntry::Require { .. }
            | TraceEntry::BindOne { .. }
            | TraceEntry::Let { .. }
            | TraceEntry::LetNewSubject { .. }
            | TraceEntry::Assert { .. }
            | TraceEntry::Retract { .. }
            | TraceEntry::Emit { .. }
            | TraceEntry::InvariantCheck { .. } => {}
        }
    }
    None
}

/// The bindings a rejection was judged under, one per line, so the
/// rendering names the case the JSON names.
fn push_witness(s: &mut String, witness: &[WitnessBinding]) {
    if witness.is_empty() {
        return;
    }
    s.push_str("  judged under:\n");
    for w in witness {
        let item = w.index.map_or(String::new(), |i| format!(" (item {i})"));
        s.push_str(&format!(
            "    {}{item} = {}\n",
            w.var,
            render_eval_value(&w.value)
        ));
    }
}

/// A failing gate, the case it failed for and the claims it did not find.
fn push_gate(s: &mut String, heading: &str, gate: &GateRejection) {
    s.push_str(&format!("\n{heading}:\n  {}\n", gate.gate));
    push_witness(s, &gate.witness);
    push_compared(s, gate.compared.as_ref(), &gate.compared_branches);
    if gate.directly_missing_claims.is_empty() {
        return;
    }
    s.push_str("\nDirectly missing claims:\n");
    for claim in &gate.directly_missing_claims {
        s.push_str(&format!("  - {}\n", claim.rendered));
        if claim.candidate_supplier_transformations.is_empty() {
            s.push_str(&format!(
                "      (no transformation in this model asserts {})\n",
                claim.predicate,
            ));
        } else {
            s.push_str("      candidate supplier transformations:\n");
            for supplier in &claim.candidate_supplier_transformations {
                s.push_str(&format!("        - {supplier}\n"));
            }
        }
    }
}

/// The blamed comparison as a reader prints it: the two values and the
/// operator, as the source spells it. A failed `or` prints each branch.
fn push_compared(s: &mut String, compared: Option<&Compared>, branches: &[Compared]) {
    let line = |c: &Compared| {
        format!(
            "{} {} {} did not hold",
            render_eval_value(&c.left),
            c.op,
            render_eval_value(&c.right)
        )
    };
    if let Some(c) = compared {
        s.push_str(&format!("  compared: {}\n", line(c)));
    }
    if !branches.is_empty() {
        s.push_str("  compared, each branch:\n");
        for c in branches {
            s.push_str(&format!("    {}\n", line(c)));
        }
    }
}
