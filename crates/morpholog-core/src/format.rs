//! Human-readable pretty-printer for [`Program`]s and their components.
//!
//! Renders IR as readable indented text for test panics, CLI output,
//! and kernel diagnostics.
//!
//! Two contracts, told apart by signature. Renderers that take a
//! [`Program`] (`format_program`, `canonical_hash`, the `*_source`
//! helpers) emit source that round-trips through `parse_program`. The
//! decl-free inline helpers emit display text that may not reparse.
//!
//! Statement bodies expand vertically, one concept per line. Output
//! ends with a newline, and so does each section helper's block.
//!
//! The matches are exhaustive, so a new IR variant cannot compile
//! without a rendering.

use crate::fold::average_fits;
use crate::{
    ArithOp, Claim, CompareOp, Definition, DerivedClaim, Discipline, Intent, Invariant,
    InvariantOrigin, LiteralDecimal, OrderedDomain, PredicateDecl, Program, Prop, Stmt, Term,
    Transformation, Value, ValueExpr, Var,
};

/// The surface token for an ordered comparison, used by the formatter
/// and the checker's diagnostics. The parser holds the inverse mapping;
/// the round-trip test keeps them in step.
pub fn compare_token(op: CompareOp, domain: OrderedDomain) -> &'static str {
    match (domain, op) {
        (OrderedDomain::Decimal, CompareOp::Le) => "<=",
        (OrderedDomain::Decimal, CompareOp::Lt) => "<",
        (OrderedDomain::Decimal, CompareOp::Ge) => ">=",
        (OrderedDomain::Decimal, CompareOp::Gt) => ">",
        (OrderedDomain::Date, CompareOp::Le) => "on_or_before",
        (OrderedDomain::Date, CompareOp::Lt) => "before",
        (OrderedDomain::Date, CompareOp::Ge) => "on_or_after",
        (OrderedDomain::Date, CompareOp::Gt) => "after",
        // Instants: "at" suits a point in time; strictly_* makes the
        // boundary explicit.
        (OrderedDomain::Timestamp, CompareOp::Le) => "at_or_before",
        (OrderedDomain::Timestamp, CompareOp::Lt) => "strictly_before",
        (OrderedDomain::Timestamp, CompareOp::Ge) => "at_or_after",
        (OrderedDomain::Timestamp, CompareOp::Gt) => "strictly_after",
        // Spans compare as lengths: `counted no_longer_than allowed`.
        (OrderedDomain::Duration, CompareOp::Le) => "no_longer_than",
        (OrderedDomain::Duration, CompareOp::Lt) => "shorter_than",
        (OrderedDomain::Duration, CompareOp::Ge) => "no_shorter_than",
        (OrderedDomain::Duration, CompareOp::Gt) => "longer_than",
    }
}

/// The surface token for a binary arithmetic operator. Infix operators
/// (`is_infix`) print between their operands, the rest as `token(l, r)`.
/// The parser holds the inverse mapping; the round-trip test keeps them
/// in step.
pub(crate) fn arith_token(op: ArithOp) -> &'static str {
    match op {
        ArithOp::Add => "+",
        ArithOp::Sub => "-",
        ArithOp::Mul => "*",
        ArithOp::Div => "/",
        ArithOp::Mod => "%",
    }
}

/// Which canonical encoding `sha256:` names. A move here gives every
/// programme it renders differently a new hash, and the gallery's identity
/// golden records the encoding so it can tell that move from an accidental
/// one. Encoding 1 rendered a literal as its author spelled it. Encoding 2
/// renders every literal in its one spelling. Encoding 3 brackets the
/// arithmetic in and around a lookup's `default`: `(value P(_) default 10) - 2`
/// and `value P(_) default (10 - 2)` had one rendering, and so one hash,
/// everywhere but as a side of a comparison. Neither has it now.
pub const CANONICAL_ENCODING: u32 = 3;

/// The content hash of a programme: `sha256:<hex>`, where the prefix
/// names SHA-256 over the canonical encoding ([`CANONICAL_ENCODING`]), a
/// stable positional rendering of the IR, not [`format_program`], whose
/// output may evolve. It identifies the rules, not the file: formatting,
/// comments, and surface spellings that lower to the same IR (named vs
/// positional patterns, `P1Y` vs `P12M`) do not change it. Whatever the encoding leaves out is either irrelevant to
/// meaning or fixed by validation, so the identity is a promise about
/// validated programmes; an invalid one may share a valid one's hash.
pub fn canonical_hash(p: &Program) -> String {
    crate::digest::sha256_text(canonical_preimage(p).as_bytes())
}

/// The bytes `canonical_hash` digests: the canonical encoding
/// ([`CANONICAL_ENCODING`]) that `sha256:` names. Pinned for every
/// programme it can already express; a new construct may only add
/// rendering for itself.
pub(crate) fn canonical_preimage(p: &Program) -> String {
    // Positional, so a nicer spelling in the formatter never moves the
    // hash. The declaration table is still needed for a `value` lookup
    // whose hole is not its first wildcard, which has no positional form.
    let naming = claim_naming(p);
    render_program(
        p,
        FormatContext {
            naming: Some(&naming),
            named_canonical: false,
        },
    )
}

