use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use kira::{
    Decibels, Frame, Parameter, Tween,
    command::{CommandReader, CommandWriter, ValueChangeCommand, command_writer_and_reader},
    effect::Effect,
    info::Info,
};

use crate::{
    MAX_AUDIO_BUSES,
    backend::BLOCK_FRAMES,
    dsp::{sanitize_frame, set_parameter},
    mixer::{SpatialSend, SpatialSendLevels},
};

use super::MAX_SEND_TRACKS;

const NO_PARENT: usize = usize::MAX;

/// Kira renders child buses before their parents and renders send returns after all buses.
/// Bus faders record their gains and post-fader audio here so returns can apply the complete
/// ancestry, including the current block's ducking and gain ramps.
pub(in crate::mixer) struct SendRouting {
    buses: Box<[BusBlock]>,
    revisions: Box<[Arc<AtomicU64>]>,
    bus_count: AtomicUsize,
    gains_dirty: AtomicBool,
}

impl SendRouting {
    pub(super) fn new(revisions: Box<[Arc<AtomicU64>]>) -> Self {
        let capacity = revisions.len();
        Self {
            buses: (0..MAX_AUDIO_BUSES)
                .map(|_| BusBlock::new(capacity))
                .collect(),
            revisions,
            bus_count: AtomicUsize::new(0),
            gains_dirty: AtomicBool::new(false),
        }
    }

    pub(super) fn memory_bytes(capacity: usize) -> usize {
        // Include the handles and command buffers for every possible bus, conservatively.
        MAX_AUDIO_BUSES * (size_of::<BusBlock>() + capacity * (1024 + size_of::<VoiceRouteBlock>()))
    }

    pub(super) fn routes(
        self: &Arc<Self>,
        index: usize,
        parent: Option<usize>,
        capacity: usize,
    ) -> (SendTap, SendRouteControls) {
        self.buses[index]
            .parent
            .store(parent.unwrap_or(NO_PARENT), Ordering::Relaxed);
        let (writers, routes) = (0..capacity)
            .map(|_| {
                let (writer, reader) = command_writer_and_reader();
                (
                    writer,
                    Route {
                        reader,
                        revision: 0,
                        level: silent_level(),
                    },
                )
            })
            .unzip();
        (
            SendTap {
                routing: self.clone(),
                index,
                routes,
            },
            SendRouteControls(writers),
        )
    }

    pub(super) fn publish_bus(&self, index: usize) {
        self.bus_count.store(index + 1, Ordering::Release);
    }

    fn mix(&self, slot: usize, revision: u64, frames: &mut [Frame]) {
        let buses = &self.buses[..self.bus_count.load(Ordering::Acquire)];
        if self.gains_dirty.swap(false, Ordering::Relaxed) {
            for bus in buses {
                if let Some(parent) = buses.get(bus.parent.load(Ordering::Relaxed)) {
                    // Parent indices precede their children, so the parent's inherited gain
                    // has already been updated for this block.
                    for i in 0..frames.len() {
                        let gain = f64::from_bits(parent.inherited_gain[i].load(Ordering::Relaxed))
                            * f64::from(read_gain(&parent.local_gain[i]));
                        bus.inherited_gain[i].store(gain.to_bits(), Ordering::Relaxed);
                    }
                }
            }
        }

        for bus in buses {
            let route = &bus.routes[slot];
            let level = if route.revision.load(Ordering::Relaxed) == revision {
                read_gain(&route.level)
            } else {
                0.0
            };
            let spatial = (bus.published_spatial.load(Ordering::Relaxed) & (1 << slot) != 0)
                .then(|| &bus.spatial[slot])
                .filter(|route| route.revision.load(Ordering::Relaxed) == revision);
            if level == 0.0 && spatial.is_none() {
                continue;
            }
            for (i, frame) in frames.iter_mut().enumerate() {
                let inherited = f64::from_bits(bus.inherited_gain[i].load(Ordering::Relaxed));
                if level != 0.0 {
                    *frame += apply_gain(read_frame(&bus.output[i]), f64::from(level) * inherited);
                }
                if let Some(spatial) = spatial {
                    let gain = f64::from(read_gain(&bus.local_gain[i])) * inherited;
                    *frame += apply_gain(read_frame(&spatial.frames[i]), gain);
                }
            }
        }
    }
}

