use super::{
    command::{Command, Op},
    renderer::Kernel,
    retirement::{Resource, Source},
    telemetry::Shared,
    *,
};
use crate::{AudioRealtimeSnapshot, MasterMeterSnapshot, VoiceId, backend::BLOCK_FRAMES};
use kira::sound::Sound;
#[cfg(test)]
use kira::{
    Frame,
    sound::{
        SoundData,
        static_sound::{StaticSoundData, StaticSoundHandle},
    },
};
use rtrb::{Consumer, Producer};
use std::sync::{Arc, atomic::Ordering};

#[derive(Clone, Copy)]
struct Pending {
    stamp: RenderStamp,
    start: Option<VoiceId>,
    timed: bool,
}

/// Keep this endpoint on the control thread until the backend has been dropped
/// and [Self::returned] returns true. AudioMixer owns that handshake.
pub struct AudioRenderControl {
    commands: Producer<Command>,
    completed: Consumer<usize>,
    retired: Consumer<Resource>,
    exit: Consumer<Box<Kernel>>,
    shared: Arc<Shared>,
    pending: Box<[Option<Pending>]>,
    generations: [u32; VOICES],
    occupied: [bool; VOICES],
    sequence: u64,
    outstanding: usize,
    high: usize,
    rejected: u64,
    closed: bool,
}

pub(crate) struct PreparedStart(Vec<(RenderStamp, Op)>);
impl PreparedStart {
    pub(crate) fn new(bus: usize, id: VoiceId, stamp: RenderStamp, sound: Box<dyn Sound>) -> Self {
        Self(vec![(
            stamp,
            Op::Start(Resource::new(id, Source::Sound(sound), Some(bus))),
        )])
    }
}
impl AudioRenderControl {
    pub(super) fn new(
        commands: Producer<Command>,
        completed: Consumer<usize>,
        retired: Consumer<Resource>,
        exit: Consumer<Box<Kernel>>,
        shared: Arc<Shared>,
    ) -> Self {
        Self {
            commands,
            completed,
            retired,
            exit,
            shared,
            pending: vec![None; COMMAND_CAPACITY].into_boxed_slice(),
            generations: [0; VOICES],
            occupied: [false; VOICES],
            sequence: 0,
            outstanding: 0,
            high: 0,
            rejected: 0,
            closed: false,
        }
    }

