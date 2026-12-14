//! How a replay of the audit log moves the admitted state, one row at a
//! time. Every replay advances through here, so the state a reader
//! rebuilds does not depend on which reader rebuilt it. What a reader
//! makes of a row (a score, a coverage count, a rehearsal class) stays
//! with that reader.
//!
//! A row is one of four kinds. A legacy row, from before the canonical
//! order, is read from the claims it proposed to retract and admit; when
//! two writers overlapped, that can differ from what its commit did. The
//! activation's rows, its baseline chunks and then its record, replace
//! the state with the baseline: the first of them resets, each chunk
//! admits its claims, the record admits nothing. A row after it applies
//! the operations its commit performed.
//!
//! The claims table once kept a claim by the text of its arguments, so a
//! figure written `1` and `1.0` made two rows of one claim (#995). A row
//! decided before semantics version 11 is replayed as that table kept
//! it, spelling by spelling, and one decided since by value. [`Spellings`]
//! holds the difference, and every replay goes through it.

use std::borrow::Cow;
use std::collections::HashMap;

use morpholog_core::{ClaimInstance, State};
use uuid::Uuid;

use crate::activation::{ACTIVATE, BASELINE};
use crate::audit::{AuditRow, Operation, OperationKind};
use crate::claims::ClaimRead;
use crate::history::RespeltClaim;

/// How a fold keeps its state up as it advances. The claims and their
/// order are the same either way; only when the state is re-indexed
/// differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Upkeep {
    /// For a state something copies as the fold goes, as a verifier
    /// keeping the previous state does: the overlay stays small.
    Ordinary,
    /// For a fold that never copies the state it advances: re-indexed
    /// far less often, the overlay let grow.
    Replay,
}

/// What replay takes one row to have done.
pub(crate) struct RowEffect<'r> {
    pub(crate) transition_id: Uuid,
    pub(crate) semantics_version: Option<u32>,
    pub(crate) kind: EffectKind<'r>,
}

pub(crate) enum EffectKind<'r> {
    Legacy {
        retracted: &'r [ClaimInstance],
        asserted: &'r [ClaimInstance],
    },
    /// A chunk of the baseline. `first` on the activation's first row,
    /// which resets everything before it.
    Baseline {
        operations: &'r [Operation],
        first: bool,
    },
    /// The activation record, after every chunk; `first` when there are
    /// none, and the record resets.
    Activation {
        first: bool,
    },
    Ordered {
        operations: &'r [Operation],
    },
}

impl<'r> EffectKind<'r> {
    /// The kind of a row named `name` at act ordinal `act_ordinal` with
    /// these lists and operations.
    pub(crate) fn of(
        name: &str,
        act_ordinal: Option<u32>,
        retracted: &'r [ClaimInstance],
        asserted: &'r [ClaimInstance],
        operations: Option<&'r [Operation]>,
    ) -> Self {
        let first = act_ordinal == Some(0);
        match operations {
            None => EffectKind::Legacy {
                retracted,
                asserted,
            },
            Some(_) if name == ACTIVATE => EffectKind::Activation { first },
            Some(operations) if name == BASELINE => EffectKind::Baseline { operations, first },
            Some(operations) => EffectKind::Ordered { operations },
        }
    }

    /// A row of the activation: a chunk or the record.
    pub(crate) fn is_control(&self) -> bool {
        matches!(
            self,
            EffectKind::Baseline { .. } | EffectKind::Activation { .. }
        )
    }
}

