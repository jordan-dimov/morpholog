//! A programme that would miss or misread the stored claims commits
//! nothing, by any route, and the database holds to it whatever the
//! process that asks does.
//!
//! The attacker modelled is none for most of these: an honest deployment
//! of the wrong file, by a process of this release or an older one. The
//! privilege test models a login that holds the writer's role and wants
//! its own programme accepted.
//! `DATABASE_URL`-gated.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Deployment, pg_program, reset_db, run_sql, test_actor, test_pool};
use jiff::Timestamp;
use morpholog_core::{EvalValue, Transition};
use morpholog_postgres::testing::AlwaysNonRetryable;
use morpholog_postgres::{
    Baseline, CompensationSpec, MisfitKind, PgError, PgPool, PgProgram, PgProposalOutcome,
    ProcessOutcome, Proposal, establish_baseline, explain_acts_against_pg, load_explanation_state,
    process_one_outbox_row, program_misfits, propose_against_pg, propose_against_pg_timed,
    propose_against_pg_with_rejection_state, propose_against_pg_with_trace, propose_all_against_pg,
    provision_least_privilege,
};
use morpholog_test_support::{qty, subj};

/// Parts of the programme below, each with its new spelling.
type Edits<'a> = &'a [(&'a str, &'a str)];

/// Orders refused to blocked clients, with parts of it spelled anew.
fn clients(changes: Edits) -> PgProgram {
    let mut source = "program clients
predicate Blocked(client: Subject)
predicate Approval(request: Subject, approved_by: Subject, requested_by: Subject)
predicate Price(item: Subject, amount: Decimal[USD])
predicate Order(order: Subject, client: Subject)
predicate Busy(client: Subject, orders: Decimal)
intent OrderPlaced(order: Subject)
derived Busy(client):
    over Order(_, client)
    value orders = sum(1 | Order(_, client))
transformation block(client):
    admit Blocked(client)
transformation approve(request, by):
    admit Approval(request, actor, by)
transformation set_price(item, amount: Decimal[USD]):
    admit Price(item, amount)
transformation place(order, client):
    require not_blocked: not Blocked(client)
    admit Order(order, client)
    emit OrderPlaced(order)
"
    .to_string();
    for (from, to) in changes {
        assert!(source.contains(from), "nothing to change at {from:?}");
        source = source.replace(from, to);
    }
    pg_program(morpholog_surface::parse_program(&source).unwrap())
}

/// `Blocked` with a reason: the gate on it matches none of the claims the
/// old rules admitted.
fn with_a_reason() -> PgProgram {
    clients(&[
        (
            "Blocked(client: Subject)",
            "Blocked(client: Subject, reason: Subject)",
        ),
        ("admit Blocked(client)", "admit Blocked(client, #unpaid)"),
        ("not Blocked(client)", "not Blocked(client, _)"),
    ])
}

fn act(name: &str, args: Vec<EvalValue>) -> Proposal {
    Proposal::gateway(&Transition {
        transformation_name: name.into(),
        args,
        actor: test_actor(),
        decided_at: None,
    })
}

fn place(order: &str, client: &str) -> Proposal {
    act("place", vec![subj(order), subj(client)])
}

async fn commit(pool: &PgPool, program: &PgProgram, proposal: &Proposal) {
    let outcome = propose_against_pg(pool, program, proposal).await.unwrap();
    assert!(
        matches!(outcome, PgProposalOutcome::Committed { .. }),
        "{outcome:?}"
    );
}

/// One claim of each predicate, admitted by the rules as they are.
async fn in_use(pool: &PgPool) -> PgProgram {
    reset_db(pool).await;
    let program = clients(&[]);
    for proposal in [
        act("block", vec![subj("acme")]),
        act("approve", vec![subj("r1"), subj("ana")]),
        act("set_price", vec![subj("i1"), qty("5", "USD")]),
        place("o1", "other"),
    ] {
        commit(pool, &program, &proposal).await;
    }
    program
}

/// How many rows every table a commit or a check writes holds.
async fn written(pool: &PgPool) -> Vec<i64> {
    let mut counts = Vec::new();
    for table in [
        "claims",
        "audit",
        "outbox",
        "rejections",
        "program_fit",
        "claim_shape",
    ] {
        counts.push(
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM morpholog.{table}"
            )))
            .fetch_one(pool)
            .await
            .unwrap(),
        );
    }
    counts
}

fn kinds(refused: &PgError) -> Vec<MisfitKind> {
    match refused {
        PgError::ProgramDoesNotFit { misfits, .. } => misfits.iter().map(|m| m.kind).collect(),
        other => panic!("expected a misfit: {other:?}"),
    }
}

