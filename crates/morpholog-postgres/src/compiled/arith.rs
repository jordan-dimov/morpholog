//! Decimal and quantity arithmetic, and the builtins over them, rendered
//! as SQL that computes the kernel's value. Each value is an amount and a
//! unit read from the stored value's own tag (no unit for a bare decimal),
//! and the amount is NULL exactly where the kernel errs: `+`, `-`, `*`
//! and `%` keep their exact result only where a decimal holds it
//! (`morpholog.decimal_exact_v1`), and so does division (`rat_decimal_v1`
//! of the exact quotient), `round` selects its multiple over exact steps
//! (`decimal_round_v2`), and a kind or unit the kernel refuses yields
//! NULL. Where a NULL is no error of the kernel's (an exact value no
//! decimal holds), the kernel decides. The kernel itself names the
//! error, over the bindings and sum results the probe reports.

// A new value kind or construct must be decided here, not defaulted.
#![warn(clippy::wildcard_enum_match_arm)]

use super::Ctx;
use super::{
    Bound, CompileReason, Env, ErrorReport, Operand, Ordered, Pending, Probe, RenderedSum, SumPart,
    quote_literal, tagged_json, tagged_sql, value_sql,
};
use morpholog_core::{
    ArithOp, Builtin, EvalValue, PredicateArgKind, Term, Unit, Value, ValueExpr, Var,
};

/// Whether an expression is a bare decimal or a quantity. Which unit is
/// read at run time, from the values.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavour {
    Bare,
    Unit,
}

struct Dd {
    amount: String,
    unit: String,
    flavour: Flavour,
    /// `amount` is an exact fraction, `ARRAY[numerator, denominator]`,
    /// not a `numeric`: a live view's value that went through `/` or
    /// `%`, which no decimal may hold. Once exact, every operation over
    /// it stays exact.
    rat: bool,
}

const NO_UNIT: &str = "NULL::text";

fn time_arithmetic() -> CompileReason {
    CompileReason::Construct {
        construct: "time arithmetic",
    }
}

fn across_flavours(what: &str) -> CompileReason {
    CompileReason::UnvalidatedShape {
        detail: format!("{what} across value flavours"),
    }
}

/// A sum's target computed per matched row, over the body's bound
/// decimals and literals: its amount, NULL exactly where the kernel
/// raises on the row, or where its result is not in `unit`, the one the
/// total is in. A target that brings in an aggregate of its own, or whose
/// declarations give it a unit the total does not have, is refused by
/// name.
pub(super) fn row_target(
    expr: &ValueExpr,
    unit: Option<&Unit>,
    env: &Env,
    ctx: &mut Ctx<'_>,
) -> Result<(String, bool), CompileReason> {
    let start = ctx.pending.len();
    let read = ctx.numbers.len();
    let mut sums = Vec::new();
    let mut dd = render(expr, env, ctx, &mut sums)?;
    dd.amount = over_numbers(dd.amount, read, ctx);
    if !sums.is_empty() {
        return Err(CompileReason::SumShape {
            detail: "a computed target with an aggregate of its own",
        });
    }
    if ctx.pending.len() != start {
        return Err(CompileReason::SumShape {
            detail: "a computed target with an `if` of its own",
        });
    }
    if (dd.flavour == Flavour::Unit) != unit.is_some() {
        return Err(CompileReason::SumShape {
            detail: "a computed target with a unit",
        });
    }
    // A value keeps the unit it was stored with through the kernel's
    // arithmetic, whatever is declared; an amount in another is not the
    // target.
    Ok((
        format!(
            "(CASE WHEN ({}) IS NOT DISTINCT FROM {} THEN {} END)",
            dd.unit,
            unit_sql(unit.map(Unit::as_str)),
            dd.amount
        ),
        dd.rat,
    ))
}

/// A unit known before any value is read, or its absence, as the unit
/// half of a value.
pub(super) fn unit_sql(unit: Option<&str>) -> String {
    unit.map_or_else(
        || NO_UNIT.to_string(),
        |unit| format!("{}::text", quote_literal(unit)),
    )
}

