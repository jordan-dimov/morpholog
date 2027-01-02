use super::*;
use morpholog_core::ir_builder as b;
use morpholog_test_support::{claim_instance, dec, subj};

fn ledger_program() -> morpholog_core::Program {
    morpholog_examples::double_entry_ledger::program()
}

fn compiled(program: &morpholog_core::Program) -> CompiledInvariantSet {
    compile_invariants(&program.validated().expect("gallery programme validates"))
        .expect("every invariant is in the fragment")
}

fn refusals(program: &morpholog_core::Program) -> Vec<CompileRefusal> {
    compile_invariants(&program.validated().expect("programme validates"))
        .expect_err("expected at least one refusal")
}

#[test]
fn ledger_compiles_fully_in_programme_order() {
    let program = ledger_program();
    let set = compiled(&program);
    let names: Vec<&str> = set.invariants.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "journal_entry_unique_by_entry_id",
            "supersedes_unique_by_prior_entry_id",
            "balanced_posted_entry",
            "journal_entry_has_lines"
        ],
        "generated discipline invariants first, then authored order"
    );
}

#[test]
fn balanced_posted_entry_sql_is_pinned() {
    let program = ledger_program();
    let set = compiled(&program);
    let sql = set.invariants[2].violation_sql(None, None);
    assert_eq!(
        sql,
        r#"/* morpholog compiled invariant balanced_posted_entry v1 stage1 */
SELECT 1 AS "w"
FROM morpholog.claims t0, LATERAL (SELECT COALESCE(sum((CASE WHEN (t1.arguments -> 3 ->> 'type') = 'decimal' THEN (t1.arguments -> 3 ->> 'value')::numeric END)), 0::numeric) AS s, COALESCE(bool_or((t1.arguments -> 3 ->> 'type') IS DISTINCT FROM 'decimal'), false) AS f FROM morpholog.claims t1 WHERE t1.predicate_name = 'JournalLine' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t1.arguments -> 0)))) l2, LATERAL (SELECT COALESCE(sum((CASE WHEN (t3.arguments -> 4 ->> 'type') = 'decimal' THEN (t3.arguments -> 4 ->> 'value')::numeric END)), 0::numeric) AS s, COALESCE(bool_or((t3.arguments -> 4 ->> 'type') IS DISTINCT FROM 'decimal'), false) AS f FROM morpholog.claims t3 WHERE t3.predicate_name = 'JournalLine' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t3.arguments -> 0)))) l4
WHERE t0.predicate_name = 'JournalEntry'
  AND ((l2.f OR NOT (min_scale(l2.s) <= 28 AND abs(l2.s) * power(10::numeric, min_scale(l2.s)) < 79228162514264337593543950336::numeric) OR l4.f OR NOT (min_scale(l4.s) <= 28 AND abs(l4.s) * power(10::numeric, min_scale(l4.s)) < 79228162514264337593543950336::numeric)) OR NOT (l2.s) = (l4.s))
ORDER BY (morpholog.value_key_v1(t0.arguments -> 0))::text
LIMIT 1"#
    );
    // Asked only once the query above returned a violation: the first
    // entry in scope, in the kernel's order, whose lines hold a value a
    // sum cannot take, or whose total no decimal can hold.
    assert_eq!(
        set.invariants[2].error_sqls(None, None, &[]).unwrap(),
        [
            r#"SELECT CASE WHEN l2.f THEN 'sum_kind' WHEN NOT (min_scale(l2.s) <= 28 AND abs(l2.s) * power(10::numeric, min_scale(l2.s)) < 79228162514264337593543950336::numeric) THEN 'range' WHEN l4.f THEN 'sum_kind' WHEN NOT (min_scale(l4.s) <= 28 AND abs(l4.s) * power(10::numeric, min_scale(l4.s)) < 79228162514264337593543950336::numeric) THEN 'range' END AS "kind",
       NULL::text AS "domain",
       NULL::text AS "left",
       NULL::text AS "right"
FROM morpholog.claims t0, LATERAL (SELECT COALESCE(sum((CASE WHEN (t1.arguments -> 3 ->> 'type') = 'decimal' THEN (t1.arguments -> 3 ->> 'value')::numeric END)), 0::numeric) AS s, COALESCE(bool_or((t1.arguments -> 3 ->> 'type') IS DISTINCT FROM 'decimal'), false) AS f FROM morpholog.claims t1 WHERE t1.predicate_name = 'JournalLine' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t1.arguments -> 0)))) l2, LATERAL (SELECT COALESCE(sum((CASE WHEN (t3.arguments -> 4 ->> 'type') = 'decimal' THEN (t3.arguments -> 4 ->> 'value')::numeric END)), 0::numeric) AS s, COALESCE(bool_or((t3.arguments -> 4 ->> 'type') IS DISTINCT FROM 'decimal'), false) AS f FROM morpholog.claims t3 WHERE t3.predicate_name = 'JournalLine' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t3.arguments -> 0)))) l4
WHERE (t0.predicate_name = 'JournalEntry' AND (l2.f OR NOT (min_scale(l2.s) <= 28 AND abs(l2.s) * power(10::numeric, min_scale(l2.s)) < 79228162514264337593543950336::numeric) OR l4.f OR NOT (min_scale(l4.s) <= 28 AND abs(l4.s) * power(10::numeric, min_scale(l4.s)) < 79228162514264337593543950336::numeric)))
ORDER BY t0.arguments_hash
LIMIT 1"#
        ]
    );
    assert!(
        set.invariants[1]
            .error_sqls(None, None, &[])
            .unwrap()
            .is_empty()
    );
    // Bounded to the obligation, like the violation query.
    let bounded = set.invariants[2]
        .error_sqls(Some("((t0.arguments -> 0 ->> 'value') = 'e42')"), None, &[])
        .unwrap()
        .pop()
        .unwrap();
    assert!(bounded.ends_with(
        "\n  AND (((t0.arguments -> 0 ->> 'value') = 'e42'))\nORDER BY t0.arguments_hash\nLIMIT 1"
    ));
}

#[test]
fn supersedes_uniqueness_sql_is_pinned() {
    let program = ledger_program();
    let set = compiled(&program);
    let sql = set.invariants[1].violation_sql(None, None);
    assert_eq!(
        sql,
        r#"/* morpholog compiled invariant supersedes_unique_by_prior_entry_id v1 stage1 */
SELECT 1 AS "w"
FROM morpholog.claims t0, morpholog.claims t1
WHERE t0.predicate_name = 'Supersedes'
  AND t1.predicate_name = 'Supersedes'
  AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 1))) = (morpholog.claim_digest(morpholog.value_key_v1(t1.arguments -> 1)))
  AND NOT ((morpholog.value_key_v1(t0.arguments -> 0)) = (morpholog.value_key_v1(t1.arguments -> 0)))
ORDER BY (morpholog.value_key_v1(t0.arguments -> 0))::text, (morpholog.value_key_v1(t1.arguments -> 0))::text, (morpholog.value_key_v1(t0.arguments -> 1))::text
LIMIT 1"#
    );
}

#[test]
fn journal_entry_has_lines_sql_is_pinned() {
    let program = ledger_program();
    let set = compiled(&program);
    let sql = set.invariants[3].violation_sql(None, None);
    assert_eq!(
        sql,
        r#"/* morpholog compiled invariant journal_entry_has_lines v1 stage1 */
SELECT 1 AS "w"
FROM morpholog.claims t0
WHERE t0.predicate_name = 'JournalEntry'
  AND NOT EXISTS (SELECT 1 FROM morpholog.claims t1 WHERE t1.predicate_name = 'JournalLine' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t1.arguments -> 0))))
ORDER BY (morpholog.value_key_v1(t0.arguments -> 0))::text
LIMIT 1"#
    );
}

#[test]
fn post_simple_entry_delta_bounds_every_ledger_invariant_to_the_entry() {
    let program = ledger_program();
    let set = compiled(&program);
    let asserted = vec![
        claim_instance("JournalEntry", &[subj("e42"), subj("d1"), subj("p1")]),
        claim_instance(
            "JournalLine",
            &[subj("e42"), dec(1), subj("cash"), dec(100), dec(0)],
        ),
        claim_instance(
            "JournalLine",
            &[subj("e42"), dec(2), subj("rev"), dec(0), dec(100)],
        ),
    ];
    let balanced = &set.invariants[2];
    assert_eq!(
        bounded(balanced.case_filter(&asserted, &[])),
        "((morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = morpholog.claim_digest(morpholog.value_key_v1('{\"type\":\"subject\",\"value\":\"e42\"}'::jsonb)))"
    );
    // Supersedes is untouched by this delta entirely.
    assert!(matches!(
        set.invariants[1].case_filter(&asserted, &[]),
        CaseFilter::Untouched
    ));
}

/// The bound a case filter rendered, or a panic naming what it did instead.
fn bounded(filter: CaseFilter) -> String {
    match filter {
        CaseFilter::Bounded(cases) => cases.filter(),
        other @ (CaseFilter::Untouched | CaseFilter::Unbounded) => {
            panic!("expected a bounded filter, got {other:?}")
        }
    }
}

