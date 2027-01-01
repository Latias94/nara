use std::{fmt, time::Duration};

use kira::sound::{PlaybackState as KiraPlaybackState, static_sound::StaticSoundHandle};
use nara_asset::{Assets, Handle};
use nara_ecs::Component;

use crate::{
    AudioBusId, AudioClip, AudioError, AudioMixer, PlaybackState,
    mixer::{RoutedVoice, VoiceActivity, VoiceSettings, validate_pitch, validate_volume},
};

/// Controls a single play of a clip. Jitter is an additive half-width about the base value.
/// Variation is sampled from the mixer's deterministic random sequence, then clamped to the
/// supported volume and pitch ranges. Larger priorities can replace lower-priority clips.
#[derive(Clone, Debug, PartialEq)]
pub struct OneShotOptions {
    pub volume: f32,
    pub pitch: f32,
    pub pan: f32,
    pub bus: AudioBusId,
    pub pitch_jitter: f32,
    pub volume_jitter: f32,
    pub priority: u8,
}

impl Default for OneShotOptions {
    fn default() -> Self {
        Self {
            volume: 1.0,
            pitch: 1.0,
            pan: 0.0,
            bus: AudioBusId::SFX,
            pitch_jitter: 0.0,
            volume_jitter: 0.0,
            priority: 0,
        }
    }
}

impl OneShotOptions {
    #[must_use]
    pub fn with_volume(mut self, volume: f32) -> Self {
        self.volume = volume;
        self
    }

    #[must_use]
    pub fn with_pitch(mut self, pitch: f32) -> Self {
        self.pitch = pitch;
        self
    }

    #[must_use]
    pub fn with_pan(mut self, pan: f32) -> Self {
        self.pan = pan;
        self
    }

    #[must_use]
    pub fn with_bus(mut self, bus: impl Into<AudioBusId>) -> Self {
        self.bus = bus.into();
        self
    }

    #[must_use]
    pub fn with_pitch_jitter(mut self, jitter: f32) -> Self {
        self.pitch_jitter = jitter;
        self
    }

    #[must_use]
    pub fn with_volume_jitter(mut self, jitter: f32) -> Self {
        self.volume_jitter = jitter;
        self
    }

    #[must_use]
    pub fn with_priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }
}

/// A deterministic collection of variations of the same sound cue.
#[derive(Component, Clone, Debug)]
pub struct AudioClipBank {
    pub clips: Vec<Handle<AudioClip>>,
    pub pitch_range: (f32, f32),
    pub volume_range: (f32, f32),
    pub bus: AudioBusId,
    /// Minimum gameplay seconds between successful starts. Zero disables the cooldown.
    pub cooldown_secs: f32,
    /// Concurrent bank voices, including paused sounds. Zero silences this bank.
    pub max_polyphony: Option<u32>,
    last_start: Option<Duration>,
    voices: Vec<VoiceActivity>,
    reservations: Vec<(DeferredShot, Selection)>,
    cursor: usize,
    missing_probe: Option<usize>,
    previous: Option<Handle<AudioClip>>,
    random: AudioRandom,
}

impl Default for AudioClipBank {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

#[derive(Clone, Debug)]
struct Selection {
    next: usize,
    clip: Handle<AudioClip>,
    random: AudioRandom,
    options: OneShotOptions,
}
impl AudioClipBank {
    #[must_use]
    pub fn new(clips: impl Into<Vec<Handle<AudioClip>>>) -> Self {
        Self {
            clips: clips.into(),
            pitch_range: (1.0, 1.0),
            volume_range: (1.0, 1.0),
            bus: AudioBusId::SFX,
            cooldown_secs: 0.0,
            max_polyphony: None,
            last_start: None,
            voices: Vec::new(),
            reservations: Vec::new(),
            cursor: 0,
            missing_probe: None,
            previous: None,
            random: AudioRandom::default(),
        }
    }

    #[must_use]
    pub fn with_pitch_range(mut self, min: f32, max: f32) -> Self {
        self.pitch_range = (min, max);
        self
    }

    #[must_use]
    pub fn with_volume_range(mut self, min: f32, max: f32) -> Self {
        self.volume_range = (min, max);
        self
    }

