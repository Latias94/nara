use super::*;
use crate::sync_cell::SyncCell;
use crate::{
    AudioEpoch, AudioStream, AudioStreamError, mixer::OutputIdentity, stream::MusicDecoder,
};
use kira::Frame;
use nara_asset::{AssetProductRef, RuntimeAssetSource};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MusicPrefetchState {
    Requested,
    Failed,
    Cancelled,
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
struct Opening<'a>(&'a mut State);
impl Drop for Opening<'_> {
    fn drop(&mut self) {
        if matches!(*self.0, State::RequestingResidency | State::Opening) {
            *self.0 = State::Cancelled;
        }
    }
}
const PCM_CAPACITY: usize = 16384;
#[derive(Default)]
struct Progress {
    failed: std::sync::atomic::AtomicBool,
    phase: AtomicU64,
    missing: AtomicU64,
    resync: AtomicU64,
}
/// Control-side decoder. Each preparation has its own PCM channel so a cancelled
/// seek cannot deliver stale samples into its replacement.
pub struct MusicPrefetch {
    order: u64,
    failure: Option<Arc<AudioStreamError>>,
    state: State,
    pressure: Option<crate::profile::PcmPressure>,
    divisor: usize,
    prime_frames: usize,
    fill_frames: usize,
    stream: Option<AudioStream>,
    decoder: Option<SyncCell<MusicDecoder>>,
    lease: Option<(Arc<()>, OutputIdentity, AudioEpoch)>,
    tx: SyncCell<rtrb::Producer<(u64, Frame)>>,
    rx: Option<SyncCell<rtrb::Consumer<(u64, Frame)>>>,
    cursor: u64,
    progress: Arc<Progress>,
}
impl Default for MusicPrefetch {
    fn default() -> Self {
        Self::with_profile(crate::AudioRuntimeProfile::default())
    }
}
impl MusicPrefetch {
    pub fn with_profile(profile: crate::AudioRuntimeProfile) -> Self {
        let (tx, rx) = rtrb::RingBuffer::new(PCM_CAPACITY);
        Self {
            order: 0,
            failure: None,
            state: State::Requested,
            pressure: None,
            divisor: 1,
            prime_frames: profile.music_prime_frames.clamp(1, PCM_CAPACITY),
            fill_frames: profile.music_fill_frames.clamp(1, PCM_CAPACITY),
            stream: None,
            decoder: None,
            lease: None,
            tx: SyncCell::new(tx),
            rx: Some(SyncCell::new(rx)),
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
        self.prepare(
            async {
                #[cfg(feature = "cooked")]
                source
                    .request_product(product, &nara_asset::SegmentCancellation::default())
                    .await
                    .map_err(|e| AudioError::ClipLoadFailed(e.to_string()))?;
                Ok(())
            },
            || AudioStream::from_asset_source(source, product).map_err(AudioError::from),
        )
        .await
    }
    async fn prepare(
        &mut self,
        residency: impl Future<Output = Result<(), AudioError>>,
        open: impl FnOnce() -> Result<AudioStream, AudioError>,
    ) -> Result<(), AudioError> {
        if !matches!(
            self.state,
            State::Requested | State::Failed | State::Cancelled
        ) {
            return Err(AudioStreamError::SourceChanged.into());
        }
        if self.stream.is_some() {
            let (tx, rx) = rtrb::RingBuffer::new(PCM_CAPACITY);
            self.tx = SyncCell::new(tx);
            self.rx = Some(SyncCell::new(rx));
            self.progress = Default::default();
            self.failure = None;
            self.stream = None;
            self.cursor = 0;
        }
        self.state = State::RequestingResidency;
        let guard = Opening(&mut self.state);
        let opened = residency.await.and_then(|()| {
            *guard.0 = State::Opening;
            open()
        });
        match opened {
            Ok(stream) => {
                self.stream = Some(stream);
                *guard.0 = State::Seeking;
                Ok(())
            }
            Err(error) => {
                *guard.0 = State::Failed;
                Err(error)
            }
        }
    }
    pub fn from_stream(stream: AudioStream) -> Self {
        Self::from_stream_with_profile(stream, crate::AudioRuntimeProfile::default())
    }
    pub fn from_stream_with_profile(
        stream: AudioStream,
        profile: crate::AudioRuntimeProfile,
    ) -> Self {
        Self {
            stream: Some(stream),
            state: State::Seeking,
            ..Self::with_profile(profile)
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
        self.pressure = Some(mixer.pump.pressure.clone());
        self.divisor = crate::profile::pressure_divisor(mixer.pcm_pressure());
        if mixer.pcm_pressure() == nara_core::MemoryPressureLevel::Critical {
            self.state = State::Cancelled;
            return Err(AudioError::PrefetchCancelled);
        }
        let stamp = mixer.render_control()?.stamp(0);
        let output = mixer.output_identity();
        let epoch = mixer.audio_epoch();
        let lease = mixer.reserve_music_decoder()?;
        self.decoder = Some(SyncCell::new(MusicDecoder::open(
            self.stream.as_ref().unwrap(),
            range.start,
            range.end,
            mixer,
            &lease,
        )?));
        self.lease = Some((lease, output, epoch));
        self.state = State::Priming;
        if let Err(error) = self.fill_up_to((self.prime_frames / self.divisor).max(1)) {
            self.retire();
            self.state = State::Failed;
            return Err(error.into());
        }
        let checked = mixer.render_control().and_then(|control| {
            if control.stamp(0) == stamp {
                Ok(())
            } else {
                Err(AudioError::OutputChanged)
            }
        });
        if checked.is_err() {
            self.retire();
            self.state = State::Failed;
        }
        checked
    }
    pub fn fill(&mut self) -> Result<(), AudioStreamError> {
        if let Some(error) = &self.failure {
            return Err(AudioStreamError::PrefetchFailed(error.clone()));
        }
        if let Some(pressure) = &self.pressure {
            let level = pressure.get();
            if level == nara_core::MemoryPressureLevel::Critical
                && matches!(self.state, State::Priming | State::Ready)
            {
                self.retire();
                self.state = State::Cancelled;
                return Ok(());
            }
            self.divisor = if matches!(self.state, State::Playing | State::Armed) {
                1
            } else {
                crate::profile::pressure_divisor(level)
            };
        }
        self.fill_up_to((self.fill_frames / self.divisor).max(1))
            .map_err(|error| {
                let error = Arc::new(error);
                self.failure = Some(error.clone());
                self.progress.failed.store(true, Ordering::Release);
                self.retire();
                self.state = State::Failed;
                AudioStreamError::PrefetchFailed(error)
            })
    }
    fn fill_up_to(&mut self, limit: usize) -> Result<(), AudioStreamError> {
        let Some(decoder) = &mut self.decoder else {
            return Ok(());
        };
        self.cursor = self.cursor.max(self.progress.phase.load(Ordering::Acquire));
        let tx = self.tx.get_mut();
        let decoder = decoder.get_mut();
        decoder.begin_tick(self.cursor);
        for _ in 0..tx.slots().min(limit) {
            let sample = match decoder.frame(self.cursor) {
                Ok(Some(frame)) => frame,
                Ok(None) | Err(AudioStreamError::DecodeYield) => break,
                Err(e) => return Err(e),
            };
            tx.push((self.cursor, sample)).expect("reserved slot");
            self.cursor += 1;
        }
        if self.state == State::Priming
            && self.cursor >= (self.prime_frames / self.divisor).max(1) as u64
        {
            self.state = State::Ready;
        }
        Ok(())
    }
    pub(super) fn order(&self) -> u64 {
        self.order
    }
    pub(super) fn restart(self) -> Self {
        Self {
            state: State::Seeking,
            stream: self.stream,
            prime_frames: self.prime_frames,
            fill_frames: self.fill_frames,
            ..Self::default()
        }
    }
    pub(super) fn abandoned(&mut self) -> bool {
        self.tx.get_mut().is_abandoned()
    }
    pub(super) fn playing(&mut self) {
        self.state = State::Playing;
    }
    pub(super) fn retire(&mut self) {
        self.state = State::Retiring;
        self.decoder = None;
        self.lease = None;
    }

    pub(super) fn owned_by(&self, output: &OutputIdentity) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|(_, owner, epoch)| owner.matches(output, *epoch))
    }
    pub(super) fn arm(&mut self, order: u64) -> Box<StreamStem> {
        self.order = order;
        self.state = State::Armed;
        Box::new(StreamStem {
            order,
            rx: self.rx.take().unwrap().into_inner(),
            rate: self.stream.as_ref().unwrap().sample_rate(),
            progress: self.progress.clone(),
            sample: None,
            phase_floor: 0,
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
    phase_floor: u64,
    ramp: f32,
    missing: bool,
}
impl StreamStem {
    pub(super) fn failed(&self) -> bool {
        self.progress.failed.load(Ordering::Acquire)
    }
    pub(super) fn on_rate_change(&mut self) {
        // Independent rounding of frame and entry time can move the requested
        // phase behind PCM already consumed by this forward-only reader.
        self.phase_floor = self.progress.phase.load(Ordering::Acquire);
    }
    pub fn sample(&mut self, elapsed: u64, output_rate: u32) -> Frame {
        // Re-enter at the shared transport phase even after silence or a rate change.
        let source = |n: u64| ((n as u128 * self.rate as u128) / output_rate as u128) as u64;
        let requested = source(elapsed);
        let phase = requested.max(self.phase_floor);
        let fraction = if phase == requested {
            ((elapsed as u128 * self.rate as u128) % output_rate as u128) as f32
                / output_rate as f32
        } else {
            0.
        };
        self.progress.phase.store(
            source(elapsed.saturating_add(1)).max(phase),
            Ordering::Release,
        );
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
            // Peek without consuming the next frame. A missing neighbour at
            // the watermark still leaves a valid current sample.
            let next = self
                .rx
                .peek()
                .ok()
                .filter(|(index, _)| *index == phase.saturating_add(1))
                .map_or(frame, |(_, next)| *next);
            return (frame * (1. - fraction) + next * fraction) * self.ramp;
        }
        self.progress.missing.fetch_add(1, Ordering::Relaxed);
        self.missing = true;
        Frame::ZERO
    }
}

#[test]
fn startup_watermark_and_fill_budget_are_independent() {
    let mut mixer = AudioMixer::mock().unwrap();
    for (web, rate) in [(false, 44100), (true, 48000), (true, 96000)] {
        assert!(mixer.set_mock_sample_rate(rate));
        let mut profile = crate::AudioRuntimeProfile::for_web(web);
        assert_eq!(profile.acoustics.gameplay_rays_per_tick, 64);
        profile.music_fill_frames = 13;
        let stream = AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
        let n = stream.frame_count();
        let mut p = MusicPrefetch::from_stream_with_profile(stream, profile);
        p.prime(&mixer, 0..n).unwrap();
        assert_eq!(p.cursor, profile.music_prime_frames as u64);
        p.fill().unwrap();
        assert_eq!(p.cursor, profile.music_prime_frames as u64 + 13);
    }
}

#[test]
fn failed_and_cancelled_open_can_retry() {
    let mut p = MusicPrefetch::default();
    let source = RuntimeAssetSource::from_memory(
        nara_asset::RuntimeAssetMode::Source,
        nara_core::vfs::MemoryAssetSource::new(),
    );
    let id = "0193a100-1111-7000-8000-000000000809".parse().unwrap();
    let product = AssetProductRef::primary(id);
    {
        let mut future = std::pin::pin!(p.prepare(std::future::pending(), || unreachable!()));
        assert!(
            future
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
    }
    assert_eq!(p.state(), State::Cancelled);
    for _ in 0..2 {
        assert!(nara_app::tasks::block_on(p.open(&source, product)).is_err());
        assert_eq!(p.state(), State::Failed);
        assert!(p.stream.is_none());
    }
    let mut files = nara_core::vfs::MemoryAssetSource::new();
    files
        .insert(
            &nara_asset::source::asset_id_path(id),
            crate::stream::test_ogg::fixture(),
        )
        .unwrap();
    let source = RuntimeAssetSource::from_memory(nara_asset::RuntimeAssetMode::Source, files);
    nara_app::tasks::block_on(p.open(&source, product)).unwrap();
    assert_eq!(p.state(), State::Seeking);
}

#[test]
fn a13_pressure_rejects_discardable_work() {
    let mixer = AudioMixer::mock().unwrap();
    let stream = AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
    let n = stream.frame_count();
    mixer
        .pump
        .pressure
        .set(nara_core::MemoryPressureLevel::Elevated);
    let mut current = MusicPrefetch::from_stream(stream.clone());
    current.prime(&mixer, 0..n).unwrap();
    assert_eq!(current.cursor, (current.prime_frames / 2) as u64);
    let mut pending = MusicPrefetch::from_stream(stream.clone());
    pending.prime(&mixer, 0..n).unwrap();
    current.playing();
    mixer
        .pump
        .pressure
        .set(nara_core::MemoryPressureLevel::Critical);
    pending.fill().unwrap();
    assert_eq!(pending.state(), State::Cancelled);
    assert!(pending.decoder.is_none() && pending.lease.is_none());
    let mut extra = MusicPrefetch::from_stream(stream);
    assert!(matches!(
        extra.prime(&mixer, 0..n),
        Err(AudioError::PrefetchCancelled)
    ));
    assert_eq!(extra.state(), State::Cancelled);
    let before = current.cursor;
    current.fill().unwrap();
    assert!(current.cursor > before);
}

#[test]
fn linear_stream_handles_rounded_down_rate_switch_without_a_false_underrun() {
    let (mut tx, rx) = rtrb::RingBuffer::new(8);
    for i in 0..6 {
        tx.push((i, Frame::from_mono(i as f32))).unwrap();
    }
    let mut stem = StreamStem {
        order: 0,
        rx,
        rate: 48000,
        progress: Arc::default(),
        sample: None,
        phase_floor: 0,
        ramp: 1.,
        missing: false,
    };
    assert_eq!(stem.sample(1, 96000).left, 0.5);
    assert_eq!(stem.sample(2, 96000).left, 1.);
    stem.on_rate_change();
    assert_eq!(stem.sample(0, 22050).left, 1.);
    assert_eq!(stem.progress.missing.load(Ordering::Relaxed), 0);
    assert!((stem.sample(1, 22050).left - 48000. / 22050.).abs() < 1e-6);
    assert_eq!(stem.progress.resync.load(Ordering::Relaxed), 0);
}
