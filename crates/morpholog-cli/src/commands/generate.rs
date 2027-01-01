//! `morpholog generate python-client` - emit a typed, stdlib-only
//! Python client for a `.morph` programme.
//!
//! The static modules are copied verbatim from `templates/python_client/`,
//! so the files the template tests run are the files embedders get. Two
//! are generated per programme: `models.py` (a request dataclass per
//! transformation, a read model per predicate, a payload per intent) and
//! `__init__.py` (the version check, plus the model hash and binary
//! version stamps an embedder's CI can compare).
//!
//! Models read `ParamKind` and the declarations directly, not the JSON
//! schema, so a new kind breaks the exhaustive matches below at compile
//! time instead of being misread.
//!
//! Refusal is whole-run: every parameter and field is checked before
//! anything is written, and any unsupported kind or name fails the run
//! with every finding listed and the output directory untouched.

use std::fmt::Write as _;

use anyhow::Context;
use morpholog_core::{
    ArgDecl, ParamKind, PredicateArgKind, Program, Transformation, ValidatedProgram, Var,
    transformation_param_kinds,
};

use crate::GeneratePythonClientArgs;
use crate::commands::{AlreadyReported, parse_or_report, validate_or_report};

pub(crate) const VALUES_PY: &str = include_str!("../../templates/python_client/values.py");
const ENVELOPES_PY: &str = include_str!("../../templates/python_client/envelopes.py");
const ADAPTER_PY: &str = include_str!("../../templates/python_client/adapter.py");
const SESSION_PY: &str = include_str!("../../templates/python_client/session.py");

/// The oldest Python the emitted package supports, checked at import.
/// Raise it only deliberately.
const PYTHON_FLOOR: (u32, u32) = (3, 12);

pub(crate) fn run(args: &GeneratePythonClientArgs) -> anyhow::Result<()> {
    let parsed = parse_or_report(&args.file)?;
    let validated = validate_or_report(&parsed)?;
    let program = &parsed.program;

    let refusals = sweep(program, &validated)?;
    if !refusals.is_empty() {
        for refusal in &refusals {
            eprintln!("error: {refusal}");
        }
        eprintln!(
            "generate python-client refused: {} finding(s); nothing was written",
            refusals.len()
        );
        return Err(AlreadyReported.into());
    }

    // Render everything in memory first, so a refusal never leaves a
    // partial package. (An IO failure mid-write still can; regenerate.)
    let models = render_models(program, &validated)?;
    let init = render_init(program, env!("CARGO_PKG_VERSION"));
    let files = [
        ("__init__.py", init.as_str()),
        ("models.py", models.as_str()),
        ("values.py", VALUES_PY),
        ("envelopes.py", ENVELOPES_PY),
        ("adapter.py", ADAPTER_PY),
        ("session.py", SESSION_PY),
    ];

    let package_dir = args.out.join("morpholog_client");
    if args.check {
        return report_drift(&package_dir, &files);
    }

    std::fs::create_dir_all(&package_dir)?;
    for (name, content) in files {
        std::fs::write(package_dir.join(name), content)?;
    }
    eprintln!(
        "generated {} ({} transformations, {} predicates, {} intents)",
        package_dir.display(),
        program.transformations.len(),
        program.predicates.len(),
        program.intents.len(),
    );
    Ok(())
}

