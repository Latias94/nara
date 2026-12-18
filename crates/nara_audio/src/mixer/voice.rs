use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

use kira::{
    Frame, PlaySoundError, Tween,
    effect::Effect,
    info::Info,
    sound::{Sound, SoundData},
    track::TrackHandle,
};

use crate::{
    FilterMode,
    dsp::{FilterBuilder, FilterHandle},
    handoff::{AudioReceiver, AudioSender, OwnedSlot, handoff},
    spatial::OcclusionLowPass,
};

use super::{
    SpatialSendLevels,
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
    mock_phase: AtomicU8,
}

impl ClockGate {
    pub(super) fn pause_gameplay(&self, paused: bool) {
        self.gameplay_paused.store(paused, Ordering::Relaxed);
    }

    pub(super) fn set_mock_phase(&self, phase: Option<AudioClockMode>) {
        let value = match phase {
            None => 0,
            Some(AudioClockMode::Gameplay) => 1,
            Some(AudioClockMode::Realtime) => 2,
        };
        self.mock_phase.store(value, Ordering::Relaxed);
    }

    fn skips(&self, realtime: bool) -> bool {
        match self.mock_phase.load(Ordering::Relaxed) {
            1 => realtime,
            2 => !realtime,
            _ => false,
        }
    }
}

#[derive(Clone)]
pub(super) struct PauseGate {
    mixer: Arc<AtomicBool>,
    clock: Arc<ClockGate>,
    local: Arc<AtomicBool>,
    ancestors: Arc<[Arc<AtomicBool>]>,
}

impl PauseGate {
    pub(super) fn new(
        mixer: Arc<AtomicBool>,
        clock: Arc<ClockGate>,
        parent: Option<&Self>,
    ) -> Self {
        let ancestors = parent.map_or_else(Vec::new, |parent| {
            let mut ancestors = parent.ancestors.to_vec();
            ancestors.push(parent.local.clone());
            ancestors
        });
        Self {
            mixer,
            clock,
            local: Arc::default(),
            ancestors: ancestors.into(),
        }
    }

    pub(super) fn set_local(&self, paused: bool) {
        self.local.store(paused, Ordering::Relaxed);
    }

    pub(super) fn is_paused(&self) -> bool {
        self.mixer.load(Ordering::Relaxed)
            || self.local.load(Ordering::Relaxed)
            || self
                .ancestors
                .iter()
                .any(|gate| gate.load(Ordering::Relaxed))
    }
}

#[derive(Clone, Copy, Default)]
pub(in crate::mixer) struct VoiceConfig {
    pub(in crate::mixer) priority: Option<u8>,
    pub(in crate::mixer) clock_mode: Option<AudioClockMode>,
    pub(in crate::mixer) occlusion: Option<OcclusionLowPass>,
    pub(in crate::mixer) spatial_sends: Option<SpatialSendLevels>,
}

const ACTIVE: u8 = 0;
const FINISHED: u8 = 1;
const STOLEN: u8 = 2;

struct VoiceStatus {
    state: AtomicU8,
    priority: AtomicU8,
    realtime: AtomicBool,
    use_virtual_pause: bool,
    pending_send_tap: OwnedSlot<VoiceSendTap>,
}

impl VoiceStatus {
    fn active(&self) -> bool {
        self.state.load(Ordering::Relaxed) == ACTIVE
    }

    fn end(&self, state: u8) {
        let _ = self
            .state
            .compare_exchange(ACTIVE, state, Ordering::Relaxed, Ordering::Relaxed);
    }

