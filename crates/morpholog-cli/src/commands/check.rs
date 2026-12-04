//! `morpholog check` - parse + validate + lint a `.morph` source file.

use std::io::Write;

use crate::CheckArgs;
use crate::commands::{AlreadyReported, colour, print_json};
use morpholog_cli::envelopes::{
    CheckCode, CheckDiagnostic, CheckRefusal, CheckReport, CheckSubject, CheckedCases,
    CheckedInvariant,
};
use morpholog_core::Bounding;
use morpholog_core::{
    PredicateArgKind, PredicateDecl, PredicateName, PreparedProgram, Program, ReadPlan,
    predicates_written_by,
};
use morpholog_postgres::{CompileReason, InvariantPlan, PgProgram, StoredShape};
use morpholog_surface::{DeclKind, Diagnostic, Place, SourceMap, SourceText, Span};
use std::collections::BTreeMap;
use std::path::Path;

/// Run the `check` subcommand: collect every finding once, then render
/// them the way the caller asked.
///
/// - Parse failure: parse diagnostics, exit 1.
/// - Validation failure: each error caret-located when the source map
///   places it (its declaration, or the exact statement), a plain
///   `error: <message>` line when it has no source anchor. Exit 1.
/// - Both clean: declaration policy, then lints, then `--against`
///   collisions, then the claims stored under `--database-url`. A lint
///   is a hint and the check still passes; under `--strict` it is an
///   error and the check fails.
/// - Fully clean: print nothing and exit 0, or a short summary under
///   `--verbose`; with `--database-url` on an open deployment, a note
///   that it is open. Findings always go to stderr, so stdout stays silent
///   for scripts. `--json` prints every finding to stdout as one object,
///   with byte offsets and line/column; exit codes are the same.
pub(crate) async fn run(args: CheckArgs) -> anyhow::Result<()> {
    let collected = collect(&args).await?;
    let routes = match &collected.prepared {
        Some(prepared) if args.json || args.verbose => {
            Some(invariant_routes(&PgProgram::new(prepared.clone()))?)
        }
        _ => None,
    };
    let verbose_summary = match (&collected.prepared, &routes) {
        (Some(prepared), Some(routes)) if args.verbose => {
            let mut text = summary(prepared, routes, &args.file, &collected.parts);
            if args.database_url.is_some() {
                // The plan above is the programme's; whether this database
                // holds its indexes is `provision indexes --check`'s to say.
                text.push_str(
                    "  index and statistics provisioning: not checked \
                     (run provision indexes --check)\n",
                );
            }
            Some(text)
        }
        _ => None,
    };
    if args.json {
        let payload = CheckReport {
            diagnostics: collected
                .findings
                .iter()
                .map(|f| {
                    CheckDiagnostic::new(
                        f.severity,
                        f.code,
                        f.subject.as_ref().map(|(kind, name)| CheckSubject {
                            kind: kind.name(),
                            name: name.clone(),
                        }),
                        f.message.clone(),
                        f.diagnostic.as_ref().map(|d| d.primary.clone()),
                        f.foreign.as_ref().unwrap_or(&collected.source),
                    )
                })
                .collect(),
            file: args.file.display().to_string(),
            identity: collected.identity,
            invariants: routes,
            parts: collected.parts.clone(),
        };
        print_json(&payload)?;
    } else {
        for f in &collected.findings {
            match &f.diagnostic {
                Some(d) => eprint!(
                    "{}",
                    f.foreign
                        .as_ref()
                        .unwrap_or(&collected.source)
                        .render(d, colour())
                ),
                None => eprintln!("{}: {}", f.severity, f.message),
            }
        }
    }
    if collected.failed {
        return Err(AlreadyReported.into());
    }
    if let Some(text) = verbose_summary {
        write!(super::out::stdout(), "{text}")?;
    }
    if let (Some(prepared), true) = (&collected.prepared, args.ir) {
        return print_ir(prepared.program());
    }
    Ok(())
}