/// A stored value's amount where it is held in `unit`, NULL elsewhere,
/// and the test for elsewhere.
pub(super) fn amount_in(col: &super::ColRef, unit: &Unit, ctx: &Ctx<'_>) -> (String, String) {
    let (amount, carried) = runtime_dd(col, ctx.live);
    let held = format!(
        "({carried}) IS NOT DISTINCT FROM {}",
        unit_sql(Some(unit.as_str()))
    );
    (
        format!("(CASE WHEN {held} THEN {amount} END)"),
        format!("NOT ({held})"),
    )
}

/// A computed value as a comparison operand, with the probe that
/// reports where it errs queued in the kernel's evaluation order.
pub(super) fn computed_operand(
    expr: &ValueExpr,
    env: &Env,
    ctx: &mut Ctx<'_>,
) -> Result<Operand, CompileReason> {
    let start = ctx.pending.len();
    let read = ctx.numbers.len();
    let mut sums = Vec::new();
    let mut dd = render(expr, env, ctx, &mut sums)?;
    dd.amount = over_numbers(dd.amount, read, ctx);
    if dd.rat && ctx.materialise {
        // The decimal that holds the exact value, NULL where none does:
        // the kernel refuses to keep such a value, naming it.
        dd.amount = format!("morpholog.rat_decimal_v1({})", dd.amount);
        dd.rat = false;
    } else if ctx.materialise {
        // Kept, a live value must be a decimal; inside, it need not be.
        dd.amount = format!("morpholog.decimal_exact_v1({})", dd.amount);
    }
    // The sums inside report through this value's probe, in walk order.
    let inner: Vec<Pending> = ctx.pending.drain(start..).collect();
    for p in inner {
        match p {
            // The value's probe re-evaluates only the arithmetic over the
            // sum's total, so a body that can raise has no report here.
            Pending::Sum(s) if !s.body.is_empty() => {
                return Err(CompileReason::SumShape {
                    detail: "a sum whose body can raise, inside a computed value",
                });
            }
            Pending::Sum(s) => ctx.pending.push(Pending::Covered(s.lateral)),
            other @ (Pending::Covered(_) | Pending::Value(_)) => ctx.pending.push(other),
        }
    }
    let index = ctx.values.len();
    ctx.values.push(expr.clone());
    let mut vars = Vec::new();
    bound_vars(expr, env, &mut vars)?;
    ctx.pending.push(Pending::Value(Probe {
        condition: format!("({}) IS NULL", dd.amount),
        report: ErrorReport::Value { index, vars, sums },
    }));
    if dd.rat {
        // Compared exactly (`rat_cmp_v1`), never by its equality key.
        let tagged = format!("morpholog.rat_tagged_v1({}, {})", dd.amount, dd.unit);
        let ordered = match dd.flavour {
            Flavour::Bare => Ordered::Numeric {
                sql: format!("(CASE WHEN ({}) IS NULL THEN {} END)", dd.unit, dd.amount),
                tagged,
            },
            Flavour::Unit => Ordered::Quantity { tagged },
        };
        return Ok(Operand {
            key: None,
            dd: Some((dd.amount, dd.unit)),
            static_unit: None,
            exact: true,
            ordered,
        });
    }
    let tagged = format!(
        "(CASE WHEN ({a}) IS NULL THEN NULL::jsonb WHEN ({u}) IS NULL THEN jsonb_build_object('type', 'decimal', 'value', trim_scale({a})::text) ELSE jsonb_build_object('type', 'quantity', 'value', jsonb_build_object('amount', trim_scale({a})::text, 'unit', {u})) END)",
        a = dd.amount,
        u = dd.unit
    );
    let key = Some(format!("morpholog.value_key_v1({tagged})"));
    let runtime = Some((dd.amount.clone(), dd.unit.clone()));
    Ok(match dd.flavour {
        Flavour::Bare => Operand {
            key,
            dd: runtime,
            static_unit: None,
            exact: false,
            ordered: Ordered::Numeric {
                sql: format!("(CASE WHEN ({}) IS NULL THEN {} END)", dd.unit, dd.amount),
                tagged,
            },
        },
        Flavour::Unit => Operand {
            key,
            dd: runtime,
            static_unit: None,
            exact: false,
            ordered: Ordered::Quantity { tagged },
        },
    })
}

