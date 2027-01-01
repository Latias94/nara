use super::{
    command::{Command, Op},
    retirement::{Resource, Retirement, Source},
    routing::Routing,
    telemetry::Shared,
    timeline::Position,
    *,
};
use crate::{
    LookaheadLimiterHandle, MasterMeterSnapshot, MasteringProfile,
    backend::BLOCK_FRAMES,
    dsp::{LookaheadLimiter, LookaheadLimiterBuilder},
};
use kira::{Frame, effect::Effect, info::Info, track::MainTrackBuilder};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::{Arc, atomic::Ordering};

pub struct AudioRenderEffect {
    kernel: Option<Box<Kernel>>,
    exit: Producer<Box<Kernel>>,
}

impl AudioRenderEffect {
    #[cfg(test)]
    pub fn install(main: &mut MainTrackBuilder) -> AudioRenderControl {
        Self::build(
            main,
            Routing::default(),
            MasteringProfile::Measurement,
            crate::FIRST_EPOCH,
        )
        .0
    }

    #[cfg(test)]
    pub fn install_with_profile(
        main: &mut MainTrackBuilder,
        profile: MasteringProfile,
    ) -> Result<AudioRenderControl, crate::DspParameterError> {
        if let Some(settings) = profile.settings() {
            settings.validate()?;
        }
        Ok(Self::build(main, Routing::default(), profile, crate::FIRST_EPOCH).0)
    }

    pub(crate) fn build(
        main: &mut MainTrackBuilder,
        routing: Routing,
        profile: MasteringProfile,
        epoch: crate::AudioEpoch,
    ) -> (AudioRenderControl, LookaheadLimiterHandle) {
        let (commands, rx) = RingBuffer::new(COMMAND_CAPACITY);
        let (completed, acks) = RingBuffer::new(COMMAND_CAPACITY);
        let (tx, retired) = RingBuffer::new(RETIREMENT_CAPACITY);
        let (exit, receipt) = RingBuffer::new(1);
        let shared = Arc::new(Shared::default());
        shared.epoch.store(epoch.get(), Ordering::Relaxed);
        let (limiter, handle) = LookaheadLimiterBuilder::new(profile.settings()).processor();
        let kernel = Kernel {
            commands: rx,
            completed,
            retirement: Retirement::new(tx),
            shared: shared.clone(),
            scheduled: Vec::with_capacity(COMMAND_CAPACITY),
            voices: (0..VOICES).map(|_| None).collect(),
            generations: [0; VOICES],
            routing,
            limiter,
            rate: 48000,
            revision: 0,
            frame: 0,
            position: Position::default(),
            epoch,
            plan: 1,
        };
        main.add_built_effect(Box::new(Self {
            kernel: Some(Box::new(kernel)),
            exit,
        }));
        (
            AudioRenderControl::new(commands, acks, retired, receipt, shared),
            handle,
        )
    }
}

impl Drop for AudioRenderEffect {
    fn drop(&mut self) {
        // One producer, one publication, only after the final render callback.
        if let Some(kernel) = self.kernel.take() {
            #[cfg(all(test, feature = "device"))]
            let signal = kernel.shared.exit_signal.get().cloned();
            let _ = self.exit.push(kernel);
            #[cfg(all(test, feature = "device"))]
            if let Some(thread) = signal {
                thread.unpark();
            }
        }
    }
}

pub(super) struct Kernel {
    commands: Consumer<Command>,
    completed: Producer<usize>,
    retirement: Retirement,
    shared: Arc<Shared>,
    scheduled: Vec<Command>,
    voices: Box<[Option<Resource>]>,
    generations: [u32; VOICES],
    routing: Routing,
    limiter: LookaheadLimiter,
    rate: u32,
    revision: u32,
    frame: u64,
    position: Position,
    epoch: crate::AudioEpoch,
    plan: u64,
}

impl Kernel {
    fn end(&mut self, index: usize) {
        if let Some(resource) = self.voices[index].take() {
            self.retirement.retire(resource);
        }
    }

    fn complete(&mut self, ticket: usize) {
        // Completion capacity equals the total issued tickets.
        if self.completed.push(ticket).is_err() {
            self.shared.fatal.store(true, Ordering::Release);
        }
    }

    fn reject(&mut self, command: Command) {
        self.shared.stale.fetch_add(1, Ordering::Relaxed);
        if let Some(resource) = command.op.into_resource() {
            self.retirement.retire(resource);
        }
        self.complete(command.ticket);
    }

