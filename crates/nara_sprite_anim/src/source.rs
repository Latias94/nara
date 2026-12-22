use std::{fmt, marker::PhantomData, time::Duration};

use nara_core::Vec2;
use serde::{Deserialize, Deserializer, Serialize, de};

use super::{
    Clip, Frame, MAX_CLIPS, MAX_FRAMES_PER_CLIP, MAX_SPRITE_ANIMATION_SOURCE_BYTES, PlaybackMode,
    SpriteAnimationAssetError, SpriteAnimationSet,
};
use crate::TextureRegion;

#[derive(Deserialize)]
#[serde(rename = "SpriteAnimationSet", deny_unknown_fields)]
struct AnimationSource {
    clips: BoundedList<ClipSource, MAX_CLIPS>,
}

#[derive(Serialize)]
#[serde(rename = "SpriteAnimationSet")]
struct SerializableAnimationSource<'a> {
    clips: Vec<SerializableClipSource<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClipSource {
    name: String,
    mode: PlaybackMode,
    frames: BoundedList<FrameSource, MAX_FRAMES_PER_CLIP>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameSource {
    min: [f32; 2],
    size: [f32; 2],
    duration_nanos: u64,
    #[serde(default)]
    event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layout: Option<super::FrameLayout>,
}

#[derive(Serialize)]
struct SerializableClipSource<'a> {
    name: &'a str,
    mode: SerializablePlaybackMode,
    frames: Vec<SerializableFrameSource<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum SerializablePlaybackMode {
    Loop,
    Once,
    PingPong,
}

#[derive(Serialize)]
struct SerializableFrameSource<'a> {
    min: [f32; 2],
    size: [f32; 2],
    duration_nanos: u64,
    event: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layout: Option<&'a super::FrameLayout>,
}

impl SpriteAnimationSet {
    /// Serializes a bounded `.flipbook.ron` document with stable clip and frame ordering.
    #[must_use = "serializing an animation source can fail"]
    pub fn to_ron(&self) -> Result<String, SpriteAnimationAssetError> {
        let source = SerializableAnimationSource {
            clips: self
                .clips()
                .map(|(name, clip)| SerializableClipSource {
                    name,
                    mode: match clip.mode() {
                        PlaybackMode::Loop => SerializablePlaybackMode::Loop,
                        PlaybackMode::Once => SerializablePlaybackMode::Once,
                        PlaybackMode::PingPong => SerializablePlaybackMode::PingPong,
                    },
                    frames: clip
                        .frames()
                        .iter()
                        .map(|frame| {
                            let region = frame.region();
                            SerializableFrameSource {
                                min: [region.min.x, region.min.y],
                                size: [region.size.x, region.size.y],
                                duration_nanos: frame.duration().as_nanos() as u64,
                                event: frame.event(),
                                layout: frame.layout().map(AsRef::as_ref),
                            }
                        })
                        .collect(),
                })
                .collect(),
        };
        let mut output = ron::ser::to_string_pretty(&source, ron::ser::PrettyConfig::default())?;
        output.push('\n');
        if output.len() > MAX_SPRITE_ANIMATION_SOURCE_BYTES {
            return Err(SpriteAnimationAssetError::SourceTooLarge);
        }
        Ok(output)
    }

    /// Parses a bounded `.flipbook.ron` document and admits its clips and frames.
    pub fn from_ron(source: &str) -> Result<Self, SpriteAnimationAssetError> {
        Self::from_ron_bytes(source.as_bytes())
    }

    /// Parses UTF-8 source bytes, checking the byte limit before decoding or parsing the document.
    pub fn from_ron_bytes(bytes: &[u8]) -> Result<Self, SpriteAnimationAssetError> {
        if bytes.len() > MAX_SPRITE_ANIMATION_SOURCE_BYTES {
            return Err(SpriteAnimationAssetError::SourceTooLarge);
        }
        let source = std::str::from_utf8(bytes).map_err(SpriteAnimationAssetError::SourceUtf8)?;
        let source: AnimationSource = ron::from_str(source)?;
        let mut clips = Vec::with_capacity(source.clips.0.len());
        for ClipSource { name, mode, frames } in source.clips.0 {
            let mut admitted = Vec::with_capacity(frames.0.len());
            for frame in frames.0 {
                let region =
                    TextureRegion::new(Vec2::from_array(frame.min), Vec2::from_array(frame.size));
                let mut value = Frame::new(region, Duration::from_nanos(frame.duration_nanos))?;
                if let Some(event) = frame.event {
                    value = value.with_event(event)?;
                }
                if let Some(layout) = frame.layout {
                    value = value.with_layout(layout)?;
                }
                admitted.push(value);
            }
            clips.push((name, Clip::new(mode, admitted)?));
        }
        Ok(Self::new(clips)?)
    }
}