/// The declaration tables the named forms resolve names from, when the
/// caller holds a whole programme: a predicate's fields, a definition's
/// parameters (a generated selector's included).
struct Naming<'a> {
    predicates: std::collections::HashMap<&'a str, &'a PredicateDecl>,
    definitions: std::collections::HashMap<&'a str, &'a [Var]>,
}

/// What every formatting call carries. `naming` supplies field and
/// parameter names; it is `None` for diagnostic display text (rejection
/// reasons, witnesses). `named_canonical` turns on the human-facing form,
/// where wildcard runs print named, a subtraction from the literal `0`
/// prints as `-x`, and a count or an average as `count` or `avg`; off, the rendering is the stable positional one
/// the hash uses. In either mode, a `value` lookup whose
/// hole is not its first wildcard prints named when it can, because the
/// positional text would reparse differently.
#[derive(Clone, Copy)]
pub(crate) struct FormatContext<'a> {
    naming: Option<&'a Naming<'a>>,
    named_canonical: bool,
}

impl FormatContext<'_> {
    /// Decl-free positional rendering: diagnostics and inline helpers.
    pub(crate) const DIAGNOSTIC: FormatContext<'static> = FormatContext {
        naming: None,
        named_canonical: false,
    };

    fn predicate(&self, name: &str) -> Option<&PredicateDecl> {
        self.naming.and_then(|n| n.predicates.get(name).copied())
    }
}

/// The name tables for the named form. Duplicate names and repeated
/// fields or parameters are left out: such programmes do not validate,
/// and named text for them would resolve wrongly.
fn claim_naming(p: &Program) -> Naming<'_> {
    fn unique<'a, T: Copy>(
        items: impl Iterator<Item = (&'a str, T, Vec<&'a str>)> + Clone,
    ) -> std::collections::HashMap<&'a str, T> {
        let mut counts = std::collections::HashMap::new();
        for (name, _, _) in items.clone() {
            *counts.entry(name).or_insert(0usize) += 1;
        }
        items
            .filter(|(name, _, _)| counts[name] == 1)
            .filter(|(_, _, names)| {
                let mut seen = std::collections::HashSet::new();
                names.iter().all(|n| seen.insert(*n))
            })
            .map(|(name, item, _)| (name, item))
            .collect()
    }
    Naming {
        predicates: unique(p.predicates.iter().map(|d| {
            (
                d.name.as_str(),
                d,
                d.args.iter().map(|a| a.name.as_str()).collect(),
            )
        })),
        definitions: unique(p.definitions.iter().map(|d| {
            (
                d.name.as_str(),
                d.parameters.as_slice(),
                d.parameters.iter().map(Var::as_str).collect(),
            )
        })),
    }
}

/// The longest run of consecutive wildcards. Two or more in a row
/// trigger the named form.
fn max_wildcard_run(args: &[Term]) -> usize {
    let mut best = 0;
    let mut run = 0;
    for t in args {
        if matches!(t, Term::Wildcard) {
            run += 1;
            best = best.max(run);
        } else {
            run = 0;
        }
    }
    best
}

/// Top-level entry. Returns a multi-line string terminated by a
/// final `\n`, so callers can write directly to a stream or append
/// to an existing buffer.
pub fn format_program(p: &Program) -> String {
    let naming = claim_naming(p);
    render_program(
        p,
        FormatContext {
            naming: Some(&naming),
            named_canonical: true,
        },
    )
}

fn render_program(p: &Program, ctx: FormatContext) -> String {
    let mut out = String::new();
    out.push_str(&format!("program {}\n", p.name));

    // Predicates first, so the reader knows the vocabulary before any
    // claim uses it.
    if !p.predicates.is_empty() {
        out.push('\n');
        for decl in &p.predicates {
            out.push_str(&format_predicate_decl(decl));
        }
    }

    // Intents get their own section after predicates.
    if !p.intents.is_empty() {
        out.push('\n');
        for decl in &p.intents {
            out.push_str(&format_intent_decl(decl));
        }
    }

    for def in &p.definitions {
        // Omit by origin, not name: printing a generated selector would
        // make it authored on reparse, and an authored definition of the
        // same name must still print.
        if def.origin == crate::ir::DefinitionOrigin::Discipline {
            continue;
        }
        out.push('\n');
        out.push_str(&format_definition(def, ctx));
    }

    for inv in &p.invariants {
        // Discipline invariants come back from the declaration clauses
        // on reparse; printing them would duplicate them.
        if inv.origin == InvariantOrigin::Discipline {
            continue;
        }
        out.push('\n');
        out.push_str(&format_invariant(inv, ctx));
    }

    for t in &p.transformations {
        out.push('\n');
        out.push_str(&format_transformation(t, ctx));
    }

    for d in &p.derived_claims {
        out.push('\n');
        out.push_str(&format_derived_claim(d, ctx));
    }

    out
}