    #[cfg(test)]
    pub fn shutdown(&mut self) {
        for i in 0..VOICES {
            self.end(i);
        }
        while let Some(command) = self.scheduled.pop() {
            self.reject(command);
        }
        while let Ok(command) = self.commands.pop() {
            self.reject(command);
        }
    }

    fn reload_shared_state(&mut self) {
        // Context replacement preserves active voices and queued PCM. Commands still
        // addressed to the retired sink fail the ordinary stamp check.
        self.epoch = self.shared.output_epoch();
        self.plan = self.shared.plan.load(Ordering::Acquire);
    }

    fn accepts_format(&self, command: &Command) -> bool {
        // Static sounds and prepared stream readers resample using dt. Raw
        // output-rate PCM and frame-addressed commands require a matching format.
        let portable = command.immediate
            && matches!(
                command.op,
                Op::Start(Resource {
                    source: Source::Sound(_),
                    ..
                })
            );
        command.stamp.format_revision == self.revision || portable
    }

    fn ingest(&mut self) {
        self.reload_shared_state();
        for _ in 0..COMMANDS_PER_BLOCK {
            let Ok(mut command) = self.commands.pop() else {
                break;
            };
            if !self.accepts_format(&command) {
                self.reject(command);
                continue;
            } else if command.immediate {
                command.stamp.target_frame = self.frame;
            } else if command.stamp.target_frame < self.frame {
                self.shared.late.fetch_add(1, Ordering::Relaxed);
                if command.op.stop_id().is_none() {
                    self.reject(command);
                    continue;
                }
                command.stamp.target_frame = self.frame;
            }
            let index = self
                .scheduled
                .partition_point(|other| other.key() > command.key());
            self.scheduled.insert(index, command);
        }
    }

    // A far-future cue must not pin retirement credits after its epoch, graph or
    // generation has ended. Compact in place once per block, preserving order.
    fn retire_invalidated(&mut self) {
        if self.scheduled.is_empty() {
            return;
        }
        let (epoch, plan) = (self.epoch.get(), self.plan);
        let shared = &self.shared;
        let generations = &self.generations;
        let obsolete = |command: &mut Command| {
            let stamp = command.stamp;
            if stamp.epoch < epoch
                || (!command.immediate && stamp.epoch == epoch && stamp.plan_revision < plan)
            {
                return true;
            }
            if stamp.epoch != epoch {
                return false;
            }
            let Some(id) = command.op.start_id() else {
                return false;
            };
            let slot = id.slot as usize;
            id.generation <= generations[slot]
                || id.generation <= shared.stopped[slot].load(Ordering::Acquire)
                || shared.cancelled[command.ticket].load(Ordering::Acquire)
        };
        for command in self.scheduled.extract_if(.., obsolete) {
            shared.stale.fetch_add(1, Ordering::Relaxed);
            if let Some(resource) = command.op.into_resource() {
                self.retirement.retire(resource);
            }
            if self.completed.push(command.ticket).is_err() {
                shared.fatal.store(true, Ordering::Release);
            }
        }
    }

