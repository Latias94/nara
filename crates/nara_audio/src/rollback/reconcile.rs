use super::{
    AudioRollbackError as Error,
    ledger::{Batch, Entry},
    *,
};
use crate::{AudioClip, AudioMixer, OneShotOptions};
use nara_asset::Assets;
impl AudioRollbackReconciler {
    pub fn begin_replay_batch(
        &mut self,
        first: u64,
        last: u64,
        restore_generation: u64,
    ) -> Result<(), Error> {
        if self.batch.is_some()
            || first > last
            || last == u64::MAX
            || self.settlement.is_some_and(|t| first <= t)
            || restore_generation < self.generation
        {
            return Err(Error::InvalidBatch);
        }
        self.batch = Some(Batch {
            first,
            next: first,
            end: last,
            generation: restore_generation,
            cues: Default::default(),
        });
        Ok(())
    }
    pub fn record_tick_cues(&mut self, tick: u64, cues: &[AudioCueIntent]) -> Result<(), Error> {
        let mut batch = self.batch.take().ok_or(Error::InvalidBatch)?;
        if tick != batch.next || tick > batch.end || cues.len() > 256 {
            return Err(Error::InvalidBatch);
        }
        for cue in cues {
            if batch.cues.len() == MAX_ROLLBACK_CUES {
                return Err(Error::RollbackLedgerPressure);
            }
            if cue.key.sim_tick != tick || batch.cues.insert(cue.key, cue.clone()).is_some() {
                return Err(Error::InvalidBatch);
            }
        }
        batch.next += 1;
        self.batch = Some(batch);
        Ok(())
    }
    /// Only publish successful, complete replays. Capacity failure leaves the ledger intact.
    pub fn finish_replay_batch(
        &mut self,
        mixer: &mut AudioMixer,
        clips: &Assets<AudioClip>,
    ) -> Result<(), Error> {
        let batch = self.batch.take().ok_or(Error::InvalidBatch)?;
        if batch.next <= batch.end {
            return Err(Error::InvalidBatch);
        }
        let extra = batch
            .cues
            .keys()
            .filter(|k| !self.entries.contains_key(k))
            .count();
        while self.entries.len() + extra > MAX_ROLLBACK_CUES {
            if self
                .entries
                .first_key_value()
                .is_some_and(|(k, _)| Some(k.sim_tick) <= self.stats.confirmed_tick)
            {
                self.entries.pop_first();
            } else {
                return Err(Error::RollbackLedgerPressure);
            }
        }
        self.generation = batch.generation;
        for (key, entry) in &mut self.entries {
            if !(batch.first..=batch.end).contains(&key.sim_tick)
                || entry.removed
                || batch.cues.contains_key(key)
            {
                continue;
            }
            entry.removed = true;
            self.stats.cancelled += 1;
            record(
                mixer,
                &entry.intent,
                crate::VoiceAdmissionOutcome::Cancelled,
                crate::VoiceDecisionReason::RollbackInvalidated,
            );
            if let AudioConfirmationPolicy::Speculative {
                grace_frames,
                fade_frames,
            } = entry.intent.policy
                && let Some(shot) = entry.shot.as_mut().filter(|s| s.live())
            {
                shot.reconcile(Some((grace_frames, fade_frames)));
                self.stats.grace_fades += 1;
            }
        }
        for (key, intent) in batch.cues {
            self.entries
                .entry(key)
                .and_modify(|entry| {
                    if entry.intent != intent {
                        if let Some(shot) = entry.shot.take() {
                            shot.stop();
                        }
                        entry.intent = intent.clone();
                    } else {
                        self.stats.deduplicated += 1;
                        record(
                            mixer,
                            &entry.intent,
                            crate::VoiceAdmissionOutcome::Deduplicated,
                            crate::VoiceDecisionReason::RollbackDuplicate,
                        );
                        if entry.removed
                            && let Some(shot) = entry.shot.as_mut().filter(|s| s.live())
                        {
                            shot.reconcile(None);
                        }
                    }
                    entry.removed = false;
                })
                .or_insert(Entry {
                    intent,
                    shot: None,
                    removed: false,
                    starts: 0,
                });
        }
        self.publish(None, mixer, clips)
    }
    pub fn settle_confirmed(
        &mut self,
        tick: u64,
        mixer: &mut AudioMixer,
        clips: &Assets<AudioClip>,
    ) -> Result<(), Error> {
        if Some(tick) <= self.stats.confirmed_tick {
            return Ok(());
        }
        if self.batch.is_some() {
            return Err(Error::InvalidBatch);
        }
        self.settlement = self.settlement.max(Some(tick));
        self.publish(Some(tick), mixer, clips)
    }
    fn publish(
        &mut self,
        through: Option<u64>,
        mixer: &mut AudioMixer,
        clips: &Assets<AudioClip>,
    ) -> Result<(), Error> {
        let mut result = Ok(());
        for (key, e) in &mut self.entries {
            if e.removed
                || e.shot.is_some()
                || match through {
                    Some(t) => key.sim_tick > t,
                    None => e.intent.policy == AudioConfirmationPolicy::ConfirmedOnly,
                }
            {
                continue;
            }
            let Some(clip) = clips.get(e.intent.clip) else {
                result = Err(Error::NotResident);
                break;
            };
            match mixer.play_one_shot_with(
                clip,
                OneShotOptions::default()
                    .with_bus(e.intent.bus.clone())
                    .with_priority(e.intent.priority),
            ) {
                Ok(shot) => {
                    mixer.annotate_cue(*key);
                    e.shot = Some(shot);
                    e.starts += 1;
                }
                Err(err) => {
                    result = Err(err.into());
                    break;
                }
            }
        }
        if result.is_ok() && through.is_some() {
            self.stats.confirmed_tick = through;
        }
        self.stats.pending = self
            .entries
            .iter()
            .filter(|(k, e)| !e.removed && Some(k.sim_tick) > self.stats.confirmed_tick)
            .count() as u32;
        mixer.rollback = self.stats;
        result
    }
}
fn record(
    mixer: &AudioMixer,
    intent: &AudioCueIntent,
    outcome: crate::VoiceAdmissionOutcome,
    reason: crate::VoiceDecisionReason,
) {
    mixer.record_decision(&intent.bus, reason, None, outcome, intent.priority, 0.);
    mixer.annotate_cue(intent.key);
}
