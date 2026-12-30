//! The canonical encoding, the bytes `sha256:` names, pinned over one
//! carrier programme built directly as IR. Built after parsing, so a parser
//! change cannot move it and an example edit cannot excuse it: if this
//! fails, the encoder changed what an existing programme hashes to. That is
//! never re-pinned quietly: a new construct may only add rendering for
//! itself, and anything else moves `CANONICAL_ENCODING` on purpose.

use crate::format::{canonical_hash, canonical_preimage};
use crate::ir::{
    ArgDecl, ArithOp, CompareOp, DefinitionOrigin, DerivedClaim, DerivedValue, Discipline,
    ExtremumOp, IntentDecl, OrderedDomain, PredicateArgKind, Program, Prop, SumSeed, Unit,
    ValueExpr,
};
use crate::ir_builder::*;

const PREIMAGE: &str = include_str!("../../tests/golden/canonical_encoding.txt");
const HASH: &str = "sha256:e4548c1559d838cbe16de27e6d52e85ff8cc7db2d92b944bc6d40b4cb4726811";

fn compare(op: CompareOp, domain: OrderedDomain, l: ValueExpr, r: ValueExpr) -> Prop {
    Prop::Compare {
        op,
        domain,
        left: Box::new(l),
        right: Box::new(r),
    }
}

fn arith(op: ArithOp, l: ValueExpr, r: ValueExpr) -> ValueExpr {
    ValueExpr::Arith {
        op,
        left: Box::new(l),
        right: Box::new(r),
    }
}

fn v(name: &str) -> ValueExpr {
    term(var(name))
}

