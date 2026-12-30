use std::{str, time::Duration};

use nara_core::{
    Color, EntityUuid, Quat, Vec2, Vec3, Vec4,
    wire::{BoundedByteWriter, ByteReader, WireError},
};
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
        let mut writer = BoundedByteWriter::new(MAX_COOKED_BYTES);
        writer.put_bytes(&MAGIC).map_err(map_wire_limit)?;
        writer.put_u16(VERSION).map_err(map_wire_limit)?;
        writer
            .put_bytes(&[self.mode() as u8, 0])
            .map_err(map_wire_limit)?;
        write_time(&mut writer, self.duration())?;
        writer
            .put_len_u16(self.tracks().len())
            .map_err(map_wire_limit)?;
        writer
            .put_len_u16(self.markers().len())
            .map_err(map_wire_limit)?;
        for track in self.tracks() {
            writer
                .put_bool(track.target_child.is_some())
                .map_err(map_wire_limit)?;
            if let Some(child) = track.target_child {
                writer
                    .put_bytes(child.as_uuid().as_bytes())
                    .map_err(map_wire_limit)?;
            }
            write_text(&mut writer, track.component.as_str())?;
            write_text(&mut writer, &track.path.to_string())?;
            let keyframes = track.keyframes();
            writer
                .put_u8(ValueKind::of(&keyframes[0].value) as u8)
                .map_err(map_wire_limit)?;
            writer
                .put_bool(keyframes[0].tangents.is_some())
                .map_err(map_wire_limit)?;
            writer
                .put_len_u32(keyframes.len())
                .map_err(map_wire_limit)?;
            for keyframe in keyframes {
                write_time(&mut writer, keyframe.time)?;
                writer
                    .put_u8(keyframe.easing as u8)
                    .map_err(map_wire_limit)?;
                write_value(&mut writer, &keyframe.value)?;
                if let Some(tangents) = &keyframe.tangents {
                    write_value(&mut writer, &tangents.incoming)?;
                    write_value(&mut writer, &tangents.outgoing)?;
                }
            }
        }
        for marker in self.markers() {
            write_time(&mut writer, marker.time)?;
            write_text(&mut writer, &marker.name)?;
        }
        Ok(writer.into_bytes())
    }

    /// Reads exactly one validated NPAN v1 clip in canonical track and marker order.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, PropertyAnimationClipError> {
        check_limit("cooked bytes", bytes.len(), MAX_COOKED_BYTES)?;
        let mut reader = Reader(ByteReader::new(bytes));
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
pub(crate) enum ValueKind {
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
    pub(crate) const TAGS: [Self; 9] = [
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

    pub(crate) fn of(value: &KeyframeValue) -> Self {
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

    // NPAN and NTML share the numeric wire format. Text lengths are u16 and u32 respectively.
    pub(crate) fn read_payload(
        self,
        r: &mut ByteReader<'_>,
        text: impl FnOnce(&mut ByteReader<'_>) -> Result<String, WireError>,
    ) -> Result<KeyframeValue, WireError> {
        use KeyframeValue as V;
        Ok(match self {
            Self::F32 => V::F32(r.f32()?),
            Self::Vec2 => V::Vec2(Vec2::from_array(r.floats()?)),
            Self::Vec3 => V::Vec3(Vec3::from_array(r.floats()?)),
            Self::Vec4 => V::Vec4(Vec4::from_array(r.floats()?)),
            Self::Quat => V::Quat(Quat::from_array(r.floats()?)),
            Self::Color => {
                let [r, g, b, a] = r.floats()?;
                V::Color(Color::rgba(r, g, b, a))
            }
            Self::Bool => V::Bool(r.bool()?),
            Self::I64 => V::I64(r.i64()?),
            Self::String => V::String(text(r)?),
        })
    }
    fn read(self, reader: &mut Reader<'_>) -> Result<KeyframeValue, PropertyAnimationClipError> {
        self.read_payload(&mut reader.0, |r| {
            r.str_u16(MAX_STRING_BYTES).map(str::to_owned)
        })
        .map_err(|e| match e {
            WireError::LimitExceeded { limit, actual } => PropertyAnimationClipError::Limit {
                what: "keyframe string bytes",
                actual,
                maximum: limit,
            },
            WireError::InvalidUtf8(_) => InvalidCooked("non-UTF-8 text"),
            WireError::Truncated => InvalidCooked("truncated data"),
            _ => InvalidCooked("invalid boolean"),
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
    PropertyTrack::from_parts(target_child, component, path, keyframes)
}

fn map_wire_limit(error: WireError) -> PropertyAnimationClipError {
    match error {
        WireError::LimitExceeded { limit, actual } => PropertyAnimationClipError::Limit {
            what: "cooked bytes",
            actual,
            maximum: limit,
        },
        WireError::IntegerOverflow => InvalidCooked("length exceeds wire width"),
        WireError::AllocationFailed => InvalidCooked("could not allocate cooked clip"),
        _ => InvalidCooked("invalid wire payload"),
    }
}

fn write_time(
    writer: &mut BoundedByteWriter,
    time: Duration,
) -> Result<(), PropertyAnimationClipError> {
    let nanos =
        u64::try_from(time.as_nanos()).map_err(|_| InvalidCooked("duration overflows u64"))?;
    writer.put_u64(nanos).map_err(map_wire_limit)
}

fn write_text(
    writer: &mut BoundedByteWriter,
    text: &str,
) -> Result<(), PropertyAnimationClipError> {
    writer
        .put_str_u16(text, usize::from(u16::MAX))
        .map_err(map_wire_limit)
}

fn write_value(
    writer: &mut BoundedByteWriter,
    value: &KeyframeValue,
) -> Result<(), PropertyAnimationClipError> {
    value
        .write_payload(writer, |w, t| w.put_str_u16(t, u16::MAX as usize))
        .map_err(map_wire_limit)
}
impl KeyframeValue {
    pub(crate) fn write_payload(
        &self,
        writer: &mut BoundedByteWriter,
        text: impl FnOnce(&mut BoundedByteWriter, &str) -> Result<(), WireError>,
    ) -> Result<(), WireError> {
        match self {
            Self::F32(value) => writer.put_f32(*value),
            Self::Vec2(value) => writer.put_floats(value.to_array()),
            Self::Vec3(value) => writer.put_floats(value.to_array()),
            Self::Vec4(value) => writer.put_floats(value.to_array()),
            Self::Quat(value) => writer.put_floats(value.to_array()),
            Self::Color(Color { r, g, b, a }) => writer.put_floats([*r, *g, *b, *a]),
            Self::Bool(value) => writer.put_bool(*value),
            Self::I64(value) => writer.put_i64(*value),
            Self::String(value) => text(writer, value),
        }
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

struct Reader<'a>(ByteReader<'a>);

impl<'a> Reader<'a> {
    fn array<const N: usize>(&mut self) -> Result<[u8; N], PropertyAnimationClipError> {
        self.0.array().map_err(|_| InvalidCooked("truncated data"))
    }

    fn byte(&mut self) -> Result<u8, PropertyAnimationClipError> {
        self.0.u8().map_err(|_| InvalidCooked("truncated data"))
    }

    fn time(&mut self) -> Result<Duration, PropertyAnimationClipError> {
        Ok(Duration::from_nanos(
            self.0.u64().map_err(|_| InvalidCooked("truncated data"))?,
        ))
    }

    fn text(
        &mut self,
        what: &'static str,
        max: usize,
    ) -> Result<&'a str, PropertyAnimationClipError> {
        let len = usize::from(self.0.u16().map_err(|_| InvalidCooked("truncated data"))?);
        check_limit(what, len, max)?;
        let raw = self
            .0
            .take(len)
            .map_err(|_| InvalidCooked("truncated text"))?;
        str::from_utf8(raw).map_err(|_| InvalidCooked("non-UTF-8 text"))
    }

    fn expect_bytes(&self, minimum: usize) -> Result<(), PropertyAnimationClipError> {
        self.0
            .expect_remaining(minimum)
            .map_err(|_| InvalidCooked("truncated records"))
    }
}