/// Render a single [`PredicateDecl`] as one line:
/// `predicate Name(arg1: Kind, arg2: Kind)`.
pub(crate) fn format_predicate_decl(decl: &PredicateDecl) -> String {
    let args: Vec<String> = decl
        .args
        .iter()
        .map(|a| format!("{}: {}", a.name, a.kind))
        .collect();
    let mut out = format!("predicate {}({})\n", decl.name, args.join(", "));
    for discipline in &decl.disciplines {
        out.push_str(&indent(1));
        out.push_str(&match discipline {
            Discipline::UniqueBy { fields } => format!("unique by ({})", fields.join(", ")),
            Discipline::AppendOnly => "append only".to_string(),
            Discipline::EffectiveBy { keys, on, partial } => {
                let gap = if *partial { " partial" } else { "" };
                format!("effective by ({}) on ({on}){gap}", keys.join(", "))
            }
            Discipline::CurrentPointerBy { fields } => {
                format!("current pointer by ({})", fields.join(", "))
            }
            Discipline::SupersededVia { lineage } => format!("superseded via {lineage}"),
        });
        out.push('\n');
    }
    out
}

/// Render a single [`crate::IntentDecl`] as one line:
/// `intent Name(arg1: Kind, arg2: Kind)`.
pub(crate) fn format_intent_decl(decl: &crate::IntentDecl) -> String {
    let args: Vec<String> = decl
        .args
        .iter()
        .map(|a| format!("{}: {}", a.name, a.kind))
        .collect();
    format!("intent {}({})\n", decl.name, args.join(", "))
}

/// Render a [`Definition`] in the invariant block shape:
/// `define name(params):` with the body indented.
pub(crate) fn format_definition(def: &Definition, ctx: FormatContext) -> String {
    let params: Vec<String> = def.parameters.iter().map(ToString::to_string).collect();
    let mut out = String::new();
    match &def.body {
        crate::ir::DefinitionBody::Prop(body) => {
            out.push_str(&format!("define {}({}):\n", def.name, params.join(", ")));
            out.push_str(&indent(1));
            out.push_str(&fmt_prop(body, ctx));
        }
        crate::ir::DefinitionBody::Value(body) => {
            out.push_str(&format!(
                "define {}({}) = ({})",
                def.name,
                params.join(", "),
                fmt_value(body, ctx)
            ));
        }
    }
    out.push('\n');
    out
}

pub(crate) fn format_invariant(inv: &Invariant, ctx: FormatContext) -> String {
    let mut out = String::new();
    // The surface has no version syntax, so `version` is omitted.
    // The totality declaration is authored, so it is printed.
    match &inv.totality_for {
        Some(p) => out.push_str(&format!("invariant {} total over {p}:\n", inv.name)),
        None => out.push_str(&format!("invariant {}:\n", inv.name)),
    }
    out.push_str(&indent(1));
    out.push_str(&fmt_prop(&inv.body, ctx));
    out.push('\n');
    out
}

pub(crate) fn format_transformation(t: &Transformation, ctx: FormatContext) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "transformation {}({}):\n",
        t.name,
        t.parameters
            .iter()
            .enumerate()
            .map(|(i, p)| match t.declared_kinds.get(i) {
                Some(Some(kind)) => format!("{p}: {kind}"),
                _ => p.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    ));
    for stmt in &t.body {
        out.push_str(&fmt_stmt(stmt, 1, ctx));
        out.push('\n');
    }
    out
}

pub(crate) fn format_derived_claim(d: &DerivedClaim, ctx: FormatContext) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "derived {}({}):\n",
        d.predicate,
        d.keys
            .iter()
            .map(Var::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push_str(&indent(1));
    out.push_str(&format!("over {}\n", fmt_prop(&d.domain, ctx)));
    for v in &d.values {
        out.push_str(&indent(1));
        out.push_str(&format!("value {} = {}\n", v.name, fmt_value(&v.expr, ctx)));
    }
    out
}

// ============================================================
// Statement formatting
// ============================================================

/// `name: ` when a gate has a name, empty otherwise.
fn rule_label(name: Option<&crate::ir::RuleName>) -> String {
    name.map_or_else(String::new, |n| format!("{n}: "))
}