    #[must_use]
    pub fn with_bus(mut self, bus: impl Into<AudioBusId>) -> Self {
        self.bus = bus.into();
        self
    }

    /// Uses the plugin's fixed gameplay clock, or the elapsed time supplied through
    /// [`AudioMixer::advance_mock`] or [`AudioMixer::advance_logical`] for manual hosts.
    #[must_use]
    pub fn with_cooldown_secs(mut self, seconds: f32) -> Self {
        self.cooldown_secs = seconds;
        self
    }

    #[must_use]
    pub fn with_max_polyphony(mut self, voices: u32) -> Self {
        self.max_polyphony = Some(voices);
        self
    }

    /// Returns `Ok(None)` for a throttled cue, empty bank or nonresident clip. Only a
    /// successful start consumes a slot or starts the cooldown. Throttling preserves selection.
    pub fn play_one_shot(
        &mut self,
        mixer: &mut AudioMixer,
        clips: &Assets<AudioClip>,
    ) -> Result<Option<OneShot>, AudioError> {
        if !self.cooldown_secs.is_finite() || self.cooldown_secs < 0.0 {
            return Err(AudioError::InvalidVariation);
        }
        self.settle_reservations();
        if self.cooldown_secs != 0.0 {
            if !self.reservations.is_empty() {
                mixer.rejected(&self.bus, crate::VoiceDecisionReason::Cooldown);
                return Ok(None);
            }
            if let Some(last) = self.last_start
                && let Some(elapsed) = mixer.cue_time.checked_sub(last)
                && elapsed.as_secs_f32() < self.cooldown_secs
            {
                mixer.rejected(&self.bus, crate::VoiceDecisionReason::Cooldown);
                return Ok(None);
            }
        }
        if let Some(limit) = self.max_polyphony {
            self.voices.retain(VoiceActivity::active);
            if self.voices.len() + self.reservations.len() >= limit as usize {
                mixer.rejected(&self.bus, crate::VoiceDecisionReason::EmitterLimit);
                return Ok(None);
            }
        }
        // A miss scans onward on the next probe without committing the
        // round-robin cursor, previous selection or random stream.
        let Some(choice) = self.prepare(self.missing_probe)? else {
            mixer.rejected(&self.bus, crate::VoiceDecisionReason::AssetNotResident);
            return Ok(None);
        };
        let Some(clip) = clips.get(choice.clip) else {
            self.missing_probe = Some(choice.next);
            mixer.rejected(&self.bus, crate::VoiceDecisionReason::AssetNotResident);
            return Ok(None);
        };
        let shot = mixer.play_one_shot_with(clip, choice.options.clone())?;
        if let Shot::Pending(pending) = &shot.0 {
            self.missing_probe = None;
            self.reservations.push((pending.clone(), choice));
            return Ok(Some(shot));
        }
        self.commit(&choice);
        if self.cooldown_secs > 0.0 {
            self.last_start = Some(mixer.cue_time);
        }
        if self.max_polyphony.is_some()
            && let Some(v) = shot.activity()
        {
            self.voices.push(v);
        }
        Ok(Some(shot))
    }

