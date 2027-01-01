use std::io::Cursor;

use kira::Frame;
use symphonia::{
    core::{
        checksum::Crc32,
        codecs::audio::well_known::{
            CODEC_ID_OPUS, CODEC_ID_PCM_F32LE, CODEC_ID_PCM_F64LE, CODEC_ID_PCM_S16LE,
            CODEC_ID_PCM_S24LE, CODEC_ID_PCM_S32LE, CODEC_ID_PCM_U8, CODEC_ID_VORBIS,
        },
        formats::TrackType,
        io::{MediaSourceStream, Monitor},
    },
    default::get_probe,
};

use crate::codec::{audio_decoder, decode_packet, first_playable_timestamp};

use super::{AudioClipError, AudioCodec, AudioMetadata, MAX_DECODED_FRAMES};

const HEADER_MISMATCH: AudioClipError =
    AudioClipError::InvalidCooked("header does not match decoded audio");

pub(super) fn source(
    bytes: &[u8],
    header: Option<&AudioMetadata>,
    mut frames: Option<&mut Vec<Frame>>,
) -> Result<AudioMetadata, AudioClipError> {
    let codec = sniff_codec(bytes)?;
    if header.is_some_and(|header| header.codec != codec) {
        return Err(HEADER_MISMATCH);
    }
    let wav_bytes = match codec {
        AudioCodec::PcmWav => Some(wav_data_bytes(bytes)?),
        AudioCodec::OggVorbis | AudioCodec::Opus => {
            validate_ogg_pages(bytes)?;
            None
        }
    };

    let stream = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
    let mut format = get_probe()
        .probe(
            &Default::default(),
            stream,
            Default::default(),
            Default::default(),
        )
        .map_err(symphonia_error)?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| decode_error("missing audio track"))?;
    let track_id = track.id;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or_else(|| decode_error("missing audio codec parameters"))?;
    let sample_rate = params
        .sample_rate
        .filter(|rate| *rate != 0)
        .ok_or_else(|| decode_error("invalid sample rate"))?;
    let channels = match params.channels.as_ref().map(|channels| channels.count()) {
        Some(1) => 1_u16,
        Some(2) => 2,
        _ => return Err(decode_error("expected mono or stereo audio")),
    };
    let first_playable_timestamp = first_playable_timestamp(track).map_err(symphonia_error)?;
    let declared_frames = track
        .num_frames
        .and_then(|end| u64::try_from(i128::from(end) - i128::from(first_playable_timestamp)).ok());

    let source_frames = if let Some(wav_bytes) = wav_bytes {
        let sample_bytes = match params.codec {
            CODEC_ID_PCM_U8 => 1,
            CODEC_ID_PCM_S16LE => 2,
            CODEC_ID_PCM_S24LE => 3,
            CODEC_ID_PCM_S32LE | CODEC_ID_PCM_F32LE => 4,
            CODEC_ID_PCM_F64LE => 8,
            _ => return Err(decode_error("expected uncompressed PCM in WAV")),
        };
        let frame_bytes = sample_bytes * u64::from(channels);
        if !wav_bytes.is_multiple_of(frame_bytes) {
            return Err(decode_error("WAV data ends in a partial frame"));
        }
        Some(wav_bytes / frame_bytes)
    } else {
        match (codec, params.codec) {
            (AudioCodec::OggVorbis, CODEC_ID_VORBIS) => None,
            (AudioCodec::Opus, CODEC_ID_OPUS) => Some(
                declared_frames
                    .ok_or_else(|| decode_error("missing or invalid Ogg Opus duration"))?,
            ),
            _ => {
                return Err(decode_error(
                    "Ogg identification packet does not match the codec",
                ));
            }
        }
    };
    if header.is_some_and(|header| {
        header.sample_rate != sample_rate
            || header.channels != channels
            || source_frames.is_some_and(|frames| header.frame_count != frames)
    }) {
        return Err(HEADER_MISMATCH);
    }

    let expected_frames = header.map(|header| header.frame_count).or(source_frames);
    let static_limit = frames.is_some() || codec == AudioCodec::PcmWav;
    if static_limit && let Some(frames) = expected_frames.or(declared_frames) {
        validate_static_frame_count(frames)?;
    }
    let frame_limit = expected_frames.unwrap_or(if static_limit {
        MAX_DECODED_FRAMES as u64
    } else {
        u64::MAX
    });
    let frame_count_mismatch = || {
        if header.is_some() {
            HEADER_MISMATCH
        } else if codec == AudioCodec::Opus {
            decode_error("Opus frame count does not match its granule position")
        } else {
            decode_error("WAV frame count does not match its data length")
        }
    };

    let mut decoder = audio_decoder(params).map_err(symphonia_error)?;
    let playable_start = (codec != AudioCodec::PcmWav).then_some(first_playable_timestamp);
    let channel_count = usize::from(channels);
    let mut samples = Vec::<f32>::new();
    let mut frame_count = 0_u64;
    while let Some(packet) = format.next_packet().map_err(symphonia_error)? {
        if packet.track_id != track_id {
            return Err(decode_error("unexpected audio track"));
        }
        let (audio, playable) =
            decode_packet(decoder.as_mut(), &packet, playable_start).map_err(symphonia_error)?;
        if audio.spec().rate() != sample_rate || audio.num_planes() != channel_count {
            return Err(decode_error("audio format changed during decoding"));
        }
        let total_frames = frame_count.saturating_add(playable.len() as u64);
        if total_frames > frame_limit {
            return Err(if expected_frames.is_some() {
                frame_count_mismatch()
            } else {
                AudioClipError::StaticPcmLimit
            });
        }
        let audio = audio.slice(playable);
        samples.try_reserve(audio.samples_interleaved().saturating_sub(samples.len()))?;
        audio.copy_to_vec_interleaved(&mut samples);
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(AudioClipError::NonFiniteSamples);
        }
        if let Some(frames) = frames.as_deref_mut() {
            let total_frames = total_frames as usize;
            if total_frames > frames.capacity() {
                // Grow amortized within the limit as packets are decoded.
                let capacity = frames
                    .capacity()
                    .saturating_mul(2)
                    .max(total_frames)
                    .min(frame_limit as usize);
                frames.try_reserve_exact(capacity - frames.len())?;
            }
            if channels == 1 {
                frames.extend(samples.iter().copied().map(Frame::from_mono));
            } else {
                frames.extend(
                    samples
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| Frame::new(pair[0], pair[1])),
                );
            }
        }
        frame_count = total_frames;
    }
    if expected_frames.is_some_and(|expected| expected != frame_count) {
        return Err(frame_count_mismatch());
    }
    if frame_count == 0 {
        return Err(AudioClipError::Empty);
    }

    Ok(AudioMetadata {
        codec,
        sample_rate,
        channels,
        frame_count,
    })
}

