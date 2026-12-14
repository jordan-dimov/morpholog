//! A claim's key, computed without the database.
//!
//! [`claim_key_v1`] is the claims table's own, `morpholog.claim_key_v1`:
//! two argument lists have one key exactly when the kernel says they are
//! equal. [`arguments_hash`] is the key the table had before migration 38,
//! over the arguments' text. The activation's baseline was written in its
//! order, so a verifier that never sees the table checks that order by it.
//!
//! The text under both is the kernel's rendering of a `jsonb`, shared with
//! the digest builtin.

use morpholog_core::EvalValue;
use morpholog_core::digest::{jsonb_text, value_key_v1};
use serde_json::Value as Json;
use sha2::{Digest as _, Sha256};

use crate::merkle::Hash;

/// `morpholog.claim_key_v1(arguments)` for these arguments.
pub fn claim_key_v1(args: &[EvalValue]) -> Result<Hash, String> {
    claim_digest(&value_key_v1(&EvalValue::Collection(args.to_vec()))?)
}

/// `morpholog.claim_digest(arguments)` for these arguments.
pub fn arguments_hash(args: &[EvalValue]) -> Result<Hash, String> {
    claim_digest(&serde_json::to_value(args).map_err(|e| e.to_string())?)
}

fn claim_digest(value: &Json) -> Result<Hash, String> {
    let mut text = String::new();
    jsonb_text(value, &mut text)?;
    Ok(Sha256::digest(text.as_bytes()).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: serde_json::Value) -> String {
        let mut out = String::new();
        jsonb_text(&value, &mut out).unwrap();
        out
    }

    #[test]
    fn renders_as_postgresql_prints_jsonb() {
        assert_eq!(
            text(serde_json::json!([{"value": "a", "type": "subject"}])),
            r#"[{"type": "subject", "value": "a"}]"#
        );
        assert_eq!(
            text(serde_json::json!({"type": "quantity", "value": {"unit": "USD", "amount": "1"}})),
            r#"{"type": "quantity", "value": {"unit": "USD", "amount": "1"}}"#
        );
        assert_eq!(
            text(serde_json::json!({"bb": true, "a": [], "c": {}})),
            r#"{"a": [], "c": {}, "bb": true}"#
        );
        assert_eq!(
            text(serde_json::json!("q\"\\\n\t\u{1}é")),
            "\"q\\\"\\\\\\n\\t\\u0001é\""
        );
        assert!(jsonb_text(&serde_json::json!(1), &mut String::new()).is_err());
    }
}
