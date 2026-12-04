use std::{sync::Arc, time::Duration};

use nara::{
    audio::{AudioError, AudioStreamFormat},
    prelude::{AudioMixer, AudioStream, AudioStreamSettings},
};

pub(super) const IDLE_TRACK: &str = "0193f300-657f-7000-8000-000000000002";

pub(super) fn decode_track(
    bytes: impl Into<Arc<[u8]>>,
    id: &str,
    format: AudioStreamFormat,
) -> Result<AudioStream, String> {
    let stream = AudioStream::from_bytes(bytes).map_err(|error| error.to_string())?;
    if stream.format() != format {
        return Err(format!(
            "Relay Vault track {id} must contain {format:?} audio"
        ));
    }
    Ok(stream)
}

pub(super) fn crossfade(
    mixer: &mut AudioMixer,
    stream: &AudioStream,
    duration: Duration,
) -> Result<(), AudioError> {
    mixer.crossfade_bgm(
        stream,
        AudioStreamSettings {
            volume: 0.42,
            loop_region: Some(Duration::ZERO..stream.duration()),
            ..Default::default()
        },
        duration,
    )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use nara::audio::PlaybackState;

    #[test]
    fn web_idle_track_starts_mixer_owned_vorbis_bgm() {
        let idle = include_bytes!("../../assets/music-idle.ogg");
        let charged = include_bytes!("../../assets/music-charged.opus");
        let stream = decode_track(idle.as_slice(), IDLE_TRACK, AudioStreamFormat::Vorbis).unwrap();
        assert!(decode_track(charged.as_slice(), IDLE_TRACK, AudioStreamFormat::Vorbis).is_err());
        assert!(!stream.duration().is_zero());

        let mut mixer = AudioMixer::mock().unwrap();
        assert!(mixer.bgm_playback().is_none());
        crossfade(&mut mixer, &stream, Duration::ZERO).unwrap();
        assert_eq!(
            mixer.bgm_playback().unwrap().state(),
            PlaybackState::Playing
        );
    }
}