/// `--check`: compare the rendered package against what is on disk and
/// write nothing.
///
/// The exit code is the contract: zero when the package holds exactly the
/// generated files, each agreeing, and non-zero on any difference, missing
/// file, entry the generator does not write (`__pycache__` aside) or
/// unreadable directory. The stderr prose is for a human reading a CI
/// log, not for parsing.
fn report_drift(package_dir: &std::path::Path, files: &[(&str, &str)]) -> anyhow::Result<()> {
    let mut drifted: Vec<String> = Vec::new();
    for (name, expected) in files {
        let path = package_dir.join(name);
        match std::fs::read_to_string(&path) {
            Ok(found) if found == *expected => {}
            Ok(_) => drifted.push(format!("{name}: differs")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                drifted.push(format!("{name}: missing"));
            }
            Err(e) => drifted.push(format!("{name}: unreadable ({e})")),
        }
    }
    match std::fs::read_dir(package_dir) {
        Ok(entries) => {
            let mut strays = Vec::new();
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name != "__pycache__" && !files.iter().any(|(f, _)| *f == name) {
                    let dir = if entry.file_type()?.is_dir() { "/" } else { "" };
                    strays.push(format!("{name}{dir}: not generated; delete it"));
                }
            }
            strays.sort();
            drifted.extend(strays);
        }
        // Every file is already reported missing.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => drifted.push(format!("{}: unreadable ({e})", package_dir.display())),
    }
    if drifted.is_empty() {
        eprintln!(
            "{} is current ({} files)",
            package_dir.display(),
            files.len()
        );
        return Ok(());
    }
    for entry in &drifted {
        eprintln!("error: {entry}");
    }
    eprintln!(
        "{} is stale: {} difference(s); regenerate without --check",
        package_dir.display(),
        drifted.len(),
    );
    Err(AlreadyReported.into())
}

// ============================================================
// The refusal sweep.
// ============================================================

use morpholog_core::{PYTHON_CLIENT_MEMBERS as RESERVED_MEMBERS, PYTHON_KEYWORDS};

fn kind_supported(kind: &PredicateArgKind) -> bool {
    matches!(
        kind,
        PredicateArgKind::Subject
            | PredicateArgKind::Decimal
            | PredicateArgKind::Date
            | PredicateArgKind::Timestamp
            | PredicateArgKind::Duration
            | PredicateArgKind::Bool
            | PredicateArgKind::Quantity(_)
    )
}

fn name_refusal(owner: &str, name: &str) -> Option<String> {
    let emittable = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !emittable {
        return Some(format!(
            "{owner}: `{name}` is not an emittable Python identifier"
        ));
    }
    if PYTHON_KEYWORDS.contains(&name) {
        return Some(format!(
            "{owner}: `{name}` is a Python keyword; rename the field"
        ));
    }
    if RESERVED_MEMBERS.contains(&name) {
        return Some(format!(
            "{owner}: `{name}` collides with a generated member name; rename the field"
        ));
    }
    None
}

/// Param kinds for a transformation the programme declares. The lookup
/// cannot miss, but fails cleanly rather than panic.
fn param_kinds(
    validated: &ValidatedProgram<'_>,
    name: &morpholog_core::TransformationName,
) -> anyhow::Result<Vec<(Var, ParamKind)>> {
    transformation_param_kinds(validated, name)
        .with_context(|| format!("inferring parameter kinds for `{name}`"))
}

