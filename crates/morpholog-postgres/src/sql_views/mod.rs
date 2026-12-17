//! `morpholog generate views` - render a programme's predicates as a
//! typed, read-only SQL view surface: BASE predicates over
//! `morpholog.claims`, DERIVED predicates over the `morpholog_read` cache
//! that `morpholog refresh derived` populates.
//!
//! Plain relational SQL that any BI tool can read: the read-side
//! counterpart of `morpholog schema`. The renderer is **pure** (no
//! database): the same inputs give byte-identical output, so drift is
//! caught by regenerating and diffing.
//!
//! The JSONB shape comes from `EvalValue` in `morpholog-core/src/state.rs`
//! (`#[serde(tag="type", content="value")]`); the extractors here mirror it
//! position for position.
//!
//! What makes the output a read *contract*:
//!   1. **Read-only** - each view wraps its source in a top-level `WITH`,
//!      so PostgreSQL refuses `INSERT`/`UPDATE`/`DELETE` through it.
//!   2. **Atomic** - the script is one `BEGIN; ... COMMIT;`, so a failure
//!      leaves no half-updated surface.
//!   3. **No misleading value** - a typed column shows a stored value only
//!      where the kernel reads it as the declared kind and unit, and is
//!      NULL otherwise, with `_morpholog_shape_matches` false beside it and
//!      the exact value in `_morpholog_arguments`.
//!   4. **Hash-pinned** - a `_morpholog_catalog` view carries the model hash
//!      and the view inventory.
//!   5. **Whole** - after the script, the generated views in the schema are
//!      the ones it creates, and they are one programme's.
//!
//! Refusal is whole-run: every bad identifier across base and derived
//! predicates is collected first, and any finding fails the run with
//! nothing written. A derived view shows only the active generation built
//! from the same model hash, so a read of it fails until `morpholog refresh
//! derived` runs for this programme.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use morpholog_core::schema::{DECIMAL_PATTERN, DURATION_PATTERN};
use morpholog_core::{
    Definition, Discipline, PredicateArgKind, PredicateDecl, PredicateName, ValidatedProgram,
};
use serde::Serialize;

use crate::compiled::{LIVE_METADATA, compile_derived};

use crate::sql_quote::{quote_ident, quote_literal};

/// The rendered script, how many views of each kind it emits excluding
/// the catalogue, and the description of the surface it creates, read
/// off the same column lists the SQL was rendered from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedViews {
    pub sql: String,
    /// Views over `morpholog.claims` (one per non-derived predicate).
    pub base_view_count: usize,
    /// Views over the `morpholog_read` cache (one per derived head).
    pub derived_view_count: usize,
    /// History views over `morpholog.audit` (one per non-derived
    /// predicate when asked for, else none).
    pub history_view_count: usize,
    pub surface: ViewSurface,
}

/// The format of [`ViewSurface`] as written. Moves when the description's
/// shape changes, apart from the model hash, which moves with the
/// programme. 2 added `source` on a derived view; 3 added the `history`
/// kind; 4 made `identity` the column sets that identify a row.
pub const VIEW_SURFACE_FORMAT: u32 = 5;

/// Where a derived predicate's view reads from: the `morpholog_read`
/// cache `refresh derived` fills, or the claims themselves, computed at
/// read time from the derived claim's definition. Chosen per claim; a
/// claim chosen `Live` whose definition the renderer cannot express
/// refuses the run by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DerivedSource {
    Cache,
    Live,
}

impl DerivedSource {
    fn label(self) -> &'static str {
        match self {
            DerivedSource::Cache => "cache",
            DerivedSource::Live => "live",
        }
    }
}

/// What `generate views` creates, for a consumer that builds its own
/// models from it: the programme and model hash the deployed catalogue
/// must carry, the schema, the catalogue and seal names, and every view
/// with its columns in order and the identity the programme guarantees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ViewSurface {
    pub format: u32,
    pub programme: String,
    pub model_hash: String,
    pub schema: String,
    pub catalog: String,
    pub seal_table: String,
    pub views: Vec<ViewDescription>,
}

/// One generated view. `identity` lists the column sets whose values
/// identify a row of the view. For a base view, each field set the
/// programme guarantees unique (`unique by`, `current pointer by`, and an
/// `effective by` key with its date), or every field when none is
/// declared, since two identical claims are one; for a derived view, its
/// keys. A set holding a timestamp or a duration is left out, since its
/// column keeps microseconds where the claim keeps nanoseconds; then a
/// view with the exact `_morpholog_arguments` column names that. A live
/// derived view has no such column and may have none. A history view's
/// is the operation's place in the log. A derived view says where
/// it reads from, `live` or `cache`; the others say nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ViewDescription {
    pub predicate: String,
    pub view: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub columns: Vec<ColumnDescription>,
    pub identity: Vec<Vec<String>>,
    /// For a history view, a function per declared key that returns one
    /// entity's rows of the view.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lookups: Vec<LookupDescription>,
}

/// A generated history lookup: the function, and the key fields it takes,
/// in its parameters' order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LookupDescription {
    pub function: String,
    pub key: Vec<String>,
}

/// One column, in the view's order: the generator's metadata columns
/// first, then the declared fields. A field carries its Morpholog kind
/// as `schema` spells kinds and its declared position; the SQL type is
/// the one the view casts to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnDescription {
    pub name: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub sql_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<usize>,
}

/// One reason a programme cannot be rendered as views. All are collected,
/// so the author sees the complete list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewRefusal {
    /// A field name is not a safe unquoted SQL identifier
    /// (`[a-z_][a-z0-9_]*`). PostgreSQL folds unquoted identifiers to
    /// lowercase, so an uppercase name would silently diverge from the
    /// declaration.
    InvalidIdentifier { owner: String, name: String },
    /// An identifier exceeds PostgreSQL's 63-byte limit and would be
    /// silently truncated, possibly colliding.
    IdentifierTooLong { owner: String, name: String },
    /// A business field name starts with the generator-owned
    /// `_morpholog_` prefix, which would shadow a metadata column.
    ReservedPrefix { owner: String, name: String },
    /// Two predicates (base or derived) whose names render to the same
    /// snake_case view. Both are named.
    ViewNameCollision {
        generated: String,
        sources: Vec<String>,
    },
    /// The `--schema` value is not a safe unquoted identifier, or is
    /// over-long.
    InvalidSchema { schema: String },
    /// A derived claim chosen live whose definition the renderer cannot
    /// express, with the renderer's reason.
    Live { derived: String, reason: String },
    /// A source chosen for a name the programme does not derive.
    NotDerived { name: String },
}

impl std::fmt::Display for ViewRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ViewRefusal::InvalidIdentifier { owner, name } => write!(
                f,
                "{owner}: `{name}` is not a safe unquoted SQL identifier \
                 (lowercase letters, digits, and underscores; not starting with a digit)"
            ),
            ViewRefusal::IdentifierTooLong { owner, name } => write!(
                f,
                "{owner}: `{name}` exceeds PostgreSQL's 63-byte identifier limit; rename it"
            ),
            ViewRefusal::ReservedPrefix { owner, name } => write!(
                f,
                "{owner}: `{name}` uses the reserved `_morpholog_` prefix; rename it"
            ),
            ViewRefusal::ViewNameCollision { generated, sources } => write!(
                f,
                "predicates {} all generate view `{generated}`; rename one",
                sources
                    .iter()
                    .map(|s| format!("`{s}`"))
                    .collect::<Vec<_>>()
                    .join(" and ")
            ),
            ViewRefusal::InvalidSchema { schema } => write!(
                f,
                "--schema `{schema}` is not a safe unquoted SQL identifier within \
                 PostgreSQL's 63-byte limit"
            ),
            ViewRefusal::Live { derived, reason } => write!(
                f,
                "derived `{derived}` cannot be read live: {reason}; read it from the cache \
                 (`--derived-source {derived}=cache`) or respell it"
            ),
            ViewRefusal::NotDerived { name } => write!(
                f,
                "`--derived-source` names `{name}`, which this programme does not derive"
            ),
        }
    }
}

