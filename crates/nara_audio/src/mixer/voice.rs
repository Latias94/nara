use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

use kira::{
    Frame, PlaySoundError, Tween,
    effect::{Effect, EffectBuilder},
    info::Info,
    sound::{Sound, SoundData},
    track::TrackHandle,
};

use crate::{
    FilterMode,
    dsp::{FilterBuilder, FilterHandle},
    handoff::{AudioReceiver, AudioSender, handoff},
};

use super::{
    SpatialSendLevels,
    sends::{VoiceSendBus, VoiceSendControl, VoiceSendTap},
};

/// Selects the schedule and playback clock for an ECS clip player.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioClockMode {
    #[default]
    Gameplay,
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
    pub(in crate::mixer) occlusion: Option<f32>,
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

pub(crate) struct RoutedVoice<H> {
    pub(crate) handle: H,
    pause_gate: PauseGate,
    status: Arc<VoiceStatus>,
    filter: Option<FilterControl>,
    send_control: Option<VoiceSendControl>,
}

impl<H> RoutedVoice<H> {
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

    pub(crate) fn set_occlusion(&mut self, factor: f32, fade: Tween) {
        if let Some(filter) = &mut self.filter {
            filter.handle.set_cutoff(cutoff(factor), fade);
            filter.handle.set_mix(f32::from(factor > 0.0), fade);
            if factor > 0.0 {
                filter.engaged.store(true, Ordering::Release);
            }
        }
    }

    pub(crate) fn set_spatial_sends(&mut self, levels: SpatialSendLevels) {
        if let Some(control) = &mut self.send_control {
            control.write(levels);
        }
    }
}

struct FilterControl {
    handle: FilterHandle,
    engaged: Arc<AtomicBool>,
}

fn cutoff(factor: f32) -> f64 {
    12_000.0 * 0.05_f64.powf(f64::from(factor))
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

    pub(super) fn has_realtime(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.status.active() && slot.status.realtime.load(Ordering::Relaxed))
    }

    pub(super) fn reap(&mut self) {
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
        });
        let (effect, filter) = if let Some(occlusion) = config.occlusion {
            let (effect, handle) = FilterBuilder {
                mode: FilterMode::LowPass,
                cutoff: cutoff(occlusion),
                resonance: 0.0,
                mix: f32::from(occlusion > 0.0),
            }
            .build();
            let engaged = Arc::new(AtomicBool::new(occlusion > 0.0));
            (
                Some((effect, engaged.clone())),
                Some(FilterControl { handle, engaged }),
            )
        } else {
            (None, None)
        };
        let (send_control, send_tap) = config
            .spatial_sends
            .zip(self.send_bus.as_ref())
            .map(|(levels, bus)| bus.voice(levels))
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
    effect: Option<(Box<dyn Effect>, Arc<AtomicBool>)>,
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
        if let Some((effect, engaged)) = &mut self.effect
            && engaged.load(Ordering::Acquire)
        {
            effect.on_start_processing();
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
            if let Some((effect, engaged)) = &mut self.effect
                && engaged.load(Ordering::Acquire)
            {
                effect.process(out, dt, info);
            }
            if self.audible.load(Ordering::Relaxed) {
                if let Some(tap) = &mut self.send_tap {
                    tap.process(out, dt, info);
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
