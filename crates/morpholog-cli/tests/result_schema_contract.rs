//! The outcome-envelope contract, pinned from both sides.
//!
//! `schema --result` embeds a hand-written JSON Schema. This suite checks
//! it in two layers over one set of goldens (`tests/golden/envelopes/*.json`):
//!
//! 1. **Reality**: each golden is byte-equal to a freshly serialized real
//!    value (`PgProposalOutcome`, `explain()` output, an `OutboxRow`), or to
//!    a composite built the way the command builds it. Any serde change
//!    shows up here.
//! 2. **Pin**: each golden validates against its `$defs` entry in
//!    `result.json` (discriminants, required keys, no extra keys, formats)
//!    via a small walker. Each string under a `pattern` on the accepted
//!    path is then held to it by PostgreSQL's regular expressions, which
//!    read these patterns, a lookahead included, as JSON Schema does.
//!
//! The generated Python client's `test_envelopes.py` loads the same
//! goldens, so binary, schema and client answer to one sample set.
//!
//! To regenerate after a deliberate contract change:
//! `UPDATE_GOLDENS=1 cargo test -p morpholog-cli --test result_schema_contract`

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::ir_builder::{
    assert_, claim, div, implies, invariant, le, let_, not, params, predicate, program, require,
    sub, term, transformation, var,
};
use morpholog_core::{
    BatchScore, CandidateScorer, CaseOutcome, CaseResult, ClaimInstance, Compared, CoverageTracker,
    EvalValue, IntentInstance, RecordedProposal, RefusalKind, Rehearsal, SplitBoundaryReport,
    State, Subject, Transition, WitnessBinding, effective_delta,
};
use morpholog_postgres::{
    AnchorEvidence, AtomicAct, AuditRow, AuditedInvariantCheck, Checkpoint, CheckpointOutcome,
    CheckpointWitnesses, JudgedSignature, ListDifference, ListsVerification, OutboxRow,
    PackVerdict, PackVerificationReport, PgAtomicOutcome, PgProposalOutcome, PrefixPackManifest,
    RebindingScope, ReplayConflict, RoleRebinding, RoleRebindings, RowInclusionProof,
    SelectiveEvidencePack, SelectivePackManifest, SelectiveVerification, TreeHeadSignature,
    TreeVerification, VerifyOutcome, VerifyReport, ViewsVerification, WindowEvidencePack,
    WindowPackManifest, WindowVerification, WitnessScheme, WitnessStanding, WitnessVerdict,
    WitnessesReport,
};
use morpholog_postgres::{
    CheckpointMatch, Completeness, Evaluation, EvaluationReceipt, ProgramMatch, ReceiptCheckpoint,
    ReceiptForm, ReceiptQuery, ReceiptVerificationReport, VerdictKind,
};
use morpholog_test_support::{explain, prepare};
use rust_decimal::Decimal;
use std::path::PathBuf;
use std::str::FromStr;

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/envelopes")
}

/// Assert `value` serializes byte-equal to the named golden - or, under
/// `UPDATE_GOLDENS=1`, write the golden instead.
fn assert_golden(name: &str, value: &serde_json::Value) {
    let path = golden_dir().join(name);
    let rendered = format!("{}\n", serde_json::to_string_pretty(value).unwrap());
    if std::env::var_os("UPDATE_GOLDENS").is_some() {
        std::fs::create_dir_all(golden_dir()).unwrap();
        std::fs::write(&path, &rendered).unwrap();
        return;
    }
    let on_disk = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing golden {name} ({e}); run with UPDATE_GOLDENS=1"));
    assert_eq!(
        on_disk, rendered,
        "{name} drifted from the binary's real serialization; if the \
         contract change is deliberate, regenerate with UPDATE_GOLDENS=1 \
         and update result.json to match"
    );
}

/// A code keeps its spelling and its meaning. The list shows a spelling that changed or went;
/// the meaning is for whoever reviews the change.
#[test]
fn diagnostic_codes_are_the_committed_list() {
    use morpholog_cli::envelopes::CheckCode;
    let mut codes = [
        morpholog_core::ValidationError::CODES,
        morpholog_core::Lint::CODES,
        CheckCode::CODES,
    ]
    .concat();
    codes.sort_unstable();
    for pair in codes.windows(2) {
        assert_ne!(pair[0], pair[1], "two categories share a code");
    }
    assert_golden("../diagnostic_codes.json", &to_value(&codes));
}

fn to_value<T: serde::Serialize>(v: &T) -> serde_json::Value {
    serde_json::to_value(v).unwrap()
}

fn bound() -> morpholog_cli::envelopes::CheckedCases {
    morpholog_cli::envelopes::CheckedCases {
        because: None,
        kind: "bound",
    }
}

fn whole(because: &str) -> morpholog_cli::envelopes::CheckedCases {
    morpholog_cli::envelopes::CheckedCases {
        because: Some(because.to_string()),
        kind: "whole",
    }
}

/// Like [`assert_golden`], but pins the exact bytes `print_json` emits
/// rather than the `Value` form, which re-sorts keys. For envelopes whose
/// field order (or a `flatten`) is the wire order.
fn assert_golden_bytes<T: serde::Serialize>(name: &str, value: &T) {
    let path = golden_dir().join(name);
    let rendered = format!("{}\n", serde_json::to_string_pretty(value).unwrap());
    if std::env::var_os("UPDATE_GOLDENS").is_some() {
        std::fs::create_dir_all(golden_dir()).unwrap();
        std::fs::write(&path, &rendered).unwrap();
        return;
    }
    let on_disk = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing golden {name} ({e}); run with UPDATE_GOLDENS=1"));
    assert_eq!(
        on_disk, rendered,
        "{name} drifted from the binary's real serialization; if the \
         contract change is deliberate, regenerate with UPDATE_GOLDENS=1 \
         and update result.json to match"
    );
}

// ============================================================
// Sample values - fixed inputs, deterministic output.
// ============================================================

fn sample_uuid() -> uuid::Uuid {
    uuid::Uuid::from_str("01900000-0000-7000-8000-000000000001").unwrap()
}

/// One claim whose args exercise every tagged-value variant.
fn kitchen_sink_claim() -> ClaimInstance {
    ClaimInstance {
        predicate: "EveryKind".into(),
        args: vec![
            EvalValue::Subject(Subject::from("acct_1")),
            EvalValue::Decimal(Decimal::from_str("100.50").unwrap()),
            EvalValue::Bool(true),
            EvalValue::Date(jiff::civil::date(2026, 6, 1)),
            EvalValue::Timestamp(jiff::Timestamp::from_str("2026-06-01T12:00:00Z").unwrap()),
            EvalValue::Duration(jiff::SignedDuration::from_str("PT6H").unwrap()),
            EvalValue::Quantity {
                amount: Decimal::from_str("25000").unwrap(),
                unit: "USD".into(),
            },
            EvalValue::Collection(vec![EvalValue::Subject(Subject::from("nested"))]),
        ],
    }
}

/// A price written `1.00` in one act and `1` in a later one.
fn respelt_claim() -> morpholog_postgres::RespeltClaim {
    let priced = |price: &str, by: u128| morpholog_postgres::ClaimRead {
        claim: ClaimInstance {
            predicate: "Price".into(),
            args: vec![
                EvalValue::Subject(Subject::from("TTF")),
                EvalValue::Decimal(Decimal::from_str(price).unwrap()),
            ],
        },
        asserted_in: uuid::Uuid::from_u128(by),
    };
    morpholog_postgres::RespeltClaim {
        first: priced("1.00", 0x0190_0000_0000_7000_8000_0000_0000_0001),
        again: priced("1", 0x0190_0000_0000_7000_8000_0000_0000_0002),
    }
}

const REFUSED_QUANTITY: &str = "parameter `quantity` is Decimal but `1e10` does not match the \
    schema pattern ^-?(0|[1-9]\\d*)(\\.\\d+)?$ (no leading `+`, no leading zeros except \"0\", no \
    trailing dot, no exponent, no empty string).";
const SEVERAL_UNKNOWN: &str =
    "--args-named contains unknown parameter(s) `qty`, `side`; expected: trade, quantity.";

fn committed_outcome() -> PgProposalOutcome {
    PgProposalOutcome::Committed {
        transition_id: sample_uuid(),
        actor: Subject::from("alex"),
        asserted_claims: vec![kitchen_sink_claim()],
        new_claims: 1,
        retracted_claims: vec![ClaimInstance {
            predicate: "Flag".into(),
            args: vec![EvalValue::Subject(Subject::from("acct_1"))],
        }],
        emitted_intents: vec![IntentInstance {
            name: "AccountOpened".into(),
            args: vec![EvalValue::Subject(Subject::from("acct_1"))],
        }],
        drawn_subjects: sample_draws(),
    }
}

fn sample_draws() -> Vec<Subject> {
    vec![
        Subject::from("01900000-0000-7000-8000-00000000000a"),
        Subject::from("01900000-0000-7000-8000-00000000000b"),
    ]
}

/// `transact`: one decision, three shapes; the session adds `row`.
fn atomic_committed() -> PgAtomicOutcome {
    let PgProposalOutcome::Committed {
        actor,
        asserted_claims,
        retracted_claims,
        emitted_intents,
        ..
    } = committed_outcome()
    else {
        unreachable!()
    };
    PgAtomicOutcome::Committed {
        acts: vec![
            AtomicAct {
                actor: actor.clone(),
                asserted_claims,
                new_claims: 1,
                drawn_subjects: sample_draws(),
                emitted_intents: Vec::new(),
                retracted_claims: Vec::new(),
                row: 1,
                transition_id: sample_uuid(),
            },
            AtomicAct {
                actor,
                asserted_claims: Vec::new(),
                new_claims: 0,
                drawn_subjects: Vec::new(),
                emitted_intents,
                retracted_claims,
                row: 2,
                transition_id: uuid::Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0002),
            },
        ],
    }
}

fn rejected_outcome() -> PgProposalOutcome {
    PgProposalOutcome::Rejected {
        reason: "invariant `no_flagged_accounts` violated".to_string(),
        rule: Some("no_flagged_accounts".to_string()),
        witness: Vec::new(),
        compared: None,
        compared_branches: Vec::new(),
        explanation: None,
        refused_by: morpholog_postgres::RefusedBy::Invariant,
    }
}

/// The comparison a refused gate or rule blames, with its two values.
fn compared_sample() -> Compared {
    Compared {
        op: "<=".to_string(),
        left: EvalValue::Decimal(Decimal::from(152_000)),
        right: EvalValue::Decimal(Decimal::new(979_118, 1)),
    }
}

/// The same rejection, carrying the values the rule was reading. Both
/// shapes are pinned, since a refusal with no single witness still emits
/// the plain envelope.
fn rejected_with_witness_outcome() -> PgProposalOutcome {
    PgProposalOutcome::Rejected {
        reason: "invariant `no_flagged_accounts` violated".to_string(),
        rule: Some("no_flagged_accounts".to_string()),
        witness: witness_sample(),
        compared: None,
        compared_branches: Vec::new(),
        explanation: None,
        refused_by: morpholog_postgres::RefusedBy::Invariant,
    }
}

/// The witness both rejection goldens share.
fn witness_sample() -> Vec<WitnessBinding> {
    vec![
        WitnessBinding::new(
            "account".into(),
            EvalValue::Subject(Subject::from("acct_1")),
        ),
        WitnessBinding::new(
            "exposure".into(),
            EvalValue::Decimal(rust_decimal::Decimal::new(10550, 2)),
        ),
    ]
}

/// A tiny programme exercising every explanation verdict: a gate that
/// can be missing its claim, an invariant the gated path then violates,
/// and a transformation that is cleanly admissible.
fn explanation_program() -> morpholog_core::Program {
    let p = program("envelopes")
        .predicates(vec![
            predicate("Account").subject("account_id").build(),
            predicate("Flag").subject("account_id").build(),
        ])
        .invariants(vec![
            invariant(
                "no_flagged_accounts",
                implies(
                    claim("Account", vec![var("a")]),
                    not(claim("Flag", vec![var("a")])),
                ),
            ),
            // A top-level negation binds nothing, so its violation has no
            // witness to carry.
            invariant(
                "acct_2_is_never_flagged",
                not(claim(
                    "Flag",
                    vec![morpholog_core::ir_builder::subj("acct_2")],
                )),
            ),
        ])
        .transformations(vec![
            transformation(
                "flag_account",
                params(&["account_id"]),
                vec![assert_("Flag", vec![var("account_id")])],
            ),
            transformation(
                "open_account",
                params(&["account_id"]),
                vec![
                    require(claim("Flag", vec![var("account_id")])),
                    assert_("Account", vec![var("account_id")]),
                ],
            ),
        ])
        .build();
    p.validate().expect("the sample programme validates");
    p
}

fn transition(name: &str) -> Transition {
    Transition {
        transformation_name: name.into(),
        args: vec![EvalValue::Subject(Subject::from("acct_1"))],
        actor: Subject::from("alex"),
        decided_at: None,
    }
}

fn flagged_state() -> State {
    State::from_claims(vec![ClaimInstance {
        predicate: "Flag".into(),
        args: vec![EvalValue::Subject(Subject::from("acct_1"))],
    }])
}

// ============================================================
// Reality layer: goldens are the binary's real serialization.
// ============================================================

/// An approval act whose gate reads one parameter through a pattern and
/// one directly, for the refusal goldens that name them.
const APPROVALS: &str = "program approvals
predicate ApprovalLimit(approver: Subject, doc: Subject, limit: Decimal)
predicate Approved(doc: Subject, amount: Decimal)
transformation approve(doc, amount, memo):
    require within_approval_limit: ApprovalLimit(actor, doc, limit) and amount <= limit
    admit Approved(doc, amount)
";

/// Refusals by a named gate carry the parameters it reads, as every route
/// prints them: through `envelopes::with_related_parameters`.
#[test]
fn a_refusal_by_a_named_gate_names_its_parameters_as_pinned() {
    use morpholog_cli::envelopes::with_related_parameters;
    use morpholog_postgres::RefusedBy;
    let prepared =
        morpholog_core::PreparedProgram::new(morpholog_surface::parse_program(APPROVALS).unwrap())
            .unwrap();
    let approve: morpholog_core::TransformationName = "approve".into();
    let refusal = |refused_by| PgProposalOutcome::Rejected {
        reason: "require `within_approval_limit` failed".to_string(),
        rule: Some("within_approval_limit".to_string()),
        witness: Vec::new(),
        compared: None,
        compared_branches: Vec::new(),
        explanation: None,
        refused_by,
    };
    let enriched = |outcome: &PgProposalOutcome| {
        with_related_parameters(
            to_value(outcome),
            &prepared,
            &[&approve],
            outcome.refused_gate(),
        )
    };
    let rejected = enriched(&refusal(RefusedBy::Gate));
    assert_eq!(
        rejected["related_parameters"],
        serde_json::json!(["doc", "amount"])
    );
    assert_golden("rejected_gate_with_related_parameters.json", &rejected);
    let atomic_outcome = PgAtomicOutcome::Rejected {
        act: 2,
        reason: "require `within_approval_limit` failed".to_string(),
        rule: Some("within_approval_limit".to_string()),
        witness: Vec::new(),
        compared: None,
        compared_branches: Vec::new(),
        explanation: None,
        refused_by: RefusedBy::Gate,
    };
    let atomic = with_related_parameters(
        to_value(&atomic_outcome),
        &prepared,
        &[&approve, &approve],
        atomic_outcome.refused_gate(),
    );
    assert_golden("transact_rejected_with_related_parameters.json", &atomic);
    // An invariant's refusal carries none, even under a name a gate of
    // the act also has: `rule` names either, the origin tells them apart.
    for outcome in [refusal(RefusedBy::Invariant), rejected_outcome()] {
        let invariant = enriched(&outcome);
        assert!(invariant.get("related_parameters").is_none(), "{invariant}");
    }
}

#[test]
fn run_outcomes_serialize_as_pinned() {
    assert_golden("committed.json", &to_value(&committed_outcome()));
    assert_golden("rejected.json", &to_value(&rejected_outcome()));
    assert_golden(
        "rejected_gate_with_witness.json",
        &to_value(&PgProposalOutcome::Rejected {
            reason: "require `within_approval_limit` failed: ApprovalLimit(actor, doc, limit) and amount <= limit did not hold over pre-state".to_string(),
            rule: Some("within_approval_limit".to_string()),
            witness: gate_witness_sample(),
            compared: None,
            compared_branches: Vec::new(),
            explanation: None,
            refused_by: morpholog_postgres::RefusedBy::Gate,
        }),
    );
    // A gate in a loop over a list: the item has its place in the list.
    let mut item = WitnessBinding::new("doc".into(), EvalValue::Subject(Subject::from("inv_4")));
    item.index = Some(3);
    assert_golden(
        "rejected_gate_in_a_loop.json",
        &to_value(&PgProposalOutcome::Rejected {
            reason: "require `on_file` failed: Invoice(doc) did not hold over pre-state"
                .to_string(),
            rule: Some("on_file".to_string()),
            witness: vec![item],
            compared: None,
            compared_branches: Vec::new(),
            explanation: None,
            refused_by: morpholog_postgres::RefusedBy::Gate,
        }),
    );
    // The values the failing comparison compared, beside the witness.
    assert_golden(
        "rejected_gate_with_compared.json",
        &to_value(&PgProposalOutcome::Rejected {
            reason: "require `within_approval_limit` failed: ApprovalLimit(actor, doc, limit) and amount <= limit did not hold over pre-state".to_string(),
            rule: Some("within_approval_limit".to_string()),
            witness: gate_witness_sample(),
            compared: Some(compared_sample()),
            compared_branches: Vec::new(),
            explanation: None,
            refused_by: morpholog_postgres::RefusedBy::Gate,
        }),
    );
    // A rule compares a number no decimal holds; the refusal reports it
    // exactly, in the witness and the comparison.
    let share = fraction_sample();
    assert_golden(
        "rejected_gate_with_fraction.json",
        &to_value(&PgProposalOutcome::Rejected {
            reason: "require failed: share >= 10 did not hold over pre-state".to_string(),
            rule: None,
            witness: vec![WitnessBinding::new("share".into(), share.clone())],
            compared: Some(Compared {
                op: ">=".to_string(),
                left: share,
                right: EvalValue::Decimal(Decimal::from(10)),
            }),
            compared_branches: Vec::new(),
            explanation: None,
            refused_by: morpholog_postgres::RefusedBy::Gate,
        }),
    );
    // A failed `or` of comparisons: each branch's values, no single blame.
    assert_golden(
        "rejected_gate_with_compared_branches.json",
        &to_value(&PgProposalOutcome::Rejected {
            reason: "require `shrinks` failed: before <= cap or after < before did not hold over pre-state".to_string(),
            rule: Some("shrinks".to_string()),
            witness: gate_witness_sample(),
            compared: None,
            compared_branches: compared_branches_sample(),
            explanation: None,
            refused_by: morpholog_postgres::RefusedBy::Gate,
        }),
    );
    assert_golden(
        "rejected_with_witness.json",
        &to_value(&rejected_with_witness_outcome()),
    );
}

/// `20 / 3`, as the kernel computes it: a value only evaluation makes.
fn fraction_sample() -> EvalValue {
    use morpholog_core::ir_builder::dec;
    let quotient = div(term(dec("20")), term(dec("3")));
    let value = morpholog_core::eval_value_over(&quotient, &std::collections::HashMap::new(), &[])
        .expect("a literal quotient evaluates alone")
        .expect("20 / 3 is a value");
    assert!(matches!(value, EvalValue::Fraction(_)), "{value:?}");
    value
}

/// A refusal reports a fraction; a claim, an intent or an argument never
/// carries one, so the schema admits it in the first and refuses it in
/// the others.
#[test]
fn a_fraction_is_reported_never_kept() {
    let schema = result_schema();
    let defs = schema.get("$defs").expect("$defs");
    let refused: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(golden_dir().join("rejected_gate_with_fraction.json")).unwrap(),
    )
    .unwrap();
    validate(&refused, &defs["rejected"], defs, "rejected").expect("a refusal reports a fraction");
    let fraction = refused["compared"]["left"].clone();
    let mut committed: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(golden_dir().join("committed.json")).unwrap(),
    )
    .unwrap();
    validate(&committed, &defs["committed"], defs, "committed")
        .expect("the golden validates as it stands");
    committed["asserted_claims"][0]["args"][1] = fraction;
    assert!(
        validate(&committed, &defs["committed"], defs, "committed").is_err(),
        "a committed claim carries a fraction"
    );
}

