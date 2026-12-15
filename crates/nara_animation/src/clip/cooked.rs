use std::{str, time::Duration};

use nara_core::{Color, EntityUuid, Quat, Vec2, Vec3, Vec4};
use nara_reflect::{ComponentFieldPath, ComponentTypeId};
use uuid::Uuid;

use super::{
    Easing, KeyframeValue, MAX_MARKER_BYTES, MAX_MARKERS, MAX_PATH_BYTES,
    MAX_PROPERTY_ANIMATION_KEYFRAMES, MAX_PROPERTY_ANIMATION_TRACKS, MAX_STRING_BYTES,
    PropertyAnimationClip, PropertyAnimationClipError, PropertyKeyframe, PropertyMarker,
    PropertyPlaybackMode, PropertyTangents, PropertyTrack, check_limit,
};

const MAGIC: [u8; 4] = *b"NPAN";
const VERSION: u16 = 1;
const MAX_COOKED_BYTES: usize = 16 * 1024 * 1024;
const KEYFRAME_HEADER_BYTES: usize = 9;
const MIN_TRACK_BYTES: usize = 11 + KEYFRAME_HEADER_BYTES + 1;
const MIN_MARKER_BYTES: usize = 11;

use PropertyAnimationClipError::InvalidCooked;

impl PropertyAnimationClip {
    /// Encodes deterministic NPAN v1. All numbers are little-endian and all times are `u64`
    /// nanoseconds. Text is a `u16` byte length followed by UTF-8.
    ///
    /// The header stores `NPAN`, a `u16` version, a mode tag (`Once`, `Loop`, `PingPong`), a
    /// reserved zero byte, the duration, and `u16` track and marker counts. Each track stores a
    /// target tag (0 for self or 1 followed by 16 UUID bytes), the component ID and canonical
    /// relative path as text, a value tag, an interpolation byte (0 for eased, 1 for cubic), and
    /// a `u32` keyframe count. Value tags are `F32`, `Vec2`, `Color`, `Bool`, `I64`, `String`,
    /// `Vec3`, `Vec4`, and `Quat`. Each keyframe stores time, an `Easing` tag, and its value.
    /// Cubic keyframes then store incoming and outgoing derivatives in the same layout.
    /// Vectors and quaternions store their channels in XYZW order. Colors store linear RGBA.
    /// Booleans use a single 0 or 1 byte. Markers store a time and a name as text. Enum tags are
    /// zero-based `u8` values in the listed order.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, PropertyAnimationClipError> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&[self.mode() as u8, 0]);
        write_time(&mut bytes, self.duration());
        bytes.extend_from_slice(&(self.tracks().len() as u16).to_le_bytes());
        bytes.extend_from_slice(&(self.markers().len() as u16).to_le_bytes());
        for track in self.tracks() {
            bytes.push(u8::from(track.target_child.is_some()));
            if let Some(child) = track.target_child {
                bytes.extend_from_slice(child.as_uuid().as_bytes());
            }
            write_text(&mut bytes, track.component.as_str());
            write_text(&mut bytes, &track.path.to_string());
            let keyframes = track.keyframes();
            bytes.push(ValueKind::of(&keyframes[0].value) as u8);
            bytes.push(u8::from(keyframes[0].tangents.is_some()));
            bytes.extend_from_slice(&(keyframes.len() as u32).to_le_bytes());
            for keyframe in keyframes {
                write_time(&mut bytes, keyframe.time);
                bytes.push(keyframe.easing as u8);
                write_value(&mut bytes, &keyframe.value);
                if let Some(tangents) = &keyframe.tangents {
                    write_value(&mut bytes, &tangents.incoming);
                    write_value(&mut bytes, &tangents.outgoing);
                }
            }
        }
        for marker in self.markers() {
            write_time(&mut bytes, marker.time);
            write_text(&mut bytes, &marker.name);
        }
        check_limit("cooked bytes", bytes.len(), MAX_COOKED_BYTES)?;
        Ok(bytes)
    }

    /// Reads exactly one validated NPAN v1 clip in canonical track and marker order.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, PropertyAnimationClipError> {
        check_limit("cooked bytes", bytes.len(), MAX_COOKED_BYTES)?;
        let mut reader = Reader(bytes);
        if reader.array::<4>()? != MAGIC {
            return Err(InvalidCooked("incorrect magic"));
        }
        let version = u16::from_le_bytes(reader.array()?);
        if version != VERSION {
            return Err(PropertyAnimationClipError::UnsupportedVersion(version));
        }
        let mode = read_tag(&mut reader, &MODES, "unknown playback mode")?;
        if reader.byte()? != 0 {
            return Err(InvalidCooked("nonzero reserved byte"));
        }
        let duration = reader.time()?;
        let track_count = u16::from_le_bytes(reader.array()?) as usize;
        let marker_count = u16::from_le_bytes(reader.array()?) as usize;
        check_limit("tracks", track_count, MAX_PROPERTY_ANIMATION_TRACKS)?;
        check_limit("markers", marker_count, MAX_MARKERS)?;
        reader.expect_bytes(track_count * MIN_TRACK_BYTES + marker_count * MIN_MARKER_BYTES)?;
        let mut tracks: Vec<PropertyTrack> = Vec::new();
        tracks
            .try_reserve_exact(track_count)
            .map_err(|_| InvalidCooked("could not allocate tracks"))?;
        let mut total_keyframes = 0;
        for _ in 0..track_count {
            let track = read_track(&mut reader, &mut total_keyframes)?;
            if tracks
                .last()
                .is_some_and(|previous| previous.target() >= track.target())
            {
                return Err(InvalidCooked("tracks are out of canonical order"));
            }
            tracks.push(track);
        }
        let mut markers: Vec<PropertyMarker> = Vec::new();
        markers
            .try_reserve_exact(marker_count)
            .map_err(|_| InvalidCooked("could not allocate markers"))?;
        for _ in 0..marker_count {
            let marker = PropertyMarker {
                time: reader.time()?,
                name: reader
                    .text("marker name bytes", MAX_MARKER_BYTES)?
                    .to_owned(),
            };
            if markers.last().is_some_and(|previous| previous >= &marker) {
                return Err(InvalidCooked("markers are out of canonical order"));
            }
            markers.push(marker);
        }
        if !reader.0.is_empty() {
            return Err(InvalidCooked("unexpected trailing bytes"));
        }
        Self::new(duration, mode, tracks, markers)
    }
}