/// The generator-owned column prefix. The whole prefix is reserved, so a
/// business field may still be called `predicate_name` or `asserted_at`.
const MORPHOLOG_PREFIX: &str = "_morpholog_";

/// PostgreSQL's identifier length limit (`NAMEDATALEN - 1`). Names beyond
/// this are silently truncated.
const MAX_IDENT_BYTES: usize = 63;

/// The catalogue view's name. Carries the model hash and the intended
/// view inventory for drift-checking.
pub(crate) const CATALOG_VIEW: &str = "_morpholog_catalog";

/// The seal table: each generated view's stored definition, hashed at
/// apply time. A table, not a view: it records an observation and is not
/// part of the surface.
pub(crate) const VIEW_DEFS_TABLE: &str = "_morpholog_view_defs";

/// The search path every view definition is read under, to be sealed and
/// to be verified.
pub(crate) const SEAL_SEARCH_PATH: &str = "pg_catalog";

/// The SQL `SELECT` expression, the type it yields and the kind note for
/// one declared argument position. The expression is over the CTE-bound
/// `arguments` JSONB array; `kind_comment` becomes a persistent
/// `COMMENT ON COLUMN`; `sql_type` is what the description reports.
pub(crate) struct ColumnSql {
    pub(crate) expr: String,
    pub(crate) sql_type: &'static str,
    pub(crate) kind_comment: String,
}

/// The PG type + extractor for one argument kind at positional index `i`.
///
/// **No `_` arm**: a new [`PredicateArgKind`] must fail to compile here
/// rather than project silently wrong. Every kind is representable:
/// `Collection` and `Any` fall back to plain `jsonb` (the Python client
/// refuses them, but a read projection can carry them).
fn column_sql(kind: &PredicateArgKind, i: usize) -> ColumnSql {
    column_sql_at(kind, "", i)
}

/// [`column_sql`] over `{qualifier}arguments`: an alias prefix such as
/// `t0.` when the arguments column belongs to a joined claim, empty when
/// the CTE binds it.
pub(crate) fn column_sql_at(kind: &PredicateArgKind, qualifier: &str, i: usize) -> ColumnSql {
    let col = |expr: String, sql_type: &'static str, kind_comment: String| ColumnSql {
        expr,
        sql_type,
        kind_comment,
    };
    let arguments = format!("{qualifier}arguments");
    match kind {
        PredicateArgKind::Subject => col(
            format!("{arguments} -> {i} ->> 'value'"),
            "text",
            "Morpholog kind Subject".to_string(),
        ),
        PredicateArgKind::Decimal => col(
            format!("({arguments} -> {i} ->> 'value')::numeric"),
            "numeric",
            "Morpholog kind Decimal".to_string(),
        ),
        PredicateArgKind::Date => col(
            format!("({arguments} -> {i} ->> 'value')::date"),
            "date",
            "Morpholog kind Date".to_string(),
        ),
        PredicateArgKind::Timestamp => col(
            format!("({arguments} -> {i} ->> 'value')::timestamptz"),
            "timestamptz",
            "Morpholog kind Timestamp; PostgreSQL microsecond precision \
             (exact source in _morpholog_arguments)"
                .to_string(),
        ),
        PredicateArgKind::Duration => col(
            // jiff writes a negative span with a LEADING sign (`-PT6H`),
            // which PostgreSQL rejects. Strip it and negate, so one negative
            // duration does not break the whole view. Sub-microsecond parts
            // still truncate.
            format!(
                "CASE WHEN ({arguments} -> {i} ->> 'value') LIKE '-%' \
                 THEN -((substring({arguments} -> {i} ->> 'value' FROM 2))::interval) \
                 ELSE ({arguments} -> {i} ->> 'value')::interval END"
            ),
            "interval",
            "Morpholog kind Duration; PostgreSQL microsecond precision \
             (exact source in _morpholog_arguments)"
                .to_string(),
        ),
        PredicateArgKind::Bool => col(
            format!("({arguments} -> {i} ->> 'value')::boolean"),
            "boolean",
            "Morpholog kind Bool".to_string(),
        ),
        PredicateArgKind::Quantity(unit) => col(
            format!("({arguments} -> {i} -> 'value' ->> 'amount')::numeric"),
            "numeric",
            format!("Morpholog kind Decimal[{unit}]; amount in {unit}"),
        ),
        PredicateArgKind::Collection => col(
            format!("{arguments} -> {i} -> 'value'"),
            "jsonb",
            "Morpholog kind Collection (jsonb array of tagged values)".to_string(),
        ),
        // Validation refuses this kind in declarations, so no column asks
        // for it; plain jsonb is the safe fallback.
        PredicateArgKind::CalendarSpan => col(
            format!("{arguments} -> {i}"),
            "jsonb",
            "Morpholog kind CalendarSpan (expression-only; never admitted)".to_string(),
        ),
        PredicateArgKind::Any => col(
            format!("{arguments} -> {i}"),
            "jsonb",
            "Morpholog kind Any (the whole tagged {type,value} object)".to_string(),
        ),
    }
}

/// The view a predicate renders to, for the derived differential.
#[cfg(test)]
pub(crate) fn view_name(predicate: &str) -> String {
    snake_case(predicate)
}