/// The two branches of a refused `or`: over the cap, and growing.
fn compared_branches_sample() -> Vec<Compared> {
    let d = |n: i64| EvalValue::Decimal(Decimal::from(n));
    vec![
        Compared {
            op: "<=".to_string(),
            left: d(20),
            right: d(10),
        },
        Compared {
            op: "<".to_string(),
            left: d(30),
            right: d(20),
        },
    ]
}

/// `explanation_program` with its gate named, and nothing else changed.
fn named_gate_program() -> morpholog_core::Program {
    let mut p = explanation_program();
    for t in &mut p.transformations {
        for stmt in &mut t.body {
            if let morpholog_core::Stmt::Require { name, .. } = stmt {
                *name = Some("account_is_not_flagged".into());
            }
        }
    }
    p
}

/// An act two gates refuse, the second unnamed, before one that divides by
/// nought.
fn several_gates_program() -> morpholog_core::Program {
    morpholog_surface::parse_program(
        "program several
predicate Account(account: Subject)
transformation open(account):
    admit Account(account)
transformation transfer(account, amount: Decimal):
    require amount_positive: 0 < amount
    require Account(account)
    require ratio_small: 1 / amount < 1
",
    )
    .expect("the programme parses")
}

/// A rule that fails for two accounts on one figure, through a condition
/// with a name of its own.
fn two_cases_program() -> morpholog_core::Program {
    morpholog_surface::parse_program(
        "program two_cases
predicate Balance(account: Subject, amount: Decimal)
define enough(held): 10 <= held
invariant has_enough: Balance(account, amount) implies enough(amount)
transformation open(first, second):
    admit Balance(first, 5)
    admit Balance(second, 5)
",
    )
    .expect("the programme parses")
}

/// A programme whose statements reach every trace step kind, so the goldens
/// cover each arm of the union.
fn traced_program() -> morpholog_core::Program {
    use morpholog_core::ir_builder::{
        bind_one_named, emit, for_, for_each, if_, let_, let_new_subject, require_named, retract,
        term,
    };
    program("traced")
        .predicates(vec![
            predicate("Account").subject("account").build(),
            predicate("Approved").subject("account").build(),
            predicate("Draft").subject("account").build(),
            predicate("Seen").subject("item").build(),
            predicate("Note").subject("note").build(),
        ])
        .intents(vec![morpholog_core::IntentDecl {
            name: "Notified".into(),
            args: vec![morpholog_core::ArgDecl {
                name: "account".into(),
                kind: morpholog_core::PredicateArgKind::Subject,
            }],
        }])
        .invariants(vec![invariant(
            "approved_accounts_are_known",
            implies(
                claim("Approved", vec![var("account")]),
                claim("Account", vec![var("account")]),
            ),
        )])
        .transformations(vec![
            transformation(
                "walk",
                params(&["account", "items"]),
                vec![
                    bind_one_named("the_account", claim("Account", vec![var("account")])),
                    require_named(
                        "not_yet_approved",
                        not(claim("Approved", vec![var("account")])),
                    ),
                    let_("copy", term(var("account"))),
                    let_new_subject("receipt"),
                    retract("Draft", vec![var("account")]),
                    assert_("Approved", vec![var("account")]),
                    for_(
                        "item",
                        term(var("items")),
                        vec![assert_("Seen", vec![var("item")])],
                    ),
                    for_each(
                        "Note",
                        vec![var("note")],
                        vec![assert_("Seen", vec![var("note")])],
                    ),
                    if_(
                        claim("Draft", vec![var("account")]),
                        vec![let_("kept", term(var("copy")))],
                        vec![assert_("Seen", vec![var("receipt")])],
                    ),
                    emit("Notified", vec![var("account")]),
                ],
            ),
            // Admits standing with no account behind it, so the invariant
            // check fails and the trace records held: false.
            transformation(
                "orphan",
                params(&["account"]),
                vec![assert_("Approved", vec![var("account")])],
            ),
            // An unbound lookup over ambiguous state: a kernel error, and
            // the only way to reach BindOneOutcome::MultipleMatches.
            transformation(
                "pick_note",
                params(&[]),
                vec![
                    bind_one_named("any_note", claim("Note", vec![var("note")])),
                    assert_("Seen", vec![var("note")]),
                ],
            ),
        ])
        .build()
}

/// One real `propose_with_trace` run: the outcome and the trace from the
/// same call. Mixing runs could pin a pairing the runtime never produces.
fn traced_run(
    name: &str,
    args: Vec<EvalValue>,
    pre: &State,
) -> (PgProposalOutcome, Vec<morpholog_core::TraceEntry>) {
    use morpholog_core::{Outcome, RejectionReason, TracedProposal};
    use morpholog_test_support::propose_with_trace;
    let p = traced_program();
    let t = p.transformations.iter().find(|t| t.name == *name).unwrap();
    let transition = Transition {
        transformation_name: t.name.clone(),
        args,
        actor: Subject::from("alex"),
        decided_at: None,
    };
    // `walk` draws once; a fixed source makes the receipt's list the
    // subject the trace shows.
    let fresh = Subject::from("01900000-0000-7000-8000-00000000000f");
    let mut source = std::iter::once(fresh.clone());
    let traced = propose_with_trace(&p, &transition, pre, &mut source);
    let drawn_subjects = if source.next().is_none() {
        vec![fresh]
    } else {
        Vec::new()
    };
    match traced {
        TracedProposal::Completed { outcome, trace } => {
            let envelope = match outcome {
                Outcome::Accepted {
                    asserted_claims,
                    retracted_claims,
                    emitted_intents,
                    ..
                } => PgProposalOutcome::Committed {
                    transition_id: sample_uuid(),
                    actor: transition.actor.clone(),
                    new_claims: morpholog_core::effective_delta(
                        pre,
                        &asserted_claims,
                        &retracted_claims,
                    )
                    .asserted
                    .len(),
                    asserted_claims,
                    retracted_claims,
                    emitted_intents,
                    drawn_subjects,
                },
                Outcome::Rejected { reason } => PgProposalOutcome::Rejected {
                    reason: reason.to_string(),
                    explanation: None,
                    refused_by: match &reason {
                        RejectionReason::Invariant { .. } => {
                            morpholog_postgres::RefusedBy::Invariant
                        }
                        _ => morpholog_postgres::RefusedBy::Gate,
                    },
                    // Matched off the variant, the way the adapter does it.
                    rule: match &reason {
                        RejectionReason::Invariant { name, .. } => Some(name.to_string()),
                        RejectionReason::Require { name, .. }
                        | RejectionReason::BindNone { name, .. } => {
                            name.as_ref().map(ToString::to_string)
                        }
                        RejectionReason::RepeatedIntent { .. } => None,
                    },
                    witness: match &reason {
                        RejectionReason::Invariant { witness, .. } => witness.clone(),
                        _ => Vec::new(),
                    },
                    compared: reason.compared().0.cloned(),
                    compared_branches: Vec::new(),
                },
            };
            let mut trace = trace;
            pin_fresh_subjects(&mut trace);
            (envelope, trace)
        }
        TracedProposal::Errored { error, .. } => panic!("expected a decision, got {error:?}"),
    }
}

/// The kernel-error path, which carries a trace of its own: the statements
/// that ran before the error, ending in the ambiguous lookup.
fn errored_run() -> (morpholog_core::EvalError, Vec<morpholog_core::TraceEntry>) {
    use morpholog_core::TracedProposal;
    use morpholog_test_support::propose_with_trace;
    let p = traced_program();
    let t = p
        .transformations
        .iter()
        .find(|t| t.name == "pick_note")
        .unwrap();
    let transition = Transition {
        transformation_name: t.name.clone(),
        args: vec![],
        actor: Subject::from("alex"),
        decided_at: None,
    };
    let pre = State::from_claims(vec![
        ClaimInstance {
            predicate: "Note".into(),
            args: vec![EvalValue::Subject(Subject::from("note_1"))],
        },
        ClaimInstance {
            predicate: "Note".into(),
            args: vec![EvalValue::Subject(Subject::from("note_2"))],
        },
    ]);
    match propose_with_trace(
        &p,
        &transition,
        &pre,
        &mut morpholog_postgres::runtime_subjects(),
    ) {
        TracedProposal::Errored { error, trace } => (error, trace),
        TracedProposal::Completed { outcome, .. } => {
            panic!("expected a kernel error, got {outcome:?}")
        }
    }
}

/// A `let x = new Subject()` step mints a fresh UUIDv7 each run. Replace
/// that subject, and only it, with a fixed one; every other byte is what
/// the runtime produced.
fn pin_fresh_subjects(trace: &mut [morpholog_core::TraceEntry]) {
    use morpholog_core::TraceEntry;
    for entry in trace.iter_mut() {
        match entry {
            TraceEntry::LetNewSubject { subject, .. } => {
                *subject =
                    EvalValue::Subject(Subject::from("01900000-0000-7000-8000-00000000000f"));
            }
            TraceEntry::For { iterations, .. } => {
                for it in iterations.iter_mut() {
                    pin_fresh_subjects(&mut it.trace);
                }
            }
            TraceEntry::ForEach { iterations, .. } => {
                for it in iterations.iter_mut() {
                    pin_fresh_subjects(&mut it.trace);
                }
            }
            TraceEntry::If { trace, .. } => pin_fresh_subjects(trace),
            _ => {}
        }
    }
}

fn account_state(extra: &[&str]) -> State {
    let mut claims = vec![
        ClaimInstance {
            predicate: "Account".into(),
            args: vec![EvalValue::Subject(Subject::from("acct_1"))],
        },
        ClaimInstance {
            predicate: "Draft".into(),
            args: vec![EvalValue::Subject(Subject::from("acct_1"))],
        },
        ClaimInstance {
            predicate: "Note".into(),
            args: vec![EvalValue::Subject(Subject::from("note_1"))],
        },
    ];
    for p in extra {
        claims.push(ClaimInstance {
            predicate: (*p).into(),
            args: vec![EvalValue::Subject(Subject::from("acct_1"))],
        });
    }
    State::from_claims(claims)
}

fn walk_args() -> Vec<EvalValue> {
    vec![
        EvalValue::Subject(Subject::from("acct_1")),
        EvalValue::Collection(vec![EvalValue::Subject(Subject::from("item_1"))]),
    ]
}

#[test]
fn explanations_serialize_as_pinned() {
    let p = explanation_program();
    let admissible = explain(
        &p,
        &transition("flag_account"),
        &State::from_claims(vec![]),
        &mut morpholog_postgres::runtime_subjects(),
    );
    let gate = explain(
        &p,
        &transition("open_account"),
        &State::from_claims(vec![]),
        &mut morpholog_postgres::runtime_subjects(),
    );
    let invariant_violated = explain(
        &p,
        &transition("open_account"),
        &flagged_state(),
        &mut morpholog_postgres::runtime_subjects(),
    );
    let error = explain(
        &p,
        &transition("no_such_transformation"),
        &flagged_state(),
        &mut morpholog_postgres::runtime_subjects(),
    );
    assert_golden("explanation_admissible.json", &to_value(&admissible));
    // Through the session, the same explanation carries the request row,
    // and the decision time it was judged at, since a session always
    // explains against the database.
    let mut in_session = to_value(&admissible);
    in_session["row"] = serde_json::json!(4);
    in_session["transition"]["decided_at"] = serde_json::json!("2026-11-15T09:30:00.123456Z");
    assert_golden("explanation_session.json", &in_session);
    assert_golden("explanation_gate.json", &to_value(&gate));
    // Both shapes: an unnamed gate omits `rule` (above), a named one
    // carries it.
    let named = explain(
        &named_gate_program(),
        &transition("open_account"),
        &State::from_claims(vec![]),
        &mut morpholog_postgres::runtime_subjects(),
    );
    assert_golden("explanation_gate_named.json", &to_value(&named));
    // Another gate past the refusing one, then one that cannot be worked out.
    let several = explain(
        &several_gates_program(),
        &Transition {
            transformation_name: "transfer".into(),
            args: vec![
                EvalValue::Subject(Subject::from("acct_1")),
                EvalValue::Decimal(0.into()),
            ],
            actor: Subject::from("alex"),
            decided_at: None,
        },
        &State::from_claims(vec![]),
        &mut morpholog_postgres::runtime_subjects(),
    );
    assert_golden("explanation_gate_also_refused.json", &to_value(&several));
    assert_golden(
        "transact_rejected_with_explanation.json",
        &to_value(&PgAtomicOutcome::Rejected {
            act: 1,
            reason: "the first gate failed".to_string(),
            rule: None,
            witness: Vec::new(),
            compared: None,
            compared_branches: Vec::new(),
            explanation: Some(Box::new(several)),
            refused_by: morpholog_postgres::RefusedBy::Gate,
        }),
    );
    assert_golden("explanation_invariant.json", &to_value(&invariant_violated));
    let two_cases = explain(
        &two_cases_program(),
        &Transition {
            transformation_name: "open".into(),
            args: ["acct_1", "acct_2"]
                .map(|id| EvalValue::Subject(Subject::from(id)))
                .to_vec(),
            actor: Subject::from("alex"),
            decided_at: None,
        },
        &State::from_claims(vec![]),
        &mut morpholog_postgres::runtime_subjects(),
    );
    assert_golden("explanation_broken_cases.json", &to_value(&two_cases));
    let no_witness = explain(
        &p,
        &Transition {
            transformation_name: "flag_account".into(),
            args: vec![EvalValue::Subject(Subject::from("acct_2"))],
            actor: Subject::from("alex"),
            decided_at: None,
        },
        &State::from_claims(vec![]),
        &mut morpholog_postgres::runtime_subjects(),
    );
    assert_golden(
        "explanation_invariant_no_witness.json",
        &to_value(&no_witness),
    );
    assert_golden("explanation_error.json", &to_value(&error));
    // Several acts as one decision: the first admitted, the second
    // refused against the state the first would leave, both at one time.
    let at: jiff::Timestamp = "2026-11-15T09:30:00.123456Z".parse().unwrap();
    let acts: Vec<Transition> = ["flag_account", "open_account"]
        .into_iter()
        .map(|name| Transition {
            decided_at: Some(at),
            ..transition(name)
        })
        .collect();
    let explained = morpholog_core::PreparedProgram::new(p)
        .unwrap()
        .explain_acts(
            &acts,
            &State::from_claims(vec![]),
            &mut morpholog_postgres::runtime_subjects(),
        );
    let mut explained = serde_json::json!({ "acts": explained });
    assert_golden("explained_acts.json", &explained);
    explained["row"] = serde_json::json!(4);
    assert_golden("explained_acts_session.json", &explained);
}

/// The rejection log's row shape, with and without a witness. Embedders
/// read `inspect rejections`, so its shape must not drift.
#[test]
fn rejection_rows_serialize_as_pinned() {
    let base = morpholog_postgres::RejectionRow {
        rejection_id: sample_uuid(),
        transformation_name: "issue_invoice".into(),
        arguments: vec![EvalValue::Subject(Subject::from("inv_1"))],
        actor: Subject::from("alex"),
        kind: "invariant".to_string(),
        rule: "line_net_is_the_rounded_recompute".to_string(),
        invariant_version: Some(1),
        reason: "invariant `line_net_is_the_rounded_recompute` violated".to_string(),
        witness: Some(witness_sample()),
        compared: None,
        compared_branches: None,
        rejected_at: "2026-06-01T12:00:00Z".parse::<jiff::Timestamp>().unwrap(),
    };
    assert_golden("rejection_row.json", &to_value(&base));
    // A gate refusal has no witness and no version: the keys are absent,
    // not null.
    let gate = morpholog_postgres::RejectionRow {
        kind: "require".to_string(),
        rule: "actor_has_authority_for_amount".to_string(),
        invariant_version: None,
        reason: "require `actor_has_authority_for_amount` failed: MayApprove(actor, doc) did not hold over pre-state".to_string(),
        witness: None,
        compared: None,
        ..base
    };
    assert_golden("rejection_row_gate.json", &to_value(&gate));
    // A gate refusal judged under bindings keeps them, as an invariant's
    // row keeps its witness.
    let gate_with_witness = morpholog_postgres::RejectionRow {
        witness: Some(gate_witness_sample()),
        ..gate
    };
    assert_golden(
        "rejection_row_gate_with_witness.json",
        &to_value(&gate_with_witness),
    );
    let gate_with_compared = morpholog_postgres::RejectionRow {
        compared: Some(compared_sample()),
        ..gate_with_witness
    };
    assert_golden(
        "rejection_row_gate_with_compared.json",
        &to_value(&gate_with_compared),
    );
    let gate_with_branches = morpholog_postgres::RejectionRow {
        compared: None,
        compared_branches: Some(compared_branches_sample()),
        ..gate_with_compared
    };
    assert_golden(
        "rejection_row_gate_with_compared_branches.json",
        &to_value(&gate_with_branches),
    );
    // Integers past the decimal range are fractions over 1, a quantity's
    // with its unit.
    let [past, below, weight] = past_range_sample();
    let past_range = morpholog_postgres::RejectionRow {
        rule: "under_the_largest_decimal".to_string(),
        reason: "require `under_the_largest_decimal` failed: past < 79228162514264337593543950335 did not hold over pre-state".to_string(),
        compared: Some(Compared {
            op: "<".to_string(),
            left: past.clone(),
            right: EvalValue::Decimal(Decimal::MAX),
        }),
        compared_branches: None,
        witness: Some(
            [("past", past), ("below", below), ("weight", weight)]
                .into_iter()
                .map(|(var, value)| WitnessBinding::new(var.into(), value))
                .collect(),
        ),
        ..gate_with_branches
    };
    assert_golden(
        "rejection_row_past_the_decimal_range.json",
        &to_value(&past_range),
    );
}

/// `MAX + 1`, `0 - (MAX + 1)` and `MAX t + 1 t`, as the kernel computes
/// them.
fn past_range_sample() -> [EvalValue; 3] {
    use morpholog_core::ir_builder::{add, dec, qty};
    let max = Decimal::MAX.to_string();
    let past = add(term(dec(&max)), term(dec("1")));
    [
        past.clone(),
        sub(term(dec("0")), past),
        add(term(qty(&max, "t")), term(qty("1", "t"))),
    ]
    .map(|expr| {
        let value = morpholog_core::eval_value_over(&expr, &std::collections::HashMap::new(), &[])
            .expect("a literal sum evaluates alone")
            .expect("a value");
        assert!(matches!(value, EvalValue::Fraction(_)), "{value:?}");
        value
    })
}

/// The witness a refused gate carries: the parameters and what the
/// conjuncts before the failing one bound.
fn gate_witness_sample() -> Vec<WitnessBinding> {
    vec![
        WitnessBinding::new("doc".into(), EvalValue::Subject(Subject::from("inv_1"))),
        WitnessBinding::new("limit".into(), EvalValue::Decimal(Decimal::from(5000))),
    ]
}

fn provisioned_index(
    action: morpholog_postgres::IndexAction,
    name: &str,
    predicate: &str,
    position: usize,
    required_by: &[&str],
    detail: &str,
) -> morpholog_postgres::IndexPlanEntry {
    let reconciled = action != morpholog_postgres::IndexAction::Stale;
    morpholog_postgres::IndexPlanEntry {
        action,
        index_name: name.to_string(),
        predicate: predicate.to_string(),
        positions: vec![position],
        representation: "vk1",
        expression_sql: if reconciled {
            format!("morpholog.claim_digest(morpholog.value_key_v1(arguments -> {position}))")
        } else {
            String::new()
        },
        partial_predicate_sql: if reconciled {
            format!("predicate_name = '{predicate}'")
        } else {
            String::new()
        },
        detail: detail.to_string(),
        required_by: required_by.iter().map(ToString::to_string).collect(),
        needed_by: Vec::new(),
    }
}

