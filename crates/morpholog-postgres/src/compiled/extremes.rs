//! Which keys a rule between two kinds of claim can fail for, from one
//! extreme of each side.
//!
//! `Buy(c, bid) and Sell(c, ask) implies bid < ask` compares every pair on
//! a contract. It fails for some pair on a contract exactly when the
//! contract's highest bid is not below its lowest ask. The extremes take
//! one read of each side where the pairs take a product, so the check asks
//! for them first and joins only the keys they name. An accepted act joins
//! nothing.
//!
//! The condition only ever narrows the search. Every pair that fails the
//! rule, or that the kernel could not order, shares a key the condition
//! names, so the verdict, the error and the witness stay those of the
//! query it is added to.

use std::collections::BTreeMap;

use morpholog_core::{
    CompareOp, Discipline, OrderedDomain, PredicateDecl, Prop, Term, ValueExpr, Var,
};

use super::keys::Held;
use super::{
    BoundedCases, ColRef, CompileReason, Ctx, Env, Ordered, columns, conjuncts_of, group_filter,
    in_order, joined, render_prop, seek_sql, value_sql,
};

#[derive(Debug)]
pub(super) struct Extremes {
    left: Side,
    right: Side,
    op: &'static str,
    /// Whether the rule fails on the left's highest against the right's
    /// lowest, or the other way round.
    left_highest: bool,
    /// The first shared variable's seek, as the violation query joins it.
    joined_on: Option<String>,
}

/// One claim pattern and the value the rule orders.
#[derive(Debug)]
struct Side {
    from: String,
    where_: String,
    /// The seek of each shared variable, in one order on both sides.
    keys: Vec<String>,
    /// The violation query's columns that are this pattern's own, with
    /// what they are here.
    columns: Vec<(ColRef, ColRef)>,
    value: String,
    /// The stored value is of another kind, which the kernel cannot order.
    foreign: String,
    unit: String,
}

impl Extremes {
    /// The extremes of `left implies right`, where that is two claim
    /// patterns and one ordering between a variable of each, and either
    /// pattern can match many claims for one key. `query` is what the
    /// violation query bound.
    pub(super) fn of(
        left: &Prop,
        right: &Prop,
        query: &BTreeMap<Var, ColRef>,
        ctx: &mut Ctx<'_>,
    ) -> Result<Option<Self>, CompileReason> {
        let [one @ Prop::Claim { .. }, other @ Prop::Claim { .. }] = conjuncts_of(left)[..] else {
            return Ok(None);
        };
        let [
            Prop::Compare {
                op,
                domain,
                left: low,
                right: high,
            },
        ] = conjuncts_of(right)[..]
        else {
            return Ok(None);
        };
        let (ValueExpr::Term(Term::Var(x)), ValueExpr::Term(Term::Var(y))) = (&**low, &**high)
        else {
            return Ok(None);
        };
        let one_env = render_prop(one, Env::new(), ctx)?.env;
        let other_env = render_prop(other, Env::new(), ctx)?.env;
        let shared: Vec<Var> = one_env
            .keys()
            .filter(|v| other_env.contains_key(*v))
            .cloned()
            .collect();
        if shared.contains(x) || shared.contains(y) {
            return Ok(None);
        }
        // A key that names one claim on either side makes the pairs no
        // more than the claims.
        if names_one(one, &shared, ctx) || names_one(other, &shared, ctx) {
            return Ok(None);
        }
        let (on_left, on_right) = match (one_env.contains_key(x), one_env.contains_key(y)) {
            (true, false) => (one, other),
            (false, true) => (other, one),
            _ => return Ok(None),
        };
        let (Some(left), Some(right)) = (
            Side::of(on_left, x, *domain, &shared, query, ctx)?,
            Side::of(on_right, y, *domain, &shared, query, ctx)?,
        ) else {
            return Ok(None);
        };
        Ok(Some(Self {
            left,
            right,
            op: in_order(*op),
            left_highest: matches!(op, CompareOp::Lt | CompareOp::Le),
            joined_on: shared.first().and_then(|v| query.get(v)).map(seek_sql),
        }))
    }

    /// The condition on the violation query's own columns. A case binds
    /// one pattern's columns, so its own rows give that side's extreme,
    /// and the other side is read for the keys they carry: no row the
    /// pairs would not have read. `None` where a case binds neither
    /// pattern alone.
    pub(super) fn condition(&self, cases: Option<&BoundedCases>) -> Option<String> {
        let searches = match cases {
            None => vec![self.search(&self.left, None)],
            Some(cases) => cases
                .groups()
                .iter()
                .map(|(held, members)| {
                    [&self.left, &self.right].into_iter().find_map(|side| {
                        let own = side.own(held)?;
                        Some(self.search(side, Some(&group_filter(&own, members))))
                    })
                })
                .collect::<Option<Vec<_>>>()?,
        };
        if searches.is_empty() {
            return None;
        }
        let failing = searches.join("\nUNION ALL\n");
        Some(match &self.joined_on {
            Some(seek) => format!("({seek}) = ANY (ARRAY(\n{failing}))"),
            None => format!("EXISTS (\n{failing})"),
        })
    }

