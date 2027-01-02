//! Sequencer timelines authored as `.timeline.ron` and delivered as `NTML v1`.

mod asset;
#[cfg(feature = "cooked")]
mod cooked;
pub mod preview;
#[cfg(feature = "runtime")]
mod runtime;
mod sampling;
mod tactical;
pub use tactical::TacticalActionSequence;
#[cfg(feature = "authoring")]
mod source;

pub use asset::{
    ActivationInterval, AudioCueMarker, CameraCutMarker, MAX_TIMELINE_COOKED_BYTES,
    MAX_TIMELINE_KEYS, MAX_TIMELINE_KEYS_PER_TRACK, MAX_TIMELINE_TRACKS, SignalMarker,
    TimelineAsset, TimelineError, TimelineInterpolation, TimelineKeyframe, TimelineTarget,
    TimelineTrack,
};
pub use preview::*;
#[cfg(feature = "runtime")]
pub use runtime::{
    FixedTimelineCursor, StrictTimelinePlugin, TIMELINE_PLUGIN_ID, TimelineActivationEvent,
    TimelineAudioCueEvent, TimelineBindings, TimelineCameraCutEvent, TimelineFinished,
    TimelineLoader, TimelineLoaderError, TimelineLoopMode, TimelineOccurrence, TimelineOutput,
    TimelineOutputs, TimelinePlaybackError, TimelinePlaybackState, TimelinePlayer, TimelinePlugin,
    TimelinePortableError, TimelinePortableSnapshot, TimelineSeek, TimelineSignalEvent,
    TimelineUpdateSet, timeline_activation_owner,
};
#[cfg(feature = "cook")]
pub use source::register_timeline_importer;
#[cfg(feature = "authoring")]
pub use source::{MAX_TIMELINE_SOURCE_BYTES, TimelineSource, TimelineSourceError};