fn fmt_stmt(s: &Stmt, depth: usize, ctx: FormatContext) -> String {
    let pad = indent(depth);
    match s {
        Stmt::Require { prop: p, name } => {
            format!(
                "{pad}require {}{}",
                rule_label(name.as_ref()),
                fmt_prop(p, ctx)
            )
        }
        Stmt::BindOne { prop: p, name } => {
            // A claim pattern or a definition call; both render as
            // `Name(args)` and reparse to themselves. The parser cannot
            // produce anything else, so nothing else would read back.
            assert!(
                matches!(p, Prop::Claim { .. } | Prop::Defined { .. }),
                "format_stmt: bind takes a claim or a defined call; got {p:?}",
            );
            format!(
                "{pad}bind {}{}",
                rule_label(name.as_ref()),
                fmt_prop(p, ctx)
            )
        }
        Stmt::Let { name, value } => {
            format!("{pad}let {name} = {}", fmt_value(value, ctx))
        }
        Stmt::LetNewSubject { name } => {
            format!("{pad}let {name} = new Subject()")
        }
        Stmt::Assert(c) => format!("{pad}admit {}", format_claim(c)),
        Stmt::Retract { predicate, args } => {
            format!(
                "{pad}retract {}",
                fmt_predicate_call(predicate.as_str(), args, ctx)
            )
        }
        Stmt::Emit(i) => format!("{pad}emit {}", format_intent(i)),
        Stmt::For {
            binding,
            collection,
            body,
        } => {
            format!(
                "{pad}for {binding} in {}:\n{}",
                fmt_value(collection, ctx),
                fmt_block(body, depth + 1, ctx)
            )
        }
        Stmt::ForEach {
            predicate,
            args,
            body,
        } => {
            format!(
                "{pad}for {}:\n{}",
                fmt_predicate_call(predicate.as_str(), args, ctx),
                fmt_block(body, depth + 1, ctx)
            )
        }
        Stmt::If {
            when,
            then,
            otherwise,
        } => {
            let mut out = format!(
                "{pad}if {}:\n{}",
                fmt_prop(when, ctx),
                fmt_block(then, depth + 1, ctx)
            );
            if !otherwise.is_empty() {
                out.push_str(&format!(
                    "\n{pad}else:\n{}",
                    fmt_block(otherwise, depth + 1, ctx)
                ));
            }
            out
        }
    }
}

/// An indented statement block, one statement per line.
fn fmt_block(body: &[Stmt], depth: usize, ctx: FormatContext) -> String {
    body.iter()
        .map(|inner| fmt_stmt(inner, depth, ctx))
        .collect::<Vec<_>>()
        .join("\n")
}

// ============================================================
// Expression formatting
// ============================================================

/// One-line rendering of a [`Prop`], for kernel diagnostics (rejection
/// reasons, multi-match errors) and read-side text (`inspect controls`,
/// `guarantees`).
///
/// **Display only, not source.** Without a declaration table, a `value`
/// lookup whose hole is not its first wildcard prints positionally, which
/// would reparse differently. Use [`format_prop_source`] and its
/// siblings for source.
pub fn format_prop_inline(p: &Prop) -> String {
    fmt_prop(p, FormatContext::DIAGNOSTIC)
}

fn fmt_prop(p: &Prop, ctx: FormatContext) -> String {
    // Composite sub-propositions are always parenthesised: verbose, but
    // unambiguous, and harmless to the parser.
    fn prop_primary(p: &Prop, ctx: FormatContext) -> String {
        match p {
            Prop::Claim { predicate, args } => fmt_predicate_call(predicate.as_str(), args, ctx),
            Prop::Defined { name, args } => fmt_defined_call(name.as_str(), args, ctx),
            // `pre(...)` is function-call-shape; no outer parens needed.
            Prop::Pre(inner) => format!("pre({})", fmt_prop(inner, ctx)),
            Prop::Implies { .. }
            | Prop::Exists { .. }
            | Prop::And(_)
            | Prop::Or(_)
            | Prop::Not(_)
            | Prop::Xor(..)
            | Prop::Eq(..)
            | Prop::Neq(..)
            | Prop::Compare { .. }
            | Prop::Forall { .. }
            | Prop::In(..) => format!("({})", fmt_prop(p, ctx)),
        }
    }

    match p {
        Prop::Claim { predicate, args } => fmt_predicate_call(predicate.as_str(), args, ctx),
        // Renders like a claim; the parser resolves it by name.
        Prop::Defined { name, args } => fmt_defined_call(name.as_str(), args, ctx),

        // Comparators relate two value expressions.
        Prop::Eq(l, r) => format!("{} = {}", value_primary(l, ctx), value_primary(r, ctx)),
        Prop::Compare {
            op,
            domain,
            left,
            right,
        } => format!(
            "{} {} {}",
            value_primary(left, ctx),
            compare_token(*op, *domain),
            value_primary(right, ctx)
        ),
        Prop::Neq(lhs, rhs) => {
            format!("{} != {}", value_primary(lhs, ctx), value_primary(rhs, ctx))
        }
        Prop::In(elem, coll) => format!("{} in {}", format_term(elem), fmt_value(coll, ctx)),

        // Boolean composition: prefix `not`, infix `and`/`or`/`implies`.
        Prop::Pre(inner) => format!("pre({})", fmt_prop(inner, ctx)),
        Prop::Not(inner) => format!("not {}", prop_primary(inner, ctx)),
        Prop::And(props) => {
            let inner: Vec<String> = props.iter().map(|p| prop_primary(p, ctx)).collect();
            inner.join(" and ")
        }
        Prop::Or(props) => {
            let inner: Vec<String> = props.iter().map(|p| prop_primary(p, ctx)).collect();
            inner.join(" or ")
        }
        Prop::Xor(left, right) => {
            format!(
                "{} xor {}",
                prop_primary(left, ctx),
                prop_primary(right, ctx)
            )
        }
        Prop::Implies { left, right } => {
            format!(
                "{} implies {}",
                prop_primary(left, ctx),
                prop_primary(right, ctx)
            )
        }

        // Quantifiers: colon-block form.
        Prop::Exists { binding, body } => {
            format!("exists {binding}: {}", fmt_prop(body, ctx))
        }
        Prop::Forall {
            binding,
            source,
            body,
        } => {
            // The parser builds `forall x in coll:` as
            // `Prop::In(Term::Var(x), coll)`; print that shape back the
            // same way, and any other source as a proposition.
            let source_text = match source.as_ref() {
                Prop::In(Term::Var(b), coll) if b == binding => fmt_value(coll, ctx),
                Prop::Claim { .. }
                | Prop::Defined { .. }
                | Prop::Implies { .. }
                | Prop::Exists { .. }
                | Prop::And(_)
                | Prop::Or(_)
                | Prop::Pre(_)
                | Prop::Not(_)
                | Prop::Xor(..)
                | Prop::Eq(..)
                | Prop::Neq(..)
                | Prop::Compare { .. }
                | Prop::Forall { .. }
                | Prop::In(..) => prop_primary(source, ctx),
            };
            format!("forall {binding} in {source_text}: {}", fmt_prop(body, ctx))
        }
    }
}