#[test]
fn close_period_delta_touches_no_ledger_invariant() {
    let program = ledger_program();
    let set = compiled(&program);
    let asserted = vec![claim_instance("PeriodClosed", &[subj("p1")])];
    for inv in &set.invariants {
        assert!(
            matches!(inv.case_filter(&asserted, &[]), CaseFilter::Untouched),
            "{} should be skipped for close_period",
            inv.name
        );
    }
}

#[test]
fn retraction_also_touches_cases() {
    let program = ledger_program();
    let set = compiled(&program);
    let retracted = vec![claim_instance(
        "JournalLine",
        &[subj("e7"), dec(1), subj("cash"), dec(5), dec(0)],
    )];
    assert_eq!(
        bounded(set.invariants[2].case_filter(&[], &retracted)),
        "((morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = morpholog.claim_digest(morpholog.value_key_v1('{\"type\":\"subject\",\"value\":\"e7\"}'::jsonb)))"
    );
}

#[test]
fn out_of_fragment_constructs_refuse_by_name_and_variant() {
    let source = "\
program compiled_refusals

predicate A(x: Subject)
predicate B(x: Subject)

invariant uses_or:
    (A(x) or B(x)) and (B(x) or A(x)) implies A(x)

invariant uses_pre:
    pre(A(x)) implies A(x)

invariant in_fragment:
    A(x) implies B(x)
";
    let program = morpholog_surface::parse_program(source).expect("parses");
    let refused = refusals(&program);
    let names: Vec<&str> = refused.iter().map(|r| r.invariant.as_str()).collect();
    assert_eq!(
        names,
        ["uses_or", "uses_pre"],
        "whole-run refusal names each offender, in-fragment invariant not blamed"
    );
    assert_eq!(
        refused[0].reason,
        CompileReason::Construct { construct: "or" }
    );
    assert_eq!(
        refused[1].reason,
        CompileReason::Construct { construct: "pre" }
    );
}

/// One refusing programme per out-of-fragment family the current IR
/// can spell, each pinned to its typed reason - so the fragment
/// boundary is enforced by variant, never by message text.
#[test]
fn every_out_of_fragment_family_refuses_with_its_typed_reason() {
    let cases: Vec<(&str, &str, CompileReason)> = vec![
        (
            "xor",
            "invariant r:\n    A(x) implies (B(x) xor A(x))\n",
            CompileReason::Construct { construct: "xor" },
        ),
        (
            "in",
            "invariant r:\n    Cx(x, c) implies x in c\n",
            CompileReason::Construct { construct: "in" },
        ),
        (
            // The checker admits `Any` under every comparator; the SQL
            // cannot tell how to order it at compile time.
            "ordering over an untyped position",
            "invariant r:\n    Anything(x, v) and Anything(_, w) implies v <= w\n",
            CompileReason::ArgumentKind {
                kind: PredicateArgKind::Any,
            },
        ),
        (
            // A sum observes how many witnesses a call has; the kernel
            // yields each distinct projection once, which a join does not
            // reproduce when the call binds.
            "binding defined call under a sum",
            "define amount_of(x, n):\n    Amount(x, n)\n\ninvariant r:\n    Cap(cap) implies sum(n | amount_of(_, n)) <= cap\n",
            CompileReason::SumShape {
                detail: "a defined call under a sum that binds a parameter",
            },
        ),
        (
            "time arithmetic",
            "invariant r:\n    Dated(x, opened, closed) implies closed - opened <= 30\n",
            CompileReason::Construct {
                construct: "time arithmetic",
            },
        ),
        (
            "extremum",
            "invariant r:\n    Amount(x, n) implies max(m | Amount(_, m)) <= 100\n",
            CompileReason::Construct {
                construct: "extremum",
            },
        ),
        (
            "value lookup",
            "invariant r:\n    Amount(x, n) implies n <= value Cap(_)\n",
            CompileReason::Construct {
                construct: "value lookup",
            },
        ),
        (
            "conditional value",
            "invariant r:\n    Amount(x, n) implies n <= if(A(x), 1, 2)\n",
            CompileReason::Construct {
                construct: "conditional value",
            },
        ),
        (
            "period builtin",
            "invariant r:\n    Dated(x, opened, closed) implies period_index(opened, span(P1Y), closed) <= 1\n",
            CompileReason::Construct {
                construct: "time arithmetic",
            },
        ),
        (
            "duration comparison",
            "invariant r:\n    Lasting(x, d) implies d shorter_than duration(PT1H)\n",
            CompileReason::ComparisonDomain {
                domain: OrderedDomain::Duration,
            },
        ),
        (
            // A violation query returns a row of the whole conjunction; a
            // row that raises here and has no A row past it would go
            // unreported.
            "claim pattern after an ordering",
            "invariant r:\n    Qty(x, q) and q > 0 t and A(x) implies B(x)\n",
            CompileReason::ComparisonShape {
                detail: "a claim pattern after an ordering in its scope",
            },
        ),
        (
            // A call is rendered by inlining its body, and this body
            // has no end; the kernel checks the rule.
            "a condition that calls itself",
            "define reach(x, y):\n    Link(x, y) or (Link(x, m) and reach(m, y))\n\ninvariant r:\n    A(x) and B(y) implies reach(x, y)\n",
            CompileReason::Construct {
                construct: "a definition that calls itself",
            },
        ),
        (
            "a condition that calls itself, reached through another",
            "define reach(x, y):\n    Link(x, y) or (Link(x, m) and reach(m, y))\n\ndefine near(x, y):\n    reach(x, y)\n\ninvariant r:\n    A(x) and B(y) implies near(x, y)\n",
            CompileReason::Construct {
                construct: "a definition that calls itself",
            },
        ),
        (
            "computed sum target",
            "invariant r:\n    Cap(cap) implies sum(n * 2 | Amount(_, n)) <= cap\n",
            CompileReason::SumShape {
                detail: "computed target",
            },
        ),
    ];
    let decls = "\
program family_refusals

predicate A(x: Subject)
predicate B(x: Subject)
predicate Amount(x: Subject, n: Decimal)
predicate Cap(cap: Decimal)
predicate Dated(x: Subject, opened: Date, closed: Date)
predicate Qty(x: Subject, q: Decimal[t])
predicate Timed(x: Subject, s: Timestamp, e: Timestamp)
predicate Lasting(x: Subject, d: Duration)
predicate Cx(x: Subject, c: Collection)
predicate Cx2(x: Subject, c: Collection)
predicate Anything(x: Subject, v: Any)
predicate Link(x: Subject, y: Subject)

";
    for (family, invariant_src, expected) in cases {
        let source = format!("{decls}{invariant_src}");
        let program = morpholog_surface::parse_program(&source)
            .unwrap_or_else(|e| panic!("{family}: parse failed: {e:?}"));
        let refused = refusals(&program);
        assert_eq!(
            refused.len(),
            1,
            "{family}: expected exactly the one refusal, got {refused:?}"
        );
        assert_eq!(refused[0].reason, expected, "family: {family}");
    }
}

/// The two orderings a power-trading ledger forced: a quantity against a
/// literal of its unit, and one timestamp before another. Each can raise
/// in the kernel, so each closes its scope and carries the raise as data
/// the error query reports.
fn orderings_program() -> morpholog_core::Program {
    morpholog_surface::parse_program(
        "\
program orderings

predicate Terms(trade: Subject, quantity: Decimal[MW], delivery_start: Timestamp, delivery_end: Timestamp)

invariant quantity_is_positive:
    Terms(quantity: qty, ..) implies qty > 0 MW

invariant delivery_period_is_ordered:
    Terms(delivery_start: s, delivery_end: e, ..) implies s strictly_before e

predicate Dated(x: Subject, opened: Date, closed: Date)

invariant dates_are_ordered:
    Dated(x, opened, closed) implies opened on_or_before closed
",
    )
    .expect("parses")
}

#[test]
fn a_quantity_ordering_against_a_literal_is_pinned() {
    let set = compiled(&orderings_program());
    let inv = &set.invariants[0];
    assert_eq!(inv.name.as_str(), "quantity_is_positive");
    assert_eq!(
        inv.violation_sql(None, None),
        r#"/* morpholog compiled invariant quantity_is_positive v1 stage1 */
SELECT 1 AS "w"
FROM morpholog.claims t0
WHERE t0.predicate_name = 'Terms'
  AND (NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END)) IS NOT DISTINCT FROM ('MW'::text)) OR NOT ((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) > ('0'::numeric))
ORDER BY (morpholog.value_key_v1(t0.arguments -> 1))::text
LIMIT 1"#
    );
    // Reports the stored operand whole, so the runner hands the kernel
    // what it would have compared.
    assert_eq!(
        inv.error_sqls(None, None, &[]).unwrap(),
        [
            r#"SELECT CASE WHEN NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END)) IS NOT DISTINCT FROM ('MW'::text)) THEN 'compare' END AS "kind",
       CASE WHEN NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END)) IS NOT DISTINCT FROM ('MW'::text)) THEN 'decimal' END AS "domain",
       CASE WHEN NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END)) IS NOT DISTINCT FROM ('MW'::text)) THEN (t0.arguments -> 1)::text END AS "left",
       CASE WHEN NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END)) IS NOT DISTINCT FROM ('MW'::text)) THEN ('{"type":"quantity","value":{"amount":"0","unit":"MW"}}'::jsonb)::text END AS "right"
