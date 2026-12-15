use nara_core::{
    AssetId, Color, EntityUuid, Quat, Vec2, Vec3, Vec4,
    wire::{BoundedByteWriter, ByteReader},
};
use uuid::Uuid;

use crate::{KeyframeValue, PropertyTangents};

use super::{
    ActivationInterval, AudioCueMarker, CameraCutMarker, MAX_TIMELINE_COOKED_BYTES,
    MAX_TIMELINE_KEYS, MAX_TIMELINE_KEYS_PER_TRACK, MAX_TIMELINE_TRACKS, SignalMarker,
    TimelineAsset, TimelineError, TimelineInterpolation, TimelineKeyframe, TimelineTarget,
    TimelineTrack,
    asset::{MAX_TEXT_BYTES, VERSION, check_limit, reserve_keys},
};

const MAGIC: &[u8; 4] = b"NTML";
type Result<T> = std::result::Result<T, TimelineError>;

impl TimelineAsset {
    /// Encodes `NTML v1` in little-endian order. Audio dependencies are derived from the markers.
    pub fn encode_cooked(&self) -> Result<Vec<u8>> {
        let mut writer = Writer(BoundedByteWriter::new(MAX_TIMELINE_COOKED_BYTES));
        writer.put(MAGIC)?;
        writer.put(&VERSION.to_le_bytes())?;
        writer.float(self.duration())?;
        writer.count(self.tracks().len())?;
        for track in self.tracks() {
            writer.track(track)?;
        }
        Ok(writer.0.into_bytes())
    }

    /// Decodes a complete `NTML v1` timeline within the track, key, and byte budgets.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self> {
        check_limit("cooked bytes", bytes.len(), MAX_TIMELINE_COOKED_BYTES)?;
        let mut reader = Reader(ByteReader::new(bytes));
        if reader.take(MAGIC.len())? != MAGIC {
            return Err(TimelineError::InvalidCooked("wrong magic"));
        }
        let version = u16::from_le_bytes(reader.array()?);
        if version != VERSION {
            return Err(TimelineError::UnsupportedVersion(version));
        }
        let duration = reader.float()?;
        if !duration.is_finite() || duration < 0.0 {
            return Err(TimelineError::InvalidDuration);
        }
        let count = reader.count("tracks", MAX_TIMELINE_TRACKS, 5)?;
        let mut remaining = MAX_TIMELINE_KEYS;
        let mut tracks = Vec::new();
        tracks
            .try_reserve_exact(count)
            .map_err(|_| TimelineError::InvalidCooked("could not allocate tracks"))?;
        for _ in 0..count {
            tracks.push(reader.track(&mut remaining)?);
        }
        if !reader.0.is_empty() {
            return Err(TimelineError::InvalidCooked("trailing bytes"));
        }
        Self::new(duration, tracks)
    }
}

