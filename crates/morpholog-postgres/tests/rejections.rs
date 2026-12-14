//! The rejection log: a lawful rejection writes exactly one row to
//! `morpholog.rejections`, with kind, rule and version taken from the
//! structured reason. Every other outcome (commit, kernel error, database
//! error) writes nothing. The row is written after rollback, so these
//! tests also show that insert runs on every public propose path.

#![expect(
    clippy::expect_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;
use common::{reset_db, test_pool};

use common::{dec, subj, test_transition};
use morpholog_core::Program;
use morpholog_postgres::{
    PgPool, PgProposalOutcome, PgTracedOutcome, propose_against_pg_with_rejection_state,
};
use morpholog_surface::parse_program;

const FIXTURE: &str = r#"
program rejection_log_fixture

predicate Entry(entry_id: Subject, amount: Decimal)
    unique by (entry_id)
predicate Approved(entry_id: Subject)

transformation post(entry_id, amount):
    admit Entry(entry_id, amount)

transformation post_approved(entry_id, amount):
    require Approved(entry_id)
    admit Entry(entry_id, amount)

transformation repost(entry_id, amount):
    bind Entry(entry_id, prior)
    retract Entry(entry_id, prior)
    admit Entry(entry_id, amount)
"#;

fn fixture() -> Program {
    let p = parse_program(FIXTURE).expect("parses");
    p.validate().expect("validates");
    p
}

/// (transformation_name, kind, rule, invariant_version, reason,
/// arguments, actor) in `(rejected_at, rejection_id)` order, read from
/// the table directly.
type RejectionTuple = (
    String,
    String,
    String,
    Option<i64>,
    String,
    serde_json::Value,
    serde_json::Value,
);

async fn rejection_rows(pool: &PgPool) -> Vec<RejectionTuple> {
    sqlx::query_as(
        "SELECT transformation_name, kind, rule, invariant_version, reason, arguments, actor
         FROM morpholog.rejections
         ORDER BY rejected_at, rejection_id",
    )
    .fetch_all(pool)
    .await
    .expect("rejections readable")
}

#[tokio::test]
async fn an_invariant_rejection_writes_one_structured_row() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let p = fixture();
    let post = p.transformation("post").unwrap();

    let outcome = common::propose_pg_with_test_actor(
        &pool,
        &common::pg_program(p.clone()),
        post,
        vec![subj("e1"), dec(100)],
    )
    .await
    .expect("first post commits");
    assert!(matches!(outcome, PgProposalOutcome::Committed { .. }));

    let outcome = common::propose_pg_with_test_actor(
        &pool,
        &common::pg_program(p.clone()),
        post,
        vec![subj("e1"), dec(999)],
    )
    .await
    .expect("rejection is a lawful outcome, not an error");
    let PgProposalOutcome::Rejected { reason, .. } = outcome else {
        panic!("a conflicting entry id must be refused");
    };

    let rows = rejection_rows(&pool).await;
    assert_eq!(rows.len(), 1, "exactly one rejection row");
    let (name, kind, rule, version, recorded_reason, args, actor) = &rows[0];
    assert_eq!(name, "post");
    assert_eq!(kind, "invariant");
    assert_eq!(rule, "entry_unique_by_entry_id");
    assert_eq!(*version, Some(1), "generated discipline invariants are v1");
    assert_eq!(
        recorded_reason, &reason,
        "the recorded reason is the exact envelope string"
    );
    assert_eq!(
        args,
        &serde_json::json!([
            {"type": "subject", "value": "e1"},
            {"type": "decimal", "value": "999"}
        ]),
        "arguments round-trip through the same codec as audit"
    );
    assert_eq!(
        actor,
        &serde_json::json!({"type": "subject", "value": "test_actor"})
    );
}

#[tokio::test]
async fn a_require_rejection_records_the_gate_kind_and_rendered_rule() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let p = fixture();
    let post_approved = p.transformation("post_approved").unwrap();

    let outcome = common::propose_pg_with_test_actor(
        &pool,
        &common::pg_program(p.clone()),
        post_approved,
        vec![subj("e1"), dec(100)],
    )
    .await
    .expect("rejection is a lawful outcome");
    assert!(matches!(outcome, PgProposalOutcome::Rejected { .. }));

    let rows = rejection_rows(&pool).await;
    assert_eq!(rows.len(), 1);
    let (_, kind, rule, version, _, _, _) = &rows[0];
    assert_eq!(kind, "require");
    assert_eq!(rule, "Approved(entry_id)");
    assert_eq!(*version, None, "gate kinds carry no invariant version");
}

