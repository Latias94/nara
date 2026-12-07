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
};

use super::MAX_SEND_TRACKS;

const NO_PARENT: usize = usize::MAX;

/// Kira renders child buses before their parents and renders send returns after all buses.
/// Bus faders record their gains and post-fader audio here so returns can apply the complete
/// ancestry, including the current block's ducking and gain ramps.
pub(in crate::mixer) struct SendRouting {
    buses: Box<[BusBlock]>,
    bus_count: AtomicUsize,
    gains_dirty: AtomicBool,
}

impl SendRouting {
    pub(super) fn new() -> Self {
        Self {
            buses: (0..MAX_AUDIO_BUSES).map(|_| BusBlock::new()).collect(),
            bus_count: AtomicUsize::new(0),
            gains_dirty: AtomicBool::new(false),
        }
    }

    pub(super) fn memory_bytes(capacity: usize) -> usize {
        // Include the handles and command buffers for every possible bus, conservatively.
        MAX_AUDIO_BUSES * (size_of::<BusBlock>() + capacity * 1024)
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
            let level = read_gain(&route.level);
            if level == 0.0 || route.revision.load(Ordering::Relaxed) != revision {
                continue;
            }
            for (i, frame) in frames.iter_mut().enumerate() {
                let sample = bus.output[i].load(Ordering::Relaxed);
                let sample = Frame::new(
                    f32::from_bits(sample as u32),
                    f32::from_bits((sample >> 32) as u32),
                );
                let gain = f64::from(level)
                    * f64::from_bits(bus.inherited_gain[i].load(Ordering::Relaxed));
                *frame += sanitize_frame(Frame::new(
                    (f64::from(sample.left) * gain).clamp(-1e6, 1e6) as f32,
                    (f64::from(sample.right) * gain).clamp(-1e6, 1e6) as f32,
                ));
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
}

impl BusBlock {
    fn new() -> Self {
        Self {
            parent: AtomicUsize::new(NO_PARENT),
            local_gain: std::array::from_fn(|_| AtomicU32::new(1.0_f32.to_bits())),
            inherited_gain: std::array::from_fn(|_| AtomicU64::new(1.0_f64.to_bits())),
            output: std::array::from_fn(|_| AtomicU64::new(0)),
            routes: std::array::from_fn(|_| RouteBlock::default()),
        }
    }
}

#[derive(Default)]
struct RouteBlock {
    revision: AtomicU64,
    level: AtomicU32,
}

fn read_gain(gain: &AtomicU32) -> f32 {
    f32::from_bits(gain.load(Ordering::Relaxed))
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
        bus.output[index].store(
            u64::from(frame.left.to_bits()) | (u64::from(frame.right.to_bits()) << 32),
            Ordering::Relaxed,
        );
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
        self.routing.gains_dirty.store(true, Ordering::Relaxed);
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