/// Collect every reason this programme cannot be generated for, across
/// the whole surface, so the author sees one complete work list.
fn sweep(program: &Program, validated: &ValidatedProgram<'_>) -> anyhow::Result<Vec<String>> {
    let mut refusals = Vec::new();
    for transformation in &program.transformations {
        let owner = format!("transformation `{}`", transformation.name);
        let kinds = param_kinds(validated, &transformation.name)?;
        for (param, kind) in &kinds {
            if let Some(refusal) = name_refusal(&owner, param.as_str()) {
                refusals.push(refusal);
            }
            match kind {
                ParamKind::Concrete(concrete) if kind_supported(concrete) => {}
                ParamKind::Concrete(concrete) => refusals.push(format!(
                    "{owner}: parameter `{param}` has kind {concrete}, which the generated \
                     client does not carry yet (it arrives when a worked embedder forces it)"
                )),
                ParamKind::Polymorphic | ParamKind::Unconstrained | ParamKind::Ambiguous(_) => {
                    refusals.push(format!(
                        "{owner}: parameter `{param}` has no single concrete kind; a typed \
                         request model cannot choose a branch safely (the same rule as \
                         --args-named)"
                    ));
                }
                // A collection of a supported scalar becomes a typed list;
                // any other element kind is refused.
                ParamKind::Collection(element) => match element.as_ref() {
                    ParamKind::Concrete(c) if kind_supported(c) => {}
                    _ => refusals.push(format!(
                        "{owner}: parameter `{param}` is a collection whose item kind the \
                         generated client cannot type (it must be a single supported scalar)"
                    )),
                },
                ParamKind::Rows(fields) => {
                    sweep_decl(
                        &format!("{owner}, rows of `{param}`"),
                        fields,
                        &mut refusals,
                    );
                }
            }
        }
    }
    for predicate in &program.predicates {
        sweep_decl(
            &format!("predicate `{}`", predicate.name),
            &predicate.args,
            &mut refusals,
        );
    }
    for intent in &program.intents {
        sweep_decl(
            &format!("intent `{}`", intent.name),
            &intent.args,
            &mut refusals,
        );
    }

    // `capture_trade` and `CaptureTrade` both become `CaptureTradeRequest`,
    // so two valid declarations can collide. Refuse, naming both. The
    // suffixes keep transformations, predicates and intents apart.
    sweep_class_collisions(
        "transformation",
        "Request",
        program.transformations.iter().map(|t| t.name.as_str()),
        &mut refusals,
    );
    let mut row_classes = Vec::new();
    for transformation in &program.transformations {
        for (param, kind) in param_kinds(validated, &transformation.name)? {
            if matches!(kind, ParamKind::Rows(_)) {
                row_classes.push(format!("{}_{param}", transformation.name));
            }
        }
    }
    sweep_class_collisions(
        "rows parameter",
        "Item",
        row_classes.iter().map(String::as_str),
        &mut refusals,
    );
    sweep_class_collisions(
        "predicate",
        "Claim",
        program.predicates.iter().map(|p| p.name.as_str()),
        &mut refusals,
    );
    sweep_class_collisions(
        "intent",
        "Payload",
        program.intents.iter().map(|i| i.name.as_str()),
        &mut refusals,
    );
    Ok(refusals)
}

fn sweep_class_collisions<'a>(
    category: &str,
    suffix: &str,
    names: impl Iterator<Item = &'a str>,
    refusals: &mut Vec<String>,
) {
    let mut by_class: std::collections::BTreeMap<String, Vec<&str>> =
        std::collections::BTreeMap::new();
    for name in names {
        by_class
            .entry(format!("{}{suffix}", camel(name)))
            .or_default()
            .push(name);
    }
    for (class, sources) in by_class {
        if sources.len() > 1 {
            refusals.push(format!(
                "{category}s {} all generate class `{class}`; rename one",
                sources
                    .iter()
                    .map(|s| format!("`{s}`"))
                    .collect::<Vec<_>>()
                    .join(" and ")
            ));
        }
    }
}

fn sweep_decl(owner: &str, args: &[ArgDecl], refusals: &mut Vec<String>) {
    for arg in args {
        if let Some(refusal) = name_refusal(owner, &arg.name) {
            refusals.push(refusal);
        }
        if !kind_supported(&arg.kind) {
            refusals.push(format!(
                "{owner}: field `{}` has kind {}, which the generated client does not \
                 carry yet (it arrives when a worked embedder forces it)",
                arg.name, arg.kind
            ));
        }
    }
}

// ============================================================
// Rendering.
// ============================================================

