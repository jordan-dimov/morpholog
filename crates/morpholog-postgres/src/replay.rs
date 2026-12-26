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
//! it, spelling by spelling, and one decided since by value. [`Table`]
//! holds the difference, for every reader alike.
//!
//! Two equalities are at work. Equal claims are one claim: that decides
//! what is held. The same text is the same row: that decides whether two
//! records of the table agree ([`Table::lacking`]).

use std::borrow::Cow;
use std::collections::HashMap;

use morpholog_core::{ClaimInstance, State};
use uuid::Uuid;

use crate::activation::{ACTIVATE, BASELINE};
use crate::audit::{AuditRow, Operation, OperationKind};
use crate::claims::ClaimRead;
use crate::history::{RespeltClaim, sort_key};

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
    /// With the transition that admitted it.
    Admit(Cow<'r, ClaimInstance>, Uuid),
    /// A claim the baseline found in the table, with its own admitter,
    /// never the chunk's id.
    Baseline(Cow<'r, ClaimInstance>, Uuid),
}

/// The first semantics version whose table keeps a claim by value.
const KEPT_BY_VALUE: u32 = 11;

/// A row of the claims table: the claim as it is written there, and the
/// transition that admitted it.
pub(crate) type Row = (ClaimInstance, Uuid);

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

/// The claims table as a replay rebuilds it, every row with its admitter.
#[derive(Clone, Debug, Default)]
pub(crate) struct Table {
    /// By value, each claim in the spelling held first.
    claims: HashMap<ClaimInstance, Held>,
    /// For each claim the legacy rows left in more than one spelling,
    /// those spellings as they came. A baseline lists the same rows in the
    /// order of their key, which says nothing of that.
    legacy_order: HashMap<ClaimInstance, Vec<ClaimInstance>>,
    /// A row decided by value has been met, so every later one is, under
    /// whatever version it names.
    by_value: bool,
}

#[derive(Clone, Debug)]
struct Held {
    by: Uuid,
    /// The other spellings the table kept, as they came.
    beside: Vec<Row>,
}

impl Table {
    /// The table holding `rows`, where the spelling of a claim held first
    /// comes before its others.
    pub(crate) fn of(rows: impl IntoIterator<Item = Row>) -> Self {
        let mut table = Table::default();
        for (claim, by) in rows {
            table.add(claim, by);
        }
        table
    }

    fn add(&mut self, claim: ClaimInstance, by: Uuid) {
        match self.claims.get_mut(&claim) {
            Some(held) => held.beside.push((claim, by)),
            None => {
                let beside = Vec::new();
                self.claims.insert(claim, Held { by, beside });
            }
        }
    }

    /// The number of claims, however many ways each is written.
    pub(crate) fn len(&self) -> usize {
        self.claims.len()
    }

    /// `claim` as it was first written, of the spellings held now.
    pub(crate) fn first(&self, claim: &ClaimInstance) -> Option<(&ClaimInstance, Uuid)> {
        let (first, held) = self.claims.get_key_value(claim)?;
        Some((first, held.by))
    }

    /// Every row kept beside another spelling of its claim, with the one
    /// held first.
    pub(crate) fn respelt(&self) -> impl Iterator<Item = RespeltClaim> {
        self.claims.iter().flat_map(|(first, held)| {
            held.beside.iter().map(move |(again, by)| RespeltClaim {
                first: read(first, held.by),
                again: read(again, *by),
            })
        })
    }

    /// Who admitted the row written exactly as `claim` is.
    pub(crate) fn admitter(&self, claim: &ClaimInstance) -> Option<Uuid> {
        let (first, held) = self.claims.get_key_value(claim)?;
        if spelt_alike(first, claim) {
            return Some(held.by);
        }
        let mut beside = held.beside.iter();
        let found = beside.find(|(other, _)| spelt_alike(other, claim));
        found.map(|(_, by)| *by)
    }

    /// The rows of this table that `other` does not hold with the same
    /// text and the same admitter, in order.
    pub(crate) fn lacking(&self, other: &Table) -> Vec<ClaimRead> {
        let mut rows: Vec<ClaimRead> = self
            .claims
            .iter()
            .flat_map(|(first, held)| {
                let beside = held.beside.iter().map(|(claim, by)| (claim, *by));
                std::iter::once((first, held.by)).chain(beside)
            })
            .filter(|(claim, by)| other.admitter(claim) != Some(*by))
            .map(|(claim, by)| read(claim, by))
            .collect();
        rows.sort_by_cached_key(|r| (sort_key(&r.claim), r.asserted_in));
        rows
    }

    /// Every row, in the order [`Table::lacking`] gives them.
    pub(crate) fn rows(&self) -> Vec<ClaimRead> {
        self.lacking(&Table::default())
    }

    /// Take out the row written exactly as `claim` is, from a table that
    /// keeps one row for each claim, and say who admitted it.
    pub(crate) fn remove_row(&mut self, claim: &ClaimInstance) -> Option<Uuid> {
        let by = self.admitter(claim)?;
        self.claims.remove(claim);
        Some(by)
    }

    /// Keep one row for each claim, the spelling held first: what
    /// migration 038 did to the table, and what the key has held to since.
    pub(crate) fn merge(&mut self) {
        for held in self.claims.values_mut() {
            held.beside = Vec::new();
        }
    }

    /// Before the steps of `effect`. The activation's rows carry the table
    /// as it stood, under the version of the binary that migrated it, so
    /// they say nothing of how it was kept.
    pub(crate) fn enter(&mut self, effect: &RowEffect<'_>) {
        let decided = effect
            .semantics_version
            .filter(|_| !effect.kind.is_control());
        if !self.by_value && decided.is_some_and(|v| v >= KEPT_BY_VALUE) {
            self.by_value = true;
            self.merge();
        }
    }

    pub(crate) fn step(&mut self, change: &Change<'_>) -> Step {
        match change {
            Change::Reset => {
                self.legacy_order = self
                    .claims
                    .drain()
                    .filter(|(_, held)| !held.beside.is_empty())
                    .map(|(first, held)| {
                        let beside = held.beside.into_iter().map(|(claim, _)| claim);
                        (
                            first.clone(),
                            std::iter::once(first).chain(beside).collect(),
                        )
                    })
                    .collect();
                Step::Done
            }
            Change::Retract(claim) => self.retract(claim),
            Change::Admit(claim, by) => self.admit(claim, *by, false),
            Change::Baseline(claim, by) => self.admit(claim, *by, true),
        }
    }

    fn admit(&mut self, claim: &ClaimInstance, by: Uuid, baseline: bool) -> Step {
        if !self.claims.contains_key(claim) {
            self.add(claim.clone(), by);
            return Step::Done;
        }
        if self.by_value || self.admitter(claim).is_some() {
            return Step::AlreadyHeld;
        }
        let mut rows = self.take(claim);
        rows.push((claim.clone(), by));
        if baseline {
            // As the legacy rows had them. One they did not leave there,
            // which overlapping writers can cause, goes by its admitter.
            let order = self.legacy_order.get(claim);
            rows.sort_by_key(|(row, by)| {
                let place = order.and_then(|o| o.iter().position(|c| spelt_alike(c, row)));
                (place.unwrap_or(usize::MAX), *by)
            });
        }
        // A new row in first place is reported beside the one it displaced.
        let new_is_first = spelt_alike(&rows[0].0, claim);
        let again = if new_is_first {
            rows[1].clone()
        } else {
            (claim.clone(), by)
        };
        let found = RespeltClaim {
            first: read(&rows[0].0, rows[0].1),
            again: read(&again.0, again.1),
        };
        self.put(rows);
        Step::Respelt(found)
    }

    fn retract(&mut self, claim: &ClaimInstance) -> Step {
        if !self.claims.contains_key(claim) {
            return Step::NotHeld;
        }
        let mut rows = self.take(claim);
        if !self.by_value {
            let Some(at) = rows.iter().position(|(row, _)| spelt_alike(row, claim)) else {
                self.put(rows);
                return Step::NotHeld;
            };
            rows.remove(at);
            self.put(rows);
        }
        Step::Done
    }

    /// Remove every row of `claim`, the first held first.
    fn take(&mut self, claim: &ClaimInstance) -> Vec<Row> {
        let Some((first, held)) = self.claims.remove_entry(claim) else {
            return Vec::new();
        };
        let mut rows = held.beside;
        rows.insert(0, (first, held.by));
        rows
    }

    fn put(&mut self, rows: Vec<Row>) {
        for (claim, by) in rows {
            self.add(claim, by);
        }
    }
}

fn read(claim: &ClaimInstance, asserted_in: Uuid) -> ClaimRead {
    ClaimRead {
        claim: claim.clone(),
        asserted_in,
    }
}

/// Whether two claims are the same row of the table, digit for digit.
pub(crate) fn spelt_alike(a: &ClaimInstance, b: &ClaimInstance) -> bool {
    a.predicate == b.predicate
        && matches!(
            (serde_json::to_string(&a.args), serde_json::to_string(&b.args)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// A replay that rebuilds the state beside the table: each claim once, in
/// the spelling the table held first.
pub(crate) struct Replay {
    pub(crate) table: Table,
    state: State,
    upkeep: Upkeep,
}

impl Replay {
    pub(crate) fn new(upkeep: Upkeep) -> Self {
        Replay {
            table: Table::default(),
            state: State::default(),
            upkeep,
        }
    }

    /// One that starts from `rows`, as [`Table::of`] takes them, the
    /// claims of the state in that order.
    pub(crate) fn from_rows(rows: Vec<Row>) -> Self {
        let mut replay = Replay::new(Upkeep::Replay);
        let mut firsts = Vec::with_capacity(rows.len());
        for (claim, by) in rows {
            if replay.table.first(&claim).is_none() {
                firsts.push(claim.clone());
            }
            replay.table.add(claim, by);
        }
        replay.state = State::from_claims(firsts);
        replay
    }

    pub(crate) fn state(&self) -> &State {
        &self.state
    }

    pub(crate) fn into_state(self) -> State {
        self.state
    }

    pub(crate) fn apply(&mut self, effect: &RowEffect<'_>) {
        self.table.enter(effect);
        for change in effect.changes() {
            self.table.step(&change);
            match &change {
                Change::Reset => self.state = State::default(),
                Change::Retract(claim) | Change::Admit(claim, _) | Change::Baseline(claim, _) => {
                    self.follow(claim);
                }
            }
        }
    }

    /// Hold `claim` in the state as the table now does.
    fn follow(&mut self, claim: &ClaimInstance) {
        let was = self.state.held(claim);
        let now = self.table.first(claim).map(|(first, _)| first);
        if let (Some(was), Some(now)) = (was, now)
            && spelt_alike(was, now)
        {
            return;
        }
        let (gone, now) = (was.is_some(), now.cloned());
        if gone {
            self.change(&[], std::slice::from_ref(claim));
        }
        if let Some(now) = now {
            self.change(&[now], &[]);
        }
    }

    fn change(&mut self, asserted: &[ClaimInstance], retracted: &[ClaimInstance]) {
        match self.upkeep {
            Upkeep::Ordinary => self.state.apply(asserted, retracted),
            Upkeep::Replay => self.state.apply_replayed(asserted, retracted),
        }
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
                    Change::Baseline(Cow::Owned(op.claim()), by)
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
}
