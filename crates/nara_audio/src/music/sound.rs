use std::{
    convert::Infallible,
    sync::{Arc, atomic::Ordering},
};

use kira::{
    Frame,
    command::CommandReader,
    info::Info,
    sound::{Sound, SoundData},
};
use nara_asset::Assets;

use super::{AudioClip, Change, Cues, MusicClock, MusicDeck, MusicStateMix, Snapshot, Transition};

use super::{LiveMusic, prefetch::StreamStem, stinger::Stingers, transport::scale};
pub(super) struct Readers {
    pub(super) streams: Option<crate::handoff::AudioReceiver<StreamStem>>,
    pub(super) cues: CommandReader<Cues>,
    pub(super) controls: Vec<CommandReader<Change>>,
}

type ReaderReturn = std::sync::Weak<std::sync::OnceLock<crate::sync_cell::SyncCell<Readers>>>;

struct Stem {
    frames: Arc<[Frame]>,
    rate: f64,
    from: f32,
    target: f32,
    start: f64,
    duration: f64,
}

impl Stem {
    fn blend(&self, time: f64) -> f32 {
        if time >= self.start + self.duration || self.duration == 0.0 {
            return 1.;
        }
        let t = ((time - self.start) / self.duration).clamp(0.0, 1.0) as f32;
        t * t * (3.0 - 2.0 * t)
    }
    fn weight(&self, time: f64) -> f32 {
        let blend = self.blend(time);
        self.from * (1.0 - blend) + self.target * blend
    }

    fn set(&mut self, target: f32, start: f64, duration: f64) {
        self.from = self.weight(start);
        self.target = target;
        self.start = start;
        self.duration = duration;
    }

    fn sample(&self, power: f32, phase: f64) -> Frame {
        if power == 0.0 || self.frames.is_empty() {
            return Frame::ZERO;
        }
        // Derive every phase from the same transport, even after long silent passages.
        let position = (phase * self.rate) % self.frames.len() as f64;
        let index = position as usize;
        let fraction = position.fract() as f32;
        let a = self.frames[index];
        let b = self
            .frames
            .get(index + 1)
            .copied()
            .unwrap_or(self.frames[0]);
        (a * (1.0 - fraction) + b * fraction) * power.sqrt()
    }
}

/// One routed voice and one sample clock for the entire score. Only fixed-size
/// commands cross the thread boundary. The callback never grows or replaces buffers.
pub(super) struct MusicSound {
    stems: Vec<Stem>,
    states: Arc<[MusicStateMix]>,
    snapshot: Arc<Snapshot>,
    readers: Option<Readers>,
    returned: ReaderReturn,
    clock: MusicClock,
    pending: Option<Transition>,
    applied: u64,
    live: Option<Arc<LiveMusic>>,
    stingers: Option<Stingers>,
    stream: Option<Box<StreamStem>>,
    frame: u64,
    rate: u32,
    entered: u64,
    origin: u64,
    outgoing: Option<(u32, u64, f64)>,
    state: u32,
}

impl MusicSound {
    pub(super) fn new(
        deck: &MusicDeck,
        readers: Readers,
        clips: &Assets<AudioClip>,
        returned: ReaderReturn,
    ) -> Self {
        let stems = deck
            .stems
            .iter()
            .map(|spec| {
                let data = &clips
                    .get(spec.clip)
                    .expect("all stems checked before admission")
                    .0;
                Stem {
                    frames: data.frames.clone(),
                    rate: f64::from(data.sample_rate),
                    from: spec.initial_weight,
                    target: spec.initial_weight,
                    start: 0.0,
                    duration: 0.0,
                }
            })
            .collect();
        Self {
            stems,
            states: deck.states.clone(),
            snapshot: deck.snapshot.clone(),
            readers: Some(readers),
            returned,
            clock: deck.clock,
            pending: None,
            applied: 0,
            live: deck.director.clone(),
            stingers: deck.director.as_ref().map(|l| Stingers::new(&l.def, clips)),
            stream: None,
            frame: 0,
            entered: 0,
            origin: 0,
            outgoing: None,
            rate: deck
                .director
                .as_ref()
                .map_or(48000, |l| l.rate.load(Ordering::Acquire)),
            state: deck.director.as_ref().map_or(0, |l| l.def.initial_state),
        }
    }
}

