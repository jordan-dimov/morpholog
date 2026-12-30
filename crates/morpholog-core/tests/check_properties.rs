//! Property-based robustness tests for `Program::validate`.
//!
//! Arbitrary and adversarially deep IR must always get a verdict from
//! `validate`: never a panic, an out-of-bounds index, or a blown stack.
//! That is what lets untrusted IR be validated before it is proposed.
//!
//! Generation stays small so it is cheap and shrinks well. The depth
//! guard sits far beyond what the random generator reaches, so explicit
//! deep inputs exercise it separately.
//!
//! `arb_prop` builds propositions and `arb_value_expr` builds values.
//! They recurse into each other (comparators hold values, `sum` holds a
//! proposition), each through a bounded copy of the other.

#![expect(
    clippy::unwrap_used,
    reason = "helper functions here fail fast on a broken fixture, and clippy exempts only `#[test]` functions"
)]

use morpholog_core::ir_builder::*;
use morpholog_core::{
    ArgDecl, ArithOp, Claim, CompareOp, Definition, DerivedClaim, DerivedValue, Discipline,
    IntentDecl, Invariant, LoopBinding, OrderedDomain, PredicateArgKind, PredicateDecl,
    PredicateName, Program, Prop, Stmt, SumSeed, Term, Transformation, ValidationError, Value,
    ValueExpr, Var, lower_sum_seeds,
};
use proptest::prelude::*;

// ---------- leaf generators ----------

fn arb_pred_name() -> impl Strategy<Value = PredicateName> {
    "[A-Z][a-zA-Z0-9_]{0,8}".prop_map(PredicateName::from)
}

fn arb_var_name() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_]{0,6}".prop_map(|s| s)
}

fn arb_kind() -> impl Strategy<Value = PredicateArgKind> {
    prop_oneof![
        Just(PredicateArgKind::Subject),
        Just(PredicateArgKind::Decimal),
        Just(PredicateArgKind::Date),
        Just(PredicateArgKind::Bool),
        Just(PredicateArgKind::Collection),
        Just(PredicateArgKind::Any),
    ]
}

fn arb_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        "[a-z_]{1,8}".prop_map(|s| Value::Subject(s.into())),
        "-?[0-9]{1,6}".prop_map(|s| Value::decimal(&s).unwrap()),
        Just(Value::date("2026-05-24").unwrap()),
        any::<bool>().prop_map(Value::Bool),
    ]
}

fn arb_term() -> impl Strategy<Value = Term> {
    prop_oneof![
        arb_var_name().prop_map(|s| Term::Var(s.into())),
        Just(Term::Wildcard),
        arb_value().prop_map(Term::Literal),
        Just(Term::Actor),
    ]
}

fn arb_args() -> impl Strategy<Value = Vec<Term>> {
    prop::collection::vec(arb_term(), 0..4)
}

/// The positional extraction rule, mirrored from `ir_builder`: first
/// wildcard, or out-of-range when there is none (validation refuses
/// that shape without panicking - part of the property under test).
fn first_wildcard(args: &[Term]) -> usize {
    args.iter()
        .position(|t| matches!(t, Term::Wildcard))
        .unwrap_or(args.len())
}

// ---------- value-expression generator ----------

/// Every arithmetic operator, so the value generator exercises the whole
/// `ArithOp` catalogue rather than a representative pair.
fn arb_arith_op() -> impl Strategy<Value = ArithOp> {
    prop_oneof![
        Just(ArithOp::Add),
        Just(ArithOp::Sub),
        Just(ArithOp::Mul),
        Just(ArithOp::Div),
    ]
}

/// A bounded value expression. `Sum` ranges over a leaf-only
/// proposition so the recursion with `arb_prop` stays bounded.
fn arb_value_expr() -> impl Strategy<Value = ValueExpr> {
    let leaf = prop_oneof![
        arb_term().prop_map(ValueExpr::Term),
        (arb_pred_name(), arb_args()).prop_map(|(predicate, args)| {
            let extract = first_wildcard(&args);
            ValueExpr::ValueOf {
                predicate,
                args,
                extract,
                default: None,
            }
        }),
    ];
    leaf.prop_recursive(4, 32, 4, |inner| {
        prop_oneof![
            (arb_arith_op(), inner.clone(), inner.clone()).prop_map(|(op, l, r)| {
                ValueExpr::Arith {
                    op,
                    left: Box::new(l),
                    right: Box::new(r),
                }
            }),
            (arb_term(), arb_prop_leaf()).prop_map(|(value, body)| ValueExpr::Sum {
                value: Box::new(ValueExpr::Term(value)),
                body: Box::new(body),
                seed: SumSeed::default(),
            }),
            (arb_pred_name(), arb_args(), inner).prop_map(|(predicate, args, default)| {
                let extract = first_wildcard(&args);
                ValueExpr::ValueOf {
                    predicate,
                    args,
                    extract,
                    default: Some(Box::new(default)),
                }
            }),
        ]
    })
}

