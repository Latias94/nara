//! Game audio for typed clips, ECS players, a shared mixer, and bounded music streams.
//!
//! Install [`AudioPlugin`] to run gameplay audio after fixed-step spatial propagation and
//! realtime clip players during frame updates. When scheduling audio directly, install an
//! [`AudioMixer`] with [`setup_audio`] and call
//! [`AudioMixer::advance_mock`] before [`update_audio_players`] in headless runs. The device
//! callback owns the playback clock when hardware is active.
//!
//! With [`AssetPlugin`](nara_asset::AssetPlugin), [`AudioPlugin`] registers a loader for source
//! WAV, Ogg Vorbis and cooked NAUD clips, and a loader for NAMX mixes. [`AudioClipSource`] resolves a stable clip ID into
//! an ECS player with the same transport as a player created in code. Spatial audio reads
//! propagated scene transforms. 2D playback also supports [`AudioPosition2d`] as a fallback.
//! Static clips and mixer buses share the same implementation for desktop and Web Audio output.

mod backend;
mod clip;
mod dsp;
mod handoff;
mod mix_asset;
mod mixer;
mod one_shot;
mod player;
mod plugin;
mod source;
mod spatial;
mod stream;

#[cfg(feature = "authoring")]
pub use clip::register_audio_importer;
pub use clip::{
    AudioClip, AudioClipError, AudioClipLoader, AudioCodec, NAUD_HEADER_BYTES, cook_audio,
    cooked_audio_codec, cooked_audio_fits_static_limit, validate_cooked_audio,
};
pub use dsp::{
    BusEffectConfig, DistortionKind, DspParameterError, EqBandKind, FilterMode,
    LookaheadLimiterHandle, LookaheadLimiterSettings, MAX_EFFECTS_PER_BUS,
    MAX_MIXER_DSP_MEMORY_BYTES,
};
#[cfg(feature = "authoring")]
pub use mix_asset::register_audio_mix_importer;
pub use mix_asset::{
    AudioBusDef, AudioBusSnapshot, AudioMixAsset, AudioMixError, AudioMixLoader, AudioMixSnapshot,
    AudioMixSource, BusDuckingDef, BusEffectSnapshot, MAX_AUDIO_MIX_COOKED_BYTES,
    MAX_AUDIO_MIX_SOURCE_BYTES, ReverbSendDef,
};
pub use mixer::{
    AudioBus, AudioBusId, AudioBusMeter, AudioBusSettings, AudioClockMode, AudioError, AudioMixer,
    AudioOutput, AudioSendId, BusDucking, MAX_AUDIO_BUSES, MAX_SEND_TRACKS, ReverbSendConfig,
    SendPoolConfig,
};
pub use nara_scene::spatial::{
    AudioDopplerSettings, AudioListener3d, AudioReverbZone3d, AudioVelocity3d, SpatialAudio3d,
};
pub use one_shot::{AudioClipBank, OneShot, OneShotOptions};
pub use player::{
    AudioFinished, AudioPlayback, AudioPlayer, PlaybackState, setup_audio, update_audio_players,
};
pub use plugin::{AUDIO_PLUGIN_ID, AudioPlugin, AudioSpatialSet, builtin_audio_schemas};
pub use source::AudioClipSource;
pub use spatial::{
    AttenuationModel, AudioAttenuation, AudioCone3d, AudioListener, AudioOcclusion,
    AudioOcclusion3d, AudioPosition2d, SpatialAudio, select_audio_listener_3d,
};
pub use stream::{
    AudioStream, AudioStreamError, AudioStreamFormat, AudioStreamOptions, AudioStreamPlayback,
    AudioStreamPlayer, AudioStreamSettings, StreamPlayback,
};
