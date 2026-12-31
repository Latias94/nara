use kira::Frame;
use symphonia::{
    core::{
        codecs::audio::{
            AudioDecoder,
            well_known::{CODEC_ID_OPUS, CODEC_ID_VORBIS},
        },
        formats::{FormatReader, SeekMode, SeekTo, well_known::FORMAT_ID_OGG},
        io::{MediaSource, MediaSourceStream},
        units::Timestamp,
    },
    default::get_probe,
};

use crate::codec::{audio_decoder, decode_packet, first_playable_timestamp};

use super::{AudioStreamError, AudioStreamFormat};

const VORBIS_PREROLL: usize = 8_192; // One maximum-size Vorbis block to restore overlap.
const OPUS_PREROLL: usize = 3_840; // 80 ms at the Ogg Opus granule rate of 48 kHz.
pub(super) const MAX_PACKET_FRAMES: usize = 8_192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StreamInfo {
    pub(super) format: AudioStreamFormat,
    pub(super) sample_rate: u32,
    pub(super) channels: usize,
    pub(super) frames: usize,
}

// Count actual compressed packets (including empty trims and overlapping
// packets) rather than requested PCM frames. Each slice is independently bounded.
pub(super) const PACKET_BUDGET: usize = 64;
const BYTE_BUDGET: usize = 512 * 1024;
#[derive(Default)]
pub(crate) struct Work {
    pub(super) packets: usize,
    bytes: usize,
    #[cfg(target_family = "wasm")]
    started: Option<nara_app::Instant>,
}
impl Work {
    #[cfg(test)]
    pub(super) fn spent() -> Self {
        Self {
            packets: PACKET_BUDGET,
            ..Default::default()
        }
    }
    pub(super) fn exhausted(&mut self) -> bool {
        #[cfg(target_family = "wasm")]
        if self
            .started
            .get_or_insert_with(nara_app::Instant::now)
            .elapsed()
            >= std::time::Duration::from_millis(2)
        {
            return true;
        }
        self.packets >= PACKET_BUDGET || self.bytes >= BYTE_BUDGET
    }
}
pub(super) struct StreamDecoder {
    pub(super) work: Option<Work>,
    // Requested pre-roll and whether a fallback to the first packet was needed.
    seeking: Option<(usize, bool)>,
    deferred: Option<symphonia::core::packet::Packet>,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    info: StreamInfo,
    track_id: u32,
    start_timestamp: i64,
    first_playable_timestamp: i64,
    seek_limit: i64,
    next_frame: Option<usize>,
    pending: Option<Vec<Frame>>,
    samples: Vec<f32>,
}

impl StreamDecoder {
    pub(super) fn open(source: Box<dyn MediaSource>) -> Result<Self, AudioStreamError> {
        let source = MediaSourceStream::new(source, Default::default());
        let format = get_probe()
            .probe(
                &Default::default(),
                source,
                Default::default(),
                Default::default(),
            )
            .map_err(decode_error)?;
        if format.format_info().format != FORMAT_ID_OGG {
            return Err(decode_error("expected Ogg Vorbis or Ogg Opus"));
        }
        let [track] = format.tracks() else {
            return Err(decode_error("expected one Ogg audio track"));
        };
        let params = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .ok_or_else(|| decode_error("missing audio codec parameters"))?;
        let sample_rate = params
            .sample_rate
            .filter(|&rate| rate != 0)
            .ok_or_else(|| decode_error("invalid sample rate"))?;
        let channels = params
            .channels
            .as_ref()
            .map(|channels| channels.count())
            .filter(|&channels| matches!(channels, 1 | 2))
            .ok_or_else(|| decode_error("expected mono or stereo audio"))?;
        let codec = match params.codec {
            CODEC_ID_VORBIS => AudioStreamFormat::Vorbis,
            CODEC_ID_OPUS => AudioStreamFormat::Opus,
            _ => return Err(decode_error("expected Ogg Vorbis or Ogg Opus")),
        };
        let decoder = audio_decoder(params).map_err(decode_error)?;

        let start_timestamp = track.start_ts.get();
        // Symphonia's Ogg reader reports the final granule, which includes Opus pre-skip.
        // For Vorbis, delay describes the first lapped packet, including negative timestamps.
        let first_playable_timestamp = first_playable_timestamp(track).map_err(decode_error)?;
        let end_timestamp = track
            .num_frames
            .and_then(|granule| i64::try_from(granule).ok())
            .ok_or_else(|| decode_error("missing or invalid Ogg stream duration"))?;
        let frames = end_timestamp
            .checked_sub(first_playable_timestamp)
            .and_then(|frames| usize::try_from(frames).ok())
            .filter(|&frames| frames != 0)
            .ok_or_else(|| decode_error("missing or invalid Ogg stream duration"))?;
        let track_id = track.id;
        Ok(Self {
            work: None,
            seeking: None,
            deferred: None,
            format,
            decoder,
            info: StreamInfo {
                format: codec,
                sample_rate,
                channels,
                frames,
            },
            track_id,
            start_timestamp,
            first_playable_timestamp,
            // Symphonia checks seek bounds against the first packet's timestamp plus the
            // granule, which can precede the last playable frame for Vorbis.
            seek_limit: start_timestamp.saturating_add(end_timestamp),
            next_frame: None,
            pending: None,
            samples: Vec::new(),
        })
    }