/// A leaf-only proposition, used as the body of a `sum` inside the value
/// generator to keep the mutual recursion bounded.
fn arb_prop_leaf() -> impl Strategy<Value = Prop> {
    prop_oneof![
        (arb_pred_name(), arb_args()).prop_map(|(predicate, args)| Prop::Claim { predicate, args }),
        (arb_term(), arb_term()).prop_map(|(a, b)| Prop::In(a, ValueExpr::Term(b))),
    ]
}

// ---------- recursive proposition generator ----------

fn arb_prop() -> impl Strategy<Value = Prop> {
    let leaf = prop_oneof![
        (arb_pred_name(), arb_args()).prop_map(|(predicate, args)| Prop::Claim { predicate, args }),
        (arb_value_expr(), arb_value_expr()).prop_map(|(a, b)| Prop::Neq(Box::new(a), Box::new(b))),
        (arb_term(), arb_term()).prop_map(|(a, b)| Prop::In(a, ValueExpr::Term(b))),
        // Calls into the fixed definition table `arb_program` carries;
        // arity is deliberately unconstrained (validate must refuse a
        // mismatch, never panic on one).
        arb_args().prop_map(|args| Prop::Defined {
            name: "fuzz_defined".into(),
            args,
        }),
    ];
    // depth 4, ~32 total nodes, up to 4 children per collection node.
    leaf.prop_recursive(4, 32, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 1..4).prop_map(Prop::And),
            prop::collection::vec(inner.clone(), 1..4).prop_map(Prop::Or),
            inner.clone().prop_map(|e| Prop::Not(Box::new(e))),
            inner.clone().prop_map(|e| Prop::Pre(Box::new(e))),
            (inner.clone(), inner.clone()).prop_map(|(l, r)| Prop::Implies {
                left: Box::new(l),
                right: Box::new(r),
            }),
            (inner.clone(), inner.clone()).prop_map(|(l, r)| Prop::Xor(Box::new(l), Box::new(r))),
            (arb_value_expr(), arb_value_expr())
                .prop_map(|(l, r)| Prop::Eq(Box::new(l), Box::new(r))),
            (arb_value_expr(), arb_value_expr()).prop_map(|(l, r)| Prop::Compare {
                op: CompareOp::Le,
                domain: OrderedDomain::Decimal,
                left: Box::new(l),
                right: Box::new(r),
            }),
            (arb_value_expr(), arb_value_expr()).prop_map(|(l, r)| Prop::Compare {
                op: CompareOp::Le,
                domain: OrderedDomain::Date,
                left: Box::new(l),
                right: Box::new(r),
            }),
            (arb_var_name(), inner.clone()).prop_map(|(binding, body)| Prop::Exists {
                binding: binding.into(),
                body: Box::new(body),
            }),
            (arb_var_name(), inner.clone(), inner).prop_map(|(binding, source, body)| {
                Prop::Forall {
                    binding: binding.into(),
                    source: Box::new(source),
                    body: Box::new(body),
                }
            }),
        ]
    })
}

// ---------- recursive statement generator ----------

fn arb_rule_name() -> impl Strategy<Value = Option<morpholog_core::RuleName>> {
    prop_oneof![
        Just(None),
        arb_var_name().prop_map(|n| Some(morpholog_core::RuleName::from(n))),
    ]
}

fn arb_stmt() -> impl Strategy<Value = Stmt> {
    let leaf = prop_oneof![
        // Named and unnamed both generated, so a walker that mishandles
        // the named shape is exercised rather than assumed correct.
        (arb_prop(), arb_rule_name()).prop_map(|(prop, name)| Stmt::Require { prop, name }),
        (arb_prop(), arb_rule_name()).prop_map(|(prop, name)| Stmt::BindOne { prop, name }),
        (arb_var_name(), arb_value_expr()).prop_map(|(name, value)| Stmt::Let {
            name: name.into(),
            value
        }),
        arb_var_name().prop_map(|name| Stmt::LetNewSubject { name: name.into() }),
        (arb_pred_name(), arb_args())
            .prop_map(|(predicate, args)| Stmt::Assert(Claim { predicate, args })),
        (arb_pred_name(), arb_args())
            .prop_map(|(predicate, args)| Stmt::Retract { predicate, args }),
        (arb_pred_name(), arb_args()).prop_map(|(name, args)| emit(name.as_str(), args)),
    ];
    // `for` is the only statement that nests statements.
    leaf.prop_recursive(3, 16, 3, |inner| {
        (
            arb_var_name(),
            arb_value_expr(),
            prop::collection::vec(inner, 1..3),
        )
            .prop_map(|(binding, collection, body)| Stmt::For {
                binding: LoopBinding::Item(binding.into()),
                collection,
                body,
            })
    })
}