FROM morpholog.claims t0
WHERE (t0.predicate_name = 'Terms' AND NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END)) IS NOT DISTINCT FROM ('MW'::text)))
ORDER BY t0.arguments_hash
LIMIT 1"#
        ]
    );
    // No ordering seeks an index; the antecedent binds without filtering.
    // The case does: a delta bounds the check to its quantity.
    assert!(inv.required_indexes.is_empty());
    let case: Vec<(String, Vec<usize>)> = inv
        .case_indexes
        .iter()
        .map(|s| (s.predicate.to_string(), s.positions.clone()))
        .collect();
    assert_eq!(case, vec![("Terms".to_string(), vec![1])]);
}

#[test]
fn a_timestamp_ordering_is_pinned() {
    let set = compiled(&orderings_program());
    let inv = &set.invariants[1];
    assert_eq!(inv.name.as_str(), "delivery_period_is_ordered");
    assert_eq!(
        inv.violation_sql(None, None),
        r#"/* morpholog compiled invariant delivery_period_is_ordered v1 stage1 */
SELECT 1 AS "w"
FROM morpholog.claims t0
WHERE t0.predicate_name = 'Terms'
  AND (NOT (COALESCE((t0.arguments -> 2 ->> 'type') = 'timestamp', false) AND COALESCE((t0.arguments -> 3 ->> 'type') = 'timestamp', false)) OR NOT (morpholog.timestamp_nanos(t0.arguments -> 2)) < (morpholog.timestamp_nanos(t0.arguments -> 3)))
ORDER BY (morpholog.value_key_v1(t0.arguments -> 3))::text, (morpholog.value_key_v1(t0.arguments -> 2))::text
LIMIT 1"#
    );
}

/// The error query orders rows as the kernel's candidate state holds
/// them: everything loaded first, in the load order, then each step's
/// admissions in statement order.
#[test]
fn the_error_query_follows_the_kernels_order() {
    let set = compiled(&orderings_program());
    let inv = &set.invariants[0];
    let first = uuid::Uuid::parse_str("0192b3a4-0000-7000-8000-000000000001").unwrap();
    let second = uuid::Uuid::parse_str("0192b3a4-0000-7000-8000-000000000002").unwrap();
    let steps = [
        DeltaStep {
            transition_id: first,
            inserted: vec![claim_instance(
                "Terms",
                &[
                    subj("t1"),
                    morpholog_test_support::qty("5", "MW"),
                    morpholog_test_support::ts("2026-01-01T00:00:00Z"),
                    morpholog_test_support::ts("2026-01-02T00:00:00Z"),
                ],
            )],
        },
        DeltaStep {
            transition_id: second,
            inserted: Vec::new(),
        },
    ];
    let sql = inv.error_sqls(None, None, &steps).unwrap().pop().unwrap();
    assert!(sql.ends_with(
        r#"
ORDER BY CASE t0.asserted_in WHEN '0192b3a4-0000-7000-8000-000000000001' THEN 1 WHEN '0192b3a4-0000-7000-8000-000000000002' THEN 2 ELSE 0 END, CASE t0.asserted_in WHEN '0192b3a4-0000-7000-8000-000000000001' THEN COALESCE(array_position(ARRAY['[{"type":"subject","value":"t1"},{"type":"quantity","value":{"amount":"5","unit":"MW"}},{"type":"timestamp","value":"2026-01-01T00:00:00Z"},{"type":"timestamp","value":"2026-01-02T00:00:00Z"}]'::jsonb], t0.arguments), 0) ELSE 0 END, t0.arguments_hash
LIMIT 1"#
    ), "{sql}");
}

#[test]
fn a_date_position_joins_as_the_tagged_value() {
    // Date/Timestamp/Bool/Duration positions are lawful join keys:
    // equality runs over the whole tagged value, whose canonical
    // serialisation makes structural equality semantic equality.
    let source = "\
program tagged_join

predicate Opened(x: Subject, on: Date)
predicate Closed(x: Subject, on: Date)

invariant closed_on_the_open_date:
    Closed(x, d) implies Opened(x, d)
";
    let program = morpholog_surface::parse_program(source).expect("parses");
    let set = compiled(&program);
    let sql = set.invariants[0].violation_sql(None, None);
    assert!(
        sql.contains("(morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 1))) = (morpholog.claim_digest(morpholog.value_key_v1(t1.arguments -> 1)))"),
        "date join compares the keys' digests, got:\n{sql}"
    );
}

#[test]
fn the_provenance_comment_neutralises_a_hostile_invariant_name() {
    let program = b::program("hostile")
        .predicates(vec![b::predicate("A").subject("x").build()])
        .invariants(vec![b::invariant(
            "evil */ DROP TABLE morpholog.claims; /*\nline",
            b::implies(
                b::claim("A", vec![b::var("x")]),
                b::claim("A", vec![b::var("x")]),
            ),
        )])
        .build();
    let set = compile_invariants(&program.validated().expect("validates"))
        .expect("in-fragment body compiles");
    let sql = set.invariants[0].violation_sql(None, None);
    // The whole comment head: exactly one opener, exactly one closer.
    // PostgreSQL block comments NEST, so an embedded `/*` would swallow
    // the statement.
    let head = sql.lines().next().expect("the comment head line");
    assert_eq!(head.matches("/*").count(), 1, "one opener, got:\n{sql}");
    assert_eq!(head.matches("*/").count(), 1, "one closer, got:\n{sql}");
    assert!(
        head.ends_with("*/"),
        "the closer ends the head line, got:\n{sql}"
    );
    assert!(
        head.contains("* /") && head.contains("/ *"),
        "both delimiters in the name are neutralised, got:\n{sql}"
    );
}

