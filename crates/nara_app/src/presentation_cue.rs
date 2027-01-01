//! Deterministic presentation history. Keep this outside simulation checkpoints.
#![forbid(unsafe_code)]
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

pub const MAX_PRESENTATION_CUES: usize = 16_384;

/// Include spawn generation in the source and an occurrence ordinal in the cue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PresentationCueKey {
    pub sim_tick: u64,
    pub source: u128,
    pub cue: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CueConfirmationPolicy {
    Speculative,
    ConfirmedOnly,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CueReconcileAction {
    AdmitSpeculative,
    ReuseExisting,
    CancelGraceFade,
    RestoreFromFade,
    ReplacePayload,
    AdmitConfirmed,
    SuppressDuplicate,
    ReportInvalidHorizon,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CueError<E = std::convert::Infallible> {
    #[error("incomplete, malformed or already settled replay interval")]
    InvalidBatch,
    #[error("replay is outside the rollback horizon")]
    Rejected(CueReconcileAction),
    #[error("presentation cue ledger is full")]
    CueLedgerPressure,
    #[error("cue publication failed: {0}")]
    Publication(E),
}

/// Confirmed-only journals may use their native key type and explicitly retire
/// identities once redelivery is impossible.
#[derive(Debug)]
pub struct PresentationCueLedger<K = PresentationCueKey, V = ()> {
    entries: BTreeMap<K, V>,
}
impl<K, V> Default for PresentationCueLedger<K, V> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }
}
impl<K: Ord, V> PresentationCueLedger<K, V> {
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    fn excess(&self, extra: usize) -> usize {
        (self.len() + extra).saturating_sub(MAX_PRESENTATION_CUES)
    }
}
impl<K: Ord> PresentationCueLedger<K> {
    /// Failed delivery consumes no slot. Duplicate delivery never calls the publisher.
    pub fn submit_confirmed<E>(
        &mut self,
        key: K,
        publish: impl FnOnce() -> Result<(), E>,
    ) -> Result<CueReconcileAction, CueError<E>> {
        if self.entries.contains_key(&key) {
            return Ok(CueReconcileAction::SuppressDuplicate);
        }
        if self.excess(1) != 0 {
            return Err(CueError::CueLedgerPressure);
        }
        publish().map_err(CueError::Publication)?;
        self.entries.insert(key, ());
        Ok(CueReconcileAction::AdmitConfirmed)
    }
    pub fn retire_where(&mut self, mut retired: impl FnMut(&K) -> bool) {
        self.entries.retain(|key, ()| !retired(key));
    }
}

/// Equality includes the payload and confirmation policy.
pub trait PresentationCue: PartialEq + Clone {
    fn key(&self) -> PresentationCueKey;
    fn policy(&self) -> CueConfirmationPolicy;
}
/// One physical admission. AwaitingAdmission also covers confirmed-only cues before settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CueState {
    AwaitingAdmission,
    Admitted,
    Started,
    Cancelled,
    RetryableRejected,
    ExpiredTombstone,
}

/// A fresh gate per binding, shared with the thread that produces the first sample or frame.
/// Only the winner of the transition from Admitted may start or cancel the effect.
#[derive(Debug, Default)]
pub struct CueStartGate(AtomicU8);