    fn execute(&mut self, command: Command) {
        let stamp = command.stamp;
        if stamp.epoch != self.epoch.get()
            || (!command.immediate && stamp.plan_revision != self.plan)
            || self.shared.cancelled[command.ticket].load(Ordering::Acquire)
        {
            self.reject(command);
            return;
        }
        let mut valid = true;
        match command.op {
            #[cfg(test)]
            Op::Invalidate(epoch) if epoch > self.epoch.get() => {
                self.epoch = crate::AudioEpoch::new(
                    std::num::NonZeroU64::new(epoch).expect("strictly newer epoch"),
                );
                for i in 0..VOICES {
                    self.end(i);
                    self.generations[i] = 0;
                    self.shared.stopped[i].store(0, Ordering::Relaxed);
                }
                self.shared.epoch.store(epoch, Ordering::Release);
            }
            Op::Start(mut resource) => {
                let id = resource.id;
                let i = id.slot as usize;
                if id.generation <= self.generations[i]
                    || id.generation <= self.shared.stopped[i].load(Ordering::Acquire)
                {
                    valid = false;
                    self.retirement.retire(resource);
                } else {
                    self.end(i);
                    self.generations[i] = id.generation;
                    resource.prepare();
                    self.voices[i] = Some(resource);
                }
            }
            #[cfg(test)]
            Op::Stop(id) => {
                let i = id.slot as usize;
                if self.generations[i] > id.generation {
                    valid = false;
                } else {
                    if self.voices[i].as_ref().is_some_and(|r| r.id == id) {
                        self.end(i);
                    }
                    self.generations[i] = id.generation;
                }
            }
            #[cfg(test)]
            Op::Seek(id, frame) => {
                if let Some(resource) = self.voices[id.slot as usize]
                    .as_mut()
                    .filter(|r| r.id == id)
                    && let Source::Pcm { frames, cursor } = &mut resource.source
                {
                    *cursor = frame.min(frames.len());
                } else {
                    valid = false;
                }
            }
            #[cfg(test)]
            Op::Param(id, gain) => {
                if let Some(resource) = self.voices[id.slot as usize]
                    .as_mut()
                    .filter(|r| r.id == id)
                {
                    resource.gain = gain;
                } else {
                    valid = false;
                }
            }
            #[cfg(test)]
            _ => valid = false,
        }
        if !valid {
            self.shared.stale.fetch_add(1, Ordering::Relaxed);
        }
        self.complete(command.ticket);
    }

    fn maintain(&mut self, prepare: bool) {
        for i in 0..VOICES {
            if let Some(resource) = &mut self.voices[i] {
                if prepare {
                    resource.prepare();
                }
                if resource.finished()
                    || resource.id.generation <= self.shared.stopped[i].load(Ordering::Acquire)
                {
                    self.end(i);
                }
            }
        }
    }

    fn span(&mut self, out: &mut [Frame], dt: f64, info: &Info, meter: &mut MasterMeterSnapshot) {
        let invalid = crate::dsp::invalid_samples();
        let mut scratch = [Frame::ZERO; BLOCK_FRAMES];
        for resource in self.voices.iter_mut().flatten() {
            if resource.finished() {
                continue;
            }
            resource.process(&mut scratch[..out.len()], dt, info);
            let dest = match resource.bus {
                Some(index) => &mut self.routing.buses[index].samples[..out.len()],
                None => &mut *out,
            };
            for (frame, mut sample) in dest.iter_mut().zip(scratch.iter().copied()) {
                sanitize(&mut sample, meter);
                *frame += sample * resource.gain;
            }
        }
        self.routing.process(out, dt, info);
        for frame in out.iter_mut() {
            sanitize(frame, meter);
            meter.pre_limiter_peak = meter
                .pre_limiter_peak
                .max(frame.left.abs())
                .max(frame.right.abs());
        }
        self.limiter.process(out, dt, info);
        meter.gain_reduction_db = meter.gain_reduction_db.max(self.limiter.reduction());
        for frame in out.iter_mut() {
            sanitize(frame, meter);
            for sample in [frame.left, frame.right] {
                meter.post_limiter_peak = meter.post_limiter_peak.max(sample.abs());
                meter.hard_clip_samples += u64::from(sample.abs() > 1.);
            }
        }
        meter.nonfinite_samples += crate::dsp::invalid_samples().wrapping_sub(invalid);
        if let Some(effect) = &mut self.routing.meter {
            effect.process(out, dt, info);
        }
    }

    fn block(&mut self, out: &mut [Frame], dt: f64, info: &Info) {
        let end = self.frame + out.len() as u64;
        self.shared.horizon.store(end, Ordering::Release);
        self.maintain(false);
        self.ingest();
        let mut meter = MasterMeterSnapshot {
            rendered_frame: end,
            limiter_delay_frames: self.limiter.delay(),
            ..Default::default()
        };
        let mut offset = 0;
        while offset < out.len() {
            let now = self.frame + offset as u64;
            while self
                .scheduled
                .last()
                .is_some_and(|c| c.stamp.target_frame <= now)
            {
                let command = self.scheduled.pop().unwrap();
                self.execute(command);
            }
            let until = self
                .scheduled
                .last()
                .map_or(end, |c| c.stamp.target_frame.min(end));
            let next = (until - self.frame) as usize;
            self.span(&mut out[offset..next], dt, info, &mut meter);
            offset = next;
        }
        self.maintain(false);
        self.retire_invalidated();
        if self.retirement.failed() {
            self.shared.fatal.store(true, Ordering::Release);
        }
        if self.shared.silence.load(Ordering::Acquire) || self.shared.fatal.load(Ordering::Acquire)
        {
            out.fill(Frame::ZERO);
        }
        self.frame = end;
        self.shared.position_ns.store(
            self.position.advance(out.len(), self.rate),
            Ordering::Release,
        );
        self.shared.physical.store(
            self.voices.iter().flatten().count() as u32,
            Ordering::Relaxed,
        );
        self.shared.meter.publish(meter);
    }
}

