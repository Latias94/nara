use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use kira::{Frame, sound::streaming::Decoder};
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
    default::{get_codecs, get_probe},
};
use symphonia_opus::OpusDecoder;

use super::{AudioStreamError, AudioStreamFormat};

const OPUS_PREROLL: usize = 3_840; // 80 ms at the Ogg Opus granule rate of 48 kHz.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StreamInfo {
    pub(super) format: AudioStreamFormat,
    pub(super) sample_rate: u32,
    pub(super) channels: usize,
    pub(super) frames: usize,
}

pub(super) struct StreamDecoder {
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
    failed: Arc<AtomicBool>,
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
        let (codec, decoder): (_, Box<dyn AudioDecoder>) = match params.codec {
            CODEC_ID_VORBIS => (
                AudioStreamFormat::Vorbis,
                get_codecs()
                    .make_audio_decoder(params, &Default::default())
                    .map_err(decode_error)?,
            ),
            CODEC_ID_OPUS => {
                if params.extra_data.as_deref().and_then(|head| head.get(18)) != Some(&0) {
                    return Err(decode_error("expected Ogg Opus channel mapping family 0"));
                }
                (
                    AudioStreamFormat::Opus,
                    Box::new(
                        OpusDecoder::try_new(params, &Default::default()).map_err(decode_error)?,
                    ),
                )
            }
            _ => return Err(decode_error("expected Ogg Vorbis or Ogg Opus")),
        };

        let start_timestamp = track.start_ts.get();
        // Symphonia's Ogg reader reports the final granule, which includes Opus pre-skip.
        // For Vorbis, delay describes the first lapped packet, including negative timestamps.
        let first_playable_timestamp = start_timestamp
            .checked_add(i64::from(track.delay.unwrap_or(0)))
            .ok_or_else(|| decode_error("invalid first audio timestamp"))?;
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
            failed: Arc::default(),
        })
    }

    pub(super) fn info(&self) -> StreamInfo {
        self.info
    }

    pub(super) fn failure_flag(&self) -> Arc<AtomicBool> {
        self.failed.clone()
    }

    fn read_frames(&mut self) -> Result<(usize, Vec<Frame>), AudioStreamError> {
        let channels = self.info.channels;
        loop {
            let packet = self
                .format
                .next_packet()
                .map_err(decode_error)?
                .ok_or_else(|| decode_error("unexpected end of audio stream"))?;
            if packet.track_id != self.track_id {
                return Err(decode_error("unexpected Ogg track"));
            }
            let opus = self.info.format == AudioStreamFormat::Opus;
            if opus && packet.data.is_empty() {
                return Err(decode_error("empty Opus packet"));
            }
            let audio = self.decoder.decode(&packet).map_err(decode_error)?;
            if audio.spec().rate() != self.info.sample_rate || audio.num_planes() != channels {
                return Err(decode_error("audio format changed during decoding"));
            }
            let frame_count = audio.frames();
            audio.copy_to_vec_interleaved(&mut self.samples);
            let trim_start = packet.trim_start.get() as usize;
            let samples = if opus {
                // The Vorbis decoder applies packet trims itself. The Opus decoder leaves
                // the demuxer's pre-skip and end trim to the caller.
                let end = frame_count.saturating_sub(packet.trim_end.get() as usize);
                self.samples
                    .get(trim_start * channels..end * channels)
                    .ok_or_else(|| decode_error("invalid Opus packet trim"))?
            } else {
                self.samples.as_slice()
            };
            let timestamp = packet.pts.get().saturating_add(trim_start as i64);
            let skipped = self
                .first_playable_timestamp
                .saturating_sub(timestamp)
                .max(0) as usize;
            if skipped >= samples.len() / channels {
                continue;
            }
            let samples = &samples[skipped * channels..];
            if samples.iter().any(|sample| !sample.is_finite()) {
                return Err(decode_error("audio stream contains non-finite samples"));
            }
            let frames = if channels == 1 {
                samples
                    .iter()
                    .map(|&sample| Frame::from_mono(sample))
                    .collect()
            } else {
                samples
                    .chunks_exact(2)
                    .map(|pair| Frame::new(pair[0], pair[1]))
                    .collect()
            };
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
        self.decoder.reset();
        Ok(())
    }

    fn seek_packet(&mut self, index: usize) -> Result<usize, AudioStreamError> {
        if index >= self.info.frames {
            return Err(AudioStreamError::InvalidStart);
        }
        let preroll = match self.info.format {
            AudioStreamFormat::Vorbis => index,
            AudioStreamFormat::Opus => index.saturating_sub(OPUS_PREROLL),
        };
        if preroll != 0 {
            self.reset_at((self.first_playable_timestamp + preroll as i64).min(self.seek_limit))?;
        } else if self.next_frame.is_some() {
            self.reset_at(self.start_timestamp)?;
        }
        let (mut start, mut frames) = self.read_frames()?;
        if start > index && preroll != 0 {
            // A Vorbis seek needs a packet of overlap. Seeking to the beginning also covers the
            // case where the demuxer's first usable packet lands after a near-start target.
            self.reset_at(self.start_timestamp)?;
            (start, frames) = self.read_frames()?;
        }
        if start > index {
            return Err(decode_error(
                "seek did not reach the requested source frame",
            ));
        }
        self.next_frame = Some(start);
        self.pending = Some(frames);
        Ok(start)
    }

    fn decode_chunk(&mut self) -> Result<Vec<Frame>, AudioStreamError> {
        let next = self.next_frame.unwrap_or(0);
        if next >= self.info.frames {
            return Err(decode_error("unexpected end of audio stream"));
        }
        let mut frames = match self.pending.take() {
            Some(frames) => frames,
            None => self.read_frames()?.1,
        };
        frames.truncate(self.info.frames - next);
        self.next_frame = Some(next + frames.len());
        Ok(frames)
    }
}

impl Decoder for StreamDecoder {
    type Error = AudioStreamError;

    fn sample_rate(&self) -> u32 {
        self.info.sample_rate
    }

    fn num_frames(&self) -> usize {
        self.info.frames
    }

    fn decode(&mut self) -> Result<Vec<Frame>, Self::Error> {
        if self.failed.load(Ordering::Relaxed) {
            // Kira stops this voice on the next render callback. Let its worker fill the bounded
            // queue with silence in the meantime instead of retrying the failed read in a loop.
            return Ok(vec![Frame::ZERO; 128]);
        }
        self.decode_chunk()
            .inspect_err(|_| self.failed.store(true, Ordering::Relaxed))
    }

    fn seek(&mut self, index: usize) -> Result<usize, Self::Error> {
        if self.failed.load(Ordering::Relaxed) {
            return Ok(index);
        }
        self.seek_packet(index)
            .inspect_err(|_| self.failed.store(true, Ordering::Relaxed))
    }
}

fn decode_error(error: impl std::fmt::Display) -> AudioStreamError {
    AudioStreamError::Decode(error.to_string())
}
