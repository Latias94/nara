use crate::clip::valid_tangent;
use std::{collections::BTreeSet, mem::discriminant, sync::Arc};

use nara_asset::AssetProductRef;
use nara_core::{AssetId, EntityUuid};
use nara_reflect::{
    ComponentFieldPath, ComponentFieldPathParseError, ComponentTypeId, ComponentTypeIdError,
};

use crate::{KeyframeValue, MAX_PROPERTY_ANIMATION_TRACKS, PropertyTangents};

#[cfg(any(feature = "cooked", feature = "authoring"))]
pub(super) const VERSION: u16 = 1;
pub const MAX_TIMELINE_TRACKS: usize = MAX_PROPERTY_ANIMATION_TRACKS;
pub const MAX_TIMELINE_KEYS_PER_TRACK: usize = 16_384;
pub const MAX_TIMELINE_KEYS: usize = 65_536;
pub const MAX_TIMELINE_COOKED_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_TEXT_BYTES: usize = 16 * 1024;
#[cfg(feature = "runtime")]
pub(super) const MAX_MESSAGE_BYTES_PER_UPDATE: usize = 16 * 1024 * 1024;

/// Resolves relative to the entity carrying the timeline player.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum TimelineTarget {
    SelfEntity,
    EntityUuid(EntityUuid),
    Named(String),
}