fn render(
    expr: &ValueExpr,
    env: &Env,
    ctx: &mut Ctx<'_>,
    sums: &mut Vec<SumPart>,
) -> Result<Dd, CompileReason> {
    match expr {
        ValueExpr::Term(Term::Var(v)) => match env.get(v) {
            Some(Bound::Col(col)) => {
                let flavour = match &col.kind {
                    PredicateArgKind::Decimal => Flavour::Bare,
                    PredicateArgKind::Quantity(_) => Flavour::Unit,
                    PredicateArgKind::Timestamp
                    | PredicateArgKind::Date
                    | PredicateArgKind::Duration => return Err(time_arithmetic()),
                    other @ (PredicateArgKind::Subject
                    | PredicateArgKind::Bool
                    | PredicateArgKind::Collection
                    | PredicateArgKind::CalendarSpan
                    | PredicateArgKind::Any) => {
                        return Err(CompileReason::ArgumentKind {
                            kind: other.clone(),
                        });
                    }
                };
                // Arithmetic repeats its operands' text, so the number is
                // tested once, around the whole value.
                if ctx.live {
                    ctx.numbers.push(holds_number(col));
                }
                let (amount, unit) = runtime_dd(col, false);
                Ok(Dd {
                    amount,
                    unit,
                    flavour,
                    rat: false,
                })
            }
            Some(Bound::Lit(value)) => literal(value),
            None => Err(CompileReason::UnvalidatedShape {
                detail: format!("unbound variable in value position: {v}"),
            }),
        },
        ValueExpr::Term(Term::Literal(value)) => literal(value),
        ValueExpr::Term(Term::Wildcard) => Err(CompileReason::Construct {
            construct: "wildcard value",
        }),
        ValueExpr::Term(Term::Actor) => Err(CompileReason::Construct { construct: "actor" }),
        ValueExpr::Term(Term::DecidedAt) => Err(CompileReason::Construct {
            construct: "decided_at",
        }),
        ValueExpr::Sum { .. } => {
            // A sum inside arithmetic is an operand, never the value kept.
            let outside = std::mem::replace(&mut ctx.materialise, false);
            let operand = value_sql(expr, env, ctx);
            ctx.materialise = outside;
            let operand = operand?;
            let rat = operand.exact;
            let Some(Pending::Sum(RenderedSum {
                lateral,
                range_error,
                kind_error,
                body,
                ..
            })) = ctx.pending.last_mut()
            else {
                return Err(CompileReason::UnvalidatedShape {
                    detail: "a sum rendered no lateral".to_string(),
                });
            };
            // In a live view a body that raises leaves the sum without an
            // amount, as a target of another kind does. The compiled
            // checks hand a binding that raises to the kernel, which is
            // given no account of a body's, so there it stays refused.
            let body = if ctx.live {
                std::mem::take(body)
            } else {
                Vec::new()
            };
            let Some((total, unit)) = operand.dd else {
                return Err(CompileReason::UnvalidatedShape {
                    detail: "a sum that is not a number".to_string(),
                });
            };
            let flavour = match operand.static_unit {
                Some(Some(_)) => Flavour::Unit,
                Some(None) | None => Flavour::Bare,
            };
            sums.push(SumPart {
                lateral: lateral.clone(),
                total: total.clone(),
                kind: kind_error.clone(),
                range: range_error.clone(),
            });
            let mut fails = format!("({kind_error}) OR ({range_error})");
            if !body.is_empty() {
                let raises = raised(&body, ctx);
                fails = format!("{raises} OR {fails}");
            }
            Ok(Dd {
                amount: format!("(CASE WHEN {fails} THEN NULL ELSE {total} END)"),
                unit,
                flavour,
                rat,
            })
        }
        ValueExpr::Arith { op, left, right } => {
            let l = render(left, env, ctx, sums)?;
            let r = render(right, env, ctx, sums)?;
            within_budget(&[&l, &r])?;
            if ctx.live && (matches!(op, ArithOp::Div | ArithOp::Mod) || l.rat || r.rat) {
                rat_arith(*op, &l, &r)
            } else {
                arith(*op, &l, &r, ctx.live)
            }
        }
        ValueExpr::Call { builtin, args } => {
            // A digest is not arithmetic: refused as itself, before its
            // arguments are read as decimals.
            if matches!(builtin, Builtin::Digest | Builtin::DigestSet) {
                return Err(CompileReason::Construct {
                    construct: "a digest",
                });
            }
            let mut rendered = Vec::with_capacity(args.len());
            for arg in args {
                rendered.push(render(arg, env, ctx, sums)?);
            }
            within_budget(&rendered.iter().collect::<Vec<_>>())?;
            // A live view's `round` is exact: its multiple need not be a
            // decimal, and no kernel stands behind the view to decide.
            if rendered.iter().any(|d| d.rat) || (ctx.live && *builtin == Builtin::Round) {
                rat_call(*builtin, &rendered)
            } else {
                call(*builtin, &rendered)
            }
        }
        // The body under the frame its arguments give, as the kernel
        // evaluates it.
        ValueExpr::Defined { name, args } => {
            let (body, frame) = super::value_call_frame(name, args, env, ctx)?;
            render(body, &frame, ctx, sums)
        }
        ValueExpr::Extremum { .. } => Err(CompileReason::Construct {
            construct: "extremum",
        }),
        ValueExpr::ValueOf { .. } => Err(CompileReason::Construct {
            construct: "value lookup",
        }),
        // The test, then the chosen branch alone, as the kernel evaluates
        // it: no amount where the test raises or that branch has none.
        ValueExpr::Cond {
            when,
            then,
            otherwise,
        } if ctx.live => {
            let mut laterals = Vec::new();
            let (holds, probes) = super::live::choice_test(when, env, ctx, &mut laterals)?;
            ctx.pending
                .extend(laterals.into_iter().map(Pending::Covered));
            let holds = read_once(&holds, ctx);
            let raises = (!probes.is_empty()).then(|| raised(&probes, ctx));
            // Each branch's stored numbers are tested inside it: the
            // branch not chosen reads none.
            let read = ctx.numbers.len();
            let mut x = ctx.read_only_where(holds.clone(), |ctx| render(then, env, ctx, sums))?;
            x.amount = over_numbers(x.amount, read, ctx);
            let read = ctx.numbers.len();
            let mut y = ctx.read_only_where(format!("NOT {holds}"), |ctx| {
                render(otherwise, env, ctx, sums)
            })?;
            y.amount = over_numbers(y.amount, read, ctx);
            within_budget(&[&x, &y])?;
            if x.flavour != y.flavour {
                return Err(across_flavours("a choice"));
            }
            let rat = x.rat || y.rat;
            let (xa, ya) = if rat {
                (as_rat(&x), as_rat(&y))
            } else {
                (x.amount, y.amount)
            };
            let raises = raises.map_or_else(String::new, |r| format!("WHEN {r} THEN NULL "));
            Ok(Dd {
                amount: format!("(CASE {raises}WHEN {holds} THEN {xa} ELSE {ya} END)"),
                unit: if x.unit == y.unit {
                    x.unit
                } else {
                    format!("(CASE WHEN {holds} THEN {} ELSE {} END)", x.unit, y.unit)
                },
                flavour: x.flavour,
                rat,
            })
        }
        ValueExpr::Cond { .. } => Err(CompileReason::Construct {
            construct: "conditional value",
        }),
    }
}

