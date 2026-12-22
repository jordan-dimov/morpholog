//! A programme that would miss or misread the stored claims commits
//! nothing, by any route a Morpholog process takes.
//!
//! The attacker modelled is none for most of these: an honest deployment
//! of the wrong file, by a process of this release or an older one. Two
//! model a login that holds the writer's role and sends SQL of its own:
//! one says what that role cannot reach, the other what it can still do.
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
    CompensationSpec, MisfitKind, PgError, PgPool, PgProgram, PgProposalOutcome, ProcessOutcome,
    Proposal, declare_fields, explain_acts_against_pg, load_explanation_state,
    process_one_outbox_row, program_misfits, propose_against_pg, propose_against_pg_timed,
    propose_against_pg_with_rejection_state, propose_against_pg_with_trace, propose_all_against_pg,
    provision_least_privilege,
};
use morpholog_test_support::{dec, qty, subj};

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
        "claim_fields",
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
            MisfitKind::FieldName,
        ),
        (
            "the same exchange under names never used here",
            &[
                (
                    "approved_by: Subject, requested_by: Subject",
                    "requester: Subject, approver: Subject",
                ),
                (
                    "admit Approval(request, actor, by)",
                    "admit Approval(request, by, actor)",
                ),
            ],
            MisfitKind::FieldName,
        ),
        (
            "a field renamed",
            &[("Order(order: Subject,", "Order(number: Subject,")],
            MisfitKind::FieldName,
        ),
        (
            "a field that takes any kind",
            &[(
                "Price(item: Subject, amount: Decimal[USD])",
                "Price(item: Subject, amount: Any)",
            )],
            MisfitKind::FieldKind,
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
predicate Order(order: Subject, client: Subject)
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

/// A proposal finds out whether its rules fit and changes nothing that is
/// known, though no claim is in the way. Only the owner does that, and the
/// rules that knew the old fields then no longer fit.
#[tokio::test]
async fn only_the_owner_gives_a_predicate_other_fields() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let before = clients(&[]);
    commit(&pool, &before, &place("o1", "acme")).await;
    let held = written(&pool).await;
    let reshaped = with_a_reason();
    let refuses = async |program: &PgProgram| {
        let refused = propose_against_pg(&pool, program, &place("o2", "acme")).await;
        assert_eq!(kinds(&refused.unwrap_err()), [MisfitKind::FieldCount]);
    };
    refuses(&reshaped).await;
    assert_eq!(written(&pool).await, held);
    commit(&pool, &before, &place("o2", "acme")).await;

    declare(&pool, &[&reshaped], None).await.unwrap();
    refuses(&before).await;
    commit(&pool, &reshaped, &act("block", vec![subj("acme")])).await;

    // With a claim in the way, not even the owner goes back.
    for reason in [None, Some("the file we run")] {
        let refused = declare(&pool, &[&before], reason).await.unwrap_err();
        assert_eq!(kinds(&refused), [MisfitKind::FieldCount], "{reason:?}");
    }
    commit(&pool, &reshaped, &place("o3", "other")).await;
}

