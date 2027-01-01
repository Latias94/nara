use super::decode::Work;
use kira::Frame;
use std::sync::atomic::{AtomicBool, Ordering};

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

#[cfg(not(target_arch = "wasm32"))]
use super::transport::cubic_sample;
use super::{
    AudioStreamError, StreamDecoder,
    transport::{DecodeErrors, DecodeFailure, ReadRange, SampleWindow},
};

struct PacketWindow {
    decoder: StreamDecoder,
    previous: Packet,
    current: Packet,
    #[cfg(test)]
    seeks: usize,
}

#[derive(Default)]
struct Packet {
    frames: Vec<Frame>,
    start: usize,
}

impl Packet {
    fn sample(&self, index: usize) -> Option<Frame> {
        self.frames.get(index.checked_sub(self.start)?).copied()
    }
}

impl PacketWindow {
    fn new(decoder: StreamDecoder) -> Self {
        Self {
            decoder,
            previous: Packet::default(),
            current: Packet::default(),
            #[cfg(test)]
            seeks: 0,
        }
    }

    fn sample(&mut self, index: usize) -> Result<Frame, AudioStreamError> {
        if let Some(sample) = self.previous.sample(index) {
            return Ok(sample);
        }
        if self.current.frames.is_empty() || index < self.current.start {
            self.seek(index)?;
        }
        loop {
            if let Some(sample) = self.current.sample(index) {
                return Ok(sample);
            }
            let frames = self.decoder.decode_chunk()?;
            self.previous = std::mem::take(&mut self.current);
            self.current = Packet {
                start: self.previous.start + self.previous.frames.len(),
                frames,
            };
        }
    }

    fn seek(&mut self, index: usize) -> Result<(), AudioStreamError> {
        #[cfg(test)]
        {
            self.seeks += 1;
        }
        self.previous = Packet::default();
        // A seek may yield after repositioning the reader. Never resume a
        // sequential read against the previous window in that case.
        self.current = Packet::default();
        self.current = Packet {
            start: self.decoder.seek_packet(index)?,
            frames: self.decoder.decode_chunk()?,
        };
        Ok(())
    }
}

pub(super) struct DecodedWindow {
    packets: PacketWindow,
    range: ReadRange,
    seek_pending: bool,
    last_request: Option<u64>,
}

impl DecodedWindow {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn new(decoder: StreamDecoder, range: ReadRange) -> Result<Self, AudioStreamError> {
        let mut packets = PacketWindow::new(decoder);
        packets.sample(range.start)?;
        Ok(Self {
            packets,
            range,
            seek_pending: false,
            last_request: None,
        })
    }

    pub(super) fn deferred(decoder: StreamDecoder, range: ReadRange) -> Self {
        Self {
            packets: PacketWindow::new(decoder),
            range,
            seek_pending: false,
            last_request: None,
        }
    }
    pub(super) fn begin_tick(&mut self, offset: u64) {
        self.packets.decoder.begin_tick();
        self.request(offset);
    }
    fn request(&mut self, offset: u64) {
        if self.last_request.replace(offset) != Some(offset)
            && let Some(index) = self.range.frame(offset)
            && index.saturating_sub(self.packets.current.start)
                > 2 * super::decode::MAX_PACKET_FRAMES
        {
            self.seek_pending = true;
        }
    }
    pub(super) fn reset(&mut self, range: ReadRange) {
        self.range = range;
        self.seek_pending = true;
    }

    pub(super) fn frame(&mut self, offset: u64) -> Result<Option<Frame>, AudioStreamError> {
        let Some(index) = self.range.frame(offset) else {
            return Ok(None);
        };
        if std::mem::take(&mut self.seek_pending)
            && self.packets.current.sample(index).is_none()
            && self.packets.previous.sample(index).is_none()
        {
            self.packets.seek(index)?;
        }
        self.packets.sample(index).map(Some)
    }
}

/// Only the host pump can access the decoder. The renderer has the other ends
/// of two SPSC channels, no decoder, registry lock or error string ownership.
#[derive(Clone, Default)]
pub(crate) struct PcmPump {
    pub(crate) budget: crate::PcmStreamBudget,
    pub(crate) pressure: crate::profile::PcmPressure,
    state: Arc<PumpState>,
    pub(super) reservation: Option<Arc<()>>,
}