    /// Selects the next clip in round-robin order, skipping duplicate entries of the previous
    /// handle if another clip is available. The returned options contain the sampled settings.
    /// Selection alone does not start playback or apply bank playback limits.
    pub fn select(&mut self) -> Result<Option<(Handle<AudioClip>, OneShotOptions)>, AudioError> {
        self.settle_reservations();
        let Some(choice) = self.prepare(None)? else {
            return Ok(None);
        };
        self.commit(&choice);
        Ok(Some((choice.clip, choice.options)))
    }
    fn settle_reservations(&mut self) {
        // A later shot may be cancelled before the first one is realized.
        self.reservations.retain(|(p, _)| !p.cancelled());
        while self.reservations.first().is_some_and(|(p, _)| !p.waiting()) {
            let (pending, choice) = self.reservations.remove(0);
            if let Some((shot, at)) = pending.0.playing.get()
                && !pending.cancelled()
            {
                self.commit(&choice);
                if self.cooldown_secs > 0. {
                    self.last_start = Some(*at);
                }
                if self.max_polyphony.is_some()
                    && let Some(activity) = shot.activity()
                {
                    self.voices.push(activity);
                }
            }
        }
    }
    fn commit(&mut self, choice: &Selection) {
        self.previous = Some(choice.clip);
        self.cursor = choice.next;
        self.random = choice.random.clone();
        self.missing_probe = None;
    }
    fn prepare(&self, probe: Option<usize>) -> Result<Option<Selection>, AudioError> {
        let len = self.clips.len();
        if len == 0 {
            return Ok(None);
        }
        let (min_pitch, max_pitch) = self.pitch_range;
        let (min_volume, max_volume) = self.volume_range;
        validate_pitch(min_pitch)?;
        validate_pitch(max_pitch)?;
        validate_volume(min_volume)?;
        validate_volume(max_volume)?;
        if min_pitch > max_pitch || min_volume > max_volume {
            return Err(AudioError::InvalidVariation);
        }
        // Provisional choices preserve round robin without consuming the bank on failure.
        let pending = self.reservations.last().map(|(_, choice)| choice);
        let start = probe.unwrap_or_else(|| pending.map_or(self.cursor, |p| p.next)) % len;
        let previous = pending.map(|p| p.clip).or(self.previous);
        let index = (start..len)
            .chain(0..start)
            .find(|&index| Some(self.clips[index]) != previous)
            .unwrap_or(start);
        let clip = self.clips[index];
        let mut random = pending.map_or(&self.random, |p| &p.random).clone();
        let options = OneShotOptions {
            pitch: random.between(min_pitch, max_pitch),
            volume: random.between(min_volume, max_volume),
            bus: self.bus.clone(),
            ..Default::default()
        };
        Ok(Some(Selection {
            next: index + 1,
            clip,
            random,
            options,
        }))
    }
}

/// Observes a one-shot. Dropping it leaves the sound playing on its bus.
pub struct OneShot(Shot);
enum Shot {
    Active(Box<RoutedVoice<StaticSoundHandle>>),
    Pending(DeferredShot),
}
#[derive(Clone, Default)]
pub(crate) struct DeferredShot(std::sync::Arc<DeferredAdmission>);
#[derive(Default)]
struct DeferredAdmission {
    playing: std::sync::OnceLock<(OneShot, Duration)>,
    gate: std::sync::Arc<nara_app::CueStartGate>,
    stopped: std::sync::atomic::AtomicBool,
    expired: std::sync::atomic::AtomicBool,
    receipt: std::sync::OnceLock<crate::rollback::StartReceipt>,
}
impl fmt::Debug for DeferredShot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeferredShot")
            .field("waiting", &self.waiting())
            .finish()
    }
}
impl DeferredShot {
    pub(crate) fn gate(&self) -> std::sync::Arc<nara_app::CueStartGate> {
        self.0.gate.clone()
    }
    fn stopped(&self) -> bool {
        self.0.stopped.load(std::sync::atomic::Ordering::Acquire)
    }
    fn cancelled(&self) -> bool {
        self.stopped() || self.0.gate.state() == nara_app::CueState::Cancelled
    }
    pub(crate) fn waiting(&self) -> bool {
        !self.stopped()
            && self.0.playing.get().is_none()
            && self.0.gate.state() == nara_app::CueState::Admitted
    }
    pub(crate) fn realize(&self, shot: OneShot, at: Duration) {
        if let Some(receipt) = self.0.receipt.get() {
            shot.on_start(receipt.clone());
        }
        if let Err((duplicate, _)) = self.0.playing.set((shot, at)) {
            duplicate.stop();
        }
        if self.stopped() {
            self.cancel();
        }
    }
    pub(crate) fn expire(&self) {
        self.0
            .expired
            .store(true, std::sync::atomic::Ordering::Release);
        self.cancel();
    }
    pub(crate) fn cancel(&self) {
        let _ = self.0.gate.try_cancel();
        self.0
            .stopped
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some((shot, _)) = self.0.playing.get() {
            shot.stop();
        }
    }
}