#[test]
fn a_date_keyed_delta_bounds_the_case_instead_of_widening() {
    let source = "\
program tagged_case

predicate Opened(x: Subject, on: Date)
predicate Closed(x: Subject, on: Date)

invariant closed_on_the_open_date:
    Closed(x, d) implies Opened(x, d)
";
    let program = morpholog_surface::parse_program(source).expect("parses");
    let set = compiled(&program);
    let asserted = vec![morpholog_core::ClaimInstance {
        predicate: "Closed".into(),
        args: vec![
            morpholog_test_support::subj("s1"),
            morpholog_test_support::date("2026-01-31"),
        ],
    }];
    let CaseFilter::Bounded(cases) = set.invariants[0].case_filter(&asserted, &[]) else {
        panic!("a date-keyed delta must bound, not widen");
    };
    let filter = cases.filter();
    assert!(
        filter.contains(r#"(morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 1))) = morpholog.claim_digest(morpholog.value_key_v1('{"type":"date","value":"2026-01-31"}'::jsonb))"#),
        "the digest of the constant's key, got: {filter}"
    );
}

#[test]
fn comment_safe_leaves_no_delimiter_standing() {
    let hostile = "a*/b/*c\r\nd*/*e/*/f";
    let safe = comment_safe(hostile);
    assert!(!safe.contains("*/"), "closer survived: {safe}");
    assert!(!safe.contains("/*"), "opener survived: {safe}");
    assert!(!safe.contains('\n') && !safe.contains('\r'));
}

/// The compiler emits one index per (predicate, position) the ledger's
/// SQL filters or joins on, in the representation the SQL reads it with.
/// A witness-only position (the fork invariant's successor ids) is not a
/// seek and is not indexed.
/// A one-position specification keeps the digest and the name it had
/// before a specification could cover several, so an upgrade rebuilds
/// nothing: these are what the v0.0.21 release recorded for `Price[0]`.
#[test]
fn a_one_position_specification_keeps_its_released_digest_and_name() {
    let spec = IndexSpec::new(PredicateName::from("Price"), 0);
    assert_eq!(
        spec.digest(),
        "1f586f9bba64348f207c0e11984dcd5d0187b62449191083dea6ae4efb387939"
    );
    assert_eq!(spec.index_name(), "morpholog_ci_price_0_vk1_1f586f9bba64");
}

/// PostgreSQL cuts an identifier at 63 bytes, which would cut the digest
/// a name carries, so every name fits whatever the key.
#[test]
fn every_index_name_fits_an_identifier() {
    let long = PredicateName::from("AVeryLongPredicateNameThatGoesOnAndOn");
    for count in 1..=40 {
        let spec = IndexSpec::over(long.clone(), (100..100 + count).collect());
        let name = spec.index_name();
        assert!(name.len() <= 63, "{count} positions: {name}");
        assert!(name.ends_with(&spec.digest()[..12]), "{name}");
    }
    let key = IndexSpec::over(PredicateName::from("Price"), vec![0, 1, 2]);
    assert_eq!(
        key.index_name(),
        format!("morpholog_ci_price_0_1_2_vk1_{}", &key.digest()[..12])
    );
}

#[test]
fn ledger_required_indexes_are_pinned() {
    let specs = compiled(&ledger_program()).required_indexes();
    let shape: Vec<(String, Vec<usize>)> = specs
        .iter()
        .map(|s| (s.predicate.to_string(), s.positions.clone()))
        .collect();
    assert_eq!(
        shape,
        [
            ("JournalEntry".to_string(), vec![0]),
            ("JournalLine".to_string(), vec![0]),
            ("Supersedes".to_string(), vec![1]),
        ]
    );
    let first = &specs[0];
    assert_eq!(
        first.expression_sql(),
        "morpholog.claim_digest(morpholog.value_key_v1(arguments -> 0))"
    );
    assert_eq!(
        first.partial_predicate_sql(),
        "predicate_name = 'JournalEntry'"
    );
    assert_eq!(
        first.index_name(),
        format!("morpholog_ci_journalentry_0_vk1_{}", &first.digest()[..12])
    );
    assert_eq!(
        first.create_sql(SHARED_PART),
        format!(
            "CREATE INDEX CONCURRENTLY \"{}\" ON morpholog.\"claims_shared\" USING btree ((morpholog.claim_digest(morpholog.value_key_v1(arguments -> 0)))) WHERE predicate_name = 'JournalEntry'",
            first.index_name()
        )
    );
    // The digest covers the whole specification, so the same expression
    // over another predicate is another requirement.
    assert_ne!(specs[0].digest(), specs[1].digest());
}

/// The representability test the compiled sums carry, on the decimal
/// domain's edges: the kernel's rule is a normalised scale of at most
/// 28 and a normalised coefficient under 2^96, so the largest decimal
/// passes and one more refuses, at scale 0 and at scale 28 alike; a
/// coefficient of 1 at scale 29 refuses; trailing zeros never count.
#[tokio::test]
async fn the_range_test_matches_the_decimal_domain_at_its_edges() {
    let pool = crate::compiled_differential::test_pool().await;
    let vectors: &[(&str, bool)] = &[
        ("0", false),
        ("79228162514264337593543950335", false),
        ("-79228162514264337593543950335", false),
        ("79228162514264337593543950336", true),
        ("-79228162514264337593543950336", true),
        ("7.9228162514264337593543950335", false),
        ("7.9228162514264337593543950336", true),
        ("0.0000000000000000000000000001", false),
        ("0.00000000000000000000000000001", true),
        ("1.500", false),
        ("79228162514264337593543950335.0", false),
        ("79228162514264337593543950335.5", true),
    ];
    for (value, out_of_range) in vectors {
        let sql = format!(
            "SELECT {} FROM (VALUES ({value}::numeric)) AS t(v)",
            super::range_error_sql("v")
        );
        let got: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(&pool)
            .await
            .expect("evaluates");
        assert_eq!(got, *out_of_range, "{value}");
    }
}

/// A check bounded to a case seeks on the case's columns, so they are
/// required indexes even where no join or literal touches them.
#[test]
fn a_case_column_is_a_required_index() {
    let program = b::program("bounded")
        .predicates(vec![
            b::predicate("Bounded")
                .subject("item")
                .decimal("amount")
                .build(),
        ])
        .invariants(vec![b::invariant(
            "non_negative",
            b::implies(
                b::claim("Bounded", vec![b::var("item"), b::var("amount")]),
                b::le(b::term(b::dec("0")), b::term(b::var("amount"))),
            ),
        )])
        .build();
    let set = compiled(&program);
    let required: Vec<(String, Vec<usize>)> = set
        .required_indexes()
        .iter()
        .map(|s| (s.predicate.to_string(), s.positions.clone()))
        .collect();
    assert_eq!(
        required,
        vec![
            ("Bounded".to_string(), vec![0]),
            ("Bounded".to_string(), vec![1])
        ]
    );
}

/// A claim is sought by its unique key alone only where the rule gives the
/// whole key: in a consequent from the antecedent, elsewhere from another
/// claim's whole key. What the consequent itself binds keeps its indexes,
/// for PostgreSQL to start from either claim.
#[test]
fn only_a_key_the_antecedent_gives_is_the_one_index() {
    let sought = |rule: &str| -> Vec<(String, Vec<usize>)> {
        let program = morpholog_surface::parse_program(&format!(
            "program seeks
predicate Submitted(form: Subject, slot: Subject, person: Subject)
    unique by (form)
predicate Graded(form: Subject, module: Subject, person: Subject)
    unique by (form, module)
predicate Marked(form: Subject, module: Subject, person: Subject)
    unique by (module, form)
predicate Moved(form: Subject, slot: Subject, person: Subject)
predicate Needed(person: Subject)
predicate Link(form: Subject, person: Subject)
invariant rule:
    {rule}
"
        ))
        .expect("parses");
        let set = compiled(&program);
        let rule = set
            .invariants
            .iter()
            .find(|i| i.name.as_str() == "rule")
            .unwrap();
        rule.required_indexes
            .iter()
            .map(|s| (s.predicate.to_string(), s.positions.clone()))
            .collect()
    };
    for (rule, expected) in [
        (
            "Moved(f, s, p) implies Submitted(f, s, p)",
            vec![("Submitted", vec![0])],
        ),
        // Half a key names no one claim.
        (
            "Moved(f, _, p) implies Graded(f, _, p)",
            vec![
                ("Graded", vec![0]),
                ("Graded", vec![2]),
                ("Moved", vec![0]),
                ("Moved", vec![2]),
            ],
        ),
        (
            "Moved(f, m, p) implies Graded(f, m, p)",
            vec![("Graded", vec![0, 1])],
        ),
        // Beside the key a literal is compared, as a matched value is.
        (
            "Moved(f, m, _) implies Graded(f, m, #ada)",
            vec![("Graded", vec![0, 1])],
        ),
        // Either of two claims sharing a whole key is found by it.
        (
            "Graded(f, m, p) and Marked(f, m, q) implies Link(p, q)",
            vec![
                ("Graded", vec![0, 1]),
                ("Graded", vec![2]),
                ("Link", vec![0]),
                ("Link", vec![1]),
                ("Marked", vec![0, 1]),
                ("Marked", vec![2]),
            ],
        ),
        // There too, a literal or a value of the claim giving the key is
        // only compared: no `Marked` person is sought.
        (
            "Graded(f, m, p) and Marked(f, m, p) implies Needed(p)",
            vec![
                ("Graded", vec![0, 1]),
                ("Graded", vec![2]),
                ("Marked", vec![0, 1]),
                ("Needed", vec![0]),
            ],
        ),
        (
            "Graded(f, m, p) and Marked(f, m, #ada) implies Needed(p)",
            vec![
                ("Graded", vec![0, 1]),
                ("Graded", vec![2]),
                ("Marked", vec![0, 1]),
                ("Needed", vec![0]),
            ],
        ),
        // One whole key given by part of another claim is matched field by
        // field: a case may name either.
        (
            "Moved(f, m, p) and Graded(f, m, _) implies Needed(p)",
            vec![
                ("Graded", vec![0]),
                ("Graded", vec![1]),
                ("Moved", vec![0]),
                ("Moved", vec![1]),
                ("Moved", vec![2]),
                ("Needed", vec![0]),
            ],
        ),
        // The consequent finds the key itself.
        (
            "Needed(p) implies Link(f, p) and Submitted(f, _, p)",
            vec![
                ("Link", vec![0]),
                ("Link", vec![1]),
                ("Needed", vec![0]),
                ("Submitted", vec![0]),
                ("Submitted", vec![2]),
            ],
        ),
        // The submission found by its form leads to the person's link.
        (
            "Moved(f, _, _) implies Link(_, p) and Submitted(f, _, p)",
            vec![
                ("Link", vec![1]),
                ("Submitted", vec![0]),
                ("Submitted", vec![2]),
            ],
        ),
    ] {
        let expected: Vec<(String, Vec<usize>)> = expected
            .into_iter()
            .map(|(predicate, positions)| (predicate.to_string(), positions))
            .collect();
        assert_eq!(sought(rule), expected, "{rule}");
    }
}

fn new_shapes_program() -> morpholog_core::Program {
    morpholog_surface::parse_program(
        "program shapes
predicate Terms(p: Subject, deductible: Decimal, per_claim_limit: Decimal)
predicate A(x: Subject)
predicate Timed(x: Subject, s: Timestamp, e: Timestamp)
invariant coverage_terms_within_range:
    Terms(p, deductible, per_claim_limit) implies (0 <= deductible and 0 < per_claim_limit)
invariant r:
    A(x) implies (exists s: exists e: Timed(x, s, e) and s strictly_before e)
",
    )
    .expect("parses")
}

/// Two orderings in one consequent: each raises in its own probe, the
/// second guarded by the first's clause, since the kernel reaches it
/// only where the first held. The kernel evaluates the consequent whole
/// per antecedent row, so both probes sit in one scope of that row.
#[test]
fn two_orderings_in_a_consequent_are_pinned() {
    let set = compiled(&new_shapes_program());
    let inv = &set.invariants[0];
    assert_eq!(inv.name.as_str(), "coverage_terms_within_range");
    assert_eq!(
        inv.violation_sql(None, None),
        r#"/* morpholog compiled invariant coverage_terms_within_range v1 stage1 */
SELECT 1 AS "w"
FROM morpholog.claims t0
WHERE t0.predicate_name = 'Terms'
  AND ((NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END))) OR (('0'::numeric) <= ((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) AND NOT (((CASE t0.arguments -> 2 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 2 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 2 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 2 ->> 'type' = 'quantity' THEN t0.arguments -> 2 -> 'value' ->> 'unit' END))))) OR NOT (('0'::numeric) <= ((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) AND ('0'::numeric) < ((CASE t0.arguments -> 2 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 2 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 2 -> 'value' ->> 'amount')::numeric END))))
ORDER BY (morpholog.value_key_v1(t0.arguments -> 1))::text, (morpholog.value_key_v1(t0.arguments -> 0))::text, (morpholog.value_key_v1(t0.arguments -> 2))::text
LIMIT 1"#
    );
    assert_eq!(
        inv.error_sqls(None, None, &[]).unwrap(),
        [
            r#"SELECT CASE WHEN NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END))) THEN 'compare' WHEN (('0'::numeric) <= ((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) AND NOT (((CASE t0.arguments -> 2 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 2 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 2 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 2 ->> 'type' = 'quantity' THEN t0.arguments -> 2 -> 'value' ->> 'unit' END)))) THEN 'compare' END AS "kind",
       CASE WHEN NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END))) THEN 'decimal' WHEN (('0'::numeric) <= ((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) AND NOT (((CASE t0.arguments -> 2 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 2 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 2 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 2 ->> 'type' = 'quantity' THEN t0.arguments -> 2 -> 'value' ->> 'unit' END)))) THEN 'decimal' END AS "domain",
       CASE WHEN NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END))) THEN ('{"type":"decimal","value":"0"}'::jsonb)::text WHEN (('0'::numeric) <= ((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) AND NOT (((CASE t0.arguments -> 2 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 2 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 2 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 2 ->> 'type' = 'quantity' THEN t0.arguments -> 2 -> 'value' ->> 'unit' END)))) THEN ('{"type":"decimal","value":"0"}'::jsonb)::text END AS "left",
       CASE WHEN NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END))) THEN (t0.arguments -> 1)::text WHEN (('0'::numeric) <= ((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) AND NOT (((CASE t0.arguments -> 2 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 2 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 2 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 2 ->> 'type' = 'quantity' THEN t0.arguments -> 2 -> 'value' ->> 'unit' END)))) THEN (t0.arguments -> 2)::text END AS "right"
FROM morpholog.claims t0
WHERE (t0.predicate_name = 'Terms' AND (NOT (((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 1 ->> 'type' = 'quantity' THEN t0.arguments -> 1 -> 'value' ->> 'unit' END))) OR (('0'::numeric) <= ((CASE t0.arguments -> 1 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 1 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 1 -> 'value' ->> 'amount')::numeric END)) AND NOT (((CASE t0.arguments -> 2 ->> 'type' WHEN 'decimal' THEN (t0.arguments -> 2 ->> 'value')::numeric WHEN 'quantity' THEN (t0.arguments -> 2 -> 'value' ->> 'amount')::numeric END)) IS NOT NULL AND (NULL::text) IS NOT DISTINCT FROM ((CASE WHEN t0.arguments -> 2 ->> 'type' = 'quantity' THEN t0.arguments -> 2 -> 'value' ->> 'unit' END))))))
ORDER BY t0.arguments_hash
LIMIT 1"#
        ]
    );
}