/// `TradeSettled` -> `trade_settled`, acronym-aware: `PPAContract` ->
/// `ppa_contract`, `TradeID` -> `trade_id`, `HTTP2Request` ->
/// `http2_request`.
fn snake_case(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() {
            let prev = if i > 0 { Some(chars[i - 1]) } else { None };
            let next = chars.get(i + 1).copied();
            let boundary = match prev {
                None => false,
                Some(p) => {
                    (p.is_ascii_lowercase() || p.is_ascii_digit())
                        || (p.is_ascii_uppercase() && next.is_some_and(|n| n.is_ascii_lowercase()))
                }
            };
            if boundary && !out.ends_with('_') {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// True when `s` is a safe unquoted lowercase SQL identifier:
/// `[a-z_][a-z0-9_]*`. Length is checked separately.
fn is_safe_lower_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c == '_' => {}
        _ => return false,
    }
    s.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Push every identifier refusal for `name` under `owner`, for field and
/// view names alike. Only what quoting cannot rescue is refused: unsafe or
/// non-lowercase names, over-long ones, and the `_morpholog_` prefix.
fn check_identifier(owner: String, name: &str, refusals: &mut Vec<ViewRefusal>) {
    if name.starts_with(MORPHOLOG_PREFIX) {
        refusals.push(ViewRefusal::ReservedPrefix {
            owner,
            name: name.to_string(),
        });
        return;
    }
    if !is_safe_lower_ident(name) {
        refusals.push(ViewRefusal::InvalidIdentifier {
            owner,
            name: name.to_string(),
        });
        return;
    }
    if name.len() > MAX_IDENT_BYTES {
        refusals.push(ViewRefusal::IdentifierTooLong {
            owner,
            name: name.to_string(),
        });
    }
    // Reserved words (`limit`, `order`, `user`) are allowed: every
    // generated identifier is quoted. Readers must quote them too
    // (`SELECT "limit" ...`), a fair price for not banning common names.
}

/// Make a value safe inside a `--` line comment by escaping CR and LF. A
/// newline would end the comment and inject SQL; `render_views` takes an
/// arbitrary `model_hash` and a programme name nothing SQL-validates.
fn comment_text(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

/// Which state a view projects: base predicates read `morpholog.claims`;
/// derived predicates read the `morpholog_read` cache. The columns are the
/// same; only the source and the metadata columns differ.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewKind {
    Base,
    Derived,
}

impl ViewKind {
    /// The `kind` value the catalogue records for this view.
    fn label(self) -> &'static str {
        match self {
            ViewKind::Base => "base",
            ViewKind::Derived => "derived",
        }
    }
}

/// Render the atomic `CREATE VIEW` script for `program` into `schema`: one
/// typed view per base predicate, one per derived predicate, with
/// `history` one more per base predicate over the operations the audit
/// log records on it, and the `_morpholog_catalog` inventory. A derived
/// view reads from `derived_source`, unless `overrides` names its
/// predicate. Pure: identical inputs give byte-identical output. On any
/// refusal, returns every finding and renders nothing.
pub fn render_views(
    program: &ValidatedProgram<'_>,
    schema: &str,
    model_hash: &str,
    derived_source: DerivedSource,
    overrides: &BTreeMap<String, DerivedSource>,
    history: bool,
) -> Result<RenderedViews, Vec<ViewRefusal>> {
    let program = program.as_program();

    // A derived head is a declared predicate, so its declared kinds drive
    // the columns exactly as a base predicate's do.
    let derived_heads: HashSet<&str> = program
        .derived_claims
        .iter()
        .map(|d| d.predicate.as_str())
        .collect();
    let base: Vec<&PredicateDecl> = program
        .predicates
        .iter()
        .filter(|p| !derived_heads.contains(p.name.as_str()))
        .collect();
    let derived: Vec<&PredicateDecl> = program
        .predicates
        .iter()
        .filter(|p| derived_heads.contains(p.name.as_str()))
        .collect();

    let with_history: &[&PredicateDecl] = if history { &base } else { &[] };
    let mut refusals = sweep(schema, &base, &derived, with_history);
    for name in overrides.keys() {
        if !derived_heads.contains(name.as_str()) {
            refusals.push(ViewRefusal::NotDerived { name: name.clone() });
        }
    }
    let sources: BTreeMap<&str, DerivedSource> = derived_heads
        .iter()
        .map(|&name| (name, overrides.get(name).copied().unwrap_or(derived_source)))
        .collect();

    // Each derived claim chosen live, as the renderer expresses it; a
    // refusal names the claim. Collected with the sweep's, so the author
    // sees every finding at once and nothing is written.
    let mut live: BTreeMap<&str, String> = BTreeMap::new();
    let decls: BTreeMap<&str, &PredicateDecl> = program
        .predicates
        .iter()
        .map(|p| (p.name.as_str(), p))
        .collect();
    let defs: BTreeMap<&str, &Definition> = program
        .definitions
        .iter()
        .map(|d| (d.name.as_str(), d))
        .collect();
    for claim in &program.derived_claims {
        if sources[claim.predicate.as_str()] != DerivedSource::Live {
            continue;
        }
        // A validated programme declares every derived head.
        let Some(head) = decls.get(claim.predicate.as_str()) else {
            continue;
        };
        match compile_derived(claim, head, &decls, &defs, model_hash) {
            Ok(body) => {
                live.insert(claim.predicate.as_str(), body.select);
            }
            Err(reason) => refusals.push(ViewRefusal::Live {
                derived: claim.predicate.to_string(),
                reason: reason.to_string(),
            }),
        }
    }
    if !refusals.is_empty() {
        return Err(refusals);
    }

    // A derived view's identity is the derived claim's key fields.
    let derived_keys: BTreeMap<&str, Vec<String>> = program
        .derived_claims
        .iter()
        .map(|d| {
            (
                d.predicate.as_str(),
                d.keys.iter().map(|k| k.as_str().to_string()).collect(),
            )
        })
        .collect();
    let (sql, views) = render(
        program.name.as_str(),
        schema,
        model_hash,
        &base,
        &derived,
        with_history,
        &derived_keys,
        &sources,
        &live,
    );
    Ok(RenderedViews {
        sql,
        base_view_count: base.len(),
        derived_view_count: derived.len(),
        history_view_count: with_history.len(),
        surface: ViewSurface {
            format: VIEW_SURFACE_FORMAT,
            programme: program.name.clone(),
            model_hash: model_hash.to_string(),
            schema: schema.to_string(),
            catalog: CATALOG_VIEW.to_string(),
            seal_table: VIEW_DEFS_TABLE.to_string(),
            views,
        },
    })
}

/// Collect every reason the programme cannot be rendered, across base and
/// derived predicates. They share one schema, so the view-name collision
/// check spans both.
fn sweep(
    schema: &str,
    base: &[&PredicateDecl],
    derived: &[&PredicateDecl],
    history: &[&PredicateDecl],
) -> Vec<ViewRefusal> {
    let mut refusals = Vec::new();

    if !is_safe_lower_ident(schema) || schema.len() > MAX_IDENT_BYTES {
        refusals.push(ViewRefusal::InvalidSchema {
            schema: schema.to_string(),
        });
    }

    let all: Vec<&PredicateDecl> = base.iter().chain(derived.iter()).copied().collect();
    for predicate in &all {
        for arg in &predicate.args {
            check_identifier(
                format!("predicate `{}` field `{}`", predicate.name, arg.name),
                &arg.name,
                &mut refusals,
            );
        }
        // View names follow the same rules as fields. The `_morpholog_`
        // prefix rule also protects `_morpholog_catalog`.
        let view = snake_case(predicate.name.as_str());
        check_identifier(
            format!("predicate `{}` (view name `{view}`)", predicate.name),
            &view,
            &mut refusals,
        );
    }

    for predicate in history {
        let view = history_view_name(predicate.name.as_str());
        check_identifier(
            format!(
                "predicate `{}` (history view name `{view}`)",
                predicate.name
            ),
            &view,
            &mut refusals,
        );
        for key in history_keys(predicate) {
            let function = lookup_name(&view, &key);
            check_identifier(
                format!(
                    "predicate `{}` (history lookup name `{function}`)",
                    predicate.name
                ),
                &function,
                &mut refusals,
            );
        }
    }

    // snake_case is many-to-one, so two distinct predicate names can render
    // to the same view, and a history view can land on another
    // predicate's.
    let mut by_view: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for predicate in &all {
        by_view
            .entry(snake_case(predicate.name.as_str()))
            .or_default()
            .push(predicate.name.to_string());
    }
    for predicate in history {
        by_view
            .entry(history_view_name(predicate.name.as_str()))
            .or_default()
            .push(format!("{} (its history)", predicate.name));
    }
    for (generated, sources) in by_view {
        if sources.len() > 1 {
            refusals.push(ViewRefusal::ViewNameCollision { generated, sources });
        }
    }

    refusals
}

/// Render the complete atomic script and each view's description.
/// Assumes the sweep has passed.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a distinct input the caller already holds"
)]
fn render(
    program: &str,
    schema: &str,
    model_hash: &str,
    base: &[&PredicateDecl],
    derived: &[&PredicateDecl],
    history: &[&PredicateDecl],
    derived_keys: &BTreeMap<&str, Vec<String>>,
    sources: &BTreeMap<&str, DerivedSource>,
    live: &BTreeMap<&str, String>,
) -> (String, Vec<ViewDescription>) {
    let mut out = String::new();
    let mut views = Vec::with_capacity(base.len() + derived.len() + history.len());
    let _ = writeln!(
        out,
        "-- Generated by `morpholog generate views` - do not edit."
    );
    let _ = writeln!(out, "-- programme: {}", comment_text(program));
    let _ = writeln!(out, "-- model hash: {}", comment_text(model_hash));
    out.push('\n');
    out.push_str("BEGIN;\n\n");
    let _ = writeln!(out, "CREATE SCHEMA IF NOT EXISTS {};", quote_ident(schema));
    let created: Vec<String> = base
        .iter()
        .chain(derived)
        .map(|p| snake_case(p.name.as_str()))
        .chain(history.iter().map(|p| history_view_name(p.name.as_str())))
        .chain(std::iter::once(CATALOG_VIEW.to_string()))
        .collect();
    render_ownership_check(&mut out, program, schema, &created);

    if base.is_empty() && derived.is_empty() {
        out.push_str("\n-- no predicates: this programme declares no claim shapes.\n");
    }
    for predicate in base {
        let declared: Vec<Vec<String>> = predicate
            .disciplines
            .iter()
            .filter_map(|d| match d {
                Discipline::UniqueBy { fields } | Discipline::CurrentPointerBy { fields } => {
                    Some(fields.clone())
                }
                Discipline::EffectiveBy { keys, on, .. } => {
                    Some(keys.iter().chain(std::iter::once(on)).cloned().collect())
                }
                Discipline::AppendOnly | Discipline::SupersededVia { .. } => None,
            })
            .collect();
        let declared = if declared.is_empty() {
            vec![predicate.args.iter().map(|a| a.name.clone()).collect()]
        } else {
            declared
        };
        let identity = identity_of(predicate, declared, Some(ARGUMENTS_COLUMN));
        views.push(render_view(
            &mut out,
            schema,
            model_hash,
            predicate,
            ViewKind::Base,
            identity,
        ));
    }
    for predicate in derived {
        let keys: Vec<Vec<String>> = derived_keys
            .get(predicate.name.as_str())
            .cloned()
            .map(|keys| vec![keys])
            .unwrap_or_default();
        let exact = (!live.contains_key(predicate.name.as_str())).then_some(ARGUMENTS_COLUMN);
        let identity = identity_of(predicate, keys, exact);
        let mut description = match live.get(predicate.name.as_str()) {
            Some(select) => render_live_view(&mut out, schema, predicate, select, identity),
            None => render_view(
                &mut out,
                schema,
                model_hash,
                predicate,
                ViewKind::Derived,
                identity,
            ),
        };
        description.source = Some(sources[predicate.name.as_str()].label().to_string());
        views.push(description);
    }

    for predicate in history {
        views.push(render_history_view(&mut out, schema, predicate));
    }

    render_catalog(
        &mut out, program, schema, model_hash, base, derived, history,
    );
    render_removal(&mut out, schema, &created, history);
    render_seal(&mut out, schema, &created);

    out.push_str("\nCOMMIT;\n");
    (out, views)
}

