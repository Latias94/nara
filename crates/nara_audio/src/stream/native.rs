use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle, Thread},
};

use kira::{
    Frame,
    command::{CommandReader, CommandWriter, command_writer_and_reader},
};

use super::{
    AudioStreamError, StreamDecoder,
    cooperative::DecodedWindow,
    transport::{DecodeErrors, DecodeFailure, ReadRange, SampleWindow, cubic_sample},
};

const BATCH_FRAMES: usize = 1_024;
#[cfg(test)]
const QUEUED_BATCHES: usize = 16;
const MAX_DECODER_THREADS: usize = 64;

static DECODER_THREADS: Mutex<DecoderThreads> = Mutex::new(DecoderThreads {
    workers: Vec::new(),
    reaper: None,
    joining: false,
    preparing: Vec::new(),
});

struct DecoderThreads {
    workers: Vec<DecoderThread>,
    reaper: Option<Thread>,
    joining: bool,
    preparing: Vec<std::sync::Weak<()>>,
}

struct DecoderThread {
    _output_lease: Arc<()>,
    handle: JoinHandle<()>,
    state: Arc<DecoderState>,
}

#[derive(Default)]
struct DecoderState {
    lease: Arc<()>,
    worker: std::sync::OnceLock<Thread>,
    stopping: AtomicBool,
    panicked: AtomicBool,
    exited: AtomicBool,
}

struct DecoderExit<'a> {
    state: &'a DecoderState,
    reaper: Thread,
}

impl Drop for DecoderExit<'_> {
    fn drop(&mut self) {
        self.state.exited.store(true, Ordering::Release);
        self.reaper.unpark();
    }
}

impl super::cooperative::CancelTask for DecoderState {
    fn cancel(&self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }
}

fn spawn_decoder(
    pump: &super::PcmPump,
    output_lease: Arc<()>,
    state: &Arc<DecoderState>,
    run: impl FnOnce(&DecoderState) + Send + 'static,
) -> Result<Thread, AudioStreamError> {
    let reservation = Arc::new(());
    let mut threads = DECODER_THREADS
        .lock()
        .map_err(|_| AudioStreamError::DecoderPanicked)?;
    threads.preparing.retain(|p| p.strong_count() != 0);
    if threads.workers.len() + threads.preparing.len() + usize::from(threads.joining)
        >= MAX_DECODER_THREADS
    {
        return Err(AudioStreamError::DecoderCapacity {
            limit: MAX_DECODER_THREADS,
        });
    }
    let reaper = if let Some(reaper) = &threads.reaper {
        reaper.clone()
    } else {
        // The single supervisor lives for the process. Decoder handles stay under its ownership.
        let reaper = thread::Builder::new()
            .name("nara-audio-stream-reaper".to_owned())
            .spawn(reap_decoders)
            .map_err(AudioStreamError::DecoderThread)?
            .thread()
            .clone();
        threads.reaper = Some(reaper.clone());
        reaper
    };
    threads.preparing.push(Arc::downgrade(&reservation));
    drop(threads);
    // Spawn outside the registry. A failed spawn drops the reservation and
    // decoder here, where a destructor can safely re-enter the scheduler.
    let notify = reaper.clone();
    let worker_state = Arc::clone(state);
    let handle = thread::Builder::new()
        .name("nara-audio-stream".to_owned())
        .spawn(move || {
            let _exit = DecoderExit {
                state: &worker_state,
                reaper,
            };
            run(&worker_state);
        })
        .map_err(AudioStreamError::DecoderThread)?;
    let thread = handle.thread().clone();
    state
        .worker
        .set(thread.clone())
        .expect("one worker per decoder");
    pump.register_cancel(state.clone());
    // A worker can exit before registration. Publish its join handle before
    // notifying the supervisor again, including during teardown after poison.
    let mut threads = DECODER_THREADS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    drop(reservation);
    threads.workers.push(DecoderThread {
        _output_lease: output_lease,
        handle,
        state: Arc::clone(state),
    });
    drop(threads);
    notify.unpark();
    Ok(thread)
}

fn reap_decoders() {
    loop {
        let mut threads = DECODER_THREADS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(index) = threads
            .workers
            .iter()
            .position(|worker| worker.state.exited.load(Ordering::Acquire))
        else {
            drop(threads);
            thread::park();
            continue;
        };
        let worker = threads.workers.swap_remove(index);
        threads.joining = true;
        drop(threads);
        let _ = worker.handle.join();
        DECODER_THREADS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .joining = false;
    }
}

