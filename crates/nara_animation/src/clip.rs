use std::{borrow::Cow, mem, sync::Arc, time::Duration};

use nara_core::{Color, EntityUuid, Quat, UuidIdError, Vec2, Vec3, Vec4};
use nara_reflect::{
    ComponentFieldPath, ComponentFieldPathParseError, ComponentFieldPathSegment, ComponentTypeId,
    ComponentTypeIdError,
};
use thiserror::Error;

#[cfg(feature = "cooked")]
mod cooked;
#[cfg(feature = "cooked")]
pub(crate) use cooked::ValueKind;
mod interpolation;
pub(crate) use interpolation::{cubic_sample, valid_tangent};
#[cfg(feature = "runtime")]
mod loader;
#[cfg(feature = "authoring")]
mod source;

#[cfg(feature = "runtime")]
pub use loader::{PropertyAnimationLoader, PropertyAnimationLoaderError};

/// Maximum size in bytes of a `.anim.ron` source document.
pub const MAX_PROPERTY_ANIMATION_SOURCE_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of tracks in one property animation clip.
pub const MAX_PROPERTY_ANIMATION_TRACKS: usize = 1_024;
/// Maximum number of keyframes across all tracks of one property animation clip.
pub const MAX_PROPERTY_ANIMATION_KEYFRAMES: usize = 65_536;
const MAX_MARKERS: usize = 4_096;
const MAX_PATH_SEGMENTS: usize = 32;
pub(crate) const MAX_PATH_BYTES: usize = 1_024;
const MAX_MARKER_BYTES: usize = 256;
const MAX_STRING_BYTES: usize = 16 * 1024;
const MAX_TOTAL_STRING_BYTES: usize = 8 * 1024 * 1024;
const MAX_TIME: Duration = Duration::from_nanos(u64::MAX);

pub use nara_scene_data::Easing;

/// A scalar or aggregate value that can be assigned to a component field.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize, serde::Serialize))]
pub enum KeyframeValue {
    F32(f32),
    Vec2(Vec2),
    Color(#[cfg_attr(feature = "authoring", serde(with = "source::ColorSource"))] Color),
    Bool(bool),
    I64(i64),
    String(String),
    Vec3(Vec3),
    Vec4(Vec4),
    Quat(Quat),
}

impl KeyframeValue {
    /// Interpolates scalar, vector, and linear RGBA channels at normalized progress.
    /// Unit quaternions use shortest-arc spherical interpolation.
    /// Discrete or unmatched variants hold the start value until progress reaches one.
    /// NaN progress selects the start value.
    #[must_use]
    pub fn interpolate<'a>(&'a self, end: &'a Self, progress: f32) -> Cow<'a, Self> {
        if progress <= 0.0 || progress.is_nan() {
            return Cow::Borrowed(self);
        }
        if progress >= 1.0 {
            return Cow::Borrowed(end);
        }
        self.interpolate_between(end, f64::from(progress))
    }

    /// Interpolates without clamping `progress` to `0..=1`, preserving overshoot for `Back*` and
    /// `Elastic*` easings. Non-finite progress selects the start value.
    #[must_use]
    pub fn interpolate_unclamped<'a>(&'a self, end: &'a Self, progress: f32) -> Cow<'a, Self> {
        if !progress.is_finite() || progress == 0.0 {
            return Cow::Borrowed(self);
        }
        if progress == 1.0 {
            return Cow::Borrowed(end);
        }
        self.interpolate_between(end, f64::from(progress))
    }

