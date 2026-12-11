use std::ops::Range;

use symphonia::{
    core::{
        audio::GenericAudioBufferRef,
        codecs::audio::{AudioCodecParameters, AudioDecoder, well_known::CODEC_ID_OPUS},
        errors::{Error, Result},
        formats::Track,
        packet::Packet,
    },
    default::get_codecs,
};
use symphonia_opus::OpusDecoder;

pub(super) fn audio_decoder(params: &AudioCodecParameters) -> Result<Box<dyn AudioDecoder>> {
    if params.codec != CODEC_ID_OPUS {
        return get_codecs().make_audio_decoder(params, &Default::default());
    }
    if params.extra_data.as_deref().and_then(|head| head.get(18)) != Some(&0) {
        return Err(Error::Unsupported(
            "expected Ogg Opus channel mapping family 0",
        ));
    }
    Ok(Box::new(OpusDecoder::try_new(params, &Default::default())?))
}

pub(super) fn first_playable_timestamp(track: &Track) -> Result<i64> {
    track
        .start_ts
        .get()
        .checked_add(i64::from(track.delay.unwrap_or(0)))
        .ok_or(Error::DecodeError("invalid first audio timestamp"))
}

pub(super) fn decode_packet<'a>(
    decoder: &'a mut dyn AudioDecoder,
    packet: &Packet,
    first_playable_timestamp: Option<i64>,
) -> Result<(GenericAudioBufferRef<'a>, Range<usize>)> {
    let opus = decoder.codec_params().codec == CODEC_ID_OPUS;
    if opus && packet.data.is_empty() {
        return Err(Error::DecodeError("empty Opus packet"));
    }
    let audio = decoder.decode(packet)?;
    let mut playable = 0..audio.frames();
    if opus {
        // symphonia-opus returns the complete packet. Vorbis applies the packet trims itself.
        let start = packet.trim_start.get();
        let end = (audio.frames() as u64)
            .checked_sub(packet.trim_end.get())
            .filter(|&end| start <= end)
            .ok_or(Error::DecodeError("invalid Opus packet trim"))?;
        playable = start as usize..end as usize;
    }
    if let Some(first) = first_playable_timestamp {
        let timestamp = packet.pts.saturating_add(packet.trim_start).get();
        let skipped = usize::try_from(first.saturating_sub(timestamp).max(0)).unwrap_or(usize::MAX);
        playable.start += skipped.min(playable.len());
    }
    Ok((audio, playable))
}
