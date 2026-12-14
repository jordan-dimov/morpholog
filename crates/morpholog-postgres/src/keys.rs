//! The keys-as-claims layer: which signing keys the ledger had authorised
//! at a point in its own history.
//!
//! A signing key is authorised by an admitted `AuditSigningKey(key_id,
//! purpose, public_key)` claim. It is an ordinary claim: the operator's own
//! transformations admit and retract it, under the operator's own rules.
//! The verifier recognises only this exact shape (three `Subject`
//! arguments, in that order), so a differently-shaped declaration authorises
//! nothing. `checkpoint --signing-key` refuses a key this fold does not find
//! authorised, so a misshapen declaration fails loudly at signing time.
//!
//! Authorisation is judged **as of the checkpoint's prefix**: a key valid
//! when a checkpoint was signed stays valid for that checkpoint after it is
//! revoked. Revocation stops future signing; it does not rewrite past
//! evidence.
//!
//! Pure: a fold over audit rows, no I/O. The live verifier and the offline
//! pack verifier share it, so they cannot drift.

use std::collections::HashSet;

use morpholog_core::{ClaimInstance, EvalValue};

use crate::audit::AuditRow;
use crate::replay::Change;

/// The predicate naming an authorised signing key. The operator declares
/// it and admits/retracts it; the verifier recognises it by name and exact
/// `(key_id, purpose, public_key): Subject` shape.
pub(crate) const AUDIT_SIGNING_KEY_PREDICATE: &str = "AuditSigningKey";

/// The exact authorisation a checkpoint signature must match:
/// `(key_id, purpose, public_key)`.
pub(crate) type KeyTriple = (String, String, String);

/// Read an `AuditSigningKey(key_id, purpose, public_key)` claim as its
/// triple, or `None` for any other claim or a wrong-shaped one.
fn key_triple(claim: &ClaimInstance) -> Option<KeyTriple> {
    if claim.predicate.as_str() != AUDIT_SIGNING_KEY_PREDICATE {
        return None;
    }
    match claim.args.as_slice() {
        [
            EvalValue::Subject(key_id),
            EvalValue::Subject(purpose),
            EvalValue::Subject(public_key),
        ] => Some((
            key_id.as_str().to_string(),
            purpose.as_str().to_string(),
            public_key.as_str().to_string(),
        )),
        _ => None,
    }
}

/// The authorised key triples in force as of the first `tree_size` audit
/// rows, given the rows in log order ([`crate::audit::AuditPosition`]).
/// Each row's retractions are applied before its assertions, matching the
/// kernel's candidate-build order.
pub(crate) fn authorized_keys_as_of(rows: &[AuditRow], tree_size: i64) -> HashSet<KeyTriple> {
    let mut keys = HashSet::new();
    let n = (tree_size.max(0) as usize).min(rows.len());
    for row in &rows[..n] {
        apply_key_claims(&mut keys, row);
    }
    keys
}

/// Advance the authorised set past one row.
pub(crate) fn apply_key_claims(keys: &mut HashSet<KeyTriple>, row: &AuditRow) {
    for change in row.effect().changes() {
        match change {
            Change::Reset => keys.clear(),
            Change::Retract(claim) => {
                if let Some(triple) = key_triple(&claim) {
                    keys.remove(&triple);
                }
            }
            Change::Admit(claim, _) | Change::Baseline(claim, _) => {
                if let Some(triple) = key_triple(&claim) {
                    keys.insert(triple);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use morpholog_core::{PredicateName, Subject};

    fn key_claim(key_id: &str, purpose: &str, public_key: &str) -> ClaimInstance {
        ClaimInstance {
            predicate: PredicateName::from(AUDIT_SIGNING_KEY_PREDICATE),
            args: vec![
                EvalValue::Subject(Subject::from(key_id)),
                EvalValue::Subject(Subject::from(purpose)),
                EvalValue::Subject(Subject::from(public_key)),
            ],
        }
    }

    fn other_claim() -> ClaimInstance {
        ClaimInstance {
            predicate: PredicateName::from("Revenue"),
            args: vec![EvalValue::Subject(Subject::from("asset"))],
        }
    }

    fn row(asserted: Vec<ClaimInstance>, retracted: Vec<ClaimInstance>) -> AuditRow {
        AuditRow {
            transition_id: uuid::Uuid::nil(),
            transformation_name: "t".into(),
            arguments: vec![],
            actor: Subject::from("officer"),
            invariant_epoch: 1,
            invariants_checked: vec![],
            asserted_claims: asserted,
            retracted_claims: retracted,
            emitted_intents: vec![],
            committed_at: jiff::Timestamp::now(),
            attestation: None,
            parameters: None,
            model_hash: None,
            semantics_version: None,
            drawn_subjects: None,
            audit_order: None,
            act_ordinal: None,
            ordered_at: None,
            operations: None,
        }
    }

    fn triple(key_id: &str, purpose: &str, public_key: &str) -> KeyTriple {
        (key_id.into(), purpose.into(), public_key.into())
    }

    #[test]
    fn an_authorized_key_is_in_force_from_its_admission() {
        let rows = vec![
            row(vec![other_claim()], vec![]),
            row(vec![key_claim("k1", "audit_checkpoint_v1", "pub1")], vec![]),
        ];
        // As of row 1 (before the admission) the key is not yet authorised.
        assert!(authorized_keys_as_of(&rows, 1).is_empty());
        // As of row 2 it is.
        let at_2 = authorized_keys_as_of(&rows, 2);
        assert!(at_2.contains(&triple("k1", "audit_checkpoint_v1", "pub1")));
    }

    #[test]
    fn revocation_is_not_retroactive() {
        let rows = vec![
            row(vec![key_claim("k1", "audit_checkpoint_v1", "pub1")], vec![]),
            row(vec![other_claim()], vec![]),
            row(vec![], vec![key_claim("k1", "audit_checkpoint_v1", "pub1")]),
        ];
        // As of the prefix where it was still admitted (size 2), it is authorised.
        assert!(authorized_keys_as_of(&rows, 2).contains(&triple(
            "k1",
            "audit_checkpoint_v1",
            "pub1"
        )));
        // As of the full log (after the retraction), it is gone.
        assert!(authorized_keys_as_of(&rows, 3).is_empty());
    }

    #[test]
    fn the_exact_triple_matters() {
        let rows = vec![row(
            vec![key_claim("k1", "audit_checkpoint_v1", "pub1")],
            vec![],
        )];
        let keys = authorized_keys_as_of(&rows, 1);
        assert!(!keys.contains(&triple("k1", "audit_checkpoint_v1", "pub2")));
        assert!(!keys.contains(&triple("k1", "other_purpose", "pub1")));
        assert!(!keys.contains(&triple("k2", "audit_checkpoint_v1", "pub1")));
    }

    #[test]
    fn tree_size_beyond_the_rows_is_clamped() {
        let rows = vec![row(vec![key_claim("k1", "p", "pub1")], vec![])];
        assert_eq!(authorized_keys_as_of(&rows, 99).len(), 1);
        assert!(authorized_keys_as_of(&rows, 0).is_empty());
    }
}
