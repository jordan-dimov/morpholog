//! JSON Schema (Draft 2020-12) for a transformation's arguments or an
//! intent's payload: which named fields it takes and the kind of each.
//!
//! This renders the kernel's inferred [`ParamKind`]s; it is not a second
//! source of truth. Other renderings (OpenAPI, a Python class) would be
//! built from the same analysis.
//!
//! Encoding choices:
//! - Subjects are plain strings with no `format`. A subject may be a minted
//!   UUIDv7 or a domain symbol such as a commodity code.
//! - Decimals are strings, not JSON numbers, to stay exact. The pattern
//!   rejects ambiguous forms such as `00.12` or a leading `+`.
//! - Dates are ISO-8601 civil dates, timestamps RFC 3339 instants,
//!   durations ISO-8601 exact-time spans. A quantity is a decimal string
//!   with its unit in `x-morpholog-unit`.
//! - `Polymorphic` and `Unconstrained` parameters have no `type`, and a
//!   description saying the kernel cannot narrow them.

use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::analysis::{AnalysisError, ParamKind, transformation_param_kinds};
use crate::ir::{IntentName, PredicateArgKind, TransformationName};
use crate::validate::ValidatedProgram;

/// Emit a JSON Schema (Draft 2020-12) for the named transformation's
/// argument object. Parameters appear in declaration order under
/// `properties`, all are `required`, and `additionalProperties` is
/// `false` so no extra fields get through.
///
/// # Errors
///
/// Whatever [`transformation_param_kinds`] returns, unchanged.
pub fn transformation_arg_schema(
    program: &ValidatedProgram<'_>,
    name: &TransformationName,
) -> Result<Value, AnalysisError> {
    let kinds = transformation_param_kinds(program, name)?;

    Ok(titled(
        name.as_str(),
        fields_schema(
            kinds
                .iter()
                .map(|(param, kind)| (param.as_str(), property_schema(kind))),
        ),
    ))
}

/// Emit a JSON Schema (Draft 2020-12) for the named intent's payload
/// object, so an outbox deliverer can decode a payload by name.
///
/// Intent arguments declare their kinds, so nothing is inferred. `None`
/// when no intent has that name.
pub fn intent_arg_schema(program: &ValidatedProgram<'_>, name: &IntentName) -> Option<Value> {
    let decl = program
        .as_program()
        .intents
        .iter()
        .find(|d| &d.name == name)?;

    Some(titled(
        name.as_str(),
        fields_schema(decl.args.iter().map(|arg| {
            (
                arg.name.as_str(),
                concrete_property(&arg.kind, SchemaContext::IntentPayload),
            )
        })),
    ))
}

/// A schema as a document of its own.
fn titled(title: &str, mut schema: Value) -> Value {
    if let Some(object) = schema.as_object_mut() {
        object.insert(
            "$schema".into(),
            "https://json-schema.org/draft/2020-12/schema".into(),
        );
        object.insert("title".into(), title.into());
    }
    schema
}

/// An object with exactly these fields, every one required. `required` is
/// a set in JSON Schema, so `x-morpholog-arg-order` carries their order,
/// which the positional codecs need.
fn fields_schema<'a>(fields: impl Iterator<Item = (&'a str, Value)>) -> Value {
    let fields: Vec<(&str, Value)> = fields.collect();
    let names: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": names,
        "x-morpholog-arg-order": names,
        "properties": fields
            .iter()
            .map(|(name, schema)| ((*name).to_string(), schema.clone()))
            .collect::<serde_json::Map<_, _>>(),
    })
}

