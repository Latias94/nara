use super::*;
use std::collections::VecDeque;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoState {
    Closed,
    Opening,
    Buffering,
    Ready,
    Playing,
    Paused,
    Seeking,
    Ended,
    Failed,
}
#[derive(Clone, Copy, Debug)]
pub struct VideoLimits {
    pub max_decoded_frames: usize,
    pub max_encoded_packets: usize,
    pub decoded_bytes: usize,
    pub encoded_bytes: usize,
}
impl Default for VideoLimits {
    fn default() -> Self {
        let packets = if cfg!(target_arch = "wasm32") { 8 } else { 16 };
        Self {
            max_decoded_frames: 3,
            max_encoded_packets: packets,
            decoded_bytes: 96 << 20,
            encoded_bytes: packets << 20,
        }
    }
}
pub struct VideoPlayer<D: VideoDecoder> {
    config: Option<VideoStreamConfig>,
    limits: VideoLimits,
    state: VideoState,
    generation: StreamGeneration,
    packets: VecDeque<(EncodedVideoPacket, bool)>,
    // Field order also releases queued leases before the decoder on implicit drop.
    frames: VecDeque<DecodedVideoFrame<D::Lease>>,
    decoder: D,
    capacity: usize,
    playing: bool,
    paused: bool,
    eos: bool,
    drained: bool,
    stalled_polls: u16,
    input_blocked: bool,
    suspended: bool,
    pressure: Option<usize>,
    deadline: Option<i128>,
    recovering: bool,
    poster: bool,
    position: MediaTime,
    preroll: Option<MediaTime>,
    pub loop_start: Option<MediaTime>,
}
impl<D: VideoDecoder> VideoPlayer<D> {
    pub fn new(decoder: D, mut limits: VideoLimits) -> Self {
        let hard = VideoLimits::default();
        limits.max_decoded_frames = limits.max_decoded_frames.min(3);
        limits.max_encoded_packets = limits.max_encoded_packets.min(hard.max_encoded_packets);
        limits.encoded_bytes = limits.encoded_bytes.min(hard.encoded_bytes);
        Self {
            decoder,
            limits,
            state: VideoState::Closed,
            generation: StreamGeneration::allocate(),
            config: None,
            packets: VecDeque::new(),
            frames: VecDeque::new(),
            capacity: 0,
            playing: false,
            paused: false,
            eos: false,
            drained: false,
            stalled_polls: 0,
            input_blocked: false,
            suspended: false,
            pressure: None,
            deadline: None,
            recovering: false,
            poster: false,
            position: MediaTime(0),
            preroll: None,
            loop_start: None,
        }
    }
    pub fn limits(&self) -> VideoLimits {
        self.limits
    }
    pub fn state(&self) -> VideoState {
        self.state
    }
    pub fn generation(&self) -> StreamGeneration {
        self.generation
    }
    pub fn buffered(&self) -> usize {
        self.frames.len()
    }
    pub fn poster(&self) -> bool {
        self.poster
    }
    pub fn preroll_target(&self) -> Option<MediaTime> {
        self.preroll
    }
    /// Available queue space before demuxing. A pull-based source can stop
    /// before allocating a packet that the player cannot accept.
    pub fn packet_room(&self) -> (usize, usize) {
        let (count, bytes) = self.decoder.pending_packets();
        (
            self.limits
                .max_encoded_packets
                .saturating_sub(self.packets.len())
                .saturating_sub(count),
            self.limits
                .encoded_bytes
                .saturating_sub(self.packets.iter().map(|(p, _)| p.data.len()).sum())
                .saturating_sub(bytes),
        )
    }
    fn active(&self) -> Result<(), VideoError> {
        if matches!(self.state, VideoState::Closed | VideoState::Failed) {
            return Err(VideoError::InvalidState);
        }
        Ok(())
    }
    fn retire_queues(&mut self) {
        if self.capacity != 0 {
            self.decoder.set_output_credit(0);
            self.capacity = 0;
        }
        self.frames.clear();
        self.packets.clear();
        self.eos = false;
        self.drained = false;
        self.deadline = None;
        self.recovering = false;
        self.input_blocked = false;
        self.stalled_polls = 0;
    }
    fn flush(&mut self) -> Result<(), VideoError> {
        self.retire_queues();
        self.generation = self.generation.next()?;
        self.decoder.reset(self.generation)
    }
    fn fail(&mut self, e: VideoError) -> VideoError {
        if self.state == VideoState::Failed {
            return e;
        }
        self.state = VideoState::Failed;
        // Invalidate outstanding callbacks even when the decoder itself failed.
        self.retire_queues();
        self.generation = self.generation.next().unwrap_or(self.generation);
        let _ = self.decoder.reset(self.generation);
        self.preroll = None;
        self.playing = false;
        self.paused = false;
        self.poster = true;
        e
    }
    fn configure(&mut self) -> Result<(), VideoError> {
        let cfg = self.config.as_ref().ok_or(VideoError::InvalidState)?;
        let caps = self.decoder.capabilities();
        if cfg.codec_private.len() > 65536
            || !matches!(cfg.bit_depth, 8 | 10 | 12)
            || !caps.codecs.contains(&cfg.codec)
            || !caps.formats.contains(&cfg.format)
            || cfg.coded_size.iter().any(|x| *x > caps.max_size)
        {
            return Err(VideoError::UnsupportedCodec);
        }
        let bytes: usize = cfg
            .format
            .layout(cfg.coded_size)?
            .iter()
            .map(|(w, h)| w * h)
            .sum();
        let capacity = self
            .limits
            .max_decoded_frames
            .min(self.pressure.unwrap_or(usize::MAX))
            .min(caps.max_frames)
            .min(self.limits.decoded_bytes / bytes);
        if capacity == 0 || self.limits.max_encoded_packets == 0 || self.limits.encoded_bytes == 0 {
            return Err(VideoError::Budget);
        }
        let required = self.decoder.minimum_input_window();
        if self.limits.max_encoded_packets < required || self.limits.encoded_bytes < required {
            return Err(VideoError::InsufficientInputWindow { required });
        }
        let required = self.decoder.minimum_output_window();
        if capacity < required {
            return Err(VideoError::InsufficientOutputWindow { required });
        }
        self.decoder.configure(cfg)?;
        self.capacity = capacity;
        self.decoder.set_output_credit(capacity);
        Ok(())
    }
    pub fn open(&mut self, cfg: VideoStreamConfig) -> Result<StreamGeneration, VideoError> {
        if self.state != VideoState::Closed {
            return Err(VideoError::InvalidState);
        }
        self.state = VideoState::Opening;
        self.config = Some(cfg);
        self.position = MediaTime(0);
        self.preroll = None;
        self.playing = false;
        self.paused = false;
        self.suspended = false;
        self.pressure = None;
        self.poster = false;
        self.flush()
            .and_then(|_| self.configure())
            .map_err(|e| self.fail(e))?;
        self.state = VideoState::Buffering;
        Ok(self.generation)
    }
    pub fn close(&mut self) -> Result<(), VideoError> {
        if self.state != VideoState::Closed {
            let result = self.flush();
            self.config = None;
            self.preroll = None;
            self.poster = false;
            self.playing = false;
            self.paused = false;
            self.state = VideoState::Closed;
            return result;
        }
        Ok(())
    }
    pub fn play(&mut self) -> Result<(), VideoError> {
        self.active()?;
        if self.suspended || self.poster || self.state == VideoState::Ended {
            return Err(VideoError::InvalidState);
        }
        self.playing = true;
        self.paused = false;
        if matches!(self.state, VideoState::Ready | VideoState::Paused) {
            self.state = if self.frames.is_empty() {
                VideoState::Buffering
            } else {
                VideoState::Playing
            }
        }
        Ok(())
    }
    pub fn pause(&mut self) -> Result<(), VideoError> {
        self.active()?;
        if self.state == VideoState::Ended {
            return Err(VideoError::InvalidState);
        }
        self.playing = false;
        self.paused = true;
        self.state = VideoState::Paused;
        Ok(())
    }
    pub fn seek(&mut self, target: MediaTime) -> Result<StreamGeneration, VideoError> {
        self.active()?;
        if self.suspended || self.poster {
            return Err(VideoError::InvalidState);
        }
        self.paused = false;
        self.restart_at(target, VideoState::Seeking)
    }
    fn restart_at(
        &mut self,
        target: MediaTime,
        state: VideoState,
    ) -> Result<StreamGeneration, VideoError> {
        self.position = target;
        self.preroll = Some(target);
        self.flush()
            .and_then(|_| self.configure())
            .map_err(|e| self.fail(e))?;
        self.poster = false;
        self.state = state;
        Ok(self.generation)
    }
    pub fn device_lost(&mut self) -> Result<StreamGeneration, VideoError> {
        self.active()?;
        if self.state == VideoState::Ended {
            self.flush().map_err(|e| self.fail(e))?;
            self.eos = true;
            return Ok(self.generation);
        }
        if self.suspended || self.poster {
            self.flush().map_err(|e| self.fail(e))?;
            self.state = VideoState::Paused;
            return Ok(self.generation);
        }
        let state = if self.paused {
            VideoState::Paused
        } else {
            VideoState::Seeking
        };
        let generation = self.restart_at(self.position, state)?;
        self.recovering = true;
        Ok(generation)
    }
    pub fn background(&mut self, suspended: bool) -> Result<(), VideoError> {
        self.active()?;
        self.apply_pressure(suspended, self.pressure)
    }
    /// A sequential source may reopen and preroll from zero for this generation.
    pub fn recovering_from_pressure(&self) -> bool {
        self.recovering
    }
    fn apply_pressure(
        &mut self,
        suspended: bool,
        pressure: Option<usize>,
    ) -> Result<(), VideoError> {
        if (suspended, pressure) == (self.suspended, self.pressure) {
            return Ok(());
        }
        let blocked = self.suspended || self.poster;
        self.suspended = suspended;
        self.pressure = pressure;
        self.poster = self
            .pressure
            .is_some_and(|limit| limit < self.decoder.minimum_output_window().max(1));
        if self.state == VideoState::Ended {
            return Ok(());
        }
        if self.suspended || self.poster {
            if blocked {
                return Ok(());
            }
            self.flush().map_err(|e| self.fail(e))?;
            self.state = VideoState::Paused;
        } else {
            let state = if self.paused {
                VideoState::Paused
            } else {
                VideoState::Seeking
            };
            self.restart_at(self.position, state)?;
            self.recovering = true;
        }
        Ok(())
    }
    pub fn memory_pressure(&mut self, severe: bool) -> Result<(), VideoError> {
        self.active()?;
        self.apply_pressure(self.suspended, Some(usize::from(!severe)))
    }
    pub fn relieve_memory_pressure(&mut self) -> Result<(), VideoError> {
        self.active()?;
        self.apply_pressure(self.suspended, None)
    }
    pub fn enqueue(&mut self, p: EncodedVideoPacket) -> Result<EnqueueResult, VideoError> {
        self.enqueue_picture(p, false)
    }
    pub fn enqueue_picture(
        &mut self,
        p: EncodedVideoPacket,
        invisible: bool,
    ) -> Result<EnqueueResult, VideoError> {
        self.active()?;
        if p.generation != self.generation {
            return Err(VideoError::StaleGeneration);
        }
        if self.eos || p.data.is_empty() || p.data.len() > 8 << 20 {
            return Err(VideoError::InvalidPacket);
        }
        if p.data.len() > self.limits.encoded_bytes {
            return Err(VideoError::Budget);
        }
        let (slots, bytes) = self.packet_room();
        self.input_blocked = slots == 0 || p.data.len() > bytes;
        if self.state == VideoState::Paused || self.input_blocked {
            return Ok(EnqueueResult::Backpressure(p));
        }
        self.packets.push_back((p, invisible));
        Ok(EnqueueResult::Accepted)
    }
    pub fn end_of_stream(&mut self, g: StreamGeneration) -> Result<(), VideoError> {
        self.active()?;
        if g != self.generation {
            return Err(VideoError::StaleGeneration);
        }
        self.eos = true;
        Ok(())
    }
    pub fn pump(&mut self) -> Result<(), VideoError> {
        self.active()?;
        if matches!(self.state, VideoState::Paused | VideoState::Ended) {
            return Ok(());
        }
        self.process().map_err(|e| self.fail(e))
    }
    fn process(&mut self) -> Result<(), VideoError> {
        let before = self.decoder.pending_packets();
        let mut progress = false;
        for _ in 0..8 {
            if self.frames.len() == self.capacity {
                break;
            }
            self.decoder
                .set_output_credit(self.capacity - self.frames.len());
            if let Some(f) = self.decoder.poll_frame()? {
                if f.stream_generation != self.generation {
                    continue;
                }
                progress = true;
                let c = self.config.as_ref().unwrap();
                if f.pixel_format != c.format || f.coded_size != c.coded_size {
                    return Err(VideoError::InvalidFrame);
                }
                if f.validate()? > self.limits.decoded_bytes / self.capacity {
                    return Err(VideoError::Budget);
                }
                if self.preroll.is_some_and(|t| {
                    f.pts < t
                        && i128::from(f.pts.0) * 1000 + f.duration.as_nanos() as i128
                            <= i128::from(t.0) * 1000
                }) {
                    continue;
                }
                let at = self.frames.partition_point(|old| old.pts <= f.pts);
                self.frames.insert(at, f);
                self.decoder
                    .set_output_credit(self.capacity - self.frames.len());
                continue;
            }
            let Some((p, invisible)) = self.packets.pop_front() else {
                if self.eos {
                    self.drained = self.decoder.drain_eos()?;
                }
                break;
            };
            if let EnqueueResult::Backpressure(p) = self.decoder.enqueue_picture(p, invisible)? {
                self.packets.push_front((p, invisible));
                break;
            }
            progress = true;
        }
        // Count only decoder work, never time spent waiting for the source or presentation.
        let after = self.decoder.pending_packets();
        if !progress
            && self.decoder.wait_reason() == DecoderWait::NoProgress
            && before == after
            && self.frames.is_empty()
            && !self.drained
            && (self.eos
                || !self.packets.is_empty()
                || self.input_blocked
                || self.packet_room().0 == 0
                || after.0 >= self.decoder.minimum_input_window())
        {
            self.stalled_polls += 1;
            if self.stalled_polls >= 256 {
                return Err(VideoError::DecoderStalled);
            }
        } else {
            self.stalled_polls = 0;
        }
        if self.drained && self.frames.is_empty() {
            if let Some(t) = self.loop_start {
                if self.deadline.is_none() {
                    self.seek(t)?;
                } else if self.playing {
                    self.state = VideoState::Playing;
                }
            } else {
                self.state = VideoState::Ended;
                self.playing = false;
                self.paused = false;
            }
        } else if self.frames.len() >= self.capacity.min(2)
            || self.drained
            || (!self.frames.is_empty() && (!progress || self.packet_room().0 == 0))
        {
            self.state = if self.playing {
                VideoState::Playing
            } else {
                VideoState::Ready
            }
        } else if self.frames.is_empty() {
            self.state = VideoState::Buffering
        }
        Ok(())
    }
    pub fn present(
        &mut self,
        clock: &mut MediaClock,
        now: Duration,
    ) -> Result<Option<DecodedVideoFrame<D::Lease>>, VideoError> {
        if self.state != VideoState::Playing || clock.generation() != self.generation {
            return Ok(None);
        }
        if self.drained
            && self.frames.is_empty()
            && let Some(t) = self.loop_start
            && self.deadline.is_some_and(|end| clock.position_ns() >= end)
        {
            self.seek(t)?;
            return Ok(None);
        }
        while let Some(f) = self.frames.front() {
            match clock.decide(f.pts, f.duration, now) {
                SyncAction::Hold | SyncAction::NudgeBack => break,
                SyncAction::Resync => {
                    self.seek(clock.position)?;
                    break;
                }
                SyncAction::Drop => {
                    self.frames.pop_front();
                }
                action => {
                    if action == SyncAction::NudgeForward
                        && self.frames.get(1).is_some_and(|f| f.pts <= clock.position)
                    {
                        self.frames.pop_front();
                    }
                    self.position = clock.position;
                    self.preroll = None;
                    self.recovering = false;
                    let frame = self.frames.pop_front().expect("selected frame");
                    self.deadline = Some(clock.displayed(
                        frame.pts,
                        frame.duration,
                        self.frames.front().map(|f| f.pts),
                    ));
                    return Ok(Some(frame));
                }
            }
        }
        Ok(None)
    }
}

#[test]
fn failed_flush_reports_error_but_still_closes() {
    let mut player = VideoPlayer::new(MockVideoDecoder::default(), VideoLimits::default());
    player.state = VideoState::Failed;
    player.generation = StreamGeneration(u64::MAX);
    assert_eq!(player.close(), Err(VideoError::GenerationExhausted));
    assert_eq!(player.state(), VideoState::Closed);
    assert_eq!(player.close(), Ok(()));
}