struct BusBlock {
    parent: AtomicUsize,
    local_gain: [AtomicU32; BLOCK_FRAMES],
    inherited_gain: [AtomicU64; BLOCK_FRAMES],
    output: [AtomicU64; BLOCK_FRAMES],
    routes: [RouteBlock; MAX_SEND_TRACKS],
    spatial: Box<[VoiceRouteBlock]>,
    pending_spatial: AtomicUsize,
    published_spatial: AtomicUsize,
}

impl BusBlock {
    fn new(capacity: usize) -> Self {
        Self {
            parent: AtomicUsize::new(NO_PARENT),
            local_gain: std::array::from_fn(|_| AtomicU32::new(1.0_f32.to_bits())),
            inherited_gain: std::array::from_fn(|_| AtomicU64::new(1.0_f64.to_bits())),
            output: std::array::from_fn(|_| AtomicU64::new(0)),
            routes: std::array::from_fn(|_| RouteBlock::default()),
            spatial: (0..capacity).map(|_| VoiceRouteBlock::new()).collect(),
            pending_spatial: AtomicUsize::new(0),
            published_spatial: AtomicUsize::new(0),
        }
    }
}

#[derive(Default)]
struct RouteBlock {
    revision: AtomicU64,
    level: AtomicU32,
}

struct VoiceRouteBlock {
    revision: AtomicU64,
    frames: [AtomicU64; BLOCK_FRAMES],
}