/// An ordering under a nested scope: the scope is asked whole for each
/// enclosing row as a correlated `EXISTS`, and the report is read from
/// the first inner row where any of its probes raises, naming the first
/// that does there.
#[test]
fn an_ordering_under_a_nested_scope_is_pinned() {
    let set = compiled(&new_shapes_program());
    let inv = &set.invariants[1];
    assert_eq!(inv.name.as_str(), "r");
    assert_eq!(
        inv.violation_sql(None, None),
        r#"/* morpholog compiled invariant r v1 stage1 */
SELECT 1 AS "w"
FROM morpholog.claims t0
WHERE t0.predicate_name = 'A'
  AND (EXISTS (SELECT 1 FROM morpholog.claims t1 WHERE (t1.predicate_name = 'Timed' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t1.arguments -> 0))) AND NOT (COALESCE((t1.arguments -> 1 ->> 'type') = 'timestamp', false) AND COALESCE((t1.arguments -> 2 ->> 'type') = 'timestamp', false)))) OR NOT (EXISTS (SELECT 1 FROM morpholog.claims t1 WHERE t1.predicate_name = 'Timed' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t1.arguments -> 0))) AND (morpholog.timestamp_nanos(t1.arguments -> 1)) < (morpholog.timestamp_nanos(t1.arguments -> 2)))))
ORDER BY (morpholog.value_key_v1(t0.arguments -> 0))::text
LIMIT 1"#
    );
    let error = inv.error_sqls(None, None, &[]).unwrap().pop().unwrap();
    assert!(error.contains(
        r#"THEN (SELECT CASE WHEN NOT (COALESCE((t1.arguments -> 1 ->> 'type') = 'timestamp', false) AND COALESCE((t1.arguments -> 2 ->> 'type') = 'timestamp', false)) THEN (t1.arguments -> 1)::text END FROM morpholog.claims t1 WHERE (t1.predicate_name = 'Timed' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t1.arguments -> 0))) AND NOT (COALESCE((t1.arguments -> 1 ->> 'type') = 'timestamp', false) AND COALESCE((t1.arguments -> 2 ->> 'type') = 'timestamp', false))) ORDER BY t1.arguments_hash LIMIT 1) END AS "left""#
    ));
    assert!(error.ends_with("ORDER BY t0.arguments_hash\nLIMIT 1"));
}

/// A date ordering: the civil-date coordinate on both sides, a kind
/// test on each stored operand, and the kernel's error named as `date`.
#[test]
fn a_date_ordering_is_pinned() {
    let set = compiled(&orderings_program());
    let inv = &set.invariants[2];
    assert_eq!(inv.name.as_str(), "dates_are_ordered");
    assert_eq!(
        inv.violation_sql(None, None),
        r#"/* morpholog compiled invariant dates_are_ordered v1 stage1 */
SELECT 1 AS "w"
FROM morpholog.claims t0
WHERE t0.predicate_name = 'Dated'
  AND (NOT (COALESCE((t0.arguments -> 1 ->> 'type') = 'date', false) AND COALESCE((t0.arguments -> 2 ->> 'type') = 'date', false)) OR NOT (morpholog.date_ordinal(t0.arguments -> 1)) <= (morpholog.date_ordinal(t0.arguments -> 2)))
ORDER BY (morpholog.value_key_v1(t0.arguments -> 2))::text, (morpholog.value_key_v1(t0.arguments -> 1))::text, (morpholog.value_key_v1(t0.arguments -> 0))::text
LIMIT 1"#
    );
    assert_eq!(
        inv.error_sqls(None, None, &[]).unwrap(),
        [
            r#"SELECT CASE WHEN NOT (COALESCE((t0.arguments -> 1 ->> 'type') = 'date', false) AND COALESCE((t0.arguments -> 2 ->> 'type') = 'date', false)) THEN 'compare' END AS "kind",
       CASE WHEN NOT (COALESCE((t0.arguments -> 1 ->> 'type') = 'date', false) AND COALESCE((t0.arguments -> 2 ->> 'type') = 'date', false)) THEN 'date' END AS "domain",
       CASE WHEN NOT (COALESCE((t0.arguments -> 1 ->> 'type') = 'date', false) AND COALESCE((t0.arguments -> 2 ->> 'type') = 'date', false)) THEN (t0.arguments -> 1)::text END AS "left",
       CASE WHEN NOT (COALESCE((t0.arguments -> 1 ->> 'type') = 'date', false) AND COALESCE((t0.arguments -> 2 ->> 'type') = 'date', false)) THEN (t0.arguments -> 2)::text END AS "right"
FROM morpholog.claims t0
WHERE (t0.predicate_name = 'Dated' AND NOT (COALESCE((t0.arguments -> 1 ->> 'type') = 'date', false) AND COALESCE((t0.arguments -> 2 ->> 'type') = 'date', false)))
ORDER BY t0.arguments_hash
LIMIT 1"#
        ]
    );
    // A literal date is its ordinal, computed once here.
    let program = morpholog_surface::parse_program(
        "program epoch
predicate Opened(x: Subject, on: Date)
invariant opened_this_millennium:
    Opened(x, on) implies on after @2000-01-01
",
    )
    .expect("parses");
    let set = compiled(&program);
    assert!(
        set.invariants[0]
            .violation_sql(None, None)
            .contains("(morpholog.date_ordinal(t0.arguments -> 1)) > (20000101::integer)"),
        "{}",
        set.invariants[0].violation_sql(None, None)
    );
}

fn selector_program() -> morpholog_core::Program {
    morpholog_surface::parse_program(
        "program selector
predicate Ask(trade: Subject, as_of: Timestamp)
predicate Terms(trade: Subject, effective_from: Timestamp, qty: Decimal)
    effective by (trade) on (effective_from)
predicate Good(trade: Subject, qty: Decimal)
invariant asked_terms_are_good:
    Ask(trade, as_of) and terms_in_force_on(trade, as_of, qty) implies Good(trade, qty)
",
    )
    .expect("parses")
}