/// The decimal literal `0` itself, by scale: `0.0 - x` is not `-x`.
fn is_literal_zero(e: &ValueExpr) -> bool {
    matches!(
        e,
        ValueExpr::Term(Term::Literal(Value::Decimal(d))) if *d == LiteralDecimal::ZERO
    )
}

/// The decimal literal `1` itself, by scale: a sum of `1.0` is no `count`.
fn is_literal_one(e: &ValueExpr) -> bool {
    matches!(
        e,
        ValueExpr::Term(Term::Literal(Value::Decimal(d))) if *d == LiteralDecimal::ONE
    )
}

/// The target and body of a quotient that `avg(target | body)` expands
/// to: a sum over the count of the very same body. Bodies that only mean
/// the same, such as a name against `_`, would reparse to other IR, and
/// one too large to write out would not reparse at all.
fn as_average(e: &ValueExpr) -> Option<(&ValueExpr, &Prop)> {
    let ValueExpr::Arith {
        op: ArithOp::Div,
        left,
        right,
    } = e
    else {
        return None;
    };
    match (&**left, &**right) {
        (
            ValueExpr::Sum { value, body, .. },
            ValueExpr::Sum {
                value: one,
                body: counted,
                ..
            },
        ) if is_literal_one(one) && body == counted && average_fits(value, body) => {
            Some((value, body))
        }
        _ => None,
    }
}

/// Render a value expression for an operand position. Infix arithmetic
/// is parenthesised; everything else ends where it is seen to end, but
/// for a lookup with a `default`, which arithmetic brackets on its left.
fn value_primary(e: &ValueExpr, ctx: FormatContext) -> String {
    match e {
        ValueExpr::Term(t) => format_term(t),
        ValueExpr::Arith { .. } if ctx.named_canonical && as_average(e).is_some() => {
            fmt_value(e, ctx)
        }
        ValueExpr::Arith { .. } => {
            format!("({})", fmt_value(e, ctx))
        }
        ValueExpr::Sum { .. }
        | ValueExpr::Extremum { .. }
        | ValueExpr::ValueOf { .. }
        | ValueExpr::Cond { .. }
        | ValueExpr::Call { .. }
        | ValueExpr::Defined { .. } => fmt_value(e, ctx),
    }
}

/// Inline rendering that reparses to the same IR. Like the `_inline`
/// helpers, but with the programme's declaration table, so a `value`
/// lookup whose hole is not its first wildcard prints in named form.
/// Use these for source output (`check --ir`); `_inline` is for display.
pub fn format_prop_source(p: &Program, prop: &Prop) -> String {
    let naming = claim_naming(p);
    fmt_prop(
        prop,
        FormatContext {
            naming: Some(&naming),
            named_canonical: false,
        },
    )
}

/// See [`format_prop_source`].
pub fn format_value_source(p: &Program, e: &ValueExpr) -> String {
    let naming = claim_naming(p);
    fmt_value(
        e,
        FormatContext {
            naming: Some(&naming),
            named_canonical: false,
        },
    )
}

/// See [`format_prop_source`].
pub fn format_stmt_source(p: &Program, s: &Stmt, depth: usize) -> String {
    let naming = claim_naming(p);
    fmt_stmt(
        s,
        depth,
        FormatContext {
            naming: Some(&naming),
            named_canonical: false,
        },
    )
}