/// `test` computed once for the row, and where to read it: arithmetic
/// repeats its operands' text.
fn read_once(test: &str, ctx: &mut Ctx<'_>) -> String {
    let (once, read) = super::live::once_per_row(test, ctx);
    ctx.pending.push(Pending::Covered(once));
    read
}

/// Whether any of `probes` raises, read once for the row.
fn raised(probes: &[Probe], ctx: &mut Ctx<'_>) -> String {
    let conditions: Vec<String> = probes.iter().map(|p| p.condition.clone()).collect();
    read_once(&super::or_all(&conditions), ctx)
}

/// Whether the decimal or quantity stored at a position holds a number
/// the kernel reads. A value of another kind passes: the arithmetic
/// itself fails on it, and only where it is used.
fn holds_number(col: &super::ColRef) -> String {
    let at = super::tagged_sql(col);
    format!(
        "CASE {at} ->> 'type' WHEN 'decimal' THEN {} WHEN 'quantity' THEN {} ELSE true END",
        super::number_test(&at, "value"),
        super::number_test(&format!("{at} -> 'value'"), "amount")
    )
}

/// `amount`, NULL where a stored number it was computed from, one noted
/// since `start`, is none.
fn over_numbers(amount: String, start: usize, ctx: &mut Ctx<'_>) -> String {
    let mut tests: Vec<String> = ctx.numbers.drain(start..).collect();
    tests.sort();
    tests.dedup();
    if tests.is_empty() {
        return amount;
    }
    format!("(CASE WHEN {} THEN {amount} END)", tests.join(" AND "))
}