/// `capture_trade` -> `CaptureTrade`; already-camel names pass through.
fn camel(name: &str) -> String {
    name.split('_')
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let mut chars = segment.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

/// The Python annotation, the `values` reader for a named read, and the
/// docstring qualifier for one supported kind. The match is exhaustive so
/// a new kind fails to compile here rather than emit a wrong model.
fn kind_map(kind: &PredicateArgKind) -> (&'static str, &'static str, Option<String>) {
    match kind {
        PredicateArgKind::Subject => ("str", "named_text", None),
        PredicateArgKind::Decimal => ("Decimal", "named_decimal", None),
        PredicateArgKind::Date => ("date", "named_date", None),
        PredicateArgKind::Timestamp => ("datetime", "named_timestamp", None),
        PredicateArgKind::Duration => ("values.Duration", "named_duration", None),
        PredicateArgKind::Bool => ("bool", "named_bool", None),
        PredicateArgKind::Quantity(unit) => (
            "Decimal",
            "named_decimal",
            Some(format!(
                "amount in {unit} (the declaration carries the unit)"
            )),
        ),
        PredicateArgKind::Collection | PredicateArgKind::CalendarSpan | PredicateArgKind::Any => {
            unreachable!("the refusal sweep rejected unsupported kinds before rendering")
        }
    }
}

fn module_header(out: &mut String, what: &str, program: &Program) {
    let _ = writeln!(
        out,
        "\"\"\"{what} for programme `{}`.\n\nGENERATED by `morpholog generate python-client` - do not edit;\nregenerate when the programme changes. The model hash in\n`__init__.py` names the rules this client was built against.\n\"\"\"\n",
        program.name
    );
}

/// The class one row of a declared rows parameter becomes.
fn row_class(transformation: &Transformation, param: &Var) -> String {
    camel(&format!("{}_{param}_item", transformation.name))
}

fn render_row(out: &mut String, transformation: &Transformation, param: &Var, fields: &[ArgDecl]) {
    let _ = write!(
        out,
        "\n\n@dataclass(frozen=True)\nclass {}:\n    \"\"\"One row of `{param}`, for `{}`.\"\"\"\n\n",
        row_class(transformation, param),
        transformation.name
    );
    for field in fields {
        let (annotation, _, qualifier) = kind_map(&field.kind);
        let _ = writeln!(out, "    {}: {annotation}", field.name);
        if let Some(qualifier) = qualifier {
            let _ = writeln!(out, "    # {qualifier}");
        }
    }
    let encodes: Vec<String> = fields.iter().map(|field| encode(&field.name)).collect();
    render_to_args_named(out, &encodes);
}

/// One scalar field's line in `to_args_named`.
fn encode(name: &str) -> String {
    call(
        12,
        &format!("\"{name}\": values.encode_named"),
        &[format!("self.{name}")],
        ",",
    )
}

fn render_to_args_named(out: &mut String, encodes: &[String]) {
    let _ = write!(
        out,
        "\n    def to_args_named(self) -> dict[str, object]:\n        return {{\n{}\n        }}\n",
        encodes.join("\n")
    );
}

fn render_models(program: &Program, validated: &ValidatedProgram<'_>) -> anyhow::Result<String> {
    let mut out = String::new();

    // Request models: one frozen dataclass per transformation, fields in
    // declaration order (as in x-morpholog-arg-order), each able to encode
    // itself for --args-named.
    for transformation in &program.transformations {
        let kinds = param_kinds(validated, &transformation.name)?;
        for (param, kind) in &kinds {
            if let ParamKind::Rows(fields) = kind {
                render_row(&mut out, transformation, param, fields);
            }
        }
        let class = format!("{}Request", camel(transformation.name.as_str()));
        let _ = write!(
            out,
            "\n\n@dataclass(frozen=True)\nclass {class}:\n    \"\"\"Arguments for `{}`.\"\"\"\n\n    TRANSFORMATION: ClassVar[str] = \"{}\"\n\n",
            transformation.name, transformation.name
        );
        let mut encodes = Vec::new();
        for (param, kind) in &kinds {
            // Only scalars and collections of scalars get this far; a
            // collection becomes a typed `list[...]` field.
            let (annotation, qualifier, encode) = match kind {
                ParamKind::Concrete(concrete) => {
                    let (annotation, _, qualifier) = kind_map(concrete);
                    (annotation.to_string(), qualifier, encode(param.as_str()))
                }
                ParamKind::Collection(element) => {
                    let ParamKind::Concrete(concrete) = element.as_ref() else {
                        unreachable!("the sweep rejected collections of non-concrete elements")
                    };
                    let (item_annotation, _, qualifier) = kind_map(concrete);
                    (
                        format!("list[{item_annotation}]"),
                        qualifier,
                        format!(
                            "            \"{param}\": [values.encode_named(x) for x in self.{param}],"
                        ),
                    )
                }
                ParamKind::Rows(_) => (
                    format!("list[{}]", row_class(transformation, param)),
                    None,
                    format!(
                        "            \"{param}\": [row.to_args_named() for row in self.{param}],"
                    ),
                ),
                _ => unreachable!("the refusal sweep rejected non-concrete parameter kinds"),
            };
            let _ = writeln!(out, "    {param}: {annotation}");
            if let Some(qualifier) = qualifier {
                let _ = writeln!(out, "    # {qualifier}");
            }
            encodes.push(encode);
        }
        render_to_args_named(&mut out, &encodes);
    }

    // Read models: one per predicate, parsing values by declared kind.
    for predicate in &program.predicates {
        let class = format!("{}Claim", camel(predicate.name.as_str()));
        let _ = write!(
            out,
            "\n\n@dataclass(frozen=True)\nclass {class}:\n    \"\"\"One admitted `{}` claim, decoded by declared kind.\"\"\"\n\n    PREDICATE: ClassVar[str] = \"{}\"\n\n",
            predicate.name, predicate.name
        );
        for arg in &predicate.args {
            let (annotation, _, qualifier) = kind_map(&arg.kind);
            let _ = writeln!(out, "    {}: {annotation}", arg.name);
            if let Some(qualifier) = qualifier {
                let _ = writeln!(out, "    # {qualifier}");
            }
        }
        let fields = predicate
            .args
            .iter()
            .map(|a| format!("\"{}\"", a.name))
            .collect::<Vec<_>>();
        let named_fields = call(
            8,
            "values.named_fields",
            &[
                format!("\"{}\"", predicate.name),
                "args".to_string(),
                tuple_literal(&fields, PYTHON_WIDTH - 13),
            ],
            "",
        );
        let reads = predicate
            .args
            .iter()
            .map(|a| {
                let (_, reader, _) = kind_map(&a.kind);
                let read = call(
                    12,
                    &format!("{}=values.{reader}", a.name),
                    &[
                        format!("\"{}.{}\"", predicate.name, a.name),
                        format!("args[\"{}\"]", a.name),
                    ],
                    ",",
                );
                format!("{read}\n")
            })
            .collect::<String>();
        let _ = write!(
            out,
            "\n    @classmethod\n    def from_named(cls, args: dict[str, object]) -> {class}:\n{named_fields}\n        return cls(\n{reads}        )\n",
        );
    }

    // Intent payloads: positional args become named typed fields, fixed at
    // generation time, so no runtime `schema --intent` call is needed.
    // `from_args` takes the already-decoded values an OutboxRow carries.
    for intent in &program.intents {
        let class = format!("{}Payload", camel(intent.name.as_str()));
        let order = intent
            .args
            .iter()
            .map(|a| format!("\"{}\"", a.name))
            .collect::<Vec<_>>();
        let order = indented(
            4,
            ARG_ORDER_HEAD,
            &tuple_literal(&order, PYTHON_WIDTH - 4 - ARG_ORDER_HEAD.len()),
        );
        let _ = write!(
            out,
            "\n\n@dataclass(frozen=True)\nclass {class}:\n    \"\"\"Payload of an emitted `{}` intent.\"\"\"\n\n    INTENT: ClassVar[str] = \"{}\"\n{order}\n\n",
            intent.name, intent.name,
        );
        for arg in &intent.args {
            let (annotation, _, qualifier) = kind_map(&arg.kind);
            let _ = writeln!(out, "    {}: {annotation}", arg.name);
            if let Some(qualifier) = qualifier {
                let _ = writeln!(out, "    # {qualifier}");
            }
        }
        let checks = intent
            .args
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let field = format!("\"{}.{}\"", intent.name, a.name);
                let (reader, last) = match &a.kind {
                    PredicateArgKind::Quantity(unit) => ("quantity_amount", format!("\"{unit}\"")),
                    kind => ("decoded", kind_map(kind).0.to_string()),
                };
                let read = call(
                    12,
                    &format!("{}=values.{reader}", a.name),
                    &[field, format!("args[{i}]"), last],
                    ",",
                );
                format!("{read}\n")
            })
            .collect::<String>();
        let _ = write!(
            out,
            "\n    @classmethod\n    def from_args(cls, args: list[object]) -> {class}:\n        \"\"\"Build from the decoded positional values of an outbox\n        row's `arguments` (the adapter decodes; this names).\"\"\"\n        if len(args) != {arity}:\n            raise values.CodecError(\n                f\"{intent}: \"\n                f\"payload arity {{len(args)}} != contract arity {arity} \"\n                f\"(schema/payload skew)\"\n            )\n        return cls(\n{checks}        )\n",
            arity = intent.args.len(),
            intent = intent.name,
        );
    }

    // The deliverer looks payloads up by the intent name on the outbox
    // row. Requests and reads are used by class name, so need no table.
    let payload_entries = program
        .intents
        .iter()
        .map(|i| format!("    \"{}\": {}Payload,", i.name, camel(i.name.as_str())))
        .collect::<Vec<_>>()
        .join("\n");
    let _ = write!(
        out,
        "\n\nclass IntentPayloadModel(Protocol):\n    \"\"\"What every payload model offers: its intent's name, and a build from\n    an outbox row's decoded arguments.\"\"\"\n\n    INTENT: ClassVar[str]\n\n    @classmethod\n    def from_args(cls, args: list[object]) -> IntentPayloadModel: ...\n\n\nINTENT_PAYLOADS: dict[str, type[IntentPayloadModel]] = {{\n{payload_entries}\n}}\n"
    );
    // The header last, so each value-kind import appears only when a
    // field has that annotation; an unused import is a lint finding in
    // every embedder's CI. The annotations are the ones `kind_map` emits.
    let uses =
        |name: &str| out.contains(&format!(": {name}\n")) || out.contains(&format!("list[{name}]"));
    let time_import = match (uses("date"), uses("datetime")) {
        (true, true) => "from datetime import date, datetime\n",
        (true, false) => "from datetime import date\n",
        (false, true) => "from datetime import datetime\n",
        (false, false) => "",
    };
    let decimal_import = if uses("Decimal") {
        "from decimal import Decimal\n"
    } else {
        ""
    };
    let mut header = String::new();
    module_header(
        &mut header,
        "Typed request, read, and payload models",
        program,
    );
    header.push_str("from __future__ import annotations\n\nfrom dataclasses import dataclass\n");
    header.push_str(time_import);
    header.push_str(decimal_import);
    header.push_str("from typing import ClassVar, Protocol\n\nfrom . import values\n");
    let out = header + &out;
    Ok(out)
}

