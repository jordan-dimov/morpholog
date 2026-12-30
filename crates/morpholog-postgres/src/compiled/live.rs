//! A derived claim rendered as the body of a live view: the kernel's
//! rows, computed by PostgreSQL from `morpholog.claims` at read time.
//!
//! The kernel's rows are the distinct key tuples of the domain's matches,
//! each value evaluated under that tuple. The rendering finds the keys
//! first, as `SELECT DISTINCT ON` their columns and seek expressions over
//! the domain's joins, and computes each key's values over that table,
//! their sums as LATERAL items, the way the compiled checks render a
//! comparison's operands. Where a value's probes say the kernel would raise
//! on the row, the value is NULL and `_morpholog_error` names the class of
//! failure; everywhere else it is NULL. What the renderer cannot express
//! refuses by name, as an invariant does.

use std::fmt::Write as _;

use morpholog_core::{
    Builtin, DerivedClaim, ExtremumOp, PredicateArgKind, PredicateDecl, PredicateName, Prop, Term,
    Value, ValueExpr,
};

use super::arith::{self, unit_sql};
use super::keys::UniqueKeys;
use super::{
    Bound, CALL_TABLE_PREFIX, ColRef, CompileReason, Ctx, Env, ErrorReport, Pending, Rendered,
    ScopeDraft, from_list, joined, lift, nested_scope, or_all, outside_consequent, quote_literal,
    range_error_sql, render_claim, render_prop, seek_sql, tagged_sql, value_call_frame, value_sql,
    violated,
};
use crate::sql_quote::quote_ident;
use crate::sql_views::{column_sql_at, shown_test};

/// One live view's body: the `SELECT` that computes the derived claim's
/// rows, and the metadata columns it leads with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveDerived {
    pub(crate) select: String,
    /// Every (predicate, position) the body seeks on at a join or a
    /// literal, for `provision indexes`: without them each row's lateral
    /// scans its predicate.
    pub(crate) required: std::collections::BTreeSet<(PredicateName, Vec<usize>)>,
}

/// The two metadata columns every live view leads with, in order, each
/// with its PostgreSQL type.
pub(crate) const LIVE_METADATA: [(&str, &str); 2] = [
    ("_morpholog_model_hash", "text"),
    ("_morpholog_error", "text"),
];

/// The table of a live view's distinct keys: each key as its claim stores
/// it, at the key's position in `arguments`.
const KEYS: &str = "k";