struct Reader<'a>(ByteReader<'a>);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        self.0
            .take(len)
            .map_err(|_| TimelineError::InvalidCooked("truncated payload"))
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.0
            .array()
            .map_err(|_| TimelineError::InvalidCooked("truncated payload"))
    }

    fn byte(&mut self) -> Result<u8> {
        self.0
            .u8()
            .map_err(|_| TimelineError::InvalidCooked("truncated payload"))
    }

    fn flag(&mut self) -> Result<bool> {
        self.0.bool().map_err(|error| match error {
            nara_core::wire::WireError::Truncated => {
                TimelineError::InvalidCooked("truncated payload")
            }
            _ => TimelineError::InvalidCooked("invalid flag"),
        })
    }

    fn float(&mut self) -> Result<f32> {
        self.0
            .f32()
            .map_err(|_| TimelineError::InvalidCooked("truncated payload"))
    }

    fn floats<const N: usize>(&mut self) -> Result<[f32; N]> {
        self.0
            .floats()
            .map_err(|_| TimelineError::InvalidCooked("truncated payload"))
    }

    fn count(&mut self, what: &'static str, limit: usize, min_bytes: usize) -> Result<usize> {
        let count = self
            .0
            .u32()
            .map_err(|_| TimelineError::InvalidCooked("truncated payload"))?
            as usize;
        check_limit(what, count, limit)?;
        if count > self.0.remaining() / min_bytes {
            return Err(TimelineError::InvalidCooked("truncated payload"));
        }
        Ok(count)
    }

    fn text(&mut self) -> Result<String> {
        let len = self.count("text bytes", MAX_TEXT_BYTES, 1)?;
        let text = std::str::from_utf8(self.take(len)?)
            .map_err(|_| TimelineError::InvalidCooked("invalid UTF-8"))?;
        Ok(text.to_owned())
    }

    fn uuid(&mut self) -> Result<Uuid> {
        Ok(Uuid::from_bytes(self.array()?))
    }

    fn target(&mut self) -> Result<TimelineTarget> {
        Ok(match self.byte()? {
            0 => TimelineTarget::SelfEntity,
            1 => TimelineTarget::EntityUuid(
                EntityUuid::try_from_uuid(self.uuid()?)
                    .map_err(|_| TimelineError::InvalidCooked("nil entity UUID"))?,
            ),
            2 => TimelineTarget::Named(self.text()?),
            _ => return Err(TimelineError::InvalidCooked("unknown target")),
        })
    }

    fn value(&mut self) -> Result<KeyframeValue> {
        use KeyframeValue as Value;
        Ok(match self.byte()? {
            0 => Value::F32(self.float()?),
            1 => Value::Vec2(Vec2::from_array(self.floats()?)),
            2 => {
                let [r, g, b, a] = self.floats()?;
                Value::Color(Color::rgba(r, g, b, a))
            }
            3 => Value::Bool(self.flag()?),
            4 => Value::I64(i64::from_le_bytes(self.array()?)),
            5 => Value::String(self.text()?),
            6 => Value::Vec3(Vec3::from_array(self.floats()?)),
            7 => Value::Vec4(Vec4::from_array(self.floats()?)),
            8 => Value::Quat(Quat::from_array(self.floats()?)),
            _ => return Err(TimelineError::InvalidCooked("unknown keyframe value")),
        })
    }

    fn interpolation(&mut self) -> Result<TimelineInterpolation> {
        Ok(match self.byte()? {
            0 => TimelineInterpolation::Step,
            1 => TimelineInterpolation::Linear,
            2 => {
                let [x1, y1, x2, y2] = self.floats()?;
                TimelineInterpolation::CubicBezier { x1, y1, x2, y2 }
            }
            3 => TimelineInterpolation::Hermite(Box::new(PropertyTangents {
                incoming: self.value()?,
                outgoing: self.value()?,
            })),
            _ => return Err(TimelineError::InvalidCooked("unknown interpolation")),
        })
    }

    fn keys<T>(
        &mut self,
        remaining: &mut usize,
        min_bytes: usize,
        read: impl Fn(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let count = self.count("keys in one track", MAX_TIMELINE_KEYS_PER_TRACK, min_bytes)?;
        reserve_keys(remaining, count)?;
        let mut keys = Vec::new();
        keys.try_reserve_exact(count)
            .map_err(|_| TimelineError::InvalidCooked("could not allocate keys"))?;
        for _ in 0..count {
            keys.push(read(self)?);
        }
        Ok(keys)
    }

    fn track(&mut self, remaining: &mut usize) -> Result<TimelineTrack> {
        Ok(match self.byte()? {
            0 => TimelineTrack::Property {
                target: self.target()?,
                component_type: self.text()?,
                field_path: self.text()?,
                keyframes: self.keys(remaining, 7, |reader| {
                    Ok(TimelineKeyframe {
                        time_secs: reader.float()?,
                        value: reader.value()?,
                        interpolation: reader.interpolation()?,
                    })
                })?,
            },
            1 => TimelineTrack::Signal {
                name: self.text()?,
                markers: self.keys(remaining, 9, |reader| {
                    Ok(SignalMarker {
                        time_secs: reader.float()?,
                        name: reader.text()?,
                        payload: reader.flag()?.then(|| reader.text()).transpose()?,
                    })
                })?,
            },
            2 => TimelineTrack::AudioCue {
                markers: self.keys(remaining, 33, |reader| {
                    Ok(AudioCueMarker {
                        time_secs: reader.float()?,
                        clip: AssetId::try_from_uuid(reader.uuid()?)
                            .map_err(|_| TimelineError::InvalidCooked("nil clip UUID"))?,
                        bus: reader.text()?,
                        volume: reader.float()?,
                        pitch: reader.float()?,
                        target: reader.target()?,
                    })
                })?,
            },
            3 => TimelineTrack::Activation {
                target: self.target()?,
                restore_on_stop: self.flag()?,
                intervals: self.keys(remaining, 8, |reader| {
                    Ok(ActivationInterval {
                        start_secs: reader.float()?,
                        end_secs: reader.float()?,
                    })
                })?,
            },
            4 => TimelineTrack::CameraCut {
                markers: self.keys(remaining, 9, |reader| {
                    Ok(CameraCutMarker {
                        time_secs: reader.float()?,
                        camera: reader.target()?,
                        blend_secs: reader.float()?,
                    })
                })?,
            },
            _ => return Err(TimelineError::InvalidCooked("unknown track")),
        })
    }
}

struct Writer(BoundedByteWriter);