/// One finding, with its caret-located diagnostic when a source map places
/// it. A finding about another programme (a broken `--against` one)
/// carries that programme's text, which places its carets and its `file`.
struct Finding {
    severity: &'static str,
    code: &'static str,
    /// The declaration it concerns, when there is one.
    subject: Option<(DeclKind, String)>,
    message: String,
    diagnostic: Option<Diagnostic>,
    /// The text the diagnostic points into, when that is not the
    /// programme being checked.
    foreign: Option<SourceText>,
}

impl Finding {
    fn error(code: &'static str, message: String, place: Option<Place>) -> Self {
        Self::new("error", Diagnostic::error, code, message, place)
    }
    fn lint(code: &'static str, message: String, place: Option<Place>, strict: bool) -> Self {
        if strict {
            Self::error(code, message, place)
        } else {
            Self::new("hint", Diagnostic::hint, code, message, place)
        }
    }
    fn new(
        severity: &'static str,
        build: fn(String, Span) -> Diagnostic,
        code: &'static str,
        message: String,
        place: Option<Place>,
    ) -> Self {
        let (subject, span) = place.map(|p| ((p.kind, p.name), p.span)).unzip();
        Self {
            severity,
            code,
            subject,
            message: message.clone(),
            diagnostic: span.map(|s| build(message, s)),
            foreign: None,
        }
    }
    fn syntax(message: String, diagnostic: Diagnostic) -> Self {
        Self {
            severity: "error",
            code: CheckCode::SyntaxError.code(),
            subject: None,
            message,
            diagnostic: Some(diagnostic),
            foreign: None,
        }
    }
    /// The finding, pointing into another programme's text.
    fn within(self, source: &SourceText) -> Self {
        Self {
            foreign: self.diagnostic.is_some().then(|| source.clone()),
            ..self
        }
    }
}

struct Collected {
    findings: Vec<Finding>,
    failed: bool,
    source: SourceText,
    /// The files of a programme in parts, in order.
    parts: Option<Vec<String>>,
    /// The prepared programme, for the invariant routes, `--verbose` and
    /// `--ir`; absent when parsing or validation failed.
    prepared: Option<PreparedProgram>,
    /// Whether the `--database-url` deployment is closed; absent without one.
    identity: Option<&'static str>,
}