/// The check is part of the proposal, after the actor: one refused for its
/// actor, by a rule or by an error leaves neither its programme nor its
/// declarations behind.
#[tokio::test]
async fn a_proposal_that_is_refused_leaves_nothing_of_its_check() {
    let pool = test_pool().await;
    let before = in_use(&pool).await;
    run_sql(
        &pool,
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         VALUES ('ActorAssertionRestricted', '[{\"type\":\"subject\",\"value\":\"boss\"}]',
                 '00000000-0000-0000-0000-000000000000')",
    )
    .await;
    let noting = clients(&[(
        "derived Busy",
        "predicate Note(client: Subject, text: Subject)
transformation note(client):
    admit Note(client, #seen)
transformation divide(client, by: Decimal):
    require more_than_one: 1 / by > 1
    admit Note(client, #divided)
derived Busy",
    )]);
    let mut held = written(&pool).await;
    let as_the_boss = Proposal::gateway(&Transition {
        transformation_name: "note".into(),
        args: vec![subj("acme")],
        actor: "boss".into(),
        decided_at: None,
    });
    let unauthorised = propose_against_pg(&pool, &noting, &as_the_boss).await;
    assert!(
        matches!(
            unauthorised,
            Err(PgError::ActorAssertionUnauthorised { .. })
        ),
        "{unauthorised:?}"
    );
    let rejected = propose_against_pg(&pool, &noting, &place("o2", "acme")).await;
    assert!(
        matches!(rejected, Ok(PgProposalOutcome::Rejected { .. })),
        "{rejected:?}"
    );
    let raised =
        propose_against_pg(&pool, &noting, &act("divide", vec![subj("acme"), dec(0)])).await;
    assert!(matches!(raised, Err(PgError::Kernel(_))), "{raised:?}");
    held[3] += 1; // the rejection, in its log
    assert_eq!(written(&pool).await, held, "nothing else was recorded");

    // So `Note` is still free, for the first programme that commits.
    let other = clients(&[(
        "derived Busy",
        "predicate Note(client: Subject)
transformation note(client):
    admit Note(client)
derived Busy",
    )]);
    commit(&pool, &other, &act("note", vec![subj("acme")])).await;
    commit(&pool, &before, &place("o3", "other")).await;
}

/// As after an upgrade: claims, and no word on what their fields are.
async fn forget_the_fields(pool: &PgPool) {
    run_sql(
        pool,
        "TRUNCATE morpholog.program_fit, morpholog.claim_fields",
    )
    .await;
}

async fn declare(
    pool: &PgPool,
    programs: &[&PgProgram],
    reason: Option<&str>,
) -> Result<Vec<Option<String>>, PgError> {
    let programs: Vec<_> = programs.iter().map(|p| p.prepared().clone()).collect();
    declare_fields(pool, &programs, reason).await
}

/// Each claim's own record says which programme admitted it. Where that is
/// the programme that asks, nothing is in doubt and it just commits. Any
/// other asks in vain, whoever committed last.
#[tokio::test]
async fn claims_nobody_named_are_read_only_by_the_rules_that_admitted_them() {
    let pool = test_pool().await;
    let program = in_use(&pool).await;
    let edited = clients(&[("not_blocked:", "client_is_not_blocked:")]);
    forget_the_fields(&pool).await;
    let refused = propose_against_pg(&pool, &edited, &place("o2", "other")).await;
    assert_eq!(
        kinds(&refused.unwrap_err()),
        [MisfitKind::FieldsUnknown],
        "other rules, the same declarations, said once for all four"
    );
    commit(&pool, &program, &place("o2", "other")).await;

    // Now both have admitted orders, the edited rules last of all.
    commit(&pool, &edited, &place("o3", "other")).await;
    forget_the_fields(&pool).await;
    for asking in [&program, &edited] {
        let refused = propose_against_pg(&pool, asking, &place("o4", "other")).await;
        let message = refused.unwrap_err().to_string();
        assert!(message.contains("`Order` claims"), "{message}");
        assert!(!message.contains("--declare"), "files settle it: {message}");
    }
    // Both files together account for every claim.
    for alone in [&program, &edited] {
        let refused = declare(&pool, &[alone], None).await.unwrap_err();
        assert!(
            kinds(&refused).contains(&MisfitKind::FieldsUnknown),
            "{refused}"
        );
    }
    let unproven = declare(&pool, &[&program, &edited], None).await.unwrap();
    assert!(unproven.is_empty(), "{unproven:?}");
    let (reasons,): (i64,) =
        sqlx::query_as("SELECT count(reason) + count(unproven) FROM morpholog.claim_fields")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reasons, 0, "proven, so nobody's word was taken");
    commit(&pool, &program, &place("o4", "other")).await;
    commit(&pool, &edited, &place("o5", "other")).await;
}

/// A row of `claim_fields`: the first field's name, the reason, whose claims
/// are unproven, whether it is current and whether this login set it.
type Declared = (
    String,
    Option<String>,
    Option<serde_json::Value>,
    bool,
    bool,
);

/// Where the record cannot prove it the owner may say so. Who, why, when
/// and for whose claims is kept, through a later change too.
#[tokio::test]
async fn what_is_taken_on_the_owners_word_stays_on_record() {
    let pool = test_pool().await;
    let program = in_use(&pool).await;
    run_sql(
        &pool,
        "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
         VALUES ('Blocked', '[{\"type\":\"subject\",\"value\":\"old\"}]',
                 '00000000-0000-0000-0000-000000000000')",
    )
    .await;
    forget_the_fields(&pool).await;
    // `Blocked` holds a claim no row of the log accounts for.
    let refused = declare(&pool, &[&program], None).await.unwrap_err();
    assert_eq!(kinds(&refused), [MisfitKind::FieldsUnknown]);
    let message = refused.to_string();
    assert!(
        message.contains("--declare <reason>") && !message.contains("admitted under"),
        "no file can settle it, and it says what does: {message}"
    );
    let unproven = declare(&pool, &[&program], Some("files lost"))
        .await
        .unwrap();
    assert_eq!(unproven, [None], "what the word was taken for");

    let renamed = clients(&[("Blocked(client: Subject)", "Blocked(customer: Subject)")]);
    let refused = declare(&pool, &[&renamed], None).await.unwrap_err();
    assert_eq!(kinds(&refused), [MisfitKind::FieldName], "claims exist");
    declare(&pool, &[&renamed], Some("a better name"))
        .await
        .unwrap();
    commit(&pool, &renamed, &place("o2", "other")).await;
    assert!(
        propose_against_pg(&pool, &program, &place("o3", "other"))
            .await
            .is_err()
    );

    let rows: Vec<Declared> = sqlx::query_as(
        "SELECT fields -> 0 ->> 'name', reason, unproven, replaced_at IS NULL,
                    set_by = session_user
               FROM morpholog.claim_fields WHERE predicate_name = 'Blocked' ORDER BY set_at",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            (
                "client".to_string(),
                Some("files lost".to_string()),
                Some(serde_json::json!([null])),
                false,
                true
            ),
            (
                "customer".to_string(),
                Some("a better name".to_string()),
                None,
                true,
                true
            ),
        ]
    );
    let (others,): (i64,) = sqlx::query_as(
        "SELECT count(reason) FROM morpholog.claim_fields WHERE predicate_name <> 'Blocked'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(others, 0, "the rest was proven");
}

