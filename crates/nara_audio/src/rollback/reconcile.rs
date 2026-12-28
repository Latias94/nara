use super::{AudioRollbackError as Error, *};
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
        };
        let result = match through {
            Some(tick) => self.core.settle_confirmed(tick, &mut presenter),
            None => self.core.finish_replay_batch(&mut presenter),
        };
        self.stats.confirmed_tick = self.core.confirmed_tick();
        self.stats.pending = self.core.pending() as u32;
        mixer.rollback = self.stats;
        result.map_err(Error::from)
    }
}
struct AudioPresenter<'a> {
    mixer: &'a mut AudioMixer,
    clips: &'a Assets<AudioClip>,
    stats: &'a mut AudioRollbackSnapshot,
}
impl CuePresenter<AudioCueIntent, OneShot> for AudioPresenter<'_> {
    type Error = Error;
    fn admit(&mut self, _: Action, intent: &AudioCueIntent) -> Result<OneShot, Error> {
        let clip = self.clips.get(intent.clip).ok_or(Error::NotResident)?;
        let shot = self.mixer.play_one_shot_with(
            clip,
            OneShotOptions::default()
                .with_bus(intent.bus.clone())
                .with_priority(intent.priority),
        )?;
        self.mixer.annotate_cue(intent.key);
        Ok(shot)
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