impl Writer {
    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        self.0
            .put_bytes(bytes)
            .map_err(|_| TimelineError::Limit("cooked bytes", MAX_TIMELINE_COOKED_BYTES))
    }

    fn count(&mut self, len: usize) -> Result<()> {
        self.0
            .put_len_u32(len)
            .map_err(|_| TimelineError::Limit("record length", MAX_TIMELINE_COOKED_BYTES))
    }

    fn float(&mut self, value: f32) -> Result<()> {
        self.put(&value.to_le_bytes())
    }

    fn floats(&mut self, values: impl IntoIterator<Item = f32>) -> Result<()> {
        for value in values {
            self.float(value)?;
        }
        Ok(())
    }

    fn text(&mut self, value: &str) -> Result<()> {
        self.count(value.len())?;
        self.put(value.as_bytes())
    }

    fn target(&mut self, target: &TimelineTarget) -> Result<()> {
        match target {
            TimelineTarget::SelfEntity => self.put(&[0]),
            TimelineTarget::EntityUuid(id) => {
                self.put(&[1])?;
                self.put(id.as_uuid().as_bytes())
            }
            TimelineTarget::Named(name) => {
                self.put(&[2])?;
                self.text(name)
            }
        }
    }

    fn value(&mut self, value: &KeyframeValue) -> Result<()> {
        use KeyframeValue as Value;
        match value {
            Value::F32(value) => {
                self.put(&[0])?;
                self.float(*value)
            }
            Value::Vec2(value) => {
                self.put(&[1])?;
                self.floats(value.to_array())
            }
            Value::Color(value) => {
                self.put(&[2])?;
                self.floats([value.r, value.g, value.b, value.a])
            }
            Value::Bool(value) => self.put(&[3, u8::from(*value)]),
            Value::I64(value) => {
                self.put(&[4])?;
                self.put(&value.to_le_bytes())
            }
            Value::String(value) => {
                self.put(&[5])?;
                self.text(value)
            }
            Value::Vec3(value) => {
                self.put(&[6])?;
                self.floats(value.to_array())
            }
            Value::Vec4(value) => {
                self.put(&[7])?;
                self.floats(value.to_array())
            }
            Value::Quat(value) => {
                self.put(&[8])?;
                self.floats(value.to_array())
            }
        }
    }

    fn interpolation(&mut self, value: &TimelineInterpolation) -> Result<()> {
        match value {
            TimelineInterpolation::Step => self.put(&[0]),
            TimelineInterpolation::Linear => self.put(&[1]),
            TimelineInterpolation::CubicBezier { x1, y1, x2, y2 } => {
                self.put(&[2])?;
                self.floats([*x1, *y1, *x2, *y2])
            }
            TimelineInterpolation::Hermite(tangents) => {
                self.put(&[3])?;
                self.value(&tangents.incoming)?;
                self.value(&tangents.outgoing)
            }
        }
    }

    fn track(&mut self, track: &TimelineTrack) -> Result<()> {
        match track {
            TimelineTrack::Property {
                target,
                component_type,
                field_path,
                keyframes,
            } => {
                self.put(&[0])?;
                self.target(target)?;
                self.text(component_type)?;
                self.text(field_path)?;
                self.count(keyframes.len())?;
                for key in keyframes {
                    self.float(key.time_secs)?;
                    self.value(&key.value)?;
                    self.interpolation(&key.interpolation)?;
                }
            }
            TimelineTrack::Signal { name, markers } => {
                self.put(&[1])?;
                self.text(name)?;
                self.count(markers.len())?;
                for marker in markers {
                    self.float(marker.time_secs)?;
                    self.text(&marker.name)?;
                    self.put(&[u8::from(marker.payload.is_some())])?;
                    if let Some(payload) = &marker.payload {
                        self.text(payload)?;
                    }
                }
            }
            TimelineTrack::AudioCue { markers } => {
                self.put(&[2])?;
                self.count(markers.len())?;
                for marker in markers {
                    self.float(marker.time_secs)?;
                    self.put(marker.clip.as_uuid().as_bytes())?;
                    self.text(&marker.bus)?;
                    self.float(marker.volume)?;
                    self.float(marker.pitch)?;
                    self.target(&marker.target)?;
                }
            }
            TimelineTrack::Activation {
                target,
                intervals,
                restore_on_stop,
            } => {
                self.put(&[3])?;
                self.target(target)?;
                self.put(&[u8::from(*restore_on_stop)])?;
                self.count(intervals.len())?;
                for interval in intervals {
                    self.float(interval.start_secs)?;
                    self.float(interval.end_secs)?;
                }
            }
            TimelineTrack::CameraCut { markers } => {
                self.put(&[4])?;
                self.count(markers.len())?;
                for marker in markers {
                    self.float(marker.time_secs)?;
                    self.target(&marker.camera)?;
                    self.float(marker.blend_secs)?;
                }
            }
        }
        Ok(())
    }
}