#[tokio::test]
async fn a_bind_rejection_records_the_bind_kind() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let p = fixture();
    let repost = p.transformation("repost").unwrap();

    let outcome = common::propose_pg_with_test_actor(
        &pool,
        &common::pg_program(p.clone()),
        repost,
        vec![subj("missing"), dec(5)],
    )
    .await
    .expect("rejection is a lawful outcome");
    assert!(matches!(outcome, PgProposalOutcome::Rejected { .. }));

    let rows = rejection_rows(&pool).await;
    assert_eq!(rows.len(), 1);
    let (_, kind, rule, version, _, _, _) = &rows[0];
    assert_eq!(kind, "bind");
    assert_eq!(rule, "Entry(entry_id, prior)");
    assert_eq!(*version, None);
}

#[tokio::test]
async fn commits_and_kernel_errors_write_no_rejection_row() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let p = fixture();
    let post = p.transformation("post").unwrap();

    // A commit records nothing here - it records in audit.
    let _ = common::propose_pg_with_test_actor(
        &pool,
        &common::pg_program(p.clone()),
        post,
        vec![subj("e1"), dec(1)],
    )
    .await
    .expect("commits");
    let _ = common::propose_pg_with_test_actor(
        &pool,
        &common::pg_program(p.clone()),
        post,
        vec![subj("e2"), dec(2)],
    )
    .await
    .expect("commits");

    // A kernel error is not a rejection: a `bind` with both columns free
    // matches two entries, which is an EvalError.
    use morpholog_core::ir_builder::{bind_one, claim, transformation, var};
    let sweep = transformation(
        "sweep",
        vec![],
        vec![bind_one(claim("Entry", vec![var("eid"), var("amt")]))],
    );
    // `sweep` must be in the programme, or the unknown name would error
    // before evaluation.
    let mut with_sweep = fixture();
    with_sweep.transformations.push(sweep.clone());
    common::propose_pg_with_test_actor(&pool, &common::pg_program(with_sweep), &sweep, vec![])
        .await
        .expect_err("two candidates must surface a kernel error");

    assert!(
        rejection_rows(&pool).await.is_empty(),
        "neither commits nor kernel errors write rejection rows"
    );
}

#[tokio::test]
async fn a_repeated_intent_writes_one_structured_row() {
    use morpholog_core::ir_builder::{emit, subj as lit_subj, transformation};

    let pool = test_pool().await;
    reset_db(&pool).await;

    let double_emit = transformation(
        "double_emit",
        vec![],
        vec![
            emit("Ping", vec![lit_subj("p")]),
            emit("Ping", vec![lit_subj("p")]),
        ],
    );
    let prog = {
        use morpholog_core::ir_builder::program;
        use morpholog_core::{ArgDecl, IntentDecl, PredicateArgKind};
        program("dup_emit")
            .intents(vec![IntentDecl {
                name: "Ping".into(),
                args: vec![ArgDecl {
                    name: "p".into(),
                    kind: PredicateArgKind::Subject,
                }],
            }])
            .transformations(vec![double_emit.clone()])
            .build()
    };
    let outcome =
        common::propose_pg_with_test_actor(&pool, &common::pg_program(prog), &double_emit, vec![])
            .await
            .expect("a refusal, not an error");
    assert!(matches!(outcome, PgProposalOutcome::Rejected { .. }));

    let rows = rejection_rows(&pool).await;
    let [(transformation, kind, rule, version, ..)] = &rows[..] else {
        panic!("one refusal, one row: {rows:?}");
    };
    assert_eq!(
        (
            transformation.as_str(),
            kind.as_str(),
            rule.as_str(),
            *version
        ),
        ("double_emit", "emit", "Ping(#p)", None)
    );
}

#[tokio::test]
async fn the_trace_and_rejection_state_paths_each_record_exactly_once() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let p = fixture();
    let post_approved = p.transformation("post_approved").unwrap();

    let traced = common::propose_pg_with_trace_using_test_actor(
        &pool,
        &common::pg_program(p.clone()),
        post_approved,
        vec![subj("t1"), dec(1)],
    )
    .await
    .expect("rejection is lawful");
    assert!(matches!(
        traced,
        PgTracedOutcome::Outcome {
            outcome: PgProposalOutcome::Rejected { .. },
            ..
        }
    ));
    assert_eq!(rejection_rows(&pool).await.len(), 1);

    // The explain-on-reject path records one row, not two.
    let transition = test_transition(post_approved, vec![subj("t2"), dec(2)]);
    let result = propose_against_pg_with_rejection_state(
        &pool,
        &common::pg_program(p.clone()),
        &common::attested(&transition),
    )
    .await
    .expect("rejection is lawful");
    assert!(matches!(result.outcome, PgProposalOutcome::Rejected { .. }));
    assert!(
        result.rejection_state.is_some(),
        "the rejecting state is handed back"
    );
    assert_eq!(rejection_rows(&pool).await.len(), 2);
}