/// `entry`, with what in the named programmes needs it.
fn needing(
    mut entry: morpholog_postgres::IndexPlanEntry,
    needs: &[(&str, morpholog_postgres::NeedKind, &str)],
) -> morpholog_postgres::IndexPlanEntry {
    entry.needed_by = needs
        .iter()
        .map(|(program, kind, name)| morpholog_postgres::IndexNeed {
            program: (*program).to_string(),
            kind: *kind,
            name: (*name).to_string(),
        })
        .collect();
    entry
}

fn provisioned_statistics(
    action: morpholog_postgres::StatisticsAction,
    positions: &[usize],
    required_by: &[&str],
    detail: &str,
) -> morpholog_postgres::StatisticsPlanEntry {
    let spelled: Vec<String> = positions.iter().map(ToString::to_string).collect();
    morpholog_postgres::StatisticsPlanEntry {
        action,
        statistics_name: format!("morpholog_cs_vk1_p{}", spelled.join("_")),
        positions: positions.to_vec(),
        expression_sql: String::new(),
        detail: detail.to_string(),
        required_by: required_by.iter().map(ToString::to_string).collect(),
    }
}

/// `inspect guarantees --json`: the core's own serialization, in the
/// programme's order. One authored rule, one `not(...)` rule with what it
/// forbids, and rules generated from `unique by` and `effective by`.
#[test]
fn guarantees_serialize_as_pinned() {
    let source = "program desk\n\n\
        predicate Limit(book: Subject, cap: Decimal) unique by (book)\n\
        predicate Position(book: Subject, qty: Decimal)\n\
        predicate Frozen(book: Subject)\n\
        predicate Rate(desk: Subject, rate: Decimal, from_date: Date)\n    \
        effective by (desk) on (from_date)\n\n\
        invariant position_within_limit:\n    \
        Position(book, qty) and Limit(book, cap) implies qty <= cap\n\n\
        invariant nothing_frozen:\n    not (exists b: Frozen(b))\n";
    let program = morpholog_surface::parse_program(source).unwrap();
    let prepared = morpholog_core::PreparedProgram::new(program).unwrap();
    assert_golden_bytes("guarantees.json", &morpholog_core::guarantees(&prepared));
}

/// The `provision indexes --json` report: a first run, its dry run, a
/// conflict, and a pruning run over two programmes beside a third the call
/// does not name. Deploy steps read it instead of the printed plan.
#[test]
fn provision_reports_serialize_as_pinned() {
    use morpholog_cli::envelopes::ProvisionReport;
    use morpholog_postgres::{IndexAction, NeedKind, StatisticsAction};

    let program = |identity: &str, digit: char| morpholog_postgres::ProvisionedProgram {
        identity: identity.to_string(),
        hash: format!("sha256:{}", digit.to_string().repeat(64)),
    };
    let entry = "morpholog_ci_journalentry_0_vk1_0123456789ab";
    let line = "morpholog_ci_journalline_1_vk1_456789abcdef";
    // An invariant and a transformation's read need the same index.
    let entry_needs = [
        ("ledger", NeedKind::Invariant, "balanced"),
        ("ledger", NeedKind::Transformation, "post_entry"),
    ];
    let line_needs = [("ledger", NeedKind::Transformation, "post_entry")];

    let applied = morpholog_postgres::ProvisionReport {
        programs: vec![program("ledger", '0')],
        entries: vec![
            needing(
                provisioned_index(
                    IndexAction::Create,
                    entry,
                    "JournalEntry",
                    0,
                    &["ledger"],
                    "",
                ),
                &entry_needs,
            ),
            needing(
                provisioned_index(
                    IndexAction::SatisfiedExternally,
                    line,
                    "JournalLine",
                    1,
                    &["ledger"],
                    "lines_by_entry is equivalent and stays unmanaged",
                ),
                &line_needs,
            ),
        ],
        statistics: vec![
            provisioned_statistics(StatisticsAction::Create, &[0], &["ledger"], ""),
            provisioned_statistics(StatisticsAction::Keep, &[1], &["ledger"], ""),
        ],
        required_elsewhere: Vec::new(),
        positions_unknown_for: Vec::new(),
        dry_run: false,
        prune: false,
        applied: true,
        pruned: Vec::new(),
    };
    assert_golden_bytes(
        "provision_report_applied.json",
        &ProvisionReport::from(&applied),
    );

    // With `--history`: the audit log's index, built by the same run.
    let history = morpholog_postgres::HistoryIndexEntry {
        index_name: morpholog_postgres::HISTORY_INDEX.to_string(),
        action: IndexAction::Create,
        detail: String::new(),
    };
    assert_golden_bytes(
        "provision_report_history.json",
        &ProvisionReport::new(&applied, Some(&history)),
    );

    let dry_run = morpholog_postgres::ProvisionReport {
        dry_run: true,
        applied: false,
        ..applied.clone()
    };
    assert_golden_bytes(
        "provision_report_dry_run.json",
        &ProvisionReport::from(&dry_run),
    );

    let conflict = morpholog_postgres::ProvisionReport {
        entries: vec![
            needing(
                provisioned_index(IndexAction::Keep, entry, "JournalEntry", 0, &["ledger"], ""),
                &entry_needs,
            ),
            needing(
                provisioned_index(
                    IndexAction::Conflict,
                    line,
                    "JournalLine",
                    1,
                    &["ledger"],
                    "the index under this name is defined as (arguments -> 7) where \
                     (predicate_name = 'JournalLine'::text), not the specification",
                ),
                &line_needs,
            ),
        ],
        statistics: vec![
            provisioned_statistics(StatisticsAction::Keep, &[0], &["ledger"], ""),
            provisioned_statistics(
                StatisticsAction::Conflict,
                &[1],
                &["ledger"],
                "the statistics under this name differ from Morpholog's: its statistics target is 0",
            ),
        ],
        applied: false,
        ..applied.clone()
    };
    assert!(conflict.has_conflict());
    assert_golden_bytes(
        "provision_report_conflict.json",
        &ProvisionReport::from(&conflict),
    );

    let pruned = morpholog_postgres::ProvisionReport {
        programs: vec![program("billing", '1'), program("ledger", '0')],
        entries: vec![
            needing(
                provisioned_index(
                    IndexAction::RepairInvalid,
                    "morpholog_ci_invoice_0_vk1_89abcdef0123",
                    "Invoice",
                    0,
                    &["billing"],
                    "an interrupted concurrent build left it invalid",
                ),
                &[("billing", NeedKind::Transformation, "issue_invoice")],
            ),
            // `reporting` is outside the call: it requires the index, and
            // nothing here says why.
            needing(
                provisioned_index(
                    IndexAction::Keep,
                    entry,
                    "JournalEntry",
                    0,
                    &["billing", "ledger", "reporting"],
                    "",
                ),
                &[
                    ("billing", NeedKind::Transformation, "bill_entry"),
                    ("ledger", NeedKind::Invariant, "balanced"),
                ],
            ),
            provisioned_index(
                IndexAction::Stale,
                line,
                "JournalLine",
                1,
                &[],
                "required by no programme; dropped",
            ),
        ],
        statistics: vec![
            provisioned_statistics(
                StatisticsAction::Keep,
                &[0],
                &["billing", "ledger", "reporting"],
                "",
            ),
            provisioned_statistics(StatisticsAction::Keep, &[0, 1], &["reporting"], ""),
            provisioned_statistics(
                StatisticsAction::Stale,
                &[1],
                &[],
                "required by no programme; dropped",
            ),
            provisioned_statistics(StatisticsAction::Keep, &[2], &["reporting"], ""),
            provisioned_statistics(
                StatisticsAction::Keep,
                &[3],
                &[],
                "required by no programme known; kept while positions are unknown for archive",
            ),
        ],
        required_elsewhere: vec![morpholog_postgres::RequiredElsewhere {
            index_name: "morpholog_ci_period_2_vk1_cdef01234567".to_string(),
            required_by: vec!["reporting".to_string()],
        }],
        positions_unknown_for: vec!["archive".to_string()],
        dry_run: false,
        prune: true,
        applied: true,
        pruned: vec![line.to_string(), "morpholog_cs_vk1_p1".to_string()],
    };
    assert_golden_bytes(
        "provision_report_pruned.json",
        &ProvisionReport::from(&pruned),
    );

    // What `--check` passes: nothing to create, repair, prune or resolve.
    let current = morpholog_postgres::ProvisionReport {
        entries: vec![
            needing(
                provisioned_index(IndexAction::Keep, entry, "JournalEntry", 0, &["ledger"], ""),
                &entry_needs,
            ),
            needing(
                provisioned_index(
                    IndexAction::SatisfiedExternally,
                    line,
                    "JournalLine",
                    1,
                    &["ledger"],
                    "lines_by_entry is equivalent and stays unmanaged",
                ),
                &line_needs,
            ),
        ],
        statistics: vec![
            provisioned_statistics(StatisticsAction::Keep, &[0], &["ledger"], ""),
            provisioned_statistics(StatisticsAction::Keep, &[1], &["ledger"], ""),
        ],
        dry_run: true,
        applied: false,
        ..applied.clone()
    };
    assert_golden_bytes(
        "provision_report_current.json",
        &ProvisionReport::from(&current),
    );
    // The client derives the same verdict from these goldens; its tests
    // read them and must agree.
    assert!(current.is_current());
    for outstanding in [&applied, &dry_run, &conflict, &pruned] {
        assert!(!outstanding.is_current());
    }
}

/// The wire word of every action is in the schema, and the schema offers
/// no word the binary cannot emit.
#[test]
fn the_provisioning_actions_are_the_schemas() {
    use morpholog_postgres::{IndexAction, StatisticsAction};
    // Exhaustive, so a new action does not compile until it is listed.
    fn listed(action: IndexAction) -> IndexAction {
        match action {
            IndexAction::Keep
            | IndexAction::Create
            | IndexAction::RepairInvalid
            | IndexAction::SatisfiedExternally
            | IndexAction::Stale
            | IndexAction::Conflict => action,
        }
    }
    let words = |values: Vec<serde_json::Value>| -> Vec<String> {
        let mut words: Vec<String> = values
            .iter()
            .map(|v| v.as_str().expect("an action is a string").to_string())
            .collect();
        words.sort();
        words
    };
    let schema = result_schema();
    let pinned = |def: &str| {
        words(
            schema["$defs"][def]["properties"]["action"]["enum"]
                .as_array()
                .unwrap_or_else(|| panic!("{def} pins its actions"))
                .clone(),
        )
    };
    let index_actions = [
        IndexAction::Keep,
        IndexAction::Create,
        IndexAction::RepairInvalid,
        IndexAction::SatisfiedExternally,
        IndexAction::Stale,
        IndexAction::Conflict,
    ];
    assert_eq!(
        words(
            index_actions
                .iter()
                .map(|a| to_value(&listed(*a)))
                .collect()
        ),
        pinned("provisioned_index")
    );
    let statistics_actions = [
        StatisticsAction::Keep,
        StatisticsAction::Create,
        StatisticsAction::Conflict,
        StatisticsAction::Stale,
    ];
    assert_eq!(
        words(statistics_actions.iter().map(to_value).collect()),
        pinned("provisioned_statistics")
    );
}

/// The `migrate` report for a database that is behind and one just brought
/// current. Deploy steps gate on `--check` and read what is outstanding.
#[test]
fn migration_reports_serialize_as_pinned() {
    let behind = morpholog_postgres::MigrationReport {
        recorded_version_before: 23,
        recorded_version_after: 23,
        binary_version: 25,
        applied: Vec::new(),
        unknown: Vec::new(),
        below_baseline: None,
        respelt: Vec::new(),
        drop_first: Vec::new(),
        pending: vec![
            morpholog_postgres::MigrationRef {
                version: 24,
                name: "a_migration_after_the_baseline".to_string(),
            },
            morpholog_postgres::MigrationRef {
                version: 25,
                name: "another_after_it".to_string(),
            },
        ],
    };
    assert_golden("migration_report_behind.json", &to_value(&behind));

    let applied = morpholog_postgres::MigrationReport {
        recorded_version_before: 23,
        recorded_version_after: 25,
        binary_version: 25,
        applied: behind.pending.clone(),
        pending: Vec::new(),
        unknown: Vec::new(),
        below_baseline: None,
        respelt: Vec::new(),
        drop_first: Vec::new(),
    };
    assert_golden("migration_report_applied.json", &to_value(&applied));
    // The migration that keys a claim by value, and what it merged.
    let merged = morpholog_postgres::MigrationReport {
        respelt: vec![respelt_claim()],
        ..applied
    };
    assert_golden("migration_report_respelt.json", &to_value(&merged));
    // Views that read what a pending migration removes, for `--check`.
    let blocked = morpholog_postgres::MigrationReport {
        applied: Vec::new(),
        pending: behind.pending.clone(),
        recorded_version_after: 23,
        respelt: Vec::new(),
        drop_first: vec![
            "DROP MATERIALIZED VIEW analytics.daily;".to_string(),
            "DROP VIEW morpholog_views._morpholog_catalog, morpholog_views.total;".to_string(),
        ],
        ..merged
    };
    assert_golden("migration_report_drop_first.json", &to_value(&blocked));
    // A database migrated by a newer binary: nothing pending, yet not
    // current.
    let ahead = morpholog_postgres::MigrationReport {
        recorded_version_before: 26,
        recorded_version_after: 26,
        binary_version: 25,
        applied: Vec::new(),
        pending: Vec::new(),
        unknown: vec![morpholog_postgres::MigrationRef {
            version: 26,
            name: "something_this_build_never_saw".to_string(),
        }],
        below_baseline: None,
        respelt: Vec::new(),
        drop_first: Vec::new(),
    };
    assert!(!ahead.is_current(), "an ahead database is not current");
    assert_golden("migration_report_ahead.json", &to_value(&ahead));

    // A database an older release made: nothing pending, since this binary
    // can apply nothing to it, yet not current.
    let below = morpholog_postgres::MigrationReport {
        binary_version: 43,
        ..morpholog_postgres::MigrationReport::below_baseline(Some(25))
    };
    assert!(
        !below.is_current(),
        "a database below the baseline is not current"
    );
    assert_golden("migration_report_below_baseline.json", &to_value(&below));
    let no_record = morpholog_postgres::MigrationReport {
        binary_version: 43,
        ..morpholog_postgres::MigrationReport::below_baseline(None)
    };
    assert!(!no_record.is_current());
    assert_golden(
        "migration_report_below_baseline_no_record.json",
        &to_value(&no_record),
    );
}

/// `roles move`: the roles, the logins moved, the members left behind, and
/// where the old roles still reach. The old record here predates the
/// executor, so only the new roles name one.
#[test]
fn roles_move_report_serializes_as_pinned() {
    use morpholog_postgres::{MovedLogin, RolePair, RolesMoveReport};
    let report = RolesMoveReport {
        from: RolePair {
            executor: None,
            reader: "morpholog_reader".to_string(),
            writer: "morpholog_writer".to_string(),
        },
        logins: vec![MovedLogin {
            executor: false,
            login: "acme_app".to_string(),
            reader: false,
            writer: true,
        }],
        old_pair_reaches: vec!["other_deployment".to_string()],
        to: RolePair {
            executor: Some("acme_executor".to_string()),
            reader: "acme_reader".to_string(),
            writer: "acme_writer".to_string(),
        },
        unmoved_members: vec!["other_app".to_string()],
    };
    assert_golden("roles_move_report.json", &to_value(&report));
}

#[test]
fn outbox_row_serializes_as_pinned() {
    let row = OutboxRow {
        intent_id: sample_uuid(),
        transition_id: sample_uuid(),
        intent_type: "AccountOpened".to_string(),
        arguments: vec![EvalValue::Subject(Subject::from("acct_1"))],
        idempotency_key: "k1".to_string(),
        status: morpholog_postgres::OutboxStatus::Pending,
        attempt_count: 0,
        enqueued_at: "2026-06-01T12:00:00Z".parse::<jiff::Timestamp>().unwrap(),
        last_attempt_at: None,
        delivered_at: None,
        failed_at: None,
        failure_reason: None,
        next_attempt_at: None,
        compensation_transition_id: None,
        locked_by: Some("worker-1".to_string()),
        lock_expires_at: Some("2026-06-01T12:00:30Z".parse::<jiff::Timestamp>().unwrap()),
        lease_count: 1,
    };
    assert_golden("outbox_row.json", &to_value(&row));
    // The claim and update wrappers, built as commands/outbox.rs does.
    assert_golden("outbox_claim.json", &serde_json::json!({ "row": row }));
    assert_golden(
        "outbox_claim_null.json",
        &serde_json::json!({ "row": null }),
    );
    assert_golden(
        "outbox_update_applied.json",
        &serde_json::json!({ "status": "applied" }),
    );
    assert_golden(
        "outbox_update_lease_lost.json",
        &serde_json::json!({ "status": "lease_lost" }),
    );
}

// The audit tail's row, byte-equal to the AuditRow the adapter
// serialises - the shape every `inspect audit` line carries.
#[test]
fn audit_rows_serialize_as_pinned() {
    let row = AuditRow {
        transition_id: sample_uuid(),
        transformation_name: "open_account".into(),
        arguments: vec![EvalValue::Subject(Subject::from("acct_1"))],
        actor: Subject::from("alex"),
        invariant_epoch: 1,
        invariants_checked: vec![AuditedInvariantCheck {
            name: "account_unique_by_account_id".into(),
            version: 1,
        }],
        asserted_claims: vec![kitchen_sink_claim()],
        retracted_claims: vec![],
        emitted_intents: vec![IntentInstance {
            name: "AccountOpened".into(),
            args: vec![EvalValue::Subject(Subject::from("acct_1"))],
        }],
        committed_at: "2026-06-01T12:00:00Z".parse::<jiff::Timestamp>().unwrap(),
        attestation: None,
        parameters: None,
        model_hash: None,
        semantics_version: None,
        drawn_subjects: None,
        audit_order: None,
        act_ordinal: None,
        ordered_at: None,
        operations: None,
    };
    assert_golden("audit_row.json", &to_value(&row));

    // The attested variant: the same row plus the gateway attestation the
    // adapter records on every commit.
    let attested = AuditRow {
        attestation: Some(morpholog_postgres::AuditAttestation::Gateway {
            authenticated_by: "morpholog_writer".to_string(),
            authenticated_by_oid: None,
        }),
        ..row.clone()
    };
    assert_golden("audit_row_attested.json", &to_value(&attested));
    // As the runtime writes it now: the role's OID beside its name.
    let with_oid = AuditRow {
        attestation: Some(morpholog_postgres::AuditAttestation::Gateway {
            authenticated_by: "morpholog_writer".to_string(),
            authenticated_by_oid: Some(16_384),
        }),
        ..row
    };
    assert_golden(
        "audit_row_attested_with_role_oid.json",
        &to_value(&with_oid),
    );

    // The attested row plus the parameter names the writer stamped, one
    // per argument, so the row outlives the programme that wrote it.
    let self_describing = AuditRow {
        parameters: Some(vec!["account_id".to_string()]),
        ..attested
    };
    assert_golden(
        "audit_row_self_describing.json",
        &to_value(&self_describing),
    );

    // The row as written now: also naming the programme that admitted it.
    let programme_naming = AuditRow {
        model_hash: Some(format!("sha256:{}", "c".repeat(64))),
        ..self_describing
    };
    assert_golden("audit_row_model_hash.json", &to_value(&programme_naming));

    // The row as written now: also naming the semantics that decided it.
    let semantics_naming = AuditRow {
        semantics_version: Some(1),
        ..programme_naming
    };
    assert_golden(
        "audit_row_semantics_version.json",
        &to_value(&semantics_naming),
    );

    // The row as written now: also recording the subjects its act drew.
    let subjects_recording = AuditRow {
        drawn_subjects: Some(vec![
            Subject::from("01900000-0000-7000-8000-00000000000a"),
            Subject::from("01900000-0000-7000-8000-00000000000b"),
        ]),
        ..semantics_naming
    };
    assert_golden(
        "audit_row_drawn_subjects.json",
        &to_value(&subjects_recording),
    );

    // The row as written now: also its place in the canonical order and
    // what its commit did to the claims table.
    let ordered = AuditRow {
        audit_order: Some(7),
        act_ordinal: Some(1),
        ordered_at: Some(
            "2026-06-01T12:00:00.000250Z"
                .parse::<jiff::Timestamp>()
                .unwrap(),
        ),
        operations: Some(vec![
            morpholog_postgres::Operation {
                op: morpholog_postgres::OperationKind::Del,
                predicate: kitchen_sink_claim().predicate,
                args: kitchen_sink_claim().args,
                asserted_in: None,
            },
            morpholog_postgres::Operation {
                op: morpholog_postgres::OperationKind::Noop,
                predicate: kitchen_sink_claim().predicate,
                args: kitchen_sink_claim().args,
                asserted_in: None,
            },
        ]),
        ..subjects_recording
    };
    assert_golden("audit_row_ordered.json", &to_value(&ordered));

    // The activation: a baseline chunk, its operations the claims the
    // table held with the transition that admitted each, then the record
    // naming the legacy prefix and the chunks.
    let chunk = AuditRow {
        transformation_name: "morpholog.baseline".into(),
        arguments: vec![],
        invariants_checked: vec![],
        asserted_claims: vec![],
        retracted_claims: vec![],
        emitted_intents: vec![],
        attestation: Some(morpholog_postgres::AuditAttestation::Migration {
            authenticated_by: "deployer".to_string(),
            authenticated_by_oid: 10,
        }),
        parameters: Some(vec![]),
        drawn_subjects: Some(vec![]),
        audit_order: Some(1),
        act_ordinal: Some(0),
        operations: Some(vec![morpholog_postgres::Operation {
            op: morpholog_postgres::OperationKind::Ins,
            predicate: kitchen_sink_claim().predicate,
            args: kitchen_sink_claim().args,
            asserted_in: Some(sample_uuid()),
        }]),
        ..ordered.clone()
    };
    assert_golden("audit_row_baseline_chunk.json", &to_value(&chunk));
    let activation = AuditRow {
        transformation_name: "morpholog.activate".into(),
        arguments: vec![
            EvalValue::Decimal(3.into()),
            EvalValue::Subject(Subject::from(format!("sha256:{}", "a".repeat(64)))),
            EvalValue::Decimal(1.into()),
            EvalValue::Subject(Subject::from(format!("sha256:{}", "b".repeat(64)))),
        ],
        parameters: Some(vec![
            "legacy_tree_size".to_string(),
            "legacy_root".to_string(),
            "baseline_chunks".to_string(),
            "baseline_digest".to_string(),
        ]),
        act_ordinal: Some(1),
        operations: Some(vec![]),
        ..chunk
    };
    assert_golden("audit_row_activation.json", &to_value(&activation));

    // The --named form replaces the claim arrays with named claims and
    // leaves the rest unchanged, via the binary's own projection. Built
    // from the row as written now, so the named schema is held to every
    // rung.
    let named = morpholog_cli::envelopes::audit_row_named(
        &ordered,
        vec![morpholog_cli::envelopes::NamedClaim {
            args: [
                ("account_id".to_string(), serde_json::json!("acct_1")),
                ("balance".to_string(), serde_json::json!("100.50")),
            ]
            .into_iter()
            .collect(),
            predicate: "Account".into(),
        }],
        vec![],
    )
    .unwrap();
    assert_golden("audit_row_named.json", &named);
}