/// The blocked client orders under rules that cannot see the block, by
/// every route there is. Each is refused before it decides.
#[tokio::test]
async fn every_route_refuses_a_programme_that_does_not_fit() {
    let pool = test_pool().await;
    let before = in_use(&pool).await;
    let reshaped = with_a_reason();
    let order = place("o2", "acme");
    let held = written(&pool).await;

    let refused: Vec<(&str, PgError)> = vec![
        (
            "propose",
            propose_against_pg(&pool, &reshaped, &order)
                .await
                .unwrap_err(),
        ),
        (
            "timed",
            propose_against_pg_timed(&pool, &reshaped, &order)
                .await
                .err()
                .unwrap(),
        ),
        (
            "trace",
            propose_against_pg_with_trace(&pool, &reshaped, &order)
                .await
                .unwrap_err(),
        ),
        (
            "rejection state",
            propose_against_pg_with_rejection_state(&pool, &reshaped, &order)
                .await
                .err()
                .unwrap(),
        ),
        (
            "a batch",
            propose_all_against_pg(&pool, &reshaped, &[order.clone(), place("o3", "acme")])
                .await
                .unwrap_err(),
        ),
        (
            "an explanation",
            load_explanation_state(&pool, reshaped.prepared(), &"place".into())
                .await
                .err()
                .unwrap(),
        ),
        (
            "an explanation of a batch",
            explain_acts_against_pg(&pool, &reshaped, std::slice::from_ref(&order))
                .await
                .err()
                .unwrap(),
        ),
    ];
    // The intent of the order already placed fails for good, and the
    // worker's rules compensate it.
    let compensation = CompensationSpec::new(
        reshaped.prepared().clone(),
        "place".into(),
        Box::new(|_| vec![subj("o4"), subj("acme")]),
    )
    .unwrap();
    let compensated = process_one_outbox_row(
        &pool,
        "worker",
        "OrderPlaced",
        Duration::from_secs(30),
        &AlwaysNonRetryable::new("closed"),
        Some(&compensation),
        Timestamp::now(),
    )
    .await
    .unwrap();
    // Not left in progress, which would say that it may have committed.
    assert!(
        matches!(&compensated, ProcessOutcome::CompensationFailed { reason, .. }
            if reason.contains("predicate `Blocked` declares 2 fields")),
        "{compensated:?}"
    );
    for (route, refusal) in &refused {
        assert_eq!(kinds(refusal), [MisfitKind::FieldCount], "{route}");
    }
    assert_eq!(written(&pool).await, held, "nothing was written");
    // Under the rules that fit, the block is seen.
    let outcome = propose_against_pg(&pool, &before, &order).await.unwrap();
    assert!(
        matches!(&outcome, PgProposalOutcome::Rejected { rule, .. }
            if rule.as_deref() == Some("not_blocked")),
        "{outcome:?}"
    );
}

/// A process of any release commits by writing an audit row, so the row
/// is where the database refuses.
#[tokio::test]
async fn an_audit_row_of_rules_nobody_checked_is_refused() {
    let pool = test_pool().await;
    in_use(&pool).await;
    let held = written(&pool).await;
    let write = async |hash: String| {
        let mut tx = pool.begin().await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             VALUES ('Order', '[{\"type\":\"subject\",\"value\":\"o9\"},
                                {\"type\":\"subject\",\"value\":\"acme\"}]',
                     '00000000-0000-0000-0000-000000000000')",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO morpholog.audit (
                transition_id, transformation_name, arguments, actor, invariant_epoch,
                invariants_checked, asserted_claims, retracted_claims, emitted_intents,
                attestation, parameters, model_hash, semantics_version, drawn_subjects,
                operations)
             VALUES (gen_random_uuid(), 'place', '[]', '{\"type\":\"subject\",\"value\":\"w\"}',
                1, '[]', '[]', '[]', '[]', '{\"mode\":\"gateway\",\"authenticated_by\":\"w\"}',
                '[]', $1, 1, '[]', '[]')",
        )
        .bind(hash)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    };
    let refused = write(with_a_reason().prepared().model_hash().to_string())
        .await
        .unwrap_err();
    let refused = refused.as_database_error().unwrap();
    assert_eq!(refused.code().as_deref(), Some("55000"));
    assert!(
        refused
            .message()
            .contains("has not been checked against the claims"),
        "{refused}"
    );
    assert_eq!(written(&pool).await, held, "its claim went with it");
    // The same row under the rules in force is taken.
    write(clients(&[]).prepared().model_hash().to_string())
        .await
        .unwrap();
}