/// The oldest binary a client from this one works with, which is what it
/// names. From 0.1.0 a patch changes nothing the client reads, so every
/// patch of a minor release names its first, and generates the same bytes.
/// A 0.0 release, or a pre-release, promises nothing and names itself.
fn oldest_binary(version: &str) -> String {
    let mut parts = version.splitn(3, '.');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(major), Some(minor), Some(patch))
            if (major, minor) != ("0", "0") && !patch.contains(['-', '+']) =>
        {
            format!("{major}.{minor}.0")
        }
        _ => version.to_string(),
    }
}

fn render_init(program: &Program, made_by: &str) -> String {
    let hash = crate::commands::hash::canonical_hash(program);
    let version = oldest_binary(made_by);
    let (floor_major, floor_minor) = PYTHON_FLOOR;
    let mut out = String::new();
    module_header(&mut out, "A typed Morpholog client", program);
    let _ = write!(
        out,
        "import sys\n\n\
         if sys.version_info < ({floor_major}, {floor_minor}):\n    \
             raise RuntimeError(\n        \
                 f\"morpholog_client requires Python {floor_major}.{floor_minor}+ \"\n        \
                 f\"(running {{sys.version_info.major}}.{{sys.version_info.minor}}); \"\n        \
                 f\"the generated code holds a conservative floor on purpose\"\n    )\n\n\
         PROGRAM = \"{program_name}\"\n\
         MODEL_HASH = \"{hash}\"\n\
         MORPHOLOG_VERSION = \"{version}\"\n\
         PYTHON_FLOOR = ({floor_major}, {floor_minor})\n\n\
         from . import envelopes, models, values  # noqa: E402\n\
         from .values import digest, digest_set  # noqa: E402\n\
         from .adapter import (  # noqa: E402\n    \
             Morpholog,\n    \
             MorphologBatchIncomplete,\n    \
             MorphologError,\n    \
             MorphologNotCovered,\n    \
             MorphologWitnessFailed,\n    \
             Request,\n)\n\
         from .session import (  # noqa: E402\n    \
             MorphologOutcomeUnknown,\n    \
             MorphologRequestError,\n    \
             Session,\n)\n\n\
         def open_client(\n    \
             file: str,\n    \
             database_url: str,\n    \
             *,\n    \
             binary: str | None = None,\n    \
             timeout: float | None = None,\n\
         ) -> Morpholog:\n    \
             \"\"\"A one-shot client checked against this package's stamps once,\n    \
             immediately before its first call: a binary of a version\n    \
             it does not work with, or a file whose rules are not the ones\n    \
             it was generated from, is refused. It detects deployment skew at\n    \
             first use, and does not guard against a binary or file replaced\n    \
             under a client already checked. Construct ``Morpholog`` directly\n    \
             to run deliberately unchecked.\"\"\"\n    \
             return Morpholog(\n        \
                 file,\n        \
                 database_url,\n        \
                 binary=binary,\n        \
                 timeout=timeout,\n        \
                 expected_version=MORPHOLOG_VERSION,\n        \
                 expected_model_hash=MODEL_HASH,\n    \
             )\n\n\n\
         def open_session(\n    \
             file: str,\n    \
             database_url: str,\n    \
             *,\n    \
             binary: str | None = None,\n    \
             timeout: float | None = None,\n\
         ) -> Session:\n    \
             \"\"\"Open a session pinned to this package's stamps: a binary of\n    \
             a version it does not work with, or one serving other\n    \
             rules, is refused at the handshake, before a single proposal is\n    \
             written. Construct ``Session`` directly to open deliberately\n    \
             unpinned.\"\"\"\n    \
             return Session(\n        \
                 file,\n        \
                 database_url,\n        \
                 binary=binary,\n        \
                 timeout=timeout,\n        \
                 expected_model_hash=MODEL_HASH,\n        \
                 expected_version=MORPHOLOG_VERSION,\n    \
             )\n\n\n\
         def connect_service(\n    \
             socket_path: str,\n    \
             *,\n    \
             timeout: float | None = None,\n\
         ) -> Session:\n    \
             \"\"\"Connect to a ``morpholog serve`` socket pinned to this package's\n    \
             stamps: a service of a version it does not work with,\n    \
             or one running other rules, is refused at the handshake, before a\n    \
             single proposal is written. ``Session.connect`` connects\n    \
             deliberately unpinned.\"\"\"\n    \
             return Session.connect(\n        \
                 socket_path,\n        \
                 timeout=timeout,\n        \
                 expected_model_hash=MODEL_HASH,\n        \
                 expected_version=MORPHOLOG_VERSION,\n    \
             )\n\n\n\
         __all__ = [\n    \
             \"PROGRAM\",\n    \
             \"MODEL_HASH\",\n    \
             \"MORPHOLOG_VERSION\",\n    \
             \"PYTHON_FLOOR\",\n    \
             \"Morpholog\",\n    \
             \"MorphologBatchIncomplete\",\n    \
             \"MorphologError\",\n    \
             \"MorphologNotCovered\",\n    \
             \"MorphologWitnessFailed\",\n    \
             \"MorphologOutcomeUnknown\",\n    \
             \"MorphologRequestError\",\n    \
             \"Request\",\n    \
             \"Session\",\n    \
             \"open_client\",\n    \
             \"open_session\",\n    \
             \"connect_service\",\n    \
             \"digest\",\n    \
             \"digest_set\",\n    \
             \"envelopes\",\n    \
             \"models\",\n    \
             \"values\",\n]\n",
        program_name = program.name,
    );
    out
}