const MODES: [PropertyPlaybackMode; 3] = [
    PropertyPlaybackMode::Once,
    PropertyPlaybackMode::Loop,
    PropertyPlaybackMode::PingPong,
];

const EASINGS: [Easing; 23] = [
    Easing::Step,
    Easing::Linear,
    Easing::QuadIn,
    Easing::QuadOut,
    Easing::QuadInOut,
    Easing::CubicIn,
    Easing::CubicOut,
    Easing::CubicInOut,
    Easing::SineIn,
    Easing::SineOut,
    Easing::SineInOut,
    Easing::ExpoIn,
    Easing::ExpoOut,
    Easing::ExpoInOut,
    Easing::BackIn,
    Easing::BackOut,
    Easing::BackInOut,
    Easing::ElasticIn,
    Easing::ElasticOut,
    Easing::ElasticInOut,
    Easing::BounceIn,
    Easing::BounceOut,
    Easing::BounceInOut,
];

#[derive(Clone, Copy)]
#[repr(u8)]
enum ValueKind {
    F32 = 0,
    Vec2 = 1,
    Color = 2,
    Bool = 3,
    I64 = 4,
    String = 5,
    Vec3 = 6,
    Vec4 = 7,
    Quat = 8,
}

impl ValueKind {
    const TAGS: [Self; 9] = [
        Self::F32,
        Self::Vec2,
        Self::Color,
        Self::Bool,
        Self::I64,
        Self::String,
        Self::Vec3,
        Self::Vec4,
        Self::Quat,
    ];