pub(crate) fn fmt_value(e: &ValueExpr, ctx: FormatContext) -> String {
    match e {
        ValueExpr::Term(t) => format_term(t),
        ValueExpr::Sum {
            value,
            body,
            seed: _,
        } => {
            if ctx.named_canonical && is_literal_one(value) {
                return format!("count({})", fmt_prop(body, ctx));
            }
            format!("sum({} | {})", fmt_value(value, ctx), fmt_prop(body, ctx))
        }
        ValueExpr::Extremum { op, value, body } => {
            format!(
                "{}({} | {})",
                op.as_str(),
                fmt_value(value, ctx),
                fmt_prop(body, ctx)
            )
        }
        ValueExpr::ValueOf {
            predicate,
            args,
            extract,
            default,
        } => {
            // Not a style choice. If the hole is the first wildcard,
            // positional text reparses to this IR, so it stays positional.
            // Otherwise positional would pick the wrong hole, so it prints
            // named. Without a table (only in invalid IR) it falls back
            // to positional.
            let first_wildcard = args.iter().position(|t| matches!(t, Term::Wildcard));
            let base = if first_wildcard == Some(*extract) || first_wildcard.is_none() {
                format!(
                    "value {}",
                    fmt_predicate_call(predicate.as_str(), args, FormatContext::DIAGNOSTIC)
                )
            } else {
                format!(
                    "value {}",
                    named_value_lookup(predicate.as_str(), args, *extract, ctx)
                )
            };
            match default {
                Some(d) => format!("{base} default {}", value_primary(d, ctx)),
                None => base,
            }
        }
        ValueExpr::Arith { op, left, right } => {
            if ctx.named_canonical
                && let Some((target, body)) = as_average(e)
            {
                return format!("avg({} | {})", fmt_value(target, ctx), fmt_prop(body, ctx));
            }
            if ctx.named_canonical && *op == ArithOp::Sub && is_literal_zero(left) {
                return format!("-{}", value_primary(right, ctx));
            }
            // A `default` takes everything to its right.
            let open = matches!(
                **left,
                ValueExpr::ValueOf {
                    default: Some(_),
                    ..
                }
            );
            let left = if open {
                format!("({})", fmt_value(left, ctx))
            } else {
                value_primary(left, ctx)
            };
            format!("{left} {} {}", arith_token(*op), value_primary(right, ctx))
        }
        // Every builtin renders as `name(args)`.
        ValueExpr::Call { builtin, args } => format!(
            "{}({})",
            builtin.name(),
            args.iter()
                .map(|a| fmt_value(a, ctx))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ValueExpr::Defined { name, args } => format!(
            "{name}({})",
            args.iter()
                .map(|a| fmt_value(a, ctx))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        // Function-shaped, like a builtin.
        ValueExpr::Cond {
            when,
            then,
            otherwise,
        } => format!(
            "if({}, {}, {})",
            fmt_prop(when, ctx),
            fmt_value(then, ctx),
            fmt_value(otherwise, ctx)
        ),
    }
}

// ============================================================
// Leaf formatting
// ============================================================

/// The named spelling of a `value` lookup whose hole is not its first
/// wildcard: the hole as `field: _`, constrained fields in declaration
/// order, the rest behind `..`. Falls back to positional when the table
/// cannot resolve the predicate, which only invalid hand-built IR does.
fn named_value_lookup(
    predicate: &str,
    args: &[Term],
    extract: usize,
    ctx: FormatContext,
) -> String {
    if let Some(decl) = ctx.predicate(predicate)
        && decl.args.len() == args.len()
        && matches!(args.get(extract), Some(Term::Wildcard))
    {
        let mut elided = false;
        let mut parts: Vec<String> = Vec::with_capacity(args.len());
        for (position, (field, term)) in decl.args.iter().zip(args).enumerate() {
            if position == extract {
                parts.push(format!("{}: _", field.name));
            } else if matches!(term, Term::Wildcard) {
                elided = true;
            } else {
                parts.push(format!("{}: {}", field.name, format_term(term)));
            }
        }
        if elided {
            parts.push("..".to_string());
        }
        return format!("{predicate}({})", parts.join(", "));
    }
    fmt_predicate_call(predicate, args, FormatContext::DIAGNOSTIC)
}

fn fmt_predicate_call(predicate: &str, args: &[Term], ctx: FormatContext) -> String {
    if ctx.named_canonical
        && let Some(decl) = ctx.predicate(predicate)
        && decl.args.len() == args.len()
    {
        let fields = decl.args.iter().map(|a| a.name.as_str());
        return named_or_positional(predicate, fields, args);
    }
    positional_call(predicate, args)
}

/// A definition call, named by its parameters under the same rule as a
/// claim pattern by its fields. Branch on the variant, not the name: a
/// definition may share its name with a predicate in invalid IR.
fn fmt_defined_call(name: &str, args: &[Term], ctx: FormatContext) -> String {
    if ctx.named_canonical
        && let Some(parameters) = ctx.naming.and_then(|n| n.definitions.get(name))
        && parameters.len() == args.len()
    {
        return named_or_positional(name, parameters.iter().map(Var::as_str), args);
    }
    positional_call(name, args)
}

/// Two or more wildcards in a row are hard to read, so name the
/// mentioned slots and write the rest as `..`; an all-wildcard pattern
/// becomes `Name(..)`. Anything shorter stays positional.
fn named_or_positional<'a>(
    head: &str,
    names: impl Iterator<Item = &'a str>,
    args: &[Term],
) -> String {
    if max_wildcard_run(args) < 2 {
        return positional_call(head, args);
    }
    let mut parts: Vec<String> = names
        .zip(args)
        .filter(|(_, term)| !matches!(term, Term::Wildcard))
        .map(|(name, term)| format!("{name}: {}", format_term(term)))
        .collect();
    parts.push("..".to_string());
    format!("{head}({})", parts.join(", "))
}

fn positional_call(head: &str, args: &[Term]) -> String {
    let formatted: Vec<String> = args.iter().map(format_term).collect();
    format!("{head}({})", formatted.join(", "))
}

fn format_claim(c: &Claim) -> String {
    // `admit` supplies every field, so there are no wildcards.
    fmt_predicate_call(c.predicate.as_str(), &c.args, FormatContext::DIAGNOSTIC)
}

pub(crate) fn format_intent(i: &Intent) -> String {
    fmt_predicate_call(i.name.as_str(), &i.args, FormatContext::DIAGNOSTIC)
}

pub(crate) fn format_term(t: &Term) -> String {
    match t {
        Term::Var(name) => name.to_string(),
        Term::Wildcard => "_".to_string(),
        Term::Literal(v) => format_value(v),
        Term::Actor => "actor".to_string(),
        Term::DecidedAt => "decided_at".to_string(),
    }
}

fn format_value(v: &Value) -> String {
    match v {
        // `#name`. The lexer accepts only an ASCII identifier after `#`,
        // so panic now on a subject that would not round-trip.
        Value::Subject(s) => {
            let s = s.as_str();
            assert!(
                is_identifier_safe_subject(s),
                "format_value: Value::Subject({s:?}) is not identifier-safe; the `#name` surface accepts only ASCII identifiers",
            );
            format!("#{s}")
        }
        // Each value renders in its one canonical spelling, so two
        // spellings of one value are one programme.
        Value::Decimal(d) => d.to_string(),
        Value::Bool(b) => b.to_string(),
        // Date literals use the @YYYY-MM-DD sigil.
        Value::Date(d) => format!("@{d}"),
        // Timestamp literals extend the same sigil to a full RFC 3339
        // instant: @2026-10-24T14:00:00Z.
        Value::Timestamp(t) => format!("@{t}"),
        // A constructor form; no quotes, as the surface has no strings.
        Value::Duration(d) => format!("duration({d})"),
        Value::CalendarSpan(s) => format!("span({s})"),
        // Amount then unit, as an invoice writes them.
        Value::Quantity { amount, unit } => format!("{amount} {unit}"),
    }
}

/// `#<ident>` accepts ASCII letters / digits / underscore, with a
/// non-digit first character. Matches the surface lexer's
/// subject-literal production.
fn is_identifier_safe_subject(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth)
}

