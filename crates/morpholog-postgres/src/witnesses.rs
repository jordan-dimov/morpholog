//! The witness axis of a verification: what each stored external witness
//! proves about its checkpoint, judged offline against the verifier's
//! chosen anchors. Separate from the tree verdict: a witness says "this
//! head existed no later than T" whether or not the log still matches it.
//! Only an `invalid` witness fails the command.

use crate::role_rebindings::RoleRebindings;
use jiff::Timestamp;
use morpholog_witness::{Anchors, Attested, WitnessStatus, verify_rfc3161};
use serde::Serialize;

use crate::checkpoints::TreeVerification;
use crate::checkpoints::{Checkpoint, WitnessScheme};
use crate::pack::{SelectiveVerification, WindowVerification};
use crate::signing::{TreeHead, tree_head_witness_bytes};

pub use morpholog_witness::Anchors as WitnessAnchors;

/// One stored witness, judged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WitnessVerdict {
    pub scheme: WitnessScheme,
    pub submitted_to: String,
    pub status: WitnessStanding,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(with = "crate::wire_time::option")]
    pub attested_at: Option<Timestamp>,
    /// The latest time the token supports: `attested_at` plus the accuracy
    /// it states. Absent where it states none.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(with = "crate::wire_time::option")]
    pub no_later_than: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// What the verifier could establish, with the trust material it had.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WitnessStanding {
    Verified,
    Untrusted,
    Unverified,
    Unsupported,
    Invalid,
}

/// A checkpoint's witnesses, judged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckpointWitnesses {
    pub tree_size: i64,
    pub witnesses: Vec<WitnessVerdict>,
}

/// The whole axis: every witnessed checkpoint in the order given, and the
/// earliest time any VERIFIED witness states.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WitnessesReport {
    pub checkpoints: Vec<CheckpointWitnesses>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(with = "crate::wire_time::option")]
    pub earliest_attested_at: Option<Timestamp>,
}

/// A witness report holding one witness of `standing`, for tests of the
/// reports that carry one.
#[cfg(test)]
pub(crate) fn witnesses_judged(standing: WitnessStanding) -> WitnessesReport {
    WitnessesReport {
        checkpoints: vec![CheckpointWitnesses {
            tree_size: 1,
            witnesses: vec![WitnessVerdict {
                scheme: crate::checkpoints::WitnessScheme::Rfc3161,
                submitted_to: "https://tsa.example".to_string(),
                status: standing,
                attested_at: None,
                no_later_than: None,
                detail: None,
            }],
        }],
        earliest_attested_at: None,
    }
}

impl WitnessesReport {
    /// Whether no witness was judged and found wrong. Only `invalid`
    /// fails: `verified`, `untrusted`, `unverified` and `unsupported` say
    /// what could and could not be established.
    pub fn passes(&self) -> bool {
        !self
            .checkpoints
            .iter()
            .flat_map(|c| &c.witnesses)
            .any(|w| w.status == WitnessStanding::Invalid)
    }
}

/// Judge every witness on the given checkpoints. `None` when no checkpoint
/// has one, so the report omits the axis.
pub fn witnesses_report(
    checkpoints: &[Checkpoint],
    anchors: Option<&Anchors>,
) -> Option<WitnessesReport> {
    let judged: Vec<CheckpointWitnesses> = checkpoints
        .iter()
        .filter(|c| !c.witnesses.is_empty())
        .map(|c| {
            let head = TreeHead {
                tree_size: c.tree_size,
                root_hash: &c.root_hash,
                prev_checkpoint_hash: c.prev_checkpoint_hash.as_ref(),
                checkpoint_hash: &c.checkpoint_hash,
            };
            let payload = tree_head_witness_bytes(&head);
            CheckpointWitnesses {
                tree_size: c.tree_size,
                witnesses: c
                    .witnesses
                    .iter()
                    .map(|w| judge(w, &payload, anchors))
                    .collect(),
            }
        })
        .collect();
    if judged.is_empty() {
        return None;
    }
    let earliest_attested_at = judged
        .iter()
        .flat_map(|c| &c.witnesses)
        .filter(|w| w.status == WitnessStanding::Verified)
        .filter_map(|w| w.attested_at)
        .min();
    Some(WitnessesReport {
        checkpoints: judged,
        earliest_attested_at,
    })
}