/// The width the emitted Python keeps to, so an embedder's own formatter
/// has nothing to change in the models.
const PYTHON_WIDTH: usize = 88;

/// `head(args)tail` at `indent`, on one line when it fits, else with each
/// argument on its own line. An argument may itself span lines.
fn call(indent: usize, head: &str, args: &[String], tail: &str) -> String {
    let pad = " ".repeat(indent);
    let one = format!("{pad}{head}({}){tail}", args.join(", "));
    if one.len() <= PYTHON_WIDTH && !one.contains('\n') {
        return one;
    }
    let inner = " ".repeat(indent + 4);
    let mut out = format!("{pad}{head}(\n");
    for arg in args {
        for line in arg.lines() {
            out.push_str(&inner);
            out.push_str(line);
            out.push('\n');
        }
        out.pop();
        out.push_str(",\n");
    }
    out.push_str(&format!("{pad}){tail}"));
    out
}

const ARG_ORDER_HEAD: &str = "_ARG_ORDER: ClassVar[tuple[str, ...]] = ";

/// A tuple literal at indent zero: one line when it fits in `budget`, else
/// one item per line. A single item keeps the comma that makes it a tuple.
fn tuple_literal(items: &[String], budget: usize) -> String {
    let comma = if items.len() == 1 { "," } else { "" };
    let one = format!("({}{comma})", items.join(", "));
    if one.len() <= budget {
        return one;
    }
    let lines: String = items.iter().map(|item| format!("    {item},\n")).collect();
    format!("(\n{lines})")
}