// Composite envelopes, built the way the propose command builds them.
// cli_integration pins the live output; this pins what the Python tests
// read.
#[test]
fn composite_envelopes_serialize_as_pinned() {
    let p = explanation_program();
    let explanation = explain(
        &p,
        &transition("open_account"),
        &flagged_state(),
        &mut morpholog_postgres::runtime_subjects(),
    );
    assert_golden(
        "rejected_with_explanation.json",
        &to_value(&PgProposalOutcome::Rejected {
            reason: "invariant `no_flagged_accounts` violated".to_string(),
            rule: Some("no_flagged_accounts".to_string()),
            witness: vec![],
            compared: None,
            compared_branches: vec![],
            explanation: Some(Box::new(explanation)),
            refused_by: morpholog_postgres::RefusedBy::Invariant,
        }),
    );
    // A rejection with both an explanation and a witness.
    let explanation = explain(
        &p,
        &transition("open_account"),
        &flagged_state(),
        &mut morpholog_postgres::runtime_subjects(),
    );
    assert_golden(
        "rejected_with_explanation_and_witness.json",
        &to_value(&PgProposalOutcome::Rejected {
            reason: "invariant `no_flagged_accounts` violated".to_string(),
            rule: Some("no_flagged_accounts".to_string()),
            witness: witness_sample(),
            compared: None,
            compared_branches: vec![],
            explanation: Some(Box::new(explanation)),
            refused_by: morpholog_postgres::RefusedBy::Invariant,
        }),
    );
    // Each traced golden below is one real run, and together they reach
    // every arm of the trace union.
    let (committed, trace) = traced_run("walk", walk_args(), &account_state(&[]));
    assert_golden(
        "traced_committed.json",
        &to_value(&morpholog_cli::envelopes::Traced {
            result: &committed,
            trace,
        }),
    );
    // Refused by the invariant, so the trace ends in a failed check.
    let (rejected, trace) = traced_run(
        "orphan",
        vec![EvalValue::Subject(Subject::from("acct_1"))],
        &State::from_claims(vec![]),
    );
    assert_golden(
        "traced_rejected.json",
        &to_value(&morpholog_cli::envelopes::Traced {
            result: &rejected,
            trace,
        }),
    );
    // Refused at the gate: the lookup binds, then the require fails.
    let (gated, trace) = traced_run("walk", walk_args(), &account_state(&["Approved"]));
    assert_golden(
        "traced_rejected_at_gate.json",
        &to_value(&morpholog_cli::envelopes::Traced {
            result: &gated,
            trace,
        }),
    );
    // Refused at the lookup, before any gate runs.
    let (unbound, trace) = traced_run("walk", walk_args(), &State::from_claims(vec![]));
    assert_golden(
        "traced_rejected_at_bind.json",
        &to_value(&morpholog_cli::envelopes::Traced {
            result: &unbound,
            trace,
        }),
    );
    // The kernel-error path, and the only way to reach a multi-match trace.
    let (error, trace) = errored_run();
    assert_golden(
        "traced_errored.json",
        &to_value(&morpholog_cli::envelopes::Traced {
            result: morpholog_cli::envelopes::TracedError::new(&error),
            trace,
        }),
    );

    let mut batch_committed = to_value(&committed_outcome());
    batch_committed
        .as_object_mut()
        .unwrap()
        .insert("row".to_string(), serde_json::json!(1));
    assert_golden("batch_committed_receipt.json", &batch_committed);
    let mut batch_rejected = to_value(&rejected_outcome());
    batch_rejected
        .as_object_mut()
        .unwrap()
        .insert("row".to_string(), serde_json::json!(2));
    assert_golden("batch_rejected_receipt.json", &batch_rejected);
    // A batch row's rejection is the single-run envelope, so it carries
    // the comparison the refusal blamed too.
    let mut batch_compared = to_value(&PgProposalOutcome::Rejected {
        reason: "require failed: amount <= 100 did not hold over pre-state".to_string(),
        rule: None,
        witness: witness_sample(),
        compared: Some(compared_sample()),
        compared_branches: Vec::new(),
        explanation: None,
        refused_by: morpholog_postgres::RefusedBy::Gate,
    });
    batch_compared["row"] = serde_json::json!(3);
    assert_golden("batch_rejected_receipt_with_compared.json", &batch_compared);
    assert_golden(
        "batch_error_receipt_kernel_error.json",
        &to_value(&morpholog_cli::envelopes::ErrorReceipt::new(
            morpholog_cli::envelopes::ErrorCode::KernelError,
            "the proposal could not be decided: arithmetic out of range: \
             7922816251426433759354395033 * 1.23456 exceeds the exact decimal range"
                .to_string(),
            Some("arith_out_of_range"),
            4,
        )),
    );
    assert_golden(
        "batch_error_receipt.json",
        &to_value(&morpholog_cli::envelopes::ErrorReceipt::new(
            morpholog_cli::envelopes::ErrorCode::InvalidRequest,
            "malformed batch row: expected value at line 1 column 1".to_string(),
            None,
            3,
        )),
    );
    // The named codec refused one parameter, and the receipt names it.
    assert_golden(
        "batch_error_receipt_invalid_arguments.json",
        &to_value(
            &morpholog_cli::envelopes::ErrorReceipt::new(
                morpholog_cli::envelopes::ErrorCode::InvalidArguments,
                REFUSED_QUANTITY.to_string(),
                None,
                5,
            )
            .naming(Some("quantity".to_string())),
        ),
    );
    // No single key to name: the code alone.
    assert_golden(
        "batch_error_receipt_invalid_arguments_unnamed.json",
        &to_value(&morpholog_cli::envelopes::ErrorReceipt::new(
            morpholog_cli::envelopes::ErrorCode::InvalidArguments,
            SEVERAL_UNKNOWN.to_string(),
            None,
            6,
        )),
    );
    // The database refused the row before recording anything: a receipt,
    // and later rows still run.
    assert_golden(
        "batch_error_receipt_not_committed.json",
        &to_value(&morpholog_cli::envelopes::ErrorReceipt::new(
            morpholog_cli::envelopes::ErrorCode::NotCommitted,
            "the proposal was not committed: error returned from database: new row for \
             relation \"audit\" violates check constraint \"probe\""
                .to_string(),
            None,
            2,
        )),
    );
}

// A real coverage report that uses every optional field. A declared
// discipline gives the generated invariant's `from` provenance, which the
// Python client maps to `from_clause` since `from` is a keyword. The
// authored invariant is refused once; `open_account` is unused but has a
// gate refusal; names only in history are flagged on both sides.
#[test]
fn coverage_report_serializes_as_pinned() {
    let source = "program envelopes_coverage\n\
        predicate Account(account_id: Subject)\n\
        predicate Flag(account_id: Subject)\n\
        predicate CurrentRef(account_id: Subject, ref_id: Subject)\n    \
            current pointer by (account_id)\n\
        invariant no_flagged_accounts:\n    \
            Account(a) implies not Flag(a)\n\
        transformation open_account(account_id):\n    \
            admit Account(account_id)\n\
        transformation flag_account(account_id):\n    \
            admit Flag(account_id)\n";
    let p = morpholog_surface::parse_program(source).unwrap();
    p.validate().unwrap();

    let mut tracker = CoverageTracker::new(&morpholog_test_support::validated(&p));
    let empty = State::from_claims(vec![]);
    let with_ref = State::from_claims(vec![ClaimInstance {
        predicate: "CurrentRef".into(),
        args: vec![
            EvalValue::Subject(Subject::from("acct_1")),
            EvalValue::Subject(Subject::from("ref_1")),
        ],
    }]);
    let delta_ref = std::iter::once("CurrentRef".into()).collect();
    let delta_flag = std::iter::once("Flag".into()).collect();
    tracker
        .observe(&with_ref, &empty, &delta_ref, "t1", "flag_account")
        .unwrap();
    tracker
        .observe(&with_ref, &with_ref, &delta_flag, "t2", "renamed_long_ago")
        .unwrap();
    tracker.observe_rejection(
        RefusalKind::Invariant,
        "no_flagged_accounts",
        "flag_account",
        "r1",
    );
    tracker.observe_rejection(RefusalKind::Require, "has_account", "open_account", "r2");
    tracker.observe_rejection(
        RefusalKind::Invariant,
        "retired_rule",
        "renamed_long_ago",
        "r3",
    );
    // An unnamed gate is recorded by its rendered expression.
    tracker.observe_rejection(
        RefusalKind::Bind,
        "Account(account_id)",
        "flag_account",
        "r4",
    );
    assert_golden("coverage_report.json", &to_value(&tracker.into_report()));
}

// Single-shape reports, serialized from the same envelope structs
// the commands print.
#[test]
fn report_envelopes_serialize_as_pinned() {
    use morpholog_cli::envelopes::{
        CheckDiagnostic, CheckRefusal, CheckReport, CheckSubject, CheckedInvariant, HashReport,
        InitReport, LeastPrivilegeReport, NamedClaim,
    };

    assert_golden(
        "init_report.json",
        &to_value(&InitReport {
            least_privilege: None,
            schema: "morpholog",
            status: "initialised",
        }),
    );
    assert_golden(
        "init_report_least_privilege.json",
        &to_value(&InitReport {
            least_privilege: Some(LeastPrivilegeReport::applied(
                &morpholog_postgres::DeploymentRoles::default(),
            )),
            schema: "morpholog",
            status: "initialised",
        }),
    );
    assert_golden(
        "hash_report.json",
        // The crate version changes every release, so fix it here.
        &to_value(&HashReport {
            hash: format!("sha256:{}", "0".repeat(64)),
            morpholog_version: "0.0.0",
            program: "envelopes".to_string(),
        }),
    );
    {
        use morpholog_cli::envelopes::{ErrorCode, ErrorReceipt, SessionReady};
        // The crate version changes every release, so fix it here.
        let mut ready = to_value(&SessionReady::new(
            format!("sha256:{}", "0".repeat(64)),
            "envelopes".to_string(),
            true,
        ));
        ready["morpholog_version"] = serde_json::json!("0.0.0");
        assert_golden("session_ready.json", &ready);
        assert_golden(
            "session_error_receipt.json",
            &to_value(&ErrorReceipt::new(
                ErrorCode::SerializationFailure,
                "the proposal could not be decided: restart the transaction".to_string(),
                None,
                17,
            )),
        );
        assert_golden(
            "session_error_receipt_invalid_arguments.json",
            &to_value(
                &ErrorReceipt::new(
                    ErrorCode::InvalidArguments,
                    REFUSED_QUANTITY.to_string(),
                    None,
                    19,
                )
                .naming(Some("quantity".to_string())),
            ),
        );
        assert_golden(
            "session_error_receipt_invalid_arguments_unnamed.json",
            &to_value(&ErrorReceipt::new(
                ErrorCode::InvalidArguments,
                SEVERAL_UNKNOWN.to_string(),
                None,
                20,
            )),
        );
        // COMMIT failed without a verdict: read the record before
        // re-submitting.
        assert_golden(
            "session_error_receipt_commit_outcome_unknown.json",
            &to_value(&ErrorReceipt::new(
                ErrorCode::CommitOutcomeUnknown,
                "the commit outcome is unknown - read the record before re-submitting: \
                 the commit outcome is unknown: connection reset by peer"
                    .to_string(),
                None,
                18,
            )),
        );
    }
    assert_golden(
        "check_report.json",
        &to_value(&CheckReport {
            diagnostics: vec![CheckDiagnostic {
                code: "undeclared",
                column: Some(1),
                end: Some(447),
                file: Some("model.morph".to_string()),
                line: Some(19),
                message: "undeclared predicate `Ghost` referenced in invariant `cap`".to_string(),
                severity: "error",
                start: Some(412),
                subject: Some(CheckSubject {
                    kind: "invariant",
                    name: "cap".to_string(),
                }),
            }],
            file: "model.morph".to_string(),
            identity: None,
            invariants: None,
            parts: None,
        }),
    );
    // A programme in parts: each diagnostic names its part, offsets local
    // to it; a finding with no anchor names none.
    assert_golden(
        "check_report_parts.json",
        &to_value(&CheckReport {
            diagnostics: vec![
                CheckDiagnostic {
                    code: "undeclared",
                    column: Some(1),
                    end: Some(61),
                    file: Some("model/20_stock.morph".to_string()),
                    line: Some(3),
                    message: "undeclared predicate `Ghost` referenced in invariant `cap`"
                        .to_string(),
                    severity: "error",
                    start: Some(26),
                    subject: Some(CheckSubject {
                        kind: "invariant",
                        name: "cap".to_string(),
                    }),
                },
                CheckDiagnostic {
                    code: "against_itself",
                    column: None,
                    end: None,
                    file: None,
                    line: None,
                    message: "--against model/shop.parts is the file being checked; a \
                              programme cannot collide with itself"
                        .to_string(),
                    severity: "error",
                    start: None,
                    subject: None,
                },
            ],
            file: "model/shop.parts".to_string(),
            identity: None,
            invariants: None,
            parts: Some(vec![
                "model/00_shop.morph".to_string(),
                "model/10_part.morph".to_string(),
                "model/20_stock.morph".to_string(),
            ]),
        }),
    );
    assert_golden(
        "check_report_routes.json",
        &to_value(&CheckReport {
            diagnostics: vec![],
            file: "model.morph".to_string(),
            identity: Some("closed"),
            invariants: Some(vec![
                CheckedInvariant {
                    cases: bound(),
                    name: "cap".to_string(),
                    refusal: None,
                    route: "compiled",
                },
                CheckedInvariant {
                    cases: whole("`or`"),
                    name: "fuel_is_known".to_string(),
                    refusal: Some(CheckRefusal {
                        kind: "construct",
                        message: "`or` is outside the compiled fragment".to_string(),
                    }),
                    route: "interpreted",
                },
            ]),
            parts: None,
        }),
    );
    // Route and cases are independent: every combination serializes.
    assert_golden(
        "check_report_cases.json",
        &to_value(&CheckReport {
            diagnostics: vec![],
            file: "model.morph".to_string(),
            identity: None,
            invariants: Some(vec![
                CheckedInvariant {
                    cases: bound(),
                    name: "cap".to_string(),
                    refusal: None,
                    route: "compiled",
                },
                CheckedInvariant {
                    cases: whole("`Open` binds no case variable"),
                    name: "while_open".to_string(),
                    refusal: None,
                    route: "compiled",
                },
                CheckedInvariant {
                    cases: bound(),
                    name: "within_days".to_string(),
                    refusal: Some(CheckRefusal {
                        kind: "comparison_domain",
                        message: "Duration comparison is outside the compiled fragment".to_string(),
                    }),
                    route: "interpreted",
                },
                CheckedInvariant {
                    cases: whole("`or`"),
                    name: "fuel_is_known".to_string(),
                    refusal: Some(CheckRefusal {
                        kind: "construct",
                        message: "`or` is outside the compiled fragment".to_string(),
                    }),
                    route: "interpreted",
                },
            ]),
            parts: None,
        }),
    );
    assert_golden(
        "check_report_no_invariants.json",
        &to_value(&CheckReport {
            diagnostics: vec![],
            file: "model.morph".to_string(),
            identity: None,
            invariants: Some(vec![]),
            parts: None,
        }),
    );
    assert_golden(
        "named_claim.json",
        &to_value(&NamedClaim {
            args: [
                ("trade".to_string(), serde_json::json!("trade_1")),
                ("settled_qty".to_string(), serde_json::json!("5000")),
                ("flagged".to_string(), serde_json::json!(false)),
            ]
            .into_iter()
            .collect(),
            predicate: "TradeSettled".into(),
        }),
    );
}

// The array shapes `inspect derived` and `inspect claims` print: the
// whole stdout is the pinned value, not just each row. A claims read also
// names the transition that made each claim present.
#[test]
fn claim_arrays_serialize_as_pinned() {
    use morpholog_cli::envelopes::{NamedClaim, NamedClaimRead};

    let asserted_in = uuid::Uuid::parse_str("01900000-0000-7000-8000-000000000001").unwrap();
    assert_golden_bytes(
        "claim_reads.json",
        &vec![morpholog_postgres::ClaimRead {
            claim: kitchen_sink_claim(),
            asserted_in,
        }],
    );
    assert_golden_bytes(
        "named_claim_reads.json",
        &vec![NamedClaimRead {
            args: [
                ("trade".to_string(), serde_json::json!("trade_1")),
                ("quantity".to_string(), serde_json::json!("100.5")),
            ]
            .into_iter()
            .collect(),
            asserted_in,
            predicate: "TradeCaptured".into(),
        }],
    );

    // Direct serialization, as print_json prints it, so the golden keeps
    // the wire order (`predicate` before `args`).
    assert_golden_bytes("claim_instances.json", &vec![kitchen_sink_claim()]);
    assert_golden_bytes(
        "named_claims.json",
        &vec![NamedClaim {
            args: [
                ("trade".to_string(), serde_json::json!("trade_1")),
                ("quantity".to_string(), serde_json::json!("100.5")),
            ]
            .into_iter()
            .collect(),
            predicate: "TradeCaptured".into(),
        }],
    );
}