    pub(super) fn info(&self) -> StreamInfo {
        self.info
    }

    pub(super) fn begin_tick(&mut self) {
        self.work = Some(Work::default());
    }
    fn read_frames(&mut self) -> Result<(usize, Vec<Frame>), AudioStreamError> {
        let channels = self.info.channels;
        loop {
            if let Some(w) = &mut self.work {
                if w.exhausted() {
                    return Err(AudioStreamError::DecodeYield);
                }
                w.packets += 1;
            }
            let packet = if let Some(packet) = self.deferred.take() {
                packet
            } else {
                self.format
                    .next_packet()
                    .map_err(decode_error)?
                    .ok_or_else(|| decode_error("unexpected end of audio stream"))?
            };
            if let Some(w) = &mut self.work {
                if packet.data.len() > BYTE_BUDGET {
                    return Err(decode_error("compressed packet exceeds service budget"));
                }
                if packet.data.len() > BYTE_BUDGET - w.bytes {
                    self.deferred = Some(packet);
                    return Err(AudioStreamError::DecodeYield);
                }
                w.bytes += packet.data.len();
            }
            if packet.track_id != self.track_id {
                return Err(decode_error("unexpected Ogg track"));
            }
            let (audio, playable) = decode_packet(
                self.decoder.as_mut(),
                &packet,
                Some(self.first_playable_timestamp),
            )
            .map_err(decode_error)?;
            if audio.spec().rate() != self.info.sample_rate || audio.num_planes() != channels {
                return Err(decode_error("audio format changed during decoding"));
            }
            if audio.frames() > MAX_PACKET_FRAMES {
                return Err(decode_error("audio packet exceeds the PCM window"));
            }
            if playable.is_empty() {
                continue;
            }
            audio
                .slice(playable)
                .copy_to_vec_interleaved(&mut self.samples);
            if self.samples.iter().any(|sample| !sample.is_finite()) {
                return Err(decode_error("audio stream contains non-finite samples"));
            }
            let frames = if channels == 1 {
                self.samples
                    .iter()
                    .map(|&sample| Frame::from_mono(sample))
                    .collect()
            } else {
                self.samples
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| Frame::new(pair[0], pair[1]))
                    .collect()
            };
            let timestamp = packet.pts.saturating_add(packet.trim_start).get();
            let start = usize::try_from(
                timestamp
                    .saturating_sub(self.first_playable_timestamp)
                    .max(0),
            )
            .map_err(decode_error)?;
            return Ok((start, frames));
        }
    }

    fn reset_at(&mut self, timestamp: i64) -> Result<(), AudioStreamError> {
        self.format
            .seek(
                SeekMode::Accurate,
                SeekTo::Timestamp {
                    ts: Timestamp::new(timestamp),
                    track_id: self.track_id,
                },
            )
            .map_err(decode_error)?;
        self.deferred = None;
        self.decoder.reset();
        Ok(())
    }

    pub(super) fn seek_packet(&mut self, index: usize) -> Result<usize, AudioStreamError> {
        if index >= self.info.frames {
            return Err(AudioStreamError::InvalidStart);
        }
        let preroll = match self.info.format {
            AudioStreamFormat::Vorbis => VORBIS_PREROLL,
            AudioStreamFormat::Opus => OPUS_PREROLL,
        };
        let seek_frame = index.saturating_sub(preroll);
        // A trimmed packet run may span multiple cooperative ticks. Resume the
        // reader in place instead of rewinding the same run on every yield.
        if self.seeking.is_none_or(|(target, _)| target != seek_frame) {
            if seek_frame != 0 {
                self.reset_at(
                    (self.first_playable_timestamp + seek_frame as i64).min(self.seek_limit),
                )?;
            } else if self.next_frame.is_some() || self.seeking.is_some() {
                self.reset_at(self.start_timestamp)?;
            }
            self.seeking = Some((seek_frame, false));
        }
        let (mut start, mut frames) = self.read_frames()?;
        if start > index && seek_frame != 0 && self.seeking == Some((seek_frame, false)) {
            // Recover if the first usable packet still starts after the requested frame.
            self.reset_at(self.start_timestamp)?;
            self.seeking = Some((seek_frame, true));
            (start, frames) = self.read_frames()?;
        }
        self.seeking = None;
        if start > index {
            return Err(decode_error(
                "seek did not reach the requested source frame",
            ));
        }
        self.next_frame = Some(start);
        self.pending = Some(frames);
        Ok(start)
    }

    pub(super) fn decode_chunk(&mut self) -> Result<Vec<Frame>, AudioStreamError> {
        let next = self.next_frame.unwrap_or(0);
        if next >= self.info.frames {
            return Err(decode_error("unexpected end of audio stream"));
        }
        let mut frames = match self.pending.take() {
            Some(frames) => frames,
            None => loop {
                let (start, mut frames) = self.read_frames()?;
                let overlap = next.checked_sub(start).ok_or_else(|| {
                    decode_error(format_args!(
                        "gap in Ogg audio at frame {next} (next packet starts at {start})"
                    ))
                })?;
                if overlap < frames.len() {
                    frames.drain(..overlap);
                    break frames;
                }
            },
        };
        frames.truncate(self.info.frames - next);
        self.next_frame = Some(next + frames.len());
        Ok(frames)
    }
}