fn runtime_dd(col: &super::ColRef, strict: bool) -> (String, String) {
    let (a, p) = (&col.alias, col.position);
    (
        format!(
            "(CASE {a}.arguments -> {p} ->> 'type' WHEN 'decimal' THEN {} WHEN 'quantity' THEN {} END)",
            super::number_sql(&format!("{a}.arguments -> {p}"), "value", strict),
            super::number_sql(
                &format!("{a}.arguments -> {p} -> 'value'"),
                "amount",
                strict
            )
        ),
        format!(
            "(CASE WHEN {a}.arguments -> {p} ->> 'type' = 'quantity' THEN {a}.arguments -> {p} -> 'value' ->> 'unit' END)"
        ),
    )
}

/// A decimal- or quantity-declared position's amount and the unit its
/// value carries; none for a position of another kind.
pub(super) fn column_dd(col: &super::ColRef, ctx: &Ctx<'_>) -> Option<(String, String)> {
    matches!(
        col.kind,
        PredicateArgKind::Decimal | PredicateArgKind::Quantity(_)
    )
    .then(|| runtime_dd(col, ctx.live))
}

/// A decimal or quantity literal's amount and unit; none for another.
pub(super) fn literal_dd(value: &Value) -> Option<(String, String)> {
    literal(value).ok().map(|dd| (dd.amount, dd.unit))
}

fn literal(value: &Value) -> Result<Dd, CompileReason> {
    match value {
        Value::Decimal(d) => Ok(Dd {
            amount: format!("{}::numeric", quote_literal(&d.to_string())),
            unit: NO_UNIT.to_string(),
            flavour: Flavour::Bare,
            rat: false,
        }),
        Value::Quantity { amount, unit } => Ok(Dd {
            amount: format!("{}::numeric", quote_literal(&amount.to_string())),
            unit: format!("{}::text", quote_literal(unit.as_str())),
            flavour: Flavour::Unit,
            rat: false,
        }),
        Value::Timestamp(_) | Value::Date(_) | Value::Duration(_) | Value::CalendarSpan(_) => {
            Err(time_arithmetic())
        }
        Value::Subject(_) | Value::Bool(_) => Err(CompileReason::UnvalidatedShape {
            detail: "a literal of no decimal kind in arithmetic".to_string(),
        }),
    }
}

