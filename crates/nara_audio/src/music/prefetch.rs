use super::*;
use crate::{AudioStream, AudioStreamError, stream::MusicDecoder};
use kira::Frame;
use nara_asset::{AssetProductRef, RuntimeAssetSource};
use std::sync::Mutex;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MusicPrefetchState {
    Requested,
    RequestingResidency,
    Opening,
    Seeking,
    Priming,
    Ready,
    Armed,
    Playing,
    Retiring,
}
use MusicPrefetchState as State;
const PRIME: usize = if cfg!(target_family = "wasm") {
    8192
} else {
    4096
};
#[derive(Default)]
struct Progress {
    phase: AtomicU64,
    missing: AtomicU64,
    resync: AtomicU64,
}
/// Control-side decoder. Each preparation has its own PCM channel so a cancelled
/// seek cannot deliver stale samples into its replacement.
pub struct MusicPrefetch {
    state: State,
    stream: Option<AudioStream>,
    decoder: Option<Mutex<MusicDecoder>>,
    lease: Option<Arc<()>>,
    tx: Mutex<rtrb::Producer<(u64, Frame)>>,
    rx: Option<Mutex<rtrb::Consumer<(u64, Frame)>>>,
    cursor: u64,
    progress: Arc<Progress>,
}
impl Default for MusicPrefetch {
    fn default() -> Self {
        let (tx, rx) = rtrb::RingBuffer::new(16384);
        Self {
            state: State::Requested,
            stream: None,
            decoder: None,
            lease: None,
            tx: Mutex::new(tx),
            rx: Some(Mutex::new(rx)),
            cursor: 0,
            progress: Default::default(),
        }
    }
}
impl MusicPrefetch {
    pub fn state(&self) -> State {
        self.state
    }
    pub fn missing_frames(&self) -> u64 {
        self.progress.missing.load(Ordering::Relaxed)
    }
    pub fn resynchronizations(&self) -> u64 {
        self.progress.resync.load(Ordering::Relaxed)
    }
    pub async fn open(
        &mut self,
        source: &RuntimeAssetSource,
        product: AssetProductRef,
    ) -> Result<(), AudioError> {
        if self.state != State::Requested {
            return Err(AudioStreamError::SourceChanged.into());
        }
        self.state = State::RequestingResidency;
        #[cfg(feature = "cooked")]
        source
            .request_product(product, &nara_asset::SegmentCancellation::default())
            .await
            .map_err(|e| AudioError::ClipLoadFailed(e.to_string()))?;
        self.state = State::Opening;
        self.stream = Some(AudioStream::from_asset_source(source, product)?);
        self.state = State::Seeking;
        Ok(())
    }
    pub fn from_stream(stream: AudioStream) -> Self {
        Self {
            stream: Some(stream),
            state: State::Seeking,
            ..Self::default()
        }
    }
    pub fn prime(
        &mut self,
        mixer: &AudioMixer,
        range: std::ops::Range<usize>,
    ) -> Result<(), AudioError> {
        if self.state != State::Seeking {
            return Err(AudioStreamError::SourceChanged.into());
        }
        if mixer.backend.waiting() {
            return Err(AudioError::PendingGesture);
        }
        let lease = mixer.reserve_music_decoder()?;
        self.decoder = Some(Mutex::new(MusicDecoder::open(
            self.stream.as_ref().unwrap(),
            range.start,
            range.end,
        )?));
        self.lease = Some(lease);
        self.state = State::Priming;
        self.fill()?;
        Ok(())
    }
    pub fn fill(&mut self) -> Result<(), AudioStreamError> {
        let Some(decoder) = &mut self.decoder else {
            return Ok(());
        };
        self.cursor = self.cursor.max(self.progress.phase.load(Ordering::Acquire));
        let tx = self.tx.get_mut().unwrap();
        let decoder = decoder.get_mut().unwrap();
        for _ in 0..tx.slots().min(PRIME) {
            let sample = decoder.frame(self.cursor)?;
            tx.push((self.cursor, sample)).expect("reserved slot");
            self.cursor += 1;
        }
        if self.state == State::Priming && self.cursor >= PRIME as u64 {
            self.state = State::Ready;
        }
        Ok(())
    }
    pub(super) fn abandoned(&self) -> bool {
        self.tx.lock().unwrap().is_abandoned()
    }
    pub(super) fn playing(&mut self) {
        self.state = State::Playing;
    }
    pub(super) fn retire(&mut self) {
        self.state = State::Retiring;
        self.decoder = None;
        self.lease = None;
    }
    pub(super) fn arm(&mut self, order: u64) -> Box<StreamStem> {
        self.state = State::Armed;
        Box::new(StreamStem {
            order,
            rx: self.rx.take().unwrap().into_inner().unwrap(),
            rate: self.stream.as_ref().unwrap().sample_rate(),
            progress: self.progress.clone(),
            sample: None,
            ramp: 1.,
            missing: false,
        })
    }
}
pub(super) struct StreamStem {
    pub order: u64,
    rx: rtrb::Consumer<(u64, Frame)>,
    rate: u32,
    progress: Arc<Progress>,
    sample: Option<(u64, Frame)>,
    ramp: f32,
    missing: bool,
}
impl StreamStem {
    pub fn sample(&mut self, elapsed: u64, output_rate: u32) -> Frame {
        // Re-enter at the shared transport phase even after silence or a rate change.
        let source = |n: u64| ((n as u128 * self.rate as u128) / output_rate as u128) as u64;
        let phase = source(elapsed);
        self.progress
            .phase
            .store(source(elapsed.saturating_add(1)), Ordering::Release);
        while self.sample.is_none_or(|(i, _)| i < phase) {
            self.sample = self.rx.pop().ok();
            if self.sample.is_none() {
                break;
            }
        }
        if let Some((i, frame)) = self.sample
            && i == phase
        {
            if self.missing {
                self.progress.resync.fetch_add(1, Ordering::Relaxed);
                self.ramp = 0.;
                self.missing = false;
            }
            self.ramp = (self.ramp + 200. / output_rate as f32).min(1.);
            return frame * self.ramp;
        }
        self.progress.missing.fetch_add(1, Ordering::Relaxed);
        self.missing = true;
        Frame::ZERO
    }
}
