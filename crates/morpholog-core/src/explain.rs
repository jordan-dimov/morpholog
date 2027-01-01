//! The explanation engine: a deterministic, structured account of why a
//! proposed transition was admitted or rejected.
//!
//! Not a second evaluator: the kernel decides, and a refusal it made, or
//! one a database made, is described by [`explain_refusal`], which names
//! candidate suppliers via [`transformations_asserting`]. The words come
//! only from predicate and transformation names plus fixed templates, so
//! an explanation is reproducible.
//!
//! It looks one step deep: the positive claims a failing gate needed and
//! did not find. They are called claims, not evidence, because some are
//! authority, standing or prior use. It does not explain a blocker that is
//! present (`not X` where `X` holds), a failed comparison, or `exists` /
//! `or` alternatives, and it suggests no repairs. Those rejections carry
//! the reason with an empty `directly_missing_claims`.

use serde::{Deserialize, Serialize};

use crate::PreparedProgram;
use crate::admission::effective_delta;
use crate::also_refused::{self, Recording};
use crate::analysis::{related_parameters, transformations_asserting};
use crate::eval::render_eval_value;
use crate::format::format_prop_inline;
use crate::ir::{Program, Transformation};
use crate::propose::{
    BindOneOutcome, Compared, RejectionReason, RequireOutcome, StagedDelta, SubjectSource,
    TraceEntry, TraceSink, Transition, Vocabulary, WitnessBinding, broken_cases, judge_invariants,
    stage_delta_inner,
};
use crate::state::{Candidate, State, StateRef};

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
    /// The failing cases of this rule, of those admission checked, in the
    /// order it meets them: the first is the one above. At most
    /// [`BrokenCases::AT_MOST`]. Empty for a rule that is not an `implies`
    /// or a `forall`, which has no cases to tell apart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub broken_cases: Vec<BrokenCase>,
    /// How many cases failed, listed or not. Absent with no list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broken_in_all: Option<usize>,
}

/// One case a rule on the record fails for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokenCase {
    /// Which case: every name the rule's left side binds, with its value.
    pub case: Vec<WitnessBinding>,
    /// What failed in it. Two cases can have one witness, since a named
    /// condition gives its own parameters.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub witness: Vec<WitnessBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compared: Option<Compared>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compared_branches: Vec<Compared>,
}

/// The failing cases of one refused rule: those listed, and how many there
/// are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrokenCases {
    pub listed: Vec<BrokenCase>,
    pub in_all: usize,
}

impl BrokenCases {
    /// The most that are listed. The rest are counted.
    pub const AT_MOST: usize = 100;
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
    let Some(transformation) = prepared.transformation(&transition.transformation_name) else {
        return (unknown(prepared, transition), None);
    };
    let mut subjects = Recording::of(subjects);
    let admission = prepared.admission();
    let judged = stage_delta_inner(
        Vocabulary::of(prepared),
        transformation,
        transition,
        pre_state,
        admission.definitions(),
        &mut TraceSink::Off,
        &mut subjects,
    )
    .and_then(|staged| match staged {
        StagedDelta::Rejected { reason } => Ok(Err((reason, None))),
        StagedDelta::Staged {
            asserted,
            retracted,
            ..
        } => {
            let effective = effective_delta(pre_state, &asserted, &retracted);
            let candidate = Candidate::new(pre_state, &asserted, &retracted);
            let view = StateRef::Candidate(&candidate);
            let off = &mut TraceSink::Off;
            match judge_invariants(view, pre_state, &admission, &effective, off)? {
                None => Ok(Ok(pre_state.with_delta(&asserted, &retracted))),
                Some(reason) => {
                    let broken = match &reason {
                        RejectionReason::Invariant { name, .. } => {
                            broken_cases(name, view, pre_state, &admission, &effective)?
                        }
                        RejectionReason::Require { .. }
                        | RejectionReason::BindNone { .. }
                        | RejectionReason::RepeatedIntent { .. } => None,
                    };
                    Ok(Err((reason, broken)))
                }
            }
        }
    });
    match judged {
        Err(error) => (errored(transition, error.to_string()), None),
        Ok(Ok(candidate_state)) => {
            let explanation = Explanation {
                transition: TransitionRef::of(transition),
                verdict: Verdict::Admissible,
            };
            (explanation, Some(candidate_state))
        }
        Ok(Err((reason, broken))) => {
            let replayed = &mut subjects.replayed();
            let explanation =
                explain_refusal(prepared, transition, pre_state, &reason, broken, replayed);
            (explanation, None)
        }
    }
}