fn sniff_codec(bytes: &[u8]) -> Result<AudioCodec, AudioClipError> {
    if bytes.starts_with(b"RIFF") {
        return Ok(AudioCodec::PcmWav);
    }
    let (header, rest) = bytes
        .split_first_chunk::<27>()
        .filter(|(header, _)| header.starts_with(b"OggS"))
        .ok_or_else(|| decode_error("expected Ogg Vorbis, Ogg Opus or PCM WAV"))?;
    let (segments, body) = rest
        .split_at_checked(usize::from(header[26]))
        .ok_or_else(|| decode_error("truncated Ogg segment table"))?;
    let (last, &lace) = segments
        .iter()
        .enumerate()
        .find(|&(_, &lace)| lace < 255)
        .ok_or_else(|| decode_error("missing Ogg identification packet"))?;
    let packet = body
        .get(..255 * last + usize::from(lace))
        .ok_or_else(|| decode_error("truncated Ogg identification packet"))?;
    if packet.starts_with(b"OpusHead") {
        Ok(AudioCodec::Opus)
    } else if packet.starts_with(b"\x01vorbis") {
        Ok(AudioCodec::OggVorbis)
    } else {
        Err(decode_error("expected Vorbis or Opus in Ogg"))
    }
}

fn wav_data_bytes(bytes: &[u8]) -> Result<u64, AudioClipError> {
    let mut riff = bytes
        .strip_prefix(b"RIFF")
        .and_then(<[u8]>::split_first_chunk::<4>)
        .filter(|(len, data)| u32::from_le_bytes(**len) as usize == data.len())
        .and_then(|(_, data)| data.strip_prefix(b"WAVE"))
        .ok_or_else(|| decode_error("invalid or truncated RIFF/WAVE header"))?;
    let mut data_bytes = None;
    while !riff.is_empty() {
        let (tag, chunk) = riff
            .split_first_chunk::<4>()
            .ok_or_else(|| decode_error("truncated WAV chunk tag"))?;
        let (len, chunk) = chunk
            .split_first_chunk::<4>()
            .ok_or_else(|| decode_error("truncated WAV chunk length"))?;
        let len = u32::from_le_bytes(*len);
        let (_, rest) = chunk
            .split_at_checked(len as usize)
            .ok_or_else(|| decode_error("truncated WAV chunk"))?;
        if tag == b"data" && data_bytes.replace(u64::from(len)).is_some() {
            return Err(decode_error("multiple WAV data chunks"));
        }
        // RIFF aligns the next chunk to an even byte offset.
        riff = if len % 2 != 0 && !rest.is_empty() {
            &rest[1..]
        } else {
            rest
        };
    }
    data_bytes.ok_or_else(|| decode_error("missing WAV data chunk"))
}