/// Programmes named together are recorded together or not at all.
#[tokio::test]
async fn programmes_that_cannot_stand_together_are_not_declared() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let (one, other) = (clients(&[]), with_a_reason());
    let held = written(&pool).await;
    for files in [[&one, &other], [&other, &one]] {
        for reason in [None, Some("both are ours")] {
            let refused = declare(&pool, &files, reason).await.unwrap_err();
            assert_eq!(kinds(&refused), [MisfitKind::FieldCount]);
            let message = refused.to_string();
            assert!(
                message.contains("Name only those that have it right"),
                "{message}"
            );
            assert_eq!(written(&pool).await, held);
        }
    }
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

/// A login with the writer's role can neither write the record of fields
/// and programmes, nor reach the owner's function, nor take the trigger
/// away. What it can still do is the next test.
#[tokio::test]
async fn a_writer_cannot_write_the_record_or_take_the_trigger_away() {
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
            format!("INSERT INTO morpholog.program_fit (model_hash) VALUES ('{hash}')"),
        ),
        (
            "forget the rest",
            "DELETE FROM morpholog.program_fit".to_string(),
        ),
        (
            "rename the fields",
            "UPDATE morpholog.claim_fields SET fields = '[]'".to_string(),
        ),
        (
            "forget the fields",
            "DELETE FROM morpholog.claim_fields".to_string(),
        ),
        (
            "name them as an operator",
            format!("SELECT morpholog.declare_fields('{{}}', ARRAY['{hash}'], 'mine')"),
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

/// The limit of the check, held here so that nobody takes it for more: the
/// database believes the caller about what a programme declares. A writer
/// that sends its own SQL records a programme that does not fit, known
/// fields or not, and an honest process then runs those rules unrefused.
#[tokio::test]
async fn a_writer_that_sends_its_own_sql_can_record_rules_that_do_not_fit() {
    let d = Deployment::new(&format!("morpholog_ci_fit_{}", std::process::id())).await;
    provision_least_privilege(&d.pool, &d.roles).await.unwrap();
    let writer = d.acting_as(d.roles.writer()).await;
    commit(&writer, &clients(&[]), &act("block", vec![subj("acme")])).await;
    let reshaped = with_a_reason();
    let order = place("o1", "acme");
    let honest = propose_against_pg(&writer, &reshaped, &order).await;

    let mut tx = writer.begin().await.unwrap();
    run_in(&mut tx, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE").await;
    let told: serde_json::Value = sqlx::query_scalar("SELECT morpholog.fit_program($1, '{}')")
        .bind(reshaped.prepared().model_hash())
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let after = propose_against_pg(&writer, &reshaped, &order).await;
    writer.close().await;
    d.finish().await;

    assert_eq!(kinds(&honest.unwrap_err()), [MisfitKind::FieldCount]);
    assert_eq!(
        told,
        serde_json::json!([]),
        "nothing declared, nothing differs"
    );
    assert!(
        matches!(after, Ok(PgProposalOutcome::Committed { .. })),
        "a blocked client's order goes through: {after:?}"
    );
}

async fn run_in(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, sql: &'static str) {
    sqlx::raw_sql(sql).execute(&mut **tx).await.unwrap();
}

/// Two new programmes that name one unseen predicate differently, each
/// checked before the other commits. One is recorded; the other aborts and
/// is refused when it tries again.
#[tokio::test]
async fn two_new_programmes_cannot_both_name_an_unseen_predicate() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let (first, second) = (clients(&[]), with_a_reason());
    let fit = "SELECT morpholog.fit_program($1, $2)";
    let mut held = pool.begin().await.unwrap();
    run_in(&mut held, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE").await;
    let told: serde_json::Value = sqlx::query_scalar(fit)
        .bind(first.prepared().model_hash())
        .bind(blocked_as(&["client"]))
        .fetch_one(&mut *held)
        .await
        .unwrap();
    assert_eq!(told, serde_json::json!([]));

    let mut late = pool.begin().await.unwrap();
    run_in(&mut late, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE").await;
    // Its snapshot is taken before the first commits.
    run_in(&mut late, "SELECT count(*) FROM morpholog.claim_fields").await;
    held.commit().await.unwrap();
    let aborted = sqlx::query(fit)
        .bind(second.prepared().model_hash())
        .bind(blocked_as(&["client", "reason"]))
        .execute(&mut *late)
        .await
        .unwrap_err();
    assert_eq!(code(&aborted).as_deref(), Some("40001"), "{aborted}");
    drop(late);

    let again = propose_against_pg(&pool, &second, &place("o1", "acme")).await;
    assert_eq!(kinds(&again.unwrap_err()), [MisfitKind::FieldCount]);
    let hashes = [&first, &second].map(|p| p.prepared().model_hash().to_string());
    let recorded: Vec<String> = sqlx::query_scalar(
        "SELECT model_hash FROM morpholog.program_fit WHERE model_hash = ANY($1)",
    )
    .bind(&hashes[..])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(recorded, hashes[..1]);
}

/// `Blocked` with these fields, as a programme declares it to the database.
fn blocked_as(fields: &[&str]) -> serde_json::Value {
    let fields: Vec<_> = fields
        .iter()
        .map(|name| serde_json::json!({"name": name, "kind": ["subject", null]}))
        .collect();
    serde_json::json!({ "Blocked": fields })
}

fn code(e: &sqlx::Error) -> Option<String> {
    e.as_database_error()?.code().map(|c| c.to_string())
}

/// Below serializable the two above would both be recorded, so neither
/// function that records fields runs there.
#[tokio::test]
async fn fields_are_recorded_in_a_serializable_transaction_only() {
    let pool = test_pool().await;
    reset_db(&pool).await;
    let hash = clients(&[]).prepared().model_hash().to_string();
    for level in ["READ COMMITTED", "REPEATABLE READ"] {
        for call in [
            "SELECT morpholog.fit_program($1, $2)",
            "SELECT morpholog.declare_fields($2, ARRAY[$1], 'mine')",
        ] {
            let mut tx = pool.begin().await.unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "SET TRANSACTION ISOLATION LEVEL {level}"
            )))
            .execute(&mut *tx)
            .await
            .unwrap();
            let refused = sqlx::query(call)
                .bind(&hash)
                .bind(blocked_as(&["client"]))
                .execute(&mut *tx)
                .await
                .unwrap_err();
            assert_eq!(code(&refused).as_deref(), Some("25000"), "{level}: {call}");
        }
    }
}
