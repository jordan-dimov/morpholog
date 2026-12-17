//! The bytes `digest(a, b, ...)` hashes: the stored value key of each
//! argument, in an array, printed as PostgreSQL prints JSONB. The key is
//! `morpholog.value_key_v1` from the schema, ported here so the kernel
//! needs no database, and the text form is the one `jsonb::text` gives,
//! so a compiled rendering could reuse the schema's own functions. The
//! bytes are the contract: a reveal is held to a commitment made outside
//! the kernel, so a change to one byte here would make every outstanding
//! commitment unrevealable. A new encoding is a new builtin name.

use crate::state::EvalValue;
use rust_decimal::Decimal;
use serde_json::Value as Json;
use sha2::{Digest as _, Sha256};

/// `morpholog.value_key_v1` over a stored value: the kind tag, then the
/// value with a decimal's scale trimmed, so `30.0` and `30` share a key.
/// The error is a value with no stored form, which no claim can carry.
pub fn value_key_v1(value: &EvalValue) -> Result<Json, String> {
    Ok(match value {
        EvalValue::Decimal(d) => Json::Array(vec![Json::from("decimal"), decimal_key(*d)]),
        EvalValue::Quantity { amount, unit } => Json::Array(vec![
            Json::from("quantity"),
            Json::from(unit.as_str()),
            decimal_key(*amount),
        ]),
        EvalValue::Collection(items) => Json::Array(vec![
            Json::from("collection"),
            Json::Array(
                items
                    .iter()
                    .map(value_key_v1)
                    .collect::<Result<Vec<_>, _>>()?,
            ),
        ]),
        EvalValue::Fraction(n) => {
            return Err(format!(
                "{} is not a decimal, so it has no stored form: round it first",
                n.value()
            ));
        }
        other @ (EvalValue::Subject(_)
        | EvalValue::Bool(_)
        | EvalValue::Date(_)
        | EvalValue::Timestamp(_)
        | EvalValue::Duration(_)
        | EvalValue::CalendarSpan(_)) => {
            let tagged = serde_json::to_value(other).map_err(|e| e.to_string())?;
            Json::Array(vec![tagged["type"].clone(), tagged["value"].clone()])
        }
    })
}

/// `trim_scale(numeric)::text`: no trailing zeros, no exponent, and a
/// zero is `0` whatever its sign or scale.
fn decimal_key(d: Decimal) -> Json {
    Json::from(d.normalize().to_string())
}

/// The preimage of `digest` over these arguments: at least one, as the
/// builtin takes, so no caller commits to nothing, and no calendar span.
pub fn preimage(args: &[EvalValue]) -> Result<String, String> {
    if args.is_empty() {
        return Err("digest takes at least one value".to_string());
    }
    if args.iter().any(has_calendar_span) {
        return Err("digest takes no calendar span, which has no stored form".to_string());
    }
    let keys = Json::Array(
        args.iter()
            .map(value_key_v1)
            .collect::<Result<Vec<_>, _>>()?,
    );
    let mut out = String::new();
    jsonb_text(&keys, &mut out)?;
    Ok(out)
}

/// `sha256:<hex>` over the preimage.
pub fn digest(args: &[EvalValue]) -> Result<String, String> {
    Ok(sha256_text(preimage(args)?.as_bytes()))
}

/// Whether a calendar span sits in this value at any depth. A stored
/// value never carries one, so no record could reproduce a commitment
/// to it.
pub(crate) fn has_calendar_span(value: &EvalValue) -> bool {
    match value {
        EvalValue::CalendarSpan(_) => true,
        EvalValue::Collection(items) => items.iter().any(has_calendar_span),
        EvalValue::Decimal(_)
        | EvalValue::Subject(_)
        | EvalValue::Bool(_)
        | EvalValue::Date(_)
        | EvalValue::Timestamp(_)
        | EvalValue::Duration(_)
        | EvalValue::Quantity { .. }
        | EvalValue::Fraction(_) => false,
    }
}

/// The preimage of `digest_set` over these members: `["set", [...]]`,
/// each member's value key once, ordered by the UTF-8 bytes of its text.
/// The tag keeps a set apart from any list committed in order. A
/// calendar span is refused at any depth, as the builtin refuses it.
pub fn set_preimage(members: &[EvalValue]) -> Result<String, String> {
    if members.iter().any(has_calendar_span) {
        return Err("digest_set takes no calendar span, which has no stored form".to_string());
    }
    let mut keys = Vec::with_capacity(members.len());
    for member in members {
        let mut text = String::new();
        jsonb_text(&value_key_v1(member)?, &mut text)?;
        keys.push(text);
    }
    keys.sort_unstable();
    keys.dedup();
    Ok(format!("[\"set\", [{}]]", keys.join(", ")))
}

/// `sha256:<hex>` over the set preimage.
pub fn digest_set(members: &[EvalValue]) -> Result<String, String> {
    Ok(sha256_text(set_preimage(members)?.as_bytes()))
}

/// `sha256:<hex>` over some bytes, as every digest the kernel prints is
/// written.
pub(crate) fn sha256_text(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for byte in Sha256::digest(bytes) {
        // Writing into a String cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// JSON as PostgreSQL prints a `jsonb`: object keys sorted by length then
/// bytes, `", "` and `": "` separators, strings escaped as PostgreSQL
/// escapes them. Tagged values hold no JSON numbers, so a number is
/// refused rather than rendered.
pub fn jsonb_text(value: &Json, out: &mut String) -> Result<(), String> {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Json::Number(n) => {
            return Err(format!("a JSON number, {n}, has no fixed text"));
        }
        Json::String(s) => escape(s, out),
        Json::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                jsonb_text(item, out)?;
            }
            out.push(']');
        }
        Json::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| {
                a.len()
                    .cmp(&b.len())
                    .then_with(|| a.as_bytes().cmp(b.as_bytes()))
            });
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                escape(key, out);
                out.push_str(": ");
                jsonb_text(&map[key], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// PostgreSQL's `escape_json`: the short escapes, `\u00xx` for the other
/// control characters, everything else as it is.
fn escape(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}