    fn interpolate_between(&self, end: &Self, progress: f64) -> Cow<'_, Self> {
        let lerp = |start: f32, end: f32| {
            ((1.0 - progress) * f64::from(start) + progress * f64::from(end)) as f32
        };
        let value = match (self, end) {
            (Self::F32(start), Self::F32(end)) => Self::F32(lerp(*start, *end)),
            (Self::Vec2(start), Self::Vec2(end)) => {
                Self::Vec2(Vec2::new(lerp(start.x, end.x), lerp(start.y, end.y)))
            }
            (Self::Vec3(start), Self::Vec3(end)) => Self::Vec3(Vec3::new(
                lerp(start.x, end.x),
                lerp(start.y, end.y),
                lerp(start.z, end.z),
            )),
            (Self::Vec4(start), Self::Vec4(end)) => Self::Vec4(Vec4::new(
                lerp(start.x, end.x),
                lerp(start.y, end.y),
                lerp(start.z, end.z),
                lerp(start.w, end.w),
            )),
            (Self::Quat(start), Self::Quat(end))
                if start.is_normalized() && end.is_normalized() =>
            {
                Self::Quat(start.slerp(*end, progress as f32))
            }
            (Self::Color(start), Self::Color(end)) => Self::Color(Color::rgba(
                lerp(start.r, end.r),
                lerp(start.g, end.g),
                lerp(start.b, end.b),
                lerp(start.a, end.a),
            )),
            _ => return Cow::Borrowed(self),
        };
        Cow::Owned(value)
    }

    pub(super) fn is_finite(&self) -> bool {
        match self {
            Self::F32(value) => value.is_finite(),
            Self::Vec2(value) => value.is_finite(),
            Self::Vec3(value) => value.is_finite(),
            Self::Vec4(value) => value.is_finite(),
            Self::Quat(value) => value.is_finite(),
            Self::Color(Color { r, g, b, a }) => [*r, *g, *b, *a].into_iter().all(f32::is_finite),
            Self::Bool(_) | Self::I64(_) | Self::String(_) => true,
        }
    }

    fn string_len(&self) -> usize {
        match self {
            Self::String(value) => value.len(),
            _ => 0,
        }
    }
}

/// A value at a clip-relative time. Easing applies to the segment starting at this keyframe.
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyKeyframe {
    pub time: Duration,
    pub value: KeyframeValue,
    pub easing: Easing,
    pub tangents: Option<Box<PropertyTangents>>,
}

/// Incoming and outgoing cubic derivatives in value units per second.
/// The variants match the sampled value, using `Vec4` for quaternion derivatives.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize, serde::Serialize),
    serde(deny_unknown_fields)
)]
pub struct PropertyTangents {
    pub incoming: KeyframeValue,
    pub outgoing: KeyframeValue,
}

impl PropertyKeyframe {
    #[must_use]
    pub const fn new(time: Duration, value: KeyframeValue, easing: Easing) -> Self {
        Self {
            time,
            value,
            easing,
            tangents: None,
        }
    }

    /// Supplies the derivatives for a cubic track. Every key in the track must have tangents.
    #[must_use]
    pub fn with_tangents(mut self, incoming: KeyframeValue, outgoing: KeyframeValue) -> Self {
        self.tangents = Some(Box::new(PropertyTangents { incoming, outgoing }));
        self
    }
}

/// A homogeneous, nonempty sequence of keyframes for one component field.
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyTrack {
    /// `None` targets the entity playing the clip.
    pub target_child: Option<EntityUuid>,
    pub component: ComponentTypeId,
    pub path: ComponentFieldPath,
    keyframes: Box<[PropertyKeyframe]>,
}

impl PropertyTrack {
    /// Validates the target and takes keyframes in strictly increasing time order.
    pub fn new(
        target_child: Option<EntityUuid>,
        component: ComponentTypeId,
        path: ComponentFieldPath,
        keyframes: Vec<PropertyKeyframe>,
    ) -> Result<Self, PropertyAnimationClipError> {
        let path = crate::material::canonical_alias(component.as_str(), &path).unwrap_or(path);
        Self::from_parts(target_child, component, path, keyframes)
    }