#[tokio::test]
async fn sequential_rejections_each_record_in_replay_order() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let p = fixture();
    let post_approved = p.transformation("post_approved").unwrap();
    let repost = p.transformation("repost").unwrap();

    for (t, eid) in [(post_approved, "a"), (repost, "b"), (post_approved, "c")] {
        let outcome = common::propose_pg_with_test_actor(
            &pool,
            &common::pg_program(p.clone()),
            t,
            vec![subj(eid), dec(1)],
        )
        .await
        .expect("rejection is lawful");
        assert!(matches!(outcome, PgProposalOutcome::Rejected { .. }));
    }

    let rows = rejection_rows(&pool).await;
    let kinds: Vec<&str> = rows.iter().map(|r| r.1.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["require", "bind", "require"],
        "each batch-style sequential rejection records, in order"
    );
}

// The table itself enforces the kind/version agreement: a versioned
// gate or an unversioned invariant cannot be inserted even by hand.
#[tokio::test]
async fn the_table_refuses_kind_version_disagreement() {
    let pool = test_pool().await;
    reset_db(&pool).await;

    for (kind, version) in [("require", Some(2_i64)), ("invariant", None)] {
        let result = sqlx::query(
            "INSERT INTO morpholog.rejections (
                rejection_id, transformation_name, arguments, actor,
                kind, rule, invariant_version, reason
             ) VALUES ($1, $2, '[]'::jsonb, '{\"type\":\"subject\",\"value\":\"x\"}'::jsonb,
                       $3, 'r', $4, 'reason')",
        )
        .bind(uuid::Uuid::now_v7())
        .bind("hand_written")
        .bind(kind)
        .bind(version)
        .execute(&pool)
        .await;
        let err = result.expect_err("kind/version disagreement must be refused");
        assert!(
            err.to_string().contains("rejections_kind_version_agree"),
            "the CHECK constraint names itself: {err}"
        );
    }
}

/// The witness survives the process that saw it, so an operator can
/// review a refusal afterwards. The values come back through
/// `list_rejection_rows` decoded, not as raw JSON.
#[tokio::test]
async fn an_invariant_rejection_persists_the_values_the_rule_was_reading() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let p = fixture();
    let post = p.transformation("post").unwrap();

    let first = common::propose_pg_with_test_actor(
        &pool,
        &common::pg_program(p.clone()),
        post,
        vec![subj("e1"), dec(100)],
    )
    .await
    .expect("first post commits");
    assert!(
        matches!(first, PgProposalOutcome::Committed { .. }),
        "the setup must actually commit, or the refusal below proves nothing"
    );
    let outcome = common::propose_pg_with_test_actor(
        &pool,
        &common::pg_program(p.clone()),
        post,
        vec![subj("e1"), dec(999)],
    )
    .await
    .expect("rejection is a lawful outcome");
    let PgProposalOutcome::Rejected { witness, .. } = &outcome else {
        panic!("expected a refusal");
    };
    assert!(!witness.is_empty(), "the live envelope carries a witness");

    let rows = morpholog_postgres::list_rejection_rows(&pool, 100, None)
        .await
        .expect("reading the log back");
    assert_eq!(rows.len(), 1);
    let persisted = rows[0]
        .witness
        .as_ref()
        .expect("an invariant refusal with a live witness persists it");
    assert_eq!(
        persisted, witness,
        "the persisted witness is the one the refusal reported, not a re-derivation"
    );
}

/// A gate refusal persists the bindings its failing part was judged
/// under, as the proposal reported them, so the log says after the fact
/// what the refusal said at the time.
#[tokio::test]
async fn a_gate_rejection_persists_the_bindings_it_was_judged_under() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let p = fixture();
    let gated = p.transformation("post_approved").unwrap();

    // Nothing approved, so the gate refuses on its first claim: the
    // bindings are the parameters it started from.
    let outcome = common::propose_pg_with_test_actor(
        &pool,
        &common::pg_program(p.clone()),
        gated,
        vec![subj("e9"), dec(10)],
    )
    .await
    .expect("rejection is a lawful outcome");
    let PgProposalOutcome::Rejected { witness, .. } = outcome else {
        panic!("expected a refusal");
    };
    assert_eq!(
        witness.iter().map(|w| w.var.as_str()).collect::<Vec<_>>(),
        ["amount", "entry_id"],
        "{witness:?}"
    );

    let rows = morpholog_postgres::list_rejection_rows(&pool, 100, None)
        .await
        .expect("reading the log back");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].witness.as_deref(), Some(witness.as_slice()));
}

