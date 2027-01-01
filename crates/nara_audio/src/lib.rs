#![cfg_attr(not(test), forbid(unsafe_code))]

//! Game audio for typed clips, ECS players, a shared mixer, and bounded music streams.
//!
//! Install [`AudioPlugin`] to run gameplay audio after fixed-step spatial propagation and
//! realtime clip players during frame updates. When scheduling audio directly, install an
//! [`AudioMixer`] with [`setup_audio`] and call
//! [`AudioMixer::advance_mock`] before [`update_audio_players`] in headless runs. The device
//! callback owns the playback clock when hardware is active. Spatial loops use a logical
//! clock across physical and virtual playback. Set the [`AudioVoiceBudget`] resource to
//! tune admission and inspect [`AudioVoiceDiagnostics`] for occupancy and transitions.
//! [`AudioPlayer::with_virtualization`] overrides the automatic spatial-loop policy.
//!
//! With [`AssetPlugin`](nara_asset::AssetPlugin), [`AudioPlugin`] registers a loader for source
//! PCM WAV, Ogg Vorbis, Ogg Opus, and cooked NAUD clips and a loader for NAMX mixes.
//! [`AudioClipSource`] resolves a stable clip ID into an ECS player with the same transport as
//! a player created in code. Spatial audio reads propagated scene transforms. 2D playback also
//! reads [`nara_scene::spatial::Transform`] and follows the propagated hierarchy.
//! Static clips and mixer buses share the same implementation for desktop and Web Audio output.

pub mod acoustics;
pub use acoustics::*;
pub mod rollback;
pub use rollback::*;
mod backend;
pub use backend::pending::*;
mod profile;
pub(crate) mod realtime;
pub use profile::{AudioRuntimeProfile, PcmStreamBudget};
mod telemetry;
pub use nara_app::AudioEpoch;
const FIRST_EPOCH: AudioEpoch = AudioEpoch::new(std::num::NonZeroU64::MIN);
#[cfg(any(test, feature = "device"))]
fn next_epoch(epoch: AudioEpoch) -> Option<AudioEpoch> {
    epoch.non_zero().checked_add(1).map(AudioEpoch::new)
}
pub use telemetry::*;
mod clip;
mod codec;
mod dsp;
mod handoff;
mod mix_asset;
mod mixer;
pub mod music;
#[cfg(feature = "occlusion-3d")]
pub mod occlusion_3d;
mod occlusion_probe;
mod one_shot;
#[cfg(feature = "occlusion-3d")]
pub use occlusion_3d::{AUDIO_OCCLUSION_3D_PLUGIN_ID, AudioOcclusion3dPlugin};
pub use occlusion_probe::AudioOcclusionProbe3d;
mod player;
mod plugin;
mod source;
mod spatial;
mod stream;
mod sync_cell;
pub mod synth;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod test_allocations;