    // Cooked data checks ordering in the original wire representation first.
    // PropertyAnimationClip::new then canonicalizes aliases before duplicate checks.
    fn from_parts(
        target_child: Option<EntityUuid>,
        component: ComponentTypeId,
        path: ComponentFieldPath,
        keyframes: Vec<PropertyKeyframe>,
    ) -> Result<Self, PropertyAnimationClipError> {
        check_limit(
            "track keyframes",
            keyframes.len(),
            MAX_PROPERTY_ANIMATION_KEYFRAMES,
        )?;
        let first = keyframes
            .first()
            .ok_or(PropertyAnimationClipError::EmptyTrack)?;
        for (index, keyframe) in keyframes.iter().enumerate() {
            if index > 0 && keyframes[index - 1].time >= keyframe.time {
                return Err(PropertyAnimationClipError::KeyframeOrder(index));
            }
            if keyframe.time > MAX_TIME {
                return Err(PropertyAnimationClipError::KeyframeOutsideDuration(index));
            }
            if mem::discriminant(&first.value) != mem::discriminant(&keyframe.value) {
                return Err(PropertyAnimationClipError::MixedValues(index));
            }
            if !keyframe.value.is_finite() {
                return Err(PropertyAnimationClipError::NonFiniteValue(index));
            }
            if matches!(keyframe.value, KeyframeValue::Quat(value) if !value.is_normalized()) {
                return Err(PropertyAnimationClipError::NonUnitRotation(index));
            }
            if keyframe.tangents.is_some() != first.tangents.is_some()
                || keyframe.tangents.as_ref().is_some_and(|tangents| {
                    keyframe.easing != Easing::Linear
                        || !valid_tangent(&keyframe.value, &tangents.incoming)
                        || !valid_tangent(&keyframe.value, &tangents.outgoing)
                })
            {
                return Err(PropertyAnimationClipError::InvalidTangents(index));
            }
            check_limit(
                "keyframe string bytes",
                keyframe.value.string_len(),
                MAX_STRING_BYTES,
            )?;
        }
        let track = Self {
            target_child,
            component,
            path,
            keyframes: keyframes.into_boxed_slice(),
        };
        track.validate_target()?;
        Ok(track)
    }

    #[must_use]
    pub fn keyframes(&self) -> &[PropertyKeyframe] {
        &self.keyframes
    }

    /// Samples at clip-relative time and holds the endpoint values outside the track's range.
    /// Exact keys, step segments, and discrete values return a borrowed value.
    #[must_use]
    pub fn sample(&self, time: Duration) -> Cow<'_, KeyframeValue> {
        let upper = self
            .keyframes
            .partition_point(|keyframe| keyframe.time <= time);
        let start = &self.keyframes[upper.saturating_sub(1)];
        let Some(end) = self.keyframes.get(upper) else {
            return Cow::Borrowed(&start.value);
        };
        if time <= start.time
            || start.easing == Easing::Step
            || matches!(
                start.value,
                KeyframeValue::Bool(_) | KeyframeValue::I64(_) | KeyframeValue::String(_)
            )
        {
            return Cow::Borrowed(&start.value);
        }
        let seconds = (end.time - start.time).as_secs_f64();
        let progress = (time - start.time).as_secs_f64() / seconds;
        if let (Some(start_tangents), Some(end_tangents)) = (&start.tangents, &end.tangents)
            && let Some(value) = cubic_sample(
                &start.value,
                &end.value,
                &start_tangents.outgoing,
                Some(&end_tangents.incoming),
                progress,
                seconds,
            )
        {
            return Cow::Owned(value);
        }
        start
            .value
            .interpolate_between(&end.value, start.easing.factor(progress))
    }

    fn target(&self) -> (Option<EntityUuid>, &ComponentTypeId, &ComponentFieldPath) {
        (self.target_child, &self.component, &self.path)
    }

    fn validate_target(&self) -> Result<(), PropertyAnimationClipError> {
        check_limit(
            "component ID bytes",
            self.component.as_str().len(),
            ComponentTypeId::MAX_BYTES,
        )?;
        ComponentTypeId::try_new(self.component.as_str())?;
        let segments = self.path.segments();
        check_limit("field path segments", segments.len(), MAX_PATH_SEGMENTS)?;
        for segment in segments {
            if !segment.has_valid_variant_name() {
                return Err(PropertyAnimationClipError::InvalidPath);
            }
            if let ComponentFieldPathSegment::Field(name) = segment {
                check_limit("field name bytes", name.len(), MAX_PATH_BYTES)?;
            }
        }
        check_limit(
            "field path bytes",
            self.path.to_string().len(),
            MAX_PATH_BYTES,
        )
    }
}

/// An event label at a clip-relative time. Simultaneous markers are ordered by name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PropertyMarker {
    pub time: Duration,
    pub name: String,
}

/// How a player advances a clip's local clock.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize, serde::Serialize))]
#[repr(u8)]
pub enum PropertyPlaybackMode {
    #[default]
    Once = 0,
    Loop = 1,
    PingPong = 2,
}

