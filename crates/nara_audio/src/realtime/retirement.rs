use super::RETIREMENT_CAPACITY;
use crate::VoiceId;
use kira::{Frame, info::Info, sound::Sound};
use rtrb::{Producer, PushError};

pub(super) enum Source {
    Sound(Box<dyn Sound>),
    #[cfg(test)]
    Pcm {
        frames: Box<[Frame]>,
        cursor: usize,
    },
}

pub(crate) struct Resource {
    pub id: VoiceId,
    pub bus: Option<usize>,
    pub(super) source: Source,
    pub gain: f32,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) sentinel: Option<super::tests::DropSentinel>,
}

impl Resource {
    pub(super) fn new(id: VoiceId, source: Source, bus: Option<usize>) -> Self {
        Self {
            id,
            source,
            bus,
            gain: 1.,
            #[cfg(all(test, not(target_arch = "wasm32")))]
            sentinel: None,
        }
    }

    #[cfg(test)]
    pub fn pcm(id: VoiceId, frames: Box<[Frame]>) -> Self {
        Self::new(id, Source::Pcm { frames, cursor: 0 }, None)
    }

    pub fn prepare(&mut self) {
        match &mut self.source {
            Source::Sound(sound) if !sound.finished() => sound.on_start_processing(),
            _ => {}
        }
    }

    pub fn finished(&self) -> bool {
        match &self.source {
            Source::Sound(sound) => sound.finished(),
            #[cfg(test)]
            Source::Pcm { frames, cursor } => *cursor >= frames.len(),
        }
    }

    pub fn process(&mut self, out: &mut [Frame], dt: f64, info: &Info) {
        out.fill(Frame::ZERO);
        match &mut self.source {
            Source::Sound(sound) => sound.process(out, dt, info),
            #[cfg(test)]
            Source::Pcm { frames, cursor } => {
                let count = (frames.len() - *cursor).min(out.len());
                out[..count].copy_from_slice(&frames[*cursor..*cursor + count]);
                *cursor += count;
            }
        }
    }
}

/// Every resident tree debits one credit until control destroys it. Even if publication
/// fails, keep ownership in the kernel returned at exit and latch silence.
pub(super) struct Retirement {
    tx: Producer<Resource>,
    quarantine: Vec<Resource>,
}

impl Retirement {
    pub fn new(tx: Producer<Resource>) -> Self {
        Self {
            tx,
            quarantine: Vec::with_capacity(RETIREMENT_CAPACITY),
        }
    }

    pub fn retire(&mut self, resource: Resource) {
        if let Err(PushError::Full(resource)) = self.tx.push(resource) {
            self.quarantine.push(resource);
        }
    }

    pub fn failed(&self) -> bool {
        !self.quarantine.is_empty()
    }
}