#[derive(Default)]
struct PumpState {
    #[cfg(test)]
    initial_work: Mutex<Option<Work>>,
    cancellations: Mutex<Vec<std::sync::Weak<dyn CancelTask>>>,
    feeders: Mutex<Vec<Feeder>>,
    // One baseline reference per output, independent of the number of pump
    // handles. Native join handles hold their lease through join.
    workers: Arc<()>,
    closing: std::sync::atomic::AtomicBool,
}
// These slots only transfer ownership. Never run cancellation or task destructors
// under a slot lock, even when a previous owner unwound.
fn lock_slot<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

type OpenResult<T> = Result<T, crate::AudioError>;

// Reopening user-provided bytes can unwind here or when the executor resumes
// a task panic during result delivery. Keep both paths inside the player.
pub(super) fn catch_open<T>(open: impl FnOnce() -> OpenResult<T>) -> OpenResult<T> {
    catch_unwind(AssertUnwindSafe(open))
        .unwrap_or_else(|_| Err(AudioStreamError::DecoderPanicked.into()))
}

type PendingTask<T> = Mutex<Option<nara_app::tasks::Task<OpenResult<T>>>>;
pub(super) trait CancelTask: Send + Sync {
    fn cancel(&self);
}
impl<T: Send + 'static> CancelTask for PendingTask<T> {
    fn cancel(&self) {
        let task = lock_slot(self).take();
        drop(task);
    }
}
pub(super) struct OpenTask<T>(Arc<PendingTask<T>>);
impl<T: Send + 'static> OpenTask<T> {
    pub(super) fn is_finished(&self) -> bool {
        lock_slot(&self.0).as_ref().is_none_or(|t| t.is_finished())
    }
    /// Runtime callers take only completed tasks. A close racing delivery wins by taking the handle.
    pub(super) fn finish(self) -> OpenResult<T> {
        let task = lock_slot(&self.0).take();
        let task = task.ok_or(crate::AudioError::OutputChanged)?;
        catch_open(|| nara_app::tasks::block_on(task))
    }
}
impl PcmPump {
    #[cfg(test)]
    pub(super) fn defer_start(&self) {
        let work = Work::spent();
        *lock_slot(&self.state.initial_work) = Some(work);
    }
    pub(super) fn register_open<T: Send + 'static>(
        &self,
        task: nara_app::tasks::Task<OpenResult<T>>,
    ) -> OpenTask<T> {
        let handle = Arc::new(Mutex::new(Some(task)));
        self.register_cancel(handle.clone());
        OpenTask(handle)
    }
    pub(super) fn register_cancel(&self, erased: Arc<dyn CancelTask>) {
        let mut registrations = lock_slot(&self.state.cancellations);
        if self
            .state
            .closing
            .load(std::sync::atomic::Ordering::Acquire)
        {
            drop(registrations);
            erased.cancel();
        } else {
            registrations.retain(|w| w.strong_count() > 0);
            registrations.push(Arc::downgrade(&erased));
        }
    }

    pub(crate) fn same_output(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }
    pub(crate) fn begin_close(&self) {
        self.state
            .closing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let registrations = std::mem::take(&mut *lock_slot(&self.state.cancellations));
        for task in registrations.into_iter().filter_map(|w| w.upgrade()) {
            task.cancel();
        }
    }
    pub(crate) fn task_lease(&self) -> Result<Arc<()>, crate::AudioError> {
        let lease = self.state.workers.clone();
        if self.state.closing.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(crate::AudioError::OutputChanged);
        }
        Ok(lease)
    }
    pub(crate) fn workers_pending(&self) -> bool {
        Arc::strong_count(&self.state.workers) > 1
    }
    pub(crate) fn reap(&self) {
        self.service(None);
    }
    #[cfg(test)]
    pub(crate) fn fill(&self) {
        self.fill_with(&mut Work::default());
    }
    pub(crate) fn fill_with(&self, work: &mut Work) {
        self.service(Some(work));
    }
    fn service(&self, mut work: Option<&mut Work>) {
        let mut batch = FeederBatch {
            registry: &self.state.feeders,
            feeders: std::mem::take(&mut *lock_slot(&self.state.feeders)),
        };
        let mut serviced = 0;
        batch.feeders.retain_mut(|feeder| {
            if feeder.pcm.is_abandoned() {
                return false;
            }
            if let Some(work) = work.as_deref_mut()
                && !work.exhausted()
            {
                let decoder = &mut feeder.decoded.packets.decoder;
                decoder.work = Some(std::mem::take(work));
                let result = catch_unwind(AssertUnwindSafe(|| feeder.fill()));
                *work = feeder.decoded.packets.decoder.work.take().unwrap();
                if result.is_err() {
                    feeder.errors.stage(AudioStreamError::DecoderPanicked);
                    return false;
                }
                serviced += 1;
            }
            true
        });
        // Resume at the first unserviced feeder next time.
        if serviced > 0 && serviced < batch.feeders.len() {
            batch.feeders.rotate_left(serviced);
        }
    }
}