/// Immutable property animation data. Clones share the validated tracks and marker timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyAnimationClip(Arc<ClipData>);

#[derive(Debug, PartialEq)]
struct ClipData {
    duration: Duration,
    mode: PropertyPlaybackMode,
    tracks: Box<[PropertyTrack]>,
    markers: Box<[PropertyMarker]>,
}

impl PropertyAnimationClip {
    /// Creates a clip with a positive duration up to `u64::MAX` nanoseconds.
    /// Tracks sort by child UUID, component ID and path. Markers sort by time and name.
    /// Track targets and `(time, name)` marker pairs must be unique.
    /// A clip can hold up to 1,024 tracks, 65,536 keyframes total, and 4,096 markers.
    pub fn new(
        duration: Duration,
        mode: PropertyPlaybackMode,
        mut tracks: Vec<PropertyTrack>,
        mut markers: Vec<PropertyMarker>,
    ) -> Result<Self, PropertyAnimationClipError> {
        if duration.is_zero() || duration > MAX_TIME {
            return Err(PropertyAnimationClipError::InvalidDuration);
        }
        check_limit("tracks", tracks.len(), MAX_PROPERTY_ANIMATION_TRACKS)?;
        let keyframe_count = tracks.iter().map(|track| track.keyframes.len()).sum();
        check_limit(
            "clip keyframes",
            keyframe_count,
            MAX_PROPERTY_ANIMATION_KEYFRAMES,
        )?;
        let string_bytes = tracks
            .iter()
            .flat_map(PropertyTrack::keyframes)
            .map(|keyframe| keyframe.value.string_len())
            .sum();
        check_limit(
            "clip keyframe string bytes",
            string_bytes,
            MAX_TOTAL_STRING_BYTES,
        )?;
        for track in &mut tracks {
            if let Some(path) =
                crate::material::canonical_alias(track.component.as_str(), &track.path)
            {
                track.path = path;
            }
            track.validate_target()?;
            if track
                .keyframes
                .last()
                .is_some_and(|keyframe| keyframe.time > duration)
            {
                return Err(PropertyAnimationClipError::KeyframeOutsideDuration(
                    track.keyframes.len() - 1,
                ));
            }
        }
        validate_markers(&mut markers, duration)?;
        tracks.sort_unstable_by(|left, right| left.target().cmp(&right.target()));
        if tracks
            .windows(2)
            .any(|pair| pair[0].target() == pair[1].target())
        {
            return Err(PropertyAnimationClipError::DuplicateTrack);
        }
        Ok(Self(Arc::new(ClipData {
            duration,
            mode,
            tracks: tracks.into_boxed_slice(),
            markers: markers.into_boxed_slice(),
        })))
    }

    #[must_use]
    pub fn duration(&self) -> Duration {
        self.0.duration
    }

    #[must_use]
    pub fn mode(&self) -> PropertyPlaybackMode {
        self.0.mode
    }

    /// Converts elapsed playback time to a time within the clip using its playback mode.
    #[must_use]
    pub fn sample_time(&self, elapsed: Duration) -> Duration {
        sample_time(elapsed, self.duration(), self.mode())
    }

    #[must_use]
    pub fn tracks(&self) -> &[PropertyTrack] {
        &self.0.tracks
    }

    #[must_use]
    pub fn markers(&self) -> &[PropertyMarker] {
        &self.0.markers
    }
}

pub(crate) fn validate_markers(
    markers: &mut [PropertyMarker],
    duration: Duration,
) -> Result<(), PropertyAnimationClipError> {
    check_limit("markers", markers.len(), MAX_MARKERS)?;
    for marker in markers.iter() {
        if marker.time > duration || marker.name.is_empty() {
            return Err(PropertyAnimationClipError::InvalidMarker);
        }
        check_limit("marker name bytes", marker.name.len(), MAX_MARKER_BYTES)?;
    }
    markers.sort_unstable();
    if markers.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(PropertyAnimationClipError::DuplicateMarker);
    }
    Ok(())
}