/// Each change to the rules against one claim of every predicate: the
/// ones that still read the claims as written, and the ones that do not.
#[tokio::test]
async fn only_a_change_of_what_is_stored_is_refused() {
    let pool = test_pool().await;
    let fits: &[(&str, Edits)] = &[
        (
            "a field renamed",
            &[("Order(order: Subject,", "Order(number: Subject,")],
        ),
        (
            "a new predicate",
            &[(
                "derived Busy",
                "predicate Note(client: Subject)\nderived Busy",
            )],
        ),
        (
            "another rule",
            &[("not_blocked:", "client_is_not_blocked:")],
        ),
        (
            "a derived claim of another shape",
            &[
                (
                    "Busy(client: Subject, orders: Decimal)",
                    "Busy(client: Subject, first: Decimal, orders: Decimal)",
                ),
                ("value orders =", "value first = 1\n    value orders ="),
            ],
        ),
        (
            "a field that takes any kind",
            &[(
                "Price(item: Subject, amount: Decimal[USD])",
                "Price(item: Subject, amount: Any)",
            )],
        ),
    ];
    for (change, edits) in fits {
        in_use(&pool).await;
        let outcome = propose_against_pg(&pool, &clients(edits), &place("o2", "other")).await;
        assert!(
            matches!(outcome, Ok(PgProposalOutcome::Committed { .. })),
            "{change}: {outcome:?}"
        );
    }

    let misfits: &[(&str, Edits, MisfitKind)] = &[
        (
            "a field added",
            &[
                (
                    "Blocked(client: Subject)",
                    "Blocked(client: Subject, reason: Subject)",
                ),
                ("admit Blocked(client)", "admit Blocked(client, #unpaid)"),
                ("not Blocked(client)", "not Blocked(client, _)"),
            ],
            MisfitKind::FieldCount,
        ),
        (
            "a field removed",
            &[
                (
                    "Approval(request: Subject, approved_by: Subject, requested_by: Subject)",
                    "Approval(request: Subject, approved_by: Subject)",
                ),
                (
                    "admit Approval(request, actor, by)",
                    "admit Approval(request, by)",
                ),
            ],
            MisfitKind::FieldCount,
        ),
        (
            "another kind",
            &[
                (
                    "amount: Decimal[USD])\npredicate",
                    "amount: Decimal)\npredicate",
                ),
                ("amount: Decimal[USD]):", "amount: Decimal):"),
            ],
            MisfitKind::FieldKind,
        ),
        (
            "another unit",
            &[("Decimal[USD]", "Decimal[EUR]")],
            MisfitKind::FieldKind,
        ),
        (
            "two fields of one kind exchanged",
            &[
                (
                    "approved_by: Subject, requested_by: Subject",
                    "requested_by: Subject, approved_by: Subject",
                ),
                (
                    "admit Approval(request, actor, by)",
                    "admit Approval(request, by, actor)",
                ),
            ],
            MisfitKind::FieldMoved,
        ),
    ];
    for (change, edits, kind) in misfits {
        in_use(&pool).await;
        let program = clients(edits);
        let refused = propose_against_pg(&pool, &program, &place("o2", "other"))
            .await
            .unwrap_err();
        assert!(
            kinds(&refused).iter().all(|k| k == kind),
            "{change}: {refused}"
        );
        // Asking without proposing gives the same answer.
        let asked = program_misfits(&pool, program.prepared()).await.unwrap();
        assert!(
            matches!(&refused, PgError::ProgramDoesNotFit { misfits, .. } if *misfits == asked),
            "{change}: {refused:?} against {asked:?}"
        );
    }
}

/// Two programmes over one database, sharing a predicate, both run.
#[tokio::test]
async fn programmes_that_agree_on_what_they_share_run_side_by_side() {
    let pool = test_pool().await;
    let clients = in_use(&pool).await;
    let shipping = pg_program(
        morpholog_surface::parse_program(
            "program shipping
predicate Order(order: Subject, customer: Subject)
predicate Shipped(order: Subject)
transformation ship(order):
    require ordered: Order(order, _)
    admit Shipped(order)
",
        )
        .unwrap(),
    );
    commit(&pool, &shipping, &act("ship", vec![subj("o1")])).await;
    commit(&pool, &clients, &place("o2", "other")).await;
    commit(&pool, &shipping, &act("ship", vec![subj("o2")])).await;
}