pub(super) fn read_sockets<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<std::collections::BTreeMap<String, [f32; 2]>, D::Error> {
    struct Sockets;
    impl<'de> de::Visitor<'de> for Sockets {
        type Value = std::collections::BTreeMap<String, [f32; 2]>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("at most 128 named sockets")
        }
        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut result = Self::Value::new();
            while let Some((name, point)) = map.next_entry::<String, [f32; 2]>()? {
                if result.len() == 128
                    || name.is_empty()
                    || name.len() > 256
                    || result.insert(name, point).is_some()
                {
                    return Err(de::Error::custom("invalid or duplicate socket"));
                }
            }
            Ok(result)
        }
    }
    d.deserialize_map(Sockets)
}

trait SourceBudget {
    fn cost(&self) -> (usize, usize);
}
impl SourceBudget for FrameSource {
    fn cost(&self) -> (usize, usize) {
        (1, self.layout.as_ref().map_or(0, |l| l.sockets.len()))
    }
}
impl SourceBudget for ClipSource {
    fn cost(&self) -> (usize, usize) {
        (
            self.frames.0.len(),
            self.frames.0.iter().map(|f| f.cost().1).sum(),
        )
    }
}

struct BoundedList<T, const LIMIT: usize>(Vec<T>);

impl<'de, T: Deserialize<'de> + SourceBudget, const LIMIT: usize> Deserialize<'de>
    for BoundedList<T, LIMIT>
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ListVisitor<T, const LIMIT: usize>(PhantomData<T>);

        impl<'de, T: Deserialize<'de> + SourceBudget, const LIMIT: usize> de::Visitor<'de>
            for ListVisitor<T, LIMIT>
        {
            type Value = BoundedList<T, LIMIT>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "a list of at most {LIMIT} entries")
            }

            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                let (mut frames, mut sockets) = (0, 0);
                while let Some(value) = sequence.next_element::<T>()? {
                    let (f, s) = value.cost();
                    frames += f;
                    sockets += s;
                    if frames > super::MAX_TOTAL_FRAMES || sockets > super::MAX_TOTAL_SOCKETS {
                        return Err(de::Error::custom("animation budget exceeded"));
                    }
                    if values.len() == LIMIT {
                        return Err(de::Error::invalid_length(LIMIT + 1, &self));
                    }
                    values.push(value);
                }
                Ok(BoundedList(values))
            }
        }

        deserializer.deserialize_seq(ListVisitor(PhantomData))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClipError;
    use crate::TextureRegion;
    use nara_core::Vec2;
    use std::time::Duration;

    fn frame(duration_ms: u64, event: Option<&str>) -> Frame {
        let frame = Frame::new(
            TextureRegion::new(Vec2::ZERO, Vec2::ONE),
            Duration::from_millis(duration_ms),
        )
        .unwrap();
        match event {
            Some(event) => frame.with_event(event).unwrap(),
            None => frame,
        }
    }

    #[test]
    fn source_serialization_round_trips_all_playback_modes_and_markers() {
        let set = SpriteAnimationSet::new([
            (
                "loop".to_owned(),
                Clip::new(
                    PlaybackMode::Loop,
                    [frame(100, None), frame(250, Some("step"))],
                )
                .unwrap(),
            ),
            (
                "once".to_owned(),
                Clip::new(PlaybackMode::Once, [frame(75, Some("start"))]).unwrap(),
            ),
            (
                "ping".to_owned(),
                Clip::new(
                    PlaybackMode::PingPong,
                    [frame(50, None), frame(125, Some("turn"))],
                )
                .unwrap(),
            ),
        ])
        .unwrap();

        let source = set.to_ron().unwrap();
        assert_eq!(SpriteAnimationSet::from_ron(&source).unwrap(), set);
    }

    #[test]
    fn source_parser_checks_size_before_utf8_and_document_validation() {
        let mut bytes = b"(clips: [])".to_vec();
        bytes.resize(MAX_SPRITE_ANIMATION_SOURCE_BYTES, b' ');
        let animation = SpriteAnimationSet::from_ron_bytes(&bytes).unwrap();
        assert_eq!(animation.clips().len(), 0);
        assert_eq!(
            SpriteAnimationSet::from_ron(std::str::from_utf8(&bytes).unwrap()).unwrap(),
            animation
        );

        bytes.push(b' ');
        assert!(matches!(
            SpriteAnimationSet::from_ron(std::str::from_utf8(&bytes).unwrap()),
            Err(SpriteAnimationAssetError::SourceTooLarge)
        ));
        bytes[0] = 0xff;
        assert!(matches!(
            SpriteAnimationSet::from_ron_bytes(&bytes),
            Err(SpriteAnimationAssetError::SourceTooLarge)
        ));
        bytes.pop();
        assert!(matches!(
            SpriteAnimationSet::from_ron_bytes(&bytes),
            Err(SpriteAnimationAssetError::SourceUtf8(_))
        ));
        assert!(matches!(
            SpriteAnimationSet::from_ron_bytes(b"("),
            Err(SpriteAnimationAssetError::Ron(_))
        ));
        assert!(matches!(
            SpriteAnimationSet::from_ron_bytes(
                br#"(clips: [(name: "walk", mode: loop, frames: [])])"#,
            ),
            Err(SpriteAnimationAssetError::Clip(ClipError::EmptyClip))
        ));
    }
}