    fn of(value: &KeyframeValue) -> Self {
        match value {
            KeyframeValue::F32(_) => Self::F32,
            KeyframeValue::Vec2(_) => Self::Vec2,
            KeyframeValue::Color(_) => Self::Color,
            KeyframeValue::Bool(_) => Self::Bool,
            KeyframeValue::I64(_) => Self::I64,
            KeyframeValue::String(_) => Self::String,
            KeyframeValue::Vec3(_) => Self::Vec3,
            KeyframeValue::Vec4(_) => Self::Vec4,
            KeyframeValue::Quat(_) => Self::Quat,
        }
    }

    fn minimum_bytes(self) -> usize {
        match self {
            Self::F32 => 4,
            Self::Vec2 | Self::I64 => 8,
            Self::Vec3 => 12,
            Self::Color | Self::Vec4 | Self::Quat => 16,
            Self::Bool => 1,
            Self::String => 2,
        }
    }

    fn tangent_kind(self) -> Option<Self> {
        match self {
            Self::Quat => Some(Self::Vec4),
            Self::Bool | Self::I64 | Self::String => None,
            continuous => Some(continuous),
        }
    }

    fn read(self, reader: &mut Reader<'_>) -> Result<KeyframeValue, PropertyAnimationClipError> {
        Ok(match self {
            Self::F32 => KeyframeValue::F32(reader.float()?),
            Self::Vec2 => KeyframeValue::Vec2(Vec2::from_array(reader.floats()?)),
            Self::Vec3 => KeyframeValue::Vec3(Vec3::from_array(reader.floats()?)),
            Self::Vec4 => KeyframeValue::Vec4(Vec4::from_array(reader.floats()?)),
            Self::Quat => KeyframeValue::Quat(Quat::from_array(reader.floats()?)),
            Self::Color => {
                let [r, g, b, a] = reader.floats()?;
                KeyframeValue::Color(Color::rgba(r, g, b, a))
            }
            Self::Bool => KeyframeValue::Bool(match reader.byte()? {
                0 => false,
                1 => true,
                _ => return Err(InvalidCooked("invalid boolean")),
            }),
            Self::I64 => KeyframeValue::I64(i64::from_le_bytes(reader.array()?)),
            Self::String => KeyframeValue::String(
                reader
                    .text("keyframe string bytes", MAX_STRING_BYTES)?
                    .to_owned(),
            ),
        })
    }
}

fn read_track(
    reader: &mut Reader<'_>,
    total_keyframes: &mut usize,
) -> Result<PropertyTrack, PropertyAnimationClipError> {
    let target_child = match reader.byte()? {
        0 => None,
        1 => Some(EntityUuid::try_from_uuid(Uuid::from_bytes(
            reader.array()?,
        ))?),
        _ => return Err(InvalidCooked("unknown track target")),
    };
    let component =
        ComponentTypeId::try_new(reader.text("component ID bytes", ComponentTypeId::MAX_BYTES)?)?;
    let path_text = reader.text("field path bytes", MAX_PATH_BYTES)?;
    let path: ComponentFieldPath = path_text.parse()?;
    if path.to_string() != path_text {
        return Err(InvalidCooked("noncanonical field path"));
    }
    let kind = read_tag(reader, &ValueKind::TAGS, "unknown value type")?;
    let tangent_kind = match reader.byte()? {
        0 => None,
        1 => Some(
            kind.tangent_kind()
                .ok_or(InvalidCooked("discrete cubic track"))?,
        ),
        _ => return Err(InvalidCooked("unknown track interpolation")),
    };
    let count = u32::from_le_bytes(reader.array()?) as usize;
    check_limit("track keyframes", count, MAX_PROPERTY_ANIMATION_KEYFRAMES)?;
    *total_keyframes += count;
    check_limit(
        "clip keyframes",
        *total_keyframes,
        MAX_PROPERTY_ANIMATION_KEYFRAMES,
    )?;
    let tangent_bytes = tangent_kind.map_or(0, |kind| 2 * kind.minimum_bytes());
    reader.expect_bytes(count * (KEYFRAME_HEADER_BYTES + kind.minimum_bytes() + tangent_bytes))?;
    let mut keyframes = Vec::new();
    keyframes
        .try_reserve_exact(count)
        .map_err(|_| InvalidCooked("could not allocate keyframes"))?;
    for _ in 0..count {
        let time = reader.time()?;
        let easing = read_tag(reader, &EASINGS, "unknown easing")?;
        let value = kind.read(reader)?;
        let mut key = PropertyKeyframe::new(time, value, easing);
        if let Some(kind) = tangent_kind {
            key.tangents = Some(Box::new(PropertyTangents {
                incoming: kind.read(reader)?,
                outgoing: kind.read(reader)?,
            }));
        }
        keyframes.push(key);
    }
    PropertyTrack::new(target_child, component, path, keyframes)
}