    fn is_paused(&self, pause_gate: &PauseGate) -> bool {
        pause_gate.is_paused()
            || (self.use_virtual_pause
                && !self.realtime.load(Ordering::Relaxed)
                && pause_gate.clock.gameplay_paused.load(Ordering::Relaxed))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct VoiceActivity(Weak<VoiceStatus>);

impl VoiceActivity {
    pub(crate) fn active(&self) -> bool {
        self.0.upgrade().is_some_and(|status| status.active())
    }
}

pub(crate) struct RoutedVoice<H> {
    pub(crate) handle: H,
    pause_gate: PauseGate,
    status: Arc<VoiceStatus>,
    filter: Option<FilterHandle>,
    send_bus: Option<VoiceSendBus>,
    send_control: Option<VoiceSendControl>,
}

impl<H> RoutedVoice<H> {
    pub(crate) fn activity(&self) -> VoiceActivity {
        VoiceActivity(Arc::downgrade(&self.status))
    }

    pub(crate) fn stop(&self) {
        self.status.end(STOLEN);
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.status.is_paused(&self.pause_gate)
    }

    pub(crate) fn was_stolen(&self) -> bool {
        self.status.state.load(Ordering::Relaxed) == STOLEN
    }

    pub(crate) fn release(&self) {
        self.status.end(FINISHED);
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
        if let Some(control) = &mut self.send_control {
            control.write(levels);
        } else if self.status.active() && has_wet_send(&levels) {
            let Some(bus) = &self.send_bus else {
                return true;
            };
            // This voice has already started dry. Its first wet update ramps in normally.
            let Some((mut control, tap)) = bus.voice(SpatialSendLevels::default()) else {
                return false;
            };
            control.write(levels);
            drop(self.status.pending_send_tap.replace(tap));
            self.send_control = Some(control);
        }
        true
    }
}

fn has_wet_send(levels: &SpatialSendLevels) -> bool {
    levels.iter().any(|send| send.level > 0.0)
}

/// Kira retires `Sound`s at callback boundaries. Keep a bounded set of replaceable slots on each
/// track so voice admission can synchronously reuse a slot, even when the backend is paused.
pub(super) struct VoiceSlots {
    pub(super) pause_gate: PauseGate,
    pub(super) audible: Arc<AtomicBool>,
    slots: Vec<VoiceSlot>,
    sequence: u64,
    send_bus: Option<VoiceSendBus>,
}

struct VoiceSlot {
    sender: AudioSender<RoutedSound>,
    status: Arc<VoiceStatus>,
    started: u64,
}

impl VoiceSlots {
    pub(super) fn new(
        pause_gate: PauseGate,
        audible: bool,
        send_bus: Option<VoiceSendBus>,
    ) -> Self {
        Self {
            pause_gate,
            audible: Arc::new(AtomicBool::new(audible)),
            slots: Vec::new(),
            sequence: 0,
            send_bus,
        }
    }

    pub(super) fn capacity(&self, limit: usize, priority: u8) -> (usize, usize) {
        let mut free = limit.saturating_sub(self.slots.len());
        let mut stealable = 0;
        for slot in &self.slots {
            if !slot.status.active() {
                free += 1;
            } else if slot.status.priority.load(Ordering::Relaxed) < priority {
                stealable += 1;
            }
        }
        (free, stealable)
    }

    pub(super) fn has_realtime(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.status.active() && slot.status.realtime.load(Ordering::Relaxed))
    }

    pub(super) fn reap(&self) {
        for slot in &self.slots {
            slot.sender.reap();
        }
    }

    pub(super) fn play<D: SoundData>(
        &mut self,
        track: &mut TrackHandle,
        data: D,
        config: VoiceConfig,
    ) -> Result<RoutedVoice<D::Handle>, PlaySoundError<D::Error>> {
        let mut replace = self.slots.iter().position(|slot| !slot.status.active());
        if replace.is_none() && self.slots.len() == track.sound_capacity() {
            let Some(requested_priority) = config.priority else {
                return Err(PlaySoundError::SoundLimitReached);
            };
            replace = self
                .slots
                .iter()
                .enumerate()
                .filter_map(|(index, slot)| {
                    let priority = slot.status.priority.load(Ordering::Relaxed);
                    (priority < requested_priority).then_some((priority, slot.started, index))
                })
                .min()
                .map(|(_, _, index)| index);
            if replace.is_none() {
                return Err(PlaySoundError::SoundLimitReached);
            }
        }

        let (sound, handle) = data.into_sound().map_err(PlaySoundError::IntoSoundError)?;
        let status = Arc::new(VoiceStatus {
            state: AtomicU8::new(ACTIVE),
            priority: AtomicU8::new(config.priority.unwrap_or(u8::MAX)),
            realtime: AtomicBool::new(config.clock_mode == Some(AudioClockMode::Realtime)),
            use_virtual_pause: config.clock_mode.is_some(),
            pending_send_tap: OwnedSlot::new(),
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
        let sound = RoutedSound {
            sound,
            effect,
            status: status.clone(),
            pause_gate: self.pause_gate.clone(),
            audible: self.audible.clone(),
            paused: false,
            send_tap,
        };
        let sound = Box::new(sound);
        let started = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        if let Some(index) = replace {
            let slot = &mut self.slots[index];
            slot.status.end(STOLEN);
            slot.sender.publish(sound);
            slot.status = status.clone();
            slot.started = started;
        } else {
            let (sender, receiver) = handoff();
            track
                .play(SlotSound {
                    receiver,
                    current: Some(sound),
                })
                .map_err(|error| match error {
                    PlaySoundError::SoundLimitReached => PlaySoundError::SoundLimitReached,
                    PlaySoundError::IntoSoundError(never) => match never {},
                })?;
            self.slots.push(VoiceSlot {
                sender,
                status: status.clone(),
                started,
            });
        }
        Ok(RoutedVoice {
            handle,
            pause_gate: self.pause_gate.clone(),
            status,
            filter,
            send_bus: send_bus.cloned(),
            send_control,
        })
    }
}

struct SlotSound {
    receiver: AudioReceiver<RoutedSound>,
    current: Option<Box<RoutedSound>>,
}

impl SoundData for SlotSound {
    type Error = std::convert::Infallible;
    type Handle = ();

    fn into_sound(self) -> Result<(Box<dyn Sound>, ()), Self::Error> {
        Ok((Box::new(self), ()))
    }
}

impl Sound for SlotSound {
    fn on_start_processing(&mut self) {
        self.receiver
            .update(&mut self.current, |_| true, |voice| voice.status.active());
        if let Some(voice) = &mut self.current {
            voice.on_start_processing();
        }
    }

    fn process(&mut self, out: &mut [Frame], dt: f64, info: &Info) {
        if let Some(voice) = &mut self.current {
            voice.process(out, dt, info);
        } else {
            out.fill(Frame::ZERO);
        }
    }

    fn finished(&self) -> bool {
        false
    }
}

struct RoutedSound {
    sound: Box<dyn Sound>,
    effect: Option<Box<dyn Effect>>,
    status: Arc<VoiceStatus>,
    pause_gate: PauseGate,
    audible: Arc<AtomicBool>,
    paused: bool,
    send_tap: Option<Box<VoiceSendTap>>,
}

impl RoutedSound {
    fn on_start_processing(&mut self) {
        self.paused = self.status.is_paused(&self.pause_gate)
            || self
                .pause_gate
                .clock
                .skips(self.status.realtime.load(Ordering::Relaxed));
        self.sound.on_start_processing();
        if let Some(effect) = &mut self.effect {
            effect.on_start_processing();
        }
        if self.send_tap.is_none() && self.status.active() {
            // The control thread publishes at most one tap for this voice. Move it here so the
            // existing voice exchange returns it to the control thread with the sound.
            self.send_tap = self.status.pending_send_tap.take();
        }
        if let Some(tap) = &mut self.send_tap {
            tap.read_commands();
        }
    }

    fn process(&mut self, out: &mut [Frame], dt: f64, info: &Info) {
        if !self.status.active() {
            out.fill(Frame::ZERO);
            return;
        }
        if self.paused {
            // Apply immediate transport commands at the render boundary without advancing.
            self.sound.process(&mut [], dt, info);
            out.fill(Frame::ZERO);
        } else {
            self.sound.process(out, dt, info);
            if let Some(effect) = &mut self.effect {
                effect.process(out, dt, info);
            }
            if self.audible.load(Ordering::Relaxed) {
                if let Some(tap) = &mut self.send_tap {
                    // Tap each voice before bus inserts so voices on one bus can feed different
                    // zones. The return applies the bus and ancestor gains for the current block.
                    tap.process(out, dt);
                }
            } else {
                out.fill(Frame::ZERO);
            }
        }
        if self.sound.finished() {
            self.status.end(FINISHED);
        }
    }
}

impl Drop for RoutedSound {
    fn drop(&mut self) {
        // Reclaim a tap published just before the voice ended or was replaced, even if the
        // control handle still holds the status. Routed sounds retire through the voice exchange.
        drop(self.status.pending_send_tap.take());
    }
}