/// Every finding for the file, in the order the layers run.
async fn collect(args: &CheckArgs) -> anyhow::Result<Collected> {
    let source = crate::commands::read_source(&args.file)?;
    let mut out = Collected {
        findings: Vec::new(),
        failed: false,
        parts: crate::commands::parts::is_manifest(&args.file)
            .then(|| source.files().map(String::from).collect()),
        source,
        prepared: None,
        identity: None,
    };
    let (program, map) = match out.source.parse() {
        Ok(parsed) => parsed,
        Err(diagnostics) => {
            out.failed = true;
            out.findings.extend(
                diagnostics
                    .into_iter()
                    .map(|d| Finding::syntax(d.message.clone(), d)),
            );
            return Ok(out);
        }
    };
    // Building the `PreparedProgram` validates: `Err` holds the same
    // errors `program.validate()` would.
    let prepared = match PreparedProgram::new(program) {
        Ok(prepared) => prepared,
        Err(errors) => {
            out.failed = true;
            out.findings.extend(
                errors
                    .iter()
                    .map(|e| Finding::error(e.code(), e.to_string(), map.place_error(e))),
            );
            return Ok(out);
        }
    };
    for finding in &morpholog_postgres::validate_declarations(prepared.program()) {
        out.failed = true;
        out.findings.push(Finding::error(
            CheckCode::ReservedPredicateMisdeclared.code(),
            finding.to_string(),
            map.place(DeclKind::Predicate, &finding.predicate),
        ));
    }
    for lint in &morpholog_core::lints(&prepared) {
        out.failed |= args.strict;
        out.findings.push(Finding::lint(
            lint.code(),
            lint.to_string(),
            map.place_lint(lint),
            args.strict,
        ));
    }
    let mut others = Vec::new();
    for path in &args.against {
        if let Err(e) = refuse_self_comparison(&args.file, path) {
            out.failed = true;
            out.findings.push(Finding::error(
                CheckCode::AgainstItself.code(),
                e.to_string(),
                None,
            ));
            continue;
        }
        match load_against(path) {
            Err(findings) => {
                out.failed = true;
                out.findings.extend(findings);
            }
            Ok(other) => {
                for lint in &morpholog_core::shared_writer_lints(prepared.program(), &other) {
                    out.failed |= args.strict;
                    out.findings.push(Finding::lint(
                        lint.code(),
                        format!("against {}: {lint}", path.display()),
                        map.place_lint(lint),
                        args.strict,
                    ));
                }
                for finding in declaration_conflicts(prepared.program(), &other, path, &map) {
                    out.failed = true;
                    out.findings.push(finding);
                }
                others.push(other);
            }
        }
    }
    if let Some(url) = &args.database_url {
        let pool = crate::commands::connect_or_report(url, args.json).await?;
        let identity = crate::commands::warn_on_identity(&pool).await?;
        out.identity = Some(match identity {
            morpholog_postgres::DeploymentIdentity::Open => "open",
            morpholog_postgres::DeploymentIdentity::Closed { .. } => "closed",
        });
        let shapes = morpholog_postgres::stored_claim_shapes(&pool).await?;
        for finding in misfits(prepared.program(), &shapes, &map) {
            out.failed = true;
            out.findings.push(finding);
        }
        for (predicate, claims) in undeclared(prepared.program(), &others, &shapes) {
            out.failed |= args.strict;
            out.findings.push(Finding::lint(
                CheckCode::StoredPredicateUndeclared.code(),
                format!(
                    "stored predicate `{predicate}` has {} but is not declared by any \
                     supplied programme",
                    plural(claims, "current claim", "current claims")
                ),
                None,
                args.strict,
            ));
        }
    }
    out.prepared = Some(prepared);
    Ok(out)
}

/// The predicates `this` and `other` both declare with different fields.
/// Claims live by name and position in one table, so the two would each
/// miss the claims the other admits. Field names are free to differ.
fn declaration_conflicts(
    this: &Program,
    other: &Program,
    path: &Path,
    map: &SourceMap,
) -> Vec<Finding> {
    this.predicates
        .iter()
        .filter_map(|decl| {
            let theirs = other.predicates.iter().find(|d| d.name == decl.name)?;
            let kinds =
                |d: &PredicateDecl| d.args.iter().map(|a| a.kind.clone()).collect::<Vec<_>>();
            if kinds(decl) == kinds(theirs) {
                return None;
            }
            Some(Finding::error(
                CheckCode::AgainstDeclaresDifferently.code(),
                format!(
                    "against {}: predicate `{}` is declared ({}) here and ({}) there; \
                     each programme would miss the claims the other admits",
                    path.display(),
                    decl.name,
                    fields(decl),
                    fields(theirs),
                ),
                map.place(DeclKind::Predicate, decl.name.as_str()),
            ))
        })
        .collect()
}