// `refresh snapshots`: `latest` is absent when nothing is kept.
#[test]
fn refresh_snapshots_reports_serialize_as_pinned() {
    use morpholog_postgres::SnapshotRefresh;

    assert_golden(
        "refresh_snapshots_report.json",
        &to_value(&SnapshotRefresh {
            built: 2,
            every: 10_000,
            kept: 12,
            latest: Some(sample_uuid()),
            removed: 1,
        }),
    );
    assert_golden(
        "refresh_snapshots_report_none_kept.json",
        &to_value(&SnapshotRefresh {
            built: 0,
            every: 10_000,
            kept: 0,
            latest: None,
            removed: 0,
        }),
    );
}

// The rehearsal report, pinned byte for byte: one row of every class the
// candidate can give a recorded proposal, and a `same` row that is counted
// and not listed.
#[test]
fn rehearsal_report_serializes_as_pinned() {
    let candidate = program("candidate")
        .predicates(vec![
            predicate("Limit").subject("book").decimal("cap").build(),
            predicate("Position").subject("book").decimal("qty").build(),
            predicate("Note").subject("book").build(),
        ])
        .invariants(vec![invariant(
            "position_within_limit",
            implies(
                morpholog_core::ir_builder::and(vec![
                    claim("Position", vec![var("book"), var("qty")]),
                    claim("Limit", vec![var("book"), var("cap")]),
                ]),
                le(term(var("qty")), term(var("cap"))),
            ),
        )])
        .transformations(vec![
            transformation(
                "set_limit",
                params(&["book", "cap"]),
                vec![assert_("Limit", vec![var("book"), var("cap")])],
            ),
            transformation(
                "book_position",
                params(&["book", "qty"]),
                vec![assert_("Position", vec![var("book"), var("qty")])],
            ),
            transformation(
                "erring",
                params(&["book", "qty"]),
                vec![
                    let_("nothing", sub(term(var("qty")), term(var("qty")))),
                    let_("r", div(term(var("qty")), term(var("nothing")))),
                    require(le(term(var("r")), term(var("r")))),
                    assert_("Position", vec![var("book"), var("qty")]),
                ],
            ),
        ])
        .build();
    let prepared = prepare(&candidate);
    let mut rehearsal = Rehearsal::new(&prepared);
    let book = EvalValue::Subject(Subject::from("A"));
    let desk = Subject::from("desk");
    let claim_of = |predicate: &str, args: Vec<EvalValue>| ClaimInstance {
        predicate: predicate.into(),
        args,
    };
    let ids: Vec<String> = (1..=5)
        .map(|i| format!("01900000-0000-7000-8000-00000000000{i}"))
        .collect();
    let row =
        |i: usize,
         transformation: &'static str,
         args: Vec<EvalValue>,
         asserted: Vec<ClaimInstance>| { (ids[i].clone(), transformation, args, asserted) };
    let rows = [
        // Same: the limit, decided as recorded.
        row(
            0,
            "set_limit",
            vec![book.clone(), EvalValue::Decimal(Decimal::new(10, 0))],
            vec![claim_of(
                "Limit",
                vec![book.clone(), EvalValue::Decimal(Decimal::new(10, 0))],
            )],
        ),
        // Would reject: the candidate's invariant refuses the over-limit position.
        row(
            1,
            "book_position",
            vec![book.clone(), EvalValue::Decimal(Decimal::new(50, 0))],
            vec![claim_of(
                "Position",
                vec![book.clone(), EvalValue::Decimal(Decimal::new(50, 0))],
            )],
        ),
        // Different delta: the record also holds a note the candidate's act does not admit.
        row(
            2,
            "book_position",
            vec![book.clone(), EvalValue::Decimal(Decimal::new(5, 0))],
            vec![
                claim_of(
                    "Position",
                    vec![book.clone(), EvalValue::Decimal(Decimal::new(5, 0))],
                ),
                claim_of("Note", vec![book.clone()]),
            ],
        ),
        // Would error: a division by zero in the act.
        row(
            3,
            "erring",
            vec![book.clone(), EvalValue::Decimal(Decimal::new(1, 0))],
            vec![claim_of(
                "Position",
                vec![book.clone(), EvalValue::Decimal(Decimal::new(1, 0))],
            )],
        ),
        // Unreplayable: an act the candidate lacks.
        row(4, "vanished", vec![book], vec![]),
    ];
    let mut pre = State::from_claims(vec![]);
    for (id, transformation, args, asserted) in &rows {
        rehearsal.observe(
            &pre,
            &RecordedProposal {
                transition_id: id,
                transformation,
                args,
                actor: &desk,
                asserted,
                retracted: &[],
                emitted: &[],
                drawn: Some(&[]),
                model_hash: Some(
                    "sha256:8a1d8c1f0b7e4e2c9d6a5b4c3d2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b6c5d4e",
                ),
                semantics_version: Some(3),
                committed_at: jiff::Timestamp::UNIX_EPOCH,
            },
        );
        pre.apply(asserted, &[]);
    }
    assert_golden_bytes("rehearsal_report.json", &rehearsal.into_report(&pre));
}

// The evaluate reports, pinned byte for byte as printed, including
// `CaseResult`'s flatten: a discovery harness reads this stdout.
#[test]
fn score_reports_serialize_as_pinned() {
    let candidate = program("candidate")
        .predicates(vec![predicate("Flagged").subject("x").build()])
        .invariants(vec![invariant(
            "no_flagged",
            not(claim("Flagged", vec![var("x")])),
        )])
        .build();
    let flagged = State::from_claims(vec![ClaimInstance {
        predicate: "Flagged".into(),
        args: vec![EvalValue::Subject(Subject::from("acct_1"))],
    }]);
    let empty = State::from_claims(vec![]);
    let t1 = "01900000-0000-7000-8000-000000000001";
    let t2 = "01900000-0000-7000-8000-000000000002";

    let flag_claim = flagged.claims().iter().next().unwrap().clone();
    let admitted = effective_delta(&empty, std::slice::from_ref(&flag_claim), &[]);
    let retracted = effective_delta(&flagged, &[], std::slice::from_ref(&flag_claim));

    let mut scorer = CandidateScorer::new(&morpholog_test_support::validated(&candidate)).unwrap();
    scorer.observe_transition(&flagged, &admitted, t1).unwrap();
    let report = scorer.into_report();
    assert_golden_bytes("score_report.json", &report);

    let mut scorer = CandidateScorer::new(&morpholog_test_support::validated(&candidate)).unwrap();
    scorer.observe_transition(&flagged, &admitted, t1).unwrap();
    // Render the boundaries as the scorer does, not typed by hand.
    let split_at = morpholog_postgres::wire_time::parse("2026-06-01T12:00:00Z").unwrap();
    scorer.mark_split(SplitBoundaryReport {
        requested: morpholog_postgres::wire_time::render(&split_at),
        resolved_transition_id: t1.to_string(),
        resolved_committed_at: morpholog_postgres::wire_time::render(&split_at),
    });
    scorer.observe_transition(&empty, &retracted, t2).unwrap();
    assert_golden_bytes("score_report_split.json", &scorer.into_report());

    let batch = BatchScore {
        score_format_version: report.score_format_version,
        semantics: report.semantics.clone(),
        program: report.program.clone(),
        program_hash: report.program_hash.clone(),
        cases: vec![
            CaseResult {
                pack: "case_1.json".to_string(),
                outcome: CaseOutcome::Scored {
                    transitions_replayed: report.transitions_replayed,
                    invariants: report.invariants,
                },
            },
            CaseResult {
                pack: "case_2.json".to_string(),
                outcome: CaseOutcome::Failed {
                    error: "refusing to score: the evidence pack does not verify \
                            as intact (run `audit verify-pack` for the verdict)"
                        .to_string(),
                },
            },
        ],
    };
    assert_golden_bytes("batch_score.json", &batch);
}

// The envelopes of `audit verify`, `checkpoint`, `export` and
// `verify-pack`: one golden per variant an embedder decodes.

fn sample_checkpoint() -> Checkpoint {
    Checkpoint {
        tree_size: 2,
        root_hash: format!("sha256:{}", "a".repeat(64)).parse().unwrap(),
        prev_checkpoint_hash: None,
        checkpoint_hash: format!("sha256:{}", "b".repeat(64)).parse().unwrap(),
        signatures: Vec::new(),
        witnesses: Vec::new(),
    }
}

fn sample_audit_row() -> AuditRow {
    AuditRow {
        transition_id: sample_uuid(),
        transformation_name: "open_account".into(),
        arguments: vec![EvalValue::Subject(Subject::from("acct_1"))],
        actor: Subject::from("alex"),
        invariant_epoch: 1,
        invariants_checked: vec![],
        asserted_claims: vec![kitchen_sink_claim()],
        retracted_claims: vec![],
        emitted_intents: vec![],
        committed_at: "2026-06-01T12:00:00Z".parse::<jiff::Timestamp>().unwrap(),
        attestation: None,
        parameters: None,
        model_hash: None,
        semantics_version: None,
        drawn_subjects: None,
        audit_order: None,
        act_ordinal: None,
        ordered_at: None,
        operations: None,
    }
}

/// An evaluated finding with nothing to report.
fn no_rebindings() -> RoleRebindings {
    RoleRebindings::Evaluated {
        scope: RebindingScope::CompletePrefix,
        rows_with_oid: 2,
        rows_without_oid: 0,
        changes: Vec::new(),
    }
}

/// A role dropped and created again under the same name between two rows.
fn rebindings_with_one_change() -> RoleRebindings {
    RoleRebindings::Evaluated {
        scope: RebindingScope::CompletePrefix,
        rows_with_oid: 2,
        rows_without_oid: 0,
        changes: vec![RoleRebinding {
            role: "gm_human".to_string(),
            previous_oid: 16_384,
            last_observed_transition: "01900000-0000-7000-8000-000000000001".parse().unwrap(),
            new_oid: 16_391,
            first_observed_transition: "01900000-0000-7000-8000-000000000002".parse().unwrap(),
        }],
    }
}