/// The raw arguments column of a base or cached derived view: the claim
/// itself, exact, so it identifies a row on its own.
const ARGUMENTS_COLUMN: &str = "_morpholog_arguments";

/// The column sets among `declared` that identify a row, once each, in
/// order. A set holding a timestamp or a duration does not: its column
/// keeps microseconds, so two claims a nanosecond apart show one value.
/// With none left, `exact`, when the view has it, does.
fn identity_of(
    predicate: &PredicateDecl,
    declared: Vec<Vec<String>>,
    exact: Option<&str>,
) -> Vec<Vec<String>> {
    let lossy = |field: &String| {
        predicate.args.iter().any(|a| {
            &a.name == field
                && matches!(
                    a.kind,
                    PredicateArgKind::Timestamp | PredicateArgKind::Duration
                )
        })
    };
    let mut identity: Vec<Vec<String>> = Vec::new();
    for fields in declared {
        if !fields.iter().any(lossy) && !identity.contains(&fields) {
            identity.push(fields);
        }
    }
    if identity.is_empty()
        && let Some(column) = exact
    {
        identity.push(vec![column.to_string()]);
    }
    identity
}

/// The views in `schema` that Morpholog generated and `created` does not
/// name, as the `FROM` and `WHERE` of a query over `pg_class c`.
fn other_generated_views(schema: &str, created: &[String]) -> String {
    let names: Vec<String> = created.iter().map(|name| quote_literal(name)).collect();
    format!(
        "FROM pg_catalog.pg_class c
         WHERE c.relnamespace = {}::regnamespace AND c.relkind = 'v'
           AND pg_catalog.obj_description(c.oid, 'pg_class') LIKE 'Generated by Morpholog;%'
           AND c.relname <> ALL (ARRAY[{}]::name[])",
        quote_literal(&quote_ident(schema)),
        names.join(", ")
    )
}

/// Refuse, before anything changes, a schema whose generated views are not
/// all known to be this programme's: its catalogue names another
/// programme, or it holds a generated view that neither the catalogue
/// lists nor this script creates. Either could be another programme's, and
/// [`render_removal`] would take it away.
fn render_ownership_check(out: &mut String, program: &str, schema: &str, created: &[String]) {
    let catalog = format!("{}.{}", quote_ident(schema), quote_ident(CATALOG_VIEW));
    let _ = writeln!(
        out,
        "
-- This script replaces the views of one programme, so it refuses a schema
-- that may hold another's.
DO $morpholog$
DECLARE
    listed text[] := '{{}}';
    found text;
BEGIN
    IF to_regclass({catalog_text}) IS NOT NULL THEN
        SELECT string_agg(DISTINCT programme_name, ', ') INTO found
          FROM {catalog} WHERE programme_name <> {program};
        IF found IS NOT NULL THEN
            RAISE EXCEPTION 'schema % holds the views of programme %, not of %', {schema}, found, {program}
                USING HINT = {renamed};
        END IF;
        SELECT coalesce(array_agg(view_name), '{{}}') INTO listed FROM {catalog};
    END IF;
    SELECT string_agg(format('DROP VIEW %I.%I;', {schema}, c.relname), ' ' ORDER BY c.relname) INTO found
         {others}
           AND c.relname <> ALL (listed);
    IF found IS NOT NULL THEN
        RAISE EXCEPTION 'schema % holds generated views its catalogue does not list, so they may be another programme''s', {schema}
            USING HINT = 'Give each programme a schema of its own with --schema. If they are left from an earlier version of this one: ' || found;
    END IF;
END
$morpholog$;",
        catalog_text = quote_literal(&catalog),
        // No name can write the tag that ends the block.
        program = quote_literal(program).replace('$', "' || chr(36) || '"),
        schema = quote_literal(schema),
        renamed = quote_literal(&format!(
            "Give each programme a schema of its own with --schema. If the programme was renamed: DROP VIEW {catalog};"
        )),
        others = other_generated_views(schema, created),
    );
}

/// Drop what an earlier script generated here and this one does not: a
/// history lookup first, since it returns its view's rows, then the view.
/// Never `CASCADE`: where something of the application's depends on one,
/// PostgreSQL names it and the whole script is undone. A lookup carries
/// no marker, so it is known by its body and by returning the rows of a
/// generated view. After the catalogue is replaced, which depended on
/// each view it listed.
fn render_removal(out: &mut String, schema: &str, created: &[String], history: &[&PredicateDecl]) {
    let kept: Vec<String> = history
        .iter()
        .flat_map(|p| {
            let view = history_view_name(p.name.as_str());
            history_keys(p).into_iter().map(move |key| {
                let types: Vec<&str> = key
                    .iter()
                    .filter_map(|field| p.args.iter().find(|a| &a.name == field))
                    .map(|a| column_sql(&a.kind, 0).sql_type)
                    .collect();
                quote_literal(&format!(
                    "{}.{}({})",
                    quote_ident(schema),
                    quote_ident(&lookup_name(&view, &key)),
                    types.join(", ")
                ))
            })
        })
        .collect();
    let _ = writeln!(
        out,
        "
-- Remove the views and history lookups this script no longer creates.
DO $morpholog$
DECLARE
    gone text;
BEGIN
    FOR gone IN
        SELECT p.oid::regprocedure::text FROM pg_catalog.pg_proc p
          JOIN pg_catalog.pg_class c ON c.reltype = p.prorettype
         WHERE p.pronamespace = {namespace}::regnamespace AND c.relnamespace = p.pronamespace
           AND pg_catalog.obj_description(c.oid, 'pg_class') LIKE 'Generated by Morpholog;%'
           AND starts_with(p.prosrc, {body})
           AND p.oid <> ALL (ARRAY[{kept}]::regprocedure[]::oid[])
         ORDER BY 1
    LOOP
        EXECUTE 'DROP FUNCTION ' || gone;
        RAISE NOTICE 'dropped function %: this programme no longer has it', gone;
    END LOOP;
    FOR gone IN
        SELECT format('%I.%I', {schema}, c.relname)
         {others}
         ORDER BY 1
    LOOP
        EXECUTE 'DROP VIEW ' || gone;
        RAISE NOTICE 'dropped view %: this programme no longer has it', gone;
    END LOOP;
END
$morpholog$;",
        namespace = quote_literal(&quote_ident(schema)),
        body = quote_literal(&format!("\n{LOOKUP_BODY}")),
        kept = kept.join(", "),
        schema = quote_literal(schema),
        others = other_generated_views(schema, created),
    );
}

/// How every history lookup's body begins, by which [`render_removal`]
/// knows one.
const LOOKUP_BODY: &str = "SELECT h.* FROM (\nWITH governed_operations AS (\n";