/// Interpolation from this key to the next. Discrete values hold until the next key.
#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub enum TimelineInterpolation {
    Step,
    #[default]
    Linear,
    /// The control points of a timing curve from `(0, 0)` to `(1, 1)`.
    CubicBezier {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
    },
    /// This key's derivatives in value units per second. A Hermite segment uses this
    /// key's outgoing derivative and the next key's incoming derivative (zero if absent).
    Hermite(Box<PropertyTangents>),
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct TimelineKeyframe {
    pub time_secs: f32,
    pub value: KeyframeValue,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub interpolation: TimelineInterpolation,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct SignalMarker {
    pub time_secs: f32,
    pub name: String,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub payload: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct AudioCueMarker {
    pub time_secs: f32,
    pub clip: AssetId,
    pub bus: String,
    pub volume: f32,
    pub pitch: f32,
    pub target: TimelineTarget,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct ActivationInterval {
    pub start_secs: f32,
    pub end_secs: f32,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct CameraCutMarker {
    pub time_secs: f32,
    pub camera: TimelineTarget,
    pub blend_secs: f32,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub enum TimelineTrack {
    Property {
        target: TimelineTarget,
        component_type: String,
        field_path: String,
        keyframes: Vec<TimelineKeyframe>,
    },
    Signal {
        name: String,
        markers: Vec<SignalMarker>,
    },
    AudioCue {
        markers: Vec<AudioCueMarker>,
    },
    Activation {
        target: TimelineTarget,
        intervals: Vec<ActivationInterval>,
        restore_on_stop: bool,
    },
    CameraCut {
        markers: Vec<CameraCutMarker>,
    },
}

impl TimelineTrack {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Property { keyframes, .. } => keyframes.len(),
            Self::Signal { markers, .. } => markers.len(),
            Self::AudioCue { markers } => markers.len(),
            Self::Activation { intervals, .. } => intervals.len(),
            Self::CameraCut { markers } => markers.len(),
        }
    }
}

#[cfg(feature = "runtime")]
impl TimelineTrack {
    pub(super) fn marker_message_bytes(&self, index: usize) -> usize {
        // Logical envelopes include identity and payload fields. Charge heap text separately.
        const SIGNAL: usize = 128;
        const AUDIO: usize = 160;
        const CAMERA: usize = 112;

        let target_bytes = |target: &TimelineTarget| match target {
            TimelineTarget::Named(name) => name.len(),
            _ => 0,
        };
        match self {
            Self::Signal { name, markers } => {
                let marker = &markers[index];
                SIGNAL
                    + name.len()
                    + marker.name.len()
                    + marker.payload.as_ref().map_or(0, String::len)
            }
            Self::AudioCue { markers } => {
                let marker = &markers[index];
                AUDIO + marker.bus.len() + target_bytes(&marker.target)
            }
            Self::CameraCut { markers } => CAMERA + target_bytes(&markers[index].camera),
            _ => 0,
        }
    }
}

/// Immutable timeline data. Audio references are deduplicated and sorted by product key.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineAsset {
    duration: f32,
    tracks: Arc<[TimelineTrack]>,
    asset_dependencies: Arc<[AssetProductRef]>,
    #[cfg(feature = "runtime")]
    pub(super) targets: Arc<[TimelineTarget]>,
    #[cfg(feature = "runtime")]
    pub(super) properties: Arc<[PropertyBinding]>,
    #[cfg(feature = "runtime")]
    pub(super) events: Arc<super::runtime::EventIndex>,
}

#[cfg(feature = "runtime")]
#[derive(Debug, PartialEq)]
pub(super) struct PropertyBinding {
    pub track: usize,
    pub component: ComponentTypeId,
    pub path: ComponentFieldPath,
}

impl TimelineAsset {
    /// Validates tracks in authored order. Simultaneous markers keep their authored order.
    pub fn new(duration: f32, mut tracks: Vec<TimelineTrack>) -> Result<Self, TimelineError> {
        if !nonnegative(duration) {
            return Err(TimelineError::InvalidDuration);
        }
        check_limit("tracks", tracks.len(), MAX_TIMELINE_TRACKS)?;
        let mut remaining = MAX_TIMELINE_KEYS;
        let mut dependencies = BTreeSet::new();
        let mut fields = BTreeSet::new();
        #[cfg(feature = "runtime")]
        let mut properties = Vec::new();
        for (index, track) in tracks.iter_mut().enumerate() {
            check_limit(
                "keys in one track",
                track.len(),
                MAX_TIMELINE_KEYS_PER_TRACK,
            )?;
            reserve_keys(&mut remaining, track.len())?;
            match track {
                TimelineTrack::Property {
                    target,
                    component_type,
                    field_path,
                    keyframes,
                } => {
                    validate_target(target)?;
                    let component = ComponentTypeId::try_new(component_type.as_str())?;
                    check_limit(
                        "field path bytes",
                        field_path.len(),
                        crate::clip::MAX_PATH_BYTES,
                    )?;
                    let path: ComponentFieldPath = field_path.parse()?;
                    check_limit("field path segments", path.segments().len(), 32)?;
                    let path =
                        crate::material::canonical_alias(component.as_str(), &path).unwrap_or(path);
                    if component.as_str() == crate::MATERIAL_ANIMATION_COMPONENT_ID {
                        *field_path = path.to_string();
                        check_limit(
                            "field path bytes",
                            field_path.len(),
                            crate::clip::MAX_PATH_BYTES,
                        )?;
                    }
                    if !fields.insert((&*target, component.clone(), path.clone())) {
                        return Err(TimelineError::InvalidTrack(
                            index,
                            "duplicate property target",
                        ));
                    }
                    validate_keyframes(index, keyframes, duration)?;
                    #[cfg(feature = "runtime")]
                    properties.push(PropertyBinding {
                        track: index,
                        component,
                        path,
                    });
                }
                TimelineTrack::Signal { name, markers } => {
                    validate_name(name)?;
                    validate_times(
                        index,
                        duration,
                        markers.iter().map(|marker| marker.time_secs),
                        false,
                    )?;
                    for marker in markers {
                        marker.time_secs += 0.;
                        validate_name(&marker.name)?;
                        if let Some(payload) = &marker.payload {
                            check_limit("payload bytes", payload.len(), MAX_TEXT_BYTES)?;
                        }
                    }
                }
                TimelineTrack::AudioCue { markers } => {
                    validate_times(
                        index,
                        duration,
                        markers.iter().map(|marker| marker.time_secs),
                        false,
                    )?;
                    for marker in markers {
                        marker.time_secs += 0.;
                        validate_name(&marker.bus)?;
                        validate_target(&marker.target)?;
                        if !nonnegative(marker.volume)
                            || !marker.pitch.is_finite()
                            || marker.pitch <= 0.0
                        {
                            return Err(TimelineError::InvalidTrack(
                                index,
                                "invalid audio volume or pitch",
                            ));
                        }
                        dependencies.insert(AssetProductRef::primary(marker.clip));
                    }
                }
                TimelineTrack::Activation {
                    target, intervals, ..
                } => {
                    validate_target(target)?;
                    let mut previous_end = 0.0;
                    for interval in intervals {
                        if !in_duration(interval.start_secs, duration)
                            || !in_duration(interval.end_secs, duration)
                            || interval.start_secs < previous_end
                            || interval.start_secs >= interval.end_secs
                        {
                            return Err(TimelineError::InvalidTrack(
                                index,
                                "invalid or overlapping activation intervals",
                            ));
                        }
                        previous_end = interval.end_secs;
                    }
                }
                TimelineTrack::CameraCut { markers } => {
                    validate_times(
                        index,
                        duration,
                        markers.iter().map(|marker| marker.time_secs),
                        false,
                    )?;
                    for marker in markers {
                        marker.time_secs += 0.;
                        validate_target(&marker.camera)?;
                        if !nonnegative(marker.blend_secs) {
                            return Err(TimelineError::InvalidTrack(
                                index,
                                "invalid camera blend time",
                            ));
                        }
                    }
                }
            }
        }
        #[cfg(feature = "runtime")]
        let events = Arc::new(super::runtime::EventIndex::new(&tracks));
        #[cfg(feature = "runtime")]
        let targets = {
            let mut keys = BTreeSet::new();
            for track in &tracks {
                match track {
                    TimelineTrack::Property { target, .. }
                    | TimelineTrack::Activation { target, .. } => {
                        keys.insert(target);
                    }
                    TimelineTrack::AudioCue { markers } => {
                        keys.extend(markers.iter().map(|m| &m.target))
                    }
                    TimelineTrack::CameraCut { markers } => {
                        keys.extend(markers.iter().map(|m| &m.camera))
                    }
                    TimelineTrack::Signal { .. } => {}
                }
            }
            keys.into_iter().cloned().collect()
        };
        Ok(Self {
            duration,
            tracks: tracks.into(),
            asset_dependencies: dependencies.into_iter().collect(),
            #[cfg(feature = "runtime")]
            targets,
            #[cfg(feature = "runtime")]
            properties: properties.into(),
            #[cfg(feature = "runtime")]
            events,
        })
    }

    #[must_use]
    pub const fn duration(&self) -> f32 {
        self.duration
    }

    #[must_use]
    pub fn tracks(&self) -> &[TimelineTrack] {
        &self.tracks
    }

    #[must_use]
    pub fn asset_dependencies(&self) -> &[AssetProductRef] {
        &self.asset_dependencies
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TimelineError {
    #[error("timeline duration must be finite and nonnegative")]
    InvalidDuration,
    #[error("invalid timeline track {0}: {1}")]
    InvalidTrack(usize, &'static str),
    #[error("timeline names must be nonempty")]
    EmptyName,
    #[error("timeline {0} exceed the limit of {1}")]
    Limit(&'static str, usize),
    #[error(transparent)]
    ComponentId(#[from] ComponentTypeIdError),
    #[error(transparent)]
    FieldPath(#[from] ComponentFieldPathParseError),
    #[cfg(feature = "cooked")]
    #[error("invalid NTML timeline: {0}")]
    InvalidCooked(&'static str),
    #[cfg(feature = "cooked")]
    #[error("unsupported NTML timeline version {0}")]
    UnsupportedVersion(u16),
}

pub(super) fn check_limit(
    what: &'static str,
    count: usize,
    limit: usize,
) -> Result<(), TimelineError> {
    if count > limit {
        return Err(TimelineError::Limit(what, limit));
    }
    Ok(())
}

pub(super) fn reserve_keys(remaining: &mut usize, count: usize) -> Result<(), TimelineError> {
    *remaining = remaining
        .checked_sub(count)
        .ok_or(TimelineError::Limit("total keys", MAX_TIMELINE_KEYS))?;
    Ok(())
}

fn validate_name(name: &str) -> Result<(), TimelineError> {
    if name.is_empty() {
        return Err(TimelineError::EmptyName);
    }
    check_limit("name bytes", name.len(), MAX_TEXT_BYTES)
}

fn validate_target(target: &TimelineTarget) -> Result<(), TimelineError> {
    if let TimelineTarget::Named(name) = target {
        validate_name(name)?;
    }
    Ok(())
}

fn nonnegative(value: f32) -> bool {
    value.is_finite() && value >= 0.0
}

fn in_duration(time: f32, duration: f32) -> bool {
    nonnegative(time) && time <= duration
}

fn validate_times(
    index: usize,
    duration: f32,
    times: impl Iterator<Item = f32>,
    strictly_increasing: bool,
) -> Result<(), TimelineError> {
    let mut previous = -1.0;
    for time in times {
        if !in_duration(time, duration)
            || time < previous
            || strictly_increasing && time == previous
        {
            return Err(TimelineError::InvalidTrack(
                index,
                "invalid or out-of-order time",
            ));
        }
        previous = time;
    }
    Ok(())
}

fn validate_keyframes(
    index: usize,
    keys: &[TimelineKeyframe],
    duration: f32,
) -> Result<(), TimelineError> {
    let Some(first) = keys.first() else {
        return Err(TimelineError::InvalidTrack(index, "missing property keys"));
    };
    validate_times(index, duration, keys.iter().map(|key| key.time_secs), true)?;
    for key in keys {
        if discriminant(&first.value) != discriminant(&key.value)
            || !key.value.is_finite()
            || matches!(key.value, KeyframeValue::Quat(rotation) if !rotation.is_normalized())
        {
            return Err(TimelineError::InvalidTrack(
                index,
                "invalid or mixed property values",
            ));
        }
        if let KeyframeValue::String(value) = &key.value {
            check_limit("keyframe string bytes", value.len(), MAX_TEXT_BYTES)?;
        }
        match &key.interpolation {
            TimelineInterpolation::CubicBezier { x1, y1, x2, y2 }
                if !(0.0..=1.0).contains(x1)
                    || !(0.0..=1.0).contains(x2)
                    || !y1.is_finite()
                    || !y2.is_finite() =>
            {
                return Err(TimelineError::InvalidTrack(
                    index,
                    "invalid cubic Bezier control points",
                ));
            }
            TimelineInterpolation::Hermite(tangents)
                if !valid_tangent(&key.value, &tangents.incoming)
                    || !valid_tangent(&key.value, &tangents.outgoing) =>
            {
                return Err(TimelineError::InvalidTrack(
                    index,
                    "invalid Hermite derivatives",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}