    #[cfg(all(test, feature = "device", not(target_arch = "wasm32")))]
    pub(super) fn notify_exit(&self, thread: std::thread::Thread) {
        self.shared.exit_signal.set(thread).unwrap();
    }
    pub fn epoch(&self) -> crate::AudioEpoch {
        self.shared.output_epoch()
    }
    pub(crate) fn fault_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.shared.fatal.clone()
    }
    pub(crate) fn epoch_counter(&self) -> std::sync::Arc<std::sync::atomic::AtomicU64> {
        self.shared.epoch.clone()
    }
    pub(crate) fn publish_plan(&self) {
        self.shared.plan.fetch_add(1, Ordering::Release);
    }
    pub fn stamp(&self, target_frame: u64) -> RenderStamp {
        RenderStamp {
            target_frame,
            epoch: self.shared.epoch.load(Ordering::Acquire),
            plan_revision: self.shared.plan.load(Ordering::Acquire),
            format_revision: (self.shared.format.load(Ordering::Acquire) >> 32) as u32,
        }
    }

    #[cfg(test)]
    pub fn format_state(&self) -> FormatState {
        let revision = self.stamp(0).format_revision;
        if self.shared.adopted.load(Ordering::Acquire) == revision {
            FormatState::Running
        } else if self.shared.prepared.load(Ordering::Acquire) == revision {
            FormatState::Prepared
        } else {
            FormatState::AwaitingDsp
        }
    }

    pub(crate) fn prepared(&self, revision: u32) {
        self.shared.prepared.store(revision, Ordering::Release);
    }

    #[cfg(test)]
    pub fn position(&self) -> std::time::Duration {
        std::time::Duration::from_nanos(self.shared.position_ns.load(Ordering::Acquire))
    }

    pub fn sample_rate(&self) -> u32 {
        self.shared.format.load(Ordering::Acquire) as u32
    }

    pub fn stale_commands(&self) -> u64 {
        self.shared.stale.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn physical_voices(&self) -> u32 {
        self.shared.physical.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn fatal(&self) -> bool {
        self.shared.fatal.load(Ordering::Acquire)
    }

    /// Cumulative peak and error counters for this renderer, before device conversion.
    pub fn meter(&self) -> MasterMeterSnapshot {
        self.shared.meter.read()
    }

    pub fn snapshot(&self) -> AudioRealtimeSnapshot {
        AudioRealtimeSnapshot {
            command_backlog: COMMAND_CAPACITY - self.commands.slots(),
            command_high_watermark: self.high,
            late_commands: self.shared.late.load(Ordering::Relaxed),
            rejected_commands: self.rejected + self.stale_commands(),
            retirement_backlog: self.retired.slots(),
            ..Default::default()
        }
    }

    pub(crate) fn request_maintenance(&self) {
        self.shared.maintenance.store(true, Ordering::Release);
    }

    pub fn emergency_silence(&self, silent: bool) {
        self.shared.silence.store(silent, Ordering::Release);
    }

    #[cfg(test)]
    pub fn emergency_stop(&self, id: VoiceId) -> Result<(), RenderAdmissionError> {
        let flag = self
            .shared
            .stopped
            .get(id.slot as usize)
            .ok_or(RenderAdmissionError::InvalidSlot)?;
        flag.fetch_max(id.generation, Ordering::Release);
        Ok(())
    }

    #[cfg(test)]
    pub fn submit(&mut self, event: RenderEvent) -> Result<(), RenderAdmissionError> {
        self.transaction([event])
    }

    #[cfg(test)]
    pub fn transaction(
        &mut self,
        events: impl IntoIterator<Item = RenderEvent>,
    ) -> Result<(), RenderAdmissionError> {
        let batch = events
            .into_iter()
            .take(COMMAND_CAPACITY + 1)
            .map(|event| (event.stamp, Op::from(event.command)))
            .collect();
        self.publish(batch, false)
    }

    /// Exclusive access to the only producer reserves the checked credits until
    /// publication. Preparation errors release them without ever crossing the ring.
    pub(crate) fn check_preparation(&mut self) -> Result<(), RenderAdmissionError> {
        if self.outstanding >= RETIREMENT_CAPACITY {
            self.rejected += 1;
            return Err(RenderAdmissionError::RetirementFull);
        }
        if self.remaining_credits() <= CRITICAL_RESERVE {
            self.rejected += 1;
            return Err(RenderAdmissionError::CommandFull);
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn replace_static(
        &mut self,
        slot: usize,
        data: StaticSoundData,
    ) -> Result<StaticSoundHandle, RenderAdmissionError> {
        if data.sample_rate == 0 || data.num_frames() == 0 {
            return Err(RenderAdmissionError::InvalidSound);
        }
        self.check_preparation()?;
        let (sound, handle) = data
            .into_sound()
            .map_err(|()| RenderAdmissionError::InvalidSound)?;
        self.replace(slot, Source::Sound(sound), None)?;
        Ok(handle)
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn test_sound(
        &mut self,
        sound: Box<dyn Sound>,
    ) -> Result<VoiceId, RenderAdmissionError> {
        self.replace(0, Source::Sound(sound), None)
    }

    #[cfg(test)]
    pub fn replace_pcm(
        &mut self,
        slot: usize,
        frames: Box<[Frame]>,
    ) -> Result<(), RenderAdmissionError> {
        self.replace(slot, Source::Pcm { frames, cursor: 0 }, None)
            .map(|_| ())
    }

    pub(crate) fn reserve_slot(&mut self) -> Result<VoiceId, RenderAdmissionError> {
        self.check_preparation()?;
        let slot = self
            .occupied
            .iter()
            .position(|used| !*used)
            .ok_or(RenderAdmissionError::RetirementFull)?;
        let generation = self.generations[slot]
            .checked_add(1)
            .ok_or(RenderAdmissionError::InvalidSlot)?;
        Ok(VoiceId {
            slot: slot as u16,
            generation,
        })
    }
    pub(crate) fn routed(
        &mut self,
        id: VoiceId,
        stamp: RenderStamp,
        batch: &mut PreparedStart,
    ) -> Result<(), RenderAdmissionError> {
        if self.reserve_slot()? != id || self.stamp(0) != stamp {
            return Err(RenderAdmissionError::InvalidSlot);
        }
        batch.0[0].0.target_frame = self.shared.horizon.load(Ordering::Acquire);
        self.publish_batch(&mut batch.0, true)
    }

    #[cfg(test)]
    fn replace(
        &mut self,
        slot: usize,
        source: Source,
        bus: Option<usize>,
    ) -> Result<VoiceId, RenderAdmissionError> {
        let generation = self
            .generations
            .get(slot)
            .and_then(|value| value.checked_add(1))
            .ok_or(RenderAdmissionError::InvalidSlot)?;
        let id = VoiceId {
            slot: slot as u16,
            generation,
        };
        self.start(Resource::new(id, source, bus))?;
        Ok(id)
    }

    #[cfg(test)]
    pub(super) fn start(&mut self, resource: Resource) -> Result<(), RenderAdmissionError> {
        self.publish(
            vec![(
                self.stamp(self.shared.horizon.load(Ordering::Acquire)),
                Op::Start(resource),
            )],
            true,
        )
    }

    #[cfg(test)]
    pub(super) fn publish(
        &mut self,
        mut batch: Vec<(RenderStamp, Op)>,
        immediate: bool,
    ) -> Result<(), RenderAdmissionError> {
        self.publish_batch(&mut batch, immediate)
    }
    fn publish_batch(
        &mut self,
        batch: &mut Vec<(RenderStamp, Op)>,
        immediate: bool,
    ) -> Result<(), RenderAdmissionError> {
        self.collect_completions();
        if let Err(err) = self.check(batch, immediate) {
            self.rejected += batch.len() as u64;
            return Err(err);
        }
        if batch.is_empty() {
            return Ok(());
        }
        let backlog = COMMAND_CAPACITY - self.commands.slots();
        let chunk = self
            .commands
            .write_chunk_uninit(batch.len())
            .map_err(|_| RenderAdmissionError::CommandFull)?;
        self.high = self.high.max(backlog + batch.len());
        let mut tickets = self
            .pending
            .iter_mut()
            .enumerate()
            .filter(|(_, p)| p.is_none());
        let mut commands = Vec::with_capacity(batch.len());
        for (stamp, op) in batch.drain(..) {
            let (ticket, pending) = tickets.next().expect("one ticket per admitted event");
            let start = if let Some(id) = op.start_id() {
                self.outstanding += 1;
                let slot = id.slot as usize;
                self.generations[slot] = self.generations[slot].max(id.generation);
                self.occupied[slot] = true;
                Some(id)
            } else {
                None
            };
            *pending = Some(Pending {
                stamp,
                start,
                timed: !immediate,
            });
            self.shared.cancelled[ticket].store(false, Ordering::Relaxed);
            self.sequence += 1;
            commands.push(Command {
                stamp,
                sequence: self.sequence,
                ticket,
                immediate,
                op,
            });
        }
        // A stop can sit in the next FIFO batch. Latch it on the exact outstanding
        // start ticket before the atomic chunk commit, including starts in this batch.
        for command in &commands {
            if let Some(id) = command.op.stop_id() {
                for (ticket, pending) in self.pending.iter().enumerate() {
                    if pending.is_some_and(|p| {
                        p.start == Some(id)
                            && p.stamp.target_frame >= command.stamp.target_frame
                            && p.stamp.epoch == command.stamp.epoch
                            && p.stamp.format_revision == command.stamp.format_revision
                            && p.stamp.plan_revision == command.stamp.plan_revision
                    }) {
                        self.shared.cancelled[ticket].store(true, Ordering::Release);
                    }
                }
            }
        }
        chunk.fill_from_iter(commands);
        Ok(())
    }

    fn check(
        &self,
        batch: &[(RenderStamp, Op)],
        immediate: bool,
    ) -> Result<(), RenderAdmissionError> {
        use RenderAdmissionError::*;
        if self.closed || !self.exit.is_empty() || self.commands.is_abandoned() {
            return Err(Closed);
        }
        let free = self.pending.iter().filter(|p| p.is_none()).count();
        let ordinary = batch.iter().any(|(_, op)| op.precedence() > 1);
        if batch.len() > free || (ordinary && free - batch.len() < CRITICAL_RESERVE) {
            return Err(CommandFull);
        }
        if self.outstanding
            + batch
                .iter()
                .filter(|(_, op)| matches!(op, Op::Start(_)))
                .count()
            > RETIREMENT_CAPACITY
        {
            return Err(RetirementFull);
        }
        let backlog = COMMAND_CAPACITY - self.commands.slots();
        let horizon = self.shared.horizon.load(Ordering::Acquire);
        let mut boundaries: Vec<_> = self
            .pending
            .iter()
            .flatten()
            .filter(|p| p.timed)
            .map(|p| p.stamp.target_frame)
            .collect();
        for (index, (stamp, op)) in batch.iter().enumerate() {
            if op
                .id()
                .is_some_and(|id| id.generation == 0 || id.slot as usize >= VOICES)
            {
                return Err(InvalidSlot);
            }
            #[cfg(test)]
            match op {
                Op::Start(Resource {
                    source: Source::Pcm { frames, .. },
                    ..
                }) if frames.is_empty() => return Err(InvalidSound),
                Op::Param(_, gain) if !gain.is_finite() => return Err(InvalidSound),
                _ => {}
            }
            if immediate {
                continue;
            }
            let blocks = backlog.div_ceil(COMMANDS_PER_BLOCK) + index / COMMANDS_PER_BLOCK;
            let earliest = horizon.saturating_add((blocks * BLOCK_FRAMES) as u64);
            // Late stops have an explicit immediate policy and additionally suppress
            // matching starts through their ticket even before the stop is drained.
            if stamp.target_frame < earliest && op.stop_id().is_none() {
                return Err(Deadline);
            }
            boundaries.push(stamp.target_frame);
        }
        // Sliding windows cover any backend alignment, including a short previous tail.
        boundaries.sort_unstable();
        boundaries.dedup();
        if boundaries
            .windows(BOUNDARIES_PER_BLOCK + 1)
            .any(|w| w[BOUNDARIES_PER_BLOCK] - w[0] < BLOCK_FRAMES as u64)
        {
            return Err(BoundaryFull);
        }
        Ok(())
    }

    fn collect_completions(&mut self) {
        while let Ok(ticket) = self.completed.pop() {
            self.pending[ticket] = None;
        }
    }

    pub fn remaining_credits(&mut self) -> usize {
        self.collect_completions();
        self.pending.iter().filter(|p| p.is_none()).count()
    }

    #[cfg(test)]
    pub fn outstanding_resources(&self) -> usize {
        self.outstanding
    }

    #[cfg(test)]
    pub fn reclaim(&mut self) -> usize {
        self.take_retired().len()
    }

    pub(crate) fn take_retired(&mut self) -> Vec<Resource> {
        self.collect_completions();
        let mut returned = Vec::with_capacity(self.retired.slots());
        while let Ok(resource) = self.retired.pop() {
            let slot = resource.id.slot as usize;
            if self.generations[slot] == resource.id.generation {
                self.occupied[slot] = false;
            }
            returned.push(resource);
            self.outstanding -= 1;
        }
        returned
    }

    /// The sole exit receipt owns the entire detached kernel. Keep both ring endpoints
    /// alive until scheduled, queued and playing resources have returned to control.
    pub(crate) fn returned(&self) -> bool {
        // Wait for the producer itself to be gone so it cannot free the ring.
        self.exit.is_abandoned() && !self.exit.is_empty()
    }
    #[cfg(test)]
    pub fn try_finish_shutdown(&mut self) -> bool {
        if self.closed {
            return true;
        }
        let Ok(mut kernel) = self.exit.pop() else {
            return false;
        };
        kernel.shutdown();
        self.reclaim();
        self.pending.fill(None);
        self.closed = true;
        true
    }
}
