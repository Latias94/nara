use std::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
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
    transport::{DecodeFailure, ReadRange, SampleWindow, Shared, cubic_sample},
};

const BATCH_FRAMES: usize = 1_024;
const QUEUED_BATCHES: usize = 16;
const MAX_DECODER_THREADS: usize = 64;

static DECODER_THREADS: Mutex<DecoderThreads> = Mutex::new(DecoderThreads {
    workers: Vec::new(),
    reaper: None,
    joining: false,
});

struct DecoderThreads {
    workers: Vec<DecoderThread>,
    reaper: Option<Thread>,
    joining: bool,
}

struct DecoderThread {
    handle: JoinHandle<()>,
    state: Arc<DecoderState>,
}

#[derive(Default)]
struct DecoderState {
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

fn spawn_decoder(
    state: &Arc<DecoderState>,
    run: impl FnOnce(&DecoderState) + Send + 'static,
) -> Result<Thread, AudioStreamError> {
    let mut threads = DECODER_THREADS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if threads.workers.len() + usize::from(threads.joining) >= MAX_DECODER_THREADS {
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
    threads.workers.push(DecoderThread {
        handle,
        state: Arc::clone(state),
    });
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

struct Queue {
    slots: [UnsafeCell<MaybeUninit<PcmBatch>>; QUEUED_BATCHES],
    write_idx: AtomicUsize,
    read_idx: AtomicUsize,
}

// SAFETY: Only Producer writes a slot and only Consumer reads it. They acquire the other
// endpoint's progress before accessing the slot and release their own progress afterward.
unsafe impl Sync for Queue {}

struct Producer(Arc<Queue>);
struct Consumer(Arc<Queue>);

fn pcm_queue() -> (Producer, Consumer) {
    let queue = Arc::new(Queue {
        slots: std::array::from_fn(|_| UnsafeCell::new(MaybeUninit::uninit())),
        write_idx: AtomicUsize::new(0),
        read_idx: AtomicUsize::new(0),
    });
    (Producer(Arc::clone(&queue)), Consumer(queue))
}

impl Producer {
    fn try_publish(&mut self, batch: impl FnOnce() -> PcmBatch) -> bool {
        let queue = &self.0;
        let write = queue.write_idx.load(Ordering::Relaxed);
        let read = queue.read_idx.load(Ordering::Acquire);
        if write.wrapping_sub(read) == QUEUED_BATCHES {
            return false;
        }
        let value = batch();
        // SAFETY: The consumer has released this slot, or it has never been written.
        unsafe { (*queue.slots[write % QUEUED_BATCHES].get()).write(value) };
        queue
            .write_idx
            .store(write.wrapping_add(1), Ordering::Release);
        true
    }
}

impl Consumer {
    fn pop(&mut self) -> Option<PcmBatch> {
        let queue = &self.0;
        let read = queue.read_idx.load(Ordering::Relaxed);
        if read == queue.write_idx.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: The producer initialized and released this slot, and cannot reuse it yet.
        let batch = unsafe { (*queue.slots[read % QUEUED_BATCHES].get()).assume_init_read() };
        queue
            .read_idx
            .store(read.wrapping_add(1), Ordering::Release);
        Some(batch)
    }

    fn discard_published(&mut self) {
        let queue = &self.0;
        let write = queue.write_idx.load(Ordering::Acquire);
        queue.read_idx.store(write, Ordering::Release);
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

        for _ in 0..QUEUED_BATCHES {
            let Some(batch) = self.batches.pop() else {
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
        shared: &Arc<Shared>,
        _: &super::PcmPump,
    ) -> Result<Self, AudioStreamError> {
        // Prime the initial packet before admission so an invalid start cannot replace current BGM.
        let window = DecodedWindow::new(decoder, range)?;
        let (send, batches) = pcm_queue();
        let (requests, read_requests) = command_writer_and_reader();
        let state = Arc::new(DecoderState::default());
        let shared = Arc::clone(shared);
        let worker = spawn_decoder(&state, move |state| {
            if let Err(_panic) = catch_unwind(AssertUnwindSafe(|| {
                prefetch(window, send, read_requests, &state.stopping, &shared);
            })) {
                shared.stage_error(AudioStreamError::DecoderPanicked);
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
        self.batches.discard_published();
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

fn prefetch(
    mut window: DecodedWindow,
    mut send: Producer,
    mut requests: CommandReader<ReadRequest>,
    stopping: &AtomicBool,
    shared: &Shared,
) {
    let mut generation = 0;
    let mut offset = 0;
    let mut ended = false;
    let mut pending = None;
    while !stopping.load(Ordering::Acquire) {
        if let Some(request) = requests.read() {
            shared.discard_error();
            window.reset(request.range);
            generation = request.generation;
            offset = 0;
            ended = false;
            pending = None;
        }
        if pending.is_none() && !ended {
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
                    shared.stage_error(error);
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
        let (mut producer, mut consumer) = pcm_queue();
        assert!(producer.try_publish(|| {
            assert!(consumer.pop().is_none());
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
        assert!(consumer.pop().is_none());
    }

    #[test]
    fn reset_and_late_stale_failure_require_no_callback_allocation_or_free() {
        let range = ReadRange {
            start: 0,
            end: 8_000,
            loop_start: None,
        };
        let (mut producer, batches) = pcm_queue();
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