pub use backend::{AudioBackendDiagnostics, AudioContextState};
#[cfg(feature = "authoring")]
pub use clip::register_audio_importer;
pub use clip::{
    AudioClip, AudioClipError, AudioClipLoader, AudioClipPcmTracker, AudioCodec, NAUD_HEADER_BYTES,
    cook_audio, cooked_audio_codec, cooked_audio_fits_static_limit, validate_cooked_audio,
};
pub use dsp::{
    BusEffectConfig, DistortionKind, DspParameterError, EqBandKind, FilterMode,
    LookaheadLimiterHandle, LookaheadLimiterSettings, MAX_EFFECTS_PER_BUS,
    MAX_MIXER_DSP_MEMORY_BYTES,
};
pub use mix_asset::definitions::*;
#[cfg(feature = "authoring")]
pub use mix_asset::register_audio_mix_importer;
pub use mix_asset::{
    AudioBusDef, AudioBusSnapshot, AudioMixAsset, AudioMixError, AudioMixLoader, AudioMixSnapshot,
    AudioMixSource, BusDuckingDef, BusEffectSnapshot, MAX_AUDIO_MIX_COOKED_BYTES,
    MAX_AUDIO_MIX_SOURCE_BYTES, ReverbSendDef,
};
pub use mixer::{
    AudioBus, AudioBusId, AudioBusMeter, AudioBusSettings, AudioClockMode, AudioError,
    AudioGraphError, AudioMixGraph, AudioMixer, AudioOutput, AudioSendId, BusDucking,
    GraphEdgeDescription, GraphEdgeKind, MAX_AUDIO_BUSES, MAX_SEND_TRACKS, RenderPlan,
    ReverbSendConfig, SendPoolConfig, SnapshotLayer, VoiceAdmissionLimits, VoiceAdmissionPool,
    VoicePoolTotals,
};
pub use music::*;
pub use nara_scene::spatial::{
    AudioDopplerSettings, AudioListener3d, AudioReverbZone3d, AudioVelocity3d, SpatialAudio3d,
};
pub use one_shot::{AudioClipBank, OneShot, OneShotOptions};
pub use player::{
    AudioFinished, AudioPlayback, AudioPlayer, AudioVoiceBudget, AudioVoiceDiagnostics,
    PlaybackState, VoiceVirtualization, reconcile_audio_voices, setup_audio, update_audio_players,
};
pub use plugin::{
    AUDIO_PLUGIN_ID, AudioPlugin, AudioSpatialSet, MusicDeckSet, builtin_audio_schemas, plugin,
};
pub use source::AudioClipSource;
pub use spatial::{
    AttenuationModel, AudioAttenuation, AudioCone3d, AudioListener2d, AudioOcclusion,
    AudioOcclusion3d, SpatialAudio2d, select_audio_listener_3d,
};
pub use stream::{
    AudioStream, AudioStreamError, AudioStreamFormat, AudioStreamOptions, AudioStreamPlayback,
    AudioStreamPlayer, AudioStreamSettings, StreamPlayback,
};

/// Common imports for clip and stream playback, mixing, spatial audio, and audio authoring.
pub mod prelude {
    #[cfg(feature = "occlusion-3d")]
    pub use crate::AudioOcclusion3dPlugin;
    pub use crate::AudioOcclusionProbe3d;
    pub use crate::{
        AttenuationModel, AudioAttenuation, AudioBackendDiagnostics, AudioBusId, AudioBusMeter,
        AudioBusSettings, AudioClip, AudioClipBank, AudioClipError, AudioClipSource,
        AudioClockMode, AudioCodec, AudioCone3d, AudioContextState, AudioDopplerSettings,
        AudioError, AudioFinished, AudioListener2d, AudioListener3d, AudioMixAsset, AudioMixer,
        AudioOcclusion, AudioOcclusion3d, AudioPlayback, AudioPlayer, AudioPlugin,
        AudioReverbZone3d, AudioRuntimeProfile, AudioSendId, AudioStream, AudioStreamError,
        AudioStreamFormat, AudioStreamOptions, AudioStreamPlayback, AudioStreamPlayer,
        AudioStreamSettings, AudioVelocity3d, AudioVoiceBudget, AudioVoiceDiagnostics,
        BeatQuantize, BusDucking, BusEffectConfig, LookaheadLimiterSettings, MusicClock, MusicDeck,
        MusicDeckSet, MusicError, MusicStateMix, MusicStemSpec, OneShot, OneShotOptions,
        PlaybackState, ReverbSendConfig, SpatialAudio2d, SpatialAudio3d, StreamPlayback,
        VoiceVirtualization,
    };
    #[cfg(feature = "authoring")]
    pub use crate::{
        AudioMixSource, cook_audio, register_audio_importer, register_audio_mix_importer,
    };
    #[cfg(feature = "cooked")]
    pub use crate::{cooked_audio_codec, cooked_audio_fits_static_limit, validate_cooked_audio};
}