#[test]
fn tamper_evidence_envelopes_serialize_as_pinned() {
    // `verify`: replay verdict beside tamper-evidence verdict.
    assert_golden(
        "verify_report_consistent.json",
        &to_value(&VerifyReport {
            replay: VerifyOutcome::Consistent {
                transitions: 2,
                claims: 3,
            },
            tree: TreeVerification::Intact {
                checkpoints: 1,
                tree_size: 2,
                anchor: None,
            },
            lists: None,
            views: None,
            witnesses: None,
            role_rebindings: rebindings_with_one_change(),
        }),
    );
    // With the opt-in views leg: one golden per verdict shape.
    assert_golden(
        "verify_report_with_views.json",
        &to_value(&VerifyReport {
            replay: VerifyOutcome::Consistent {
                transitions: 2,
                claims: 3,
            },
            tree: TreeVerification::Intact {
                checkpoints: 1,
                tree_size: 2,
                anchor: None,
            },
            lists: None,
            views: Some(ViewsVerification::Intact { views_checked: 4 }),
            witnesses: None,
            role_rebindings: no_rebindings(),
        }),
    );
    // Where a predicate is split: its lists, exact or not.
    for (golden, lists) in [
        (
            "verify_report_lists_exact.json",
            ListsVerification::Exact { rows: 6 },
        ),
        (
            "verify_report_lists_differ.json",
            ListsVerification::Differ {
                predicates: vec![ListDifference {
                    predicate: "Placed".into(),
                    missing: 1,
                    extra: 0,
                }],
            },
        ),
    ] {
        assert_golden(
            golden,
            &to_value(&VerifyReport {
                replay: VerifyOutcome::Consistent {
                    transitions: 2,
                    claims: 3,
                },
                tree: TreeVerification::Intact {
                    checkpoints: 1,
                    tree_size: 2,
                    anchor: None,
                },
                lists: Some(lists),
                views: None,
                witnesses: None,
                role_rebindings: no_rebindings(),
            }),
        );
    }
    assert_golden(
        "views_verification_intact.json",
        &to_value(&ViewsVerification::Intact { views_checked: 4 }),
    );
    assert_golden(
        "views_verification_tampered.json",
        &to_value(&ViewsVerification::Tampered {
            mismatched: vec!["trade_captured".to_string()],
            missing: vec!["_morpholog_catalog".to_string()],
        }),
    );
    assert_golden(
        "views_verification_not_sealed.json",
        &to_value(&ViewsVerification::NotSealed),
    );
    assert_golden(
        "verify_report_divergent.json",
        &to_value(&VerifyReport {
            replay: VerifyOutcome::Divergent {
                only_in_claims_table: vec![kitchen_sink_claim()],
                only_in_replay: vec![],
                conflicts: vec![ReplayConflict {
                    transition_id: uuid::Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0007),
                    detail: "del EveryKind [] finds no such claim".to_string(),
                }],
                respelt: vec![],
            },
            lists: None,
            views: None,
            witnesses: None,
            // Rows a tampered tree did not establish support no finding.
            role_rebindings: RoleRebindings::NotEvaluated,
            tree: TreeVerification::Tampered {
                tree_size: 2,
                recorded_root: format!("sha256:{}", "a".repeat(64)).parse().unwrap(),
                recomputed_root: format!("sha256:{}", "c".repeat(64)),
            },
        }),
    );
    assert_golden(
        "verify_report_respelt.json",
        &to_value(&VerifyReport {
            replay: VerifyOutcome::Respelt {
                transitions: 4,
                claims: 1,
                respelt: vec![respelt_claim()],
            },
            lists: None,
            views: None,
            witnesses: None,
            role_rebindings: no_rebindings(),
            tree: TreeVerification::Intact {
                checkpoints: 1,
                tree_size: 4,
                anchor: None,
            },
        }),
    );
    assert_golden(
        "verify_report_indeterminate.json",
        &to_value(&VerifyReport {
            replay: VerifyOutcome::Indeterminate {
                transitions: 4,
                claims: 1,
                legacy_only_in_baseline: vec![morpholog_postgres::ClaimRead {
                    claim: kitchen_sink_claim(),
                    asserted_in: uuid::Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0002),
                }],
                legacy_only_in_replay: vec![morpholog_postgres::ClaimRead {
                    claim: kitchen_sink_claim(),
                    asserted_in: uuid::Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0001),
                }],
                respelt: vec![],
            },
            lists: None,
            views: None,
            witnesses: None,
            role_rebindings: RoleRebindings::NotEvaluated,
            tree: TreeVerification::Intact {
                checkpoints: 1,
                tree_size: 4,
                anchor: None,
            },
        }),
    );

    // `transact`: every act's receipt, or the refusing act, or a coded
    // error; the session's answer adds the request row.
    assert_golden("transact_committed.json", &to_value(&atomic_committed()));
    assert_golden(
        "transact_rejected.json",
        &to_value(&PgAtomicOutcome::Rejected {
            act: 2,
            reason: "invariant `balance_unique_by_account` violated".to_string(),
            rule: Some("balance_unique_by_account".to_string()),
            witness: witness_sample(),
            compared: Some(compared_sample()),
            compared_branches: Vec::new(),
            explanation: None,
            refused_by: morpholog_postgres::RefusedBy::Invariant,
        }),
    );
    assert_golden(
        "transact_error.json",
        &to_value(&morpholog_cli::envelopes::RequestError::new(
            morpholog_cli::envelopes::ErrorCode::SerializationFailure,
            "the proposal could not be decided: restart the transaction".to_string(),
            None,
        )),
    );
    assert_golden(
        "propose_error_kernel_error.json",
        &to_value(&morpholog_cli::envelopes::RequestError::new(
            morpholog_cli::envelopes::ErrorCode::KernelError,
            "the proposal could not be decided: `Manifest` declares field `source_name` \
             Date, but the value admitted there is Subject"
                .to_string(),
            Some("claim_kind_mismatch"),
        )),
    );
    assert_golden(
        "propose_error_invalid_arguments.json",
        &to_value(
            &morpholog_cli::envelopes::RequestError::new(
                morpholog_cli::envelopes::ErrorCode::InvalidArguments,
                REFUSED_QUANTITY.to_string(),
                None,
            )
            .naming(Some("quantity".to_string())),
        ),
    );
    assert_golden(
        "propose_error_invalid_arguments_unnamed.json",
        &to_value(&morpholog_cli::envelopes::RequestError::new(
            morpholog_cli::envelopes::ErrorCode::InvalidArguments,
            SEVERAL_UNKNOWN.to_string(),
            None,
        )),
    );
    // One-shot `propose` states a known non-commit the same way.
    assert_golden(
        "propose_error_not_committed.json",
        &to_value(&morpholog_cli::envelopes::RequestError::new(
            morpholog_cli::envelopes::ErrorCode::NotCommitted,
            "the proposal was not committed: failed to connect to PostgreSQL".to_string(),
            None,
        )),
    );
    let mut in_session = to_value(&PgAtomicOutcome::Rejected {
        act: 1,
        reason: "require `Account(account)` failed".to_string(),
        rule: None,
        witness: Vec::new(),
        compared: None,
        compared_branches: Vec::new(),
        explanation: None,
        refused_by: morpholog_postgres::RefusedBy::Gate,
    });
    in_session["row"] = serde_json::json!(4);
    assert_golden("transact_rejected_session.json", &in_session);

    // `checkpoint`: both variants carry a full checkpoint under the tag.
    assert_golden(
        "checkpoint_created.json",
        &to_value(&CheckpointOutcome::Created(sample_checkpoint())),
    );
    let mut signed = sample_checkpoint();
    signed.signatures = vec![TreeHeadSignature {
        key_id: "audit-2026-q3".into(),
        purpose: "audit_checkpoint_v1".into(),
        public_key: format!("ed25519-pub:{}", "c".repeat(64)),
        signature: format!("ed25519-sig:{}", "d".repeat(128)),
    }];
    assert_golden(
        "checkpoint_created_signed.json",
        &to_value(&CheckpointOutcome::Created(signed)),
    );
    assert_golden(
        "checkpoint_no_new_rows.json",
        &to_value(&CheckpointOutcome::NoNewRows(sample_checkpoint())),
    );
    assert_golden(
        "preflight_error_not_initialised.json",
        &to_value(&morpholog_cli::envelopes::PreflightError::new(
            morpholog_cli::envelopes::PreflightCode::NotInitialised,
            morpholog_postgres::PgError::SchemaMissing.to_string(),
        )),
    );
    assert_golden(
        "checkpoint_refusal_not_covered.json",
        &to_value(&morpholog_cli::envelopes::CheckpointRefusal::not_covered(
            uuid::Uuid::parse_str("01990000-0000-7000-8000-000000000001").unwrap(),
            2,
        )),
    );
    let mut witnessed = sample_checkpoint();
    witnessed.witnesses = vec![morpholog_postgres::Witness {
        scheme: morpholog_postgres::WitnessScheme::Rfc3161,
        proof: "MIIB".repeat(4),
        submitted_to: "http://timestamp.example/tsr".into(),
    }];
    assert_golden(
        "checkpoint_created_witnessed.json",
        &to_value(&CheckpointOutcome::Created(witnessed.clone())),
    );
    // `audit witness` prints the checkpoint as now stored, bare.
    assert_golden("checkpoint_witnessed.json", &to_value(&witnessed));

    // What each stored witness proves, on the live report and on the pack
    // report: one verdict per witness the checkpoint stores.
    let mut twice_witnessed = witnessed.clone();
    twice_witnessed.witnesses.push(morpholog_postgres::Witness {
        scheme: morpholog_postgres::WitnessScheme::Rfc3161,
        proof: "MIIC".repeat(4),
        submitted_to: "http://other.example/tsr".into(),
    });
    let attested = "2026-09-16T10:20:05Z".parse::<jiff::Timestamp>().unwrap();
    let half_a_second_later = "2026-09-16T10:20:05.5Z".parse::<jiff::Timestamp>().unwrap();
    let standings = [
        (WitnessStanding::Verified, Some(half_a_second_later), None),
        (
            WitnessStanding::Untrusted,
            None,
            Some("signer `CN=Other TSA` chains to none of the supplied anchors".to_owned()),
        ),
    ];
    let witnesses_report = WitnessesReport {
        checkpoints: vec![CheckpointWitnesses {
            tree_size: twice_witnessed.tree_size,
            witnesses: twice_witnessed
                .witnesses
                .iter()
                .zip(standings)
                .map(|(stored, (status, no_later_than, detail))| WitnessVerdict {
                    scheme: stored.scheme,
                    submitted_to: stored.submitted_to.clone(),
                    status,
                    attested_at: Some(attested),
                    no_later_than,
                    detail,
                })
                .collect(),
        }],
        earliest_attested_at: Some(attested),
    };
    assert_golden_bytes(
        "verify_report_witnessed.json",
        &VerifyReport {
            replay: VerifyOutcome::Consistent {
                transitions: 2,
                claims: 3,
            },
            tree: TreeVerification::Intact {
                checkpoints: 1,
                tree_size: 2,
                anchor: None,
            },
            lists: None,
            views: None,
            witnesses: Some(witnesses_report.clone()),
            role_rebindings: no_rebindings(),
        },
    );
    // `inspect checkpoints`: the head, the chain as stored, the judgement;
    // and a log with no checkpoint, whose read carries no witness axis.
    assert_golden(
        "checkpoints_read.json",
        &to_value(&morpholog_cli::envelopes::CheckpointsRead {
            head: morpholog_postgres::AuditHead {
                tree_size: 3,
                beyond_prefix: 1,
            },
            checkpoints: vec![twice_witnessed],
            witnesses: Some(witnesses_report.clone()),
        }),
    );
    assert_golden(
        "checkpoints_read_none.json",
        &to_value(&morpholog_cli::envelopes::CheckpointsRead {
            head: morpholog_postgres::AuditHead {
                tree_size: 0,
                beyond_prefix: 0,
            },
            checkpoints: Vec::new(),
            witnesses: None,
        }),
    );
    assert_golden_bytes(
        "pack_verification_report.json",
        &PackVerificationReport {
            verdict: PackVerdict::Window(WindowVerification::Intact {
                from_tree_size: 2,
                to_tree_size: 3,
                rows: 1,
                anchor: None,
            }),
            witnesses: Some(witnesses_report),
            role_rebindings: RoleRebindings::Evaluated {
                scope: RebindingScope::Window,
                rows_with_oid: 1,
                rows_without_oid: 0,
                changes: Vec::new(),
            },
        },
    );
    // `verify-pack` prints the report whether or not witnesses were asked
    // for. A selective pack reports a change as observed between the rows
    // it discloses; rows it does not disclose may sit between them.
    assert_golden(
        "pack_verification_report_selective_rebinding.json",
        &to_value(&PackVerificationReport {
            verdict: PackVerdict::Selective(SelectiveVerification::Intact {
                tree_size: 9,
                rows_disclosed: 2,
                anchor: None,
            }),
            witnesses: None,
            role_rebindings: match rebindings_with_one_change() {
                RoleRebindings::Evaluated {
                    rows_with_oid,
                    rows_without_oid,
                    changes,
                    ..
                } => RoleRebindings::Evaluated {
                    scope: RebindingScope::Selective,
                    rows_with_oid,
                    rows_without_oid,
                    changes,
                },
                RoleRebindings::NotEvaluated => unreachable!(),
            },
        }),
    );
    assert_golden(
        "witness_verdict_invalid.json",
        &to_value(&WitnessVerdict {
            scheme: WitnessScheme::Rfc3161,
            submitted_to: "http://timestamp.example/tsr".into(),
            status: WitnessStanding::Invalid,
            attested_at: None,
            no_later_than: None,
            detail: Some("the token's message imprint is not this head's witness payload".into()),
        }),
    );
    assert_golden(
        "witness_verdict_unverified.json",
        &to_value(&WitnessVerdict {
            scheme: WitnessScheme::Rfc3161,
            submitted_to: "http://timestamp.example/tsr".into(),
            status: WitnessStanding::Unverified,
            attested_at: Some(attested),
            no_later_than: None,
            detail: Some("no trust anchors were supplied".into()),
        }),
    );
    assert_golden(
        "witness_verdict_unsupported.json",
        &to_value(&WitnessVerdict {
            scheme: WitnessScheme::Rfc3161,
            submitted_to: "http://timestamp.example/tsr".into(),
            status: WitnessStanding::Unsupported,
            attested_at: None,
            no_later_than: None,
            detail: Some(
                "signature algorithm 1.2.840.10045.4.3.4 is not one this verifier checks".into(),
            ),
        }),
    );

    // `audit export`: line 1 of a complete-prefix pack. Its checkpoint and
    // row lines are the `checkpoint` and `audit_row` shapes pinned above.
    assert_golden_bytes(
        "prefix_pack_manifest.json",
        &PrefixPackManifest {
            pack_format_version: 19,
            pack_kind: "prefix".into(),
            morpholog_version: "0.0.0".into(),
            tree_size: 2,
            root_hash: format!("sha256:{}", "a".repeat(64)).parse().unwrap(),
            checkpoint_hash: format!("sha256:{}", "b".repeat(64)).parse().unwrap(),
            checkpoint_count: 1,
        },
    );

    // `audit verify-pack`: the remaining tree verdicts (intact and tampered
    // are pinned via verify_report above).
    assert_golden(
        "tree_verification_chain_broken.json",
        &to_value(&TreeVerification::ChainBroken {
            detail: "checkpoint 2 prev link does not match checkpoint 1".into(),
        }),
    );
    // A passing verdict names the anchor it matched; an older anchor keeps
    // its own size, not the head's.
    let anchor = || {
        Some(AnchorEvidence {
            tree_size: 2,
            checkpoint_hash: format!("sha256:{}", "b".repeat(64)).parse().unwrap(),
        })
    };
    assert_golden(
        "tree_verification_intact_anchored.json",
        &to_value(&TreeVerification::Intact {
            checkpoints: 3,
            tree_size: 5,
            anchor: anchor(),
        }),
    );
    assert_golden(
        "window_verification_intact_anchored.json",
        &to_value(&WindowVerification::Intact {
            from_tree_size: 2,
            to_tree_size: 5,
            rows: 3,
            anchor: anchor(),
        }),
    );
    assert_golden(
        "selective_verification_intact_anchored.json",
        &to_value(&SelectiveVerification::Intact {
            tree_size: 2,
            rows_disclosed: 1,
            anchor: anchor(),
        }),
    );
    assert_golden(
        "tree_verification_anchor_mismatch.json",
        &to_value(&TreeVerification::AnchorMismatch {
            tree_size: 2,
            anchor_checkpoint_hash: format!("sha256:{}", "b".repeat(64)).parse().unwrap(),
            stored_checkpoint_hash: Some(format!("sha256:{}", "d".repeat(64)).parse().unwrap()),
        }),
    );
    assert_golden(
        "tree_verification_malformed_pack.json",
        &to_value(&TreeVerification::MalformedPack {
            detail: "pack rows do not match the manifest tree_size".into(),
        }),
    );
    assert_golden(
        "tree_verification_activation_faulty.json",
        &to_value(&TreeVerification::ActivationFaulty {
            detail: "00000000-0000-0000-0000-000000000003: the activation record does not name \
                     the 3 legacy rows before it and its 1 baseline chunks"
                .into(),
        }),
    );
    assert_golden(
        "tree_verification_unsupported_pack.json",
        &to_value(&TreeVerification::unsupported_pack(
            20,
            Some("9.9.9".into()),
        )),
    );
    assert_golden(
        "tree_verification_signature_invalid.json",
        &to_value(&TreeVerification::SignatureInvalid(JudgedSignature {
            tree_size: 2,
            key_id: "audit-2026-q3".into(),
            purpose: "audit_checkpoint_v1".into(),
            public_key: format!("ed25519-pub:{}", "c".repeat(64)),
        })),
    );
    assert_golden(
        "tree_verification_unauthorized_key.json",
        &to_value(&TreeVerification::UnauthorizedKey(JudgedSignature {
            tree_size: 2,
            key_id: "audit-2026-q3".into(),
            purpose: "audit_checkpoint_v1".into(),
            public_key: format!("ed25519-pub:{}", "c".repeat(64)),
        })),
    );
    assert_golden(
        "tree_verification_signature_required.json",
        &to_value(&TreeVerification::SignatureRequired { tree_size: 2 }),
    );
    assert_golden(
        "tree_verification_signing_key_required.json",
        &to_value(&TreeVerification::SigningKeyRequired {
            tree_size: 2,
            public_key:
                "ed25519-pub:0000000000000000000000000000000000000000000000000000000000000000"
                    .into(),
        }),
    );

    // `audit export --from-*`: the windowed pack (v2).
    assert_golden(
        "window_evidence_pack.json",
        &to_value(&WindowEvidencePack {
            manifest: WindowPackManifest {
                pack_format_version: 19,
                pack_kind: "window".into(),
                morpholog_version: "0.0.0".into(),
                from_tree_size: 2,
                to_tree_size: 3,
                from_checkpoint_hash: format!("sha256:{}", "b".repeat(64)).parse().unwrap(),
                to_checkpoint_hash: format!("sha256:{}", "d".repeat(64)).parse().unwrap(),
                from_root_hash: format!("sha256:{}", "a".repeat(64)).parse().unwrap(),
                to_root_hash: format!("sha256:{}", "c".repeat(64)).parse().unwrap(),
            },
            from_checkpoint: sample_checkpoint(),
            to_checkpoint: Checkpoint {
                tree_size: 3,
                root_hash: format!("sha256:{}", "c".repeat(64)).parse().unwrap(),
                prev_checkpoint_hash: Some(format!("sha256:{}", "b".repeat(64)).parse().unwrap()),
                checkpoint_hash: format!("sha256:{}", "d".repeat(64)).parse().unwrap(),
                signatures: Vec::new(),
                witnesses: Vec::new(),
            },
            consistency_proof: vec![format!("sha256:{}", "e".repeat(64)).parse().unwrap()],
            rows: vec![sample_audit_row()],
            inclusion_proofs: vec![RowInclusionProof {
                leaf_index: 2,
                proof: vec![format!("sha256:{}", "f".repeat(64)).parse().unwrap()],
            }],
        }),
    );

    // `audit verify-pack` window verdicts.
    assert_golden(
        "window_verification_intact.json",
        &to_value(&WindowVerification::Intact {
            from_tree_size: 2,
            to_tree_size: 3,
            rows: 1,
            anchor: None,
        }),
    );
    assert_golden(
        "window_verification_inconsistent_extension.json",
        &to_value(&WindowVerification::InconsistentExtension {
            from_tree_size: 2,
            to_tree_size: 3,
        }),
    );
    assert_golden(
        "window_verification_row_not_included.json",
        &to_value(&WindowVerification::RowNotIncluded { leaf_index: 2 }),
    );
    assert_golden(
        "window_verification_anchor_mismatch.json",
        &to_value(&WindowVerification::AnchorMismatch {
            tree_size: 2,
            anchor_checkpoint_hash: format!("sha256:{}", "b".repeat(64)).parse().unwrap(),
            pack_checkpoint_hash: format!("sha256:{}", "d".repeat(64)).parse().unwrap(),
        }),
    );
    assert_golden(
        "window_verification_signature_invalid.json",
        &to_value(&WindowVerification::SignatureInvalid(JudgedSignature {
            tree_size: 3,
            key_id: "audit-2026-q3".into(),
            purpose: "audit_checkpoint_v1".into(),
            public_key: format!("ed25519-pub:{}", "c".repeat(64)),
        })),
    );
    assert_golden(
        "window_verification_signature_required.json",
        &to_value(&WindowVerification::SignatureRequired { tree_size: 3 }),
    );
    assert_golden(
        "window_verification_malformed.json",
        &to_value(&WindowVerification::Malformed {
            detail: "window covers 2 rows but the pack carries 1".into(),
        }),
    );

    // The selective pack: a chosen subset, each row proven at its position.
    assert_golden(
        "selective_evidence_pack.json",
        &to_value(&SelectiveEvidencePack {
            manifest: SelectivePackManifest {
                pack_format_version: 19,
                pack_kind: "selective".into(),
                morpholog_version: "0.0.0".into(),
                tree_size: 3,
                root_hash: format!("sha256:{}", "c".repeat(64)).parse().unwrap(),
                checkpoint_hash: format!("sha256:{}", "d".repeat(64)).parse().unwrap(),
            },
            checkpoint: Checkpoint {
                tree_size: 3,
                root_hash: format!("sha256:{}", "c".repeat(64)).parse().unwrap(),
                prev_checkpoint_hash: Some(format!("sha256:{}", "b".repeat(64)).parse().unwrap()),
                checkpoint_hash: format!("sha256:{}", "d".repeat(64)).parse().unwrap(),
                signatures: Vec::new(),
                witnesses: Vec::new(),
            },
            rows: vec![sample_audit_row()],
            inclusion_proofs: vec![RowInclusionProof {
                leaf_index: 1,
                proof: vec![format!("sha256:{}", "f".repeat(64)).parse().unwrap()],
            }],
        }),
    );
    assert_golden(
        "selective_verification_intact.json",
        &to_value(&SelectiveVerification::Intact {
            tree_size: 3,
            rows_disclosed: 1,
            anchor: None,
        }),
    );
    assert_golden(
        "selective_verification_row_not_included.json",
        &to_value(&SelectiveVerification::RowNotIncluded { leaf_index: 1 }),
    );
    assert_golden(
        "selective_verification_anchor_mismatch.json",
        &to_value(&SelectiveVerification::AnchorMismatch {
            tree_size: 3,
            anchor_checkpoint_hash: format!("sha256:{}", "b".repeat(64)).parse().unwrap(),
            pack_checkpoint_hash: format!("sha256:{}", "d".repeat(64)).parse().unwrap(),
        }),
    );
    assert_golden(
        "selective_verification_signature_invalid.json",
        &to_value(&SelectiveVerification::SignatureInvalid(JudgedSignature {
            tree_size: 3,
            key_id: "audit-2026-q3".into(),
            purpose: "audit_checkpoint_v1".into(),
            public_key: format!("ed25519-pub:{}", "c".repeat(64)),
        })),
    );
    assert_golden(
        "selective_verification_signature_required.json",
        &to_value(&SelectiveVerification::SignatureRequired { tree_size: 3 }),
    );
    assert_golden(
        "selective_verification_malformed.json",
        &to_value(&SelectiveVerification::Malformed {
            detail: "a selective pack must disclose at least one row".into(),
        }),
    );
}

fn sample_receipt() -> EvaluationReceipt {
    let utilisation = |facility: &str, figure: &str| ClaimInstance {
        predicate: "FacilityUtilisation".into(),
        args: vec![
            EvalValue::Subject(Subject::from(facility)),
            EvalValue::Decimal(Decimal::from_str(figure).unwrap()),
        ],
    };
    let checkpoint = sample_checkpoint();
    EvaluationReceipt {
        receipt_format_version: 1,
        program_hash: format!("sha256:{}", "c".repeat(64)),
        semantics_version: 1,
        checkpoint: ReceiptCheckpoint {
            tree_size: checkpoint.tree_size,
            root_hash: checkpoint.root_hash,
            checkpoint_hash: checkpoint.checkpoint_hash,
        },
        query: ReceiptQuery::Derived {
            predicate: "FacilityUtilisation".into(),
        },
        answer: vec![utilisation("f1", "0.4"), utilisation("f2", "0.25")],
    }
}

/// A report on a receipt over an intact complete prefix.
fn receipt_report(
    receipt: ReceiptForm,
    verdict: TreeVerification,
    checkpoint: CheckpointMatch,
    program: ProgramMatch,
    evaluation: Evaluation,
) -> ReceiptVerificationReport {
    let intact = matches!(verdict, TreeVerification::Intact { .. });
    ReceiptVerificationReport {
        receipt,
        verdict_kind: VerdictKind::Prefix,
        evidence: PackVerificationReport {
            verdict: PackVerdict::Prefix(verdict),
            witnesses: None,
            role_rebindings: if intact {
                no_rebindings()
            } else {
                RoleRebindings::NotEvaluated
            },
        },
        completeness: if intact {
            Completeness::Complete
        } else {
            Completeness::NotChecked
        },
        checkpoint,
        program,
        evaluation,
    }
}

#[test]
fn receipt_envelopes_serialize_as_pinned() {
    let intact = || TreeVerification::Intact {
        checkpoints: 1,
        tree_size: 2,
        anchor: None,
    };
    let receipt = sample_receipt();
    assert_golden_bytes("evaluation_receipt.json", &receipt);
    // Every evaluation outcome, each behind the layers that let it run.
    for (name, evaluation) in [
        ("reproduced", Evaluation::Reproduced),
        (
            "differs",
            Evaluation::Differs {
                missing: 1,
                unexpected: 0,
            },
        ),
        (
            "query_unknown",
            Evaluation::QueryUnknown {
                predicate: "Wibble".into(),
            },
        ),
        (
            "errored",
            Evaluation::Errored {
                detail: "division by zero".into(),
            },
        ),
        (
            "not_re_evaluated",
            Evaluation::NotReEvaluated {
                receipt_semantics: 2,
                binary_semantics: 1,
            },
        ),
    ] {
        assert_golden_bytes(
            &format!("receipt_verification_report_{name}.json"),
            &receipt_report(
                ReceiptForm::WellFormed,
                intact(),
                CheckpointMatch::Matches,
                ProgramMatch::Matches,
                evaluation,
            ),
        );
    }
    let other = ReceiptCheckpoint {
        tree_size: 3,
        ..receipt.checkpoint
    };
    assert_golden_bytes(
        "receipt_verification_report_mismatched.json",
        &receipt_report(
            ReceiptForm::WellFormed,
            intact(),
            CheckpointMatch::Differs {
                receipt: receipt.checkpoint.clone(),
                pack: other,
            },
            ProgramMatch::Differs {
                receipt: receipt.program_hash,
                supplied: format!("sha256:{}", "d".repeat(64)),
            },
            Evaluation::NotEvaluated,
        ),
    );
    assert_golden_bytes(
        "receipt_verification_report_malformed.json",
        &receipt_report(
            ReceiptForm::Malformed {
                detail: "the answer is not in canonical order, or repeats a row".into(),
            },
            TreeVerification::MalformedPack {
                detail: "the pack could not be read".into(),
            },
            CheckpointMatch::NotChecked,
            ProgramMatch::NotChecked,
            Evaluation::NotEvaluated,
        ),
    );
    let mut window = receipt_report(
        ReceiptForm::WellFormed,
        intact(),
        CheckpointMatch::NotChecked,
        ProgramMatch::Matches,
        Evaluation::NotEvaluated,
    );
    window.evidence.verdict = PackVerdict::Window(WindowVerification::Intact {
        from_tree_size: 2,
        to_tree_size: 3,
        rows: 1,
        anchor: None,
    });
    window.verdict_kind = VerdictKind::Window;
    window.evidence.role_rebindings = RoleRebindings::Evaluated {
        scope: RebindingScope::Window,
        rows_with_oid: 1,
        rows_without_oid: 0,
        changes: Vec::new(),
    };
    window.completeness = Completeness::NotComplete;
    assert_golden_bytes("receipt_verification_report_not_complete.json", &window);
}

// ============================================================
// Pin layer: every golden validates against its $defs entry in the
// embedded result.json.
// ============================================================

fn result_schema() -> serde_json::Value {
    serde_json::from_str(include_str!("../src/schemas/result.json"))
        .expect("the embedded result schema is valid JSON")
}

/// One string a pattern must match: where it is, the string, the pattern.
type PatternCheck = (String, String, String);

/// Structural validation: discriminants (const/enum), required keys,
/// keys a `not` forbids together, no extra keys, minimum and maximum,
/// the `uuid`, `date`, `date-time` and `duration` formats, recursing
/// through properties, items, $ref and oneOf. Patterns are not read
/// here; [`walk`] collects them for [`assert_patterns_hold`].
fn validate(
    value: &serde_json::Value,
    schema: &serde_json::Value,
    defs: &serde_json::Value,
    path: &str,
) -> Result<(), String> {
    walk(value, schema, defs, path, &mut Vec::new())
}