/// The comparison a refusal blames persists beside the witness and
/// reads back as the proposal reported it.
#[tokio::test]
async fn a_rejection_persists_the_comparison_it_blamed() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let p = parse_program(
        "program capped\n\
         predicate Cap(desk: Subject, cap: Decimal)\n\
         predicate Entry(entry: Subject, desk: Subject, risk: Decimal)\n\
         transformation set_cap(d, c):\n    admit Cap(d, c)\n\
         transformation record(e, d, r):\n\
         \x20   require within: Cap(d, cap) and r <= cap\n\
         \x20   admit Entry(e, d, r)\n",
    )
    .expect("parses");
    let pg = common::pg_program(p.clone());
    let act = |name: &str| pg.prepared().transformation(&name.into()).unwrap().clone();
    common::expect_committed(
        common::propose_pg_with_test_actor(&pool, &pg, &act("set_cap"), vec![subj("d"), dec(10)])
            .await
            .unwrap(),
    );
    let outcome = common::propose_pg_with_test_actor(
        &pool,
        &pg,
        &act("record"),
        vec![subj("e"), subj("d"), dec(25)],
    )
    .await
    .expect("rejection is a lawful outcome");
    let PgProposalOutcome::Rejected { compared, .. } = outcome else {
        panic!("expected a refusal");
    };
    let compared = compared.expect("the gate failed at its comparison");
    assert_eq!(compared.op, "<=");
    assert_eq!(compared.left, dec(25));
    assert_eq!(compared.right, dec(10));

    let rows = morpholog_postgres::list_rejection_rows(&pool, 10, None)
        .await
        .expect("reading the log back");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].compared.as_ref(), Some(&compared));
}

/// A refusal comparing a number no decimal holds stores it exactly and
/// reads it back as the proposal reported it: a quotient, and an
/// integer past the decimal range, a fraction over 1.
#[tokio::test]
async fn a_rejection_reads_back_a_number_no_decimal_holds() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let p = parse_program(
        "program exact\n\
         predicate Entry(entry: Subject, amount: Decimal)\n\
         transformation record(e, amount: Decimal, by: Decimal):\n\
         \x20   let scaled = amount / by\n\
         \x20   require small: scaled < 1\n\
         \x20   admit Entry(e, amount)\n",
    )
    .expect("parses");
    let pg = common::pg_program(p.clone());
    let record = pg
        .prepared()
        .transformation(&"record".into())
        .unwrap()
        .clone();
    let max = "79228162514264337593543950335";
    for (amount, by, numerator, denominator) in [
        (max, "0.5", "158456325028528675187087900670", "1"),
        ("20", "3", "20", "3"),
    ] {
        reset_db(&pool).await;
        let outcome = common::propose_pg_with_test_actor(
            &pool,
            &pg,
            &record,
            vec![
                subj("e"),
                morpholog_test_support::dec_str(amount),
                morpholog_test_support::dec_str(by),
            ],
        )
        .await
        .expect("rejection is a lawful outcome");
        let PgProposalOutcome::Rejected {
            compared, witness, ..
        } = outcome
        else {
            panic!("expected a refusal");
        };
        let compared = compared.expect("the gate failed at its comparison");
        let reported = serde_json::to_value(&compared.left).unwrap();
        assert_eq!(reported["type"], "fraction", "{reported}");
        assert_eq!(reported["value"]["numerator"], numerator);
        assert_eq!(reported["value"]["denominator"], denominator);

        let rows = morpholog_postgres::list_rejection_rows(&pool, 10, None)
            .await
            .expect("reading the log back");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].compared.as_ref(), Some(&compared));
        assert_eq!(rows[0].witness.as_ref(), Some(&witness));
    }
}