impl Drop for MusicSound {
    fn drop(&mut self) {
        if let Some(returned) = self.returned.upgrade()
            && let Some(readers) = self.readers.take()
        {
            let _ = returned.set(crate::sync_cell::SyncCell::new(readers));
        }
    }
}

impl MusicSound {
    fn apply(&mut self, mut cue: Transition) {
        if let (Some(exact), Some(live)) = (cue.exact, &self.live) {
            let receiver = self.readers.as_mut().unwrap().streams.as_mut().unwrap();
            let next = if exact.stream {
                let Some(next) = receiver.take_matching(|s| s.order == cue.order) else {
                    return;
                };
                Some(next)
            } else {
                None
            };
            // The CAS is the sole commit point against both cancel and replacement.
            // A failed claim returns ownership over the reserved reverse-ring slot.
            if !live.claim(cue.order) {
                if let Some(rejected) = next {
                    receiver.retire(rejected);
                }
                return;
            }
            #[cfg(test)]
            if let Some(barrier) = live.after_claim.get()
                && cue.order == 1
            {
                barrier.wait();
                barrier.wait();
            }
            if let Some(old) = std::mem::replace(&mut self.stream, next) {
                receiver.retire(old);
            }
            cue.start = self.clock.elapsed_seconds;
            let key = |state| {
                live.def
                    .segment(state)
                    .map(|s| (s.sample_rate, s.start_frame, s.range()))
            };
            self.outgoing = None;
            if key(self.state) != key(cue.state as u32) {
                if cue.duration > 0. {
                    self.outgoing = Some((self.state, self.origin, cue.start + cue.duration));
                }
                self.origin = self.frame;
            }
            live.origin.store(self.origin, Ordering::Release);
            self.entered = self.frame;
            self.state = cue.state as u32;
            live.entered.store(self.frame, Ordering::Release);
            live.state.store(self.state, Ordering::Release);
            live.committed(cue.order);
            if let Some(id) = exact.stinger
                && self.stingers.as_mut().unwrap().trigger(id)
            {
                live.hits.fetch_add(1, Ordering::Relaxed);
            }
        }
        for (stem, &target) in self.stems.iter_mut().zip(&self.states[cue.state].weights) {
            stem.set(target, cue.start, cue.duration);
        }
        self.applied = cue.order;
    }

    fn activate_due(&mut self) {
        if let Some(cue) = self.pending
            && cue
                .exact
                .map_or(self.clock.elapsed_seconds >= cue.start, |e| {
                    self.frame >= e.frame
                })
        {
            self.pending = None;
            self.apply(cue);
        }
    }

    fn publish(&self) {
        if let Some(l) = &self.live {
            l.frame.store(self.frame, Ordering::Release);
        }
        for (stem, weight) in self.stems.iter().zip(&self.snapshot.weights) {
            weight.store(
                stem.weight(self.clock.elapsed_seconds).to_bits(),
                Ordering::Relaxed,
            );
        }
        self.snapshot
            .elapsed
            .store(self.clock.elapsed_seconds.to_bits(), Ordering::Release);
    }
}

impl SoundData for MusicSound {
    type Error = Infallible;
    type Handle = ();

    fn into_sound(self) -> Result<(Box<dyn Sound>, ()), Self::Error> {
        Ok((Box::new(self), ()))
    }
}