/// [`validate`], collecting each string under a `pattern` on the path it
/// accepts. A `oneOf` branch keeps its strings only if it is the branch
/// that matched; the union branches are told apart by their constants,
/// so a pattern never decides which branch matches.
fn walk(
    value: &serde_json::Value,
    schema: &serde_json::Value,
    defs: &serde_json::Value,
    path: &str,
    patterns: &mut Vec<PatternCheck>,
) -> Result<(), String> {
    if let Some(reference) = schema.get("$ref").and_then(|r| r.as_str()) {
        let name = reference
            .strip_prefix("#/$defs/")
            .ok_or_else(|| format!("{path}: unsupported $ref {reference}"))?;
        let target = defs
            .get(name)
            .ok_or_else(|| format!("{path}: $ref to unknown def {name}"))?;
        return walk(value, target, defs, path, patterns);
    }
    if let Some(branches) = schema.get("oneOf").and_then(|o| o.as_array()) {
        let mut failures = Vec::new();
        let mut matched = Vec::new();
        for (i, branch) in branches.iter().enumerate() {
            let mut own = Vec::new();
            match walk(value, branch, defs, &format!("{path}|{i}"), &mut own) {
                Ok(()) => matched.push(own),
                Err(e) => failures.push(e),
            }
        }
        return match matched.len() {
            1 => {
                patterns.extend(matched.remove(0));
                Ok(())
            }
            0 => Err(format!("{path}: no oneOf branch matched ({failures:?})")),
            n => Err(format!("{path}: {n} oneOf branches all matched")),
        };
    }
    if let Some(expected) = schema.get("const") {
        return if value == expected {
            Ok(())
        } else {
            Err(format!("{path}: expected const {expected}, got {value}"))
        };
    }
    if let Some(allowed) = schema.get("enum").and_then(|e| e.as_array()) {
        return if allowed.contains(value) {
            Ok(())
        } else {
            Err(format!("{path}: {value} not in enum {allowed:?}"))
        };
    }
    let types: Vec<&str> = match schema.get("type") {
        Some(serde_json::Value::String(s)) => vec![s.as_str()],
        Some(serde_json::Value::Array(a)) => a.iter().filter_map(|t| t.as_str()).collect(),
        _ => return Ok(()),
    };
    let matches_type = types.iter().any(|t| match *t {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "null" => value.is_null(),
        _ => false,
    });
    if !matches_type {
        return Err(format!("{path}: {value} is not of type {types:?}"));
    }
    if let Some(text) = value.as_str() {
        if let Some(pattern) = schema.get("pattern").and_then(|p| p.as_str()) {
            patterns.push((path.to_string(), text.to_string(), pattern.to_string()));
        }
        let format = schema.get("format").and_then(|f| f.as_str());
        let well_formed = match format {
            None => true,
            Some("uuid") => uuid::Uuid::parse_str(text).is_ok(),
            Some("date") => text.parse::<jiff::civil::Date>().is_ok(),
            Some("date-time") => text.parse::<jiff::Timestamp>().is_ok(),
            Some("duration") => text.parse::<jiff::SignedDuration>().is_ok(),
            Some(other) => return Err(format!("{path}: the walker reads no format `{other}`")),
        };
        if !well_formed {
            return Err(format!(
                "{path}: {text:?} is not a {}",
                format.unwrap_or("")
            ));
        }
    }
    let as_int = |v: &serde_json::Value| {
        v.as_i64()
            .map(i128::from)
            .or_else(|| v.as_u64().map(i128::from))
    };
    if let Some(n) = as_int(value) {
        if let Some(min) = schema.get("minimum").and_then(as_int)
            && n < min
        {
            return Err(format!("{path}: {n} is below the minimum {min}"));
        }
        if let Some(max) = schema.get("maximum").and_then(as_int)
            && n > max
        {
            return Err(format!("{path}: {n} is above the maximum {max}"));
        }
    }
    if value.is_object() && types.contains(&"object") {
        let object = value.as_object().unwrap();
        let properties = schema.get("properties").and_then(|p| p.as_object());
        if let Some(required) = schema.get("required").and_then(|r| r.as_array()) {
            for key in required.iter().filter_map(|k| k.as_str()) {
                if !object.contains_key(key) {
                    return Err(format!("{path}: missing required key `{key}`"));
                }
            }
        }
        // A `not` here only ever forbids keys together; any other shape
        // would pass unread, so it is refused.
        if let Some(not) = schema.get("not") {
            let forbidden = not
                .get("required")
                .and_then(|r| r.as_array())
                .filter(|_| {
                    not.as_object()
                        .is_some_and(|o| o.keys().all(|k| k == "required" || k == "description"))
                })
                .ok_or_else(|| format!("{path}: only a `not` of required keys is read: {not}"))?;
            if forbidden
                .iter()
                .filter_map(|k| k.as_str())
                .all(|k| object.contains_key(k))
            {
                return Err(format!(
                    "{path}: carries {forbidden:?} together, which `not` forbids"
                ));
            }
        }
        if let Some(deps) = schema.get("dependentRequired").and_then(|d| d.as_object()) {
            for (trigger, needed) in deps {
                if object.contains_key(trigger.as_str()) {
                    for key in needed
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|k| k.as_str())
                    {
                        if !object.contains_key(key) {
                            return Err(format!(
                                "{path}: `{trigger}` present without `{key}` (dependentRequired)"
                            ));
                        }
                    }
                }
            }
        }
        for (key, item) in object {
            let property_schema = properties.and_then(|p| p.get(key));
            match property_schema {
                Some(s) => walk(item, s, defs, &format!("{path}.{key}"), patterns)?,
                None => match schema.get("additionalProperties") {
                    Some(serde_json::Value::Bool(false)) => {
                        return Err(format!("{path}: unexpected key `{key}`"));
                    }
                    Some(extra) if extra.is_object() => {
                        walk(item, extra, defs, &format!("{path}.{key}"), patterns)?;
                    }
                    _ => {}
                },
            }
        }
    }
    if value.is_array()
        && let Some(items) = schema.get("items")
    {
        for (i, item) in value.as_array().unwrap().iter().enumerate() {
            walk(item, items, defs, &format!("{path}[{i}]"), patterns)?;
        }
    }
    Ok(())
}

/// Every collected string matches its pattern, asked of PostgreSQL in one
/// statement. Its regular expressions read the schema's patterns (anchors,
/// classes, counted repeats, the duration's lookahead) as JSON Schema
/// reads them.
async fn assert_patterns_hold(checks: &[PatternCheck]) {
    assert!(!checks.is_empty(), "anti-vacuity: no pattern was reached");
    let pool = sqlx::PgPool::connect(&std::env::var("DATABASE_URL").expect("DATABASE_URL"))
        .await
        .unwrap();
    let (texts, patterns): (Vec<&str>, Vec<&str>) = checks
        .iter()
        .map(|(_, text, pattern)| (text.as_str(), pattern.as_str()))
        .unzip();
    let failed: Vec<i64> = sqlx::query_scalar(
        "SELECT i - 1 FROM unnest($1::text[], $2::text[]) WITH ORDINALITY AS t(s, p, i)
         WHERE s !~ p ORDER BY i",
    )
    .bind(&texts)
    .bind(&patterns)
    .fetch_all(&pool)
    .await
    .unwrap();
    let failed: Vec<&PatternCheck> = failed
        .iter()
        .map(|&i| &checks[usize::try_from(i).unwrap()])
        .collect();
    assert!(
        failed.is_empty(),
        "strings their pattern refuses: {failed:?}"
    );
}

/// Every arm of the trace union appears in some traced golden. The arms
/// come from the schema, so a new arm without a sample fails here.
#[test]
fn every_trace_arm_appears_in_a_golden() {
    let schema = result_schema();
    let defs = schema.get("$defs").expect("$defs");

    // The discriminant values the schema declares, per union.
    let consts = |def: &str, key: &str| -> Vec<String> {
        defs.get(def)
            .and_then(|d| d.get("oneOf"))
            .and_then(|o| o.as_array())
            .expect("a discriminated union")
            .iter()
            .map(|arm| {
                arm.get("properties")
                    .and_then(|p| p.get(key))
                    .and_then(|k| k.get("const"))
                    .and_then(|c| c.as_str())
                    .expect("each arm pins its discriminant")
                    .to_string()
            })
            .collect()
    };
    let kinds = consts("trace_entry", "kind");
    let require_arms = consts("require_outcome", "status");
    let bind_arms = consts("bind_one_outcome", "status");
    assert!(
        kinds.len() > 5 && require_arms.len() == 2 && bind_arms.len() == 3,
        "anti-vacuity: the arms must be read, not silently empty"
    );

    // What the goldens actually contain, descending through `for` bodies
    // and `if` branches.
    let mut seen_kinds = std::collections::BTreeSet::new();
    let mut seen_statuses = std::collections::BTreeSet::new();
    fn walk(
        entries: &[serde_json::Value],
        kinds: &mut std::collections::BTreeSet<String>,
        statuses: &mut std::collections::BTreeSet<String>,
    ) {
        for e in entries {
            if let Some(k) = e.get("kind").and_then(|k| k.as_str()) {
                kinds.insert(k.to_string());
            }
            if let Some(st) = e
                .get("outcome")
                .and_then(|o| o.get("status"))
                .and_then(|s| s.as_str())
            {
                statuses.insert(st.to_string());
            }
            if let Some(iters) = e.get("iterations").and_then(|i| i.as_array()) {
                for it in iters {
                    if let Some(sub) = it.get("trace").and_then(|t| t.as_array()) {
                        walk(sub, kinds, statuses);
                    }
                }
            }
            if let Some(sub) = e.get("trace").and_then(|t| t.as_array()) {
                walk(sub, kinds, statuses);
            }
        }
    }
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/envelopes");
    let mut traced_goldens = 0;
    for entry in std::fs::read_dir(&dir).expect("golden dir") {
        let path = entry.expect("dir entry").path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if !name.starts_with("traced_") {
            continue;
        }
        traced_goldens += 1;
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        if let Some(trace) = value.get("trace").and_then(|t| t.as_array()) {
            walk(trace, &mut seen_kinds, &mut seen_statuses);
        }
    }
    assert!(
        traced_goldens > 1,
        "anti-vacuity: traced goldens must exist"
    );

    for kind in kinds {
        assert!(
            seen_kinds.contains(&kind),
            "no traced golden contains a `{kind}` step; the schema describes an arm \
             nothing produced. Add a real run that reaches it."
        );
    }
    for status in require_arms.into_iter().chain(bind_arms) {
        assert!(
            seen_statuses.contains(&status),
            "no traced golden contains a `{status}` outcome; add a real run that reaches it."
        );
    }
}

/// A gate refusal carrying an invariant version or a witness is not a row
/// the writer can produce, so the schema must refuse it.
#[test]
fn a_gate_row_cannot_carry_an_invariant_version() {
    let schema = result_schema();
    let defs = schema.get("$defs").expect("$defs");
    let def = defs.get("rejection_row").expect("rejection_row");
    let mut gate: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(golden_dir().join("rejection_row_gate.json")).unwrap(),
    )
    .unwrap();
    // The untouched row must validate, or the refusals below prove nothing.
    validate(&gate, def, defs, "rejection_row").expect("the gate golden validates as it stands");

    gate["invariant_version"] = serde_json::json!(4);
    assert!(
        validate(&gate, def, defs, "rejection_row").is_err(),
        "a gate refusal with an invariant version must not validate"
    );

    // A gate refusal carries the bindings it was judged under, and the
    // schema admits them; its golden with one validates as it stands.
    let with_witness: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(golden_dir().join("rejection_row_gate_with_witness.json"))
            .unwrap(),
    )
    .unwrap();
    validate(&with_witness, def, defs, "rejection_row").expect("a gate row with a witness");
}

/// A committed receipt without its draws or its count of new claims is
/// refused: single, atomic, or a batch row. The goldens carry both keys,
/// so they alone would still validate against a schema that had stopped
/// requiring one.
#[test]
fn a_committed_receipt_without_a_required_field_is_refused() {
    let schema = result_schema();
    let defs = &schema["$defs"];
    let read = |name: &str| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(golden_dir().join(name)).unwrap()).unwrap()
    };
    let receipts = [
        ("committed", read("committed.json")),
        (
            "atomic_act",
            read("transact_committed.json")["acts"][0].clone(),
        ),
        ("batch_receipt", read("batch_committed_receipt.json")),
    ];
    for (def, golden) in receipts {
        validate(&golden, &defs[def], defs, def).expect("the golden validates");
        for field in ["drawn_subjects", "new_claims"] {
            let mut without = golden.clone();
            without.as_object_mut().unwrap().remove(field);
            let err = validate(&without, &defs[def], defs, def).unwrap_err();
            assert!(err.contains(field), "{def}: {err}");
        }
    }
}

/// Only `invalid_arguments` may name a parameter: the same receipt under
/// any other code is refused, in each of the three error shapes.
#[test]
fn a_parameter_under_another_code_is_refused() {
    let schema = result_schema();
    let defs = &schema["$defs"];
    for (golden, def) in [
        ("propose_error_invalid_arguments.json", "request_error"),
        (
            "batch_error_receipt_invalid_arguments.json",
            "batch_receipt",
        ),
        (
            "session_error_receipt_invalid_arguments.json",
            "session_error_receipt",
        ),
    ] {
        let named: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(golden_dir().join(golden)).unwrap())
                .unwrap();
        assert_eq!(named["parameter"], "quantity", "{golden}");
        validate(&named, &defs[def], defs, def).expect("the golden validates");
        for code in defs["propose_error_code"]["enum"].as_array().unwrap() {
            if code == "invalid_arguments" {
                continue;
            }
            let mut other = named.clone();
            other["code"] = code.clone();
            if code == "kernel_error" {
                other["kind"] = serde_json::json!("division_by_zero");
            }
            assert!(
                validate(&other, &defs[def], defs, def).is_err(),
                "{def} admits a parameter on {code}"
            );
        }
    }
}

/// No golden carries an empty `witness`. Absent means nothing was
/// captured; `[]` would claim the rule read nothing, never true of a
/// refusal. The walker ignores the schema's `minItems`, so this checks it.
#[test]
fn no_golden_carries_an_empty_witness() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/envelopes");
    let mut checked = 0;
    for entry in std::fs::read_dir(&dir).expect("golden dir") {
        let path = entry.expect("dir entry").path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let text = std::fs::read_to_string(&path).expect("read");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        fn scan(v: &serde_json::Value, name: &str, checked: &mut usize) {
            match v {
                serde_json::Value::Object(map) => {
                    if let Some(w) = map.get("witness") {
                        *checked += 1;
                        assert_ne!(
                            w.as_array().map(std::vec::Vec::len),
                            Some(0),
                            "{name} carries an empty witness; it should be absent instead"
                        );
                    }
                    for v in map.values() {
                        scan(v, name, checked);
                    }
                }
                serde_json::Value::Array(items) => {
                    for v in items {
                        scan(v, name, checked);
                    }
                }
                _ => {}
            }
        }
        scan(&value, &name, &mut checked);
    }
    assert!(
        checked > 1,
        "anti-vacuity: goldens carrying a witness must exist, found {checked}"
    );
}