#[derive(Clone, Copy)]
struct ReadRequest {
    range: ReadRange,
    generation: u64,
}

/// Receives bounded PCM batches. A seek or loop edit replaces the queued read at the new cursor.
pub(super) struct NativeWindow {
    request: ReadRequest,
    requests: CommandWriter<ReadRequest>,
    batches: Consumer,
    state: Arc<DecoderState>,
    worker: Thread,
    previous: Option<Pcm>,
    current: Option<Pcm>,
}

#[derive(Clone, Copy)]
struct PcmBatch {
    generation: u64,
    pcm: Option<Pcm>,
}

#[derive(Clone, Copy)]
struct Pcm {
    offset: u64,
    len: usize,
    frames: [Frame; BATCH_FRAMES],
}

struct Producer(rtrb::Producer<PcmBatch>);
type Consumer = rtrb::Consumer<PcmBatch>;

fn pcm_queue(capacity: usize) -> (Producer, Consumer) {
    let (tx, rx) = rtrb::RingBuffer::new(capacity);
    (Producer(tx), rx)
}

impl Producer {
    fn try_publish(&mut self, batch: impl FnOnce() -> PcmBatch) -> bool {
        !self.0.is_full() && self.0.push(batch()).is_ok()
    }
}

impl Pcm {
    fn read(window: &mut DecodedWindow, offset: u64) -> Result<Self, AudioStreamError> {
        let mut pcm = Self {
            offset,
            len: 0,
            frames: [Frame::ZERO; BATCH_FRAMES],
        };
        for frame in &mut pcm.frames {
            let Some(decoded) = window.frame(offset + pcm.len as u64)? else {
                break;
            };
            *frame = decoded;
            pcm.len += 1;
        }
        Ok(pcm)
    }

    fn frame(&self, offset: u64) -> Option<Frame> {
        let index = offset.checked_sub(self.offset)?;
        (index < self.len as u64).then(|| self.frames[index as usize])
    }
}

impl NativeWindow {
    fn frame(&mut self, offset: u64) -> Result<Option<Frame>, DecodeFailure> {
        if let Some(frame) = self
            .current
            .as_ref()
            .and_then(|pcm| pcm.frame(offset))
            .or_else(|| self.previous.as_ref().and_then(|pcm| pcm.frame(offset)))
        {
            return Ok(Some(frame));
        }

        for _ in 0..self.batches.buffer().capacity() {
            let Ok(batch) = self.batches.pop() else {
                break;
            };
            self.worker.unpark();
            if batch.generation != self.request.generation {
                continue;
            }
            let pcm = batch.pcm.ok_or(DecodeFailure::Staged)?;
            let sample = pcm.frame(offset);
            self.previous = self.current.replace(pcm);
            if sample.is_some() {
                return Ok(sample);
            }
        }
        Ok(None)
    }
}

impl SampleWindow for NativeWindow {
    fn new(
        decoder: StreamDecoder,
        range: ReadRange,
        mut errors: DecodeErrors,
        pump: &super::PcmPump,
    ) -> Result<Self, AudioStreamError> {
        // Register before preparation. DecoderThread holds state through join,
        // even when a changed output rejects publication and drops the window.
        let output_lease = pump
            .task_lease()
            .map_err(|_| AudioStreamError::SourceChanged)?;
        let state = Arc::new(DecoderState {
            lease: pump.reservation.clone().unwrap_or_default(),
            ..Default::default()
        });
        // Prime the initial packet before admission so an invalid start cannot replace current BGM.
        let window = DecodedWindow::new(decoder, range)?;
        let (send, batches) = pcm_queue(pump.budget.native_batches);
        let (requests, read_requests) = command_writer_and_reader();
        let worker = spawn_decoder(pump, output_lease, &state, move |state| {
            if let Err(_panic) = catch_unwind(AssertUnwindSafe(|| {
                prefetch(
                    window,
                    send,
                    read_requests,
                    &state.stopping,
                    &mut |_, err| errors.stage(err),
                );
            })) {
                errors.stage(AudioStreamError::DecoderPanicked);
                state.panicked.store(true, Ordering::Release);
            }
        })?;
        Ok(Self {
            request: ReadRequest {
                range,
                generation: 0,
            },
            requests,
            batches,
            state,
            worker,
            previous: None,
            current: None,
        })
    }