/// A predicate with no claims may be given other fields. From then on the
/// rules that knew the old ones are retired, and come back only by an
/// operator's act, checked against the claims there are by then.
#[tokio::test]
async fn giving_an_empty_predicate_other_fields_retires_the_rules_that_knew_it() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let before = clients(&[]);
    commit(&pool, &before, &place("o1", "acme")).await;
    let reshaped = with_a_reason();
    commit(&pool, &reshaped, &place("o2", "acme")).await;

    // Retired although no claim of the new shape exists yet.
    let refused = propose_against_pg(&pool, &before, &place("o3", "acme"))
        .await
        .unwrap_err();
    assert_eq!(kinds(&refused), [MisfitKind::Retired]);
    establish_baseline(&pool, before.prepared(), Baseline::Recorded)
        .await
        .unwrap();
    commit(&pool, &before, &place("o3", "acme")).await;
    let refused = propose_against_pg(&pool, &reshaped, &place("o4", "acme"))
        .await
        .unwrap_err();
    assert_eq!(
        kinds(&refused),
        [MisfitKind::Retired],
        "the other way round"
    );

    // With a claim in the way, not even an operator brings them back.
    establish_baseline(&pool, reshaped.prepared(), Baseline::Recorded)
        .await
        .unwrap();
    commit(&pool, &reshaped, &act("block", vec![subj("acme")])).await;
    for baseline in [Baseline::Recorded, Baseline::Declared("the file we run")] {
        let refused = establish_baseline(&pool, before.prepared(), baseline)
            .await
            .unwrap_err();
        assert_eq!(kinds(&refused), [MisfitKind::FieldCount], "{baseline:?}");
    }
}

/// Claims that nobody named: an operator names them, with rules that
/// committed here, or with a reason when the record cannot say.
#[tokio::test]
async fn an_operator_names_the_fields_of_claims_nobody_named() {
    let pool = test_pool().await;
    let program = in_use(&pool).await;
    run_sql(
        &pool,
        "TRUNCATE morpholog.program_fit, morpholog.claim_shape",
    )
    .await;

    let refused = propose_against_pg(&pool, &program, &place("o2", "other"))
        .await
        .unwrap_err();
    assert_eq!(kinds(&refused), [MisfitKind::FieldsUnknown; 4]);
    let renamed = clients(&[("Order(order: Subject,", "Order(number: Subject,")]);
    let refused = establish_baseline(&pool, renamed.prepared(), Baseline::Recorded)
        .await
        .unwrap_err();
    assert_eq!(kinds(&refused), [MisfitKind::NeverCommitted]);

    // Every claim was admitted by the rules named, so nothing is in doubt.
    let unproven = establish_baseline(&pool, program.prepared(), Baseline::Recorded)
        .await
        .unwrap();
    assert!(unproven.is_empty(), "{unproven:?}");
    commit(&pool, &renamed, &place("o2", "other")).await;

    // Declared: who, why, and whose claims it speaks for are recorded.
    run_sql(
        &pool,
        "TRUNCATE morpholog.program_fit, morpholog.claim_shape",
    )
    .await;
    let edited = clients(&[("not_blocked:", "client_is_not_blocked:")]);
    let unproven = establish_baseline(&pool, edited.prepared(), Baseline::Declared("files lost"))
        .await
        .unwrap();
    let by = |p: &PgProgram| Some(p.prepared().model_hash().to_string());
    let mut both = vec![by(&program), by(&renamed)];
    both.sort();
    assert_eq!(unproven["Order"], both);
    assert_eq!(unproven["Blocked"], [by(&program)]);
    let (basis, reason, login, known): (String, String, String, bool) = sqlx::query_as(
        "SELECT basis, reason, fitted_by, unproven IS NOT NULL FROM morpholog.program_fit
          WHERE model_hash = $1",
    )
    .bind(edited.prepared().model_hash())
    .fetch_one(&pool)
    .await
    .unwrap();
    let (session,): (String,) = sqlx::query_as("SELECT session_user::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        (basis.as_str(), reason.as_str(), login, known),
        ("declared", "files lost", session, true)
    );
    commit(&pool, &edited, &place("o3", "other")).await;
}

/// A declared baseline speaks for claims no row of the log names, and for
/// rows from before programmes were recorded: both count as unknown.
#[tokio::test]
async fn a_claim_without_a_recorded_programme_is_named_as_unknown() {
    let pool = test_pool().await;
    let program = in_use(&pool).await;
    run_sql(
        &pool,
        "TRUNCATE morpholog.program_fit, morpholog.claim_shape;
         INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         VALUES ('Blocked', '[{\"type\":\"subject\",\"value\":\"old\"}]',
                 '00000000-0000-0000-0000-000000000000')",
    )
    .await;
    let unproven = establish_baseline(&pool, program.prepared(), Baseline::Recorded)
        .await
        .unwrap();
    assert_eq!(unproven.keys().collect::<Vec<_>>(), ["Blocked"]);
    assert_eq!(unproven["Blocked"], [None]);
}