// ---------- programme generator ----------

fn arb_arg_decl() -> impl Strategy<Value = ArgDecl> {
    (arb_var_name(), arb_kind()).prop_map(|(name, kind)| ArgDecl { name, kind })
}

fn arb_decl_args() -> impl Strategy<Value = Vec<ArgDecl>> {
    prop::collection::vec(arb_arg_decl(), 0..4)
}

fn arb_pred_decl() -> impl Strategy<Value = PredicateDecl> {
    (arb_pred_name(), arb_decl_args()).prop_map(|(name, args)| PredicateDecl {
        name,
        args,
        disciplines: Vec::new(),
    })
}

fn arb_intent_decl() -> impl Strategy<Value = IntentDecl> {
    (arb_pred_name(), arb_decl_args()).prop_map(|(name, args)| IntentDecl {
        name: name.as_str().into(),
        args,
    })
}

fn arb_invariant() -> impl Strategy<Value = Invariant> {
    (arb_pred_name(), arb_prop()).prop_map(|(name, body)| invariant(name.as_str(), body))
}

fn arb_transformation() -> impl Strategy<Value = Transformation> {
    (
        arb_pred_name(),
        prop::collection::vec(arb_var_name(), 0..4),
        prop::collection::vec(arb_stmt(), 0..4),
    )
        .prop_map(|(name, parameters, body)| {
            transformation(
                name.as_str(),
                parameters.into_iter().map(Var::from).collect(),
                body,
            )
        })
}

fn arb_derived_claim() -> impl Strategy<Value = DerivedClaim> {
    (
        arb_pred_name(),
        prop::collection::vec(arb_var_name(), 0..3),
        prop::collection::vec((arb_var_name(), arb_value_expr()), 0..3),
        arb_prop(),
    )
        .prop_map(|(predicate, keys, values, domain)| DerivedClaim {
            predicate,
            keys: keys.into_iter().map(Var::from).collect(),
            values: values
                .into_iter()
                .map(|(name, expr)| DerivedValue { name, expr })
                .collect(),
            domain,
        })
}

/// The one definition every generated `Prop::Defined` call names, so
/// resolution succeeds and the walkers descend a real body; whether a
/// particular call's ARITY matches is left to the generator's whim -
/// validate must refuse a mismatch, never panic on one.
fn fuzz_definition() -> Definition {
    Definition {
        origin: morpholog_core::DefinitionOrigin::Authored,
        name: "fuzz_defined".into(),
        parameters: vec![Var::from("fx"), Var::from("fy")],
        body: morpholog_core::DefinitionBody::Prop(Prop::Claim {
            predicate: "FuzzInner".into(),
            args: vec![Term::Var(Var::from("fx")), Term::Var(Var::from("fy"))],
        }),
    }
}

fn arb_program() -> impl Strategy<Value = Program> {
    (
        prop::collection::vec(arb_pred_decl(), 0..4),
        prop::collection::vec(arb_intent_decl(), 0..3),
        prop::collection::vec(arb_invariant(), 0..3),
        prop::collection::vec(arb_transformation(), 0..3),
        prop::collection::vec(arb_derived_claim(), 0..2),
    )
        .prop_map(
            |(predicates, intents, invariants, transformations, derived_claims)| {
                let mut p = program("fuzz")
                    .predicates(predicates)
                    .intents(intents)
                    .invariants(invariants)
                    .transformations(transformations)
                    .derived_claims(derived_claims)
                    .build();
                p.definitions.push(fuzz_definition());
                p
            },
        )
}

