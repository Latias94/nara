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
    dsp::{DspBudget, DspReservation, sanitize_frame, set_parameter},
    mixer::SpatialSendLevels,
};

use super::MAX_SEND_TRACKS;

const NO_PARENT: usize = usize::MAX;
const VOICE_SEND_FADE_SECONDS: f64 = 0.010;
// Budget Kira's cache-padded triple buffer and the shared reservation for its lifetime.
const VOICE_SEND_COMMAND_BYTES: usize = 1536;

/// The renderer processes send returns after all contributing buses.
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
    ) -> (SendTap, SendRouteControls) {
        self.buses[index]
            .parent
            .store(parent.unwrap_or(NO_PARENT), Ordering::Relaxed);
        let (writers, routes) = (0..self.revisions.len())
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
            SendRouteControls {
                writers,
                levels: [0.; MAX_SEND_TRACKS],
            },
        )
    }

    pub(super) fn set_active_buses(&self, count: usize, used: &[bool]) {
        // A surviving bus may have a higher slot than one removed by a reload.
        // Never feed the removed slot's last published block back into a return.
        for (bus, &active) in self.buses.iter().zip(used) {
            bus.active.store(active, Ordering::Release);
        }
        self.bus_count.store(count, Ordering::Release);
    }
    pub(super) fn publish_bus(&self, index: usize, parent: Option<usize>) {
        self.buses[index]
            .parent
            .store(parent.unwrap_or(NO_PARENT), Ordering::Relaxed);
        self.buses[index].active.store(true, Ordering::Release);
        self.bus_count.fetch_max(index + 1, Ordering::Release);
    }

    fn mix(&self, slot: usize, revision: u64, frames: &mut [Frame]) {
        let buses = &self.buses[..self.bus_count.load(Ordering::Acquire)];
        if self.gains_dirty.swap(false, Ordering::Relaxed) {
            // Slots survive graph edits, so a parent can follow its children.
            // Resolve each active ancestry once, then unwind parent first. A
            // transient cycle during publication is cut at the first revisit.
            let mut seen = [false; MAX_AUDIO_BUSES];
            let mut ready = [false; MAX_AUDIO_BUSES];
            let mut path = [0; MAX_AUDIO_BUSES];
            for root in 0..buses.len() {
                let mut index = root;
                let mut depth = 0;
                while let Some(bus) = buses.get(index) {
                    if seen[index] || !bus.active.load(Ordering::Acquire) {
                        break;
                    }
                    seen[index] = true;
                    path[depth] = index;
                    depth += 1;
                    index = bus.parent.load(Ordering::Relaxed);
                }
                let mut parent = buses.get(index).filter(|_| ready[index]);
                for &child in path[..depth].iter().rev() {
                    let bus = &buses[child];
                    for i in 0..frames.len() {
                        let gain = parent.map_or(1.0, |p| {
                            f64::from_bits(p.inherited_gain[i].load(Ordering::Relaxed))
                                * f64::from(read_gain(&p.local_gain[i]))
                        });
                        bus.inherited_gain[i].store(gain.to_bits(), Ordering::Relaxed);
                    }
                    ready[child] = true;
                    parent = Some(bus);
                }
            }
        }

        for bus in buses {
            if !bus.active.load(Ordering::Acquire) {
                continue;
            }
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
    active: AtomicBool,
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
            active: AtomicBool::new(false),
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

pub(in crate::mixer) struct SendRouteControls {
    writers: Vec<CommandWriter<RouteUpdate>>,
    pub(in crate::mixer) levels: [f32; MAX_SEND_TRACKS],
}

impl SendRouteControls {
    pub(in crate::mixer) fn set(
        &mut self,
        slot: usize,
        revision: u64,
        level: f32,
        tween: Tween,
    ) -> Option<()> {
        self.writers.get_mut(slot)?.write(RouteUpdate {
            revision,
            volume: ValueChangeCommand {
                target: super::decibels(level).into(),
                tween,
            },
        });
        self.levels[slot] = level;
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
    pub(in crate::mixer) fn voice_bus(&self, budget: &DspBudget) -> VoiceSendBus {
        VoiceSendBus {
            routing: self.routing.clone(),
            index: self.index,
            budget: budget.clone(),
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

    pub(in crate::mixer) fn publish(
        &mut self,
        frames: &[Frame],
        gains: &[f32; BLOCK_FRAMES],
        duration: f64,
        info: &Info,
    ) {
        let bus = &self.routing.buses[self.index];
        for (index, &frame) in frames.iter().enumerate() {
            bus.local_gain[index].store(gains[index].to_bits(), Ordering::Relaxed);
            write_frame(&bus.output[index], frame);
        }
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
    budget: DspBudget,
}

pub(in crate::mixer) struct VoiceSendControl {
    writer: CommandWriter<SpatialSendLevels>,
    _memory: Arc<DspReservation>,
}

impl VoiceSendControl {
    pub(in crate::mixer) fn write(&mut self, levels: SpatialSendLevels) {
        self.writer.write(levels);
    }
}

impl VoiceSendBus {
    pub(in crate::mixer) fn voice(
        &self,
        initial: SpatialSendLevels,
    ) -> Option<(VoiceSendControl, Box<VoiceSendTap>)> {
        // A full DSP budget leaves the voice dry. The control thread retries on later updates.
        let tap_bytes = size_of::<VoiceSendTap>();
        self.budget
            .check(tap_bytes + VOICE_SEND_COMMAND_BYTES)
            .ok()?;
        let memory = Arc::new(self.budget.reserve(VOICE_SEND_COMMAND_BYTES));
        let (writer, reader) = command_writer_and_reader();
        Some((
            VoiceSendControl {
                writer,
                _memory: memory.clone(),
            },
            Box::new(VoiceSendTap {
                bus: self.clone(),
                reader,
                from: [0.0; MAX_SEND_TRACKS],
                target: capped_levels(initial),
                progress: 1.0,
                _tap_memory: self.budget.reserve(tap_bytes),
                _command_memory: memory,
            }),
        ))
    }
}

pub(in crate::mixer) struct VoiceSendTap {
    bus: VoiceSendBus,
    reader: CommandReader<SpatialSendLevels>,
    from: [f32; MAX_SEND_TRACKS],
    target: SpatialSendLevels,
    progress: f64,
    _tap_memory: DspReservation,
    _command_memory: Arc<DspReservation>,
}

fn capped_levels(mut levels: SpatialSendLevels) -> SpatialSendLevels {
    let total = levels.iter().map(|send| f64::from(send.level)).sum::<f64>();
    let gains = capped_gains(|slot| f64::from(levels[slot].level) / total.max(1.0));
    for (send, gain) in levels.iter_mut().zip(gains) {
        send.level = gain;
    }
    levels
}

fn capped_gains(gain: impl Fn(usize) -> f64) -> [f32; MAX_SEND_TRACKS] {
    let mut remaining = 1.0;
    std::array::from_fn(|slot| {
        let level = gain(slot).min(remaining) as f32;
        // Rounding back to f32 can move a gain above the remaining wet budget.
        let level = if f64::from(level) > remaining {
            level.next_down()
        } else {
            level
        };
        remaining -= f64::from(level);
        level
    })
}

impl VoiceSendTap {
    pub(in crate::mixer) fn read_commands(&mut self) {
        let Some(levels) = self.reader.read() else {
            return;
        };
        let mut target = capped_levels(levels);
        for (target, previous) in target.iter_mut().zip(self.target) {
            if target.level == 0.0 {
                // Leaving a zone fades out its return using the same slot revision.
                target.revision = previous.revision;
            }
        }
        if target == self.target {
            return;
        }
        // Restart every route from the same audible vector, even for unchanged target levels.
        self.from = self.gains(self.progress);
        for ((gain, previous), target) in self.from.iter_mut().zip(self.target).zip(target) {
            if target.revision != previous.revision {
                // A reused slot starts dry for its new return.
                *gain = 0.0;
            }
        }
        self.target = target;
        self.progress = 0.0;
    }

    fn gains(&self, progress: f64) -> [f32; MAX_SEND_TRACKS] {
        if progress >= 1.0 {
            return self.target.map(|send| send.level);
        }
        capped_gains(|slot| {
            f64::from(self.from[slot]) * (1.0 - progress)
                + f64::from(self.target[slot].level) * progress
        })
    }

    pub(in crate::mixer) fn process(&mut self, input: &[Frame], dt: f64) {
        if input.is_empty()
            || (self.progress == 1.0 && self.target.iter().all(|send| send.level == 0.0))
        {
            return;
        }
        let step = dt / VOICE_SEND_FADE_SECONDS;
        let end = (self.progress + input.len() as f64 * step).min(1.0);
        let start_gains = self.gains(self.progress);
        let bus = &self.bus.routing.buses[self.bus.index];
        let pending = bus.pending_spatial.load(Ordering::Relaxed);
        let mut active = 0_usize;
        let mut populated = 0_usize;
        for (slot, revision) in self.bus.routing.revisions.iter().enumerate() {
            let target = self.target[slot];
            if (start_gains[slot] == 0.0 && target.level == 0.0)
                || revision.load(Ordering::Acquire) != target.revision
            {
                continue;
            }
            let bit = 1 << slot;
            let output = &bus.spatial[slot];
            active |= bit;
            if pending & bit != 0 && output.revision.load(Ordering::Relaxed) == target.revision {
                populated |= bit;
            }
            output.revision.store(target.revision, Ordering::Relaxed);
        }
        if active != 0 {
            for (i, &sample) in input.iter().enumerate() {
                let gains = if self.progress == 1.0 {
                    start_gains
                } else {
                    self.gains(self.progress + (i + 1) as f64 * step)
                };
                let mut routes = active;
                while routes != 0 {
                    let slot = routes.trailing_zeros() as usize;
                    let bit = 1 << slot;
                    routes &= !bit;
                    let output = &bus.spatial[slot].frames[i];
                    let mut mixed = sanitize_frame(sample * gains[slot]);
                    if populated & bit != 0 {
                        mixed += read_frame(output);
                    }
                    write_frame(output, mixed);
                }
            }
            bus.pending_spatial
                .store(pending | active, Ordering::Relaxed);
        }
        self.progress = end;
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

#[cfg(test)]
mod tests {
    use crate::mixer::SpatialSend;

    use super::*;

    fn send_levels(gains: [f32; 3]) -> SpatialSendLevels {
        let mut levels = SpatialSendLevels::default();
        for (send, level) in levels.iter_mut().zip(gains) {
            *send = SpatialSend { revision: 0, level };
        }
        levels
    }

    #[test]
    fn inherited_gains_follow_parents_in_reused_slots_and_skip_holes() {
        let routing = SendRouting::new(vec![Arc::default()].into());
        routing.publish_bus(0, Some(3));
        routing.publish_bus(3, Some(2));
        routing.publish_bus(2, None);
        for (i, level) in [(2, 0.5_f32), (3, 0.25)] {
            routing.buses[i].local_gain[0].store(level.to_bits(), Ordering::Relaxed);
        }
        routing.buses[1].inherited_gain[0].store(0, Ordering::Relaxed);
        routing.gains_dirty.store(true, Ordering::Relaxed);
        routing.mix(0, 0, &mut [Frame::ZERO]);
        let inherited =
            |i: usize| f64::from_bits(routing.buses[i].inherited_gain[0].load(Ordering::Relaxed));
        assert_eq!(
            [inherited(0), inherited(1), inherited(2), inherited(3)],
            [0.125, 0., 1., 0.5]
        );
    }

    #[test]
    fn retiring_voice_feeds_the_same_release_to_the_wet_bus() {
        let routing = Arc::new(SendRouting::new(vec![Arc::default()].into()));
        let (send, _) = routing.routes(0, None);
        let (_, mut tap) = send
            .voice_bus(&DspBudget::new(0))
            .voice(send_levels([1., 0., 0.]))
            .unwrap();
        let mut dry = [Frame::from_mono(1.); 5];
        crate::mixer::voice::release_and_send(&mut dry, 0.001, Some(&mut 1.), Some(&mut tap));
        for (i, frame) in dry.iter().enumerate() {
            let wet = read_frame(&routing.buses[0].spatial[0].frames[i]);
            assert!((wet.left - (4 - i) as f32 * 0.2).abs() < 1e-5);
            assert_eq!(wet.left, frame.left);
        }
    }
    #[test]
    fn rapid_zone_switches_keep_the_wet_sum_capped_on_every_sample() {
        let routing = Arc::new(SendRouting::new((0..3).map(|_| Arc::default()).collect()));
        let (bus_tap, _) = routing.routes(0, None);
        let (mut control, mut tap) = bus_tap
            .voice_bus(&DspBudget::new(0))
            .voice(send_levels([1.0, 0.0, 0.0]))
            .unwrap();
        let bus = &routing.buses[0];
        let render_five_ms = |tap: &mut VoiceSendTap| {
            bus.pending_spatial.store(0, Ordering::Relaxed);
            tap.process(&[Frame::from_mono(1.0); 5], 0.001);
            let written = bus.pending_spatial.load(Ordering::Relaxed);
            let gains: [[f32; 3]; 5] = std::array::from_fn(|sample| {
                std::array::from_fn(|slot| {
                    if written & (1 << slot) != 0 {
                        read_frame(&bus.spatial[slot].frames[sample]).left
                    } else {
                        0.0
                    }
                })
            });
            for gains in gains {
                assert!(
                    gains.into_iter().map(f64::from).sum::<f64>() <= 1.0,
                    "{gains:?}"
                );
            }
            gains
        };
        assert_eq!(render_five_ms(&mut tap)[0], [1.0, 0.0, 0.0]);

        control.write(send_levels([0.5, 0.5, 0.0]));
        tap.read_commands();
        assert_eq!(render_five_ms(&mut tap)[4], [0.75, 0.25, 0.0]);

        control.write(send_levels([0.0, 0.5, 0.5]));
        tap.read_commands();
        assert_eq!(render_five_ms(&mut tap)[4], [0.375, 0.375, 0.25]);
        assert_eq!(render_five_ms(&mut tap)[4], [0.0, 0.5, 0.5]);
    }
}
