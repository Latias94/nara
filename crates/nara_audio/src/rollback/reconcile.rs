use super::{AudioRollbackError as Error, *};
use crate::mixer::{MAX_PITCH, MIN_PITCH};
use crate::{AudioClip, AudioMixer, AudioRollbackSnapshot, OneShot, OneShotOptions};
use nara_app::{CuePresenter, CueReconcileAction as Action};
use nara_asset::Assets;

impl AudioRollbackReconciler {
    pub fn begin_replay_batch(
        &mut self,
        first: u64,
        last: u64,
        restore_generation: u64,
    ) -> Result<(), Error> {
        Ok(self
            .core
            .begin_replay_batch(first, last, restore_generation)?)
    }
    pub fn record_tick_cues(&mut self, tick: u64, cues: &[AudioCueIntent]) -> Result<(), Error> {
        // Normalize before comparison and staging, including deferred confirmed cues.
        // Never let a bad parameter invalidate a batch after earlier voices started.
        if cues.len() > 256
            || cues
                .iter()
                .any(|c| !c.volume.is_finite() || !c.pitch.is_finite())
        {
            self.discard_replay_batch();
            return Err(Error::InvalidBatch);
        }
        if cues.iter().any(|c| {
            !(0.0..=2.0).contains(&c.volume) || !(MIN_PITCH..=MAX_PITCH).contains(&c.pitch)
        }) {
            let mut normalized = cues.to_vec();
            for cue in &mut normalized {
                cue.volume = cue.volume.clamp(0.0, 2.0);
                cue.pitch = cue.pitch.clamp(MIN_PITCH, MAX_PITCH);
            }
            return Ok(self.core.record_tick_cues(tick, &normalized)?);
        }
        Ok(self.core.record_tick_cues(tick, cues)?)
    }
    pub fn finish_replay_batch(
        &mut self,
        mixer: &mut AudioMixer,
        clips: &Assets<AudioClip>,
    ) -> Result<(), Error> {
        self.publish(None, mixer, clips)
    }
    pub fn settle_confirmed(
        &mut self,
        tick: u64,
        mixer: &mut AudioMixer,
        clips: &Assets<AudioClip>,
    ) -> Result<(), Error> {
        self.publish(Some(tick), mixer, clips)
    }
    fn publish(
        &mut self,
        through: Option<u64>,
        mixer: &mut AudioMixer,
        clips: &Assets<AudioClip>,
    ) -> Result<(), Error> {
        let mut presenter = AudioPresenter {
            mixer,
            clips,
            stats: &mut self.stats,
            expired: &mut self.expired,
            receipts: &mut self.receipts,
            duplicates: &self.duplicates,
        };
        let result = match through {
            Some(tick) => self.core.settle_confirmed(tick, &mut presenter),
            None => self.core.finish_replay_batch(&mut presenter),
        };
        self.stats.confirmed_tick = self.core.confirmed_tick();
        self.stats.pending = self.core.pending() as u32;
        self.expired
            .retain(|key, _| self.core.state((*key).into()).is_some());
        self.receipts
            .retain(|key, _| self.core.binding((*key).into()).is_some());
        mixer.rollback = self.snapshot();
        mixer.rollback_duplicates = self.duplicates.clone();
        result.map_err(Error::from)
    }
}
struct AudioPresenter<'a> {
    mixer: &'a mut AudioMixer,
    clips: &'a Assets<AudioClip>,
    stats: &'a mut AudioRollbackSnapshot,
    expired: &'a mut std::collections::BTreeMap<AudioCueKey, AudioCueIntent>,
    receipts: &'a mut std::collections::BTreeMap<AudioCueKey, StartReceipt>,
    duplicates: &'a std::sync::Arc<std::sync::atomic::AtomicU64>,
}
impl CuePresenter<AudioCueIntent, OneShot> for AudioPresenter<'_> {
    type Error = Error;
    fn admit(&mut self, _: Action, intent: &AudioCueIntent) -> Result<OneShot, Error> {
        // A gesture timeout happens after admission. Preserve that terminal
        // outcome if replay removes and later restores the identical payload.
        if self.expired.remove(&intent.key).as_ref() == Some(intent) {
            return Err(Error::Expired);
        }
        let clip = self.clips.get(intent.clip).ok_or(Error::NotResident)?;
        let shot = self.mixer.play_one_shot_with(
            clip,
            OneShotOptions::default()
                .with_bus(intent.bus.clone())
                .with_volume(intent.volume)
                .with_pitch(intent.pitch)
                .with_priority(intent.priority),
        )?;
        let receipt = self
            .receipts
            .entry(intent.key)
            .or_insert_with(|| StartReceipt {
                duplicates: self.duplicates.clone(),
                ..Default::default()
            });
        shot.on_start(receipt.clone());
        self.stats.admissions += 1;
        self.mixer.annotate_cue(intent.key);
        Ok(shot)
    }
    fn expired(&self, _: &AudioCueIntent, error: &Error) -> bool {
        matches!(error, Error::Expired)
    }
    fn start_gate(&self, shot: &OneShot) -> Option<std::sync::Arc<nara_app::CueStartGate>> {
        Some(shot.gate())
    }
    fn cancelled_before_start(&mut self, intent: &AudioCueIntent, shot: &mut OneShot) {
        if shot.expired() {
            self.expired.insert(intent.key, intent.clone());
        }
        shot.stop();
        self.receipts.remove(&intent.key);
        self.stats.cancelled += 1;
        record(
            self.mixer,
            intent,
            crate::VoiceAdmissionOutcome::Cancelled,
            crate::VoiceDecisionReason::RollbackInvalidated,
        );
    }
    fn correct(&mut self, action: Action, intent: &AudioCueIntent, shot: Option<&mut OneShot>) {
        use crate::{VoiceAdmissionOutcome as Outcome, VoiceDecisionReason as Reason};
        match action {
            Action::CancelGraceFade => {
                self.stats.cancelled += 1;
                record(
                    self.mixer,
                    intent,
                    Outcome::Cancelled,
                    Reason::RollbackInvalidated,
                );
                if let AudioConfirmationPolicy::Speculative {
                    grace_frames,
                    fade_frames,
                } = intent.policy
                    && let Some(shot) = shot.filter(|s| s.live())
                {
                    shot.reconcile(Some((grace_frames, fade_frames)));
                    self.stats.grace_fades += 1;
                }
            }
            Action::ReplacePayload => {
                self.expired.remove(&intent.key);
                self.receipts.remove(&intent.key);
                if let Some(shot) = shot {
                    shot.stop();
                }
            }
            Action::RestoreFromFade | Action::ReuseExisting | Action::SuppressDuplicate => {
                self.stats.deduplicated += 1;
                record(
                    self.mixer,
                    intent,
                    Outcome::Deduplicated,
                    Reason::RollbackDuplicate,
                );
                if action == Action::RestoreFromFade
                    && let Some(shot) = shot.filter(|s| s.live())
                {
                    shot.reconcile(None);
                }
            }
            _ => unreachable!("only corrections reach the presenter"),
        }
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

#[cfg(test)]
#[test]
fn duplicate_receipts_count_only_rendered_starts_for_the_same_payload() {
    let mut m = AudioMixer::mock().unwrap();
    let mut clips = Assets::default();
    let clip = nara_asset::allocate_anonymous_handle().unwrap();
    clips.insert(clip, AudioClip::from_mono_f32(48000, &[0.1; 500]).unwrap());
    let cue = AudioCueIntent {
        volume: 1.0,
        pitch: 1.0,
        key: AudioCueKey {
            sim_tick: 2,
            source: AudioSourceId(1),
            cue: CueId(4),
        },
        clip,
        bus: crate::AudioBusId::SFX,
        priority: 1,
        policy: AudioConfirmationPolicy::ConfirmedOnly,
        payload_fingerprint: 9,
    };
    let mut ledger = AudioRollbackReconciler::default();
    ledger.begin_replay_batch(2, 2, 0).unwrap();
    ledger
        .record_tick_cues(2, std::slice::from_ref(&cue))
        .unwrap();
    ledger.finish_replay_batch(&mut m, &clips).unwrap();
    ledger.settle_confirmed(2, &mut m, &clips).unwrap();
    let mut presenter = AudioPresenter {
        mixer: &mut m,
        clips: &clips,
        stats: &mut ledger.stats,
        expired: &mut ledger.expired,
        receipts: &mut ledger.receipts,
        duplicates: &ledger.duplicates,
    };
    let _second = presenter.admit(Action::AdmitConfirmed, &cue).unwrap();
    assert_eq!(ledger.snapshot().duplicate_starts, 0);
    m.render_mock_pcm(&mut [0.; 256]);
    assert_eq!(ledger.snapshot().duplicate_starts, 1);
    assert_eq!(m.causal_snapshot().rollback.duplicate_starts, 1);
}

#[cfg(test)]
#[test]
fn reset_stops_bound_voices_and_allows_reusing_the_same_tick() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mut clips = Assets::default();
    let clip = nara_asset::allocate_anonymous_handle().unwrap();
    clips.insert(
        clip,
        AudioClip::from_mono_f32(48000, &[0.25; 4096]).unwrap(),
    );
    let key = AudioCueKey {
        sim_tick: 1,
        source: AudioSourceId(1),
        cue: CueId(1),
    };
    let cue = AudioCueIntent::new(key, clip, AudioConfirmationPolicy::ConfirmedOnly);
    let mut ledger = AudioRollbackReconciler::default();
    for _ in 0..2 {
        ledger.begin_replay_batch(1, 1, 0).unwrap();
        ledger
            .record_tick_cues(1, std::slice::from_ref(&cue))
            .unwrap();
        ledger.finish_replay_batch(&mut mixer, &clips).unwrap();
        ledger.settle_confirmed(1, &mut mixer, &clips).unwrap();
        mixer.render_mock_pcm(&mut [0.; 256]);
        assert_eq!(ledger.physical_starts(key), 1);
        assert_eq!(mixer.voice_totals().voices.physical, 1);
        ledger.begin_replay_batch(2, 2, 1).unwrap();
        ledger.reset(&mut mixer);
        assert_eq!(mixer.voice_totals().voices.physical, 0);
        assert_eq!(ledger.physical_starts(key), 0);
        assert_eq!(ledger.state(key), None);
        assert_eq!(ledger.snapshot(), AudioRollbackSnapshot::default());
        assert_eq!(mixer.causal_snapshot().rollback, ledger.snapshot());
    }
}
