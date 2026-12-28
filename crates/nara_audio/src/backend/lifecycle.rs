use crate::{AudioClip, AudioContextState, AudioEpoch, AudioMixer, MusicDirector};
use nara_app::{
    AudioLifecycleFact as Fact, AudioOutputPhase as Phase, AudioRecoveryReceipt as Receipt,
    PlatformLifecycleBridge as Bridge, RealTime,
};
use nara_asset::Assets;
use nara_ecs::{Res, ResMut};
#[derive(Default)]
pub(crate) struct Lifecycle {
    sequence: u64,
    last: Option<Fact>,
    receipt: Option<Receipt>,
    pending: Option<Fact>,
    serial: u64,
}
impl AudioMixer {
    pub fn audio_epoch(&self) -> AudioEpoch {
        self.render_control().epoch()
    }
    fn output_phase(&self) -> Phase {
        if self.device_error().is_some() {
            return Phase::Failed;
        }
        if !self.backend.waiting() {
            return Phase::Running;
        }
        match self.backend_diagnostics().context_state {
            Some(AudioContextState::Interrupted) => Phase::Interrupted,
            _ => Phase::AwaitingGesture,
        }
    }
    /// Drain only the audio mailbox. Leave platform facts for the host lifecycle owner.
    pub fn service_audio_lifecycle(&mut self, bridge: &mut Bridge) {
        if let Some(r) = self.lifecycle.receipt
            && bridge.complete_recovery(r).is_err()
        {
            return;
        }
        self.lifecycle.receipt = None;
        if let Some(f) = self.lifecycle.pending
            && bridge.push_audio(f).is_err()
        {
            return;
        }
        self.lifecycle.pending = None;
        while let Some(request) = bridge.pop_recovery() {
            let valid = request.source_epoch == self.audio_epoch()
                && request.request_serial.get() > self.lifecycle.serial;
            if valid {
                self.lifecycle.serial = request.request_serial.get();
                if self.backend.waiting() {
                    self.backend.recover_web();
                }
                // An already running sink needs no rebuild. Preserve the host's
                // explicit emergency mute independently of device health.
            }
            let phase = if valid {
                self.output_phase()
            } else {
                Phase::Failed
            };
            let receipt = Receipt {
                request_serial: request.request_serial,
                source_epoch: request.source_epoch,
                output_epoch: (valid && phase != Phase::Failed).then(|| self.audio_epoch()),
                phase,
            };
            if bridge.complete_recovery(receipt).is_err() {
                self.lifecycle.receipt = Some(receipt);
                break;
            }
        }
        let epoch = self.audio_epoch();
        let phase = self.output_phase();
        if self
            .lifecycle
            .last
            .is_none_or(|f| f.phase != phase || f.epoch != epoch)
        {
            self.lifecycle.sequence += 1;
            let fact = Fact {
                sequence: self.lifecycle.sequence,
                epoch,
                phase,
            };
            self.lifecycle.last = Some(fact);
            if bridge.push_audio(fact).is_err() {
                self.lifecycle.pending = Some(fact);
            }
        }
    }
}
pub(crate) fn update_output(
    mut mixer: ResMut<AudioMixer>,
    mut bridge: ResMut<Bridge>,
    time: Res<RealTime>,
    clips: Res<Assets<AudioClip>>,
    mut director: Option<ResMut<MusicDirector>>,
) {
    mixer.service_audio_lifecycle(&mut bridge);
    let mut intents = std::mem::take(&mut mixer.intents);
    let now = mixer.backend.now_ms();
    intents.update(
        if now == 0 {
            time.elapsed.as_millis() as u64
        } else {
            now
        },
        !mixer.backend.waiting(),
        &mut mixer,
        &clips,
        director.as_deref_mut(),
    );
    mixer.intents = intents;
}
