//! The activation: the first ordered audit rows. The baseline, every
//! claim the table held at cutover with the transition that admitted
//! it, is written as chunk rows, and the activation record comes last,
//! fixing the legacy prefix by its size and Merkle root and the chunks
//! by their number and a digest over their leaf hashes. Every later row
//! replays from a state the log itself commits to.
//!
//! The rows are control records, not transitions of any programme. The
//! migration that introduces the order writes them, in that transaction,
//! so they are all of order 1: chunks at ordinals 0 to k-1, the record at
//! k. A database `init` creates is ordered from its first row, has no
//! legacy prefix, and so has none of them.

use morpholog_core::{EvalValue, Subject};
use sha2::{Digest as _, Sha256};

use crate::merkle::{Digest, Hash};

/// The reserved names: a `.morph` identifier cannot contain a dot.
pub(crate) const ACTIVATE: &str = "morpholog.activate";
pub(crate) const BASELINE: &str = "morpholog.baseline";

/// The canonical hash of the programme the records name as their model,
/// `program morpholog_activation`, which declares nothing: no rule
/// decided anything. As `morpholog hash` prints it.
pub(crate) const ACTIVATION_MODEL_HASH: &str =
    "sha256:c3f04c0b2a8e587d1c5e9980d988619c74d64ba85ab7e9007fe19eda6064cbd4";

pub(crate) const PARAMETERS: [&str; 4] = [
    "legacy_tree_size",
    "legacy_root",
    "baseline_chunks",
    "baseline_digest",
];

/// The digest the record names for its baseline: over the chunk rows'
/// leaf hashes in ordinal order.
pub(crate) fn baseline_digest(chunks: &[Hash]) -> Digest {
    let mut hasher = Sha256::new();
    for leaf in chunks {
        hasher.update(leaf);
    }
    Digest::from_bytes(hasher.finalize().into())
}

/// The record's arguments over a legacy prefix of `len` rows with this
/// root, and `chunks` baseline chunks with this digest.
pub(crate) fn arguments_over(len: u64, root: Hash, chunks: u64, digest: &Digest) -> Vec<EvalValue> {
    vec![
        EvalValue::Decimal(len.into()),
        EvalValue::Subject(Subject::from(Digest::from_bytes(root).to_string())),
        EvalValue::Decimal(chunks.into()),
        EvalValue::Subject(Subject::from(digest.to_string())),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_hash_is_the_empty_programmes() {
        let empty = morpholog_core::ir_builder::program("morpholog_activation").build();
        assert_eq!(
            morpholog_core::format::canonical_hash(&empty),
            ACTIVATION_MODEL_HASH
        );
    }

    #[test]
    fn the_digest_over_no_chunks_is_of_nothing() {
        assert_eq!(
            baseline_digest(&[]).to_string(),
            format!(
                "sha256:{}",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
            )
        );
    }
}