/// The most SQL one computed value may take before it is combined again.
/// Each operator repeats its operands' text a bounded number of times,
/// so a deep expression grows its SQL; past this it stays interpreted.
const SQL_BUDGET: usize = 64 * 1024;

fn within_budget(operands: &[&Dd]) -> Result<(), CompileReason> {
    let size: usize = operands.iter().map(|d| d.amount.len() + d.unit.len()).sum();
    if size > SQL_BUDGET {
        return Err(CompileReason::Construct {
            construct: "arithmetic too large to compile",
        });
    }
    Ok(())
}

fn exact(sql: &str) -> String {
    format!("morpholog.decimal_exact_v1({sql})")
}

/// The kernel's operator table over decimals and quantities, with the
/// units the values carry.
/// `live`: a live view's value, with no kernel to hand an inexact
/// binding to. Its `+ - *` stay exact `numeric`, held only to the
/// budget, and only the value kept must be a decimal.
fn arith(op: ArithOp, l: &Dd, r: &Dd, live: bool) -> Result<Dd, CompileReason> {
    use Flavour::{Bare, Unit};
    let exact = |sql: &str| {
        if live {
            format!("morpholog.dec_budget_v1({sql})")
        } else {
            exact(sql)
        }
    };
    let (xa, xu, ya, yu) = (&l.amount, &l.unit, &r.amount, &r.unit);
    let flavour = match (op, l.flavour, r.flavour) {
        (_, Bare, Bare) => Bare,
        (ArithOp::Add | ArithOp::Sub, Unit, Unit) | (ArithOp::Mul | ArithOp::Div, Unit, Bare) => {
            Unit
        }
        (ArithOp::Mul, Bare, Unit) => Unit,
        (ArithOp::Div, Unit, Unit) => Bare,
        _ => return Err(across_flavours("arithmetic")),
    };
    let (amount, unit) = match op {
        ArithOp::Add | ArithOp::Sub => {
            let sign = if op == ArithOp::Add { "+" } else { "-" };
            (
                format!(
                    "(CASE WHEN ({xu}) IS NOT DISTINCT FROM ({yu}) THEN {} END)",
                    exact(&format!("({xa}) {sign} ({ya})"))
                ),
                xu.clone(),
            )
        }
        ArithOp::Mul => (
            format!(
                "(CASE WHEN ({xu}) IS NULL OR ({yu}) IS NULL THEN {} END)",
                exact(&format!("({xa}) * ({ya})"))
            ),
            format!("COALESCE({xu}, {yu})"),
        ),
        ArithOp::Div => (
            format!(
                "(CASE WHEN ({yu}) IS NULL OR ({xu}) = ({yu}) THEN morpholog.rat_decimal_v1(morpholog.rat_div_v1(morpholog.rat_v1({xa}), morpholog.rat_v1({ya}))) END)"
            ),
            format!("(CASE WHEN ({yu}) IS NULL THEN {xu} END)"),
        ),
        ArithOp::Mod => (
            format!(
                "(CASE WHEN ({xu}) IS NULL AND ({yu}) IS NULL AND ({ya}) <> 0 THEN {} END)",
                exact(&format!("mod({xa}, {ya})"))
            ),
            NO_UNIT.to_string(),
        ),
    };
    Ok(Dd {
        amount,
        unit,
        flavour,
        rat: false,
    })
}

/// A decimal amount as an exact fraction; an exact one as it is.
fn as_rat(d: &Dd) -> String {
    if d.rat {
        d.amount.clone()
    } else {
        format!("morpholog.rat_v1({})", d.amount)
    }
}