// Move the whole batch out for decode and destruction. Reentrant registrations
// and the unprocessed suffix both survive unwinding through retain_mut.
struct FeederBatch<'a> {
    registry: &'a Mutex<Vec<Feeder>>,
    feeders: Vec<Feeder>,
}
impl Drop for FeederBatch<'_> {
    fn drop(&mut self) {
        let mut registry = lock_slot(self.registry);
        self.feeders.append(&mut registry);
        std::mem::swap(&mut *registry, &mut self.feeders);
    }
}
struct Feeder {
    ready: Arc<AtomicBool>,
    _lease: Arc<()>,
    decoded: DecodedWindow,
    errors: DecodeErrors,
    requests: kira::command::CommandReader<ReadRange>,
    pcm: rtrb::Producer<Option<Frame>>,
    cursor: u64,
    ended: bool,
}
impl Feeder {
    fn fill(&mut self) {
        if let Some(range) = self.requests.read() {
            self.decoded.reset(range);
            self.cursor = 0;
            self.ended = false;
        }
        if self.ended {
            return;
        }
        self.decoded.request(self.cursor);
        self.fill_slice();
    }
    fn fill_slice(&mut self) {
        for _ in 0..self.pcm.slots() {
            if self
                .decoded
                .packets
                .decoder
                .work
                .as_mut()
                .is_some_and(Work::exhausted)
            {
                break;
            }
            let sample = match self.decoded.frame(self.cursor) {
                Ok(Some(frame)) => Some(frame),
                Ok(None) => {
                    self.ended = true;
                    break;
                }
                Err(AudioStreamError::DecodeYield) => break,
                Err(error) => {
                    self.errors.stage(error);
                    self.ended = true;
                    None
                }
            };
            self.pcm
                .push(sample)
                .expect("a single producer owns the reserved PCM slots");
            if self.cursor == 0 && sample.is_some() {
                self.ready.store(true, Ordering::Release);
            }
            self.cursor += 1;
            if self.ended {
                break;
            }
        }
    }
}
pub(super) struct CooperativeWindow {
    ready: Arc<AtomicBool>,
    lease: std::sync::Weak<()>,
    requests: kira::command::CommandWriter<ReadRange>,
    pcm: rtrb::Consumer<Option<Frame>>,
    range: ReadRange,
    samples: [Option<(u64, Frame)>; 4],
    next: u64,
}
impl CooperativeWindow {
    fn frame(&mut self, index: u64) -> Result<Option<Frame>, DecodeFailure> {
        if self.range.exhausted(index) {
            return Ok(None);
        }
        while self.next <= index {
            let Ok(sample) = self.pcm.pop() else {
                if self.pcm.is_abandoned() {
                    return Err(DecodeFailure::Staged);
                }
                return Ok(None);
            };
            self.samples[(self.next % 4) as usize] =
                Some((self.next, sample.ok_or(DecodeFailure::Staged)?));
            self.next += 1;
        }
        Ok(self.samples[(index % 4) as usize]
            .filter(|(cached, _)| *cached == index)
            .map(|(_, sample)| sample))
    }
}
impl SampleWindow for CooperativeWindow {
    fn new(
        decoder: StreamDecoder,
        range: ReadRange,
        errors: DecodeErrors,
        pump: &PcmPump,
    ) -> Result<Self, AudioStreamError> {
        let (tx, pcm) = rtrb::RingBuffer::new(pump.budget.cooperative_frames);
        let (requests, rx) = kira::command::command_writer_and_reader();
        let lease = pump.reservation.clone().unwrap_or_default();
        let ready = Arc::new(AtomicBool::new(false));
        let mut feeder = Feeder {
            ready: ready.clone(),
            _lease: lease.clone(),
            decoded: DecodedWindow::deferred(decoder, range),
            errors,
            requests: rx,
            pcm: tx,
            cursor: 0,
            ended: false,
        };
        // Validate the first sample and prime the queue against the same budget.
        catch_unwind(AssertUnwindSafe(|| {
            feeder.decoded.begin_tick(0);
            #[cfg(test)]
            if let Some(work) = lock_slot(&pump.state.initial_work).take() {
                feeder.decoded.packets.decoder.work = Some(work);
            }
            match feeder.decoded.frame(0) {
                Ok(Some(_)) => feeder.fill_slice(),
                Ok(None) => return Err(AudioStreamError::InvalidStart),
                Err(AudioStreamError::DecodeYield) => (),
                Err(error) => return Err(error),
            }
            Ok(())
        }))
        .map_err(|_| AudioStreamError::DecoderPanicked)??;
        pump.reap();
        pump.state
            .feeders
            .lock()
            .map_err(|_| AudioStreamError::DecoderPanicked)?
            .push(feeder);
        Ok(Self {
            ready,
            lease: Arc::downgrade(&lease),
            requests,
            pcm,
            range,
            samples: Default::default(),
            next: 0,
        })
    }
    fn startup(&self) -> Option<Arc<AtomicBool>> {
        Some(self.ready.clone())
    }
    fn decoder_lease(&self) -> std::sync::Weak<()> {
        self.lease.clone()
    }
    fn reset(&mut self, range: ReadRange) {
        // The single cooperative owner alternates preparation and rendering, so
        // nothing can publish into this queue between the flush and the reset.
        if let Ok(chunk) = self.pcm.read_chunk(self.pcm.slots()) {
            chunk.commit_all();
        }
        self.range = range;
        self.samples = Default::default();
        self.next = 0;
        self.requests.write(range);
    }
    fn sample(&mut self, offset: u64, fraction: f32) -> Result<Option<Frame>, DecodeFailure> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            cubic_sample(self.range, offset, fraction, |index| self.frame(index))
        }
        #[cfg(target_arch = "wasm32")]
        {
            let Some(a) = self.frame(offset)? else {
                return Ok(None);
            };
            let b = if self.range.exhausted(offset + 1) {
                a
            } else if let Some(b) = self.frame(offset + 1)? {
                b
            } else {
                return Ok(None);
            };
            Ok(Some(a * (1. - fraction) + b * fraction))
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::time::Duration;

    use kira::{
        Decibels, Easing, PlaybackRate, Tween,
        info::MockInfoBuilder,
        sound::{Sound, SoundData},
    };

    use crate::{
        AudioBusId, AudioBusMeter, AudioMixer, AudioStream, AudioStreamOptions,
        AudioStreamSettings, PlaybackState, cook_audio,
        mixer::tween,
        stream::{
            test_ogg::{fixture, pages, update_crc},
            transport::{StreamSound, StreamSoundData as WindowSoundData, StreamSoundHandle},
        },
    };

    use super::*;

    type StreamSoundData = WindowSoundData<CooperativeWindow>;

    #[cfg(panic = "unwind")]
    fn poison<T>(slot: &Mutex<T>) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = lock_slot(slot);
            panic!("injected poison");
        }));
        assert!(slot.is_poisoned());
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn poisoned_open_slot_still_delivers_or_cancels_once() {
        let pump = PcmPump::default();
        let open = || pump.register_open(nara_app::tasks::io_pool().spawn(async { Ok(42) }));
        let ready = open();
        poison(&ready.0);
        let _ = ready.is_finished();
        assert_eq!(ready.finish().unwrap(), 42);
        let cancelled = open();
        poison(&cancelled.0);
        poison(&pump.state.cancellations);
        poison(&pump.state.initial_work);
        pump.defer_start();
        pump.begin_close();
        pump.begin_close();
        for task in [cancelled, open()] {
            assert!(task.is_finished());
            assert!(matches!(
                task.finish(),
                Err(crate::AudioError::OutputChanged)
            ));
        }
    }

    #[cfg(all(panic = "unwind", not(target_family = "wasm")))]
    #[test]
    fn poisoned_close_allows_reentrant_task_destruction() {
        struct Probe(PcmPump, std::sync::mpsc::Sender<()>);
        impl Drop for Probe {
            fn drop(&mut self) {
                self.0.begin_close();
                let _ = self.1.send(());
            }
        }
        let pump = PcmPump::default();
        let (done, dropped) = std::sync::mpsc::channel();
        let probe = Probe(pump.clone(), done);
        let task = pump.register_open(nara_app::tasks::io_pool().spawn(async { Ok(probe) }));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !task.is_finished() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        poison(&task.0);
        poison(&pump.state.cancellations);
        let close = std::thread::spawn(move || pump.begin_close());
        dropped.recv_timeout(Duration::from_secs(5)).unwrap();
        close.join().unwrap();
        assert!(lock_slot(&task.0).is_none());
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn panicking_reader_fails_only_its_own_feeder() {
        use std::io::{self, Cursor, Read, Seek, SeekFrom};
        use std::sync::atomic::{AtomicBool, Ordering};
        use symphonia::core::io::MediaSource;
        struct Reader(Cursor<Vec<u8>>, Arc<AtomicBool>);
        impl Read for Reader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0.read(buf)
            }
        }
        impl Seek for Reader {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                assert!(
                    !self.1.load(Ordering::Acquire),
                    "injected cooperative seek panic"
                );
                self.0.seek(pos)
            }
        }
        impl MediaSource for Reader {
            fn is_seekable(&self) -> bool {
                true
            }
            fn byte_len(&self) -> Option<u64> {
                Some(self.0.get_ref().len() as u64)
            }
        }
        let pump = PcmPump::default();
        let make = |flag| {
            let decoder =
                StreamDecoder::open(Box::new(Reader(Cursor::new(fixture()), flag))).unwrap();
            let settings = AudioStreamSettings::default()
                .resolve(decoder.info())
                .unwrap();
            StreamSoundData::new(decoder, settings)
                .with_pump(pump.clone())
                .into_stream()
                .unwrap()
        };
        let panic = Arc::new(AtomicBool::new(false));
        let (mut broken, mut bad) = make(panic.clone());
        let (mut healthy, mut good) = make(Arc::default());
        panic.store(true, Ordering::Release);
        bad.seek_to(23000);
        good.seek_to(16000);
        broken.on_start_processing();
        healthy.on_start_processing();
        pump.fill();
        let info = MockInfoBuilder::new().build();
        let mut block = [Frame::ZERO; 128];
        broken.process(&mut block, 1. / 8000., &info);
        assert_eq!(bad.state(), PlaybackState::Failed);
        assert!(matches!(
            bad.pop_error(),
            Some(AudioStreamError::DecoderPanicked)
        ));
        for _ in 0..40 {
            pump.fill();
            healthy.process(&mut block, 1. / 8000., &info);
        }
        assert_eq!(good.state(), PlaybackState::Playing);
        assert!(good.position() > 2.5);
        assert!(block.iter().any(|f| f.left.abs() > 0.01));
    }

    #[test]
    fn cooperative_vorbis_is_bounded_and_loops_through_the_mixer() {
        let stream = AudioStream::from_cooked(cook_audio(&fixture()).unwrap()).unwrap();
        let open = || StreamDecoder::open(stream.source.open().unwrap()).unwrap();
        let mut window = PacketWindow::new(open());
        for index in 0..stream.info.frames {
            window.sample(index).unwrap();
            for packet in [&window.current, &window.previous] {
                assert!(packet.frames.capacity() <= super::super::decode::MAX_PACKET_FRAMES);
            }
        }

        let ms = Duration::from_millis;
        let mut mixer = AudioMixer::mock().unwrap();
        let pump = mixer.pump.clone();
        let mut voice = mixer
            .sound_bus(&AudioBusId::BGM)
            .unwrap()
            .play(
                StreamSoundData::new(
                    open(),
                    AudioStreamSettings {
                        start_position: ms(2100),
                        loop_region: Some(ms(2200)..ms(2300)),
                        ..Default::default()
                    }
                    .resolve(stream.info)
                    .unwrap(),
                )
                .with_pump(pump.clone()),
            )
            .unwrap();
        let position = |voice: &StreamSoundHandle| Duration::from_secs_f64(voice.position());
        mixer.advance_mock(ms(250));
        assert!(position(&voice.handle).abs_diff(ms(2250)) < ms(1));
        assert!(mixer.meter_snapshot()[&AudioBusId::BGM].peak_left > 0.01);
        mixer.pause_bus(&AudioBusId::BGM).unwrap();
        let paused = position(&voice.handle);
        mixer.advance_mock(ms(350));
        assert_eq!(position(&voice.handle), paused);
        assert_eq!(
            mixer.meter_snapshot()[&AudioBusId::BGM],
            AudioBusMeter::default()
        );
        mixer.resume_bus(&AudioBusId::BGM).unwrap();
        mixer.advance_mock(ms(75));
        assert!(position(&voice.handle).abs_diff(ms(2225)) < ms(1));
        voice.handle.stop(crate::mixer::tween(Duration::ZERO));
        mixer.advance_mock(ms(1));
        assert_eq!(voice.handle.state(), PlaybackState::Stopped);
        assert!(voice.handle.pop_error().is_none());

        let mut tail = mixer
            .sound_bus(&AudioBusId::BGM)
            .unwrap()
            .play(
                StreamSoundData::new(
                    open(),
                    AudioStreamSettings {
                        start_position: ms(2950),
                        ..Default::default()
                    }
                    .resolve(stream.info)
                    .unwrap(),
                )
                .with_pump(pump.clone()),
            )
            .unwrap();
        mixer.advance_mock(ms(100));
        assert_eq!(tail.handle.state(), PlaybackState::Finished);
        assert_eq!(position(&tail.handle), stream.duration());
        assert!(tail.handle.pop_error().is_none());
    }

    pub(in crate::stream) fn bad_packet() -> AudioStream {
        let bytes = fixture();
        let mut pages: Vec<_> = pages(&bytes).into_iter().map(<[u8]>::to_vec).collect();
        let setup = &mut pages[1];
        let body = 27 + usize::from(setup[26]);
        let framing_bit = (setup.len() - 1) * 8 + setup.last().unwrap().ilog2() as usize;
        let mode_count = framing_bit - 41 - 6;
        let mut set_bit = |bit: usize, value: bool| {
            let byte = bit / 8;
            if setup.len() <= byte {
                setup.resize(byte + 1, 0);
            }
            let mask = 1 << (bit % 8);
            setup[byte] = (setup[byte] & !mask) | if value { mask } else { 0 };
        };
        // The fixture has one short-block mode encoded as 41 zero bits. Declare three
        // identical modes so that one of the four mode numbers is invalid.
        set_bit(mode_count + 1, true);
        set_bit(framing_bit, false);
        set_bit(framing_bit + 2 * 41, true);
        setup[body - 1] += 10;
        update_crc(setup);

        let first_audio = &mut pages[2];
        let second_packet = 27 + usize::from(first_audio[26]) + usize::from(first_audio[27]);
        first_audio[second_packet] = 0b110;
        update_crc(first_audio);
        AudioStream::from_bytes(pages.concat()).unwrap()
    }
    #[test]
    fn first_packet_error_leaves_the_previous_bgm_playing() {
        let original = AudioStream::from_bytes(fixture()).unwrap();
        let corrupt = bad_packet();
        assert_eq!(corrupt.format(), original.format());
        assert_eq!(corrupt.sample_rate(), original.sample_rate());
        assert!(corrupt.duration() > Duration::from_secs(2));
        let decoder = StreamDecoder::open(corrupt.source.open().unwrap()).unwrap();
        assert!(matches!(
            StreamSoundData::new(
                decoder,
                AudioStreamSettings::default()
                    .resolve(corrupt.info)
                    .unwrap(),
            )
            .into_sound(),
            Err(AudioStreamError::Decode(_))
        ));

        let mut mixer = AudioMixer::mock().unwrap();
        let settings = AudioStreamSettings {
            start_position: Duration::from_millis(2_100),
            ..Default::default()
        };
        mixer
            .crossfade_bgm(&original, settings, Duration::ZERO)
            .unwrap();
        let original_position = mixer.bgm_playback().unwrap().position();
        assert!(
            mixer
                .crossfade_bgm(&corrupt, AudioStreamSettings::default(), Duration::ZERO)
                .is_err()
        );
        assert_eq!(
            mixer.bgm_playback().unwrap().state(),
            crate::PlaybackState::Playing
        );
        mixer.advance_mock(Duration::from_millis(1));
        assert!(mixer.bgm_playback().unwrap().position() > original_position);
    }

    #[test]
    fn one_service_budget_covers_all_feeders_and_refill_blocks() {
        let pump = PcmPump::default();
        let stream = AudioStream::from_bytes(fixture()).unwrap();
        let mut voices = Vec::new();
        for _ in 0..8 {
            pump.defer_start();
            let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
            voices.push(
                StreamSoundData::new(
                    decoder,
                    AudioStreamSettings::default().resolve(stream.info).unwrap(),
                )
                .with_pump(pump.clone())
                .into_stream()
                .unwrap(),
            );
        }
        let mut work = Work::default();
        for _ in 0..12 * 8 {
            pump.fill_with(&mut work);
        }
        assert_eq!(work.packets, super::super::decode::PACKET_BUDGET);
        assert!(voices.iter_mut().any(|(_, h)| !h.ready().unwrap()));
        for _ in 0..8 {
            pump.fill();
        }
        assert!(voices.iter_mut().all(|(_, h)| h.ready().unwrap()));
    }
    #[test]
    fn critical_pressure_allows_initial_playback_but_denies_extra_prefetch() {
        let mut mixer = AudioMixer::mock().unwrap();
        let stream = AudioStream::from_bytes(fixture()).unwrap();
        mixer
            .pump
            .pressure
            .set(nara_core::MemoryPressureLevel::Critical);
        mixer.pump.budget = mixer.pump.budget.effective(mixer.pcm_pressure());
        mixer
            .crossfade_bgm(&stream, Default::default(), Duration::ZERO)
            .unwrap();
        mixer.advance_mock(Duration::from_millis(10));
        let before = mixer.bgm_playback().unwrap().position();
        assert!(matches!(
            mixer.crossfade_bgm(&stream, Default::default(), Duration::ZERO),
            Err(crate::AudioError::PrefetchCancelled)
        ));
        mixer.advance_mock(Duration::from_millis(10));
        assert!(mixer.bgm_playback().unwrap().position() > before);
    }
    #[test]
    fn delayed_bad_bgm_preserves_previous_playback() {
        let mut m = AudioMixer::mock().unwrap();
        let original = AudioStream::from_bytes(fixture()).unwrap();
        m.crossfade_bgm(&original, Default::default(), Duration::ZERO)
            .unwrap();
        m.advance_mock(Duration::from_millis(10));
        let before = m.bgm_playback().unwrap().position();
        m.pump.defer_start();
        m.crossfade_bgm(&bad_packet(), Default::default(), Duration::ZERO)
            .unwrap();
        assert!(m.preparing_bgm.is_some());
        m.advance_mock(Duration::from_millis(10));
        m.sync_dsp().unwrap();
        assert!(m.bgm_preparation_error().is_some());
        assert!(m.bgm_playback().unwrap().position() > before);
    }
    #[test]
    fn yielded_bgm_starts_once_unless_cancelled_before_publication() {
        for cancel in [true, false] {
            let mut mixer = AudioMixer::mock().unwrap();
            let stream = AudioStream::from_bytes(fixture()).unwrap();
            mixer
                .crossfade_bgm(&stream, Default::default(), Duration::ZERO)
                .unwrap();
            let settings = AudioStreamSettings {
                start_position: Duration::from_secs(1),
                ..Default::default()
            };
            mixer.pump.defer_start();
            mixer
                .crossfade_bgm(&stream, settings, Duration::ZERO)
                .unwrap();
            assert_eq!(mixer.bgm_playback().unwrap().position(), Duration::ZERO);
            if cancel {
                mixer.cancel_bgm_preparation();
            }
            for _ in 0..2 {
                mixer.advance_mock(Duration::from_millis(10));
            }
            let pos = mixer.bgm_playback().unwrap().position();
            assert_eq!(pos > Duration::from_secs(1), !cancel);
            assert!(pos > Duration::ZERO);
            assert!(mixer.preparing_bgm.is_none());
            assert!(mixer.bgm_preparation_error().is_none());
        }
    }
    #[test]
    fn short_loop_across_adjacent_packets_needs_no_steady_state_seeks() {
        let stream = AudioStream::from_bytes(fixture()).unwrap();
        let mut window =
            PacketWindow::new(StreamDecoder::open(stream.source.open().unwrap()).unwrap());
        let mut end = 17_000;
        window.sample(end).unwrap();
        end = window.current.start + window.current.frames.len();
        let mut settings = AudioStreamSettings::default().resolve(stream.info).unwrap();
        settings.start = end - 2;
        settings.loop_region = Some(end - 2..end + 2);
        let pump = PcmPump::default();
        let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
        let (mut sound, handle) = StreamSoundData::new(decoder, settings)
            .with_pump(pump.clone())
            .into_stream()
            .unwrap();
        let seeks = || lock_slot(&pump.state.feeders)[0].decoded.packets.seeks;
        let initial = seeks();
        let info = MockInfoBuilder::new().build();
        let dt = 0.5 / f64::from(stream.info.sample_rate);
        for _ in 0..64 * 4 {
            for _ in 0..2 {
                assert!(sound.process_one(dt, &info).left.is_finite());
            }
            pump.fill();
        }
        assert_eq!(seeks(), initial);
        assert_eq!(handle.state(), PlaybackState::Playing);
    }

    #[test]
    fn repeated_stop_and_rapid_crossfade_never_raise_outgoing_gain() {
        let stream = AudioStream::from_bytes(fixture()).unwrap();
        let pump = PcmPump::default();
        let make = |fade_in| {
            let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
            let mut settings = AudioStreamSettings::default().resolve(stream.info).unwrap();
            settings.fade_in = Duration::from_secs(fade_in);
            StreamSoundData::new(decoder, settings)
                .with_pump(pump.clone())
                .into_stream()
                .unwrap()
        };
        let (mut a, mut a_handle) = make(0);
        let (mut b, mut b_handle) = make(1);
        let (mut c, _c_handle) = make(1);
        let stop = |sound: &mut StreamSound<CooperativeWindow>, handle: &mut StreamSoundHandle| {
            let before = sound.gain();
            handle.stop(Tween {
                easing: Easing::InPowi(4),
                ..tween(Duration::from_secs(1))
            });
            sound.on_start_processing();
            assert_eq!(sound.gain(), before);
        };
        let info = MockInfoBuilder::new().build();
        stop(&mut a, &mut a_handle);
        for frame in 0..1_100 {
            pump.fill();
            if frame == 50 {
                stop(&mut b, &mut b_handle);
            }
            if frame == 90 {
                stop(&mut a, &mut a_handle);
                stop(&mut b, &mut b_handle);
            }
            for (sound, fading) in [(&mut a, true), (&mut b, frame >= 50), (&mut c, false)] {
                let before = sound.gain();
                sound.process_one(0.001, &info);
                if fading {
                    assert!(sound.gain() <= before);
                } else {
                    assert!(sound.gain() >= before);
                }
            }
        }
        assert_eq!(a.gain(), 0.0);
        assert_eq!(b.gain(), 0.0);
        assert_eq!(c.gain(), 1.0);
    }

    #[test]
    fn cooperative_controls_seek_while_paused_and_tween_on_the_voice_clock() {
        let stream = AudioStream::from_bytes(fixture()).unwrap();
        let ms = Duration::from_millis;
        let settings = AudioStreamSettings {
            start_position: ms(2100),
            loop_region: Some(ms(2100)..ms(2500)),
            ..Default::default()
        }
        .resolve(stream.info)
        .unwrap()
        .with_options(AudioStreamOptions {
            pitch: 2.0,
            paused: true,
        })
        .unwrap();
        let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
        let mut mixer = AudioMixer::mock().unwrap();
        let pump = mixer.pump.clone();
        let mut voice = mixer
            .sound_bus(&AudioBusId::BGM)
            .unwrap()
            .play(StreamSoundData::new(decoder, settings).with_pump(pump))
            .unwrap()
            .handle;

        assert_eq!(voice.state(), PlaybackState::Paused);
        assert_eq!(Duration::from_secs_f64(voice.position()), ms(2100));
        voice.seek_to(17_200);
        voice.set_pitch(PlaybackRate(0.5), tween(ms(40)));
        mixer.advance_mock(ms(100));
        assert_eq!(Duration::from_secs_f64(voice.position()), ms(2150));
        assert_eq!(
            mixer.meter_snapshot()[&AudioBusId::BGM],
            AudioBusMeter::default()
        );

        voice.set_paused(false);
        mixer.advance_mock(ms(40));
        assert!(Duration::from_secs_f64(voice.position()).abs_diff(ms(2200)) < ms(1));
        assert!(mixer.meter_snapshot()[&AudioBusId::BGM].peak_left > 0.01);
        voice.set_volume(Decibels::SILENCE, tween(ms(20)));
        mixer.advance_mock(ms(40));
        assert!(Duration::from_secs_f64(voice.position()).abs_diff(ms(2220)) < ms(1));
        assert_eq!(
            mixer.meter_snapshot()[&AudioBusId::BGM],
            AudioBusMeter::default()
        );
        assert!(voice.pop_error().is_none());
    }
}