    /// The first key of every group that can fail, the group's extreme
    /// taken over `driver`'s rows of the cases.
    fn search(&self, driver: &Side, cases: Option<&str>) -> String {
        let driver_is_left = std::ptr::eq(driver, &self.left);
        let other = if driver_is_left {
            &self.right
        } else {
            &self.left
        };
        let (l, r) = if driver_is_left {
            ("a", "b")
        } else {
            ("b", "a")
        };
        let highest = driver_is_left == self.left_highest;
        let keys = |of: &[String], end: &str| -> String {
            of.iter()
                .enumerate()
                .map(|(i, key)| format!("{key} AS k{i}{end}"))
                .collect()
        };
        let group = if driver.keys.is_empty() {
            String::new()
        } else {
            let places: Vec<String> = (1..=driver.keys.len()).map(|i| i.to_string()).collect();
            format!(" GROUP BY {}", places.join(", "))
        };
        let cases = cases.map(|c| format!(" AND ({c})")).unwrap_or_default();
        let same_key: String = other
            .keys
            .iter()
            .enumerate()
            .map(|(i, key)| format!(" AND {key} = a.k{i}"))
            .collect();
        format!(
            "SELECT {} FROM (SELECT {}{} FROM {} WHERE {}{cases}{group}) a, \
             LATERAL (SELECT {} FROM {} WHERE {}{same_key}) b \
             WHERE a.f OR b.f OR a.lo <> a.hi OR b.lo <> b.hi OR a.lo <> b.lo \
             OR NOT ({l}.x {} {r}.x)",
            if driver.keys.is_empty() { "1" } else { "a.k0" },
            keys(&driver.keys, ", "),
            driver.extreme(highest),
            driver.from,
            driver.where_,
            other.extreme(!highest),
            other.from,
            other.where_,
            self.op,
        )
    }
}

impl Side {
    fn of(
        pattern: &Prop,
        value: &Var,
        domain: OrderedDomain,
        shared: &[Var],
        query: &BTreeMap<Var, ColRef>,
        ctx: &mut Ctx<'_>,
    ) -> Result<Option<Self>, CompileReason> {
        let r = render_prop(pattern, Env::new(), ctx)?;
        let operand = value_sql(&ValueExpr::Term(Term::Var(value.clone())), &r.env, ctx)?;
        let (value, foreign, unit) = match (domain, operand.dd, operand.ordered) {
            (OrderedDomain::Decimal, Some((amount, unit)), _) => {
                let foreign = format!("{amount} IS NULL");
                // No unit is told from every unit, an empty one too.
                (amount, foreign, format!("COALESCE('=' || {unit}, '')"))
            }
            (
                OrderedDomain::Timestamp,
                _,
                Ordered::Timestamp {
                    nanos: sql,
                    well_typed,
                    ..
                },
            )
            | (
                OrderedDomain::Date,
                _,
                Ordered::Date {
                    ordinal: sql,
                    well_typed,
                    ..
                },
            ) => (sql, format!("NOT {well_typed}"), "''".to_string()),
            _ => return Ok(None),
        };
        let own = columns(&r.env);
        let keys = shared
            .iter()
            .filter_map(|v| own.get(v))
            .map(seek_sql)
            .collect();
        let columns = own
            .iter()
            .filter_map(|(v, col)| Some((query.get(v)?.clone(), col.clone())))
            .collect();
        Ok(Some(Self {
            from: super::from_list(&r),
            where_: joined(&r.where_),
            keys,
            columns,
            value,
            foreign,
            unit,
        }))
    }

    fn own(&self, held: &[Held]) -> Option<Vec<Held>> {
        held.iter()
            .map(|held| {
                held.over(|col| {
                    let (_, own) = self.columns.iter().find(|(query, _)| query == col)?;
                    Some(own.clone())
                })
            })
            .collect()
    }

    fn extreme(&self, highest: bool) -> String {
        format!(
            "{}({}) AS x, bool_or({}) AS f, min({unit}) AS lo, max({unit}) AS hi",
            if highest { "max" } else { "min" },
            self.value,
            self.foreign,
            unit = self.unit,
        )
    }
}

/// Whether the shared variables and literals of a pattern fix a key its
/// predicate declares unique.
fn names_one(pattern: &Prop, shared: &[Var], ctx: &Ctx<'_>) -> bool {
    let Prop::Claim { predicate, args } = pattern else {
        return false;
    };
    let Some(decl) = ctx.decls.get(predicate.as_str()) else {
        return false;
    };
    let decl: &PredicateDecl = decl;
    let fixed = |field: &String| {
        decl.args
            .iter()
            .position(|a| a.name == *field)
            .and_then(|i| args.get(i))
            .is_some_and(|term| match term {
                Term::Literal(_) => true,
                Term::Var(v) => shared.contains(v),
                Term::Wildcard | Term::Actor | Term::DecidedAt => false,
            })
    };
    decl.disciplines.iter().any(|d| match d {
        Discipline::UniqueBy { fields } | Discipline::CurrentPointerBy { fields } => {
            fields.iter().all(fixed)
        }
        Discipline::EffectiveBy { keys, on, .. } => keys.iter().all(fixed) && fixed(on),
        Discipline::AppendOnly | Discipline::SupersededVia { .. } => false,
    })
}