/// Map one parameter's [`ParamKind`] to its JSON Schema property.
/// `Ambiguous` becomes an `anyOf` of bare shapes, with one description at
/// the property level naming the ambiguity rather than one per option.
fn property_schema(kind: &ParamKind) -> Value {
    match kind {
        ParamKind::Concrete(k) => concrete_property(k, SchemaContext::TransformationArg),
        // Seen only at `Any` positions.
        ParamKind::Polymorphic => json!({
            "description": "polymorphic; the model does not narrow this parameter's kind"
        }),
        ParamKind::Unconstrained => json!({
            "description": "unconstrained; parameter is never observed at a kind-bearing position (likely a modelling smell)"
        }),
        ParamKind::Ambiguous(kinds) => {
            let alternatives: Vec<Value> = kinds.iter().map(bare_kind_shape).collect();
            json!({
                "description": "ambiguous; parameter is observed at different concrete kinds across branch-local positions (typically `Or` branches the static checker does not refine across)",
                "anyOf": alternatives,
            })
        }
        // A collection whose element kind was inferred from its loop. With
        // no element evidence it stays `Concrete(Collection)`, an untyped
        // array.
        ParamKind::Collection(element) => json!({
            "type": "array",
            "description": "collection; send as a JSON array, one entry per item",
            "items": property_schema(element),
        }),
        ParamKind::Rows(fields) => json!({
            "type": "array",
            "description": "rows; send as a JSON array of objects, one per row, in the order they are to be read",
            "items": fields_schema(fields.iter().map(|field| {
                (
                    field.name.as_str(),
                    concrete_property(&field.kind, SchemaContext::TransformationArg),
                )
            })),
        }),
    }
}

/// Whether a property describes a transformation's input or an intent's
/// payload. Only the `Collection` description differs: advice on sending
/// one makes no sense for a payload the embedder only reads.
#[derive(Clone, Copy)]
enum SchemaContext {
    TransformationArg,
    IntentPayload,
}

/// A concrete kind's property: its bare shape plus its description.
fn concrete_property(kind: &PredicateArgKind, ctx: SchemaContext) -> Value {
    let mut value = bare_kind_shape(kind);
    if let Some(obj) = value.as_object_mut()
        && let Some(desc) = concrete_kind_description(kind, ctx)
    {
        obj.insert("description".into(), Value::String(desc));
    }
    value
}

/// The text a decimal crosses the wire as: an optional sign, no leading
/// zeros, no exponent, a fraction only after a dot. One source: the
/// schema states it, the binary's argument codec matches it, and the
/// generated client carries it.
pub const DECIMAL_PATTERN: &str = r"^-?(0|[1-9]\d*)(\.\d+)?$";

/// Read a decimal as the wire carries it: a text matching
/// [`DECIMAL_PATTERN`] that the kernel holds exactly, with the scale it
/// was written with. A text the kernel would round is refused, never
/// rounded, so a value is admitted as written or not at all.
///
/// # Errors
///
/// A message naming the text and the limit it is outside.
pub fn decimal_from_wire(text: &str) -> Result<Decimal, String> {
    if !matches_decimal_pattern(text) {
        return Err(format!(
            "`{text}` does not match the schema pattern {DECIMAL_PATTERN} (no leading `+`, no \
             leading zeros except \"0\", no trailing dot, no exponent, no empty string)"
        ));
    }
    Decimal::from_str_exact(text).map_err(|_| {
        format!(
            "`{text}` is not a decimal the kernel holds as written: at most 28 fractional \
             digits, with an unsigned, unscaled coefficient smaller than 2^96"
        )
    })
}

/// [`DECIMAL_PATTERN`] by hand: the grammar is too small for a regex
/// dependency, and the wire-text corpus holds it to the pattern.
fn matches_decimal_pattern(s: &str) -> bool {
    let body = s.strip_prefix('-').unwrap_or(s);
    let (int_part, frac_part) = match body.split_once('.') {
        Some((int, frac)) => (int, Some(frac)),
        None => (body, None),
    };
    let int_ok = int_part == "0"
        || int_part
            .chars()
            .next()
            .is_some_and(|c| ('1'..='9').contains(&c))
            && int_part.chars().all(|c| c.is_ascii_digit());
    let frac_ok = frac_part.is_none_or(|f| !f.is_empty() && f.chars().all(|c| c.is_ascii_digit()));
    int_ok && frac_ok
}

/// The serde reader for every decimal field a value carries, so a
/// decimal read from JSON on any route is [`decimal_from_wire`]'s.
pub(crate) fn deserialize_decimal<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Decimal, D::Error> {
    let text = String::deserialize(deserializer)?;
    decimal_from_wire(&text).map_err(serde::de::Error::custom)
}