/// The kernel's operator table, exactly: `arith`'s units, with each
/// amount an exact fraction. NULL past the budget and on a zero divisor,
/// as the kernel errs.
fn rat_arith(op: ArithOp, l: &Dd, r: &Dd) -> Result<Dd, CompileReason> {
    let shape = arith(op, l, r, true)?;
    let (xu, yu) = (&l.unit, &r.unit);
    let (x, y) = (as_rat(l), as_rat(r));
    let amount = match op {
        ArithOp::Add | ArithOp::Sub => {
            let f = if op == ArithOp::Add { "add" } else { "sub" };
            format!(
                "(CASE WHEN ({xu}) IS NOT DISTINCT FROM ({yu}) THEN morpholog.rat_{f}_v1({x}, {y}) END)"
            )
        }
        ArithOp::Mul => format!(
            "(CASE WHEN ({xu}) IS NULL OR ({yu}) IS NULL THEN morpholog.rat_mul_v1({x}, {y}) END)"
        ),
        ArithOp::Div => format!(
            "(CASE WHEN ({yu}) IS NULL OR ({xu}) = ({yu}) THEN morpholog.rat_div_v1({x}, {y}) END)"
        ),
        ArithOp::Mod => format!(
            "(CASE WHEN ({xu}) IS NULL AND ({yu}) IS NULL THEN morpholog.rat_rem_v1({x}, {y}) END)"
        ),
    };
    Ok(Dd {
        amount,
        unit: shape.unit,
        flavour: shape.flavour,
        rat: true,
    })
}

/// A builtin over an exact argument, as `call` over decimals: `abs`
/// keeps the unit, `min` and `max` need one unit, `round` needs one too
/// and gives the exact multiple.
fn rat_call(builtin: Builtin, args: &[Dd]) -> Result<Dd, CompileReason> {
    match (builtin, args) {
        (Builtin::Abs, [x]) => Ok(Dd {
            amount: format!("morpholog.rat_abs_v1({})", as_rat(x)),
            unit: x.unit.clone(),
            flavour: x.flavour,
            rat: true,
        }),
        (Builtin::Min | Builtin::Max, [x, y]) => {
            if x.flavour != y.flavour {
                return Err(across_flavours("an extremum"));
            }
            let f = if builtin == Builtin::Min {
                "min"
            } else {
                "max"
            };
            Ok(Dd {
                amount: format!(
                    "(CASE WHEN ({}) IS NOT DISTINCT FROM ({}) THEN morpholog.rat_{f}_v1({}, {}) END)",
                    x.unit,
                    y.unit,
                    as_rat(x),
                    as_rat(y)
                ),
                unit: x.unit.clone(),
                flavour: x.flavour,
                rat: true,
            })
        }
        (Builtin::Round, [v, q]) => {
            if v.flavour != q.flavour {
                return Err(across_flavours("round"));
            }
            Ok(Dd {
                amount: format!(
                    "(CASE WHEN ({}) IS NOT DISTINCT FROM ({}) THEN morpholog.rat_round_v1({}, {}) END)",
                    v.unit,
                    q.unit,
                    as_rat(v),
                    as_rat(q)
                ),
                unit: v.unit.clone(),
                flavour: v.flavour,
                rat: true,
            })
        }
        _ => Err(CompileReason::UnvalidatedShape {
            detail: format!("builtin `{}` over an exact value", builtin.name()),
        }),
    }
}

