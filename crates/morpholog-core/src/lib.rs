//! Morpholog v0 semantic kernel.
//!
//! The synchronous, pure heart of Morpholog. It defines the IR
//! (invariants, transformations, claims, statements, expressions),
//! evaluates invariants against in-memory state, and exposes
//! [`PreparedProgram::propose`], which turns a proposed transformation into
//! either an accepted post-state or a rejected attempt. Evaluation takes a
//! validated programme: [`PreparedProgram`] or [`ValidatedProgram`].
//!
//! Does no I/O. The PostgreSQL persistence adapter lives in the separate
//! `morpholog-postgres` crate and wraps this kernel as an async boundary;
//! async must not infect this crate. Worked-example IR lives in the
//! `morpholog-examples` crate.
//!
//! The kernel is the trust boundary. It rejects malformed input with a typed
//! `EvalError`, never a `panic!`, and it never uses floating point. The lints
//! below enforce both. Internal `assert!` / `unreachable!` guards on
//! already-validated IR remain; they catch programmer error, not bad input.
//! Tests are exempt via this crate's `clippy.toml` (`allow-panic-in-tests`).
//! That file also refuses any clock, environment, file, stream, thread or
//! process access, and the lints below refuse printing.
//!
//! A match over the kernel's enums names every variant it handles, so a new
//! construct cannot pass through a walker under a `_` arm unnoticed: adding
//! a variant fails the build at each match until that match decides.
//! No loop runs over a hash map or set, whose order changes from run to
//! run, so the order of what a decision reports cannot depend on it.
#![warn(
    clippy::panic,
    clippy::float_arithmetic,
    clippy::wildcard_enum_match_arm,
    clippy::iter_over_hash_type,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::dbg_macro
)]
#![cfg_attr(
    not(feature = "measure"),
    allow(
        unreachable_pub,
        reason = "the measurement surface is public only under `measure`; the gate builds with every feature, so the lint still sees each item"
    )
)]

pub mod actor_repr;
mod admission;
mod also_refused;
pub mod format;
pub mod ir_builder;
pub mod numeric;

pub mod analysis;
pub mod calendar;
mod check;
mod codes;
mod controls;
mod cost;
mod coverage;
mod definitions;
mod derive;
pub mod digest;
mod disciplines;
mod eval;
pub mod execution;
mod explain;
pub mod fold;
mod guarantees;
mod hidden_names;
mod impact;
mod ir;
mod lint;
mod prepared;
mod propose;
mod reads;
mod recursion;
pub mod rehearse;
pub mod schema;
mod score;
mod split_names;
mod state;
mod sums;
mod validate;

pub use admission::{Admission, EffectiveDelta, effective_delta};
pub use analysis::{
    AnalysisError, ParamKind, has_admission_gate, predicates_asserted_by_stmt,
    predicates_read_by_stmt, predicates_referenced_by_derived, predicates_referenced_by_prop,
    predicates_written_by, related_parameters, transformation_param_kinds,
    transformations_asserting,
};
pub use controls::{
    ControlMatrix, GateControl, GateFrontLoad, GateRef, InvariantFrontLoad, TransformationControls,
    controls, render_controls,
};
pub use cost::grid_costs;
pub use coverage::{
    CoverageReport, CoverageTracker, CoverageVerdict, InvariantCoverage, RefusalCause, RefusalKind,
    TransformationUsage, render_coverage,
};
pub use definitions::resolve_defined_calls;
pub use disciplines::{
    InForceSignature, in_force_define_name, in_force_signature, lower_discipline_definitions,
    lower_disciplines, unique_keys,
};
pub use eval::{EvalError, RenderedClaim, eval_value_over, ordered_compare_error, ordered_sums};
#[cfg(feature = "memo-differential")]
pub use eval::{set_memo, set_numbering};
pub use explain::{
    BrokenCase, BrokenCases, ErrorRejection, Explanation, GateKind, GateRejection,
    InvariantRejection, MissingClaim, Rejection, TransitionRef, Verdict,
};
pub use guarantees::{Guarantee, guarantees, render_guarantees};
pub use impact::{Bounding, Impact, ImpactPlan, Widening};
pub use ir::{
    ArgDecl, ArithOp, Arity, Builtin, Claim, CompareOp, DeclaredKind, Definition, DefinitionBody,
    DefinitionName, DefinitionOrigin, DerivedClaim, DerivedValue, Discipline, ExtremumOp, Intent,
    IntentDecl, IntentName, Invariant, InvariantName, InvariantOrigin, LiteralDecimal, LoopBinding,
    OrderedDomain, PredicateArgKind, PredicateDecl, PredicateName, Program, Prop, RuleName, Stmt,
    Subject, SumSeed, Term, Transformation, TransformationName, Unit, Value, ValueExpr, Var,
};
pub use lint::{
    Joined, Lint, PYTHON_CLIENT_MEMBERS, PYTHON_KEYWORDS, Remedy, SharedWriterPeer,
    client_refuses_name, lints, shared_writer_lints,
};
pub use prepared::PreparedProgram;
#[cfg(any(test, feature = "measure"))]
#[doc(hidden)]
pub use propose::decide_staged_delta_with;
pub use propose::{
    BindOneOutcome, Compared, Decided, ForEachIterationTrace, ForIterationTrace, Outcome,
    RejectionReason, RequireOutcome, StagedDelta, SubjectSource, TraceEntry, TracedProposal,
    Transition, WitnessBinding, finish_staged_delta_with,
};
pub use reads::{
    Key, KeyedPattern, KnownTerm, Link, MAX_ELEMENT_KEYS, ReadFilter, ReadPlan, Row, WholeRead,
};
pub use recursion::RecursionRefusal;
pub use rehearse::{
    BrokenRule, Effect, FinalRecord, REHEARSAL_CONTRACT, REHEARSAL_FORMAT_VERSION,
    RecordedProposal, Rehearsal, RehearsalReport, RowClass, RowReport, RuleRefusals, Totals,
    Unreplayable, UnreplayableTotals,
};
pub use schema::{intent_arg_schema, transformation_arg_schema};
pub use score::{
    BatchScore, CandidateScore, CandidateScorer, CaseOutcome, CaseResult, InvariantScore,
    SCORE_FORMAT_VERSION, SCORE_SEMANTICS, ScoreError, SliceInvariantScore, SliceScore,
    SplitBoundaryReport, SplitScore, invariants_using_pre,
};
#[cfg(any(test, feature = "measure"))]
#[doc(hidden)]
pub use state::{Candidate, Layering, tally};
pub use state::{ClaimInstance, Claims, EvalValue, IntentInstance, State};
pub use sums::lower_sum_seeds;
pub use validate::{ValidatedProgram, ValidationContext, ValidationError, VocabularyKind};

/// The version of the kernel's semantics: what a validated programme means
/// when it is evaluated. It moves when the result of any public semantic
/// evaluation can change for the same programme, state and inputs: a
/// proposal's admitted change, emitted intents, rejection (rule, version,
/// witness) or error; an invariant's truth or error; a derived claim's rows
/// or error. Cost, plans, the compiled route, diagnostics, explanation
/// wording and wire formats are not semantics, and never move it.
///
/// Version 1 is the first semantics recorded, not the semantics of
/// everything before it. `runtime-semantics.md` lists what each version
/// changed.
pub const SEMANTICS_VERSION: u32 = 14;

#[cfg(test)]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "a test asserts one expected shape and fails on any other"
)]
mod kernel_tests;