fn validate_ogg_pages(mut bytes: &[u8]) -> Result<(), AudioClipError> {
    let serial = bytes.get(14..18);
    let mut sequence = 0_u32;
    let mut continued = false;
    while !bytes.is_empty() {
        let (header, rest) = bytes
            .split_first_chunk::<27>()
            .ok_or_else(|| decode_error("truncated Ogg page header"))?;
        let flags = header[5];
        // A static clip contains one complete logical stream. The demuxer can otherwise
        // recover by dropping corrupt pages, hiding missing samples from the cooker.
        if &header[..5] != b"OggS\0"
            || flags & !0x07 != 0
            || (flags & 0x01 != 0) != continued
            || (flags & 0x02 != 0) != (sequence == 0)
            || Some(&header[14..18]) != serial
            || header[18..22] != sequence.to_le_bytes()
        {
            return Err(decode_error("invalid or missing Ogg page"));
        }
        let (segments, body) = rest
            .split_at_checked(usize::from(header[26]))
            .ok_or_else(|| decode_error("truncated Ogg segment table"))?;
        let body_len = segments.iter().map(|&size| usize::from(size)).sum();
        let (body, rest) = body
            .split_at_checked(body_len)
            .ok_or_else(|| decode_error("truncated Ogg page body"))?;
        let mut checksum = Crc32::new(0);
        checksum.process_buf_bytes(&header[..22]);
        checksum.process_buf_bytes(&[0; 4]);
        checksum.process_buf_bytes(&header[26..]);
        checksum.process_buf_bytes(segments);
        checksum.process_buf_bytes(body);
        if header[22..26] != checksum.crc().to_le_bytes() {
            return Err(decode_error("Ogg page checksum mismatch"));
        }
        if let Some(&last) = segments.last() {
            continued = last == 255;
        }
        if flags & 0x04 != 0 {
            return if rest.is_empty() && !continued {
                Ok(())
            } else {
                Err(decode_error("invalid Ogg end-of-stream page"))
            };
        }
        sequence = sequence.wrapping_add(1);
        bytes = rest;
    }
    Err(decode_error("missing Ogg end-of-stream page"))
}

fn decode_error(message: &str) -> AudioClipError {
    AudioClipError::Decode(message.to_owned())
}

pub(super) fn validate_static_frame_count(frames: u64) -> Result<(), AudioClipError> {
    if frames > MAX_DECODED_FRAMES as u64 {
        return Err(AudioClipError::StaticPcmLimit);
    }
    Ok(())
}

fn symphonia_error(error: symphonia::core::errors::Error) -> AudioClipError {
    AudioClipError::Decode(error.to_string())
}
