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

pub(super) struct Readers {
    pub(super) cues: CommandReader<Cues>,
    pub(super) controls: Vec<CommandReader<Change>>,
}

struct Stem {
    frames: Arc<[Frame]>,
    rate: f64,
    from: f32,
    target: f32,
    start: f64,
    duration: f64,
}

impl Stem {
    fn weight(&self, time: f64) -> f32 {
        if time >= self.start + self.duration || self.duration == 0.0 {
            return self.target;
        }
        let t = ((time - self.start) / self.duration).clamp(0.0, 1.0) as f32;
        let blend = t * t * (3.0 - 2.0 * t);
        self.from * (1.0 - blend) + self.target * blend
    }

    fn set(&mut self, target: f32, start: f64, duration: f64) {
        self.from = self.weight(start);
        self.target = target;
        self.start = start;
        self.duration = duration;
    }

    fn sample(&self, time: f64) -> Frame {
        let power = self.weight(time);
        if power == 0.0 || self.frames.is_empty() {
            return Frame::ZERO;
        }
        // Derive every phase from the same transport, even after long silent passages.
        let position = (time * self.rate) % self.frames.len() as f64;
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
    readers: Readers,
    clock: MusicClock,
    pending: Option<Transition>,
    applied: u64,
}

impl MusicSound {
    pub(super) fn new(deck: &MusicDeck, readers: Readers, clips: &Assets<AudioClip>) -> Self {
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
            readers,
            clock: deck.clock,
            pending: None,
            applied: 0,
        }
    }

    fn apply(&mut self, cue: Transition) {
        for (stem, &target) in self.stems.iter_mut().zip(&self.states[cue.state].weights) {
            stem.set(target, cue.start, cue.duration);
        }
        self.applied = cue.order;
    }

    fn activate_due(&mut self) {
        if let Some(cue) = self.pending
            && self.clock.elapsed_seconds >= cue.start
        {
            self.pending = None;
            self.apply(cue);
        }
    }

    fn publish(&self) {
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
        if let Some(cues) = self.readers.cues.read() {
            if let Some(mut cue) = cues.immediate
                && cue.order > self.applied
            {
                cue.start = self.clock.elapsed_seconds;
                self.apply(cue);
            }
            self.pending = cues.pending;
            self.activate_due();
        }
        for (stem, control) in self.stems.iter_mut().zip(&mut self.readers.controls) {
            if let Some(change) = control.read()
                && change.order > self.applied
            {
                stem.set(change.target, self.clock.elapsed_seconds, change.duration);
            }
        }
        self.publish();
    }

    fn process(&mut self, out: &mut [Frame], dt: f64, _: &Info) {
        for frame in out {
            *frame = Frame::ZERO;
            for stem in &self.stems {
                *frame += stem.sample(self.clock.elapsed_seconds);
            }
            self.clock.advance_seconds(dt);
            self.activate_due();
        }
        self.publish();
    }

    fn finished(&self) -> bool {
        false
    }
}