fn write_time(bytes: &mut Vec<u8>, time: Duration) {
    bytes.extend_from_slice(&(time.as_nanos() as u64).to_le_bytes());
}

fn write_text(bytes: &mut Vec<u8>, text: &str) {
    bytes.extend_from_slice(&(text.len() as u16).to_le_bytes());
    bytes.extend_from_slice(text.as_bytes());
}

fn write_value(bytes: &mut Vec<u8>, value: &KeyframeValue) {
    match value {
        KeyframeValue::F32(value) => bytes.extend_from_slice(&value.to_le_bytes()),
        KeyframeValue::Vec2(value) => write_floats(bytes, value.to_array()),
        KeyframeValue::Vec3(value) => write_floats(bytes, value.to_array()),
        KeyframeValue::Vec4(value) => write_floats(bytes, value.to_array()),
        KeyframeValue::Quat(value) => write_floats(bytes, value.to_array()),
        KeyframeValue::Color(Color { r, g, b, a }) => write_floats(bytes, [*r, *g, *b, *a]),
        KeyframeValue::Bool(value) => bytes.push(u8::from(*value)),
        KeyframeValue::I64(value) => bytes.extend_from_slice(&value.to_le_bytes()),
        KeyframeValue::String(value) => write_text(bytes, value),
    }
}

fn write_floats<const N: usize>(bytes: &mut Vec<u8>, values: [f32; N]) {
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
}

fn read_tag<T: Copy>(
    reader: &mut Reader<'_>,
    table: &[T],
    invalid: &'static str,
) -> Result<T, PropertyAnimationClipError> {
    table
        .get(reader.byte()? as usize)
        .copied()
        .ok_or(InvalidCooked(invalid))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn array<const N: usize>(&mut self) -> Result<[u8; N], PropertyAnimationClipError> {
        let (head, tail) = self
            .0
            .split_first_chunk()
            .ok_or(InvalidCooked("truncated data"))?;
        self.0 = tail;
        Ok(*head)
    }

    fn byte(&mut self) -> Result<u8, PropertyAnimationClipError> {
        Ok(self.array::<1>()?[0])
    }

    fn time(&mut self) -> Result<Duration, PropertyAnimationClipError> {
        Ok(Duration::from_nanos(u64::from_le_bytes(self.array()?)))
    }

    fn float(&mut self) -> Result<f32, PropertyAnimationClipError> {
        Ok(f32::from_le_bytes(self.array()?))
    }

    fn floats<const N: usize>(&mut self) -> Result<[f32; N], PropertyAnimationClipError> {
        let mut result = [0.0; N];
        for item in &mut result {
            *item = self.float()?;
        }
        Ok(result)
    }

    fn text(
        &mut self,
        what: &'static str,
        max: usize,
    ) -> Result<&'a str, PropertyAnimationClipError> {
        let len = u16::from_le_bytes(self.array()?) as usize;
        check_limit(what, len, max)?;
        let (head, tail) = self
            .0
            .split_at_checked(len)
            .ok_or(InvalidCooked("truncated text"))?;
        self.0 = tail;
        str::from_utf8(head).map_err(|_| InvalidCooked("non-UTF-8 text"))
    }

    fn expect_bytes(&self, minimum: usize) -> Result<(), PropertyAnimationClipError> {
        if self.0.len() < minimum {
            return Err(InvalidCooked("truncated records"));
        }
        Ok(())
    }
}