impl fmt::Debug for OneShot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OneShot")
            .field("state", &self.state())
            .field("position", &self.position())
            .finish_non_exhaustive()
    }
}

impl OneShot {
    pub(crate) fn expired(&self) -> bool {
        matches!(&self.0, Shot::Pending(p) if p.0.expired.load(std::sync::atomic::Ordering::Acquire))
    }
    pub(crate) fn gate(&self) -> std::sync::Arc<nara_app::CueStartGate> {
        match &self.0 {
            Shot::Active(v) => v.gate(),
            Shot::Pending(p) => p.gate(),
        }
    }
    pub(crate) fn on_start(&self, receipt: crate::rollback::StartReceipt) {
        match &self.0 {
            Shot::Active(v) => v.on_start(receipt),
            Shot::Pending(p) => {
                let _ = p.0.receipt.set(receipt);
            }
        }
    }
    fn activity(&self) -> Option<VoiceActivity> {
        match &self.0 {
            Shot::Active(v) => Some(v.activity()),
            Shot::Pending(_) => None,
        }
    }
    pub(crate) fn reconcile(&self, envelope: Option<(u32, u32)>) {
        match &self.0 {
            Shot::Active(v) => v.reconcile(envelope),
            Shot::Pending(p) => {
                if let Some((shot, _)) = p.0.playing.get() {
                    shot.reconcile(envelope);
                }
            }
        }
    }
    pub(crate) fn live(&self) -> bool {
        match &self.0 {
            Shot::Active(v) => v.current(),
            Shot::Pending(_) => matches!(
                self.state(),
                PlaybackState::WaitingForClip | PlaybackState::Playing | PlaybackState::Paused
            ),
        }
    }
    /// Stops this voice and immediately releases its mixer and bank slots.
    pub fn stop(&self) {
        match &self.0 {
            Shot::Active(v) => v.stop(),
            Shot::Pending(p) => p.cancel(),
        }
    }

    #[must_use]
    pub fn state(&self) -> PlaybackState {
        let voice = match &self.0 {
            Shot::Active(v) => v,
            Shot::Pending(p) => {
                return if p.stopped() {
                    PlaybackState::Stopped
                } else {
                    p.0.playing
                        .get()
                        .map_or(PlaybackState::WaitingForClip, |(s, _)| s.state())
                };
            }
        };
        match voice.lifecycle_state() {
            crate::mixer::voice::VoiceLifecycle::Stopped => PlaybackState::Stopped,
            crate::mixer::voice::VoiceLifecycle::Finished => PlaybackState::Finished,
            crate::mixer::voice::VoiceLifecycle::Active => {
                if !voice.is_cancelling() && voice.handle.state() == KiraPlaybackState::Stopped {
                    PlaybackState::Finished
                } else if voice.is_paused() {
                    PlaybackState::Paused
                } else {
                    PlaybackState::Playing
                }
            }
        }
    }

    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.state() == PlaybackState::Playing
    }

    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.state() == PlaybackState::Paused
    }

    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.state() == PlaybackState::Finished
    }

    /// Returns the last published playback position on the audio clock.
    #[must_use]
    pub fn position(&self) -> Duration {
        match &self.0 {
            Shot::Active(v) => Duration::from_secs_f64(v.handle.position()),
            Shot::Pending(p) => {
                p.0.playing
                    .get()
                    .map_or(Duration::ZERO, |(s, _)| s.position())
            }
        }
    }
}