/// Render the seal: in the same transaction, read each view's definition
/// back with `pg_get_viewdef` and store its hash. Hashing what PostgreSQL
/// stores, not the DDL above, catches a later `CREATE OR REPLACE VIEW`
/// under the same name, so `verify --views-schema` can prove the surface
/// intact. The catalogue view is sealed too. PostgreSQL writes a name in a
/// definition without its schema when the search path reaches it, so the
/// seal and the verifier both read under one path.
fn render_seal(out: &mut String, schema: &str, names: &[String]) {
    let qualified = format!("{}.{}", quote_ident(schema), quote_ident(VIEW_DEFS_TABLE));
    out.push_str("\n-- Seal: each view's definition as PostgreSQL stores it, hashed.\n");
    let _ = writeln!(out, "SET LOCAL search_path = {SEAL_SEARCH_PATH};");
    let _ = writeln!(
        out,
        "CREATE TABLE IF NOT EXISTS {qualified} (view_name text PRIMARY KEY, definition_sha256 text NOT NULL);"
    );
    let _ = writeln!(out, "TRUNCATE {qualified};");
    let _ = writeln!(
        out,
        "INSERT INTO {qualified} (view_name, definition_sha256)"
    );
    let _ = writeln!(
        out,
        "SELECT v.name, encode(sha256(convert_to(pg_get_viewdef(format('%I.%I', {}, v.name)::regclass, true), 'UTF8')), 'hex')",
        quote_literal(schema)
    );
    out.push_str("FROM ( VALUES\n");
    for (idx, name) in names.iter().enumerate() {
        let cast = if idx == 0 { "::text" } else { "" };
        let comma = if idx + 1 < names.len() { "," } else { "" };
        let _ = writeln!(out, "    ({}{cast}){comma}", quote_literal(name));
    }
    out.push_str(") AS v(name);\n");
}

/// Render one predicate's view block: the read-only view, then its
/// `COMMENT ON VIEW` / `COMMENT ON COLUMN` metadata. Returns the view's
/// description, read off the same column list.
fn render_view(
    out: &mut String,
    schema: &str,
    model_hash: &str,
    predicate: &PredicateDecl,
    kind: ViewKind,
    identity: Vec<Vec<String>>,
) -> ViewDescription {
    let name = predicate.name.as_str();
    let view = snake_case(name);
    let qualified = format!("{}.{}", quote_ident(schema), quote_ident(&view));

    let _ = writeln!(out, "\n-- View for {} predicate `{name}`.", kind.label());
    let _ = writeln!(out, "CREATE OR REPLACE VIEW {qualified} AS");

    // The CTE binds `arguments` plus the source's metadata columns, each
    // with the type the source gives it. The top-level `WITH` makes the
    // view read-only.
    let (cte_name, mut selects): (&str, Vec<(String, String, &str)>) = match kind {
        ViewKind::Base => {
            out.push_str("WITH governed_claims AS (\n");
            out.push_str("    SELECT arguments, asserted_in, asserted_at\n");
            out.push_str("    FROM morpholog.claims\n");
            let _ = writeln!(out, "    WHERE predicate_name = {}", quote_literal(name));
            out.push_str(")\n");
            (
                "governed_claims",
                vec![
                    (
                        "asserted_in".into(),
                        "_morpholog_asserted_in".into(),
                        "uuid",
                    ),
                    (
                        "asserted_at".into(),
                        "_morpholog_asserted_at".into(),
                        "timestamptz",
                    ),
                    ("arguments".into(), "_morpholog_arguments".into(), "jsonb"),
                ],
            )
        }
        ViewKind::Derived => {
            // A cache never refreshed for this programme is not an empty
            // answer, so the view raises. The failing cast is what raises,
            // with the message as its text: a view has no other way
            // without a function of its own. The generation is one row
            // whatever the cache holds, found before any claim is read,
            // and each `OFFSET 0` keeps a reader's filter from being tried
            // first, which would hide the failure.
            let unfilled = quote_literal(&format!(
                "{name} is not computed for this programme, so this is not an empty answer: \
                 run `morpholog refresh derived`, or generate the views with `--derived live`. \
                 Refreshes found: "
            ));
            let _ = write!(
                out,
                "WITH governed_derived AS (
    SELECT c.arguments, g.refreshed_at, g.model_hash,
           g.source_snapshot_transition_id, g.source_snapshot_committed_at
    FROM (
        SELECT CASE WHEN count(*) = 0 THEN ({unfilled} || count(*))::uuid
                    ELSE (array_agg(r.refresh_id))[1] END AS refresh_id,
               max(r.refreshed_at) AS refreshed_at,
               max(r.model_hash) AS model_hash,
               (array_agg(r.source_snapshot_transition_id))[1] AS source_snapshot_transition_id,
               max(r.source_snapshot_committed_at) AS source_snapshot_committed_at
        FROM morpholog_read.derived_active a
        JOIN morpholog_read.derived_refreshes r ON r.refresh_id = a.refresh_id
        WHERE r.model_hash = {hash}
        OFFSET 0
    ) g
    CROSS JOIN LATERAL (
        SELECT d.arguments
        FROM morpholog_read.derived_claims d
        WHERE d.refresh_id = g.refresh_id AND d.predicate_name = {predicate}
        OFFSET 0
    ) c
)
",
                hash = quote_literal(model_hash),
                predicate = quote_literal(name),
            );
            (
                "governed_derived",
                vec![
                    (
                        "refreshed_at".into(),
                        "_morpholog_refreshed_at".into(),
                        "timestamptz",
                    ),
                    ("model_hash".into(), "_morpholog_model_hash".into(), "text"),
                    (
                        "source_snapshot_transition_id".into(),
                        "_morpholog_source_snapshot_transition_id".into(),
                        "uuid",
                    ),
                    (
                        "source_snapshot_committed_at".into(),
                        "_morpholog_source_snapshot_committed_at".into(),
                        "timestamptz",
                    ),
                    ("arguments".into(), "_morpholog_arguments".into(), "jsonb"),
                ],
            )
        }
    };
    out.push_str("SELECT\n");

    // Metadata first, then fields in declaration order, then the flag:
    // last, so that a view from before it is replaced in place, with its
    // grants and the views over it. `_morpholog_arguments` keeps the exact
    // value, including temporal precision.
    let metadata = |alias: &str, sql_type: &str| ColumnDescription {
        name: alias.to_string(),
        role: "metadata".to_string(),
        kind: None,
        sql_type: sql_type.to_string(),
        position: None,
    };
    let mut columns: Vec<ColumnDescription> = selects
        .iter()
        .map(|(_, alias, sql_type)| metadata(alias, sql_type))
        .collect();
    let mut column_comments: Vec<(String, String)> = Vec::new();
    for (i, arg) in predicate.args.iter().enumerate() {
        let col = field_sql(&arg.kind, i);
        columns.push(ColumnDescription {
            name: arg.name.clone(),
            role: "field".to_string(),
            kind: Some(arg.kind.to_string()),
            sql_type: col.sql_type.to_string(),
            position: Some(i),
        });
        selects.push((col.expr, arg.name.clone(), col.sql_type));
        column_comments.push((arg.name.clone(), col.kind_comment));
    }
    columns.push(metadata(SHAPE_COLUMN, "boolean"));
    selects.push((shape_sql(predicate), SHAPE_COLUMN.into(), "boolean"));

    for (idx, (expr, alias, _)) in selects.iter().enumerate() {
        let comma = if idx + 1 < selects.len() { "," } else { "" };
        let _ = writeln!(out, "    {expr} AS {}{comma}", quote_ident(alias));
    }
    let _ = writeln!(out, "FROM {cte_name};");

    let view_comment = match kind {
        ViewKind::Base => format!("Generated by Morpholog; predicate={name}"),
        ViewKind::Derived => format!(
            "Generated by Morpholog; derived predicate={name}; \
             populated by `morpholog refresh derived`; a read fails until a \
             refresh for this model hash"
        ),
    };
    let _ = writeln!(
        out,
        "COMMENT ON VIEW {qualified} IS {};",
        quote_literal(&view_comment)
    );
    for (field, comment) in column_comments {
        let _ = writeln!(
            out,
            "COMMENT ON COLUMN {qualified}.{} IS {};",
            quote_ident(&field),
            quote_literal(&comment),
        );
    }
    ViewDescription {
        predicate: name.to_string(),
        view,
        kind: kind.label().to_string(),
        source: None,
        columns,
        identity,
        lookups: Vec::new(),
    }
}