pub(super) fn sample_time(
    elapsed: Duration,
    duration: Duration,
    mode: PropertyPlaybackMode,
) -> Duration {
    let length = duration.as_nanos();
    if length == 0 || mode == PropertyPlaybackMode::Once {
        return elapsed.min(duration);
    }
    let cycle = if mode == PropertyPlaybackMode::PingPong {
        length * 2
    } else {
        length
    };
    let phase = elapsed.as_nanos() % cycle;
    let nanos = if phase > length { cycle - phase } else { phase };
    Duration::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    )
}

#[derive(Debug, Error)]
#[non_exhaustive]
#[derive(Clone)]
pub enum PropertyAnimationClipError {
    #[error("property animation duration must be positive and fit in u64 nanoseconds")]
    InvalidDuration,
    #[error("property animation {what} ({actual}) exceeds the limit of {maximum}")]
    Limit {
        what: &'static str,
        actual: usize,
        maximum: usize,
    },
    #[error("property animation track must have a keyframe")]
    EmptyTrack,
    #[error("property keyframe at index {0} is out of time order")]
    KeyframeOrder(usize),
    #[error("property keyframe at index {0} exceeds the animation duration")]
    KeyframeOutsideDuration(usize),
    #[error("property keyframe at index {0} changes the track value type")]
    MixedValues(usize),
    #[error("property keyframe at index {0} contains a nonfinite value")]
    NonFiniteValue(usize),
    #[error("property keyframe at index {0} requires a unit quaternion")]
    NonUnitRotation(usize),
    #[error("property keyframe at index {0} has missing or invalid cubic tangents")]
    InvalidTangents(usize),
    #[error("property animation field path must start with a field")]
    InvalidPath,
    #[error("property animation contains duplicate track targets")]
    DuplicateTrack,
    #[error("property animation marker must have a name and be within the clip duration")]
    InvalidMarker,
    #[error("property animation contains a duplicate marker at the same time")]
    DuplicateMarker,
    #[error(transparent)]
    ComponentId(#[from] ComponentTypeIdError),
    #[error(transparent)]
    FieldPath(#[from] ComponentFieldPathParseError),
    #[error(transparent)]
    TargetUuid(#[from] UuidIdError),
    #[cfg(feature = "authoring")]
    #[error("property animation source exceeds {MAX_PROPERTY_ANIMATION_SOURCE_BYTES} bytes")]
    SourceTooLarge,
    #[cfg(feature = "authoring")]
    #[error("retired planar track '{0}' requires Vec2 keys and tangents")]
    SpatialTrackValue(ComponentFieldPath),
    #[cfg(feature = "authoring")]
    #[error("invalid camera track: {0}")]
    CameraTrack(String),
    #[cfg(feature = "authoring")]
    #[error(transparent)]
    Ron(#[from] ron::error::SpannedError),
    #[cfg(feature = "authoring")]
    #[error("could not serialize property animation: {0}")]
    Serialize(#[from] ron::Error),
    #[cfg(feature = "cooked")]
    #[error("invalid NPAN property animation: {0}")]
    InvalidCooked(&'static str),
    #[cfg(feature = "cooked")]
    #[error("unsupported NPAN property animation version {0}")]
    UnsupportedVersion(u16),
}

#[cfg(feature = "authoring")]
pub(crate) fn planar_key_channel(value: &KeyframeValue, axis: usize) -> Option<KeyframeValue> {
    let KeyframeValue::Vec2(value) = value else {
        return None;
    };
    Some(KeyframeValue::F32(value[axis]))
}

fn check_limit(
    what: &'static str,
    actual: usize,
    maximum: usize,
) -> Result<(), PropertyAnimationClipError> {
    if actual > maximum {
        return Err(PropertyAnimationClipError::Limit {
            what,
            actual,
            maximum,
        });
    }
    Ok(())
}

#[cfg(feature = "authoring")]
pub(crate) fn camera_translation(id: &str, path: &str) -> bool {
    id == "nara.CameraShake2d" && path == "max_translation"
}
#[cfg(feature = "authoring")]
pub(crate) fn extend_camera_key(key: &mut KeyframeValue) -> Result<(), PropertyAnimationClipError> {
    let KeyframeValue::Vec2(v) = key else {
        return Err(PropertyAnimationClipError::CameraTrack(
            "expected planar shake translation".into(),
        ));
    };
    *key = KeyframeValue::Vec3(v.extend(0.));
    Ok(())
}