/// One step of a row's effect, in the order replay applies it.
pub(crate) enum Change<'r> {
    /// The activation begins: everything before it is replaced.
    Reset,
    Retract(Cow<'r, ClaimInstance>),
    /// With the transition that admitted it: a baseline chunk carries
    /// each claim's own, never the chunk's id.
    Admit(Cow<'r, ClaimInstance>, Uuid),
}

/// The first semantics version whose table keeps a claim by value.
const KEPT_BY_VALUE: u32 = 11;

/// The admitted claims a replay is building, by value. Each claim is held
/// in the spelling it was admitted in.
pub(crate) trait Held {
    fn held(&self, claim: &ClaimInstance) -> Option<&ClaimInstance>;
    /// Who admitted a held claim; nil where the replay keeps no admitters.
    fn admitter(&self, claim: &ClaimInstance) -> Uuid;
    fn reset(&mut self);
    fn retract(&mut self, claim: &ClaimInstance);
    fn admit(&mut self, claim: ClaimInstance, by: Uuid);
}

/// What one step of a row found.
pub(crate) enum Step {
    Done,
    /// An admission of a claim the table already kept.
    AlreadyHeld,
    /// A retraction of a claim the table did not keep.
    NotHeld,
    /// An admission the table kept beside another spelling of the claim.
    Respelt(RespeltClaim),
}

/// The claims the table kept more than once at this point of a replay:
/// for each, every spelling but the one held first, in the order they
/// came. Empty for a record no caller ever spelt two ways.
#[derive(Debug, Default)]
pub(crate) struct Spellings {
    beside: HashMap<ClaimInstance, Vec<(ClaimInstance, Uuid)>>,
    /// A row decided by value has been met, so every later one is, under
    /// whatever version it names.
    by_value: bool,
}

impl Spellings {
    /// Every spelling kept beside the one held first.
    pub(crate) fn beside(&self) -> impl Iterator<Item = &(ClaimInstance, Uuid)> {
        self.beside.values().flatten()
    }

    /// Read `claim`, already held in another spelling, as kept beside it.
    pub(crate) fn keep_beside(&mut self, claim: ClaimInstance, by: Uuid) {
        self.beside
            .entry(claim.clone())
            .or_default()
            .push((claim, by));
    }

    fn keeps(&self, claim: &ClaimInstance) -> bool {
        self.beside
            .get(claim)
            .is_some_and(|beside| beside.iter().any(|(c, _)| spelt_alike(c, claim)))
    }

    /// A `baseline` lists the table in the order of its key, so there the
    /// spelling held first is the one with the earliest admitter: the ids
    /// are in time order.
    fn admit(
        &mut self,
        held: &mut impl Held,
        claim: &ClaimInstance,
        by: Uuid,
        baseline: bool,
    ) -> Step {
        let Some(first) = held.held(claim) else {
            held.admit(claim.clone(), by);
            return Step::Done;
        };
        if self.by_value || spelt_alike(first, claim) || self.keeps(claim) {
            return Step::AlreadyHeld;
        }
        let mut first = (first.clone(), held.admitter(claim));
        let mut again = (claim.clone(), by);
        if baseline && again.1 < first.1 {
            std::mem::swap(&mut first, &mut again);
            held.retract(claim);
            held.admit(first.0.clone(), first.1);
        }
        self.keep_beside(again.0.clone(), again.1);
        if baseline && let Some(beside) = self.beside.get_mut(claim) {
            beside.sort_by_key(|(_, by)| *by);
        }
        let read = |(claim, asserted_in)| ClaimRead { claim, asserted_in };
        Step::Respelt(RespeltClaim {
            first: read(first),
            again: read(again),
        })
    }

    fn retract(&mut self, held: &mut impl Held, claim: &ClaimInstance) -> Step {
        let Some(first) = held.held(claim) else {
            return Step::NotHeld;
        };
        if self.by_value {
            held.retract(claim);
            return Step::Done;
        }
        if !spelt_alike(first, claim) {
            if !self.keeps(claim) {
                return Step::NotHeld;
            }
            if let Some(beside) = self.beside.get_mut(claim) {
                beside.retain(|(c, _)| !spelt_alike(c, claim));
            }
        } else {
            held.retract(claim);
            if let Some(beside) = self.beside.get_mut(claim) {
                let (next, by) = beside.remove(0);
                held.admit(next, by);
            }
        }
        if self.beside.get(claim).is_some_and(Vec::is_empty) {
            self.beside.remove(claim);
        }
        Step::Done
    }
}

/// Whether two equal claims are the same text in the table.
pub(crate) fn spelt_alike(a: &ClaimInstance, b: &ClaimInstance) -> bool {
    matches!(
        (serde_json::to_value(&a.args), serde_json::to_value(&b.args)),
        (Ok(a), Ok(b)) if a == b
    )
}

/// A replay that rebuilds the state.
pub(crate) struct Replay {
    pub(crate) live: Live,
    pub(crate) spellings: Spellings,
}

impl Replay {
    pub(crate) fn new(upkeep: Upkeep) -> Self {
        Replay {
            live: Live {
                state: State::default(),
                upkeep,
                admitted_by: None,
            },
            spellings: Spellings::default(),
        }
    }

    /// One that never copies its state, and keeps who admitted each claim.
    pub(crate) fn keeping_admitters() -> Self {
        let mut replay = Replay::new(Upkeep::Replay);
        replay.live.admitted_by = Some(HashMap::new());
        replay
    }

    pub(crate) fn state(&self) -> &State {
        &self.live.state
    }

    pub(crate) fn apply(&mut self, effect: &RowEffect<'_>) {
        effect.apply_to(&mut self.live, &mut self.spellings);
    }
}

/// The admitted state, and who admitted each claim when that is asked for.
pub(crate) struct Live {
    pub(crate) state: State,
    pub(crate) upkeep: Upkeep,
    pub(crate) admitted_by: Option<HashMap<ClaimInstance, Uuid>>,
}

impl Live {
    fn apply(&mut self, asserted: &[ClaimInstance], retracted: &[ClaimInstance]) {
        match self.upkeep {
            Upkeep::Ordinary => self.state.apply(asserted, retracted),
            Upkeep::Replay => self.state.apply_replayed(asserted, retracted),
        }
    }
}

impl Held for Live {
    fn held(&self, claim: &ClaimInstance) -> Option<&ClaimInstance> {
        self.state.held(claim)
    }

    fn admitter(&self, claim: &ClaimInstance) -> Uuid {
        let map = self.admitted_by.as_ref();
        map.map_or_else(Uuid::nil, |map| map.admitter(claim))
    }

    fn reset(&mut self) {
        self.state = State::default();
        if let Some(map) = self.admitted_by.as_mut() {
            map.reset();
        }
    }

    fn retract(&mut self, claim: &ClaimInstance) {
        self.apply(&[], std::slice::from_ref(claim));
        if let Some(map) = self.admitted_by.as_mut() {
            Held::retract(map, claim);
        }
    }

    fn admit(&mut self, claim: ClaimInstance, by: Uuid) {
        self.apply(std::slice::from_ref(&claim), &[]);
        if let Some(map) = self.admitted_by.as_mut() {
            map.admit(claim, by);
        }
    }
}

impl Held for HashMap<ClaimInstance, Uuid> {
    fn held(&self, claim: &ClaimInstance) -> Option<&ClaimInstance> {
        self.get_key_value(claim).map(|(held, _)| held)
    }

    fn admitter(&self, claim: &ClaimInstance) -> Uuid {
        self.get(claim).copied().unwrap_or_default()
    }

    fn reset(&mut self) {
        self.clear();
    }

    fn retract(&mut self, claim: &ClaimInstance) {
        self.remove(claim);
    }

    fn admit(&mut self, claim: ClaimInstance, by: Uuid) {
        self.insert(claim, by);
    }
}

impl AuditRow {
    pub(crate) fn effect(&self) -> RowEffect<'_> {
        RowEffect {
            transition_id: self.transition_id,
            semantics_version: self.semantics_version,
            kind: EffectKind::of(
                self.transformation_name.as_str(),
                self.act_ordinal,
                &self.retracted_claims,
                &self.asserted_claims,
                self.operations.as_deref(),
            ),
        }
    }

    /// A row of the activation, a chunk of its baseline or its record:
    /// a control record, not a transition of any programme.
    pub(crate) fn is_control(&self) -> bool {
        self.effect().kind.is_control()
    }
}

