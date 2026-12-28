use crate::GameResult;
use nara::{
    audio::{
        MusicDirector, MusicQuantization, MusicRule, MusicScore, MusicSegment, MusicSourceMode,
        MusicStinger,
    },
    prelude::*,
};

pub(crate) const MIX: &str = "0193f300-657f-7000-8000-000000000008";
pub(super) const RATE: u32 = 48_000;

#[derive(Resource)]
pub(super) struct RelayAudio {
    pub director: MusicDirector,
    pub playing_charged: bool,
    idle: u32,
    charged: u32,
}

impl RelayAudio {
    pub fn load(world: &mut World, playing_charged: bool) -> GameResult<Self> {
        let handle = load_asset_sync::<AudioMixAsset>(world, MIX.parse()?)?;
        let mix = world
            .resource::<Assets<AudioMixAsset>>()
            .get(handle)
            .ok_or("missing vault mix")?
            .clone();
        let def = mix.source().music.as_ref().ok_or("missing vault score")?;
        let id = |name: &str| {
            def.states
                .iter()
                .position(|s| s.name == name)
                .map(|i| i as u32)
                .ok_or("missing vault state")
        };
        let idle = id(&def.initial_state)?;
        let charged = id("charged")?;
        let mut stems = Vec::new();
        for stem in &def.stems {
            if stem.mode != MusicSourceMode::Resident {
                return Err("deck weights require resident loops".into());
            }
            stems.push(MusicStemSpec {
                name: stem.name.clone(),
                clip: load_asset_sync(world, stem.clip)?,
                initial_weight: 0.0,
            });
        }
        let mut states = Vec::new();
        let mut segments = Vec::new();
        for state in &def.states {
            let segment = def
                .segments
                .iter()
                .find(|s| s.name == state.segment)
                .ok_or("missing vault loop")?;
            segments.push(MusicSegment {
                state: id(&state.name)?,
                sample_rate: RATE,
                start_frame: segment.start_frame,
                end_frame: segment.end_frame,
                markers: vec![],
            });
            states.push(MusicStateMix::new(
                &state.name,
                stems
                    .iter()
                    .map(|s| state.weights.get(&s.name).copied().unwrap_or_default())
                    .collect::<Vec<_>>(),
            ));
        }
        let relay = def
            .stingers
            .iter()
            .find(|s| s.name == "relay")
            .ok_or("missing relay stinger")?;
        let stinger = MusicStinger {
            clip: load_asset_sync(world, relay.clip)?,
            gain: 0.65,
        };
        let mut transitions = Vec::new();
        // NAMX v1 stores the transition pairs and durations. Quantization and the
        // entry stinger are runtime policy, indexed by canonical state name.
        let rate = world
            .resource::<AudioMixer>()
            .causal_snapshot()
            .transport
            .sample_rate;
        for rule in &def.transitions {
            let to = id(&rule.to)?;
            transitions.push(MusicRule {
                from: Some(id(&rule.from)?),
                to,
                quantize: MusicQuantization::NextBar,
                fade_frames: (rule.fade_ms * rate as f32 / 1000.0).round() as u32,
                stinger: (to == charged).then_some(0),
            });
        }
        let score = MusicScore {
            tempo: def.tempo,
            initial_state: if playing_charged { charged } else { idle },
            segments,
            transitions,
            default_transition: None,
            stingers: vec![stinger],
        };
        let deck = MusicDeck::new(
            MusicClock::new(
                def.tempo.bpm_numerator as f32 / def.tempo.bpm_denominator as f32,
                def.tempo.beats_per_bar.into(),
            )?,
            stems,
            states,
        )?;
        let director = MusicDirector::new(deck, score, rate)?;
        world.resource_mut::<AudioMixer>().apply_mix(&mix)?;
        Ok(Self {
            director,
            playing_charged,
            idle,
            charged,
        })
    }

    pub fn transition(&mut self, charged: bool) -> Result<(), MusicError> {
        let target = if charged { self.charged } else { self.idle };
        if self.director.snapshot().state_id == Some(target) {
            self.director.cancel();
        } else {
            self.director.request(target)?;
        }
        self.playing_charged = charged;
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use nara::{
    asset::AssetProductRef,
    audio::{AudioError, AudioStreamFormat},
    prelude::AudioStreamSettings,
};

#[cfg(not(target_arch = "wasm32"))]
pub(super) const IDLE_TRACK: &str = "0193f300-657f-7000-8000-000000000002";

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn load_track(
    source: &RuntimeAssetSource,
    id: &str,
    format: AudioStreamFormat,
) -> crate::GameResult<AudioStream> {
    let stream = AudioStream::from_asset_source(source, AssetProductRef::primary(id.parse()?))?;
    if stream.format() != format {
        return Err(format!("Relay Vault track {id} must contain {format:?} audio").into());
    }
    Ok(stream)
}

#[cfg(not(target_arch = "wasm32"))]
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
        asset::{
            NpakEntryKind,
            cooked::{NpakCompression, NpakInput, encode_npak},
        },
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