    fn reset(&mut self, range: ReadRange) {
        self.request = ReadRequest {
            range,
            generation: self.request.generation.wrapping_add(1),
        };
        self.previous = None;
        self.current = None;
        // Discard exactly the visible prefix. Later publications still carry their generation.
        let ready = self.batches.slots();
        self.batches.read_chunk(ready).unwrap().commit_all();
        self.requests.write(self.request);
        self.worker.unpark();
    }

    fn sample(&mut self, offset: u64, fraction: f32) -> Result<Option<Frame>, DecodeFailure> {
        // A terminated worker cannot service any generation. The staged error is already visible.
        if self.state.panicked.load(Ordering::Acquire) {
            return Err(DecodeFailure::Staged);
        }
        cubic_sample(self.request.range, offset, fraction, |index| {
            self.frame(index)
        })
    }

    fn decoder_lease(&self) -> std::sync::Weak<()> {
        Arc::downgrade(&self.state.lease)
    }
    fn stop(&self) {
        self.state.stopping.store(true, Ordering::Release);
        self.worker.unpark();
    }
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        self.stop();
    }
}

/// File I/O and decoding share the bounded native worker pool. Control consumes
/// only complete batches and publishes a new read origin after a long stall.
pub(super) struct MusicWorker {
    window: NativeWindow,
    range: ReadRange,
    base: u64,
    next: u64,
    errors: rtrb::Consumer<(Option<u64>, AudioStreamError)>,
}
impl MusicWorker {
    pub(super) fn open(
        stream: super::AudioStream,
        range: ReadRange,
        pump: &super::PcmPump,
        lease: Arc<()>,
    ) -> Result<Self, AudioStreamError> {
        let output_lease = pump
            .task_lease()
            .map_err(|_| AudioStreamError::SourceChanged)?;
        let state = Arc::new(DecoderState {
            lease,
            ..Default::default()
        });
        let (send, batches) = pcm_queue(pump.budget.native_batches);
        let (requests, read_requests) = command_writer_and_reader();
        let (mut failures, errors) = rtrb::RingBuffer::new(8);
        let worker = spawn_decoder(pump, output_lease, &state, move |state| {
            let result = catch_unwind(AssertUnwindSafe(|| {
                let decoder = super::open_decoder(&stream)?;
                let window = DecodedWindow::new(decoder, range)?;
                prefetch(
                    window,
                    send,
                    read_requests,
                    &state.stopping,
                    &mut |generation, err| {
                        let _ = failures.push((Some(generation), err));
                    },
                );
                Ok::<_, AudioStreamError>(())
            }));
            match result {
                Err(_) => state.panicked.store(true, Ordering::Release),
                Ok(Err(e)) => {
                    let _ = failures.push((None, e));
                }
                Ok(Ok(())) => {}
            }
        })?;
        let window = NativeWindow {
            request: ReadRequest {
                range,
                generation: 0,
            },
            requests,
            batches,
            state,
            worker,
            previous: None,
            current: None,
        };
        Ok(Self {
            window,
            range,
            base: 0,
            next: 0,
            errors,
        })
    }
    fn pop_current_error(&mut self) -> Option<AudioStreamError> {
        let current = self.window.request.generation;
        while let Ok((generation, error)) = self.errors.pop() {
            if generation.is_none() || generation == Some(current) {
                return Some(error);
            }
        }
        None
    }
    pub(super) fn request(&mut self, phase: u64) {
        if phase.saturating_sub(self.next)
            > (self.window.batches.buffer().capacity() * BATCH_FRAMES) as u64
        {
            self.base = phase;
            self.next = phase;
            self.window.reset(ReadRange {
                start: self.range.frame(phase).unwrap(),
                ..self.range
            });
        }
    }
    pub(super) fn frame(&mut self, phase: u64) -> Result<Option<Frame>, AudioStreamError> {
        if self.window.state.stopping.load(Ordering::Acquire) {
            return Err(AudioStreamError::SourceChanged);
        }
        if let Some(error) = self.pop_current_error() {
            return Err(error);
        }
        if self.window.state.panicked.load(Ordering::Acquire) {
            return Err(AudioStreamError::DecoderPanicked);
        }
        let sample = self.window.frame(phase - self.base).map_err(|_| {
            self.pop_current_error()
                .unwrap_or(AudioStreamError::DecoderPanicked)
        })?;
        if sample.is_none() && self.window.state.exited.load(Ordering::Acquire) {
            if let Some(error) = self.pop_current_error() {
                return Err(error);
            }
            return Err(AudioStreamError::DecoderPanicked);
        }
        if sample.is_some() {
            self.next = phase + 1;
        }
        Ok(sample)
    }
}
fn prefetch(
    mut window: DecodedWindow,
    mut send: Producer,
    mut requests: CommandReader<ReadRequest>,
    stopping: &AtomicBool,
    on_error: &mut impl FnMut(u64, AudioStreamError),
) {
    let mut generation = 0;
    let mut offset = 0;
    let mut ended = false;
    let mut pending = None;
    while !stopping.load(Ordering::Acquire) {
        if let Some(request) = requests.read() {
            window.reset(request.range);
            generation = request.generation;
            offset = 0;
            ended = false;
            pending = None;
        }
        // Never decode a speculative extra batch when the bounded ring is full.
        if pending.is_none() && !ended && !send.0.is_full() {
            match Pcm::read(&mut window, offset) {
                Ok(pcm) => {
                    offset += pcm.len as u64;
                    ended = pcm.len < BATCH_FRAMES;
                    if pcm.len != 0 {
                        pending = Some(PcmBatch {
                            generation,
                            pcm: Some(pcm),
                        });
                    }
                }
                Err(error) => {
                    on_error(generation, error);
                    pending = Some(PcmBatch {
                        generation,
                        pcm: None,
                    });
                    ended = true;
                }
            }
        }
        if let Some(batch) = pending
            && send.try_publish(|| batch)
        {
            pending = None;
            continue;
        }
        // The wake token survives a consume, reset or stop racing this wait.
        // The callback only publishes state and signals the worker that owns the file.
        thread::park();
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use kira::{info::MockInfoBuilder, sound::Sound};

    use super::*;
    use crate::{
        AudioStream, AudioStreamSettings, PlaybackState,
        stream::{test_ogg, transport::StreamSoundData},
    };

    use crate::test_allocations::CALLBACK_ALLOCATIONS;

    fn error_batch(generation: u64) -> PcmBatch {
        PcmBatch {
            generation,
            pcm: None,
        }
    }

    #[test]
    fn queue_exposes_only_committed_slots_and_preserves_fifo_at_capacity() {
        let (mut producer, mut consumer) = pcm_queue(QUEUED_BATCHES);
        assert!(producer.try_publish(|| {
            assert!(consumer.pop().is_err());
            error_batch(0)
        }));
        for index in 1..QUEUED_BATCHES {
            assert!(producer.try_publish(|| error_batch(index as u64)));
        }
        assert!(!producer.try_publish(|| panic!("full queue attempted to publish")));
        assert_eq!(consumer.pop().unwrap().generation, 0);
        assert!(producer.try_publish(|| error_batch(QUEUED_BATCHES as u64)));
        for index in 1..=QUEUED_BATCHES {
            assert_eq!(consumer.pop().unwrap().generation, index as u64);
        }
        assert!(consumer.pop().is_err());
    }

    #[test]
    fn reset_and_late_stale_failure_require_no_callback_allocation_or_free() {
        let range = ReadRange {
            start: 0,
            end: 8_000,
            loop_start: None,
        };
        let (mut producer, batches) = pcm_queue(QUEUED_BATCHES);
        let (requests, mut reader) = command_writer_and_reader();
        let mut window = NativeWindow {
            request: ReadRequest {
                range,
                generation: 0,
            },
            requests,
            batches,
            state: Arc::new(DecoderState::default()),
            worker: thread::current(),
            previous: None,
            current: None,
        };
        assert!(producer.try_publish(|| error_batch(0)));
        assert!(producer.try_publish(|| {
            CALLBACK_ALLOCATIONS.set(Some(0));
            window.reset(range);
            let allocations = CALLBACK_ALLOCATIONS.replace(None);
            assert_eq!(allocations, Some(0));
            error_batch(0)
        }));
        assert_eq!(reader.read().unwrap().generation, 1);
        CALLBACK_ALLOCATIONS.set(Some(0));
        let stale = window.sample(0, 0.0);
        let allocations = CALLBACK_ALLOCATIONS.replace(None);
        assert_eq!(allocations, Some(0));
        assert!(stale.unwrap().is_none());

        assert!(producer.try_publish(|| error_batch(1)));
        CALLBACK_ALLOCATIONS.set(Some(0));
        let current = window.sample(0, 0.0);
        let allocations = CALLBACK_ALLOCATIONS.replace(None);
        assert_eq!(allocations, Some(0));
        assert!(matches!(current, Err(DecodeFailure::Staged)));
    }

    #[test]
    fn native_decoder_preserves_the_decode_detail_through_callback_failure() {
        let stream = AudioStream::from_bytes(test_ogg::corrupt_middle_page()).unwrap();
        let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
        let settings = AudioStreamSettings::default().resolve(stream.info).unwrap();
        let (mut sound, mut handle) = StreamSoundData::<NativeWindow>::new(decoder, settings)
            .into_stream()
            .unwrap();
        let info = MockInfoBuilder::new().build();
        let mut out = [Frame::ZERO; 128];
        let deadline = Instant::now() + Duration::from_secs(3);
        while handle.state() == PlaybackState::Playing {
            assert!(Instant::now() < deadline, "no failure from decoder");
            assert!(handle.pop_error().is_none());
            let position = handle.position();
            CALLBACK_ALLOCATIONS.set(Some(0));
            sound.process(&mut out, 1.0 / 8_000.0, &info);
            let allocations = CALLBACK_ALLOCATIONS.replace(None);
            assert_eq!(allocations, Some(0));
            if handle.position() == position && !sound.finished() {
                thread::yield_now();
            }
        }
        assert_eq!(handle.state(), PlaybackState::Failed);
        assert!(
            matches!(handle.pop_error(), Some(AudioStreamError::Decode(message))
            if message.contains("gap in Ogg audio"))
        );
        assert!(handle.pop_error().is_none());
    }

    #[test]
    fn native_asset_slice_stream_renders_with_zero_callback_allocations() {
        let cooked = crate::cook_audio(&test_ogg::opus_fixture()).unwrap();
        let reopenable: Arc<dyn nara_core::ReopenableBytes> =
            Arc::new(nara_core::PositionalBytes::new(Arc::new(cooked)));
        let stream = AudioStream::from_reopenable_naud(reopenable).unwrap();
        let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
        let settings = AudioStreamSettings::default().resolve(stream.info).unwrap();
        let (mut sound, mut handle) = StreamSoundData::<NativeWindow>::new(decoder, settings)
            .into_stream()
            .unwrap();
        let info = MockInfoBuilder::new().build();
        let mut out = [Frame::ZERO; 128];
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_audio = false;
        while handle.position() < 0.05 {
            assert!(Instant::now() < deadline, "asset-slice decoder stalled");
            assert!(handle.pop_error().is_none());
            let prev_pos = handle.position();
            CALLBACK_ALLOCATIONS.set(Some(0));
            sound.process(&mut out, 1.0 / 48_000.0, &info);
            let allocations = CALLBACK_ALLOCATIONS.replace(None);
            assert_eq!(allocations, Some(0));
            if out.iter().any(|frame| frame.left.abs() > 1e-4) {
                saw_audio = true;
            }
            if handle.position() == prev_pos && !sound.finished() {
                thread::yield_now();
            }
        }
        assert!(saw_audio, "expected decoded PCM from AssetSlice stream");
        assert!(handle.pop_error().is_none());
    }
}

#[cfg(test)]
#[path = "../../tests/unit/stream/native_retirement.rs"]
mod retirement_tests;

#[test]
fn music_worker_seeks_to_requested_loop_phase_after_long_stall() {
    let stream = super::AudioStream::from_bytes(super::test_ogg::fixture()).unwrap();
    let range = ReadRange {
        start: 0,
        end: stream.frame_count(),
        loop_start: Some(0),
    };
    let pump = super::PcmPump::default();
    let mut worker = MusicWorker::open(stream.clone(), range, &pump, Arc::default()).unwrap();
    let phase = range.end as u64 * 1000 + 1200;
    worker.request(phase);
    let mut reference = DecodedWindow::new(super::open_decoder(&stream).unwrap(), range).unwrap();
    let expected = reference.frame(1200).unwrap().unwrap();
    let start = std::time::Instant::now();
    loop {
        if let Some(actual) = worker.frame(phase).unwrap() {
            assert_eq!(actual, expected);
            break;
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        thread::yield_now();
    }
    assert_eq!(worker.base, phase);
}