/// Every declaration kind, discipline, proposition, value, builtin,
/// operator, ordered domain, sum seed, statement and literal the IR had
/// when the encoding was pinned. A later construct adds its own carrier.
fn encoding_carrier() -> Program {
    let predicates = vec![
        predicate("Account")
            .subject("id")
            .decimal("balance")
            .disciplines(vec![Discipline::UniqueBy {
                fields: vec!["id".to_string()],
            }])
            .build(),
        predicate("Entry")
            .subject("id")
            .date("on")
            .disciplines(vec![Discipline::AppendOnly])
            .build(),
        predicate("Ping")
            .subject("id")
            .timestamp("at")
            .duration("gap")
            .build(),
        predicate("Charge")
            .subject("id")
            .quantity("amount", "USD")
            .build(),
        predicate("Rate")
            .subject("id")
            .decimal("rate")
            .disciplines(vec![
                Discipline::CurrentPointerBy {
                    fields: vec!["id".to_string()],
                },
                Discipline::SupersededVia {
                    lineage: "Supersedes".into(),
                },
            ])
            .build(),
        predicate("Supersedes")
            .subject("successor")
            .subject("prior")
            .build(),
        predicate("Window")
            .subject("id")
            .date("from")
            .decimal("value")
            .disciplines(vec![Discipline::EffectiveBy {
                keys: vec!["id".to_string()],
                on: "from".to_string(),
                partial: true,
            }])
            .build(),
        predicate("Tariff")
            .subject("id")
            .date("from")
            .decimal("value")
            .disciplines(vec![Discipline::EffectiveBy {
                keys: vec!["id".to_string()],
                on: "from".to_string(),
                partial: false,
            }])
            .build(),
        predicate("Flag").subject("id").boolean("ok").build(),
        predicate("Bag")
            .subject("id")
            .collection("items")
            .any("tag")
            .build(),
        predicate("Total").subject("id").decimal("sum").build(),
    ];
    let intents = vec![IntentDecl {
        name: "Notify".into(),
        args: vec![
            ArgDecl {
                name: "id".to_string(),
                kind: PredicateArgKind::Subject,
            },
            ArgDecl {
                name: "amount".to_string(),
                kind: PredicateArgKind::Decimal,
            },
        ],
    }];
    let definitions = vec![crate::ir::Definition {
        origin: DefinitionOrigin::default(),
        ..definition(
            "funded",
            vec!["a".into()],
            exists(
                "b",
                and(vec![
                    claim("Account", vec![var("a"), var("b")]),
                    le(term(dec("0")), v("b")),
                ]),
            ),
        )
    }];
    let derived = vec![DerivedClaim {
        predicate: "Total".into(),
        keys: vec!["id".into()],
        values: vec![DerivedValue {
            name: "sum".to_string(),
            expr: sum(var("x"), claim("Account", vec![var("id"), var("x")])),
        }],
        domain: claim("Account", vec![var("id"), wildcard()]),
    }];
    let propositions = invariant(
        "propositions",
        and(vec![
            or(vec![
                claim("Flag", vec![var("f"), wildcard()]),
                not(claim("Entry", vec![var("f"), wildcard()])),
            ]),
            implies(
                claim("Account", vec![var("a"), var("n")]),
                forall(
                    "e",
                    claim("Entry", vec![var("e"), wildcard()]),
                    xor(
                        exists("p", claim("Ping", vec![var("p"), wildcard(), wildcard()])),
                        pre(claim("Rate", vec![var("a"), wildcard()])),
                    ),
                ),
            ),
            eq(v("n"), term(dec("1.50"))),
            neq(var("n"), dec("-2")),
            in_(var("a"), var("bag")),
            defined("funded", vec![var("a")]),
        ]),
    );
    let mut total = invariant(
        "tariffs",
        forall(
            "t",
            claim("Account", vec![var("t"), wildcard()]),
            exists("d", claim("Tariff", vec![var("t"), var("d"), wildcard()])),
        ),
    );
    total.totality_for = Some("Tariff".into());
    let orderings = invariant(
        "orderings",
        and(vec![
            compare(
                CompareOp::Le,
                OrderedDomain::Decimal,
                v("x"),
                term(dec("10")),
            ),
            compare(
                CompareOp::Lt,
                OrderedDomain::Date,
                v("d"),
                term(date("2026-04-01")),
            ),
            compare(
                CompareOp::Ge,
                OrderedDomain::Timestamp,
                v("t"),
                term(timestamp("2026-04-01T00:00:00Z")),
            ),
            compare(
                CompareOp::Gt,
                OrderedDomain::Duration,
                v("g"),
                term(duration("PT1H")),
            ),
        ]),
    );
    let values = invariant(
        "values",
        and(vec![
            eq(
                arith(ArithOp::Add, v("x"), arith(ArithOp::Sub, v("y"), v("z"))),
                arith(
                    ArithOp::Mul,
                    arith(ArithOp::Div, v("x"), v("y")),
                    arith(ArithOp::Mod, v("y"), term(dec("2"))),
                ),
            ),
            eq(
                ValueExpr::Sum {
                    value: Box::new(v("g")),
                    body: Box::new(claim("Ping", vec![wildcard(), wildcard(), var("g")])),
                    seed: SumSeed::Duration,
                },
                ValueExpr::Sum {
                    value: Box::new(v("q")),
                    body: Box::new(claim("Charge", vec![wildcard(), var("q")])),
                    seed: SumSeed::Quantity(Unit::from("USD".to_string())),
                },
            ),
            eq(
                ValueExpr::Extremum {
                    op: ExtremumOp::Max,
                    value: Box::new(ValueExpr::Term(var("n"))),
                    body: Box::new(claim("Account", vec![wildcard(), var("n")])),
                },
                ValueExpr::Extremum {
                    op: ExtremumOp::Min,
                    value: Box::new(ValueExpr::Term(var("n"))),
                    body: Box::new(claim("Account", vec![wildcard(), var("n")])),
                },
            ),
            eq(
                value_of("Account", vec![subj("acct"), wildcard()]),
                value_of_with_default("Rate", vec![var("a"), wildcard()], term(dec("0"))),
            ),
            eq(
                value_of_extracting("Window", vec![var("a"), wildcard(), wildcard()], 2),
                cond(
                    claim("Flag", vec![var("a"), wildcard()]),
                    abs(v("x")),
                    round(v("x"), term(dec("0.01"))),
                ),
            ),
            eq(
                period_index(term(date("2026-04-01")), term(span("P1Y")), v("d")),
                min(v("x"), max(v("y"), v("z"))),
            ),
            eq(
                period_start_of(term(date("2026-04-01")), term(span("P3M")), v("i")),
                term(qty("12.5", "USD")),
            ),
        ]),
    );
    let statements = transformation(
        "statements",
        params(&["id", "items", "amount"]),
        vec![
            require(claim("Account", vec![var("id"), wildcard()])),
            require_named("authorised", claim("Flag", vec![actor(), wildcard()])),
            bind_one(claim("Rate", vec![var("id"), var("rate")])),
            bind_one_named(
                "current",
                claim("Window", vec![var("id"), var("from"), var("value")]),
            ),
            let_("next", arith(ArithOp::Add, v("rate"), v("amount"))),
            let_new_subject("fresh"),
            assert_("Account", vec![var("fresh"), var("next")]),
            retract("Flag", vec![var("id"), wildcard()]),
            for_(
                "item",
                v("items"),
                vec![
                    assert_("Bag", vec![var("item"), var("items"), subj("tagged")]),
                    for_(
                        "inner",
                        v("items"),
                        vec![emit("Notify", vec![var("inner"), var("amount")])],
                    ),
                ],
            ),
            emit("Notify", vec![var("id"), var("amount")]),
        ],
    );
    let mut program = program("encoding_carrier")
        .predicates(predicates)
        .intents(intents)
        .definitions(definitions)
        .invariants(vec![propositions, total, orderings, values])
        .transformations(vec![statements])
        .derived_claims(derived)
        .build();
    crate::disciplines::lower_disciplines(&mut program);
    program
}