fn judge(
    witness: &crate::checkpoints::Witness,
    payload: &[u8],
    anchors: Option<&Anchors>,
) -> WitnessVerdict {
    use base64::Engine as _;
    let verdict = |status, attested: Option<Attested>, detail| WitnessVerdict {
        scheme: witness.scheme,
        submitted_to: witness.submitted_to.clone(),
        status,
        attested_at: attested.map(|a| a.at),
        no_later_than: attested.and_then(|a| a.no_later_than),
        detail,
    };
    let proof = match base64::engine::general_purpose::STANDARD.decode(&witness.proof) {
        Ok(bytes) => bytes,
        Err(e) => {
            return verdict(
                WitnessStanding::Invalid,
                None,
                Some(format!("the stored proof is not base64: {e}")),
            );
        }
    };
    match witness.scheme {
        WitnessScheme::Rfc3161 => match verify_rfc3161(&proof, payload, anchors) {
            WitnessStatus::Verified { attested } => {
                verdict(WitnessStanding::Verified, Some(attested), None)
            }
            WitnessStatus::Untrusted {
                attested,
                signer,
                reason,
            } => verdict(
                WitnessStanding::Untrusted,
                Some(attested),
                Some(format!("signer `{signer}`: {reason}")),
            ),
            WitnessStatus::Unverified { attested } => verdict(
                WitnessStanding::Unverified,
                Some(attested),
                Some("no trust anchors were supplied".to_string()),
            ),
            WitnessStatus::Unsupported { detail } => {
                verdict(WitnessStanding::Unsupported, None, Some(detail))
            }
            WitnessStatus::Invalid { detail } => {
                verdict(WitnessStanding::Invalid, None, Some(detail))
            }
        },
    }
}

/// `audit verify-pack`'s report: the pack's own verdict, the role
/// rebindings among its rows, and, only on request, what its checkpoints'
/// witnesses prove. Serialised with [`Self::passes`] first.
#[derive(Debug, Clone)]
pub struct PackVerificationReport {
    pub verdict: PackVerdict,
    pub witnesses: Option<WitnessesReport>,
    /// Login-role names seen under a new OID among the pack's rows.
    /// Reported only when the verdict is intact, and never a failure.
    pub role_rebindings: RoleRebindings,
}

impl PackVerificationReport {
    /// Whether this verification passed under the checks it was asked
    /// for: an intact verdict, and no witness judged invalid. Witnesses not
    /// asked for were not judged and cannot fail it. The exit code and the
    /// serialised `passes` are both this.
    pub fn passes(&self) -> bool {
        self.verdict.is_intact() && self.witnesses.as_ref().is_none_or(WitnessesReport::passes)
    }
}

impl Serialize for PackVerificationReport {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            passes: bool,
            verdict: &'a PackVerdict,
            #[serde(skip_serializing_if = "Option::is_none")]
            witnesses: Option<&'a WitnessesReport>,
            role_rebindings: &'a RoleRebindings,
        }
        Wire {
            passes: self.passes(),
            verdict: &self.verdict,
            witnesses: self.witnesses.as_ref(),
            role_rebindings: &self.role_rebindings,
        }
        .serialize(serializer)
    }
}

/// One of the three pack verdicts, serialised as itself.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum PackVerdict {
    Prefix(TreeVerification),
    Window(WindowVerification),
    Selective(SelectiveVerification),
}

impl PackVerdict {
    pub fn is_intact(&self) -> bool {
        matches!(
            self,
            Self::Prefix(TreeVerification::Intact { .. })
                | Self::Window(WindowVerification::Intact { .. })
                | Self::Selective(SelectiveVerification::Intact { .. })
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Passing is an intact verdict and no witness judged invalid;
    /// witnesses not asked for were not judged and cannot fail it.
    #[test]
    fn a_pack_report_passes_when_intact_and_no_witness_is_invalid() {
        let report = |verdict: TreeVerification, witnesses: Option<WitnessStanding>| {
            PackVerificationReport {
                verdict: PackVerdict::Prefix(verdict),
                witnesses: witnesses.map(witnesses_judged),
                role_rebindings: RoleRebindings::NotEvaluated,
            }
        };
        let intact = || TreeVerification::Intact {
            checkpoints: 1,
            tree_size: 1,
            anchor: None,
        };
        assert!(report(intact(), None).passes());
        for standing in [
            WitnessStanding::Verified,
            WitnessStanding::Untrusted,
            WitnessStanding::Unverified,
            WitnessStanding::Unsupported,
        ] {
            assert!(report(intact(), Some(standing)).passes(), "{standing:?}");
        }
        assert!(!report(intact(), Some(WitnessStanding::Invalid)).passes());
        let broken = TreeVerification::ChainBroken {
            detail: "a prev link is broken".to_string(),
        };
        assert!(!report(broken, Some(WitnessStanding::Verified)).passes());
        // The serialised answer is the same predicate, first.
        let wire = serde_json::to_value(report(intact(), Some(WitnessStanding::Invalid))).unwrap();
        assert_eq!(wire["passes"], false);
        assert_eq!(
            serde_json::to_string(&report(intact(), None)).unwrap()[..15].to_string(),
            r#"{"passes":true,"#
        );
    }
    use crate::checkpoints::Witness;
    use base64::Engine as _;

    const FIXTURES: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../morpholog-witness/tests/fixtures/rfc3161/"
    );

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{FIXTURES}{name}")).unwrap()
    }

