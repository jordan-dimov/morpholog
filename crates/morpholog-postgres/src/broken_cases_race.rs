//! The failing cases of a refused act are read a second time, after SQL has
//! refused it. What another act commits in between must not be among them.
//!
//! The attacker capability modelled is none: honest processes that
//! overlap. `DATABASE_URL`-gated.

use morpholog_core::{EvalValue, PreparedProgram, Rejection, Subject, Transition, Verdict};
use morpholog_test_support::{dec, subj};
use sqlx::PgPool;

use crate::propose::propose_against_pg_pausing;
use crate::{InvariantPlan, PgProgram, PgProposalOutcome, Proposal, propose_against_pg};

const LOADS: &str = "program loads
predicate Load(vessel: Subject, ref: Subject, amount: Decimal)
predicate Limit(vessel: Subject, most: Decimal)
invariant within_its_limit:
    Limit(v, most) and Load(v, r, n) implies n <= most
transformation load(vessel, ref, amount):
    admit Load(vessel, ref, amount)
transformation limit(vessel, most):
    admit Limit(vessel, most)
";

fn act(name: &str, args: Vec<EvalValue>) -> Proposal {
    Proposal::gateway(&Transition {
        transformation_name: name.into(),
        args,
        actor: Subject::from("ann"),
        decided_at: None,
    })
}

#[tokio::test]
async fn a_claim_committed_since_the_act_began_is_not_listed() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for these tests");
    let pool = PgPool::connect(&crate::with_connection_defaults(&url))
        .await
        .unwrap();
    crate::testing::reset_database(&pool).await.unwrap();
    let program = morpholog_surface::parse_program(LOADS).unwrap();
    let pg = PgProgram::new(PreparedProgram::new(program).unwrap());
    assert!(matches!(pg.plan(), InvariantPlan::Compiled));
    let load = |name: &str| act("load", vec![subj("v1"), subj(name), dec(20)]);
    for name in ["a", "b"] {
        let held = propose_against_pg(&pool, &pg, &load(name)).await.unwrap();
        assert!(matches!(held, PgProposalOutcome::Committed { .. }));
    }

    let tighten = act("limit", vec![subj("v1"), dec(10)]);
    let refused = propose_against_pg_pausing(&pool, &pg, &tighten, async || {
        // By plain SQL: PostgreSQL would have one of two acts try again.
        sqlx::query(
            "INSERT INTO morpholog.claims (predicate_name, arguments, asserted_in)
             SELECT predicate_name, jsonb_set(arguments, '{1,value}', '\"c\"'), asserted_in
             FROM morpholog.claims WHERE predicate_name = 'Load' LIMIT 1",
        )
        .execute(&pool)
        .await
        .unwrap();
    })
    .await;
    assert_eq!(loads_listed(refused.unwrap()), 2);
    let after = propose_against_pg_pausing(&pool, &pg, &tighten, async || {}).await;
    assert_eq!(loads_listed(after.unwrap()), 3, "the next act sees it");
}

fn loads_listed(outcome: PgProposalOutcome) -> usize {
    let PgProposalOutcome::Rejected { explanation, .. } = outcome else {
        panic!("the limit is refused");
    };
    match explanation.unwrap().verdict {
        Verdict::Rejected(Rejection::Invariant(rule)) => rule.broken_in_all.unwrap(),
        other => panic!("by the rule: {other:?}"),
    }
}