proptest! {
    /// `validate` returns a verdict on any IR we can build. Most generated
    /// programmes are malformed and give `Err`; the property is only that
    /// the call returns.
    #[test]
    fn validate_returns_on_arbitrary_programmes(p in arb_program()) {
        let _ = p.validate();
    }

    /// `validate` is deterministic: the same programme gives the same
    /// verdict, errors in the same order, every time (no HashMap order
    /// leaking through).
    #[test]
    fn validate_is_deterministic(p in arb_program()) {
        prop_assert_eq!(p.validate(), p.validate());
    }

    /// Lowering stamps what the checker expects, on any IR: after it,
    /// validation never finds an unfaithful seed, whatever else it finds.
    #[test]
    fn lowered_seeds_are_always_faithful(p in arb_program()) {
        let mut lowered = p;
        lower_sum_seeds(&mut lowered);
        if let Err(errors) = lowered.validate() {
            for error in errors {
                prop_assert!(
                    !matches!(error, ValidationError::SumSeedNotFaithful { .. }),
                    "lowering left an unfaithful seed: {error}"
                );
            }
        }
    }
}

/// Wrap `leaf` in `depth` copies of the proposition node chosen by `node`,
/// to reach every recursive arm of the depth measure on `Prop`: `Not`,
/// `Pre`, `Exists`, `And`, `Or`, `Implies`, `Xor` and `Forall`. The depth
/// guard runs before anything looks at the filler operands.
fn nest_prop(node: usize, depth: usize, leaf: Prop) -> Prop {
    let mut e = leaf;
    for _ in 0..depth {
        e = match node {
            0 => Prop::Not(Box::new(e)),
            1 => Prop::Pre(Box::new(e)),
            2 => Prop::And(vec![e]),
            3 => Prop::Or(vec![e]),
            4 => Prop::Implies {
                left: Box::new(e),
                right: Box::new(Prop::Claim {
                    predicate: "A".into(),
                    args: vec![],
                }),
            },
            5 => Prop::Exists {
                binding: "x".into(),
                body: Box::new(e),
            },
            6 => Prop::Xor(
                Box::new(e),
                Box::new(Prop::Claim {
                    predicate: "A".into(),
                    args: vec![],
                }),
            ),
            _ => Prop::Forall {
                binding: "x".into(),
                source: Box::new(Prop::Claim {
                    predicate: "A".into(),
                    args: vec![],
                }),
                body: Box::new(e),
            },
        };
    }
    e
}

/// Wrap a leaf value in `depth` copies of one value node (`Add`, `Sub`,
/// `ValueOf` through its `default`, or an extremum's target), inside a comparator so the
/// validator sees a proposition.
fn nest_value(node: usize, depth: usize) -> Prop {
    let filler = || Box::new(ValueExpr::Term(Term::Wildcard));
    let mut e = ValueExpr::Term(Term::Wildcard);
    for _ in 0..depth {
        e = match node {
            0 => ValueExpr::Arith {
                op: ArithOp::Add,
                left: Box::new(e),
                right: filler(),
            },
            1 => ValueExpr::Arith {
                op: ArithOp::Sub,
                left: Box::new(e),
                right: filler(),
            },
            2 => ValueExpr::ValueOf {
                predicate: "P".into(),
                args: vec![],
                extract: 0,
                default: Some(Box::new(e)),
            },
            _ => ValueExpr::Extremum {
                op: morpholog_core::ExtremumOp::Max,
                value: Box::new(e),
                body: Box::new(Prop::Claim {
                    predicate: "P".into(),
                    args: vec![],
                }),
            },
        };
    }
    Prop::Compare {
        op: CompareOp::Le,
        domain: OrderedDomain::Decimal,
        left: Box::new(e),
        right: filler(),
    }
}

#[test]
fn deeply_nested_propositions_are_rejected_not_overflowed() {
    // Each recursive proposition arm, nested far past any limit, comes
    // back as NestingTooDeep, not a blown stack. The depth guard runs
    // first, so nothing else is reported.
    const DEPTH: usize = 1024;
    for node in 0..8 {
        let body = nest_prop(
            node,
            DEPTH,
            Prop::Claim {
                predicate: "A".into(),
                args: vec![],
            },
        );
        let p = program("deep")
            .invariants(vec![invariant("i", body)])
            .build();
        let errs = p.validate().expect_err("deep nesting must be rejected");
        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::NestingTooDeep { .. })),
            "node {node}: expected NestingTooDeep, got {errs:?}"
        );
    }
}

#[test]
fn deeply_nested_value_expressions_are_rejected_not_overflowed() {
    // The value arms, nested the same way, also come back as a depth refusal.
    const DEPTH: usize = 1024;
    for node in 0..4 {
        let body = nest_value(node, DEPTH);
        let p = program("deep")
            .invariants(vec![invariant("i", body)])
            .build();
        let errs = p
            .validate()
            .expect_err("deep value nesting must be rejected");
        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::NestingTooDeep { .. })),
            "node {node}: expected NestingTooDeep, got {errs:?}"
        );
    }
}