/// One error per way the stored claims of a declared predicate fail to
/// fit its declaration: a different number of fields, or a field holding
/// another kind. The kind rule is the one admission applies,
/// [`PredicateArgKind::holds`].
fn misfits(program: &Program, shapes: &[StoredShape], map: &SourceMap) -> Vec<Finding> {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum Misfit {
        Arity(usize),
        Kind(usize, PredicateArgKind),
    }
    // Keyed by the declaration's position, so findings follow the source.
    let mut counted: BTreeMap<(usize, Misfit), i64> = BTreeMap::new();
    for shape in shapes {
        let Some(d) = program
            .predicates
            .iter()
            .position(|d| d.name == shape.predicate)
        else {
            continue;
        };
        let decl = &program.predicates[d];
        if decl.args.len() != shape.kinds.len() {
            *counted
                .entry((d, Misfit::Arity(shape.kinds.len())))
                .or_default() += shape.claims;
            continue;
        }
        for (i, (arg, stored)) in decl.args.iter().zip(&shape.kinds).enumerate() {
            if !arg.kind.holds(stored) {
                *counted
                    .entry((d, Misfit::Kind(i, stored.clone())))
                    .or_default() += shape.claims;
            }
        }
    }
    counted
        .into_iter()
        .map(|((d, misfit), claims)| {
            let decl = &program.predicates[d];
            let name = &decl.name;
            let (code, message) = match misfit {
                Misfit::Arity(stored) => (
                    CheckCode::StoredFieldCount,
                    format!(
                        "predicate `{name}` declares {} ({}), but {} {stored}; no pattern in \
                         this programme can match them",
                        plural(decl.args.len(), "field", "fields"),
                        fields(decl),
                        plural(claims, "stored claim has", "stored claims have"),
                    ),
                ),
                Misfit::Kind(i, stored) => (
                    CheckCode::StoredFieldKind,
                    format!(
                        "field `{}` of predicate `{name}` is declared {}, but {} {stored} there",
                        decl.args[i].name,
                        decl.args[i].kind,
                        plural(claims, "stored claim holds", "stored claims hold"),
                    ),
                ),
            };
            Finding::error(
                code.code(),
                message,
                map.place(DeclKind::Predicate, name.as_str()),
            )
        })
        .collect()
}

/// Stored predicates no supplied programme declares, with their counts.
fn undeclared<'a>(
    program: &Program,
    others: &[Program],
    shapes: &'a [StoredShape],
) -> BTreeMap<&'a PredicateName, i64> {
    let declared = |name: &PredicateName| {
        std::iter::once(program)
            .chain(others)
            .any(|p| p.predicates.iter().any(|d| &d.name == name))
    };
    let mut counted = BTreeMap::new();
    for shape in shapes.iter().filter(|s| !declared(&s.predicate)) {
        *counted.entry(&shape.predicate).or_default() += shape.claims;
    }
    counted
}

fn fields(decl: &PredicateDecl) -> String {
    decl.args
        .iter()
        .map(|a| format!("{}: {}", a.name, a.kind))
        .collect::<Vec<_>>()
        .join(", ")
}