/// Render one derived predicate's live view: the compiled body under the
/// read-only `WITH`, its two metadata columns first, then the keys and
/// values in the head's declaration order, each typed as the body types
/// them.
fn render_live_view(
    out: &mut String,
    schema: &str,
    predicate: &PredicateDecl,
    select: &str,
    identity: Vec<Vec<String>>,
) -> ViewDescription {
    let name = predicate.name.as_str();
    let view = snake_case(name);
    let qualified = format!("{}.{}", quote_ident(schema), quote_ident(&view));
    let _ = writeln!(
        out,
        "\n-- View for derived predicate `{name}`, computed from its definition at read time."
    );
    let _ = writeln!(out, "CREATE OR REPLACE VIEW {qualified} AS");
    out.push_str("WITH live AS (\n");
    for line in select.lines() {
        let _ = writeln!(out, "    {line}");
    }
    out.push_str(")\nSELECT * FROM live;\n");
    let _ = writeln!(
        out,
        "COMMENT ON VIEW {qualified} IS {};",
        quote_literal(&format!(
            "Generated by Morpholog; derived predicate={name}; computed from its definition at read time; \
             _morpholog_error names a row the kernel could not compute"
        ))
    );
    let mut columns: Vec<ColumnDescription> = LIVE_METADATA
        .iter()
        .map(|(name, sql_type)| ColumnDescription {
            name: (*name).to_string(),
            role: "metadata".to_string(),
            kind: None,
            sql_type: (*sql_type).to_string(),
            position: None,
        })
        .collect();
    for (i, arg) in predicate.args.iter().enumerate() {
        let col = column_sql(&arg.kind, i);
        columns.push(ColumnDescription {
            name: arg.name.clone(),
            role: "field".to_string(),
            kind: Some(arg.kind.to_string()),
            sql_type: col.sql_type.to_string(),
            position: Some(i),
        });
        let _ = writeln!(
            out,
            "COMMENT ON COLUMN {qualified}.{} IS {};",
            quote_ident(&arg.name),
            quote_literal(&col.kind_comment),
        );
    }
    ViewDescription {
        predicate: name.to_string(),
        view,
        kind: ViewKind::Derived.label().to_string(),
        source: None,
        columns,
        identity,
        lookups: Vec::new(),
    }
}

/// The `kind` a history view carries in the catalogue and the
/// description.
const HISTORY_KIND: &str = "history";

/// A history view's metadata columns, in order, each with its source
/// expression and SQL type, apart from the shape flag and the arguments,
/// which follow them.
const HISTORY_METADATA: [(&str, &str, &str); 10] = [
    ("transition_id", "_morpholog_transition_id", "uuid"),
    ("audit_order", "_morpholog_audit_order", "bigint"),
    ("act_ordinal", "_morpholog_act_ordinal", "integer"),
    ("operation", "_morpholog_operation", "bigint"),
    ("transformation_name", "_morpholog_transformation", "text"),
    ("actor ->> 'value'", "_morpholog_actor", "text"),
    ("ordered_at", "_morpholog_ordered_at", "timestamptz"),
    ("op", "_morpholog_op", "text"),
    ("asserted_in", "_morpholog_asserted_in", "uuid"),
    ("model_hash", "_morpholog_model_hash", "text"),
];

/// The view that holds a predicate's history.
fn history_view_name(predicate: &str) -> String {
    format!("{}_history", snake_case(predicate))
}

/// A SQL test that the stored value at position `i` of `{qualifier}arguments`
/// has the declared kind, whole: its tag, and for a quantity its unit,
/// since two units share a tag. `None` for a kind every stored value has.
///
/// **No `_` arm**, as in [`column_sql_at`]: a new kind must say what a
/// stored value of it looks like.
fn stored_kind_test(kind: &PredicateArgKind, qualifier: &str, i: usize) -> Option<String> {
    let at = format!("{qualifier}arguments -> {i}");
    let tagged = |tag: &str| Some(format!("{at} ->> 'type' = '{tag}'"));
    match kind {
        PredicateArgKind::Subject => tagged("subject"),
        PredicateArgKind::Decimal => tagged("decimal"),
        PredicateArgKind::Date => tagged("date"),
        PredicateArgKind::Timestamp => tagged("timestamp"),
        PredicateArgKind::Duration => tagged("duration"),
        PredicateArgKind::Bool => tagged("bool"),
        PredicateArgKind::Collection => tagged("collection"),
        PredicateArgKind::CalendarSpan => tagged("calendarspan"),
        PredicateArgKind::Quantity(unit) => Some(format!(
            "{at} ->> 'type' = 'quantity' AND {at} -> 'value' ->> 'unit' = {}",
            quote_literal(unit.as_str())
        )),
        PredicateArgKind::Any => None,
    }
}

/// A SQL test that column [`column_sql`] can show the stored value at
/// position `i` of `{qualifier}arguments`, and shows what the kernel reads
/// there: the declared kind
/// ([`stored_kind_test`]), and under it a value the kernel reads as that
/// kind and the column's type holds. NULL, as false, where a part of the
/// value is missing, and no stored value makes it raise. `None` for a kind
/// that shows whatever is stored.
///
/// A collection is tested as a list and no further: its column is the
/// stored JSON, in which each element still carries its own kind and unit.
pub(crate) fn shown_test(kind: &PredicateArgKind, qualifier: &str, i: usize) -> Option<String> {
    let kept = stored_kind_test(kind, qualifier, i)?;
    let value = format!("{qualifier}arguments -> {i} -> 'value'");
    let text = format!("{qualifier}arguments -> {i} ->> 'value'");
    let valid = match kind {
        PredicateArgKind::Subject => format!("jsonb_typeof({value}) = 'string'"),
        PredicateArgKind::Bool => format!("jsonb_typeof({value}) = 'boolean'"),
        PredicateArgKind::Collection => format!("jsonb_typeof({value}) = 'array'"),
        PredicateArgKind::Decimal => decimal_test(&value, &text),
        PredicateArgKind::Quantity(_) => decimal_test(
            &format!("{value} -> 'amount'"),
            &format!("{value} ->> 'amount'"),
        ),
        PredicateArgKind::Date => {
            format!(
                "{text} ~ '^[0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}}$' AND pg_input_is_valid({text}, 'date')"
            )
        }
        PredicateArgKind::Timestamp => format!(
            "{text} ~ '^[0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}}T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9]([.][0-9]{{1,9}})?Z$' \
             AND pg_input_is_valid({text}, 'timestamptz')"
        ),
        PredicateArgKind::Duration => format!(
            "{text} ~ {} AND pg_input_is_valid(ltrim({text}, '-'), 'interval')",
            pattern(DURATION_PATTERN)
        ),
        // Neither is a column's kind in a validated programme, and each
        // shows the stored JSON as it is.
        PredicateArgKind::CalendarSpan | PredicateArgKind::Any => return Some(kept),
    };
    Some(format!("{kept} AND {valid}"))
}

/// Whether `text`, the JSON string `value`, is a decimal the kernel holds
/// as written: its [`DECIMAL_PATTERN`], at most 28 fractional digits and a
/// coefficient below 2^96. A text of 28 characters is within both limits,
/// and counting repeats is slow, so only a longer one is measured.
pub(crate) fn decimal_test(value: &str, text: &str) -> String {
    format!(
        "jsonb_typeof({value}) = 'string' AND {text} ~ {} \
         AND CASE WHEN length({text}) <= 28 THEN true \
         WHEN {text} ~ '^-?[0-9]{{1,29}}([.][0-9]{{1,28}})?$' \
         THEN abs(replace({text}, '.', '')::numeric) < 79228162514264337593543950336 \
         ELSE false END",
        pattern(DECIMAL_PATTERN)
    )
}

/// A wire pattern as a SQL literal. `\d` is a digit of any script in
/// PostgreSQL, and of ASCII alone in the kernel.
fn pattern(wire: &str) -> String {
    quote_literal(&wire.replace("\\d", "[0-9]"))
}