impl VoiceRouteBlock {
    fn new() -> Self {
        Self {
            revision: AtomicU64::new(0),
            frames: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

fn read_gain(gain: &AtomicU32) -> f32 {
    f32::from_bits(gain.load(Ordering::Relaxed))
}

fn read_frame(frame: &AtomicU64) -> Frame {
    let packed = frame.load(Ordering::Relaxed);
    Frame::new(
        f32::from_bits(packed as u32),
        f32::from_bits((packed >> 32) as u32),
    )
}

fn write_frame(output: &AtomicU64, frame: Frame) {
    output.store(
        u64::from(frame.left.to_bits()) | (u64::from(frame.right.to_bits()) << 32),
        Ordering::Relaxed,
    );
}

fn apply_gain(frame: Frame, gain: f64) -> Frame {
    sanitize_frame(Frame::new(
        (f64::from(frame.left) * gain).clamp(-1e6, 1e6) as f32,
        (f64::from(frame.right) * gain).clamp(-1e6, 1e6) as f32,
    ))
}

#[derive(Clone, Copy)]
struct RouteUpdate {
    revision: u64,
    volume: ValueChangeCommand<Decibels>,
}

pub(in crate::mixer) struct SendRouteControls(Vec<CommandWriter<RouteUpdate>>);

impl SendRouteControls {
    pub(in crate::mixer) fn set(
        &mut self,
        slot: usize,
        revision: u64,
        level: Decibels,
        tween: Tween,
    ) -> Option<()> {
        self.0.get_mut(slot)?.write(RouteUpdate {
            revision,
            volume: ValueChangeCommand {
                target: level.into(),
                tween,
            },
        });
        Some(())
    }
}

struct Route {
    reader: CommandReader<RouteUpdate>,
    revision: u64,
    level: Parameter<Decibels>,
}

fn silent_level() -> Parameter<Decibels> {
    Parameter::new(Decibels::SILENCE.into(), Decibels::SILENCE)
}

pub(in crate::mixer) struct SendTap {
    routing: Arc<SendRouting>,
    index: usize,
    routes: Vec<Route>,
}

impl SendTap {
    pub(in crate::mixer) fn voice_bus(&self) -> VoiceSendBus {
        VoiceSendBus {
            routing: self.routing.clone(),
            index: self.index,
        }
    }

    pub(in crate::mixer) fn read_commands(&mut self) {
        for route in &mut self.routes {
            if let Some(command) = route.reader.read() {
                if route.revision != command.revision {
                    route.revision = command.revision;
                    route.level = silent_level();
                }
                set_parameter(
                    &mut route.level,
                    command.volume.target,
                    command.volume.tween,
                );
            }
        }
    }

    pub(in crate::mixer) fn write(&self, index: usize, local_gain: f32, frame: Frame) {
        let bus = &self.routing.buses[self.index];
        bus.local_gain[index].store(local_gain.to_bits(), Ordering::Relaxed);
        write_frame(&bus.output[index], frame);
    }

    pub(in crate::mixer) fn publish(&mut self, duration: f64, info: &Info) {
        let bus = &self.routing.buses[self.index];
        for (route, block) in self.routes.iter_mut().zip(&bus.routes) {
            route.level.update(duration, info);
            block.revision.store(route.revision, Ordering::Relaxed);
            block.level.store(
                route.level.value().as_amplitude().to_bits(),
                Ordering::Relaxed,
            );
        }
        // Voices write before the bus fader runs. Start the next block empty even when a
        // return is inactive or its DSP chain is waiting for a new output format.
        let spatial = bus.pending_spatial.swap(0, Ordering::Relaxed);
        bus.published_spatial.store(spatial, Ordering::Relaxed);
        self.routing.gains_dirty.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub(in crate::mixer) struct VoiceSendBus {
    routing: Arc<SendRouting>,
    index: usize,
}

pub(in crate::mixer) type VoiceSendControl = CommandWriter<SpatialSendLevels>;

impl VoiceSendBus {
    pub(in crate::mixer) fn voice(
        &self,
        levels: SpatialSendLevels,
    ) -> (VoiceSendControl, Box<VoiceSendTap>) {
        let (mut control, reader) = command_writer_and_reader();
        control.write(levels);
        let tap = VoiceSendTap {
            bus: self.clone(),
            reader,
            routes: std::array::from_fn(|_| VoiceRoute::default()),
            active: false,
        };
        (control, Box::new(tap))
    }

    fn accumulate(&self, slot: usize, route: &VoiceRoute, input: &[Frame]) {
        let revision = route.target.revision;
        if self.routing.revisions[slot].load(Ordering::Acquire) != revision {
            return;
        }
        let bus = &self.routing.buses[self.index];
        let output = &bus.spatial[slot];
        let mask = bus.pending_spatial.load(Ordering::Relaxed);
        let bit = 1 << slot;
        let populated = mask & bit != 0 && output.revision.load(Ordering::Relaxed) == revision;
        let len = input.len() as f64;
        for (i, (&sample, output)) in input.iter().zip(&output.frames).enumerate() {
            let gain = route.gain.interpolated_value((i + 1) as f64 / len);
            let mut mixed = sanitize_frame(sample * gain);
            if populated {
                mixed += read_frame(output);
            }
            write_frame(output, mixed);
        }
        output.revision.store(revision, Ordering::Relaxed);
        bus.pending_spatial.store(mask | bit, Ordering::Relaxed);
    }
}

pub(in crate::mixer) struct VoiceSendTap {
    bus: VoiceSendBus,
    reader: CommandReader<SpatialSendLevels>,
    routes: [VoiceRoute; MAX_SEND_TRACKS],
    active: bool,
}

struct VoiceRoute {
    target: SpatialSend,
    gain: Parameter<f32>,
}

impl Default for VoiceRoute {
    fn default() -> Self {
        Self {
            target: SpatialSend::default(),
            gain: Parameter::new(0.0.into(), 0.0),
        }
    }
}

impl VoiceSendTap {
    pub(in crate::mixer) fn read_commands(&mut self) {
        if let Some(levels) = self.reader.read() {
            for (route, mut target) in self.routes.iter_mut().zip(levels) {
                if target.level == 0.0 {
                    // Leaving a zone fades its current route. Assigning a new return to the
                    // slot instead discards the old gain and starts the new return dry.
                    target.revision = route.target.revision;
                }
                if route.target != target {
                    if route.target.revision != target.revision {
                        *route = VoiceRoute::default();
                    }
                    route.target = target;
                    route.gain.set(target.level.into(), Tween::default());
                    self.active = true;
                }
            }
        }
    }

    pub(in crate::mixer) fn process(&mut self, input: &[Frame], dt: f64, info: &Info) {
        if !self.active || input.is_empty() {
            return;
        }
        self.active = false;
        for (slot, route) in self.routes[..self.bus.routing.revisions.len()]
            .iter_mut()
            .enumerate()
        {
            if route.target.level != 0.0 || route.gain.value() != 0.0 {
                route.gain.update(dt * input.len() as f64, info);
                self.bus.accumulate(slot, route, input);
                self.active |= route.target.level != 0.0 || route.gain.value() != 0.0;
            }
        }
    }
}

pub(super) struct SendInput {
    pub(super) routing: Arc<SendRouting>,
    pub(super) slot: usize,
    pub(super) revision: u64,
}

impl Effect for SendInput {
    fn process(&mut self, frames: &mut [Frame], _: f64, _: &Info) {
        self.routing.mix(self.slot, self.revision, frames);
    }
}