/// The builtins the kernel defines over decimals and quantities: `abs`
/// keeps the unit, `min` and `max` need one unit and never skip a failed
/// argument, `round` needs one unit and keeps it.
fn call(builtin: Builtin, args: &[Dd]) -> Result<Dd, CompileReason> {
    match (builtin, args) {
        (Builtin::Abs, [x]) => Ok(Dd {
            amount: format!("abs({})", x.amount),
            unit: x.unit.clone(),
            flavour: x.flavour,
            rat: false,
        }),
        (Builtin::Min | Builtin::Max, [x, y]) => {
            if x.flavour != y.flavour {
                return Err(across_flavours("an extremum"));
            }
            let function = if builtin == Builtin::Min {
                "morpholog.decimal_min_v1"
            } else {
                "morpholog.decimal_max_v1"
            };
            Ok(Dd {
                amount: format!(
                    "(CASE WHEN ({}) IS NOT DISTINCT FROM ({}) THEN {function}({}, {}) END)",
                    x.unit, y.unit, x.amount, y.amount
                ),
                unit: x.unit.clone(),
                flavour: x.flavour,
                rat: false,
            })
        }
        (Builtin::Round, [v, q]) => {
            if v.flavour != q.flavour {
                return Err(across_flavours("round"));
            }
            Ok(Dd {
                amount: format!(
                    "(CASE WHEN ({}) IS NOT DISTINCT FROM ({}) THEN morpholog.decimal_round_v2({}, {}) END)",
                    v.unit, q.unit, v.amount, q.amount
                ),
                unit: v.unit.clone(),
                flavour: v.flavour,
                rat: false,
            })
        }
        (Builtin::PeriodIndex | Builtin::PeriodStartOf | Builtin::Periods, _) => {
            Err(time_arithmetic())
        }
        _ => Err(CompileReason::UnvalidatedShape {
            detail: format!("builtin `{}` with {} arguments", builtin.name(), args.len()),
        }),
    }
}

/// The variables a computed value reads outside its sums, as tagged
/// values the kernel evaluates the expression over.
fn bound_vars(
    expr: &ValueExpr,
    env: &Env,
    out: &mut Vec<(String, String)>,
) -> Result<(), CompileReason> {
    match expr {
        ValueExpr::Term(Term::Var(v)) => {
            if out.iter().any(|(name, _)| name == v.as_str()) {
                return Ok(());
            }
            let tagged = match env.get(v) {
                Some(Bound::Col(col)) => tagged_sql(col),
                Some(Bound::Lit(value)) => format!(
                    "{}::jsonb",
                    quote_literal(&tagged_json(&EvalValue::from(value))?)
                ),
                None => {
                    return Err(CompileReason::UnvalidatedShape {
                        detail: format!("unbound variable in value position: {v}"),
                    });
                }
            };
            out.push((v.as_str().to_string(), tagged));
            Ok(())
        }
        ValueExpr::Arith { left, right, .. } => {
            bound_vars(left, env, out)?;
            bound_vars(right, env, out)
        }
        ValueExpr::Call { args, .. } => {
            for arg in args {
                bound_vars(arg, env, out)?;
            }
            Ok(())
        }
        ValueExpr::Term(_)
        | ValueExpr::Sum { .. }
        | ValueExpr::Extremum { .. }
        | ValueExpr::ValueOf { .. }
        | ValueExpr::Cond { .. }
        | ValueExpr::Defined { .. } => Ok(()),
    }
}

type Bindings = std::collections::HashMap<Var, EvalValue>;
type SumResult = Result<EvalValue, morpholog_core::EvalError>;

/// What a reported value's payload gives the kernel to evaluate it over.
pub(super) enum Decoded {
    /// The bindings, and each sum's result in walk order.
    Values(Bindings, Vec<SumResult>),
    /// A sum met a value other than a decimal: what the kernel makes of
    /// it is the kernel's to say.
    KernelDecides,
}

pub(super) fn decode(payload: &serde_json::Value) -> Option<Decoded> {
    let vars = payload.get("vars")?.as_object()?;
    let mut bindings = std::collections::HashMap::new();
    for (name, value) in vars {
        bindings.insert(
            Var::from(name.as_str()),
            serde_json::from_value(value.clone()).ok()?,
        );
    }
    let mut sums = Vec::new();
    for sum in payload.get("sums")?.as_array()? {
        let result = if sum.get("kind")?.as_bool()? {
            return Some(Decoded::KernelDecides);
        } else if sum.get("range")?.as_bool()? {
            // Past the decimal range the kernel's total is exact, so the
            // kernel decides.
            return Some(Decoded::KernelDecides);
        } else {
            Ok(EvalValue::Decimal(
                sum.get("total")?.as_str()?.parse().ok()?,
            ))
        };
        sums.push(result);
    }
    Some(Decoded::Values(bindings, sums))
}