#[cfg(test)]
mod tests {
    //! Tests check the tokens the output must contain, not exact bytes
    //! unless a test says so, and that every variant renders.

    use super::*;
    use crate::ir_builder::*;
    use crate::{PredicateArgKind, Value};

    /// The decl-free diagnostic renderings, for the shape pins below.
    fn fmt_value_diag(e: &ValueExpr) -> String {
        fmt_value(e, FormatContext::DIAGNOSTIC)
    }

    fn fmt_stmt_diag(s: &Stmt, depth: usize) -> String {
        fmt_stmt(s, depth, FormatContext::DIAGNOSTIC)
    }

    #[test]
    fn format_program_starts_with_program_header() {
        let p = program("demo").build();
        let s = format_program(&p);
        assert!(s.starts_with("program demo"));
    }

    #[test]
    fn format_transformation_shows_parameter_list_and_body_indented() {
        let t = transformation(
            "open_trial",
            params(&["trial_id"]),
            vec![
                assert_("Trial", vec![var("trial_id")]),
                emit("TrialOpened", vec![var("trial_id")]),
            ],
        );
        let s = format_transformation(&t, FormatContext::DIAGNOSTIC);
        assert!(s.contains("transformation open_trial(trial_id):"));
        assert!(s.contains("  admit Trial(trial_id)"));
        assert!(s.contains("  emit TrialOpened(trial_id)"));
    }

    /// `Stmt::BindOne` renders as `bind <expr>`, like `require <expr>`.
    #[test]
    fn format_stmt_renders_bind_one_with_inline_expression() {
        let s = fmt_stmt_diag(
            &bind_one(claim("Policy", vec![var("policy_id"), var("limit")])),
            1,
        );
        assert_eq!(s, "  bind Policy(policy_id, limit)");
    }

    /// Predicate declarations render between the header and the
    /// invariants section, one per line, with no blank line between
    /// consecutive declarations. Argument kinds render with their
    /// PascalCase names (`Subject`, `Decimal`, `Date`, etc.).
    #[test]
    fn format_predicate_decl_renders_inline_with_typed_args() {
        let decl = predicate("Policy")
            .subject("policy_id")
            .decimal("aggregate_limit")
            .build();
        let s = format_predicate_decl(&decl);
        assert_eq!(
            s,
            "predicate Policy(policy_id: Subject, aggregate_limit: Decimal)\n"
        );
    }