impl Sound for MusicSound {
    fn on_start_processing(&mut self) {
        if let Some(receiver) = &mut self.readers.as_mut().unwrap().streams {
            receiver.discard_stale();
            if receiver.can_retire() && self.stream.as_ref().is_some_and(|s| s.failed()) {
                receiver.retire(self.stream.take().unwrap());
            }
        }
        if let Some(cues) = self.readers.as_mut().unwrap().cues.read() {
            if let Some(mut cue) = cues.immediate
                && cue.order > self.applied
            {
                cue.start = self.clock.elapsed_seconds;
                self.apply(cue);
            }
            self.pending = cues.pending;
            self.activate_due();
        }
        for (stem, control) in self
            .stems
            .iter_mut()
            .zip(&mut self.readers.as_mut().unwrap().controls)
        {
            if let Some(change) = control.read()
                && change.order > self.applied
            {
                stem.set(change.target, self.clock.elapsed_seconds, change.duration);
            }
        }
        self.publish();
    }

    fn process(&mut self, out: &mut [Frame], dt: f64, _: &Info) {
        let rate = dt.recip().round() as u32;
        if let Some(live) = &self.live
            && self.rate != rate
            && rate > 0
        {
            if let Some(stream) = &mut self.stream {
                stream.on_rate_change();
            }
            self.frame = scale(self.frame, self.rate, rate).unwrap_or(u64::MAX);
            self.entered = scale(self.entered, self.rate, rate).unwrap_or(u64::MAX);
            self.origin = scale(self.origin, self.rate, rate).unwrap_or(self.frame);
            if let Some((_, origin, _)) = &mut self.outgoing {
                *origin = scale(*origin, self.rate, rate).unwrap_or(self.frame);
            }
            live.origin.store(self.origin, Ordering::Release);
            self.rate = rate;
            live.rate.store(rate, Ordering::Release);
            live.entered.store(self.entered, Ordering::Release);
        }
        if let Some(e) = self.pending.as_mut().and_then(|c| c.exact.as_mut())
            && e.rate != self.rate
            && let Some(live) = &self.live
        {
            let t = super::MusicTransport {
                sample_rate: self.rate,
                origin_frame: 0,
                tempo: live.def.tempo,
            };
            e.requested = scale(e.requested, e.rate, self.rate).unwrap_or(self.frame);
            e.frame = live
                .def
                .boundary(t, e.requested, self.state, self.origin, e.quantize)
                .unwrap_or(u64::MAX);
            e.rate = self.rate;
            live.scheduled.store(e.frame, Ordering::Release);
        }
        // Split at an exact sample, including when a short final block ends at the cue.
        self.activate_due();
        let mut rest = out;
        while !rest.is_empty() {
            let count = match self.pending {
                None => rest.len(),
                Some(Transition {
                    exact: Some(cue), ..
                }) => cue.frame.saturating_sub(self.frame).min(rest.len() as u64) as usize,
                // Plain deck cues follow the compensated seconds clock.
                Some(_) => 1,
            };
            let (span, tail) = rest.split_at_mut(count);
            rest = tail;
            let segments = |state| self.live.as_ref().and_then(|l| l.def.segment(state));
            let current_segment = segments(self.state);
            let outgoing = self
                .outgoing
                .map(|(state, origin, end)| (segments(state), origin, end));
            for frame in span {
                *frame = Frame::ZERO;
                let time = self.clock.elapsed_seconds;
                let phase = |segment: Option<&super::MusicSegment>, origin| {
                    segment.map_or(time, |s| {
                        s.phase(self.frame.saturating_sub(origin), self.rate)
                    })
                };
                let current = phase(current_segment, self.origin);
                let previous = outgoing
                    .filter(|&(_, _, end)| time < end)
                    .map(|(s, origin, _)| phase(s, origin));
                for stem in &self.stems {
                    if let Some(old) = previous {
                        let t = stem.blend(time);
                        *frame += stem.sample(stem.from * (1. - t), old)
                            + stem.sample(stem.target * t, current);
                    } else {
                        *frame += stem.sample(stem.weight(time), current);
                    }
                }
                if let Some(hits) = &mut self.stingers {
                    *frame += hits.sample(dt);
                }
                if let Some(stream) = &mut self.stream {
                    *frame += stream.sample(self.frame - self.entered, self.rate);
                }
                self.frame = self.frame.saturating_add(1);
                self.clock.advance_seconds(dt);
            }
            self.activate_due();
        }
        self.publish();
    }

    fn finished(&self) -> bool {
        false
    }
}