impl AudioMixer {
    fn start_one_shot(
        &mut self,
        clip: &AudioClip,
        bus: &AudioBusId,
        settings: VoiceSettings,
    ) -> Result<OneShot, AudioError> {
        if self.backend.waiting() {
            let pending = DeferredShot::default();
            let now = self.backend.now_ms();
            if !self
                .intents
                .defer(clip, bus, settings, pending.clone(), now)
            {
                self.rejected(bus, crate::VoiceDecisionReason::EmitterLimit);
                return Err(AudioError::SoundCapacity(bus.clone()));
            }
            self.record_decision(
                bus,
                crate::VoiceDecisionReason::PendingGesture,
                settings.source,
                crate::VoiceAdmissionOutcome::Deferred,
                settings.priority,
                settings.gain,
            );
            return Ok(OneShot(Shot::Pending(pending)));
        }
        self.start_sound(clip, bus, settings)
            .map(|v| OneShot(Shot::Active(Box::new(v))))
    }
    pub(crate) fn realize_shot(
        &mut self,
        clip: &AudioClip,
        bus: &AudioBusId,
        settings: VoiceSettings,
        pending: &DeferredShot,
    ) -> Result<OneShot, AudioError> {
        self.start_gated_sound(clip, bus, settings, pending.gate())
            .map(|v| OneShot(Shot::Active(Box::new(v))))
    }
    /// Starts a non-looping clip immediately at normal volume and pitch.
    pub fn play_one_shot(
        &mut self,
        clip: &AudioClip,
        bus: &AudioBusId,
    ) -> Result<OneShot, AudioError> {
        self.start_one_shot(clip, bus, VoiceSettings::default())
    }

    /// Plays a clip with variation and priority. On a full bus, the oldest voice among the
    /// lowest strictly lower priority is replaced. Streams keep their reserved slots.
    pub fn play_one_shot_with(
        &mut self,
        clip: &AudioClip,
        options: OneShotOptions,
    ) -> Result<OneShot, AudioError> {
        validate_volume(options.volume)?;
        validate_pitch(options.pitch)?;
        if !(-1.0..=1.0).contains(&options.pan) {
            return Err(AudioError::InvalidPan);
        }
        if !options.pitch_jitter.is_finite()
            || options.pitch_jitter < 0.0
            || !options.volume_jitter.is_finite()
            || options.volume_jitter < 0.0
        {
            return Err(AudioError::InvalidVariation);
        }
        let mut random = self.random.clone();
        let pitch = options.pitch + random.between(-1.0, 1.0) * options.pitch_jitter;
        let gain = options.volume + random.between(-1.0, 1.0) * options.volume_jitter;
        self.start_one_shot(
            clip,
            &options.bus,
            VoiceSettings {
                gain: gain.clamp(0.0, 2.0),
                pitch: pitch.clamp(0.25, 4.0),
                pan: options.pan,
                priority: options.priority,
                ..VoiceSettings::default()
            },
        )
        .inspect(|_| self.random = random)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct AudioRandom(u64);

impl AudioRandom {
    fn between(&mut self, min: f32, max: f32) -> f32 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = self.0;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let fraction = ((bits ^ (bits >> 31)) >> 40) as f32 / 16_777_216.0;
        min + (max - min) * fraction
    }
}

#[test]
fn pending_bank_probes_past_misses_and_commits_only_uncancelled_starts() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mut clips = Assets::default();
    let handles =
        std::array::from_fn::<_, 3, _>(|_| nara_asset::allocate_anonymous_handle().unwrap());
    let clip = AudioClip::from_mono_f32(48000, &[0.2; 128]).unwrap();
    clips.insert(handles[2], clip.clone());
    let mut bank = AudioClipBank::new(handles);
    let pending = DeferredShot::default();
    bank.reservations
        .push((pending.clone(), bank.prepare(None).unwrap().unwrap()));
    bank.cooldown_secs = f32::NAN;
    assert!(matches!(
        bank.play_one_shot(&mut mixer, &clips),
        Err(AudioError::InvalidVariation)
    ));
    bank.cooldown_secs = 0.;
    assert!(bank.play_one_shot(&mut mixer, &clips).unwrap().is_none());
    assert!(bank.play_one_shot(&mut mixer, &clips).unwrap().is_some());
    pending.realize(
        mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap(),
        Duration::ZERO,
    );
    pending.cancel();
    bank.settle_reservations();
    assert_eq!(bank.previous, Some(handles[2]));
    let next = DeferredShot::default();
    bank.reservations
        .push((next.clone(), bank.prepare(None).unwrap().unwrap()));
    next.realize(
        mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap(),
        Duration::ZERO,
    );
    bank.settle_reservations();
    assert_eq!(bank.previous, Some(handles[0]));
    assert_eq!(bank.last_start, None);
}