fn decode_error(error: impl std::fmt::Display) -> AudioStreamError {
    AudioStreamError::Decode(error.to_string())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::stream::test_ogg::corrupt_middle_page;

    #[test]
    fn corrupt_middle_page_reports_a_gap_before_loop_end() {
        let mut decoder =
            StreamDecoder::open(Box::new(Cursor::new(corrupt_middle_page()))).unwrap();
        let loop_end = 12_000;
        assert!(loop_end < decoder.info().frames);
        decoder.seek_packet(0).unwrap();
        let mut position = 0;
        while position < loop_end {
            match decoder.decode_chunk() {
                Ok(frames) => position += frames.len(),
                Err(AudioStreamError::Decode(message)) => {
                    assert!(message.contains("gap in Ogg audio"), "{message}");
                    assert!((6_912..=8_704).contains(&position));
                    return;
                }
                Err(error) => panic!("unexpected error: {error}"),
            }
        }
        panic!("corrupt data was hidden before loop wrap");
    }

    #[test]
    fn vorbis_loop_seek_prerolls_without_rewinding_to_the_beginning() {
        // FFmpeg/libvorbis encoded 3 seconds at 8 kHz with a tone starting at 2 seconds.
        let ogg: Vec<_> = include_str!("../../tests/fixtures/long-tone.ogg.hex")
            .split_whitespace()
            .flat_map(|line| {
                (0..line.len())
                    .step_by(2)
                    .map(move |i| u8::from_str_radix(&line[i..i + 2], 16).unwrap())
            })
            .collect();
        let mut decoder = StreamDecoder::open(Box::new(Cursor::new(ogg))).unwrap();
        let loop_region = 17_000..21_000;
        let mut first_pass = Vec::new();
        assert_eq!(decoder.seek_packet(0).unwrap(), 0);
        while first_pass.len() < loop_region.end {
            first_pass.extend(decoder.decode_chunk().unwrap());
        }

        let preroll_start = decoder.seek_packet(loop_region.start).unwrap();
        let half_second = decoder.info().sample_rate as usize / 2;
        assert!(
            (1..=loop_region.start - half_second).contains(&preroll_start),
            "seek began at frame {preroll_start}"
        );
        let mut second_pass = Vec::new();
        while preroll_start + second_pass.len() < loop_region.end {
            second_pass.extend(decoder.decode_chunk().unwrap());
        }
        let seeked_region = loop_region.start - preroll_start..loop_region.end - preroll_start;
        let expected = &first_pass[loop_region];
        assert!(expected.iter().any(|frame| frame.left.abs() > 0.1));
        assert_eq!(expected, &second_pass[seeked_region]);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn cooperative_slice_exhaustion_preserves_packet_position() {
    let mut decoder =
        StreamDecoder::open(Box::new(std::io::Cursor::new(super::test_ogg::fixture()))).unwrap();
    decoder.begin_tick();
    decoder.seek_packet(0).unwrap();
    decoder.decode_chunk().unwrap();
    let mut yielded = false;
    for _ in 0..=PACKET_BUDGET {
        match decoder.decode_chunk() {
            Ok(_) => {}
            Err(AudioStreamError::DecodeYield) => {
                yielded = true;
                break;
            }
            Err(e) => panic!("{e}"),
        }
    }
    assert!(yielded);
    assert_eq!(decoder.work.as_ref().unwrap().packets, PACKET_BUDGET);
    let at = decoder.next_frame.unwrap();
    decoder.begin_tick();
    let frames = decoder.decode_chunk().unwrap();
    assert_eq!(decoder.next_frame.unwrap(), at + frames.len());

    // A seek that hits its budget after repositioning must resume the same
    // pre-roll, including when the previous window still had decoded samples.
    decoder.work.as_mut().unwrap().packets = PACKET_BUDGET;
    assert!(matches!(
        decoder.seek_packet(0),
        Err(AudioStreamError::DecodeYield)
    ));
    assert_eq!(decoder.seeking, Some((0, false)));
    decoder.begin_tick();
    assert_eq!(decoder.seek_packet(0).unwrap(), 0);
    assert!(decoder.seeking.is_none());
    assert!(!decoder.decode_chunk().unwrap().is_empty());
}