impl CueStartGate {
    /// Call exactly once immediately before physical output. A lost race forbids output.
    #[must_use]
    pub fn try_start(&self) -> bool {
        self.0
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    /// Returns true only when cancellation won before any physical output.
    #[must_use]
    pub fn try_cancel(&self) -> bool {
        self.0
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    pub fn state(&self) -> CueState {
        match self.0.load(Ordering::Acquire) {
            0 => CueState::Admitted,
            1 => CueState::Started,
            _ => CueState::Cancelled,
        }
    }
}

/// Only admission can fail. Corrections never start effects.
pub trait CuePresenter<P, B> {
    type Error;
    fn admit(&mut self, action: CueReconcileAction, cue: &P) -> Result<B, Self::Error>;
    /// An admission still waiting on the host has no playback to fade or preserve.
    fn unstarted(&self, _binding: &B) -> bool {
        false
    }
    /// Asynchronous presenters share the binding's gate with the physical producer before
    /// returning from admit. Synchronous presenters can keep the default.
    fn start_gate(&self, _binding: &B) -> Option<Arc<CueStartGate>> {
        None
    }
    /// An expired intent leaves a tombstone until retirement or a payload change.
    /// Other admission errors are returned to the caller and retried in key order.
    fn expired(&self, _cue: &P, _error: &Self::Error) -> bool {
        false
    }
    /// The gate has already prevented output. Release any additional host state here.
    fn cancelled_before_start(&mut self, _cue: &P, _binding: &mut B) {}
    fn correct(&mut self, action: CueReconcileAction, cue: &P, binding: Option<&mut B>);
}
struct Batch<P> {
    first: u64,
    next: u64,
    end: u64,
    generation: u64,
    cues: BTreeMap<PresentationCueKey, P>,
}
struct Entry<P, B> {
    cue: P,
    binding: Option<B>,
    gate: Option<Arc<CueStartGate>>,
    state: CueState,
    removed: bool,
    previous_starts: u32,
}

impl<P, B> Entry<P, B> {
    fn new(cue: P) -> Self {
        Self {
            cue,
            binding: None,
            gate: None,
            state: CueState::AwaitingAdmission,
            removed: false,
            previous_starts: 0,
        }
    }
    fn state(&self) -> CueState {
        self.gate.as_ref().map_or(self.state, |gate| gate.state())
    }
    fn starts(&self) -> u32 {
        self.previous_starts
            .saturating_add(u32::from(self.state() == CueState::Started))
    }
    fn refresh<A: CuePresenter<P, B>>(&mut self, presenter: &A) {
        if self.gate.is_none()
            && self.state == CueState::Admitted
            && self
                .binding
                .as_ref()
                .is_some_and(|b| !presenter.unstarted(b))
        {
            self.state = CueState::Started;
        }
    }
    fn cancel<A: CuePresenter<P, B>>(&mut self, presenter: &mut A, action: CueReconcileAction) {
        self.refresh(presenter);
        if let Some(gate) = &self.gate
            && (gate.try_cancel() || gate.state() == CueState::Cancelled)
        {
            if let Some(binding) = &mut self.binding {
                presenter.cancelled_before_start(&self.cue, binding);
            }
        } else {
            presenter.correct(action, &self.cue, self.binding.as_mut());
        }
        if self.state() != CueState::Started && self.state != CueState::ExpiredTombstone {
            self.binding = None;
            self.gate = None;
            self.state = CueState::Cancelled;
        }
    }
    fn needs_admission(&self) -> bool {
        !self.removed && self.binding.is_none() && self.state != CueState::ExpiredTombstone
    }
}

impl PresentationCueKey {
    fn first(tick: u64) -> Self {
        Self {
            sim_tick: tick,
            source: 0,
            cue: 0,
        }
    }
    fn last(tick: u64) -> Self {
        Self {
            sim_tick: tick,
            source: u128::MAX,
            cue: u64::MAX,
        }
    }
}

pub struct PresentationCueReconciler<P, B = ()> {
    ledger: PresentationCueLedger<PresentationCueKey, Entry<P, B>>,
    // The ledger is tick-major. Only speculative admissions still owed need a second index.
    speculative: BTreeSet<PresentationCueKey>,
    pending: usize,
    batch: Option<Batch<P>>,
    generation: u64,
    // Host settlement is irreversible even on partial publication.
    settled: Option<u64>,
    confirmed: Option<u64>,
}
impl<P, B> Default for PresentationCueReconciler<P, B> {
    fn default() -> Self {
        Self {
            ledger: Default::default(),
            speculative: BTreeSet::new(),
            pending: 0,
            batch: None,
            generation: 0,
            settled: None,
            confirmed: None,
        }
    }
}
impl<P: PresentationCue, B> PresentationCueReconciler<P, B> {
    pub fn binding(&self, key: PresentationCueKey) -> Option<&B> {
        self.ledger.entries.get(&key)?.binding.as_ref()
    }
    pub fn state(&self, key: PresentationCueKey) -> Option<CueState> {
        self.ledger.entries.get(&key).map(Entry::state)
    }
    pub fn physical_starts(&self, key: PresentationCueKey) -> u32 {
        self.ledger.entries.get(&key).map_or(0, Entry::starts)
    }
    pub fn confirmed_tick(&self) -> Option<u64> {
        self.confirmed
    }
    pub fn pending(&self) -> usize {
        self.pending
    }
    pub fn discard_replay_batch(&mut self) {
        self.batch = None;
    }
    pub fn begin_replay_batch(
        &mut self,
        first: u64,
        last: u64,
        generation: u64,
    ) -> Result<(), CueError> {
        if Some(first) <= self.settled || generation < self.generation {
            return Err(CueError::Rejected(CueReconcileAction::ReportInvalidHorizon));
        }
        if self.batch.is_some() || first > last || last == u64::MAX {
            return Err(CueError::InvalidBatch);
        }
        self.batch = Some(Batch {
            first,
            next: first,
            end: last,
            generation,
            cues: BTreeMap::new(),
        });
        Ok(())
    }
    /// Record every tick, including empty ticks. Malformed input discards the staged batch.
    pub fn record_tick_cues(&mut self, tick: u64, cues: &[P]) -> Result<(), CueError> {
        let mut batch = self.batch.take().ok_or(CueError::InvalidBatch)?;
        if tick != batch.next || tick > batch.end || cues.len() > 256 {
            return Err(CueError::InvalidBatch);
        }
        if batch.cues.len() + cues.len() > MAX_PRESENTATION_CUES {
            return Err(CueError::CueLedgerPressure);
        }
        for cue in cues {
            let key = cue.key();
            if key.sim_tick != tick || batch.cues.insert(key, cue.clone()).is_some() {
                return Err(CueError::InvalidBatch);
            }
        }
        batch.next += 1;
        self.batch = Some(batch);
        Ok(())
    }
    /// Validate the whole interval and eviction budget before making any corrections.
    pub fn finish_replay_batch<A: CuePresenter<P, B>>(
        &mut self,
        presenter: &mut A,
    ) -> Result<(), CueError<A::Error>> {
        use CueReconcileAction::*;
        let batch = self.batch.take().ok_or(CueError::InvalidBatch)?;
        if batch.next <= batch.end {
            return Err(CueError::InvalidBatch);
        }
        let extra = batch
            .cues
            .keys()
            .filter(|k| !self.ledger.entries.contains_key(k))
            .count();
        let evict = self.ledger.excess(extra);
        let entries = &mut self.ledger.entries;
        if entries
            .keys()
            .take(evict)
            .any(|k| Some(k.sim_tick) > self.confirmed)
        {
            return Err(CueError::CueLedgerPressure);
        }
        for _ in 0..evict {
            entries.pop_first();
        }
        self.generation = batch.generation;
        let window = PresentationCueKey::first(batch.first)..=PresentationCueKey::last(batch.end);
        for (key, entry) in entries.range_mut(window) {
            if !entry.removed && !batch.cues.contains_key(key) {
                self.pending -= 1;
                self.speculative.remove(key);
                entry.removed = true;
                entry.cancel(presenter, CancelGraceFade);
            }
        }
        for (key, cue) in batch.cues {
            use std::collections::btree_map::Entry as Slot;
            let entry = match entries.entry(key) {
                Slot::Vacant(slot) => {
                    self.pending += 1;
                    slot.insert(Entry::new(cue))
                }
                Slot::Occupied(slot) => {
                    let entry = slot.into_mut();
                    self.pending += usize::from(entry.removed);
                    if entry.cue != cue {
                        entry.cancel(presenter, ReplacePayload);
                        *entry = Entry {
                            previous_starts: entry.starts(),
                            ..Entry::new(cue)
                        };
                    } else {
                        entry.refresh(presenter);
                        let action = if entry.binding.is_none() {
                            SuppressDuplicate
                        } else if entry.removed {
                            RestoreFromFade
                        } else {
                            ReuseExisting
                        };
                        entry.removed = false;
                        if !(entry.needs_admission()
                            && entry.cue.policy() == CueConfirmationPolicy::Speculative)
                        {
                            presenter.correct(action, &entry.cue, entry.binding.as_mut());
                        }
                    }
                    entry
                }
            };
            if entry.needs_admission() && entry.cue.policy() == CueConfirmationPolicy::Speculative {
                self.speculative.insert(key);
            } else {
                self.speculative.remove(&key);
            }
        }
        while let Some(&key) = self.speculative.first() {
            let entry = entries.get_mut(&key).expect("indexed speculative cue");
            Self::publish(entry, AdmitSpeculative, presenter)?;
            self.speculative.remove(&key);
        }
        Ok(())
    }
    /// Successfully published entries survive failures and are skipped on retries.
    pub fn settle_confirmed<A: CuePresenter<P, B>>(
        &mut self,
        tick: u64,
        presenter: &mut A,
    ) -> Result<(), CueError<A::Error>> {
        if Some(tick) <= self.confirmed {
            return Ok(());
        }
        if self.batch.is_some() {
            return Err(CueError::InvalidBatch);
        }
        self.settled = self.settled.max(Some(tick));
        let first = self.confirmed.map_or(0, |t| t + 1);
        let window = PresentationCueKey::first(first)..=PresentationCueKey::last(tick);
        let mut retired = 0;
        for (key, entry) in self.ledger.entries.range_mut(window) {
            if !entry.removed {
                retired += 1;
            }
            entry.refresh(presenter);
            if entry.needs_admission() {
                Self::publish(entry, CueReconcileAction::AdmitConfirmed, presenter)?;
                self.speculative.remove(key);
            }
        }
        self.pending -= retired;
        self.confirmed = Some(tick);
        Ok(())
    }

    fn publish<A: CuePresenter<P, B>>(
        entry: &mut Entry<P, B>,
        action: CueReconcileAction,
        presenter: &mut A,
    ) -> Result<(), CueError<A::Error>> {
        match presenter.admit(action, &entry.cue) {
            Ok(binding) => {
                entry.gate = presenter.start_gate(&binding);
                entry.state = if entry.gate.is_some() || presenter.unstarted(&binding) {
                    CueState::Admitted
                } else {
                    CueState::Started
                };
                entry.binding = Some(binding);
            }
            Err(error) if presenter.expired(&entry.cue, &error) => {
                entry.state = CueState::ExpiredTombstone;
            }
            Err(error) => {
                entry.state = CueState::RetryableRejected;
                return Err(CueError::Publication(error));
            }
        }
        Ok(())
    }
}