/// The generated in-force selector called from an antecedent: the key
/// and the as-of arrive bound, the payload binds from the body and
/// reaches the witness and the consequent, the body's own variables do
/// not. The body's joins inline after the caller's, and each row of them
/// says itself whether it raises.
#[test]
fn the_generated_selector_call_is_pinned() {
    let set = compiled(&selector_program());
    let inv = &set.invariants[1];
    assert_eq!(inv.name.as_str(), "asked_terms_are_good");
    assert_eq!(
        inv.violation_sql(None, None),
        r#"/* morpholog compiled invariant asked_terms_are_good v1 stage1 */
SELECT 1 AS "w"
FROM morpholog.claims t0, morpholog.claims t1
WHERE t0.predicate_name = 'Ask'
  AND t1.predicate_name = 'Terms'
  AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t1.arguments -> 0)))
  AND (NOT (COALESCE((t1.arguments -> 1 ->> 'type') = 'timestamp', false) AND COALESCE((t0.arguments -> 1 ->> 'type') = 'timestamp', false)) OR ((morpholog.timestamp_nanos(t1.arguments -> 1)) <= (morpholog.timestamp_nanos(t0.arguments -> 1)) AND ((EXISTS (SELECT 1 FROM morpholog.claims t2 WHERE (t2.predicate_name = 'Terms' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t2.arguments -> 0))) AND NOT (COALESCE((t2.arguments -> 1 ->> 'type') = 'timestamp', false) AND COALESCE((t0.arguments -> 1 ->> 'type') = 'timestamp', false)))) OR EXISTS (SELECT 1 FROM morpholog.claims t2 WHERE (t2.predicate_name = 'Terms' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t2.arguments -> 0))) AND (morpholog.timestamp_nanos(t2.arguments -> 1)) <= (morpholog.timestamp_nanos(t0.arguments -> 1)) AND NOT (COALESCE((t2.arguments -> 1 ->> 'type') = 'timestamp', false) AND COALESCE((t1.arguments -> 1 ->> 'type') = 'timestamp', false))))) OR (NOT (EXISTS (SELECT 1 FROM morpholog.claims t2 WHERE t2.predicate_name = 'Terms' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t2.arguments -> 0))) AND (morpholog.timestamp_nanos(t2.arguments -> 1)) <= (morpholog.timestamp_nanos(t0.arguments -> 1)) AND (morpholog.timestamp_nanos(t2.arguments -> 1)) > (morpholog.timestamp_nanos(t1.arguments -> 1)))) AND NOT EXISTS (SELECT 1 FROM morpholog.claims t3 WHERE t3.predicate_name = 'Good' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t3.arguments -> 0))) AND (morpholog.claim_digest(morpholog.value_key_v1(t1.arguments -> 2))) = (morpholog.claim_digest(morpholog.value_key_v1(t3.arguments -> 1))))))))
ORDER BY (morpholog.value_key_v1(t0.arguments -> 1))::text, (morpholog.value_key_v1(t1.arguments -> 2))::text, (morpholog.value_key_v1(t0.arguments -> 0))::text
LIMIT 1"#
    );
    // Two error scopes over the caller row and the body's join, so the
    // kernel names the error; the first reads that join's own row.
    let errors = inv.error_sqls(None, None, &[]).unwrap();
    assert_eq!(errors.len(), 2);
    assert!(inv.kernel_names_errors);
    let error = &errors[0];
    assert!(error.starts_with(
        "SELECT CASE WHEN NOT (COALESCE((t1.arguments -> 1 ->> 'type') = 'timestamp', false)"
    ));
    assert!(error.contains("\nFROM morpholog.claims t0, morpholog.claims t1\nWHERE (t0.predicate_name = 'Ask' AND t1.predicate_name = 'Terms' AND "));
    assert!(error.ends_with("\nORDER BY t0.arguments_hash, t1.arguments_hash\nLIMIT 1"));
    let required: Vec<(String, Vec<usize>)> = inv
        .required_indexes
        .iter()
        .map(|s| (s.predicate.to_string(), s.positions.clone()))
        .collect();
    assert_eq!(
        required,
        vec![
            ("Ask".to_string(), vec![0]),
            ("Good".to_string(), vec![0]),
            ("Good".to_string(), vec![1]),
            ("Terms".to_string(), vec![0]),
            ("Terms".to_string(), vec![2]),
        ]
    );
}

/// The name says what an object is expected to be, in this build's exact
/// spelling; anything else is not this build's object to reconcile.
#[test]
fn a_statistics_name_is_read_back_only_as_this_build_spells_it() {
    let read =
        |name: &str| StatisticsSpec::of_object(name, SHARED_PART, &[]).map(|spec| spec.positions);
    assert_eq!(read("morpholog_cs_vk1_p0"), Some(vec![0]));
    assert_eq!(read("morpholog_cs_vk1_p12"), Some(vec![12]));
    assert_eq!(read("morpholog_cs_vk1_p0_12"), Some(vec![0, 12]));
    for other in [
        "morpholog_cs_vk1_p03",
        "morpholog_cs_vk1_p",
        "morpholog_cs_vk1_p1x",
        "morpholog_cs_vk2_p1",
        "morpholog_cs_vk1_p-1",
        "morpholog_cs_vk1_p99999999999999999999",
        "morpholog_ci_vk1_p1",
        "morpholog_cs_vk1_p0_",
        "morpholog_cs_vk1_p1_0",
        "morpholog_cs_vk1_p1_1",
        "morpholog_cs_vk1_k32_0123456789ab",
    ] {
        assert_eq!(read(other), None, "{other}");
    }
    // The longest key names its object within PostgreSQL's 63 bytes, so
    // its positions are read from what the object covers.
    let wide = StatisticsSpec {
        positions: (100..132).collect(),
        part: SHARED_PART.to_string(),
    };
    assert!(wide.name().len() <= 63, "{}", wide.name());
    assert_eq!(read(&wide.name()), None);
    assert_eq!(
        StatisticsSpec::of_object(&wide.name(), SHARED_PART, &[wide.expression_sql()]),
        Some(wide)
    );
}

/// A consequent `or` compiles in each of its shapes, and the shapes
/// outside it refuse by variant: a conjunct after it, a call that would
/// bind a parameter through it, and an `or` anywhere but a consequent. The
/// consequent of a rule nested in a rule is the rule's own.
#[test]
fn a_consequent_or_compiles_and_its_boundary_refuses_by_variant() {
    let source = "\
program consequent_or

predicate A(x: Subject, k: Subject)
predicate B(x: Subject)
predicate C(x: Subject)
predicate Lim(x: Subject, q: Decimal)

define allowed(k):
    k = #a or k = #b

define marked(x):
    B(x) or C(x)

invariant either_record:
    A(x, _) implies (B(x) or C(x))

invariant vocabulary:
    A(x, k) implies allowed(k)

invariant branch_with_a_comparison:
    A(x, _) implies ((Lim(x, q) and q <= 10) or C(x))

invariant after_a_binding_conjunct:
    A(x, _) implies (Lim(x, q) and (B(x) or q <= 10))

invariant or_then_a_conjunct:
    A(x, _) implies ((B(x) or C(x)) and Lim(x, _))

invariant call_binding_through_an_or:
    A(x, _) implies marked(y)

invariant or_under_not:
    A(x, _) implies not (B(x) or C(x))

invariant or_in_an_antecedent:
    (B(x) or C(x)) implies A(x, _)

invariant or_in_a_nested_consequent_under_not:
    A(x, _) implies not (B(x) implies (C(x) or Lim(x, _)))

invariant or_in_a_nested_consequent:
    A(x, _) implies (B(x) implies (C(x) or Lim(x, _)))

invariant or_under_exists:
    A(x, _) implies (exists y: (Lim(x, y) and (B(x) or C(x))))
";
    let program = morpholog_surface::parse_program(source).expect("parses");
    let refused = refusals(&program);
    let by_name: std::collections::BTreeMap<&str, &CompileReason> = refused
        .iter()
        .map(|r| (r.invariant.as_str(), &r.reason))
        .collect();
    for compiled in [
        "either_record",
        "vocabulary",
        "branch_with_a_comparison",
        "after_a_binding_conjunct",
        "or_in_a_nested_consequent",
        "or_in_an_antecedent",
    ] {
        assert!(
            !by_name.contains_key(compiled),
            "{compiled} compiles: {by_name:?}"
        );
    }
    assert_eq!(
        by_name["or_then_a_conjunct"],
        &CompileReason::DisjunctionShape {
            detail: "a conjunct after an `or` in its scope"
        }
    );
    assert_eq!(
        by_name["call_binding_through_an_or"],
        &CompileReason::DisjunctionShape {
            detail: "a call whose `or` would bind a parameter"
        }
    );
    assert_eq!(
        by_name["or_under_not"],
        &CompileReason::Construct { construct: "or" }
    );
    for outside in ["or_in_a_nested_consequent_under_not", "or_under_exists"] {
        assert_eq!(
            by_name[outside],
            &CompileReason::Construct { construct: "or" },
            "{outside}"
        );
    }
}