#[test]
fn the_canonical_encoding_is_pinned() {
    let program = encoding_carrier();
    let preimage = canonical_preimage(&program);
    assert_eq!(
        preimage, PREIMAGE,
        "the canonical encoding of an existing programme changed, which moves every \
         committed model hash. A new construct may only add rendering for itself; \
         anything else moves CANONICAL_ENCODING and is retired deliberately."
    );
    assert_eq!(canonical_hash(&program), HASH);
}

fn fees(value: ValueExpr, binder: &str, seed: SumSeed) -> ValueExpr {
    ValueExpr::Sum {
        value: Box::new(value),
        body: Box::new(claim("Fee", vec![var(binder), var("x")])),
        seed,
    }
}

fn capped(total: ValueExpr) -> Program {
    program("seeds")
        .predicates(vec![
            predicate("Fee").subject("id").decimal("amount").build(),
        ])
        .invariants(vec![invariant("capped", le(total, term(dec("100"))))])
        .build()
}

/// The hash leaves seeds out, so a seed the declarations do not give
/// would change what an empty sum returns under the same hash. A target
/// lowering cannot type directly (`abs`, a nested sum) gets the decimal
/// default, never the seed it arrived with.
#[test]
fn a_sum_seed_the_declarations_do_not_give_is_refused() {
    use SumSeed::{Decimal, Duration};
    let cases = [
        (
            "a variable",
            fees(v("x"), "id", Decimal),
            fees(v("x"), "id", Duration),
        ),
        (
            "abs",
            fees(abs(v("x")), "id", Decimal),
            fees(abs(v("x")), "id", Duration),
        ),
        (
            "the outer of nested sums",
            fees(fees(v("x"), "inner", Decimal), "id", Decimal),
            fees(fees(v("x"), "inner", Decimal), "id", Duration),
        ),
        (
            "the inner of nested sums",
            fees(fees(v("x"), "inner", Decimal), "id", Decimal),
            fees(fees(v("x"), "inner", Duration), "id", Decimal),
        ),
    ];
    for (case, faithful, forged) in cases {
        let (faithful, forged) = (capped(faithful), capped(forged));
        assert_eq!(canonical_hash(&faithful), canonical_hash(&forged), "{case}");
        faithful
            .validate()
            .unwrap_or_else(|e| panic!("{case}: a decimal sum needs no lowering: {e:?}"));
        let errors = forged
            .validate()
            .expect_err(&format!("{case}: the forged seed is refused"));
        assert!(
            errors.iter().any(|e| matches!(
                e,
                crate::ValidationError::SumSeedNotFaithful {
                    context: crate::ValidationContext::Invariant { name },
                    ..
                } if name == "capped"
            )),
            "{case}: expected SumSeedNotFaithful naming `capped`, got {errors:?}"
        );
    }
}

/// No source can write a version but 1, and the hash does not carry one,
/// so another version would name a different rule under the same hash.
#[test]
fn an_invariant_version_other_than_1_is_refused() {
    let current = capped(fees(v("x"), "id", SumSeed::Decimal));
    let mut versioned = current.clone();
    versioned.invariants[0].version = 2;
    assert_eq!(canonical_hash(&current), canonical_hash(&versioned));

    current.validate().expect("version 1 validates");
    let errors = versioned.validate().expect_err("version 2 is refused");
    assert!(
        errors.iter().any(|e| matches!(
            e,
            crate::ValidationError::InvariantVersionNotOne {
                version: 2,
                context: crate::ValidationContext::Invariant { name },
            } if name == "capped"
        )),
        "expected InvariantVersionNotOne naming `capped`, got {errors:?}"
    );
}