/// One declared field as a view shows it: decoded where [`shown_test`]
/// holds, NULL elsewhere.
fn field_sql(kind: &PredicateArgKind, i: usize) -> ColumnSql {
    let mut col = column_sql(kind, i);
    if let Some(test) = shown_test(kind, "", i) {
        col.expr = format!("CASE WHEN {test} THEN {} END", col.expr);
    }
    col
}

/// The flag beside the fields: whether the stored claim has the declared
/// number of fields and every field shows its value. So a field that is
/// NULL is NULL on a row whose flag is false.
const SHAPE_COLUMN: &str = "_morpholog_shape_matches";

fn shape_sql(predicate: &PredicateDecl) -> String {
    let tests = std::iter::once(format!(
        "jsonb_array_length(arguments) = {}",
        predicate.args.len()
    ))
    .chain(
        predicate
            .args
            .iter()
            .enumerate()
            .filter_map(|(i, arg)| shown_test(&arg.kind, "", i)),
    )
    .collect::<Vec<_>>()
    .join(" AND ");
    format!("coalesce({tests}, false)")
}

/// The key sets a history lookup is generated for: each field set the
/// programme declares as identifying (`unique by`, `current pointer by`,
/// an `effective by` key without its date), each once. A predicate that
/// declares none gets no lookup: no field is guessed to identify it.
fn history_keys(predicate: &PredicateDecl) -> Vec<Vec<String>> {
    let mut keys: Vec<Vec<String>> = Vec::new();
    for discipline in &predicate.disciplines {
        let key = match discipline {
            Discipline::UniqueBy { fields } | Discipline::CurrentPointerBy { fields } => {
                fields.clone()
            }
            Discipline::EffectiveBy { keys, .. } => keys.clone(),
            Discipline::AppendOnly | Discipline::SupersededVia { .. } => continue,
        };
        let declared = key
            .iter()
            .all(|field| predicate.args.iter().any(|a| &a.name == field));
        if declared && !key.is_empty() && !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// A history lookup's function name: the view's, then the key fields.
fn lookup_name(view: &str, key: &[String]) -> String {
    format!("{view}_by_{}", key.join("_"))
}

/// The containment that lets the audit log's GIN index find the rows that
/// record operations on `predicate`. Constant for a view.
fn predicate_containment(predicate: &str) -> String {
    let json = serde_json::json!([{ "predicate": predicate }]).to_string();
    format!("a.operations @> {}::jsonb", quote_literal(&json))
}

/// One predicate's history rows, as a query: the operations the audit log
/// records on it, a field decoded only where the stored kind is the
/// declared one. `audit_filter` is a condition on the audit row `a`,
/// applied before its operations are expanded, so an index on the log can
/// narrow the rows read; the exact predicate test still decides. One
/// renderer for the view and its lookups, so they cannot drift apart.
fn history_select(predicate: &PredicateDecl, audit_filter: &str) -> String {
    let name = predicate.name.as_str();
    let mut out = String::new();
    out.push_str("WITH governed_operations AS (\n");
    out.push_str(
        "    SELECT o.op -> 'args' AS arguments, a.transition_id, a.audit_order, a.act_ordinal,\n",
    );
    out.push_str("           o.n AS operation, a.transformation_name, a.actor, a.ordered_at,\n");
    out.push_str(
        "           o.op ->> 'op' AS op, (o.op ->> 'asserted_in')::uuid AS asserted_in, a.model_hash\n",
    );
    out.push_str(
        "    FROM morpholog.audit a, jsonb_array_elements(a.operations) WITH ORDINALITY AS o(op, n)\n",
    );
    let _ = writeln!(out, "    WHERE {audit_filter}");
    let _ = writeln!(
        out,
        "      AND o.op ->> 'predicate' = {}",
        quote_literal(name)
    );
    out.push_str("      AND o.op ->> 'op' <> 'noop'\n");
    out.push_str(")\nSELECT\n");
    let selects = history_selects(predicate);
    for (idx, (expr, alias, _)) in selects.iter().enumerate() {
        let comma = if idx + 1 < selects.len() { "," } else { "" };
        let _ = writeln!(out, "    {expr} AS {}{comma}", quote_ident(alias));
    }
    out.push_str("FROM governed_operations");
    out
}

/// A history row's columns: the metadata, then each declared field
/// decoded where its stored kind is the declared one.
fn history_selects(predicate: &PredicateDecl) -> Vec<(String, String, &'static str)> {
    let mut selects: Vec<(String, String, &str)> = HISTORY_METADATA
        .iter()
        .map(|(expr, alias, sql_type)| ((*expr).to_string(), (*alias).to_string(), *sql_type))
        .collect();
    selects.push((shape_sql(predicate), SHAPE_COLUMN.into(), "boolean"));
    selects.push(("arguments".into(), "_morpholog_arguments".into(), "jsonb"));
    for (i, arg) in predicate.args.iter().enumerate() {
        let col = field_sql(&arg.kind, i);
        selects.push((col.expr, arg.name.clone(), col.sql_type));
    }
    selects
}

/// Render one predicate's history view: a row for each operation a
/// commit performed on the predicate's claims, in the log's order, from
/// `morpholog.audit.operations`. A `noop`, an admission that found the
/// claim present, changed nothing and is left out.
///
/// The log outlives every declaration, so a row may hold another arity
/// or another kind at a position than the predicate declares now. A
/// field is decoded only where the stored kind is the declared one, and
/// is NULL otherwise; `_morpholog_shape_matches` says whether the whole
/// row has today's structure, which is not a statement about what its
/// fields meant; `_morpholog_arguments` is the original on every row.
/// `_morpholog_model_hash` is the hash of the programme that wrote the
/// row, which for a baseline row is the activation's, not the admitting
/// programme's.
///
/// Beside it, one lookup function per declared key: the history of one
/// entity, read through the audit log's index (`provision indexes
/// --history`) rather than over the whole log.
fn render_history_view(
    out: &mut String,
    schema: &str,
    predicate: &PredicateDecl,
) -> ViewDescription {
    let name = predicate.name.as_str();
    let view = history_view_name(name);
    let qualified = format!("{}.{}", quote_ident(schema), quote_ident(&view));

    let _ = writeln!(out, "\n-- History view for base predicate `{name}`.");
    let _ = writeln!(out, "CREATE OR REPLACE VIEW {qualified} AS");
    out.push_str(&history_select(predicate, &predicate_containment(name)));
    out.push_str(";\n");

    let selects = history_selects(predicate);
    let mut columns: Vec<ColumnDescription> = selects
        .iter()
        .take(selects.len() - predicate.args.len())
        .map(|(_, alias, sql_type)| ColumnDescription {
            name: alias.clone(),
            role: "metadata".to_string(),
            kind: None,
            sql_type: (*sql_type).to_string(),
            position: None,
        })
        .collect();
    let mut column_comments: Vec<(String, String)> = Vec::new();
    for (i, arg) in predicate.args.iter().enumerate() {
        let col = column_sql(&arg.kind, i);
        columns.push(ColumnDescription {
            name: arg.name.clone(),
            role: "field".to_string(),
            kind: Some(arg.kind.to_string()),
            sql_type: col.sql_type.to_string(),
            position: Some(i),
        });
        column_comments.push((arg.name.clone(), col.kind_comment));
    }

    let _ = writeln!(
        out,
        "COMMENT ON VIEW {qualified} IS {};",
        quote_literal(&format!(
            "Generated by Morpholog; the operations the audit log records on predicate={name}, \
             in (_morpholog_audit_order, _morpholog_act_ordinal, _morpholog_operation) order; \
             a field is NULL where the stored kind is not the declared one"
        ))
    );
    for (field, comment) in column_comments {
        let _ = writeln!(
            out,
            "COMMENT ON COLUMN {qualified}.{} IS {};",
            quote_ident(&field),
            quote_literal(&comment),
        );
    }

    let mut lookups = Vec::new();
    for key in history_keys(predicate) {
        lookups.push(render_history_lookup(out, schema, predicate, &view, &key));
    }

    ViewDescription {
        predicate: name.to_string(),
        view,
        kind: HISTORY_KIND.to_string(),
        source: None,
        columns,
        identity: vec![vec![
            "_morpholog_transition_id".to_string(),
            "_morpholog_operation".to_string(),
        ]],
        lookups,
    }
}

/// One entity's history: a function taking the key's fields and returning
/// the view's rows for them. The audit rows are narrowed first, by the
/// predicate and by each subject the key holds, which the log's index
/// serves; that match ignores position, so the decoded key columns then
/// decide exactly, as the view decodes them. A subject is stored in one
/// canonical form; a key of another kind narrows by the predicate alone,
/// since a decimal's stored scale need not be the one asked for.
///
/// A view reads the log with its owner's rights, so a reader granted only
/// the view surface can read it; the lookup is `SECURITY DEFINER` with a
/// fixed `search_path` for the same reason, and its body reads no more
/// than its view. Like a view it is granted to no one until the host
/// grants it.
fn render_history_lookup(
    out: &mut String,
    schema: &str,
    predicate: &PredicateDecl,
    view: &str,
    key: &[String],
) -> LookupDescription {
    let name = predicate.name.as_str();
    let function = lookup_name(view, key);
    let qualified = format!("{}.{}", quote_ident(schema), quote_ident(&function));
    let mut parameters = Vec::new();
    let mut subjects = Vec::new();
    let mut exact = Vec::new();
    for (n, field) in key.iter().enumerate() {
        // `history_keys` keeps only keys whose fields are declared.
        let Some((i, arg)) = predicate
            .args
            .iter()
            .enumerate()
            .find(|(_, a)| &a.name == field)
        else {
            continue;
        };
        let col = column_sql(&arg.kind, i);
        parameters.push(col.sql_type);
        let placeholder = format!("${}", n + 1);
        if matches!(arg.kind, PredicateArgKind::Subject) {
            subjects.push(format!(
                "jsonb_build_object('type', 'subject', 'value', {placeholder})"
            ));
        }
        exact.push(format!("h.{} = {placeholder}", quote_ident(field)));
    }
    // A scalar subquery, so the containment is built once for the call,
    // not again for each audit row a scan without the index reads.
    let mut filter = format!(
        "a.operations @> (SELECT jsonb_build_array(jsonb_build_object('predicate', {}",
        quote_literal(name)
    );
    if subjects.is_empty() {
        filter.push_str(")))");
    } else {
        let _ = write!(
            filter,
            ", 'args', jsonb_build_array({}))))",
            subjects.join(", ")
        );
    }
    let _ = writeln!(
        out,
        "\n-- History of one `{name}` by ({}): the audit rows narrowed through the log's index, then the key decided exactly.",
        key.join(", ")
    );
    let _ = writeln!(
        out,
        "CREATE OR REPLACE FUNCTION {qualified}({}) RETURNS SETOF {}.{} LANGUAGE sql STABLE \
         SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $morpholog$",
        parameters.join(", "),
        quote_ident(schema),
        quote_ident(view)
    );
    let _ = writeln!(out, "SELECT h.* FROM (");
    out.push_str(&history_select(predicate, &filter));
    let _ = writeln!(out, "\n) h");
    let _ = writeln!(out, "WHERE {}", exact.join(" AND "));
    let _ = writeln!(
        out,
        "ORDER BY h._morpholog_audit_order, h._morpholog_act_ordinal, h._morpholog_operation"
    );
    out.push_str("$morpholog$;\n");
    // Run with the owner's rights, as its view is read with them, so a
    // reader granted the view surface needs no access to the log; and
    // granted to no one, as a view is, until the host grants EXECUTE as it
    // grants SELECT on the view.
    let _ = writeln!(
        out,
        "REVOKE ALL ON FUNCTION {qualified}({}) FROM PUBLIC;",
        parameters.join(", ")
    );
    LookupDescription {
        function,
        key: key.to_vec(),
    }
}

/// Render the model catalogue: programme, hash, and each predicate's view
/// with its `kind` (`base` | `derived` | `history`). `VALUES`-backed, so
/// read-only. Each row also names its view as a `regclass`, which the
/// catalogue does not show: PostgreSQL then holds the catalogue to depend
/// on the view, and drops it with the first view that goes, so it never
/// lists one that is not there. A programme with no predicates gets a typed empty
/// catalogue.
fn render_catalog(
    out: &mut String,
    program: &str,
    schema: &str,
    model_hash: &str,
    base: &[&PredicateDecl],
    derived: &[&PredicateDecl],
    history: &[&PredicateDecl],
) {
    let qualified = format!("{}.{}", quote_ident(schema), quote_ident(CATALOG_VIEW));
    out.push_str("\n-- Model catalogue: the programme, its model hash, and the views generated.\n");
    let _ = writeln!(out, "CREATE OR REPLACE VIEW {qualified} AS");

    // Base first, then derived, then history, matching the view blocks
    // above.
    let rows: Vec<(&str, String, &str)> = base
        .iter()
        .map(|p| (p.name.as_str(), ViewKind::Base))
        .chain(derived.iter().map(|p| (p.name.as_str(), ViewKind::Derived)))
        .map(|(name, kind)| (name, snake_case(name), kind.label()))
        .chain(history.iter().map(|p| {
            let name = p.name.as_str();
            (name, history_view_name(name), HISTORY_KIND)
        }))
        .collect();

    if rows.is_empty() {
        out.push_str("SELECT\n");
        out.push_str("    NULL::text AS programme_name,\n");
        out.push_str("    NULL::text AS model_hash,\n");
        out.push_str("    NULL::text AS predicate_name,\n");
        out.push_str("    NULL::text AS view_name,\n");
        out.push_str("    NULL::text AS kind\n");
        out.push_str("WHERE false;\n");
    } else {
        out.push_str(
            "SELECT programme_name, model_hash, predicate_name, view_name, kind FROM ( VALUES\n",
        );
        for (idx, (name, view, kind)) in rows.iter().enumerate() {
            let relation = quote_literal(&format!("{}.{}", quote_ident(schema), quote_ident(view)));
            // Cast the first row's columns so the VALUES list is typed
            // text; later rows infer from it.
            let row = if idx == 0 {
                format!(
                    "    ({}::text, {}::text, {}::text, {}::text, {}::text, {relation}::regclass)",
                    quote_literal(program),
                    quote_literal(model_hash),
                    quote_literal(name),
                    quote_literal(view),
                    quote_literal(kind),
                )
            } else {
                format!(
                    "    ({}, {}, {}, {}, {}, {relation}::regclass)",
                    quote_literal(program),
                    quote_literal(model_hash),
                    quote_literal(name),
                    quote_literal(view),
                    quote_literal(kind),
                )
            };
            let comma = if idx + 1 < rows.len() { "," } else { "" };
            let _ = writeln!(out, "{row}{comma}");
        }
        out.push_str(
            ") AS generated(programme_name, model_hash, predicate_name, view_name, kind, relation);\n",
        );
    }
    let _ = writeln!(
        out,
        "COMMENT ON VIEW {qualified} IS {};",
        quote_literal("Generated by Morpholog; the model catalogue for this view surface")
    );
}

#[cfg(test)]
mod tests;

/// Every (predicate, position) a live derived view would seek on, with
/// the derived claim that needs it: the index needs of the definitions
/// the renderer can express. A definition it cannot contributes none.
pub(crate) fn live_seek_positions(
    program: &morpholog_core::Program,
) -> Vec<((PredicateName, String), usize)> {
    let decls: BTreeMap<&str, &PredicateDecl> = program
        .predicates
        .iter()
        .map(|p| (p.name.as_str(), p))
        .collect();
    let defs: BTreeMap<&str, &Definition> = program
        .definitions
        .iter()
        .map(|d| (d.name.as_str(), d))
        .collect();
    let mut out = Vec::new();
    for claim in &program.derived_claims {
        let Some(head) = decls.get(claim.predicate.as_str()) else {
            continue;
        };
        if let Ok(body) = compile_derived(claim, head, &decls, &defs, "") {
            for (predicate, position) in body.required {
                out.push(((predicate, claim.predicate.to_string()), position));
            }
        }
    }
    out
}