/// The text a duration crosses the wire as: ISO 8601 exact time units in
/// capitals, hours then minutes then seconds, each optional but one
/// present and at most 19 digits (the largest in range, seconds, has 19),
/// a fraction on seconds only and at most nine digits of it, an optional
/// leading minus. One source, as for [`DECIMAL_PATTERN`].
pub const DURATION_PATTERN: &str = r"^-?PT(?=\d)(\d{1,19}H)?(\d{1,19}M)?(\d{1,19}(\.\d{1,9})?S)?$";

/// Read a duration as the wire carries it: a text matching
/// [`DURATION_PATTERN`], within the range the kernel holds. jiff reads
/// the number; the pattern comes first because jiff alone also takes
/// lowercase designators, fractional hours and its friendly form.
///
/// # Errors
///
/// A message naming the text and what it is not.
pub fn duration_from_wire(text: &str) -> Result<jiff::SignedDuration, String> {
    if !matches_duration_pattern(text) {
        return Err(format!(
            "`{text}` does not match the schema pattern {DURATION_PATTERN} (ISO 8601 exact \
             time units, such as PT6H or PT1H30M: no calendar units, no lowercase, no \
             fraction except on seconds)"
        ));
    }
    text.parse::<jiff::SignedDuration>()
        .map_err(|e| format!("`{text}` is not a duration the kernel holds: {e}"))
}

/// [`DURATION_PATTERN`] by hand, held to it by the wire-text corpus.
fn matches_duration_pattern(s: &str) -> bool {
    let Some(mut rest) = s.strip_prefix('-').unwrap_or(s).strip_prefix("PT") else {
        return false;
    };
    let digits = |t: &str| t.bytes().take_while(u8::is_ascii_digit).count();
    if digits(rest) == 0 {
        return false;
    }
    for unit in ['H', 'M'] {
        let n = digits(rest);
        if n > 0 && rest[n..].starts_with(unit) {
            if n > 19 {
                return false;
            }
            rest = &rest[n + 1..];
        }
    }
    if rest.is_empty() {
        return true;
    }
    let whole = digits(rest);
    if whole == 0 || whole > 19 {
        return false;
    }
    let mut tail = &rest[whole..];
    if let Some(fraction) = tail.strip_prefix('.') {
        let n = digits(fraction);
        if n == 0 || n > 9 {
            return false;
        }
        tail = &fraction[n..];
    }
    tail == "S"
}

/// The serde reader for a duration, so a duration read from JSON on any
/// route is [`duration_from_wire`]'s.
pub(crate) fn deserialize_duration<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<jiff::SignedDuration, D::Error> {
    let text = String::deserialize(deserializer)?;
    duration_from_wire(&text).map_err(serde::de::Error::custom)
}

/// The JSON Schema type/format/pattern for a concrete kind, with no
/// description.
fn bare_kind_shape(kind: &PredicateArgKind) -> Value {
    match kind {
        // No `format: "uuid"`: a subject can also be a domain symbol such
        // as a commodity code.
        PredicateArgKind::Subject => json!({"type": "string"}),
        PredicateArgKind::Decimal => json!({"type": "string", "pattern": DECIMAL_PATTERN}),
        PredicateArgKind::Date => json!({"type": "string", "format": "date"}),
        PredicateArgKind::Timestamp => json!({"type": "string", "format": "date-time"}),
        PredicateArgKind::Duration => {
            json!({"type": "string", "format": "duration", "pattern": DURATION_PATTERN})
        }
        PredicateArgKind::Bool => json!({"type": "boolean"}),
        PredicateArgKind::Collection => json!({"type": "array"}),
        // Same wire shape as `Decimal`; the declaration fixes the unit.
        // The unit is also in the description, because many form
        // generators ignore custom extensions.
        PredicateArgKind::Quantity(u) => json!({
            "type": "string",
            "pattern": DECIMAL_PATTERN,
            "x-morpholog-unit": u.as_str(),
        }),
        // Unreachable: the validator refuses this kind in any declaration.
        PredicateArgKind::CalendarSpan => json!(false),
        // No constraint; the property's description says it is
        // polymorphic.
        PredicateArgKind::Any => json!({}),
    }
}

