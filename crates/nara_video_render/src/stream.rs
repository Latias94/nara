//! Bounded adapter between positional cooked assets and the portable decoder.
use nara_asset::{AssetProductRef, VideoAsset, VideoReader};
use nara_video::{demux::*, *};
use std::time::Duration;
#[derive(Debug)]
pub enum StreamError {
    Container(DemuxError),
    Playback(VideoError),
    MissingTrack,
    NonSeekable { track: u32 },
}
#[derive(Debug, PartialEq, Eq)]
pub enum StreamStep {
    Progress,
    Backpressure,
    NeedSegment(AssetProductRef),
    End,
}
/// Keeps one not-yet-accepted packet and at most one packet of timing lookahead.
/// Generation changes cancel pending input
/// and select the preceding cooked keyframe, including on loop and recovery.
pub struct VideoStream {
    asset: VideoAsset,
    reader: WebmDemuxer<VideoReader>,
    generation: Option<StreamGeneration>,
    initialized: bool,
    pending: Option<(EncodedVideoPacket, bool)>,
    lookahead: Option<Packet>,
    track: u32,
    ended: bool,
}
impl VideoStream {
    pub fn new(asset: VideoAsset) -> Result<Self, StreamError> {
        let track = asset
            .layout
            .tracks
            .iter()
            .find(|t| t.codec != 3)
            .ok_or(StreamError::MissingTrack)?
            .number;
        let reader =
            WebmDemuxer::new(asset.reader(), Default::default()).map_err(StreamError::Container)?;
        Ok(Self {
            asset,
            reader,
            generation: None,
            initialized: false,
            pending: None,
            lookahead: None,
            track,
            ended: false,
        })
    }
    /// Encoded bytes held outside the player's queue for retry or timing lookahead.
    pub fn buffered_packet_bytes(&self) -> usize {
        self.pending.as_ref().map_or(0, |(p, _)| p.data.len())
            + self.lookahead.as_ref().map_or(0, |p| p.data.len())
    }
    pub fn pump<D: VideoDecoder>(
        &mut self,
        player: &mut VideoPlayer<D>,
    ) -> Result<StreamStep, StreamError> {
        match self.feed(player) {
            Err(StreamError::Container(DemuxError::NeedSegment(at))) => {
                let reference = self
                    .reader
                    .reader_mut()
                    .need_segment()
                    .or_else(|| self.asset.layout.locate_segment(at).map(|s| s.reference))
                    .ok_or(StreamError::Container(DemuxError::NeedSegment(at)))?;
                Ok(StreamStep::NeedSegment(reference))
            }
            r => r,
        }
    }
    fn feed<D: VideoDecoder>(
        &mut self,
        player: &mut VideoPlayer<D>,
    ) -> Result<StreamStep, StreamError> {
        if let Err(error) = player.pump() {
            // A failed switch leaves the current reader and its buffered bytes intact.
            if self
                .generation
                .is_some_and(|g| g.instance() == player.generation().instance())
            {
                self.pending = None;
                self.lookahead = None;
            }
            return Err(StreamError::Playback(error));
        }
        let generation = player.generation();
        if self.generation != Some(generation) {
            self.pending = None;
            self.lookahead = None;
            self.ended = false;
            if self.generation.is_some() {
                self.reader = WebmDemuxer::new(self.asset.reader(), Default::default())
                    .map_err(StreamError::Container)?;
            }
            self.generation = Some(generation);
            self.initialized = false;
        }
        if matches!(player.state(), VideoState::Paused | VideoState::Ended) {
            return Ok(StreamStep::Backpressure);
        }
        if !self.initialized {
            if !self.reader.read_header().map_err(StreamError::Container)? {
                return Ok(StreamStep::Progress);
            }
            let target = player.preroll_target().unwrap_or_default();
            let index = &self.asset.layout;
            if let Some(cue) = index.seek_point_for_track(self.track, target.0) {
                self.reader
                    .seek_to(Cue {
                        track: cue.track_number,
                        cluster_offset: cue.cluster_offset,
                        pts_us: cue.pts_us,
                    })
                    .map_err(StreamError::Container)?;
            } else if target.0 != 0
                && !player.recovering_from_pressure()
                && !index.cues.iter().any(|c| c.track_number == self.track)
            {
                return Err(StreamError::NonSeekable { track: self.track });
            }
            self.initialized = true;
        }
        if self.ended {
            return Ok(StreamStep::End);
        }
        for _ in 0..8 {
            // Probe for EOS even when the last accepted packet fills the input
            // window. A decoder may need flush before it can return any credit.
            if player.packet_room().0 == 0 && (self.pending.is_some() || self.lookahead.is_some()) {
                return Ok(StreamStep::Backpressure);
            }
            let (packet, invisible) = if let Some(p) = self.pending.take() {
                p
            } else {
                // Resolve unknown spans before decoding, even for a one-slot player.
                // Only take the pending packet after a successful read so a residency
                // miss cannot lose it.
                let (p, duration_us) =
                    if let Some(duration) = self.lookahead.as_ref().and_then(|p| p.duration_us) {
                        (self.lookahead.take().unwrap(), duration)
                    } else {
                        match self.reader.poll().map_err(StreamError::Container)? {
                            DemuxStep::Yield => break,
                            DemuxStep::End => {
                                let Some(p) = self.lookahead.take() else {
                                    player
                                        .end_of_stream(generation)
                                        .map_err(StreamError::Playback)?;
                                    self.ended = true;
                                    return Ok(StreamStep::End);
                                };
                                let span = self
                                    .asset
                                    .layout
                                    .duration_us
                                    .saturating_sub_signed(p.pts_us);
                                (p, span)
                            }
                            DemuxStep::Packet(p) if p.track != self.track => continue,
                            DemuxStep::Packet(p) => {
                                if let Some(prev) = self.lookahead.take() {
                                    let span = p.pts_us.saturating_sub(prev.pts_us).max(0) as u64;
                                    self.lookahead = Some(p);
                                    (prev, span)
                                } else if let Some(span) = p.duration_us {
                                    (p, span)
                                } else {
                                    self.lookahead = Some(p);
                                    continue;
                                }
                            }
                        }
                    };
                (
                    EncodedVideoPacket {
                        generation,
                        pts: MediaTime(p.pts_us),
                        duration: Duration::from_micros(duration_us),
                        keyframe: p.keyframe,
                        track: p.track,
                        data: p.data.into(),
                        dts: None,
                    },
                    p.invisible,
                )
            };
            if let EnqueueResult::Backpressure(p) = player
                .enqueue_picture(packet, invisible)
                .map_err(StreamError::Playback)?
            {
                self.pending = Some((p, invisible));
                return Ok(StreamStep::Backpressure);
            }
        }
        Ok(StreamStep::Progress)
    }
}
