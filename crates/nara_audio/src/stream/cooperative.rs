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
        lock_slot(&pump.state.feeders).push(feeder);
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
pub(super) mod tests;
