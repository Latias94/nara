//! Deterministic presentation history. Keep this outside simulation checkpoints.
#![forbid(unsafe_code)]
use std::collections::BTreeMap;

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
/// Only admission can fail. Corrections never start effects.
pub trait CuePresenter<P, B> {
    type Error;
    fn admit(&mut self, action: CueReconcileAction, cue: &P) -> Result<B, Self::Error>;
    /// An admission still waiting on the host has no playback to fade or preserve.
    fn unstarted(&self, _binding: &B) -> bool {
        false
    }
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
    // Completed bindings remain tombstones until the payload changes or the tick retires.
    binding: Option<B>,
    removed: bool,
    starts: u32,
}
pub struct PresentationCueReconciler<P, B = ()> {
    ledger: PresentationCueLedger<PresentationCueKey, Entry<P, B>>,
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
    pub fn physical_starts(&self, key: PresentationCueKey) -> u32 {
        self.ledger.entries.get(&key).map_or(0, |e| e.starts)
    }
    pub fn confirmed_tick(&self) -> Option<u64> {
        self.confirmed
    }
    pub fn pending(&self) -> usize {
        self.ledger
            .entries
            .iter()
            .filter(|(k, e)| !e.removed && Some(k.sim_tick) > self.confirmed)
            .count()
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
        for (key, entry) in &mut *entries {
            if (batch.first..=batch.end).contains(&key.sim_tick)
                && !entry.removed
                && !batch.cues.contains_key(key)
            {
                entry.removed = true;
                let waiting = entry
                    .binding
                    .as_ref()
                    .is_some_and(|b| presenter.unstarted(b));
                presenter.correct(CancelGraceFade, &entry.cue, entry.binding.as_mut());
                if waiting {
                    entry.binding = None;
                    entry.starts = entry.starts.saturating_sub(1);
                }
            }
        }
        for (key, cue) in batch.cues {
            if let Some(entry) = entries.get_mut(&key) {
                if entry.cue != cue {
                    if entry
                        .binding
                        .as_ref()
                        .is_some_and(|b| presenter.unstarted(b))
                    {
                        entry.starts = entry.starts.saturating_sub(1);
                    }
                    presenter.correct(ReplacePayload, &entry.cue, entry.binding.as_mut());
                    entry.binding = None;
                    entry.cue = cue;
                } else {
                    let action = if entry.binding.is_none() {
                        SuppressDuplicate
                    } else if entry.removed {
                        RestoreFromFade
                    } else {
                        ReuseExisting
                    };
                    presenter.correct(action, &entry.cue, entry.binding.as_mut());
                }
                entry.removed = false;
            } else {
                entries.insert(
                    key,
                    Entry {
                        cue,
                        binding: None,
                        removed: false,
                        starts: 0,
                    },
                );
            }
        }
        self.publish(None, presenter)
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
        self.publish(Some(tick), presenter)?;
        self.confirmed = Some(tick);
        Ok(())
    }
    fn publish<A: CuePresenter<P, B>>(
        &mut self,
        through: Option<u64>,
        presenter: &mut A,
    ) -> Result<(), CueError<A::Error>> {
        for (key, entry) in &mut self.ledger.entries {
            if entry.removed || entry.binding.is_some() {
                continue;
            }
            let action = match through {
                Some(t) if key.sim_tick <= t => CueReconcileAction::AdmitConfirmed,
                None if entry.cue.policy() == CueConfirmationPolicy::Speculative => {
                    CueReconcileAction::AdmitSpeculative
                }
                _ => continue,
            };
            entry.binding = Some(
                presenter
                    .admit(action, &entry.cue)
                    .map_err(CueError::Publication)?,
            );
            entry.starts = entry.starts.saturating_add(1);
        }
        Ok(())
    }
}