/// Many sessions start on new rules at once: each commits, after a
/// retryable abort at worst.
#[tokio::test]
async fn the_first_proposals_of_new_rules_do_not_get_in_each_others_way() {
    let pool = test_pool().await;
    let before = in_use(&pool).await;
    let edited = Arc::new(clients(&[("not_blocked:", "client_is_not_blocked:")]));
    let mut first = tokio::task::JoinSet::new();
    for n in 0..8 {
        let (pool, program) = (pool.clone(), Arc::clone(&edited));
        first.spawn(async move {
            let order = place(&format!("n{n}"), "other");
            for _ in 0..50 {
                match propose_against_pg(&pool, &program, &order).await {
                    Err(PgError::SerializationFailure) => {}
                    outcome => return outcome,
                }
            }
            panic!("50 aborts in a row");
        });
    }
    while let Some(outcome) = first.join_next().await {
        let outcome = outcome.unwrap();
        assert!(
            matches!(outcome, Ok(PgProposalOutcome::Committed { .. })),
            "{outcome:?}"
        );
    }
    commit(&pool, &before, &place("after", "other")).await;
}

/// A login with the writer's role runs rules and cannot have other rules
/// accepted: it can neither write the record, nor reach the function that
/// names claims' fields, nor take the trigger away.
#[tokio::test]
async fn a_writer_cannot_accept_its_own_rules() {
    let d = Deployment::new(&format!("morpholog_ci_fit_{}", std::process::id())).await;
    provision_least_privilege(&d.pool, &d.roles).await.unwrap();
    let writer = d.acting_as(d.roles.writer()).await;
    let reader = d.acting_as(d.roles.reader()).await;
    let program = clients(&[]);
    commit(&writer, &program, &act("block", vec![subj("acme")])).await;

    let reshaped = with_a_reason();
    let refused = propose_against_pg(&writer, &reshaped, &place("o1", "acme"))
        .await
        .unwrap_err();
    assert_eq!(kinds(&refused), [MisfitKind::FieldCount]);
    for pool in [&writer, &reader] {
        let asked = program_misfits(pool, reshaped.prepared()).await.unwrap();
        assert_eq!(asked.len(), 1, "both may ask");
    }
    let hash = reshaped.prepared().model_hash();
    let attempts = [
        (
            "record itself",
            format!(
                "INSERT INTO morpholog.program_fit (model_hash, declares, basis)
                 VALUES ('{hash}', '{{}}', 'checked')"
            ),
        ),
        (
            "bring itself back",
            "UPDATE morpholog.program_fit SET retired_by = NULL, retired_at = NULL".to_string(),
        ),
        (
            "forget the rest",
            "DELETE FROM morpholog.program_fit".to_string(),
        ),
        (
            "rename the fields",
            "UPDATE morpholog.claim_shape SET fields = '[]'".to_string(),
        ),
        (
            "forget the fields",
            "DELETE FROM morpholog.claim_shape".to_string(),
        ),
        (
            "name them as an operator",
            format!("SELECT morpholog.settle_program_fit('{hash}', '{{}}', true, true, 'mine')"),
        ),
        (
            "take the trigger off",
            "ALTER TABLE morpholog.audit DISABLE TRIGGER audit_program_fits".to_string(),
        ),
        (
            "drop the trigger",
            "DROP TRIGGER audit_program_fits ON morpholog.audit".to_string(),
        ),
        (
            "go round the triggers",
            "SET session_replication_role = replica".to_string(),
        ),
        (
            "replace the function",
            "CREATE OR REPLACE FUNCTION morpholog.audit_program_fits() RETURNS trigger
             LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$"
                .to_string(),
        ),
    ];
    let mut allowed = Vec::new();
    for (what, sql) in attempts {
        let attempt = sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&writer)
            .await;
        // 42501 is insufficient_privilege; an owner's act says the same.
        let code = attempt.err().and_then(|e| {
            e.as_database_error()
                .and_then(|e| e.code().map(|c| c.to_string()))
        });
        if code.as_deref() != Some("42501") {
            allowed.push((what, code));
        }
    }
    let by_reader = sqlx::query("SELECT morpholog.fit_program($1, '{}')")
        .bind(hash)
        .execute(&reader)
        .await;
    writer.close().await;
    reader.close().await;
    d.finish().await;
    assert!(allowed.is_empty(), "not refused: {allowed:?}");
    assert!(by_reader.is_err(), "a reader records nothing");
}
