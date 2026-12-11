use std::time::Duration;

use nara::{
    asset::NpakEntryKind,
    audio::{AudioError, AudioStreamFormat},
    prelude::{AudioMixer, AudioStream, AudioStreamSettings, RuntimeAssetSource},
};

pub(super) const IDLE_TRACK: &str = "0193f300-657f-7000-8000-000000000002";

pub(super) fn load_track(
    source: &RuntimeAssetSource,
    id: &str,
    format: AudioStreamFormat,
) -> crate::GameResult<AudioStream> {
    let bytes = source
        .backend()
        .read_asset(id.parse()?, Some(NpakEntryKind::Audio))?;
    let stream = AudioStream::from_cooked(bytes)?;
    if stream.format() != format {
        return Err(format!("Relay Vault track {id} must contain {format:?} audio").into());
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
    use nara::{
        asset::cooked::{NpakCompression, NpakInput, encode_npak},
        audio::{PlaybackState, cook_audio},
    };

    #[test]
    fn web_idle_track_starts_mixer_owned_vorbis_bgm() {
        let idle = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/music-idle.ogg");
        let audio = cook_audio(&std::fs::read(idle).unwrap()).unwrap();
        let archive = encode_npak(&[NpakInput::new(
            IDLE_TRACK.parse().unwrap(),
            NpakEntryKind::Audio,
            &audio,
            NpakCompression::None,
        )])
        .unwrap();
        let source = RuntimeAssetSource::from_npak_bytes(archive).unwrap();
        let stream = load_track(&source, IDLE_TRACK, AudioStreamFormat::Vorbis).unwrap();
        assert!(load_track(&source, IDLE_TRACK, AudioStreamFormat::Opus).is_err());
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