    /// The head the recorded DigiCert token was obtained over: the same
    /// sample head the frozen witness payload test pins.
    fn witnessed_head() -> Checkpoint {
        Checkpoint {
            tree_size: 42,
            root_hash: format!("sha256:{}", "1".repeat(64)).parse().unwrap(),
            prev_checkpoint_hash: None,
            checkpoint_hash: format!("sha256:{}", "2".repeat(64)).parse().unwrap(),
            signatures: Vec::new(),
            witnesses: vec![Witness {
                scheme: WitnessScheme::Rfc3161,
                proof: base64::engine::general_purpose::STANDARD
                    .encode(fixture("genesis_digicert.tsr")),
                submitted_to: "http://timestamp.digicert.com".into(),
            }],
        }
    }

    fn anchors(name: &str) -> Anchors {
        Anchors::from_pem(&fixture(name)).unwrap()
    }

    #[test]
    fn a_recorded_token_is_judged_by_what_the_verifier_trusts() {
        let chain = vec![witnessed_head()];

        let report = witnesses_report(&chain, Some(&anchors("digicert_chain.pem"))).unwrap();
        let [cp] = report.checkpoints.as_slice() else {
            panic!("one witnessed checkpoint")
        };
        assert_eq!(cp.tree_size, 42);
        assert_eq!(cp.witnesses[0].status, WitnessStanding::Verified);
        assert!(cp.witnesses[0].attested_at.is_some());
        assert_eq!(report.earliest_attested_at, cp.witnesses[0].attested_at);
        assert!(report.passes());

        let report = witnesses_report(&chain, Some(&anchors("unrelated.pem"))).unwrap();
        assert_eq!(
            report.checkpoints[0].witnesses[0].status,
            WitnessStanding::Untrusted
        );
        assert!(report.checkpoints[0].witnesses[0].attested_at.is_some());
        assert_eq!(
            report.earliest_attested_at, None,
            "only a VERIFIED time counts"
        );

        let report = witnesses_report(&chain, None).unwrap();
        assert_eq!(
            report.checkpoints[0].witnesses[0].status,
            WitnessStanding::Unverified
        );
        assert_eq!(report.earliest_attested_at, None);
    }

    /// A deadline is compared with the latest time a token supports, so the
    /// verdict carries it, trusted or not, where the token states one.
    #[test]
    fn a_verdict_gives_the_latest_time_its_token_supports() {
        let judged = |token: &str, trust: Option<&str>| {
            let mut head = witnessed_head();
            head.witnesses[0].proof =
                base64::engine::general_purpose::STANDARD.encode(fixture(token));
            let report = witnesses_report(&[head], trust.map(anchors).as_ref()).unwrap();
            let verdict = &report.checkpoints[0].witnesses[0];
            let wire = serde_json::to_value(verdict).unwrap();
            (
                wire["attested_at"].clone(),
                wire.get("no_later_than").cloned(),
            )
        };
        for trust in [None, Some("freetsa_ca.pem"), Some("unrelated.pem")] {
            assert_eq!(
                judged("millis_freetsa.tsr", trust),
                (
                    "2026-12-23T00:04:22.466Z".into(),
                    Some("2026-12-23T00:04:22.966Z".into())
                ),
                "{trust:?}"
            );
        }
        assert_eq!(
            judged("genesis_digicert.tsr", Some("digicert_chain.pem")),
            ("2026-09-16T10:20:05Z".into(), None)
        );
    }

    #[test]
    fn a_token_moved_to_another_head_is_invalid_and_the_only_failing_standing() {
        // Attacker capability: rewrites the checkpoint a genuine token is
        // attached to, hoping the timestamp vouches for the new head.
        let mut moved = witnessed_head();
        moved.tree_size = 43;
        let report = witnesses_report(&[moved], Some(&anchors("digicert_chain.pem"))).unwrap();
        let verdict = &report.checkpoints[0].witnesses[0];
        assert_eq!(verdict.status, WitnessStanding::Invalid);
        assert_eq!(verdict.attested_at, None);
        assert!(!report.passes());

        let mut garbled = witnessed_head();
        garbled.witnesses[0].proof = "not base64!".into();
        let report = witnesses_report(&[garbled], None).unwrap();
        assert_eq!(
            report.checkpoints[0].witnesses[0].status,
            WitnessStanding::Invalid
        );
    }

    #[test]
    fn a_chain_without_witnesses_has_no_axis() {
        let mut bare = witnessed_head();
        bare.witnesses.clear();
        assert!(witnesses_report(&[bare], None).is_none());
        assert!(witnesses_report(&[], None).is_none());
    }
}