fn plural(n: impl std::fmt::Display, one: &str, many: &str) -> String {
    let n = n.to_string();
    if n == "1" {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// Refuse `--against` the file being checked: every write would collide
/// with itself.
fn refuse_self_comparison(file: &Path, against: &Path) -> anyhow::Result<()> {
    let same = match (file.canonicalize(), against.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => file == against,
    };
    if same {
        anyhow::bail!(
            "--against {} is the file being checked; a programme cannot collide with itself",
            against.display()
        );
    }
    Ok(())
}

/// The programme behind an `--against` path, held to the same parse,
/// validation and declaration-policy floor as the checked file (not its
/// lints). On failure, the findings name the path and carry its source.
fn load_against(path: &Path) -> Result<Program, Vec<Finding>> {
    let against = path.display();
    let source = crate::commands::read_source(path).map_err(|e| {
        vec![Finding::error(
            CheckCode::AgainstUnreadable.code(),
            format!("against {against}: {e:#}"),
            None,
        )]
    })?;
    let (program, map) = source.parse().map_err(|diagnostics| {
        diagnostics
            .into_iter()
            .map(|d| {
                Finding::syntax(format!("against {against}: {}", d.message), d).within(&source)
            })
            .collect::<Vec<_>>()
    })?;
    let prepared = PreparedProgram::new(program).map_err(|errors| {
        errors
            .iter()
            .map(|e| {
                let message = format!("against {against}: {e}");
                Finding::error(e.code(), message, map.place_error(e)).within(&source)
            })
            .collect::<Vec<_>>()
    })?;
    let policy = morpholog_postgres::validate_declarations(prepared.program());
    if !policy.is_empty() {
        return Err(policy
            .iter()
            .map(|f| {
                Finding::error(
                    CheckCode::ReservedPredicateMisdeclared.code(),
                    format!("against {against}: {f}"),
                    map.place(DeclKind::Predicate, &f.predicate),
                )
                .within(&source)
            })
            .collect());
    }
    Ok(prepared.program().clone())
}

/// `check --ir`: print the validated programme's internal representation
/// as pretty JSON, for debugging.
///
/// `Program` does not derive `Serialize`, so this is a projection:
/// declarations are structural, and rule bodies render through the
/// canonical formatter.
fn print_ir(program: &Program) -> anyhow::Result<()> {
    let invariants_payload: Vec<serde_json::Value> = program
        .invariants
        .iter()
        .map(|inv| {
            serde_json::json!({
                "name": &inv.name,
                "version": inv.version,
                "body": morpholog_core::format::format_prop_source(program, &inv.body),
            })
        })
        .collect();

    let definitions_payload: Vec<serde_json::Value> = program
        .definitions
        .iter()
        .map(|d| {
            let (names, body) = match &d.body {
                morpholog_core::DefinitionBody::Prop(body) => (
                    "condition",
                    morpholog_core::format::format_prop_source(program, body),
                ),
                morpholog_core::DefinitionBody::Value(body) => (
                    "figure",
                    morpholog_core::format::format_value_source(program, body),
                ),
            };
            serde_json::json!({
                "name": &d.name,
                "parameters": &d.parameters,
                "names": names,
                "body": body,
            })
        })
        .collect();

    let transformations_payload: Vec<serde_json::Value> = program
        .transformations
        .iter()
        .map(|t| {
            let body_lines: Vec<String> = t
                .body
                .iter()
                .map(|s| morpholog_core::format::format_stmt_source(program, s, 0))
                .collect();
            serde_json::json!({
                "name": &t.name,
                "parameters": &t.parameters,
                "body": body_lines,
            })
        })
        .collect();

    let derived_payload: Vec<serde_json::Value> = program
        .derived_claims
        .iter()
        .map(|d| {
            let values: Vec<serde_json::Value> = d
                .values
                .iter()
                .map(|v| {
                    serde_json::json!({
                        "name": &v.name,
                        "expr": morpholog_core::format::format_value_source(program, &v.expr),
                    })
                })
                .collect();
            serde_json::json!({
                "predicate": &d.predicate,
                "keys": &d.keys,
                "over": morpholog_core::format::format_prop_source(program, &d.domain),
                "values": values,
            })
        })
        .collect();

    let payload = serde_json::json!({
        "name": program.name,
        "predicates": program.predicates,
        "definitions": definitions_payload,
        "invariants": invariants_payload,
        "transformations": transformations_payload,
        "derived_claims": derived_payload,
    });
    print_json(&payload)
}

/// Each invariant's route as the production plan (`PgProgram::new`)
/// decides it, in programme order: no refusal means SQL checks it, a
/// refusal keeps it with the interpreter. Not a rendering of every
/// `InvariantPlan`: a plan forced to the interpreter has no refusals to
/// report, and `check` never builds one.
fn invariant_routes(pg: &PgProgram) -> anyhow::Result<Vec<CheckedInvariant>> {
    let refusals = match pg.plan() {
        InvariantPlan::Compiled => &[][..],
        InvariantPlan::Interpreted { refusals } | InvariantPlan::Mixed { refusals, .. } => refusals,
    };
    let prepared = pg.prepared();
    prepared
        .program()
        .invariants
        .iter()
        .zip(prepared.impact_plans())
        .map(|(inv, plan)| {
            let cases = match plan.bounding() {
                Bounding::Bound => CheckedCases {
                    because: None,
                    kind: "bound",
                },
                Bounding::Whole(widening) => CheckedCases {
                    because: Some(widening.to_string()),
                    kind: "whole",
                },
            };
            Ok(match refusals.iter().find(|r| r.invariant == inv.name) {
                None => CheckedInvariant {
                    cases,
                    name: inv.name.to_string(),
                    refusal: None,
                    route: "compiled",
                },
                Some(r) => CheckedInvariant {
                    cases,
                    name: inv.name.to_string(),
                    refusal: Some(CheckRefusal {
                        kind: refusal_kind(&r.reason)?,
                        message: r.reason.to_string(),
                    }),
                    route: "interpreted",
                },
            })
        })
        .collect()
}

/// The report's own name for a refusal. The list is part of the result
/// contract, so a compiler reason it does not name is an error until the
/// schema names it, never folded into a kind that already exists. A
/// validated programme cannot produce the defensive unvalidated-shape
/// reason, so it has no kind either.
fn refusal_kind(reason: &CompileReason) -> anyhow::Result<&'static str> {
    Ok(match reason {
        CompileReason::Construct { .. } => "construct",
        CompileReason::ComparisonDomain { .. } => "comparison_domain",
        CompileReason::ArgumentKind { .. } => "argument_kind",
        CompileReason::Literal { .. } => "literal",
        CompileReason::SumShape { .. } => "sum_shape",
        CompileReason::ComparisonShape { .. } => "comparison_shape",
        CompileReason::DisjunctionShape { .. } => "disjunction_shape",
        other => anyhow::bail!(
            "the check report has no kind for the refusal \"{other}\"; \
             the result schema must name it before check can report it"
        ),
    })
}

/// The `--verbose` success summary: the file path, programme name, a count
/// per declaration kind, how invariants are checked (compiled to SQL,
/// interpreted, or mixed, with each refusal named), and which a change
/// may check whole, with the construct responsible.
fn summary(
    prepared: &PreparedProgram,
    routes: &[CheckedInvariant],
    file: &Path,
    parts: &Option<Vec<String>>,
) -> String {
    let p = prepared.program();
    let parts = parts
        .as_ref()
        .map(|files| format!("  parts: {}\n", files.join(", ")))
        .unwrap_or_default();
    // A declaration such as `unique by` adds a rule the author did not
    // write, so the author's own count is shown beside the total.
    let generated = morpholog_core::guarantees(prepared)
        .iter()
        .filter(|g| g.from.is_some())
        .count();
    let invariants = match generated {
        0 => p.invariants.len().to_string(),
        n => format!(
            "{} ({} declared, {n} from declarations)",
            p.invariants.len(),
            p.invariants.len() - n
        ),
    };
    let mut out = format!(
        "ok: {}\nprogram: {}\n{parts}  predicates: {}\n  definitions: {}\n  invariants: {invariants}\n  transformations: {}\n  intents: {}\n  derived claims: {}\n",
        file.display(),
        p.name,
        p.predicates.len(),
        p.definitions.len(),
        p.transformations.len(),
        p.intents.len(),
        p.derived_claims.len(),
    );
    let refused: Vec<(&str, &str)> = routes
        .iter()
        .filter_map(|r| {
            r.refusal
                .as_ref()
                .map(|f| (r.name.as_str(), f.message.as_str()))
        })
        .collect();
    let compiled = routes.len() - refused.len();
    if refused.is_empty() {
        out.push_str("  invariant checks: compiled\n");
    } else if compiled == 0 {
        out.push_str("  invariant checks: interpreted\n");
    } else {
        out.push_str(&format!(
            "  invariant checks: mixed, {compiled} compiled, {} interpreted\n",
            refused.len()
        ));
    }
    for (name, message) in refused {
        out.push_str(&format!("    {name}: {message}\n"));
    }
    let whole: Vec<(&str, &str)> = routes
        .iter()
        .filter_map(|r| r.cases.because.as_deref().map(|b| (r.name.as_str(), b)))
        .collect();
    if whole.is_empty() {
        out.push_str("  invariant cases: all bound\n");
    } else {
        out.push_str(&format!(
            "  invariant cases: {} may check whole\n",
            whole.len()
        ));
    }
    for (name, because) in whole {
        out.push_str(&format!("    {name}: {because}\n"));
    }
    out.push_str(&whole_reads(p));
    let ordered = morpholog_core::ordered_sums(p);
    if !ordered.is_empty() {
        out.push_str("  eligible ordered sums and tests:\n");
        for (place, order) in ordered {
            out.push_str(&format!("    {place}: {order}\n"));
        }
    }
    let grids = morpholog_core::grid_costs(p);
    if !grids.is_empty() {
        out.push_str("  grid costs:\n");
        for (place, cost) in grids {
            out.push_str(&format!("    {place}: {cost}\n"));
        }
    }
    out
}

/// The body reads that load a predicate whole, each with the statement
/// and rule it sits in and the definitions it was reached through. Under
/// SERIALIZABLE any concurrent write to a predicate read whole can count
/// against the read, so these are the first places to look when
/// concurrent proposals retry; a read keyed by something the
/// transformation knows when the read runs (a parameter, `actor`, a
/// literal, a value an earlier `bind` found) is not listed. A read of a predicate the transformation itself writes
/// is marked, since two copies of the act can then conflict on unrelated
/// records.
fn whole_reads(p: &Program) -> String {
    let mut lines = Vec::new();
    for t in &p.transformations {
        let written = predicates_written_by(t);
        for read in ReadPlan::whole_reads(t, &p.definitions) {
            let mut at = format!("statement {}", read.statement);
            if let Some(rule) = &read.rule {
                at.push_str(&format!(" `{rule}`"));
            }
            if !read.through.is_empty() {
                let through: Vec<String> = read.through.iter().map(ToString::to_string).collect();
                at.push_str(&format!(", through {}", through.join(" > ")));
            }
            if written.contains(&read.predicate) {
                at.push_str(&format!(
                    "; {} also writes {}, so concurrent {} proposals can conflict even on different records",
                    t.name, read.predicate, t.name
                ));
            }
            lines.push(format!(
                "    {} reads {} whole: {at}\n",
                t.name, read.predicate
            ));
        }
    }
    if lines.is_empty() {
        return "  body read plan: all keyed\n".to_string();
    }
    format!(
        "  body read plan: {} whole\n{}",
        lines.len(),
        lines.concat()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use morpholog_core::ir_builder::program;
    use morpholog_core::{OrderedDomain, PredicateArgKind};
    use std::collections::BTreeSet;

    /// The kinds `check` can emit are exactly the kinds the result schema
    /// publishes: one per reachable compiler reason, none stale in the
    /// schema, and the defensive unvalidated-shape reason has none.
    #[test]
    fn the_refusal_kinds_are_exactly_the_published_list() {
        let reachable = [
            CompileReason::Construct { construct: "or" },
            CompileReason::ComparisonDomain {
                domain: OrderedDomain::Duration,
            },
            CompileReason::ArgumentKind {
                kind: PredicateArgKind::Any,
            },
            CompileReason::Literal { kind: "duration" },
            CompileReason::SumShape { detail: "shape" },
            CompileReason::ComparisonShape { detail: "shape" },
            CompileReason::DisjunctionShape { detail: "shape" },
        ];
        let emitted: BTreeSet<&str> = reachable.iter().map(|r| refusal_kind(r).unwrap()).collect();
        assert_eq!(emitted.len(), reachable.len(), "two reasons share a kind");
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../schemas/result.json")).unwrap();
        let published: BTreeSet<&str> =
            schema["$defs"]["check_refusal"]["properties"]["kind"]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
        assert_eq!(emitted, published);
        assert!(
            refusal_kind(&CompileReason::UnvalidatedShape {
                detail: String::new()
            })
            .is_err()
        );
    }

    #[test]
    fn summary_names_the_program_and_counts_each_declaration_kind() {
        let p = PgProgram::new(PreparedProgram::new(program("demo").build()).unwrap());
        let routes = invariant_routes(&p).unwrap();
        let s = summary(p.prepared(), &routes, Path::new("demo.morph"), &None);
        assert_eq!(
            s,
            "ok: demo.morph\nprogram: demo\n  predicates: 0\n  definitions: 0\n  invariants: 0\n  transformations: 0\n  intents: 0\n  derived claims: 0\n  invariant checks: compiled\n  invariant cases: all bound\n  body read plan: all keyed\n"
        );
    }
}