/// Render `derived` as a live view body over `morpholog.claims`. `head`
/// is the declared predicate the derived claim computes, whose kinds type
/// the key columns.
pub(crate) fn compile_derived(
    derived: &DerivedClaim,
    head: &PredicateDecl,
    decls: &std::collections::BTreeMap<&str, &PredicateDecl>,
    defs: &std::collections::BTreeMap<&str, &morpholog_core::Definition>,
    model_hash: &str,
) -> Result<LiveDerived, CompileReason> {
    // A view has no case to find, so it seeks each field.
    let no_keys = UniqueKeys::default();
    let mut ctx = Ctx::fresh(decls, defs, &no_keys);
    ctx.binding_calls = true;
    ctx.live = true;
    ctx.in_domain = true;
    ctx.in_truth_test = true;
    let domain = render_prop(&derived.domain, Env::new(), &mut ctx);
    ctx.in_domain = false;
    ctx.in_truth_test = false;
    let domain = nested_scope(domain?)?;
    let undecided = undecided(&domain)?;
    if derived.keys.iter().any(|key| domain.hidden.contains(key)) {
        return Err(CompileReason::DisjunctionShape {
            detail: "a derived domain whose `or` would bind a key",
        });
    }
    if domain.from.is_empty() {
        return Err(CompileReason::UnvalidatedShape {
            detail: "a derived domain binding no claims".to_string(),
        });
    }

    let keys_table = PredicateName::from(format!("{CALL_TABLE_PREFIX}{}", head.name));
    let mut stored = Vec::with_capacity(derived.keys.len());
    let mut decoded = Vec::new();
    let mut keys = Env::new();
    let mut leads = Vec::with_capacity(derived.keys.len());
    let mut seeks = Vec::with_capacity(derived.keys.len());
    let mut columns = vec![format!(
        "{}::text AS \"_morpholog_model_hash\"",
        quote_literal(model_hash)
    )];
    let mut key_columns = Vec::with_capacity(derived.keys.len());
    // The conditions under which the row is not the kernel's, classed for
    // the error column. Where the row may not be one at all comes first,
    // then its keys, then each value's first failure.
    let mut failures: Vec<(String, &'static str)> = Vec::new();
    if undecided.is_some() {
        failures.push((format!("{KEYS}.e"), "domain"));
    }
    for (i, key) in derived.keys.iter().enumerate() {
        let Some(Bound::Col(col)) = domain.env.get(key) else {
            return Err(CompileReason::UnvalidatedShape {
                detail: format!("the domain binds no key {key}"),
            });
        };
        let kind = &head
            .args
            .get(i)
            .ok_or_else(|| CompileReason::UnvalidatedShape {
                detail: format!("head arity under the keys of {}", head.name),
            })?
            .kind;
        let claim = format!("{}.", col.alias);
        let mut column = column_sql_at(kind, &format!("{KEYS}."), i).expr;
        // A column decoded only where the stored value is of the key's
        // kind is equal wherever the value key is: two values with one value
        // key share a tag, since the key begins with it, so both are decoded
        // or both are NULL, and decoded, a value is keyed as itself or, for a
        // decimal or a quantity, by its trimmed scale, which numeric equality
        // also ignores. A collection's elements are keyed by their trimmed
        // scale while its column is the raw JSON, and an `Any` value has no
        // kind to decode, so those keys keep the value key alone.
        if !matches!(kind, PredicateArgKind::Collection)
            && let Some(test) = shown_test(kind, &claim, col.position)
        {
            let lead = format!(
                "CASE WHEN {test} THEN {} END",
                column_sql_at(kind, &claim, col.position).expr
            );
            decoded.push(format!("{lead} AS k{i}"));
            leads.push(lead);
            column = format!("{KEYS}.k{i}");
            if let Some(test) = shown_test(kind, &format!("{KEYS}."), i) {
                failures.push((format!("(({test}) IS NOT TRUE)"), "value"));
            }
        }
        seeks.push(seek_sql(col));
        stored.push(tagged_sql(col));
        keys.insert(
            key.clone(),
            Bound::Col(ColRef {
                alias: KEYS.to_string(),
                predicate: keys_table.clone(),
                position: i,
                kind: col.kind.clone(),
            }),
        );
        key_columns.push(format!("{column} AS {}", quote_ident(&head.args[i].name)));
    }
    // PostgreSQL moves a filter on a column into a `DISTINCT ON` only when
    // the column is one it is distinct on. A key column equal wherever its
    // value keys are equal changes no row by leading, and lets a read of
    // one key compute that key alone.
    let distinct = leads
        .into_iter()
        .chain(seeks)
        .collect::<Vec<_>>()
        .join(", ");
    let mut kept = vec![format!(
        "jsonb_build_array({}) AS arguments",
        stored.join(", ")
    )];
    kept.extend(decoded);
    let mut joins = from_list(&domain);
    let mut order = distinct.clone();
    if let Some(raises) = &undecided {
        // A row the domain cannot decide stands for its key, so that a
        // certain row of the same key does not hide it.
        // It reads the sums the domain's tests compare.
        for lateral in domain.probes.iter().flat_map(|d| &d.laterals) {
            let _ = write!(joins, ", {lateral}");
        }
        let _ = write!(joins, ", {}", once(raises, "d"));
        kept.push("d.e".to_string());
        order.push_str(", d.e DESC");
    }
    let keys_found = format!(
        "(SELECT DISTINCT ON ({distinct}) {} FROM {joins} WHERE {} ORDER BY {order}) {KEYS}",
        kept.join(", "),
        joined(&violated(&domain, "true".to_string())),
    );

    // Each value: its expression under the keys, its sums as LATERAL
    // items, and the conditions under which the kernel would raise on
    // the row.
    let mut laterals: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut value_columns = Vec::with_capacity(derived.values.len());
    for (j, value) in derived.values.iter().enumerate() {
        let position = derived.keys.len() + j;
        let declared = head.args.get(position).map(|a| &a.kind).ok_or_else(|| {
            CompileReason::UnvalidatedShape {
                detail: format!("head arity under the values of {}", head.name),
            }
        })?;
        let rendered = live_value(&value.expr, declared, &keys, &mut ctx, &mut laterals)?;
        let own: Vec<String> = undecided
            .is_some()
            .then(|| format!("{KEYS}.e"))
            .into_iter()
            .chain((!rendered.failures.is_empty()).then(|| format!("e{j}.e IS NOT NULL")))
            .collect();
        let computed = if own.is_empty() {
            rendered.sql
        } else {
            format!(
                "CASE WHEN {} THEN NULL ELSE {} END",
                own.join(" OR "),
                rendered.sql
            )
        };
        if !rendered.failures.is_empty() {
            laterals.push(once(&first_of(&rendered.failures), &format!("e{j}")));
            errors.push(format!("e{j}.e"));
        }
        value_columns.push(format!(
            "{computed} AS {}",
            quote_ident(&head.args[position].name)
        ));
    }
    // Every value closes what it queued; anything left would name a
    // LATERAL the view does not have.
    if !ctx.pending.is_empty() {
        return Err(CompileReason::UnvalidatedShape {
            detail: "a derived domain leaving a value unclosed".to_string(),
        });
    }

    if !failures.is_empty() {
        errors.insert(0, first_of(&failures));
    }
    let error = match errors.as_slice() {
        [] => "NULL::text".to_string(),
        [only] => only.clone(),
        _ => format!("COALESCE({})", errors.join(", ")),
    };
    columns.push(format!("{error} AS \"_morpholog_error\""));
    columns.extend(key_columns);
    columns.extend(value_columns);

    let mut from = vec![keys_found];
    from.extend(laterals);
    let select = format!(
        "SELECT\n    {}\nFROM {}",
        columns.join(",\n    "),
        from.join(", ")
    );
    // A synthetic call table's columns are no predicate's positions.
    let required = ctx
        .required
        .into_iter()
        .filter(|(predicate, _)| !predicate.as_str().starts_with(CALL_TABLE_PREFIX))
        .collect();
    Ok(LiveDerived { select, required })
}

/// `test` as the column `e` of `alias`. The `OFFSET 0` looks idle and is
/// not: without it PostgreSQL copies the test back into each place that
/// reads it, and a page of keys reads every claim the test ranges over.
pub(super) fn once(test: &str, alias: &str) -> String {
    format!("LATERAL (SELECT {test} AS e OFFSET 0) {alias}")
}

/// `test` computed once for the row: the item that computes it, and where
/// to read it.
pub(super) fn once_per_row(test: &str, ctx: &mut Ctx<'_>) -> (String, String) {
    let alias = format!("l{}", ctx.counter);
    ctx.counter += 1;
    (once(test, &alias), format!("{alias}.e"))
}

/// The class of the first condition that holds, or NULL.
fn first_of(failures: &[(String, &'static str)]) -> String {
    let arms: Vec<String> = failures
        .iter()
        .map(|(condition, class)| format!("WHEN {condition} THEN {}", quote_literal(class)))
        .collect();
    format!("CASE {} END", arms.join(" "))
}

/// Whether the domain cannot decide a row the view keeps. `None` where
/// nothing in the domain can raise.
///
/// The view keeps a row where the kernel, reading the conditions from the
/// left, finds them all true, or raises before one is false. So a kept row
/// on which anything raises is undecided, and the test is never NULL: a
/// comparison is NULL only over a value that makes it raise.
///
/// The row must be there to say so. A claim joined after the condition
/// that raises could have none to join, and the row would be lost, so
/// such a domain is refused.
fn undecided(domain: &Rendered) -> Result<Option<String>, CompileReason> {
    if !domain.has_errors() {
        return Ok(None);
    }
    if domain
        .probes
        .iter()
        .any(|d| d.aliases() != domain.aliases())
    {
        return Err(CompileReason::ComparisonShape {
            detail: "a derived domain that can raise before its last claim pattern",
        });
    }
    let raises: Vec<String> = domain.probes.iter().map(ScopeDraft::any).collect();
    Ok(Some(or_all(&raises)))
}

/// One value of a live row: its SQL, of the column's type, and the
/// conditions under which the kernel would raise on the row, each with
/// its class, in the kernel's order.
struct LiveValue {
    sql: String,
    failures: Vec<(String, &'static str)>,
}

/// The test of an `if`, under the row's bindings: whether it holds, and
/// the ways it can raise. Only whether it holds is read, so an `or` there
/// is a truth test.
pub(super) fn choice_test(
    when: &Prop,
    env: &Env,
    ctx: &mut Ctx<'_>,
    laterals: &mut Vec<String>,
) -> Result<(String, Vec<super::Probe>), CompileReason> {
    let queued = ctx.pending.len();
    let truth_call = std::mem::replace(&mut ctx.in_truth_test, true);
    let test = render_prop(when, env.clone(), ctx);
    ctx.in_truth_test = truth_call;
    let test = test?;
    if ctx.pending.len() != queued {
        return Err(CompileReason::UnvalidatedShape {
            detail: "an `if` test leaving a value unclosed".to_string(),
        });
    }
    // A test that binds no claim, a comparison over sums, reads its
    // sums from the row itself, where its probes read them too.
    let lifted = lift(&test.probes);
    let holds = if test.from.is_empty() {
        for lateral in test.laterals.iter().chain(&lifted.laterals) {
            if !laterals.contains(lateral) {
                laterals.push(lateral.clone());
            }
        }
        format!("({})", test.conjunction())
    } else if lifted.laterals.is_empty() {
        test.exists_sql()
    } else {
        return Err(CompileReason::UnvalidatedShape {
            detail: "an `if` test raising before it binds a claim".to_string(),
        });
    };
    Ok((holds, lifted.probes))
}

/// A value of kind `kind` under the row's bindings: a bound value, a
/// literal, a lookup, an extremum, a number the compiled fragment
/// computes, a call to a figure's definition, or an `if(...)` choosing
/// between them. `if(...)` is a `CASE`: the kernel evaluates the test,
/// then the chosen branch alone, so the test's ways of raising always
/// count and each branch's only where that branch is chosen.
fn live_value(
    expr: &ValueExpr,
    kind: &PredicateArgKind,
    env: &Env,
    ctx: &mut Ctx<'_>,
    laterals: &mut Vec<String>,
) -> Result<LiveValue, CompileReason> {
    if let ValueExpr::Cond {
        when,
        then,
        otherwise,
    } = expr
    {
        let (holds, probes) = choice_test(when, env, ctx, laterals)?;
        let mut failures: Vec<(String, &'static str)> = probes
            .into_iter()
            .map(|probe| {
                let class = class_of(&probe.report);
                (probe.condition, class)
            })
            .collect();
        let (once, holds) = once_per_row(&holds, ctx);
        laterals.push(once);
        let chosen = ctx.read_only_where(holds.clone(), |ctx| {
            live_value(then, kind, env, ctx, laterals)
        })?;
        let other = ctx.read_only_where(format!("NOT {holds}"), |ctx| {
            live_value(otherwise, kind, env, ctx, laterals)
        })?;
        for (condition, class) in chosen.failures {
            failures.push((format!("({holds} AND {condition})"), class));
        }
        for (condition, class) in other.failures {
            failures.push((format!("(NOT {holds} AND {condition})"), class));
        }
        return Ok(LiveValue {
            sql: format!(
                "CASE WHEN {holds} THEN {} ELSE {} END",
                chosen.sql, other.sql
            ),
            failures,
        });
    }
    match expr {
        // The body under the frame its arguments give, as the kernel
        // evaluates it.
        ValueExpr::Defined { name, args } => {
            let start = ctx.pending.len();
            let call = value_call_frame(name, args, env, ctx)?;
            for pending in ctx.pending.drain(start..).collect::<Vec<_>>() {
                match pending {
                    Pending::Covered(lateral) => laterals.push(lateral),
                    Pending::Sum(_) | Pending::Value(_) => {
                        return Err(CompileReason::UnvalidatedShape {
                            detail: "a figure's argument leaving a value unclosed".to_string(),
                        });
                    }
                }
            }
            let mut value = live_value(call.body, kind, &call.frame, ctx, laterals)?;
            let arguments = call.failed.into_iter().map(|failed| (failed, "value"));
            value.failures.splice(0..0, arguments);
            Ok(value)
        }
        ValueExpr::ValueOf {
            predicate,
            args,
            extract,
            default,
        } => {
            let claim = render_claim(predicate, args, env.clone(), ctx)?;
            let lookup = lookup_value(&claim, predicate, *extract, kind, ctx, laterals)?;
            let Some(default) = default else {
                return Ok(lookup.or_nothing());
            };
            let default = ctx.read_only_where(lookup.none(), |ctx| {
                live_value(default, kind, env, ctx, laterals)
            })?;
            Ok(lookup.or(default))
        }
        ValueExpr::Extremum { op, value, body } => {
            extremum_value(*op, value, body, kind, env, ctx, laterals)
        }
        ValueExpr::Term(Term::Literal(value)) => literal_value(value, kind),
        ValueExpr::Term(Term::Var(v)) => match env.get(v) {
            Some(Bound::Lit(value)) => literal_value(value, kind),
            Some(Bound::Col(col)) => {
                // A value names only the row's keys, and the row already
                // says when one of those is of another kind.
                let (sql, _) = column_value(col, kind)?;
                Ok(LiveValue {
                    sql,
                    failures: Vec::new(),
                })
            }
            Some(Bound::Computed(_)) => number(expr, kind, env, ctx, laterals),
            None => Err(CompileReason::UnvalidatedShape {
                detail: format!("unbound variable in value position: {v}"),
            }),
        },
        ValueExpr::Term(_)
        | ValueExpr::Arith { .. }
        | ValueExpr::Call { .. }
        | ValueExpr::Sum { .. }
        | ValueExpr::Cond { .. } => number(expr, kind, env, ctx, laterals),
    }
}

/// [`computed_value`] in the unit the column is declared in, a column of
/// another kind refused.
fn number(
    expr: &ValueExpr,
    kind: &PredicateArgKind,
    env: &Env,
    ctx: &mut Ctx<'_>,
    laterals: &mut Vec<String>,
) -> Result<LiveValue, CompileReason> {
    match kind {
        PredicateArgKind::Decimal => computed_value(expr, None, env, ctx, laterals),
        PredicateArgKind::Quantity(unit) => {
            computed_value(expr, Some(unit.as_str()), env, ctx, laterals)
        }
        PredicateArgKind::Subject
        | PredicateArgKind::Bool
        | PredicateArgKind::Date
        | PredicateArgKind::Timestamp
        | PredicateArgKind::Duration
        | PredicateArgKind::CalendarSpan
        | PredicateArgKind::Collection
        | PredicateArgKind::Any => Err(CompileReason::ValueKind { kind: kind.clone() }),
    }
}

/// A stored value as a column of kind `kind`, NULL where it is of another
/// kind, and the test for that. The kernel would give such a value as it
/// is; the column has no way to.
fn column_value(col: &ColRef, kind: &PredicateArgKind) -> Result<(String, String), CompileReason> {
    let refused = || CompileReason::ValueKind { kind: kind.clone() };
    if col.kind != *kind {
        return Err(refused());
    }
    let qualifier = format!("{}.", col.alias);
    let held = shown_test(kind, &qualifier, col.position).ok_or_else(refused)?;
    let decoded = column_sql_at(kind, &qualifier, col.position).expr;
    Ok((
        format!("(CASE WHEN {held} THEN {decoded} END)"),
        format!("(({held}) IS NOT TRUE)"),
    ))
}

/// A literal as a column of kind `kind`.
fn literal_value(value: &Value, kind: &PredicateArgKind) -> Result<LiveValue, CompileReason> {
    let cast = |text: &str, sql_type: &str| format!("{}::{sql_type}", quote_literal(text));
    let sql = match (value, kind) {
        (Value::Subject(s), PredicateArgKind::Subject) => cast(s.as_str(), "text"),
        (Value::Bool(b), PredicateArgKind::Bool) => b.to_string(),
        (Value::Decimal(d), PredicateArgKind::Decimal) => cast(&d.to_string(), "numeric"),
        (Value::Quantity { amount, unit }, PredicateArgKind::Quantity(declared))
            if unit == declared =>
        {
            cast(&amount.to_string(), "numeric")
        }
        (Value::Date(d), PredicateArgKind::Date) => cast(&d.to_string(), "date"),
        (Value::Timestamp(t), PredicateArgKind::Timestamp) => cast(&t.to_string(), "timestamptz"),
        _ => return Err(CompileReason::ValueKind { kind: kind.clone() }),
    };
    Ok(LiveValue {
        sql,
        failures: Vec::new(),
    })
}

/// `value P(...)`: how many claims match, as a LATERAL aggregate, with
/// the field of the one that does.
struct Lookup {
    alias: String,
}

impl Lookup {
    fn found(&self) -> Vec<(String, &'static str)> {
        let l = &self.alias;
        vec![
            (format!("{l}.n > 1"), "lookup_many"),
            (format!("({l}.n = 1 AND {l}.f)"), "value"),
        ]
    }

    fn none(&self) -> String {
        format!("{}.n = 0", self.alias)
    }

    /// With no default, no claim is a failure.
    fn or_nothing(self) -> LiveValue {
        let mut failures = self.found();
        failures.push((self.none(), "lookup_none"));
        LiveValue {
            sql: format!("{}.v", self.alias),
            failures,
        }
    }

    /// The default is computed, and can fail, only where no claim matches.
    fn or(self, default: LiveValue) -> LiveValue {
        let none = self.none();
        let mut failures = self.found();
        failures.extend(
            default
                .failures
                .into_iter()
                .map(|(condition, class)| (format!("({none} AND {condition})"), class)),
        );
        LiveValue {
            sql: format!(
                "CASE WHEN {none} THEN {} ELSE {}.v END",
                default.sql, self.alias
            ),
            failures,
        }
    }
}

fn lookup_value(
    claim: &Rendered,
    predicate: &PredicateName,
    extract: usize,
    kind: &PredicateArgKind,
    ctx: &mut Ctx<'_>,
    laterals: &mut Vec<String>,
) -> Result<Lookup, CompileReason> {
    let shape = || CompileReason::UnvalidatedShape {
        detail: format!("a lookup of a field {predicate} does not have"),
    };
    let (found, _, _) = claim.from.first().ok_or_else(shape)?;
    let declared = ctx
        .decls
        .get(predicate.as_str())
        .and_then(|decl| decl.args.get(extract))
        .ok_or_else(shape)?;
    let (value, foreign) = column_value(
        &ColRef {
            alias: found.clone(),
            predicate: predicate.clone(),
            position: extract,
            kind: declared.kind.clone(),
        },
        kind,
    )?;
    let alias = format!("l{}", ctx.counter);
    ctx.counter += 1;
    laterals.push(format!(
        "LATERAL (SELECT (array_agg({value}))[1] AS v, count(*) AS n, COALESCE(bool_or({foreign}), false) AS f FROM {} WHERE {}) {alias}",
        from_list(claim),
        ctx.where_read(claim.conjunction())
    ));
    Ok(Lookup { alias })
}

/// A number the compiled fragment computes, its sums as LATERAL items and
/// its ways of raising as conditions on the row. `unit` is the one the
/// column is declared in: a result in another, or one with a unit where
/// none is declared, is a failure, since the column shows the amount
/// alone.
fn computed_value(
    expr: &ValueExpr,
    unit: Option<&str>,
    env: &Env,
    ctx: &mut Ctx<'_>,
    laterals: &mut Vec<String>,
) -> Result<LiveValue, CompileReason> {
    let start = ctx.pending.len();
    let outside = std::mem::replace(&mut ctx.materialise, true);
    let operand = value_sql(expr, env, ctx);
    ctx.materialise = outside;
    let operand = operand?;
    let Some((amount, carried)) = operand.dd else {
        return Err(CompileReason::ComparisonShape {
            detail: "a derived value that is not an amount",
        });
    };
    let mut failures = Vec::new();
    for pending in ctx.pending.drain(start..).collect::<Vec<_>>() {
        match pending {
            Pending::Sum(sum) => {
                for probe in sum.body {
                    failures.push((probe.condition, class_of(&probe.report)));
                }
                if sum.can_meet_foreign {
                    failures.push((sum.kind_error, class_of(&sum.kind_report)));
                }
                failures.push((sum.range_error, "sum_range"));
                laterals.push(sum.lateral);
            }
            Pending::Covered(lateral) => laterals.push(lateral),
            Pending::Value(probe) => {
                failures.push((probe.condition, class_of(&probe.report)));
            }
        }
    }
    let declared = unit_sql(unit);
    if carried != declared {
        failures.push((
            format!("(({carried}) IS DISTINCT FROM {declared})"),
            "value",
        ));
    }
    Ok(LiveValue {
        sql: format!("({amount})::numeric"),
        failures,
    })
}

/// `max(x | body)` or `min(x | body)` as a whole value line, or a branch
/// of one: the extremum of an ordered position over the body's matches, as
/// a LATERAL aggregate. The kernel raises where the body does, where a
/// target is of another kind or cannot be computed, and where nothing
/// matches, in that order, and the row names each. Inside arithmetic it
/// stays refused.
fn extremum_value(
    op: ExtremumOp,
    value: &ValueExpr,
    body: &Prop,
    kind: &PredicateArgKind,
    env: &Env,
    ctx: &mut Ctx<'_>,
    laterals: &mut Vec<String>,
) -> Result<LiveValue, CompileReason> {
    if !matches!(
        kind,
        PredicateArgKind::Decimal
            | PredicateArgKind::Quantity(_)
            | PredicateArgKind::Date
            | PredicateArgKind::Timestamp
            | PredicateArgKind::Duration
    ) {
        return Err(CompileReason::ValueKind { kind: kind.clone() });
    }
    let queued = ctx.pending.len();
    let r = outside_consequent(ctx, |ctx| render_prop(body, env.clone(), ctx))?;
    if ctx.pending.len() != queued {
        return Err(CompileReason::UnvalidatedShape {
            detail: "an extremum body leaving a value unclosed".to_string(),
        });
    }
    if r.from.is_empty() {
        return Err(CompileReason::UnvalidatedShape {
            detail: "an extremum body binding no claims".to_string(),
        });
    }
    let lifted = lift(&r.probes);
    if !lifted.laterals.is_empty() {
        return Err(CompileReason::UnvalidatedShape {
            detail: "an extremum body raising before it binds a claim".to_string(),
        });
    }
    let mut rows = format!(
        "{} WHERE {}",
        from_list(&r),
        ctx.where_read(r.conjunction())
    );
    let mut target_failed = "extremum_kind";
    let (target, kind_test) = match value {
        ValueExpr::Term(Term::Var(v)) if !matches!(r.env.get(v), Some(Bound::Computed(_))) => {
            match r.env.get(v) {
                // As for a sum: over outer columns alone, PostgreSQL gives the
                // aggregate to the outer query.
                Some(Bound::Col(col)) => {
                    let (target, foreign) = column_value(col, kind)?;
                    rows = format!("(SELECT {target} AS v, {foreign} AS f FROM {rows}) v");
                    ("v.v".to_string(), "bool_or(v.f)".to_string())
                }
                Some(Bound::Lit(value)) => (literal_value(value, kind)?.sql, "false".to_string()),
                Some(Bound::Computed(_)) | None => {
                    return Err(CompileReason::UnvalidatedShape {
                        detail: format!("extremum target unbound: {v}"),
                    });
                }
            }
        }
        ValueExpr::Term(Term::Literal(value)) => {
            (literal_value(value, kind)?.sql, "false".to_string())
        }
        ValueExpr::Term(Term::Actor | Term::DecidedAt | Term::Wildcard) => {
            return Err(CompileReason::Construct {
                construct: "extremum of a target that is not a value",
            });
        }
        // NULL exactly on a row the kernel cannot compute, which the flag
        // reports.
        ValueExpr::Term(Term::Var(_))
        | ValueExpr::Arith { .. }
        | ValueExpr::Call { .. }
        | ValueExpr::Defined { .. }
        | ValueExpr::Sum { .. }
        | ValueExpr::Extremum { .. }
        | ValueExpr::ValueOf { .. }
        | ValueExpr::Cond { .. } => {
            let (amount, target) = computed_target(value, kind, &r.env, ctx)?;
            rows = format!("(SELECT {amount} AS v FROM {rows} OFFSET 0) v");
            target_failed = "value";
            (target, "bool_or(v.v IS NULL)".to_string())
        }
    };
    let alias = format!("l{}", ctx.counter);
    ctx.counter += 1;
    let aggregate = match op {
        ExtremumOp::Max => "max",
        ExtremumOp::Min => "min",
    };
    laterals.push(format!(
        "LATERAL (SELECT {aggregate}({target}) AS m, count(*) AS n, COALESCE({kind_test}, false) AS f FROM {rows}) {alias}"
    ));
    let mut failures: Vec<(String, &'static str)> = lifted
        .probes
        .into_iter()
        .map(|probe| (probe.condition, class_of(&probe.report)))
        .collect();
    failures.push((format!("{alias}.f"), target_failed));
    failures.push((format!("{alias}.n = 0"), "extremum_empty"));
    if target_failed == "value" {
        failures.push((range_error_sql(&format!("{alias}.m")), "value"));
    }
    Ok(LiveValue {
        sql: format!("{alias}.m"),
        failures,
    })
}

/// An extremum's target computed per matched row, over amounts alone: the
/// amount, and what of it, read as `v.v`, is compared. `max` would order a
/// fraction's exact form by its numerator, so one is refused unless it is
/// rounded to a written step, which has at most 28 places.
fn computed_target(
    expr: &ValueExpr,
    kind: &PredicateArgKind,
    env: &Env,
    ctx: &mut Ctx<'_>,
) -> Result<(String, String), CompileReason> {
    let unit = match kind {
        PredicateArgKind::Decimal => None,
        PredicateArgKind::Quantity(unit) => Some(unit),
        PredicateArgKind::Subject
        | PredicateArgKind::Bool
        | PredicateArgKind::Date
        | PredicateArgKind::Timestamp
        | PredicateArgKind::Duration
        | PredicateArgKind::CalendarSpan
        | PredicateArgKind::Collection
        | PredicateArgKind::Any => {
            return Err(CompileReason::Construct {
                construct: "an extremum of a calculation that is not an amount",
            });
        }
    };
    let target = arith::row_target(expr, unit, env, ctx);
    let (amount, fraction) = match target {
        // Its own words, without the lead that names a sum.
        Err(CompileReason::SumShape { detail }) => {
            return Err(CompileReason::Construct { construct: detail });
        }
        target => target?,
    };
    let compared = if !fraction {
        "v.v"
    } else if rounded_to_a_written_step(expr, ctx) {
        "trim_scale(div(v.v[1] * 1e28, v.v[2]) * 1e-28)"
    } else {
        return Err(CompileReason::Construct {
            construct: "an extremum of a fraction not rounded to a written step",
        });
    };
    Ok((amount, compared.to_string()))
}

/// Whether `expr`, or the figure it calls, is `round(_, <literal>)`.
fn rounded_to_a_written_step(expr: &ValueExpr, ctx: &Ctx<'_>) -> bool {
    match expr {
        ValueExpr::Call {
            builtin: Builtin::Round,
            args,
        } => matches!(args.as_slice(), [_, ValueExpr::Term(Term::Literal(_))]),
        ValueExpr::Defined { name, .. } => ctx
            .defs
            .get(name.as_str())
            .and_then(|definition| definition.body.as_value())
            .is_some_and(|body| rounded_to_a_written_step(body, ctx)),
        ValueExpr::Term(_)
        | ValueExpr::Arith { .. }
        | ValueExpr::Call { .. }
        | ValueExpr::Sum { .. }
        | ValueExpr::Extremum { .. }
        | ValueExpr::ValueOf { .. }
        | ValueExpr::Cond { .. } => false,
    }
}

/// The class a live row names for a way of raising.
fn class_of(report: &ErrorReport) -> &'static str {
    match report {
        ErrorReport::SumRange => "sum_range",
        ErrorReport::SumKind => "sum_kind",
        ErrorReport::SumTarget => "value",
        ErrorReport::Compare { .. } => "compare",
        ErrorReport::Value { .. } => "value",
        ErrorReport::Lifted { .. } => "scope",
    }
}