/// The encoding of a construct added after the carrier above was pinned
/// gets its own carrier, so the first never moves: a `periods` grid
/// behind its window gate, ranged by `forall` and `sum`.
fn periods_carrier() -> Program {
    let gate = require(duration_le(
        sub(v("until"), v("from")),
        term(duration("PT744H")),
    ));
    let grid = let_(
        "hours",
        periods(v("from"), v("until"), term(duration("PT1H"))),
    );
    let whole = require(eq(
        sum(term(dec("1")), in_(var("h"), var("hours"))),
        term(dec("24")),
    ));
    let each = require(forall(
        "h",
        in_(var("h"), var("hours")),
        timestamp_le(v("from"), v("h")),
    ));
    program("periods_carrier")
        .predicates(vec![
            predicate("Window")
                .subject("id")
                .timestamp("from")
                .timestamp("until")
                .build(),
        ])
        .transformations(vec![transformation(
            "open",
            params(&["id", "from", "until"]),
            vec![
                gate,
                grid,
                whole,
                each,
                assert_("Window", vec![var("id"), var("from"), var("until")]),
            ],
        )])
        .build()
}

/// A digest over a literal, variables and a figure, in a rule and a gate.
fn digest_carrier() -> Program {
    use crate::ir::{Builtin, Subject, Term, Value};
    let protocol = || {
        term(Term::Literal(Value::Subject(Subject::from(
            "sealed_bid_v1",
        ))))
    };
    program("digest_carrier")
        .predicates(vec![
            predicate("Sealed")
                .subject("lot")
                .subject("bidder")
                .subject("commitment")
                .build(),
            predicate("Bid")
                .subject("lot")
                .subject("bidder")
                .decimal("amount")
                .subject("salt")
                .build(),
        ])
        .invariants(vec![invariant(
            "a_revealed_bid_hashes_to_its_commitment",
            implies(
                and(vec![
                    claim(
                        "Bid",
                        vec![var("lot"), var("bidder"), var("amount"), var("salt")],
                    ),
                    claim("Sealed", vec![var("lot"), var("bidder"), var("commitment")]),
                ]),
                eq(
                    call(
                        Builtin::Digest,
                        vec![protocol(), v("lot"), v("bidder"), v("amount"), v("salt")],
                    ),
                    v("commitment"),
                ),
            ),
        )])
        .transformations(vec![transformation(
            "reveal",
            params(&["lot", "amount", "salt", "commitment"]),
            vec![
                require(eq(
                    call(Builtin::Digest, vec![v("amount"), v("salt")]),
                    v("commitment"),
                )),
                assert_("Bid", vec![var("lot"), actor(), var("amount"), var("salt")]),
            ],
        )])
        .build()
}

const DIGEST_PREIMAGE: &str = "program digest_carrier\n\npredicate Sealed(lot: Subject, bidder: Subject, commitment: Subject)\npredicate Bid(lot: Subject, bidder: Subject, amount: Decimal, salt: Subject)\n\ninvariant a_revealed_bid_hashes_to_its_commitment:\n  (Bid(lot, bidder, amount, salt) and Sealed(lot, bidder, commitment)) implies (digest(#sealed_bid_v1, lot, bidder, amount, salt) = commitment)\n\ntransformation reveal(lot, amount, salt, commitment):\n  require digest(amount, salt) = commitment\n  admit Bid(lot, actor, amount, salt)\n";
const DIGEST_HASH: &str = "sha256:17e83e3d1d876488f52a4e7c622c96328fc59984cfe814d056703c7101427831";

#[test]
fn the_digest_encoding_is_pinned() {
    let program = digest_carrier();
    program.validate().expect("the digest carrier validates");
    assert_eq!(canonical_preimage(&program), DIGEST_PREIMAGE);
    assert_eq!(canonical_hash(&program), DIGEST_HASH);
}

const PERIODS_PREIMAGE: &str = "program periods_carrier\n\npredicate Window(id: Subject, from: Timestamp, until: Timestamp)\n\ntransformation open(id, from, until):\n  require (until - from) no_longer_than duration(PT744H)\n  let hours = periods(from, until, duration(PT1H))\n  require sum(1 | h in hours) = 24\n  require forall h in hours: from at_or_before h\n  admit Window(id, from, until)\n";
const PERIODS_HASH: &str =
    "sha256:185cf4fc11a41b81678aa641402930ed1dc568691c56705ce7fd0b8df557940a";

#[test]
fn the_periods_encoding_is_pinned() {
    let program = periods_carrier();
    program.validate().expect("the carrier validates");
    assert_eq!(canonical_preimage(&program), PERIODS_PREIMAGE);
    assert_eq!(canonical_hash(&program), PERIODS_HASH);
}