fn sanitize(frame: &mut Frame, meter: &mut MasterMeterSnapshot) {
    for sample in [&mut frame.left, &mut frame.right] {
        if !sample.is_finite() {
            meter.nonfinite_samples += 1;
            *sample = 0.;
        }
    }
}

impl Effect for AudioRenderEffect {
    fn init(&mut self, rate: u32, _: usize) {
        let kernel = self.kernel.as_mut().unwrap();
        kernel.rate = rate.max(1);
        kernel
            .shared
            .format
            .store(u64::from(kernel.rate), Ordering::Release);
        for effect in kernel.routing.all_effects() {
            effect.init(kernel.rate, BLOCK_FRAMES);
        }
        kernel.limiter.init(kernel.rate, BLOCK_FRAMES);
        kernel.shared.meter.set_delay(kernel.limiter.delay());
    }

    fn on_change_sample_rate(&mut self, rate: u32) {
        let kernel = self.kernel.as_mut().unwrap();
        kernel.rate = rate.max(1);
        kernel.revision = kernel.revision.wrapping_add(1);
        if let Some(budget) = &kernel.routing.budget {
            budget.publish_sample_rate(kernel.rate);
        }
        // Output-frame events belong to the old format. Complete them as rejected.
        // Live Kira sounds use the new dt. Rate-specific inserts run dry until sync_dsp.
        while let Some(command) = kernel.scheduled.pop() {
            kernel.reject(command);
        }
        #[cfg(test)]
        for i in 0..VOICES {
            if kernel.voices[i]
                .as_ref()
                .is_some_and(|r| matches!(r.source, Source::Pcm { .. }))
            {
                kernel.shared.stale.fetch_add(1, Ordering::Relaxed);
                kernel.end(i);
            }
        }
        for effect in kernel.routing.all_effects() {
            effect.on_change_sample_rate(kernel.rate);
        }
        kernel.limiter.on_change_sample_rate(kernel.rate);
        kernel.shared.meter.set_delay(kernel.limiter.delay());
        if kernel.routing.master.is_empty() {
            kernel
                .shared
                .prepared
                .store(kernel.revision, Ordering::Release);
        }
        kernel.shared.format.store(
            (u64::from(kernel.revision) << 32) | u64::from(kernel.rate),
            Ordering::Release,
        );
    }

    fn on_start_processing(&mut self) {
        let kernel = self.kernel.as_mut().unwrap();
        kernel.maintain(true);
        // A simulation-only reconciliation can replace hundreds of voices without
        // output. Adopt only immediate routes, never advance timed events or DSP.
        if kernel.shared.maintenance.swap(false, Ordering::Acquire) {
            kernel.reload_shared_state();
            for _ in 0..COMMANDS_PER_BLOCK {
                if !kernel.commands.peek().is_ok_and(|c| c.immediate) {
                    break;
                }
                if let Ok(command) = kernel.commands.pop() {
                    if kernel.accepts_format(&command) {
                        kernel.execute(command);
                    } else {
                        kernel.reject(command);
                    }
                }
            }
            kernel.maintain(false);
        }
        let prepared = kernel.shared.prepared.load(Ordering::Acquire);
        for effect in kernel.routing.effects() {
            effect.on_start_processing();
        }
        if prepared == kernel.revision {
            kernel.shared.adopted.store(prepared, Ordering::Release);
        }
        let routing = &mut kernel.routing;
        routing.graph.begin(&mut routing.buses, &mut routing.master);
        kernel.limiter.on_start_processing();
        kernel.shared.meter.set_delay(kernel.limiter.delay());
    }

    fn process(&mut self, input: &mut [Frame], dt: f64, info: &Info) {
        let kernel = self.kernel.as_mut().unwrap();
        for block in input.chunks_mut(BLOCK_FRAMES) {
            kernel.block(block, dt, info);
        }
    }
}