/// A refused `or` of comparisons persists each branch's two values, in
/// branch order, and reads back as the proposal reported them; the
/// single blame stays absent. `--mentions` finds the refusal by a value
/// named in a branch only.
#[tokio::test]
async fn a_rejection_persists_each_branch_of_a_failed_or() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let p = parse_program(
        "program shrink\n\
         predicate Limit(book: Subject, cap: Decimal)\n\
         predicate Desk(book: Subject, head: Subject)\n\
         predicate Traded(book: Subject, after: Decimal)\n\
         transformation set_limit(b, c):\n    admit Limit(b, c)\n\
         transformation trade(b, before: Decimal, after: Decimal):\n\
         \x20   require shrinks: (forall cap in Limit(book: b, cap: cap): before <= cap or after < before)\n\
         \x20   admit Traded(b, after)\n\
         transformation hand_over(b, head):\n\
         \x20   require kept: actor = head or actor = #deputy\n\
         \x20   admit Desk(b, head)\n",
    )
    .expect("parses");
    let pg = common::pg_program(p.clone());
    let act = |name: &str| pg.prepared().transformation(&name.into()).unwrap().clone();
    common::expect_committed(
        common::propose_pg_with_test_actor(&pool, &pg, &act("set_limit"), vec![subj("b"), dec(10)])
            .await
            .unwrap(),
    );
    let outcome = common::propose_pg_with_test_actor(
        &pool,
        &pg,
        &act("trade"),
        vec![subj("b"), dec(20), dec(30)],
    )
    .await
    .expect("rejection is a lawful outcome");
    let PgProposalOutcome::Rejected {
        compared,
        compared_branches,
        ..
    } = outcome
    else {
        panic!("expected a refusal");
    };
    assert_eq!(compared, None);
    let figures: Vec<_> = compared_branches
        .iter()
        .map(|c| (c.op.as_str(), c.left.clone(), c.right.clone()))
        .collect();
    assert_eq!(
        figures,
        vec![("<=", dec(20), dec(10)), ("<", dec(30), dec(20))]
    );
    let rows = morpholog_postgres::list_rejection_rows(&pool, 10, None)
        .await
        .expect("reading the log back");
    assert_eq!(rows[0].compared, None);
    assert_eq!(rows[0].compared_branches.as_ref(), Some(&compared_branches));

    // `deputy` is in a branch only: not an argument, nor bound, nor the
    // actor.
    let outcome = common::propose_pg_with_test_actor(
        &pool,
        &pg,
        &act("hand_over"),
        vec![subj("b"), subj("alice")],
    )
    .await
    .expect("rejection is a lawful outcome");
    assert!(matches!(outcome, PgProposalOutcome::Rejected { .. }));
    let found = morpholog_postgres::list_rejection_rows(&pool, 10, Some("deputy"))
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].transformation_name.as_str(), "hand_over");
    assert!(found[0].compared.is_none() && found[0].compared_branches.is_some());
    let deputy = morpholog_core::EvalValue::Subject("deputy".into());
    assert!(
        found[0].witness.iter().flatten().all(|w| w.value != deputy),
        "deputy is in the branches only: {:?}",
        found[0].witness
    );
}

// The column holds a non-empty list of objects or nothing: a hand-written
// `[]` would say "an `or` with no branches", which no refusal is.
#[tokio::test]
async fn the_table_refuses_an_empty_or_malformed_branch_list() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let insert = |branches: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO morpholog.rejections (
                    rejection_id, transformation_name, arguments, actor,
                    kind, rule, reason, compared_branches
                 ) VALUES ($1, 'hand_written', '[]'::jsonb,
                           '{\"type\":\"subject\",\"value\":\"x\"}'::jsonb,
                           'require', 'r', 'reason', $2::jsonb)",
            )
            .bind(uuid::Uuid::now_v7())
            .bind(branches)
            .execute(&pool)
            .await
        }
    };
    for bad in ["[]", "[1]", "{}", "[{\"op\":\"<\"}, 2]"] {
        let err = insert(bad).await.expect_err(bad);
        assert!(
            err.to_string()
                .contains("rejections_compared_branches_check"),
            "{bad}: {err}"
        );
    }
    insert("[{\"op\":\"<\",\"left\":{\"type\":\"decimal\",\"value\":\"1\"},\"right\":{\"type\":\"decimal\",\"value\":\"0\"}}]")
        .await
        .expect("a list of comparisons is accepted");

    // One comparison blamed, or every branch, never both.
    let err = sqlx::query(
        "INSERT INTO morpholog.rejections (
            rejection_id, transformation_name, arguments, actor,
            kind, rule, reason, compared, compared_branches
         ) VALUES ($1, 'hand_written', '[]'::jsonb,
                   '{\"type\":\"subject\",\"value\":\"x\"}'::jsonb,
                   'require', 'r', 'reason', '{}'::jsonb, '[{}]'::jsonb)",
    )
    .bind(uuid::Uuid::now_v7())
    .execute(&pool)
    .await
    .expect_err("both together are refused");
    assert!(err.to_string().contains("rejections_one_blame"), "{err}");
}