    /// The predicate section in `format_program`: one blank line after
    /// the header, then declarations with no blank lines between.
    #[test]
    fn format_program_renders_predicates_section_consecutively() {
        let p = program("tiny")
            .predicates(vec![
                predicate("Foo").subject("a").build(),
                predicate("Bar").decimal("n").build(),
            ])
            .build();
        let s = format_program(&p);
        // Exact bytes: header, blank line, two predicate lines, nothing else.
        assert_eq!(
            s,
            "program tiny\n\npredicate Foo(a: Subject)\npredicate Bar(n: Decimal)\n"
        );
    }

    /// Every `PredicateArgKind` has a stable display name, shared by the
    /// formatter and validation errors, so the unit always renders
    /// (`Decimal[USD]`).
    #[test]
    fn format_predicate_arg_kind_renders_each_variant() {
        for (kind, expected) in [
            (PredicateArgKind::Subject, "Subject"),
            (PredicateArgKind::Decimal, "Decimal"),
            (PredicateArgKind::Date, "Date"),
            (PredicateArgKind::Bool, "Bool"),
            (PredicateArgKind::Collection, "Collection"),
            (PredicateArgKind::Any, "Any"),
        ] {
            assert_eq!(kind.to_string(), expected);
        }
    }

    #[test]
    fn format_prop_renders_each_variant() {
        // One proposition using every Prop variant; each must produce a
        // recognisable token. Comparator operands also reach the value
        // renderer.
        let p = and(vec![
            claim("P", vec![var("x"), wildcard()]),
            not(claim("Q", vec![var("x")])),
            implies(
                claim("R", vec![var("y")]),
                claim("S", vec![var("y"), actor()]),
            ),
            exists("z", claim("T", vec![var("z")])),
            forall("w", claim("U", vec![var("w")]), claim("V", vec![var("w")])),
            eq(term(var("a")), term(var("b"))),
            neq(var("a"), var("b")),
            le(add(term(var("a")), term(var("c"))), term(var("b"))),
            date_le(term(var("d1")), term(var("d2"))),
            in_(var("e"), var("coll")),
        ]);
        let s = format_prop_inline(&p);

        assert!(s.contains("P(x, _)"));
        assert!(s.contains("not Q(x)"));
        assert!(s.contains("implies"));
        assert!(s.contains("exists z:"));
        assert!(s.contains("forall w in"));
        assert!(s.contains("a = b"));
        assert!(s.contains("a != b"));
        assert!(s.contains("(a + c) <= b"));
        assert!(s.contains("d1 on_or_before d2"));
        assert!(s.contains("e in coll"));
        assert!(s.contains("actor"));
    }

    #[test]
    fn format_value_renders_each_variant() {
        // One value expression using every ValueExpr variant; each must
        // produce a recognisable token.
        let e = add(
            sub(term(var("p")), term(var("q"))),
            sum(var("v"), claim("W", vec![var("v")])),
        );
        let s = fmt_value_diag(&e);
        assert!(s.contains("p - q"));
        assert!(s.contains("sum(v |"));

        let vo = value_of("X", vec![var("k"), wildcard()]);
        assert!(fmt_value_diag(&vo).contains("value X(k, _)"));

        // Mul, Div, Min, Max - including the nested collar shape
        // `min(_, max(0, _))`; min/max are self-delimiting, so their
        // operands render without extra parens.
        let collar = min(
            mul(term(var("a")), term(var("b"))),
            max(term(dec("0")), div(term(var("c")), term(var("d")))),
        );
        let printed = fmt_value_diag(&collar);
        assert_eq!(printed, "min(a * b, max(0, c / d))");

        // Mod renders infix `%` and parenthesises inside another operand,
        // like the other infix arithmetic: the chess parity shape.
        let parity = modulo(add(term(var("f")), term(var("r"))), term(dec("2")));
        assert_eq!(fmt_value_diag(&parity), "(f + r) % 2");
    }

    #[test]
    fn format_term_renders_literals_subject_decimal_date() {
        assert_eq!(
            format_term(&Term::Literal(Value::Subject("foo".into()))),
            "#foo"
        );
        assert_eq!(format_term(&dec("1250.75")), "1250.75");
        assert_eq!(format_term(&date("2026-03-12")), "@2026-03-12");
        assert_eq!(format_term(&Term::Wildcard), "_");
        assert_eq!(format_term(&Term::Actor), "actor");
        assert_eq!(format_term(&Term::Var("x".into())), "x");
    }

    /// `format_program` output ends with a trailing newline.
    #[test]
    fn format_program_output_ends_with_newline() {
        let p = program("demo")
            .transformations(vec![transformation("noop", vec![], vec![])])
            .build();
        let s = format_program(&p);
        assert!(s.ends_with('\n'), "expected trailing newline; got: {s:?}");
    }
}
