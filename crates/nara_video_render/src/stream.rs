//! Bounded adapter between positional cooked assets and the portable decoder.
use nara_asset::{AssetProductRef, VideoAsset, VideoReader};
use nara_video::{demux::*, *};
use std::{collections::VecDeque, time::Duration};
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
// NVID v1 track tags. Unknown and audio codecs cannot supply pictures.
fn video_codec(tag: u8) -> Option<VideoCodec> {
    match tag {
        1 => Some(VideoCodec::Vp9),
        2 => Some(VideoCodec::Av1),
        _ => None,
    }
}

fn remaining_duration(duration_us: u64, pts_us: i64) -> u64 {
    duration_us.saturating_sub(pts_us.max(0) as u64)
}

/// A visible picture awaiting its duration must be decoded before any intervening
/// non-display reference pictures. Keep those packets in decode order, bounded by
/// the platform's encoded input budget, until the next visible timestamp or EOS.
#[derive(Default)]
struct Lookahead(VecDeque<Packet>);
impl Lookahead {
    fn bytes(&self) -> usize {
        self.0.iter().map(|p| p.data.len()).sum()
    }
    fn push(&mut self, mut packet: Packet, limits: VideoLimits) -> Result<(), StreamError> {
        if packet.invisible {
            if self.0.len() >= limits.max_encoded_packets
                || self.bytes().saturating_add(packet.data.len()) > limits.encoded_bytes
            {
                return Err(StreamError::Playback(VideoError::Budget));
            }
            packet.duration_us.get_or_insert(0);
        } else if let Some(prev) = self.0.front_mut() {
            prev.duration_us = Some(packet.pts_us.saturating_sub(prev.pts_us).max(0) as u64);
        }
        self.0.push_back(packet);
        Ok(())
    }
    fn ready(&mut self) -> Option<(Packet, u64)> {
        let duration = self.0.front()?.duration_us?;
        Some((self.0.pop_front()?, duration))
    }
}

/// Keeps one not-yet-accepted packet and bounded timing lookahead.
/// Generation changes cancel pending input
/// and select the preceding cooked keyframe, including on loop and recovery.
pub struct VideoStream {
    asset: VideoAsset,
    reader: WebmDemuxer<VideoReader>,
    generation: Option<StreamGeneration>,
    initialized: bool,
    pending: Option<(EncodedVideoPacket, bool)>,
    lookahead: Lookahead,
    track: u32,
    ended: bool,
}
impl VideoStream {
    pub fn new(asset: VideoAsset) -> Result<Self, StreamError> {
        let track = asset
            .layout
            .tracks
            .iter()
            .find(|t| video_codec(t.codec).is_some())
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
            lookahead: Lookahead::default(),
            track,
            ended: false,
        })
    }
    /// Encoded bytes held outside the player's queue for retry or timing lookahead.
    pub fn buffered_packet_bytes(&self) -> usize {
        self.pending.as_ref().map_or(0, |(p, _)| p.data.len()) + self.lookahead.bytes()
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
                self.lookahead.0.clear();
            }
            return Err(StreamError::Playback(error));
        }
        let generation = player.generation();
        if self.generation != Some(generation) {
            self.pending = None;
            self.lookahead.0.clear();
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
            if player.packet_room().0 == 0
                && (self.pending.is_some() || !self.lookahead.0.is_empty())
            {
                return Ok(StreamStep::Backpressure);
            }
            let (packet, invisible) = if let Some(p) = self.pending.take() {
                p
            } else {
                // Resolve unknown spans before decoding, even for a one-slot player.
                // Only take the pending packet after a successful read so a residency
                // miss cannot lose it.
                let (p, duration_us) = if let Some(ready) = self.lookahead.ready() {
                    ready
                } else {
                    match self.reader.poll().map_err(StreamError::Container)? {
                        DemuxStep::Yield => break,
                        DemuxStep::End => {
                            let Some(p) = self.lookahead.0.pop_front() else {
                                player
                                    .end_of_stream(generation)
                                    .map_err(StreamError::Playback)?;
                                self.ended = true;
                                return Ok(StreamStep::End);
                            };
                            let span = remaining_duration(self.asset.layout.duration_us, p.pts_us);
                            (p, span)
                        }
                        DemuxStep::Packet(p) if p.track != self.track => continue,
                        DemuxStep::Packet(p) => {
                            self.lookahead.push(p, player.limits())?;
                            let Some(ready) = self.lookahead.ready() else {
                                continue;
                            };
                            ready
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hidden_pictures_preserve_visible_duration_and_decode_order() {
        let mut pending = Lookahead::default();
        let packet = |pts_us, invisible| Packet {
            pts_us,
            invisible,
            track: 1,
            keyframe: false,
            duration_us: None,
            discard_padding_ns: 0,
            lace_index: 0,
            data: vec![1],
            cluster_offset: 0,
        };
        let limits = VideoLimits::default();
        pending.push(packet(10, false), limits).unwrap();
        pending.push(packet(10, true), limits).unwrap();
        pending.push(packet(5, true), limits).unwrap();
        assert!(pending.ready().is_none());
        pending.push(packet(40, false), limits).unwrap();
        for expected in [(10, false, 30), (10, true, 0), (5, true, 0)] {
            let (p, d) = pending.ready().unwrap();
            assert_eq!((p.pts_us, p.invisible, d), expected);
        }
        assert_eq!(pending.bytes(), 1);
        assert!(pending.ready().is_none());
        let tight = VideoLimits {
            max_encoded_packets: 2,
            ..limits
        };
        pending.push(packet(50, true), tight).unwrap();
        assert!(matches!(
            pending.push(packet(60, true), tight),
            Err(StreamError::Playback(VideoError::Budget))
        ));
    }
    #[test]
    fn terminal_span_excludes_preroll_and_codec_selection_is_explicit() {
        assert_eq!(remaining_duration(100, i64::MIN), 100);
        assert_eq!(remaining_duration(100, 30), 70);
        assert_eq!(remaining_duration(100, 110), 0);
        assert_eq!(video_codec(1), Some(VideoCodec::Vp9));
        assert_eq!(video_codec(2), Some(VideoCodec::Av1));
        assert_eq!(video_codec(3), None);
        assert_eq!(video_codec(255), None);
    }
}