/// The explanation of a refusal already made, whoever judged it. Nothing
/// is decided again: an invariant is described from `reason` and the
/// failing cases its checker found, `broken`, and a gate by one walk of the body over `pre_state`, which meets the deciding
/// gate first and then the others that fail.
///
/// `subjects` gives the subjects the refused run drew, then new ones.
pub(crate) fn explain_refusal(
    prepared: &PreparedProgram,
    transition: &Transition,
    pre_state: &State,
    reason: &RejectionReason,
    broken: Option<BrokenCases>,
    subjects: &mut dyn SubjectSource,
) -> Explanation {
    let Some(transformation) = prepared.transformation(&transition.transformation_name) else {
        return unknown(prepared, transition);
    };
    let witness = reason.witness().to_vec();
    let (compared, branches) = reason.compared();
    let (compared, compared_branches) = (compared.cloned(), branches.to_vec());
    let rejection = match reason {
        RejectionReason::Invariant { name, .. } => prepared.invariant(name).map(|invariant| {
            Rejection::Invariant(InvariantRejection {
                name: name.to_string(),
                rule: format_prop_inline(&invariant.body),
                witness,
                compared,
                compared_branches,
                broken_in_all: broken.as_ref().map(|broken| broken.in_all),
                broken_cases: broken.map_or_else(Vec::new, |broken| broken.listed),
            })
        }),
        RejectionReason::RepeatedIntent { rendered, .. } => Some(Rejection::Gate(GateRejection {
            gate: rendered.clone(),
            rule: None,
            statement_kind: GateKind::Emit,
            directly_missing_claims: Vec::new(),
            witness,
            compared,
            compared_branches,
            related_parameters: None,
            also_refused: Vec::new(),
            also_refused_cut: false,
        })),
        RejectionReason::Require { .. } | RejectionReason::BindNone { .. } => {
            let program = prepared.program();
            let failures = also_refused::failures(
                Vocabulary::of(prepared),
                transformation,
                transition,
                pre_state,
                &program.definitions,
                subjects,
            );
            let mut found = failures.found.iter();
            found
                .next()
                .and_then(|(_, entry)| gate_of(program, transformation, reason, entry))
                .map(|mut gate| {
                    gate.also_refused = found
                        .filter_map(|(reason, entry)| {
                            gate_of(program, transformation, reason, entry)
                        })
                        .collect();
                    gate.also_refused_cut = failures.cut;
                    Rejection::Gate(gate)
                })
        }
    };
    // None only if the walk missed the refusal it was given.
    rejection.map_or_else(
        || errored(transition, reason.to_string()),
        |rejection| Explanation {
            transition: TransitionRef::of(transition),
            verdict: Verdict::Rejected(rejection),
        },
    )
}

impl TransitionRef {
    fn of(transition: &Transition) -> Self {
        Self {
            transformation: transition.transformation_name.to_string(),
            args: transition.args.iter().map(render_eval_value).collect(),
            actor: transition.actor.to_string(),
            decided_at: transition.decided_at,
        }
    }
}

fn errored(transition: &Transition, message: String) -> Explanation {
    Explanation {
        transition: TransitionRef::of(transition),
        verdict: Verdict::Rejected(Rejection::Error(ErrorRejection { message })),
    }
}

fn unknown(prepared: &PreparedProgram, transition: &Transition) -> Explanation {
    errored(
        transition,
        format!(
            "no transformation named `{}` in program `{}`",
            transition.transformation_name,
            prepared.program().name
        ),
    )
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
                        // A condition's own names are all its witness has.
                        if let Some(first) = inv.broken_cases.first()
                            && first.case.iter().any(|w| !inv.witness.contains(w))
                        {
                            s.push_str("  for the case:\n");
                            push_case(&mut s, &first.case);
                        }
                        push_witness(&mut s, &inv.witness);
                        push_compared(&mut s, inv.compared.as_ref(), &inv.compared_branches);
                        push_other_cases(&mut s, inv);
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

/// A failed gate as an explanation tells it. The case comes from the
/// reason, and the claims it did not find from the statement's own trace.
fn gate_of(
    program: &Program,
    transformation: &Transformation,
    reason: &RejectionReason,
    entry: &TraceEntry,
) -> Option<GateRejection> {
    let (gate, rule, statement_kind, missing) = match entry {
        TraceEntry::Require {
            expression,
            name,
            outcome:
                RequireOutcome::Rejected {
                    directly_missing_claims,
                    ..
                },
        } => (
            expression,
            name.as_deref(),
            GateKind::Require,
            directly_missing_claims,
        ),
        TraceEntry::BindOne {
            expression,
            name,
            outcome:
                BindOneOutcome::NoMatch {
                    directly_missing_claims,
                    ..
                },
        } => (
            expression,
            name.as_deref(),
            GateKind::BindOne,
            directly_missing_claims,
        ),
        TraceEntry::Require { .. }
        | TraceEntry::BindOne { .. }
        | TraceEntry::Let { .. }
        | TraceEntry::LetNewSubject { .. }
        | TraceEntry::Assert { .. }
        | TraceEntry::Retract { .. }
        | TraceEntry::Emit { .. }
        | TraceEntry::For { .. }
        | TraceEntry::ForEach { .. }
        | TraceEntry::If { .. }
        | TraceEntry::InvariantCheck { .. } => return None,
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
    let (compared, branches) = reason.compared();
    Some(GateRejection {
        gate: gate.clone(),
        rule: rule.map(ToString::to_string),
        statement_kind,
        directly_missing_claims,
        witness: reason.witness().to_vec(),
        compared: compared.cloned(),
        compared_branches: branches.to_vec(),
        related_parameters: rule.and_then(|rule| related_parameters(transformation, rule)),
        also_refused: Vec::new(),
        also_refused_cut: false,
    })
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

fn push_case(s: &mut String, case: &[WitnessBinding]) {
    for w in case {
        s.push_str(&format!(
            "    {} = {}\n",
            w.var,
            render_eval_value(&w.value)
        ));
    }
}

/// The failing cases after the one the refusal names, and how many are not
/// listed.
fn push_other_cases(s: &mut String, inv: &InvariantRejection) {
    for other in inv.broken_cases.iter().skip(1) {
        s.push_str("\nThis case fails too:\n");
        push_case(s, &other.case);
        if other.witness != other.case {
            push_witness(s, &other.witness);
        }
        push_compared(s, other.compared.as_ref(), &other.compared_branches);
    }
    let unlisted = inv
        .broken_in_all
        .map_or(0, |all| all.saturating_sub(inv.broken_cases.len()));
    if unlisted > 0 {
        s.push_str(&format!(
            "\n{unlisted} more failing cases are not listed.\n"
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