/// The description for a concrete kind, or `None` where the type says
/// enough. Only `Collection` depends on `ctx`.
fn concrete_kind_description(kind: &PredicateArgKind, ctx: SchemaContext) -> Option<String> {
    let owned = match kind {
        PredicateArgKind::Quantity(u) => {
            return Some(format!(
                "exact decimal amount in {u}, carried as a string and held as \
                 written: at most 28 fractional digits, with an unsigned, \
                 unscaled coefficient smaller than 2^96; past that it is \
                 refused, never rounded. The unit is fixed by the declaration \
                 (`Decimal[{u}]`) and is not sent with the value."
            ));
        }
        PredicateArgKind::Subject
        | PredicateArgKind::Decimal
        | PredicateArgKind::Date
        | PredicateArgKind::Timestamp
        | PredicateArgKind::Duration
        | PredicateArgKind::Bool
        | PredicateArgKind::Collection
        | PredicateArgKind::CalendarSpan
        | PredicateArgKind::Any => match kind {
            PredicateArgKind::Subject => Some(
                "opaque Morpholog subject identifier or domain symbol. \
             `new Subject()` receives an opaque fresh subject from the \
             execution environment (the shipped runtime supplies UUIDv7; \
             the kernel imposes no representation); externally supplied \
             Subjects (commodity codes, period names, direction enums, \
             etc.) are opaque strings. The schema describes the shape, not \
             a format constraint.",
            ),
            PredicateArgKind::Decimal => Some(
                "exact decimal, carried as a string and held as written: at most 28 \
             fractional digits, with an unsigned, unscaled coefficient smaller than \
             2^96 (`100.50` and `0.0000000000000000000000000001` are held; \
             `0.00000000000000000000000000001` is refused, never rounded)",
            ),
            PredicateArgKind::Date => Some("ISO-8601 civil date (YYYY-MM-DD)"),
            PredicateArgKind::Timestamp => Some(
                "RFC 3339 UTC instant (e.g. 2026-10-24T14:00:00Z). Zone-less \
             by design: local-time interpretation is admitted as claims, \
             never assumed by the runtime.",
            ),
            PredicateArgKind::Duration => Some(
                "ISO-8601 duration in exact time units (e.g. PT6H); calendar \
             units (months, years) are not accepted",
            ),
            PredicateArgKind::Collection => Some(match ctx {
                SchemaContext::TransformationArg => {
                    "collection; item kind not tracked at the kernel level in v0. \
                 A Collection parameter cannot be sent via `--args-named` (the \
                 named codec cannot decode bare arrays without per-item kind \
                 information); use `--args` with the tagged EvalValue codec."
                }
                SchemaContext::IntentPayload => {
                    "collection; a positional array of values, item kind not \
                 tracked at the kernel level in v0."
                }
            }),
            PredicateArgKind::Bool
            | PredicateArgKind::Any
            | PredicateArgKind::CalendarSpan
            | PredicateArgKind::Quantity(_) => None,
        },
    };
    owned.map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Advice on sending a collection via `--args` appears for a
    /// transformation argument, never for a read-only intent payload.
    #[test]
    fn collection_description_splits_by_context() {
        let input = concrete_property(
            &PredicateArgKind::Collection,
            SchemaContext::TransformationArg,
        );
        let input_desc = input["description"].as_str().expect("description string");
        assert!(
            input_desc.contains("--args"),
            "transformation-arg Collection points at the --args codec; got: {input_desc}",
        );

        let payload =
            concrete_property(&PredicateArgKind::Collection, SchemaContext::IntentPayload);
        let payload_desc = payload["description"].as_str().expect("description string");
        assert!(
            !payload_desc.contains("--args"),
            "intent-payload Collection is read-only output; must not mention a send codec; got: {payload_desc}",
        );

        // The bare type shape is the same in both contexts.
        assert_eq!(input["type"], "array");
        assert_eq!(payload["type"], "array");
    }

    /// A collection with an inferred element kind emits typed `items`;
    /// the generated client's `list[str]` field relies on it.
    #[test]
    fn an_inferred_collection_emits_typed_items() {
        let kind = ParamKind::Collection(Box::new(ParamKind::Concrete(PredicateArgKind::Subject)));
        let schema = property_schema(&kind);
        assert_eq!(schema["type"], "array");
        assert_eq!(schema["items"]["type"], "string");
    }
}