#[tokio::test]
async fn every_golden_validates_against_its_defs_entry() {
    let schema = result_schema();
    let defs = schema.get("$defs").expect("result.json has $defs");
    let cases = [
        ("committed.json", "committed"),
        ("rejected.json", "rejected"),
        ("rejected_with_explanation.json", "rejected"),
        ("rejected_gate_with_related_parameters.json", "rejected"),
        ("rejected_gate_with_fraction.json", "rejected"),
        ("traced_committed.json", "traced_envelope"),
        ("traced_rejected.json", "traced_envelope"),
        ("traced_rejected_at_gate.json", "traced_envelope"),
        ("traced_rejected_at_bind.json", "traced_envelope"),
        ("traced_errored.json", "traced_envelope"),
        ("batch_committed_receipt.json", "batch_receipt"),
        ("batch_rejected_receipt.json", "batch_receipt"),
        ("batch_rejected_receipt_with_compared.json", "batch_receipt"),
        ("batch_error_receipt.json", "batch_receipt"),
        ("batch_error_receipt_kernel_error.json", "batch_receipt"),
        ("batch_error_receipt_not_committed.json", "batch_receipt"),
        (
            "batch_error_receipt_invalid_arguments.json",
            "batch_receipt",
        ),
        (
            "batch_error_receipt_invalid_arguments_unnamed.json",
            "batch_receipt",
        ),
        ("transact_committed.json", "atomic_outcome"),
        ("transact_rejected.json", "atomic_outcome"),
        (
            "transact_rejected_with_related_parameters.json",
            "atomic_outcome",
        ),
        ("transact_error.json", "atomic_outcome"),
        ("propose_error_not_committed.json", "request_error"),
        ("propose_error_kernel_error.json", "request_error"),
        ("propose_error_invalid_arguments.json", "request_error"),
        (
            "propose_error_invalid_arguments_unnamed.json",
            "request_error",
        ),
        (
            "session_error_receipt_invalid_arguments.json",
            "session_error_receipt",
        ),
        (
            "session_error_receipt_invalid_arguments_unnamed.json",
            "session_error_receipt",
        ),
        ("transact_rejected_session.json", "atomic_outcome"),
        ("transact_rejected_with_explanation.json", "atomic_outcome"),
        (
            "session_error_receipt_commit_outcome_unknown.json",
            "session_error_receipt",
        ),
        ("session_ready.json", "session_ready"),
        ("session_error_receipt.json", "session_error_receipt"),
        ("explanation_admissible.json", "explanation"),
        ("explained_acts.json", "explained_acts"),
        ("explained_acts_session.json", "explained_acts"),
        ("explanation_session.json", "explanation"),
        ("explanation_gate.json", "explanation"),
        ("explanation_gate_named.json", "explanation"),
        ("explanation_gate_also_refused.json", "explanation"),
        ("explanation_invariant.json", "explanation"),
        ("explanation_broken_cases.json", "explanation"),
        ("explanation_invariant_no_witness.json", "explanation"),
        ("explanation_error.json", "explanation"),
        ("outbox_row.json", "outbox_row"),
        ("migration_report_behind.json", "migration_report"),
        ("migration_report_applied.json", "migration_report"),
        ("migration_report_respelt.json", "migration_report"),
        ("migration_report_drop_first.json", "migration_report"),
        ("roles_move_report.json", "roles_move_report"),
        ("migration_report_ahead.json", "migration_report"),
        ("migration_report_below_baseline.json", "migration_report"),
        (
            "migration_report_below_baseline_no_record.json",
            "migration_report",
        ),
        ("provision_report_applied.json", "provision_report"),
        ("provision_report_history.json", "provision_report"),
        ("provision_report_dry_run.json", "provision_report"),
        ("provision_report_conflict.json", "provision_report"),
        ("provision_report_pruned.json", "provision_report"),
        ("provision_report_current.json", "provision_report"),
        ("rejection_row.json", "rejection_row"),
        ("rejection_row_gate.json", "rejection_row"),
        ("rejection_row_past_the_decimal_range.json", "rejection_row"),
        ("outbox_claim.json", "outbox_claim"),
        ("outbox_claim_null.json", "outbox_claim"),
        ("outbox_update_applied.json", "outbox_update"),
        ("outbox_update_lease_lost.json", "outbox_update"),
        ("coverage_report.json", "coverage_report"),
        ("score_report.json", "score_report"),
        ("score_report_split.json", "score_report"),
        ("batch_score.json", "batch_score"),
        ("rehearsal_report.json", "rehearsal_report"),
        ("audit_row.json", "audit_row"),
        ("audit_row_attested.json", "audit_row"),
        ("audit_row_attested_with_role_oid.json", "audit_row"),
        ("audit_row_self_describing.json", "audit_row"),
        ("audit_row_model_hash.json", "audit_row"),
        ("audit_row_semantics_version.json", "audit_row"),
        ("audit_row_drawn_subjects.json", "audit_row"),
        ("audit_row_named.json", "audit_row_named"),
        ("check_report.json", "check_report"),
        ("check_report_routes.json", "check_report"),
        ("check_report_cases.json", "check_report"),
        ("check_report_no_invariants.json", "check_report"),
        ("hash_report.json", "hash_report"),
        ("init_report.json", "init_report"),
        ("init_report_least_privilege.json", "init_report"),
        ("named_claim.json", "named_claim"),
        ("claim_instances.json", "claim_instance_array"),
        ("guarantees.json", "guarantee_array"),
        ("named_claims.json", "named_claim_array"),
        ("claim_reads.json", "claim_read_array"),
        ("named_claim_reads.json", "named_claim_read_array"),
        ("refresh_snapshots_report.json", "refresh_snapshots_report"),
        (
            "refresh_snapshots_report_none_kept.json",
            "refresh_snapshots_report",
        ),
        ("verify_report_consistent.json", "verify_report"),
        ("verify_report_divergent.json", "verify_report"),
        ("verify_report_respelt.json", "verify_report"),
        ("verify_report_indeterminate.json", "verify_report"),
        ("verify_report_lists_exact.json", "verify_report"),
        ("verify_report_lists_differ.json", "verify_report"),
        ("verify_report_with_views.json", "verify_report"),
        ("views_verification_intact.json", "views_verification"),
        ("views_verification_tampered.json", "views_verification"),
        ("views_verification_not_sealed.json", "views_verification"),
        ("checkpoint_created.json", "checkpoint_outcome"),
        ("checkpoint_created_signed.json", "checkpoint_outcome"),
        ("checkpoint_no_new_rows.json", "checkpoint_outcome"),
        ("checkpoint_refusal_not_covered.json", "checkpoint_refusal"),
        ("preflight_error_not_initialised.json", "preflight_error"),
        ("checkpoint_created_witnessed.json", "checkpoint_outcome"),
        ("checkpoint_witnessed.json", "checkpoint"),
        ("checkpoints_read.json", "checkpoints_read"),
        ("checkpoints_read_none.json", "checkpoints_read"),
        ("verify_report_witnessed.json", "verify_report"),
        ("pack_verification_report.json", "pack_verification_report"),
        ("evaluation_receipt.json", "evaluation_receipt"),
        (
            "receipt_verification_report_reproduced.json",
            "receipt_verification_report",
        ),
        (
            "receipt_verification_report_differs.json",
            "receipt_verification_report",
        ),
        (
            "receipt_verification_report_mismatched.json",
            "receipt_verification_report",
        ),
        (
            "receipt_verification_report_query_unknown.json",
            "receipt_verification_report",
        ),
        (
            "receipt_verification_report_errored.json",
            "receipt_verification_report",
        ),
        (
            "receipt_verification_report_not_re_evaluated.json",
            "receipt_verification_report",
        ),
        (
            "receipt_verification_report_malformed.json",
            "receipt_verification_report",
        ),
        (
            "receipt_verification_report_not_complete.json",
            "receipt_verification_report",
        ),
        (
            "pack_verification_report_selective_rebinding.json",
            "pack_verification_report",
        ),
        ("witness_verdict_invalid.json", "witness_verdict"),
        ("witness_verdict_unverified.json", "witness_verdict"),
        ("witness_verdict_unsupported.json", "witness_verdict"),
        ("prefix_pack_manifest.json", "prefix_pack_manifest"),
        ("tree_verification_chain_broken.json", "tree_verification"),
        (
            "tree_verification_anchor_mismatch.json",
            "tree_verification",
        ),
        ("tree_verification_malformed_pack.json", "tree_verification"),
        (
            "tree_verification_activation_faulty.json",
            "tree_verification",
        ),
        (
            "tree_verification_unsupported_pack.json",
            "tree_verification",
        ),
        (
            "tree_verification_signature_invalid.json",
            "tree_verification",
        ),
        (
            "tree_verification_unauthorized_key.json",
            "tree_verification",
        ),
        (
            "tree_verification_signature_required.json",
            "tree_verification",
        ),
        (
            "tree_verification_signing_key_required.json",
            "tree_verification",
        ),
        ("window_evidence_pack.json", "window_evidence_pack"),
        ("selective_evidence_pack.json", "selective_evidence_pack"),
        (
            "selective_verification_intact.json",
            "selective_verification",
        ),
        (
            "selective_verification_row_not_included.json",
            "selective_verification",
        ),
        (
            "selective_verification_anchor_mismatch.json",
            "selective_verification",
        ),
        (
            "selective_verification_signature_invalid.json",
            "selective_verification",
        ),
        (
            "selective_verification_signature_required.json",
            "selective_verification",
        ),
        (
            "selective_verification_malformed.json",
            "selective_verification",
        ),
        ("window_verification_intact.json", "window_verification"),
        (
            "window_verification_intact_anchored.json",
            "window_verification",
        ),
        (
            "tree_verification_intact_anchored.json",
            "tree_verification",
        ),
        (
            "selective_verification_intact_anchored.json",
            "selective_verification",
        ),
        (
            "window_verification_inconsistent_extension.json",
            "window_verification",
        ),
        (
            "window_verification_row_not_included.json",
            "window_verification",
        ),
        (
            "window_verification_anchor_mismatch.json",
            "window_verification",
        ),
        (
            "window_verification_signature_invalid.json",
            "window_verification",
        ),
        (
            "window_verification_signature_required.json",
            "window_verification",
        ),
        ("window_verification_malformed.json", "window_verification"),
    ];
    let mut patterns = Vec::new();
    for (file, def) in cases {
        let golden: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(golden_dir().join(file))
                .unwrap_or_else(|e| panic!("missing golden {file} ({e}); run UPDATE_GOLDENS=1")),
        )
        .unwrap();
        let entry = defs
            .get(def)
            .unwrap_or_else(|| panic!("result.json lacks $defs entry `{def}`"));
        walk(&golden, entry, defs, file, &mut patterns)
            .unwrap_or_else(|e| panic!("{file} does not match $defs/{def}: {e}"));
    }
    assert_patterns_hold(&patterns).await;
}

// The session answers with the pinned shapes: every response in its
// transcript validates against the entry its request names, so a read the
// session adds cannot drift from the schema unseen.
#[tokio::test]
async fn every_session_transcript_answer_validates_against_its_defs_entry() {
    let schema = result_schema();
    let defs = schema.get("$defs").expect("result.json has $defs");
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/session/transcript.ndjson");
    let transcript = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<serde_json::Value> = transcript
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let mut answers = vec![("session_ready", &lines[0])];
    for pair in lines[1..].chunks(2) {
        let (request, response) = (&pair[0], &pair[1]);
        let named = request["named"] == serde_json::json!(true);
        let def = if response["status"] == "error" {
            "session_error_receipt"
        } else {
            match request["op"].as_str().unwrap() {
                "propose" => "batch_receipt",
                "explain" => "explanation",
                "transact" => "atomic_outcome",
                "claims" if named => "named_claim_read_array",
                "claims" => "claim_read_array",
                "derived" if named => "named_claim_array",
                "derived" => "claim_instance_array",
                "audit" if named => "audit_row_named_array",
                "audit" => "audit_row_array",
                "rejections" => "rejection_row_array",
                "ping" => "session_ready",
                other => panic!("the transcript has an op this test does not map: {other}"),
            }
        };
        answers.push((def, response));
    }
    let mut patterns = Vec::new();
    for (def, answer) in answers {
        let entry = defs
            .get(def)
            .unwrap_or_else(|| panic!("result.json lacks $defs entry `{def}`"));
        walk(answer, entry, defs, def, &mut patterns)
            .unwrap_or_else(|e| panic!("{answer} does not match $defs/{def}: {e}"));
    }
    assert_patterns_hold(&patterns).await;
}

// Every $ref in the schema resolves to a $defs entry.
#[test]
fn every_internal_ref_resolves() {
    let schema = result_schema();
    let defs = schema.get("$defs").unwrap().as_object().unwrap();
    let mut stack = vec![schema.clone()];
    while let Some(node) = stack.pop() {
        match node {
            serde_json::Value::Object(map) => {
                if let Some(reference) = map.get("$ref").and_then(|r| r.as_str()) {
                    let name = reference.strip_prefix("#/$defs/").unwrap_or_else(|| {
                        panic!("non-local $ref {reference}");
                    });
                    assert!(defs.contains_key(name), "$ref to unknown def {name}");
                }
                stack.extend(map.values().cloned());
            }
            serde_json::Value::Array(items) => stack.extend(items),
            _ => {}
        }
    }
}

/// Every error code the binary can emit is in the published enum, so an
/// embedder matching on the set never meets an unknown code.
#[test]
fn every_session_error_code_is_in_the_pinned_enum() {
    use morpholog_cli::envelopes::{ErrorCode, ProposeCode};
    let schema = result_schema();
    // The session receipt uses the whole set, the batch only what a
    // proposal row can produce. The schema admits nothing more.
    assert_eq!(
        schema["$defs"]["session_error_receipt"]["oneOf"][0]["properties"]["code"]["$ref"],
        "#/$defs/error_code_without_kind"
    );
    assert_eq!(
        schema["$defs"]["batch_receipt"]["oneOf"][2]["oneOf"][0]["properties"]["code"]["$ref"],
        "#/$defs/propose_error_code_without_kind"
    );
    // The plain codes are every code but the two with a branch of their
    // own: `kernel_error` carries a kind, `invalid_arguments` may carry a
    // parameter.
    let codes = |def: &str| -> Vec<String> {
        schema["$defs"][def]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };
    for (with_kind, without) in [
        ("propose_error_code", "propose_error_code_without_kind"),
        ("error_code", "error_code_without_kind"),
    ] {
        let mut expected = codes(with_kind);
        expected.retain(|c| c != "kernel_error" && c != "invalid_arguments");
        assert_eq!(codes(without), expected, "{without}");
    }
    let propose_published: Vec<String> = schema["$defs"]["propose_error_code"]["enum"]
        .as_array()
        .expect("the propose code enum is an array")
        .iter()
        .map(|v| v.as_str().expect("codes are strings").to_string())
        .collect();
    let propose_emitted: Vec<String> = ProposeCode::ALL
        .iter()
        .map(|c| {
            serde_json::to_value(ErrorCode::from(*c))
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        propose_published, propose_emitted,
        "propose_error_code must be exactly the codes a batch row can carry"
    );
    // Every code is either a proposal code or session-only.
    let session_only = [ErrorCode::UnknownOperation];
    for code in ErrorCode::ALL {
        let is_propose = ProposeCode::ALL
            .iter()
            .any(|p| ErrorCode::from(*p) == *code);
        assert!(
            is_propose != session_only.contains(code),
            "{code:?} must be exactly one of: a proposal code, a session-only code"
        );
    }
    let published = schema["$defs"]["error_code"]["enum"]
        .as_array()
        .expect("the code enum is an array")
        .iter()
        .map(|v| v.as_str().expect("codes are strings").to_string())
        .collect::<Vec<_>>();
    for code in ErrorCode::ALL {
        let wire = serde_json::to_value(code).expect("a code serialises");
        let wire = wire.as_str().expect("as a string");
        assert!(
            published.iter().any(|p| p == wire),
            "`{wire}` is emitted but not published in result.json; \
             an embedder matching the pinned set would not know it"
        );
    }
    assert_eq!(
        published.len(),
        ErrorCode::ALL.len(),
        "result.json publishes codes the binary cannot emit: {published:?}"
    );
}

/// `preflight_code` publishes exactly the codes the binary can print
/// before a report, so a deploy probe matches a code, never prose.
#[test]
fn every_preflight_code_is_published_and_no_other() {
    use morpholog_cli::envelopes::PreflightCode;
    let schema = result_schema();
    let published: Vec<String> = schema["$defs"]["preflight_code"]["enum"]
        .as_array()
        .expect("the code enum is an array")
        .iter()
        .map(|v| v.as_str().expect("codes are strings").to_string())
        .collect();
    let emitted: Vec<String> = PreflightCode::ALL
        .iter()
        .map(|code| {
            serde_json::to_value(code)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        published, emitted,
        "preflight_code must list exactly what the binary emits"
    );
}

/// A `kernel_error` says which kernel error it was by a published name,
/// one per error the kernel can raise, so a caller matches the name and
/// never the message.
#[test]
fn every_kernel_error_kind_is_in_the_pinned_enum() {
    let schema = result_schema();
    let published: Vec<&str> = schema["$defs"]["kernel_error_kind"]["enum"]
        .as_array()
        .expect("the kind enum is an array")
        .iter()
        .map(|v| v.as_str().expect("kinds are strings"))
        .collect();
    assert_eq!(published, morpholog_core::EvalError::KINDS);
}

/// The embedder guide's table of proposal-row codes lists exactly the codes
/// a proposal can carry, so a new code cannot ship undocumented.
#[test]
fn the_embedder_guide_lists_every_proposal_code() {
    use morpholog_cli::envelopes::{ErrorCode, ProposeCode};
    let guide = include_str!("../../../docs/embedder-integration.md");
    let table = guide
        .split_once("The proposal-row codes,")
        .expect("the guide introduces the table")
        .1;
    let documented: std::collections::BTreeSet<&str> = table
        .lines()
        .skip_while(|l| !l.starts_with('|'))
        .take_while(|l| l.starts_with('|'))
        .filter_map(|l| l.strip_prefix("| `")?.split_once('`'))
        .map(|(code, _)| code)
        .collect();
    let emitted: Vec<String> = ProposeCode::ALL
        .iter()
        .map(|c| {
            serde_json::to_value(ErrorCode::from(*c))
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let emitted: std::collections::BTreeSet<&str> = emitted.iter().map(String::as_str).collect();
    assert_eq!(documented, emitted);
}

// ============================================================
// The manual-schema intent ledger.
//
// result.json is written by hand. Each entry below is a reason it cannot
// be generated from the Rust types: a rule the types do not state, a name
// an embedder uses, a closed shape, or a format. Each is checked against
// the document, so removing one fails here by name.
// ============================================================

#[derive(Debug, Clone, Copy)]
enum Intent {
    /// The schema refuses what the Rust type would accept.
    StricterThanRust,
    /// A `$defs` name an embedder references directly.
    NamedDefinition,
    /// No unknown keys, on every object.
    ClosedShape,
    /// A spelling rule serde does not express.
    FormatConstraint,
}

fn every_node<'a>(
    node: &'a serde_json::Value,
    path: String,
    out: &mut Vec<(String, &'a serde_json::Value)>,
) {
    out.push((path.clone(), node));
    match node {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                every_node(v, format!("{path}/{k}"), out);
            }
        }
        serde_json::Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                every_node(v, format!("{path}/{i}"), out);
            }
        }
        _ => {}
    }
}

#[test]
fn the_manual_schema_intent_ledger_holds() {
    let schema = result_schema();
    let defs = &schema["$defs"];
    let mut nodes = Vec::new();
    every_node(&schema, String::new(), &mut nodes);

    let ledger: Vec<(Intent, &str, bool)> = vec![
        (
            Intent::StricterThanRust,
            "rejection_row: a gate row cannot carry an invariant version (the Rust struct holds an independent option)",
            defs["rejection_row"]["oneOf"]
                .as_array()
                .is_some_and(|arms| {
                    arms.iter().any(|arm| {
                        let props = &arm["properties"];
                        props.get("invariant_version").is_none() && props.get("witness").is_some()
                    })
                }),
        ),
        (
            Intent::StricterThanRust,
            "witness lists are absent, never empty (skip_serializing_if only makes them optional)",
            {
                let witnesses: Vec<_> = nodes
                    .iter()
                    .filter(|(path, _)| path.ends_with("/properties/witness"))
                    .collect();
                !witnesses.is_empty()
                    && witnesses
                        .iter()
                        .all(|(_, node)| node["minItems"].as_u64() >= Some(1))
            },
        ),
        (
            Intent::StricterThanRust,
            "tagged_value carries exactly the arms the runtime can emit (a calendar span never reaches the wire)",
            defs["tagged_value"]["oneOf"]
                .as_array()
                .is_some_and(|arms| {
                    let mut kinds: Vec<&str> = arms
                        .iter()
                        .filter_map(|arm| arm["properties"]["type"]["const"].as_str())
                        .collect();
                    kinds.sort_unstable();
                    kinds
                        == [
                            "bool",
                            "collection",
                            "date",
                            "decimal",
                            "duration",
                            "quantity",
                            "subject",
                            "timestamp",
                        ]
                }),
        ),
        (
            Intent::NamedDefinition,
            "the outcomes are addressable by name (a generated schema would inline enum variants)",
            [
                "committed",
                "rejected",
                "atomic_committed",
                "atomic_rejected",
                "errored",
            ]
            .iter()
            .all(|name| defs.get(*name).is_some())
                && schema["$defs"]["run_outcome"]["oneOf"]
                    == serde_json::json!([{"$ref": "#/$defs/committed"}, {"$ref": "#/$defs/rejected"}]),
        ),
        (
            Intent::ClosedShape,
            "every object with properties refuses unknown keys",
            nodes.iter().all(|(_, node)| {
                node.get("properties").is_none() || node["additionalProperties"] == false
            }),
        ),
        (
            Intent::FormatConstraint,
            "decimals, durations and digests are patterned strings; ids and instants carry formats",
            nodes
                .iter()
                .any(|(_, n)| n["pattern"] == morpholog_core::schema::DECIMAL_PATTERN)
                && nodes
                    .iter()
                    .any(|(_, n)| n["pattern"] == morpholog_core::schema::DURATION_PATTERN)
                && nodes
                    .iter()
                    .any(|(_, n)| n["pattern"] == "^sha256:[0-9a-f]{64}$")
                && nodes.iter().any(|(_, n)| n["format"] == "uuid")
                && nodes.iter().any(|(_, n)| n["format"] == "date-time"),
        ),
        (
            Intent::FormatConstraint,
            "row numbers are one-based (no Rust expression says so)",
            nodes
                .iter()
                .any(|(path, n)| path.ends_with("/properties/row") && n["minimum"] == 1),
        ),
    ];

    let broken: Vec<String> = ledger
        .iter()
        .filter(|(_, _, holds)| !holds)
        .map(|(intent, reason, _)| format!("{intent:?}: {reason}"))
        .collect();
    assert!(
        broken.is_empty(),
        "the hand-written schema lost an intent it exists to state:\n{}",
        broken.join("\n")
    );
}

/// The committed description of the trade-lifecycle views validates
/// against its definition: the one golden `generate views --describe`
/// and the Python client's reader both answer to.
#[test]
fn the_view_surface_golden_validates_against_its_def() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/10_trade_lifecycle/trade_lifecycle_views.json");
    let surface: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let schema = result_schema();
    let defs = schema.get("$defs").unwrap();
    validate(
        &surface,
        defs.get("view_surface").unwrap(),
        defs,
        "view_surface",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let views = surface["views"].as_array().unwrap();
    assert!(
        views.iter().any(|v| v["kind"] == "derived"),
        "a derived view is pinned too"
    );
    assert!(
        views
            .iter()
            .any(|v| v["identity"].as_array().is_some_and(|i| !i.is_empty())),
        "an identity is pinned"
    );
}

/// The committed description of the ledger's views with their history
/// views validates against the same definition.
#[test]
fn the_history_view_surface_golden_validates_against_its_def() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/views/ledger_history.json");
    let surface: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let schema = result_schema();
    let defs = schema.get("$defs").unwrap();
    validate(
        &surface,
        defs.get("view_surface").unwrap(),
        defs,
        "view_surface",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let views = surface["views"].as_array().unwrap();
    assert!(
        views.iter().any(|v| v["kind"] == "history"),
        "a history view is pinned"
    );
}

/// A refusal blames one comparison or reports every branch of an `or`,
/// never both: the schema refuses an envelope or a row carrying both.
#[test]
fn a_refusal_never_carries_both_compared_and_compared_branches() {
    let schema = result_schema();
    let defs = schema.get("$defs").expect("$defs");
    for (golden, def) in [
        ("rejected_gate_with_compared_branches.json", "rejected"),
        (
            "rejection_row_gate_with_compared_branches.json",
            "rejection_row",
        ),
    ] {
        let path = golden_dir().join(golden);
        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = defs.get(def).expect("def");
        validate(&value, entry, defs, def).expect("the golden validates as it stands");
        let first = value["compared_branches"][0].clone();
        value["compared"] = first;
        let err = validate(&value, entry, defs, def).expect_err("both together are refused");
        assert!(err.contains("which `not` forbids"), "{golden}: {err}");
    }
}