#[test]
fn deeply_nested_for_statements_are_rejected_not_overflowed() {
    // Statement nesting is the other recursion dimension the guard
    // covers; `for` is the only statement that nests statements.
    const DEPTH: usize = 1024;
    let mut body = vec![Stmt::Assert(Claim {
        predicate: "A".into(),
        args: vec![],
    })];
    for _ in 0..DEPTH {
        body = vec![Stmt::For {
            binding: LoopBinding::Item("x".into()),
            collection: ValueExpr::Term(Term::Var("c".into())),
            body,
        }];
    }
    let p = program("deep")
        .transformations(vec![transformation("t", vec!["c".into()], body)])
        .build();
    let errs = p.validate().expect_err("deep for-nesting must be rejected");
    assert!(
        errs.iter()
            .any(|e| matches!(e, ValidationError::NestingTooDeep { .. })),
        "expected NestingTooDeep, got {errs:?}"
    );
}

/// A body nested deep enough to overflow the test's fixed stack is
/// refused before anything walks it without a cap: the cycle search over
/// definitions, the checks reported beside a cycle (the append-only
/// retract ban walks every `for`), or the depth measure itself on `xor`,
/// whose lowering copies its operands. The fixed stack keeps the verdict
/// independent of the platform's, and every programme is leaked before
/// validation because dropping one is itself recursive.
#[test]
fn a_body_too_deep_for_any_stack_is_refused_before_it_is_walked() {
    const HOSTILE: usize = 200_000;
    let leaf = || Prop::Claim {
        predicate: "A".into(),
        args: vec![],
    };
    let deep_xor = || Prop::Xor(Box::new(nest_prop(0, HOSTILE, leaf())), Box::new(leaf()));
    let leak = |p: Program| -> &'static Program { Box::leak(Box::new(p)) };
    let mut deep_for = vec![Stmt::Assert(Claim {
        predicate: "A".into(),
        args: vec![],
    })];
    for _ in 0..HOSTILE {
        deep_for = vec![Stmt::For {
            binding: LoopBinding::Item("x".into()),
            collection: ValueExpr::Term(Term::Var("c".into())),
            body: deep_for,
        }];
    }
    let cases = [
        (
            "definition `d`",
            leak(
                program("deep")
                    .definitions(vec![definition("d", vec![], nest_prop(0, HOSTILE, leaf()))])
                    .build(),
            ),
        ),
        (
            "definition `d`",
            leak(
                program("deep")
                    .definitions(vec![definition("d", vec![], deep_xor())])
                    .build(),
            ),
        ),
        (
            "invariant `i`",
            leak(
                program("deep")
                    .invariants(vec![invariant("i", deep_xor())])
                    .build(),
            ),
        ),
        (
            "transformation `t`",
            leak(
                program("deep")
                    .predicates(vec![
                        predicate("A")
                            .disciplines(vec![Discipline::AppendOnly])
                            .build(),
                    ])
                    .definitions(vec![
                        definition("f", vec![], defined("g", vec![])),
                        definition("g", vec![], defined("f", vec![])),
                    ])
                    .transformations(vec![transformation("t", vec!["c".into()], deep_for)])
                    .build(),
            ),
        ),
    ];
    for (context, p) in cases {
        let errs = std::thread::Builder::new()
            .stack_size(4 << 20)
            .spawn(move || p.validate().expect_err("hostile nesting must be refused"))
            .unwrap()
            .join()
            .unwrap();
        let messages: Vec<String> = errs.iter().map(ToString::to_string).collect();
        assert!(
            matches!(errs.as_slice(), [ValidationError::NestingTooDeep { .. }])
                && messages[0].contains(context),
            "expected one depth refusal for {context}, got {messages:?}"
        );
    }
}

/// Local depth is refused before cycles are looked for, because the
/// cycle search would walk the too-deep body: a cyclic programme with a
/// body nested past the limit gets the depth refusal, not the cycle.
#[test]
fn a_definition_too_deep_on_its_own_is_refused_before_cycles_are_searched() {
    let p = program("deep_cycle")
        .definitions(vec![
            definition("f", vec![], nest_prop(0, 1024, defined("g", vec![]))),
            definition("g", vec![], defined("f", vec![])),
        ])
        .build();
    let errs = p.validate().expect_err("a too-deep body must be refused");
    let messages: Vec<String> = errs.iter().map(ToString::to_string).collect();
    assert!(
        matches!(errs.as_slice(), [ValidationError::NestingTooDeep { .. }])
            && messages[0].contains("definition `f`"),
        "expected only f's depth refusal, got {messages:?}"
    );
}
