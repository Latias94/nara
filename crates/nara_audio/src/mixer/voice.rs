use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

use kira::{
    Frame, Tween,
    effect::Effect,
    info::Info,
    sound::{Sound, SoundData},
};

use crate::{
    FilterMode,
    dsp::{FilterBuilder, FilterHandle},
    spatial::OcclusionLowPass,
};

use super::{
    SpatialSendLevels, VoiceError,
    sends::{VoiceSendBus, VoiceSendControl, VoiceSendTap},
};

/// Selects the schedule and playback clock for an ECS audio player.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, nara_reflect::SchemaValue)]
pub enum AudioClockMode {
    #[default]
    #[schema(discriminant = 0)]
    Gameplay,
    #[schema(discriminant = 1)]
    Realtime,
}

#[derive(Default)]
pub(super) struct ClockGate {
    gameplay_paused: AtomicBool,
    pub(super) media: AtomicU8,
}

impl ClockGate {
    pub(super) fn pause_gameplay(&self, paused: bool) {
        self.gameplay_paused.store(paused, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub(super) struct PauseGate {
    mixer: Arc<AtomicBool>,
    clock: Arc<ClockGate>,
    local: Arc<AtomicBool>,
    inherited: Arc<AtomicBool>,
    pub(super) media_bus: Arc<AtomicBool>,
}

impl PauseGate {
    pub(super) fn new(
        mixer: Arc<AtomicBool>,
        clock: Arc<ClockGate>,
        parent: Option<&Self>,
    ) -> Self {
        Self {
            mixer,
            clock,
            local: Arc::default(),
            media_bus: Arc::default(),
            inherited: Arc::new(AtomicBool::new(parent.is_some_and(Self::path_paused))),
        }
    }
    pub(super) fn path_paused(&self) -> bool {
        self.local_paused() || self.inherited.load(Ordering::Relaxed)
    }
    pub(super) fn local_paused(&self) -> bool {
        self.local.load(Ordering::Relaxed)
    }
    pub(super) fn set_inherited(&self, value: bool) {
        self.inherited.store(value, Ordering::Relaxed);
    }
    pub(super) fn set_local(&self, paused: bool) {
        self.local.store(paused, Ordering::Relaxed);
    }

    fn media_policy(&self) -> u8 {
        if self.media_bus.load(Ordering::Relaxed) {
            self.clock.media.load(Ordering::Relaxed)
        } else {
            nara_app::MediaPolicy::Keep as u8
        }
    }
    pub(super) fn media_paused(&self) -> bool {
        self.media_policy() == nara_app::MediaPolicy::Pause as u8
    }
    pub(super) fn is_paused(&self) -> bool {
        self.mixer.load(Ordering::Relaxed) || self.path_paused() || self.media_paused()
    }
}

#[derive(Clone, Copy, Default)]
pub(in crate::mixer) struct VoiceConfig {
    pub(in crate::mixer) priority: Option<u8>,
    pub(super) stream: bool,
    pub(super) stems: usize,
    pub(super) gain: Option<f32>,
    pub(super) source: Option<crate::AudioSourceKey>,
    pub(super) fallback: Option<crate::VoiceAdmissionOutcome>,
    pub(super) promotion: bool,
    pub(in crate::mixer) clock_mode: Option<AudioClockMode>,
    pub(in crate::mixer) occlusion: Option<OcclusionLowPass>,
    pub(in crate::mixer) spatial_sends: Option<SpatialSendLevels>,
}

const ACTIVE: u8 = 0;
const FINISHED: u8 = 1;
const STOLEN: u8 = 2;
const CANCELLED: u8 = 3;

pub(super) struct VoiceStatus {
    generation: std::sync::atomic::AtomicU32,
    gate: Arc<nara_app::CueStartGate>,
    fatal: Arc<AtomicBool>,
    receipt: std::sync::OnceLock<crate::rollback::StartReceipt>,
    reported: AtomicBool,
    pub(super) retired: AtomicBool,
    decoder: std::sync::OnceLock<Weak<()>>,
    state: AtomicU8,
    cancelling: AtomicBool,
    priority: AtomicU8,
    realtime: AtomicBool,
    fade_paused: AtomicBool,
    use_virtual_pause: bool,
}

impl VoiceStatus {
    fn report_start(&self) {
        if let Some(r) = self.receipt.get()
            && !self.reported.swap(true, Ordering::AcqRel)
        {
            r.record();
        }
    }
    pub(super) fn decoder_resident(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
            || self.decoder.get().is_some_and(|d| d.strong_count() != 0)
    }
    pub(super) fn active(&self) -> bool {
        self.state.load(Ordering::Acquire) == ACTIVE
    }

    pub(super) fn priority(&self) -> u8 {
        self.priority.load(Ordering::Relaxed)
    }
    pub(super) fn steal(&self) {
        self.end(STOLEN);
    }
    fn end(&self, state: u8) {
        let _ = self.gate.try_cancel();
        let _ = self
            .state
            .compare_exchange(ACTIVE, state, Ordering::Release, Ordering::Relaxed);
    }

    fn is_paused(&self, pause_gate: &PauseGate) -> bool {
        self.fade_paused.load(Ordering::Relaxed)
            || pause_gate.is_paused()
            || (self.use_virtual_pause
                && !self.realtime.load(Ordering::Relaxed)
                && pause_gate.clock.gameplay_paused.load(Ordering::Relaxed))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct VoiceActivity(Weak<VoiceStatus>);

impl VoiceActivity {
    pub(super) fn resident(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|s| !s.retired.load(Ordering::Acquire))
    }
    pub(crate) fn active(&self) -> bool {
        self.0.upgrade().is_some_and(|status| status.active())
    }
}

struct PendingSend {
    bus: VoiceSendBus,
    writer: crate::sync_cell::SyncCell<rtrb::Producer<Box<VoiceSendTap>>>,
}

type CorrectionWriter = kira::command::CommandWriter<Option<(u32, u32)>>;

pub(crate) struct RoutedVoice<H> {
    pub(crate) handle: H,
    reconcile: std::sync::Mutex<CorrectionWriter>,
    id: crate::VoiceId,
    pause_gate: PauseGate,
    status: Arc<VoiceStatus>,
    filter: Option<FilterHandle>,
    pending_send: Option<PendingSend>,
    send_control: Option<VoiceSendControl>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VoiceLifecycle {
    Active,
    Finished,
    Stopped,
}

impl<H> RoutedVoice<H> {
    pub(crate) fn quarantine(&self) {
        self.status.fatal.store(true, Ordering::Release);
        self.stop();
    }
    pub(crate) fn gate(&self) -> Arc<nara_app::CueStartGate> {
        self.status.gate.clone()
    }
    pub(crate) fn reconcile(&self, envelope: Option<(u32, u32)>) {
        self.status
            .cancelling
            .store(envelope.is_some(), Ordering::Release);
        match self.reconcile.lock() {
            Ok(mut writer) => writer.write(envelope),
            Err(_) => self.quarantine(),
        }
    }
    pub(crate) fn on_start(&self, receipt: crate::rollback::StartReceipt) {
        let _ = self.status.receipt.set(receipt);
        if self.status.gate.state() == nara_app::CueState::Started {
            self.status.report_start();
        }
    }
    pub(crate) fn track_decoder(&self, lease: Weak<()>) {
        let _ = self.status.decoder.set(lease);
    }
    pub(crate) fn activity(&self) -> VoiceActivity {
        VoiceActivity(Arc::downgrade(&self.status))
    }

    pub(crate) fn stop(&self) {
        if self.current() {
            self.status.end(CANCELLED);
        }
    }

    pub(crate) fn current(&self) -> bool {
        self.id.generation == self.status.generation.load(Ordering::Acquire) && self.status.active()
    }
    pub(crate) fn is_paused(&self) -> bool {
        self.status.is_paused(&self.pause_gate)
    }

    pub(crate) fn was_stolen(&self) -> bool {
        self.status.state.load(Ordering::Acquire) >= STOLEN
    }

    pub(crate) fn is_cancelling(&self) -> bool {
        self.status.cancelling.load(Ordering::Acquire)
    }

    pub(crate) fn lifecycle_state(&self) -> VoiceLifecycle {
        match self.status.state.load(Ordering::Acquire) {
            ACTIVE => VoiceLifecycle::Active,
            FINISHED => VoiceLifecycle::Finished,
            _ => VoiceLifecycle::Stopped,
        }
    }

    pub(crate) fn release(&self) {
        self.status.end(FINISHED);
    }

    // Pausing Kira directly would replace its stop tween. Freeze its clock instead.
    pub(crate) fn pause_fade(&self, paused: bool) {
        self.status.fade_paused.store(paused, Ordering::Relaxed);
    }

    pub(crate) fn set_priority(&self, priority: u8) {
        self.status.priority.store(priority, Ordering::Relaxed);
    }

    pub(crate) fn set_clock_mode(&self, mode: AudioClockMode) {
        self.status
            .realtime
            .store(mode == AudioClockMode::Realtime, Ordering::Relaxed);
    }

    pub(crate) fn set_occlusion(&mut self, low_pass: OcclusionLowPass, fade: Tween) {
        if let Some(filter) = &mut self.filter {
            filter.set_cutoff(low_pass.cutoff_hz, fade);
            filter.set_mix(f32::from(low_pass.enabled), fade);
        }
    }

    pub(crate) fn has_spatial_send_tap(&self) -> bool {
        self.send_control.is_some()
    }

    /// Returns whether the levels were accepted. Budget pressure leaves the voice dry while the
    /// player retains its last submitted levels and retries the new levels on its next update.
    pub(crate) fn set_spatial_sends(&mut self, levels: SpatialSendLevels) -> bool {
        if !self.current() || self.status.retired.load(Ordering::Acquire) {
            return false;
        }
        if let Some(control) = &mut self.send_control {
            control.write(levels);
        } else if has_wet_send(&levels) {
            let Some(pending) = &mut self.pending_send else {
                return true;
            };
            // This voice has already started dry. Its first wet update ramps in normally.
            let Some((mut control, tap)) = pending.bus.voice(SpatialSendLevels::default()) else {
                return false;
            };
            control.write(levels);
            // Consume the sole writer. The tap travels back with the retired sound even
            // when it never rendered a block.
            if pending.writer.get_mut().push(tap).is_err() {
                return false;
            }
            self.pending_send = None;
            self.send_control = Some(control);
        }
        true
    }
}

fn has_wet_send(levels: &SpatialSendLevels) -> bool {
    levels.iter().any(|send| send.level > 0.0)
}

pub(super) struct VoiceSlots {
    pub(super) pause_gate: PauseGate,
    pub(super) audible: Arc<AtomicBool>,
    pool: super::admission::SharedPool,
    control: super::RenderControl,
    bus: usize,

    send_bus: Option<VoiceSendBus>,
}

impl VoiceSlots {
    pub(super) fn new(
        control: super::RenderControl,
        pool: super::admission::SharedPool,
        bus: usize,
        pause_gate: PauseGate,
        audible: bool,
        send_bus: Option<VoiceSendBus>,
    ) -> Self {
        Self {
            pause_gate,
            audible: Arc::new(AtomicBool::new(audible)),
            pool,
            control,
            bus,

            send_bus,
        }
    }

    #[cfg(test)]
    pub(super) fn play<D: SoundData>(
        &mut self,
        data: D,
        config: VoiceConfig,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.play_prepared(|| data, config)
    }
    pub(super) fn play_prepared<D: SoundData>(
        &mut self,
        prepare: impl FnOnce() -> D,
        config: VoiceConfig,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.play_gated(prepare, config, Arc::default())
    }
    pub(super) fn play_gated<D: SoundData>(
        &mut self,
        prepare: impl FnOnce() -> D,
        config: VoiceConfig,
        gate: Arc<nara_app::CueStartGate>,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        self.play_classified(prepare, config, gate, None, |_| {
            crate::VoiceDecisionReason::SoundPreparationFailed
        })
    }
    pub(super) fn play_classified<D: SoundData>(
        &mut self,
        prepare: impl FnOnce() -> D,
        config: VoiceConfig,
        gate: Arc<nara_app::CueStartGate>,
        lease: Option<Arc<()>>,
        classify: fn(&D::Error) -> crate::VoiceDecisionReason,
    ) -> Result<RoutedVoice<D::Handle>, VoiceError<D::Error>> {
        use crate::VoiceDecisionReason as Reason;
        self.control.reclaim()?;
        let (token, stamp, id) = {
            let mut control = self.control.control()?;
            let mut pool = self.control.lock(&self.pool)?;
            let mut decision = pool.request(self.bus, config, &control);
            pool.prepare(self.bus, config, &mut decision, lease.as_ref())
                .map_err(|reason| {
                    pool.reject(decision, reason, config);
                    VoiceError::SoundLimitReached
                })?;
            let id = control.reserve_slot().map_err(|_| {
                pool.reject(decision, Reason::CommandRingFull, config);
                VoiceError::SoundLimitReached
            })?;
            let token = pool.reserve().ok_or(VoiceError::SoundLimitReached)?;
            (token, control.stamp(0), id)
        };
        // Opening, seeking, first-packet decode and worker creation can all block.
        let (sound, handle) = match prepare().into_sound() {
            Ok(pair) => pair,
            Err(error) => {
                let control = self.control.control()?;
                let mut pool = self.control.lock(&self.pool)?;
                let decision = pool.request(self.bus, config, &control);
                pool.reject(decision, classify(&error), config);
                return Err(VoiceError::IntoSoundError(error));
            }
        };
        #[cfg(test)]
        if self
            .control
            .change_epoch_after_prepare
            .swap(false, Ordering::AcqRel)
        {
            self.control.epoch.fetch_add(1, Ordering::Release);
        }
        let status = Arc::new(VoiceStatus {
            generation: Default::default(),
            gate,
            fatal: self.control.fatal.clone(),
            receipt: Default::default(),
            reported: Default::default(),
            retired: Default::default(),
            decoder: Default::default(),
            state: AtomicU8::new(ACTIVE),
            cancelling: AtomicBool::new(false),
            priority: AtomicU8::new(config.priority.unwrap_or(u8::MAX)),
            realtime: AtomicBool::new(config.clock_mode == Some(AudioClockMode::Realtime)),
            fade_paused: AtomicBool::new(false),
            use_virtual_pause: config.clock_mode.is_some(),
        });
        // The player can gain an occlusion component after starting. Build its filter once.
        let (effect, filter) = config
            .occlusion
            .map(|low_pass| {
                FilterBuilder {
                    mode: FilterMode::LowPass,
                    cutoff: low_pass.cutoff_hz,
                    resonance: 0.0,
                    mix: f32::from(low_pass.enabled),
                }
                .build_occlusion()
            })
            .unzip();
        let send_bus = config.spatial_sends.and(self.send_bus.as_ref());
        let (send_control, send_tap) = send_bus
            .zip(config.spatial_sends.filter(has_wet_send))
            .and_then(|(bus, levels)| bus.voice(levels))
            .unzip();
        let (pending_send, pending_tap) = send_bus
            .filter(|_| send_tap.is_none())
            .map(|bus| {
                let (tx, rx) = rtrb::RingBuffer::new(1);
                (
                    PendingSend {
                        bus: bus.clone(),
                        writer: crate::sync_cell::SyncCell::new(tx),
                    },
                    rx,
                )
            })
            .unzip();
        let (reconcile, reader) = kira::command::command_writer_and_reader();
        let sound = RoutedSound {
            reader,
            correction: Default::default(),
            sound,
            effect,
            status: status.clone(),
            pause_gate: self.pause_gate.clone(),
            audible: self.audible.clone(),
            paused: false,
            release: 1.,
            pending_tap,
            send_tap,
        };
        // Declare prepared ownership before the guards. Every failed recheck drops
        // both guards before releasing the decoder or any DSP resources.
        let mut sound = crate::realtime::PreparedStart::new(self.bus, id, stamp, Box::new(sound));
        {
            let mut control = self.control.control()?;
            let mut pool = self.control.lock(&self.pool)?;
            let mut decision = pool.request(self.bus, config, &control);
            if control.stamp(0) != stamp || !pool.reserved(&token) {
                pool.reject(decision, Reason::StaleEpoch, config);
                return Err(super::AudioError::OutputChanged.into());
            }
            // Re-evaluate victims as render completion may have freed slots.
            let reservation = pool
                .prepare(self.bus, config, &mut decision, lease.as_ref())
                .map_err(|reason| {
                    pool.reject(decision, reason, config);
                    VoiceError::SoundLimitReached
                })?;
            control.routed(id, stamp, &mut sound).map_err(|_| {
                pool.reject(decision, Reason::CommandRingFull, config);
                VoiceError::SoundLimitReached
            })?;
            status.generation.store(id.generation, Ordering::Release);
            if let Some(lease) = &lease {
                pool.transfer_decoder(lease);
            }
            pool.commit(decision, config, id, status.clone(), reservation);
        }
        Ok(RoutedVoice {
            reconcile: std::sync::Mutex::new(reconcile),
            id,
            handle,
            pause_gate: self.pause_gate.clone(),
            status,
            filter,
            pending_send,
            send_control,
        })
    }
}

struct RoutedSound {
    reader: kira::command::CommandReader<Option<(u32, u32)>>,
    correction: crate::rollback::Correction,
    sound: Box<dyn Sound>,
    effect: Option<Box<dyn Effect>>,
    status: Arc<VoiceStatus>,
    pause_gate: PauseGate,
    audible: Arc<AtomicBool>,
    paused: bool,
    release: f32,
    pending_tap: Option<rtrb::Consumer<Box<VoiceSendTap>>>,
    send_tap: Option<Box<VoiceSendTap>>,
}

impl Sound for RoutedSound {
    fn finished(&self) -> bool {
        !self.status.active()
            && (self.status.state.load(Ordering::Relaxed) != STOLEN
                || self.status.gate.state() != nara_app::CueState::Started
                || self.release <= 0.)
    }
    fn on_start_processing(&mut self) {
        if let Some(update) = self.reader.read() {
            self.correction.set(update);
        }
        self.paused = self.status.is_paused(&self.pause_gate);
        self.sound.on_start_processing();
        if let Some(effect) = &mut self.effect {
            effect.on_start_processing();
        }
        if self.send_tap.is_none() && self.status.active() {
            // The control thread publishes at most one tap for this voice. Move it here so the
            // retirement queue returns it to the control thread with the sound.
            self.send_tap = self.pending_tap.as_mut().and_then(|rx| rx.pop().ok());
        }
        if let Some(tap) = &mut self.send_tap {
            tap.read_commands();
        }
    }

    fn process(&mut self, out: &mut [Frame], dt: f64, info: &Info) {
        if self.finished() {
            out.fill(Frame::ZERO);
            return;
        }

        if self.paused {
            // Apply immediate transport commands at the render boundary without advancing.
            self.sound.process(&mut [], dt, info);
            out.fill(Frame::ZERO);
        } else {
            if !out.is_empty() && self.status.gate.state() != nara_app::CueState::Started {
                if !self.status.gate.try_start() {
                    self.status.end(CANCELLED);
                    out.fill(Frame::ZERO);
                    return;
                }
                self.status.report_start();
            }
            self.sound.process(out, dt, info);
            if self.pause_gate.media_policy() == nara_app::MediaPolicy::Duck as u8 {
                for sample in out.iter_mut() {
                    *sample *= 0.25;
                }
            }
            if self.correction.apply(out) {
                self.status.end(CANCELLED);
            }
            if let Some(effect) = &mut self.effect {
                effect.process(out, dt, info);
            }
        }
        let release =
            (self.status.state.load(Ordering::Relaxed) == STOLEN).then_some(&mut self.release);
        let audible = self.audible.load(Ordering::Relaxed);
        if !audible {
            out.fill(Frame::ZERO);
        }
        release_and_send(
            out,
            dt,
            release,
            self.send_tap
                .as_deref_mut()
                .filter(|_| audible && !self.paused),
        );
        if self.sound.finished() {
            self.status.end(if self.correction.is_cancelling() {
                CANCELLED
            } else {
                FINISHED
            });
        }
    }
}

impl Drop for RoutedSound {
    fn drop(&mut self) {
        self.status.retired.store(true, Ordering::Release);
        // A rejected preparation never owned the deferred intent's start gate.
        if self.status.generation.load(Ordering::Acquire) != 0 {
            self.status.end(
                if self.sound.finished() && !self.correction.is_cancelling() {
                    FINISHED
                } else {
                    CANCELLED
                },
            );
        }
    }
}

// Feed the spatial tap after all voice envelopes and before any bus inserts.
pub(super) fn release_and_send(
    out: &mut [Frame],
    dt: f64,
    release: Option<&mut f32>,
    tap: Option<&mut VoiceSendTap>,
) {
    if let Some(gain) = release {
        for frame in &mut *out {
            *gain = (*gain - (dt * 200.) as f32).max(0.);
            *frame *= *gain;
        }
    }
    if let Some(tap) = tap {
        tap.process(out, dt);
    }
}