impl RowEffect<'_> {
    pub(crate) fn changes(&self) -> Vec<Change<'_>> {
        let reset = |first: bool| first.then_some(Change::Reset);
        match &self.kind {
            EffectKind::Legacy {
                retracted,
                asserted,
            } => retracted
                .iter()
                .map(|c| Change::Retract(Cow::Borrowed(c)))
                .chain(
                    asserted
                        .iter()
                        .map(|c| Change::Admit(Cow::Borrowed(c), self.transition_id)),
                )
                .collect(),
            EffectKind::Baseline { operations, first } => reset(*first)
                .into_iter()
                .chain(operations.iter().map(|op| {
                    // A chunk that names no admitter is a fault of its own.
                    let by = op.asserted_in.unwrap_or(self.transition_id);
                    Change::Admit(Cow::Owned(op.claim()), by)
                }))
                .collect(),
            EffectKind::Activation { first } => reset(*first).into_iter().collect(),
            EffectKind::Ordered { operations } => operations
                .iter()
                .filter_map(|op| match op.op {
                    OperationKind::Del => Some(Change::Retract(Cow::Owned(op.claim()))),
                    OperationKind::Ins => {
                        Some(Change::Admit(Cow::Owned(op.claim()), self.transition_id))
                    }
                    OperationKind::Noop => None,
                })
                .collect(),
        }
    }

    pub(crate) fn apply_to(&self, held: &mut impl Held, spellings: &mut Spellings) {
        self.apply_noting(held, spellings, |_, _| {});
    }

    /// Apply the row, telling `note` what each step but a reset found.
    pub(crate) fn apply_noting(
        &self,
        held: &mut impl Held,
        spellings: &mut Spellings,
        mut note: impl FnMut(&Change<'_>, Step),
    ) {
        let baseline = self.kind.is_control();
        // The activation's rows carry the table as it stood, under the
        // version of the binary that migrated it.
        if !baseline && self.semantics_version.is_some_and(|v| v >= KEPT_BY_VALUE) {
            spellings.by_value = true;
            spellings.beside.clear();
        }
        for change in self.changes() {
            let step = match &change {
                Change::Reset => {
                    held.reset();
                    spellings.beside.clear();
                    continue;
                }
                Change::Retract(claim) => spellings.retract(held, claim),
                Change::Admit(claim, by) => spellings.admit(held, claim, *by, baseline),
            };
            note(&change, step);
        }
    }
}
