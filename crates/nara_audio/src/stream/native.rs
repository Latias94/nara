use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    },
    thread,
    time::Duration,
};

use kira::{
    Frame,
    command::{CommandReader, CommandWriter, command_writer_and_reader},
    interpolate_frame,
};

use super::{
    AudioStreamError, StreamDecoder,
    cooperative::DecodedWindow,
    transport::{self, ReadRange, SampleWindow},
};

const BATCH_FRAMES: usize = 1_024;
const QUEUED_BATCHES: usize = 16;

pub(super) type StreamSoundData = transport::StreamSoundData<NativeWindow>;

#[derive(Clone, Copy)]
struct ReadRequest {
    range: ReadRange,
    generation: u64,
}

/// Receives bounded PCM batches. A seek or loop edit replaces the queued read at the new cursor.
pub(super) struct NativeWindow {
    request: ReadRequest,
    requests: CommandWriter<ReadRequest>,
    batches: Receiver<Batch>,
    running: Arc<AtomicBool>,
    previous: Option<Pcm>,
    current: Option<Pcm>,
}

struct Batch {
    generation: u64,
    pcm: Result<Pcm, Box<AudioStreamError>>,
}

struct Pcm {
    offset: u64,
    len: usize,
    frames: [Frame; BATCH_FRAMES],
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
    fn frame(&mut self, offset: u64) -> Result<Option<Frame>, Box<AudioStreamError>> {
        if self.request.range.exhausted(offset) {
            return Ok(Some(Frame::ZERO));
        }
        if let Some(frame) = self
            .current
            .as_ref()
            .and_then(|pcm| pcm.frame(offset))
            .or_else(|| self.previous.as_ref().and_then(|pcm| pcm.frame(offset)))
        {
            return Ok(Some(frame));
        }

        for _ in 0..QUEUED_BATCHES {
            let Ok(batch) = self.batches.try_recv() else {
                break;
            };
            if batch.generation != self.request.generation {
                continue;
            }
            let pcm = batch.pcm?;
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
    fn new(decoder: StreamDecoder, range: ReadRange) -> Result<Self, AudioStreamError> {
        // Prime the initial packet before admission so an invalid start cannot replace current BGM.
        let window = DecodedWindow::new(decoder, range)?;
        let (send, batches) = sync_channel(QUEUED_BATCHES);
        let (requests, read_requests) = command_writer_and_reader();
        let running = Arc::new(AtomicBool::new(true));
        let active = Arc::clone(&running);
        thread::Builder::new()
            .name("nara-audio-stream".to_owned())
            .spawn(move || prefetch(window, send, read_requests, &active))
            .map_err(AudioStreamError::DecoderThread)?;
        Ok(Self {
            request: ReadRequest {
                range,
                generation: 0,
            },
            requests,
            batches,
            running,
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
        for _ in 0..QUEUED_BATCHES {
            if self.batches.try_recv().is_err() {
                break;
            }
        }
        self.requests.write(self.request);
    }

    fn sample(
        &mut self,
        offset: u64,
        fraction: f32,
    ) -> Result<Option<Frame>, Box<AudioStreamError>> {
        let offsets = [
            offset.checked_sub(1),
            Some(offset),
            Some(offset + 1),
            Some(offset + 2),
        ];
        let mut frames = [Frame::ZERO; 4];
        for (frame, index) in frames.iter_mut().zip(offsets) {
            if let Some(index) = index {
                let Some(sample) = self.frame(index)? else {
                    return Ok(None);
                };
                *frame = sample;
            }
        }
        let [previous, current, next, lookahead] = frames;
        Ok(Some(interpolate_frame(
            previous, current, next, lookahead, fraction,
        )))
    }

    fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        self.stop();
    }
}

fn prefetch(
    mut window: DecodedWindow,
    send: SyncSender<Batch>,
    mut requests: CommandReader<ReadRequest>,
    running: &AtomicBool,
) {
    let mut generation = 0;
    let mut offset = 0;
    let mut ended = false;
    let mut pending = None;
    while running.load(Ordering::Relaxed) {
        if let Some(request) = requests.read() {
            window.reset(request.range);
            generation = request.generation;
            offset = 0;
            ended = false;
            pending = None;
        }
        if pending.is_none() && !ended {
            let pcm = Pcm::read(&mut window, offset).map_err(Box::new);
            let len = pcm.as_ref().map_or(0, |pcm| pcm.len);
            offset += len as u64;
            ended = len < BATCH_FRAMES;
            if len != 0 || pcm.is_err() {
                pending = Some(Batch { generation, pcm });
            }
        }
        if let Some(batch) = pending.take() {
            match send.try_send(batch) {
                Ok(()) => continue,
                Err(TrySendError::Full(batch)) => pending = Some(batch),
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
}