/// The gallery's decimal and quantity arithmetic compiles; what stays
/// interpreted for arithmetic is time arithmetic, in the examples that
/// compute with dates and instants.
#[test]
fn the_gallerys_decimal_arithmetic_compiles_and_time_arithmetic_is_named() {
    let must_compile: &[(&str, &str)] = &[
        (
            "insurance_claim_settlement",
            "settlement_within_eligible_payout",
        ),
        (
            "chess_transition_invariants",
            "bishops_on_opposite_square_colors",
        ),
        ("borrowing_base", "outstanding_within_advance_limit"),
        ("margin_call_run", "call_amount_is_the_top_up"),
        ("metered_billing", "line_net_is_the_rounded_recompute"),
        ("metered_billing", "line_vat_is_the_rounded_recompute"),
        ("metered_billing", "sealed_total_is_the_sum_of_its_lines"),
        ("metered_billing", "a_credit_copy_negates_its_line"),
        (
            "operational_information",
            "decision_value_is_the_risk_given_up",
        ),
        ("residue_classes", "residue_is_an_integer_in_range"),
        ("residue_classes", "square_is_the_recompute"),
    ];
    let time_examples = [
        "laytime_demurrage",
        "covenant_reporting",
        "charging_years",
        "delivery_hour_limits",
    ];
    let mut time_refusals = 0;
    let mut checked = 0;
    for program in morpholog_examples::all_programs() {
        let refused = compile_invariants(&program.validated().expect("gallery validates"))
            .err()
            .unwrap_or_default();
        for (example, invariant) in must_compile {
            if program.name == *example {
                assert!(
                    program
                        .invariants
                        .iter()
                        .any(|i| i.name.as_str() == *invariant),
                    "{example} declares {invariant}"
                );
                assert!(
                    !refused.iter().any(|r| r.invariant.as_str() == *invariant),
                    "{example}::{invariant} compiles: {refused:?}"
                );
                checked += 1;
            }
        }
        for r in &refused {
            if r.reason
                == (CompileReason::Construct {
                    construct: "time arithmetic",
                })
            {
                time_refusals += 1;
                assert!(
                    time_examples.contains(&program.name.as_str()),
                    "{}::{} refused for time arithmetic",
                    program.name,
                    r.invariant
                );
            }
        }
    }
    assert_eq!(checked, must_compile.len(), "every named example was found");
    assert!(
        time_refusals > 0,
        "anti-vacuity: the gallery still has time arithmetic"
    );
}

/// Every operator repeats its operands' SQL a bounded number of times:
/// a chain of `min` grows its SQL linearly and compiles at the deepest
/// nesting validation allows, a chain of products, whose unit test grows
/// too, meets the budget and refuses by name, and either way compiling
/// returns at once.
#[test]
fn deeply_nested_arithmetic_compiles_within_budget_or_refuses() {
    let nested = |depth: usize, wrap: &str| {
        let mut body = "n".to_string();
        for level in 0..depth {
            body = wrap
                .replace("{b}", &body)
                .replace("{l}", &level.to_string());
        }
        format!(
            "program deep\npredicate Amount(x: Subject, n: Decimal)\ninvariant r:\n    Amount(x, n) implies {body} <= 1000\n"
        )
    };
    let started = std::time::Instant::now();
    let mins = morpholog_surface::parse_program(&nested(250, "min({b}, {l})")).expect("parses");
    let set = compiled(&mins);
    assert!(
        set.invariants[0].violation_sql(None, None).len() < 1024 * 1024,
        "a chain of min stays linear"
    );
    let products = morpholog_surface::parse_program(&nested(250, "({b}) * 2")).expect("parses");
    assert_eq!(
        refusals(&products)[0].reason,
        CompileReason::Construct {
            construct: "arithmetic too large to compile"
        }
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "compilation returned in {:?}",
        started.elapsed()
    );
}

fn sum_fragment(invariant: &str) -> morpholog_core::Program {
    morpholog_surface::parse_program(&format!(
        "program sum_fragment
predicate P(k: Subject, q: Decimal)
predicate S(k: Subject, s: Subject)
predicate Cap(k: Subject, cap: Decimal)
define open(k):
    S(k, s) and (s = #a or s = #b)
define bound_call(k, q):
    P(k, q) and open(k)
invariant under_test:
    Cap(k, cap) implies {invariant}
transformation t(k, q):
    admit P(k, q)
"
    ))
    .expect("fragment parses")
}

/// An `or` of equalities of one variable against distinct literals, the
/// shape `in` desugars to, compiles under a sum as one SQL test, since
/// its branches hold one at a time as the kernel counts them.
#[test]
fn an_exclusive_literal_or_compiles_under_a_sum() {
    let set = compiled(&sum_fragment(
        "sum(q | P(k, q) and S(k, s) and (s = #a or s = #b)) <= cap",
    ));
    let sql = set.invariants[0].violation_sql(None, None);
    assert!(sql.contains(" OR "), "{sql}");
}

/// Branches that can hold together count a witness once each in the
/// kernel: not the shape, refused as `or` is.
#[test]
fn an_overlapping_or_under_a_sum_is_refused() {
    let r = refusals(&sum_fragment(
        "sum(q | P(k, q) and (q > 0 or q < 10)) <= cap",
    ));
    assert_eq!(
        r[0].reason.to_string(),
        "`or` is outside the compiled fragment"
    );
    let r = refusals(&sum_fragment(
        "sum(q | P(k, q) and S(k, s) and (s = #a or k = #b)) <= cap",
    ));
    assert_eq!(
        r[0].reason.to_string(),
        "`or` is outside the compiled fragment"
    );
}

/// Inside a call the sum reads as a truth test, an `or` compiles; a sum
/// within that call's body counts again, so a raw `or` in that inner
/// sum's body is refused as at the top.
#[test]
fn a_raw_or_in_a_sum_body_stays_refused_inside_a_truth_call() {
    let program = morpholog_surface::parse_program(
        "program truth_call
predicate P(k: Subject, q: Decimal)
predicate S(k: Subject, s: Subject)
predicate Cap(k: Subject, cap: Decimal)
define counted(k):
    1 <= sum(q | P(k, q) and (q > 0 or q < 10))
invariant under_test:
    Cap(k, cap) implies sum(1 | S(k, _) and counted(k)) <= cap
transformation t(k, q):
    admit P(k, q)
",
    )
    .expect("fragment parses");
    let r = refusals(&program);
    assert_eq!(
        r[0].reason.to_string(),
        "`or` is outside the compiled fragment"
    );
}

/// A name every branch of an `or` binds before `implies` is one the
/// consequent may read, and the SQL test cannot pass it on: refused. A
/// name only one branch uses stays inside it and compiles.
#[test]
fn an_or_before_implies_compiles_only_where_it_passes_no_name_on() {
    let under = |condition: &str| {
        morpholog_surface::parse_program(&format!(
            "program or_before_implies
predicate Cap(k: Subject, cap: Decimal)
predicate Line(k: Subject, l: Subject)
predicate Held(l: Subject, y: Subject)
predicate Queried(l: Subject, y: Subject)
predicate Mark(l: Subject)
predicate Released(y: Subject)
define clear(l):
    {condition}
invariant capped:
    Cap(k, cap) implies sum(1 | Line(k, l) and clear(l)) <= cap
transformation t(l):
    admit Mark(l)
"
        ))
        .expect("fragment parses")
    };
    for hides in [
        "(Held(l, y) or Queried(l, y)) implies Released(y)",
        "((Mark(l) and (Held(l, y) or Queried(l, y))) or Queried(l, y)) implies Released(y)",
        "forall y in (Held(l, y) or Queried(l, y)): Released(y)",
    ] {
        assert_eq!(
            refusals(&under(hides))[0].reason,
            CompileReason::DisjunctionShape {
                detail: "an `or` before `implies` that binds a name"
            },
            "{hides}"
        );
    }
    compiled(&under("(Held(l, y) or Mark(l)) implies Queried(l, _)"));
    compiled(&under("(Mark(l) or Released(l)) implies Queried(l, _)"));
}

/// The same literal twice holds twice for one value, and the kernel
/// counts it twice: refused by name rather than rendered as one test.
#[test]
fn a_repeated_literal_in_an_or_under_a_sum_is_refused() {
    let r = refusals(&sum_fragment(
        "sum(q | P(k, q) and S(k, s) and (s = #a or s = #a)) <= cap",
    ));
    assert!(
        r[0].reason.to_string().contains("repeated"),
        "{}",
        r[0].reason
    );
}

/// A defined call under a sum with every argument bound is a truth test:
/// one projection, so one witness per outer row, as the kernel counts.
#[test]
fn a_bound_call_under_a_sum_compiles_as_a_truth_test() {
    let set = compiled(&sum_fragment("sum(q | P(k, q) and open(k)) <= cap"));
    let sql = set.invariants[0].violation_sql(None, None);
    assert!(
        sql.contains("EXISTS (SELECT 1 FROM morpholog.claims"),
        "{sql}"
    );
}

/// A call that binds has one projection per distinct binding, which a
/// join does not reproduce: still refused, by name.
#[test]
fn a_binding_call_under_a_sum_is_refused() {
    let r = refusals(&sum_fragment("sum(q | bound_call(k, q)) <= cap"));
    assert_eq!(
        r[0].reason.to_string(),
        "sum outside the compiled fragment: a defined call under a sum that binds a parameter"
    );
}

/// Which rules are asked for their extremes first: two patterns that can
/// each match many claims for a key, and one ordering between them.
#[test]
fn only_a_rule_over_two_many_sided_patterns_has_extremes() {
    for (rule, expected) in [
        ("Bid(c, x) and Ask(c, y) implies x < y", true),
        ("Bid(_, x) and Ask(_, y) implies x < y", true),
        ("forall p in (Bid(c, x) and Ask(c, y)): x < y", true),
        // A limit is one claim per key, so the pairs are no more than the bids.
        ("Bid(c, x) and Limit(c, y) implies x < y", false),
        ("Limit(c, y) and Ask(c, x) implies x < y", false),
        // The pairs differ in more than the value ordered.
        ("Bid(c, x) and Ask(c, y) and c != #a implies x < y", false),
        ("Bid(c, x) and Ask(c, y) implies x < y and y < 9", false),
        ("Bid(c, x) and Ask(c, y) implies x < y + 1", false),
        ("Bid(c, x) and Ask(c, y) implies x = y", false),
        ("Bid(c, x) implies x < 9", false),
        ("Bid(c, x) and Ask(c, x) and Ask(c, y) implies x < y", false),
    ] {
        let source = format!(
            "program p
predicate Bid(c: Subject, x: Decimal)
predicate Ask(c: Subject, y: Decimal)
predicate Limit(c: Subject, y: Decimal)
    unique by (c)
invariant ordered:
    {rule}
transformation bid(c, x):
    admit Bid(c, x)
"
        );
        let Ok(program) = morpholog_surface::parse_program(&source) else {
            panic!("does not parse: {rule}");
        };
        let set = compiled(&program);
        let (_, narrowed) = set.without_extremes();
        assert_eq!(narrowed == 1, expected, "{rule}");
    }
}

/// Two claims in a conclusion that share only the antecedent's row are
/// two `EXISTS`, so the planner never pairs every box with every entry.
#[test]
fn claims_no_condition_connects_are_separate_exists() {
    let program = morpholog_surface::parse_program(
        "program boxes
predicate Item(item: Subject, box: Subject)
predicate Box(box: Subject, place: Subject)
predicate Entered(id: Subject, by: Subject)
predicate MayEnter(who: Subject, role: Subject)

invariant an_item_is_in_a_box_and_was_entered_properly:
    Item(i, b) implies Box(b, _) and Entered(i, by) and MayEnter(by, _)

transformation put(item, box, who):
    admit Box(box, #shed)
    admit Item(item, box)
    admit Entered(item, who)
",
    )
    .expect("parses");
    let sql = compiled(&program).invariants[0].violation_sql(None, None);
    assert_eq!(
        sql,
        r#"/* morpholog compiled invariant an_item_is_in_a_box_and_was_entered_properly v1 stage1 */
SELECT 1 AS "w"
FROM morpholog.claims t0
WHERE t0.predicate_name = 'Item'
  AND NOT (EXISTS (SELECT 1 FROM morpholog.claims t1 WHERE t1.predicate_name = 'Box' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 1))) = (morpholog.claim_digest(morpholog.value_key_v1(t1.arguments -> 0)))) AND EXISTS (SELECT 1 FROM morpholog.claims t2, morpholog.claims t3 WHERE t2.predicate_name = 'Entered' AND (morpholog.claim_digest(morpholog.value_key_v1(t0.arguments -> 0))) = (morpholog.claim_digest(morpholog.value_key_v1(t2.arguments -> 0))) AND t3.predicate_name = 'MayEnter' AND (morpholog.claim_digest(morpholog.value_key_v1(t2.arguments -> 1))) = (morpholog.claim_digest(morpholog.value_key_v1(t3.arguments -> 0)))))
ORDER BY (morpholog.value_key_v1(t0.arguments -> 1))::text, (morpholog.value_key_v1(t0.arguments -> 0))::text
LIMIT 1"#
    );
}