/// `head` followed by a possibly multi-line `value`, every line at `indent`.
fn indented(indent: usize, head: &str, value: &str) -> String {
    let pad = " ".repeat(indent);
    let mut lines = value.lines();
    let mut out = format!("{pad}{head}{}", lines.next().unwrap_or_default());
    for line in lines {
        out.push('\n');
        out.push_str(&pad);
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{kind_supported, oldest_binary, render_init};
    use morpholog_test_support::kinds::every_kind;

    #[test]
    fn patches_of_one_minor_release_name_the_same_oldest_binary() {
        for (made_by, named) in [
            ("0.1.0", "0.1.0"),
            ("0.1.12", "0.1.0"),
            ("1.4.2", "1.4.0"),
            ("0.0.27", "0.0.27"),
            ("0.1.0-rc.1", "0.1.0-rc.1"),
        ] {
            assert_eq!(oldest_binary(made_by), named);
        }
    }

    #[test]
    fn a_later_patch_leaves_the_generated_client_as_it_was() {
        let program = morpholog_surface::parse_program(include_str!(
            "../../tests/fixtures/every_generated_kind.morph"
        ))
        .expect("the fixture parses");
        let first = render_init(&program, "0.1.0");
        assert_eq!(first, render_init(&program, "0.1.7"));
        assert_ne!(first, render_init(&program, "0.2.0"));
    }

    /// The generated client carries a kind exactly when its every-kind
    /// fixture declares one, so the model tests generated from it reach
    /// every kind the client supports.
    #[test]
    fn the_every_kind_fixture_declares_each_kind_the_client_carries() {
        let fixture = morpholog_surface::parse_program(include_str!(
            "../../tests/fixtures/every_generated_kind.morph"
        ))
        .expect("the fixture parses");
        let declared: Vec<_> = fixture
            .predicates
            .iter()
            .flat_map(|p| p.args.iter().map(|a| a.kind.clone()))
            .collect();
        for kind in every_kind() {
            assert_eq!(
                kind_supported(&kind),
                declared.contains(&kind),
                "{kind}: the client carries it exactly when the fixture declares it"
            );
        }
    }
}