/// An `EXISTS` is true or false and never null, and a rule asks for its
/// negation, so a null condition set beside the split must not make the
/// whole null.
#[test]
fn a_condition_beside_the_split_is_never_null() {
    let claim = |alias: &str| {
        let item = format!("morpholog.claims {alias}");
        (alias.to_string(), PredicateName::from("Box"), item)
    };
    let split = Rendered {
        from: vec![claim("t1"), claim("t2")],
        where_: ["t0.a <= 1", "t1.b", "t2.c"].map(String::from).to_vec(),
        ..Rendered::default()
    };
    assert_eq!(
        split.exists_sql(),
        "((t0.a <= 1) IS TRUE \
         AND EXISTS (SELECT 1 FROM morpholog.claims t1 WHERE t1.b) \
         AND EXISTS (SELECT 1 FROM morpholog.claims t2 WHERE t2.c))"
    );
}

/// A rule that sums for each claim of a group asks once a group where
/// nothing else of the claim is read. Every other rule asks of each claim.
#[test]
fn a_sum_is_asked_once_a_group_where_only_the_group_is_read() {
    let asked = |rule: &str| {
        let source = format!(
            "program groups
predicate Line(line: Subject, book: Subject, day: Date, size: Decimal)
    unique by (line)
predicate Cap(book: Subject, cap: Decimal)
invariant the_rule:
    {rule}
transformation add(line, book, day, size):
    admit Line(line, book, day, size)
"
        );
        let program = morpholog_surface::parse_program(&source).expect("parses");
        let set = compiled(&program);
        let rule = set
            .invariants
            .iter()
            .find(|i| i.name.as_str() == "the_rule")
            .expect("the rule compiles");
        let sql = rule.violation_sql(Some("the case"), None);
        sql.split_once("SELECT DISTINCT ON (").map(|(_, rest)| {
            // The case is held before the claims are grouped.
            let (keys, rest) = rest.split_once(") t0.arguments").expect("a key list");
            let (inside, _) = rest
                .split_once(") t0, LATERAL")
                .expect("the grouped claims");
            assert!(inside.ends_with("\n  AND (the case)"), "{sql}");
            keys.matches("t0.arguments -> ").count()
        })
    };
    let book = "sum(q | Line(_, book, _, q))";
    let day = "sum(q | Line(_, book, day, q))";
    for (rule, keys) in [
        (
            format!("Line(_, book, _, _) implies {book} <= 100"),
            Some(1),
        ),
        (
            format!("Line(_, book, day, _) implies {day} <= 100"),
            Some(2),
        ),
        (
            format!("Line(line, book, day, size) implies {book} <= 100"),
            Some(1),
        ),
        // Another field of the claim, a claim to a group, no sum.
        (
            format!("Line(_, book, _, size) implies size <= {book}"),
            None,
        ),
        (format!("Line(_, book, _, q) implies {book} <= 100"), None),
        (
            "Line(line, _, _, _) implies sum(q | Line(line, _, _, q)) <= 100".to_string(),
            None,
        ),
        ("Line(_, book, _, _) implies Cap(book, _)".to_string(), None),
        // Two claims before the arrow.
        (
            format!("Line(_, book, _, _) and Cap(book, cap) implies {book} <= cap"),
            None,
        ),
    ] {
        assert_eq!(asked(&rule), keys, "{rule}");
    }
}

/// A sum is given its case's value wherever its body is written: in the
/// total, and in the test of what the body compares. A literal of the rule
/// is never written into, whatever it says.
#[test]
fn a_sum_is_given_its_cases_value_wherever_its_body_is_written() {
    let program = sum_fragment("sum(q | P(k, q) and q > 0) <= cap");
    let set = compiled(&program);
    let inv = &set.invariants[0];
    let given = |keys: &[&str]| {
        let admitted: Vec<_> = keys
            .iter()
            .map(|k| claim_instance("P", &[subj(k), dec(1)]))
            .collect();
        let CaseFilter::Bounded(cases) = inv.case_filter(&admitted, &[]) else {
            panic!("a claim bounds the rule to its key");
        };
        let sql = inv.violation_sql(Some("the case"), Some(&cases));
        (
            sql.matches("FROM morpholog.claims t1").count(),
            sql.matches("h7").count(),
        )
    };
    let (bodies, values) = given(&["h7"]);
    assert!(bodies > 1, "the body is written {bodies} times");
    assert_eq!(values, bodies);
    assert_eq!(given(&["h7", "h8"]).1, 0, "two cases have no one value");

    let col = |alias: &str| ColRef {
        alias: alias.to_string(),
        predicate: "P".into(),
        position: 0,
        kind: PredicateArgKind::Subject,
    };
    let tie = Tie {
        sql: "(a) = (b)".to_string(),
        outer: col("t0"),
        inner: col("t1"),
    };
    let text = "'(a) = (b)' OR 'it''s (a) = (b)' OR (a) = (b) OR x";
    let cut = Query::cut(text, &[tie]);
    assert_eq!(cut.tied.len(), 1);
    assert_eq!(cut.rest, " OR x");
}
