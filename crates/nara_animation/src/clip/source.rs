use std::{collections::BTreeSet, fmt, marker::PhantomData, time::Duration};

use nara_core::Color;
use nara_reflect::ComponentTypeId;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, IgnoredAny, SeqAccess, Visitor},
};

use super::{
    Easing, KeyframeValue, MAX_MARKERS, MAX_PATH_BYTES, MAX_PROPERTY_ANIMATION_KEYFRAMES,
    MAX_PROPERTY_ANIMATION_SOURCE_BYTES, MAX_PROPERTY_ANIMATION_TRACKS, PropertyAnimationClip,
    PropertyAnimationClipError, PropertyKeyframe, PropertyMarker, PropertyPlaybackMode,
    PropertyTangents, PropertyTrack, check_limit, planar_key_channel,
};

#[derive(Deserialize, Serialize)]
#[serde(rename = "PropertyAnimationClip", deny_unknown_fields)]
struct ClipSource {
    duration_ns: u64,
    #[serde(default)]
    mode: PropertyPlaybackMode,
    #[serde(deserialize_with = "bounded_list::<_, _, MAX_PROPERTY_ANIMATION_TRACKS>")]
    tracks: Vec<TrackSource>,
    #[serde(default, deserialize_with = "bounded_list::<_, _, MAX_MARKERS>")]
    markers: Vec<MarkerSource>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TrackSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_child: Option<String>,
    component: ComponentTypeId,
    path: String,
    #[serde(deserialize_with = "bounded_list::<_, _, MAX_PROPERTY_ANIMATION_KEYFRAMES>")]
    keyframes: Vec<KeyframeSource>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct KeyframeSource {
    time_ns: u64,
    value: KeyframeValue,
    #[serde(default, serialize_with = "EasingSource::serialize")]
    easing: Easing,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tangents: Option<Box<PropertyTangents>>,
}

#[derive(Serialize)]
#[serde(remote = "Easing")]
enum EasingSource {
    Step,
    Linear,
    QuadIn,
    QuadOut,
    QuadInOut,
    CubicIn,
    CubicOut,
    CubicInOut,
    SineIn,
    SineOut,
    SineInOut,
    ExpoIn,
    ExpoOut,
    ExpoInOut,
    BackIn,
    BackOut,
    BackInOut,
    ElasticIn,
    ElasticOut,
    ElasticInOut,
    BounceIn,
    BounceOut,
    BounceInOut,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MarkerSource {
    time_ns: u64,
    name: String,
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "Color", deny_unknown_fields)]
pub(super) struct ColorSource {
    r: f32,
    g: f32,
    b: f32,
    a: f32,
}

impl PropertyAnimationClip {
    /// Writes the validated track and marker order with exact nanosecond timestamps.
    pub fn to_ron(&self) -> Result<String, PropertyAnimationClipError> {
        let source = ClipSource {
            duration_ns: self.duration().as_nanos() as u64,
            mode: self.mode(),
            tracks: self
                .tracks()
                .iter()
                .map(|track| TrackSource {
                    target_child: track.target_child.map(|id| id.to_string()),
                    component: track.component.clone(),
                    path: track.path.to_string(),
                    keyframes: track
                        .keyframes()
                        .iter()
                        .map(|key| KeyframeSource {
                            time_ns: key.time.as_nanos() as u64,
                            value: key.value.clone(),
                            easing: key.easing,
                            tangents: key.tangents.clone(),
                        })
                        .collect(),
                })
                .collect(),
            markers: self
                .markers()
                .iter()
                .map(|marker| MarkerSource {
                    time_ns: marker.time.as_nanos() as u64,
                    name: marker.name.clone(),
                })
                .collect(),
        };
        let pretty = ron::ser::PrettyConfig::new().new_line("\n").depth_limit(4);
        let mut text = ron::ser::to_string_pretty(&source, pretty)?;
        text.push('\n');
        validate_source_len(text.len())?;
        Ok(text)
    }

    /// Parses a bounded `.anim.ron` document. Times are integer nanoseconds relative to the clip.
    /// Tracks use quoted component IDs and relative field paths. An optional `target_child`
    /// selects a child by its quoted UUID. Playback defaults to `Once` and easing to `Linear`.
    ///
    /// ```ron
    /// PropertyAnimationClip(
    ///     duration_ns: 1_000_000_000,
    ///     tracks: [(
    ///         component: "nara.RenderOrder2d",
    ///         path: "sub_order",
    ///         keyframes: [(time_ns: 0, value: F32(0.0))],
    ///     )],
    ///     markers: [(time_ns: 1_000_000_000, name: "finished")],
    /// )
    /// ```
    pub fn from_ron(source: &str) -> Result<Self, PropertyAnimationClipError> {
        validate_source_len(source.len())?;
        let source: ClipSource = ron::from_str(source)?;
        let tracks = source
            .tracks
            .into_iter()
            .map(|track| {
                check_limit("field path bytes", track.path.len(), MAX_PATH_BYTES)?;
                PropertyTrack::new(
                    track.target_child.as_deref().map(str::parse).transpose()?,
                    track.component,
                    track.path.parse()?,
                    track
                        .keyframes
                        .into_iter()
                        .map(|keyframe| PropertyKeyframe {
                            time: Duration::from_nanos(keyframe.time_ns),
                            value: keyframe.value,
                            easing: keyframe.easing,
                            tangents: keyframe.tangents,
                        })
                        .collect(),
                )
            })
            .collect::<Result<_, _>>()?;
        let markers = source
            .markers
            .into_iter()
            .map(|marker| PropertyMarker {
                time: Duration::from_nanos(marker.time_ns),
                name: marker.name,
            })
            .collect();
        Self::new(
            Duration::from_nanos(source.duration_ns),
            source.mode,
            tracks,
            markers,
        )
    }

    pub fn migrate_camera_tracks(&self) -> Result<Self, PropertyAnimationClipError> {
        self.migrate_camera_tracks_with_bindings(|_| Vec::new())
    }

    pub fn migrate_camera_tracks_with_bindings<'a>(
        &self,
        mut resolve: impl FnMut(
            Option<nara_core::EntityUuid>,
        ) -> Vec<&'a nara_scene_data::authoring::SceneEntity>,
    ) -> Result<Self, PropertyAnimationClipError> {
        let mut tracks = Vec::new();
        for track in self.tracks() {
            let (id, path) = nara_scene_data::authoring::camera_track_destination(
                track.component.as_str(),
                &track.path.to_string(),
                || resolve(track.target_child),
            )
            .map_err(PropertyAnimationClipError::CameraTrack)?;
            let mut keys = track.keyframes().to_vec();
            use super::{camera_translation, extend_camera_key};
            if camera_translation(track.component.as_str(), &track.path.to_string()) {
                for key in &mut keys {
                    extend_camera_key(&mut key.value)?;
                    if let Some(t) = &mut key.tangents {
                        extend_camera_key(&mut t.incoming)?;
                        extend_camera_key(&mut t.outgoing)?;
                    }
                }
            }
            tracks.push(PropertyTrack::new(
                track.target_child,
                nara_reflect::ComponentTypeId::new(id),
                path.parse()?,
                keys,
            )?);
        }
        Self::new(
            self.duration(),
            self.mode(),
            tracks,
            self.markers().to_vec(),
        )
    }
    /// Builds the replacement for a legacy spatial clip before serialization or cooking.
    /// The scene migration supplies order components at the bound legacy depth targets.
    pub fn migrate_spatial_tracks(&self) -> Result<Self, PropertyAnimationClipError> {
        use nara_scene_data::authoring::spatial_track_destinations;

        let authored: BTreeSet<_> = self.tracks().iter().map(PropertyTrack::target).collect();
        let mut tracks = Vec::new();
        for track in self.tracks() {
            let destinations = spatial_track_destinations(&track.component, &track.path);
            let split = destinations.len() == 2;
            for (axis, (component, path)) in destinations.into_iter().enumerate() {
                if split && authored.contains(&(track.target_child, &track.component, &path)) {
                    continue;
                }
                check_limit("tracks", tracks.len() + 1, MAX_PROPERTY_ANIMATION_TRACKS)?;
                let mut keys = track.keyframes().to_vec();
                if split {
                    let channel = |value: &KeyframeValue| {
                        planar_key_channel(value, axis).ok_or_else(|| {
                            PropertyAnimationClipError::SpatialTrackValue(track.path.clone())
                        })
                    };
                    for key in &mut keys {
                        key.value = channel(&key.value)?;
                        if let Some(tangents) = &mut key.tangents {
                            tangents.incoming = channel(&tangents.incoming)?;
                            tangents.outgoing = channel(&tangents.outgoing)?;
                        }
                    }
                }
                tracks.push(PropertyTrack::new(
                    track.target_child,
                    component,
                    path,
                    keys,
                )?);
            }
        }
        Self::new(
            self.duration(),
            self.mode(),
            tracks,
            self.markers().to_vec(),
        )
    }
}

pub(super) fn validate_source_len(len: usize) -> Result<(), PropertyAnimationClipError> {
    if len > MAX_PROPERTY_ANIMATION_SOURCE_BYTES {
        return Err(PropertyAnimationClipError::SourceTooLarge);
    }
    Ok(())
}

fn bounded_list<'de, D, T, const MAX: usize>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct BoundedList<T, const MAX: usize>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for BoundedList<T, MAX> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "at most {MAX} animation records")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Vec<T>, A::Error> {
            let mut values = Vec::new();
            while values.len() < MAX {
                let Some(value) = sequence.next_element()? else {
                    return Ok(values);
                };
                values.push(value);
            }
            if sequence.next_element::<IgnoredAny>()?.is_some() {
                return Err(A::Error::invalid_length(MAX + 1, &self));
            }
            Ok(values)
        }
    }

    deserializer.deserialize_seq(BoundedList::<T, MAX>(PhantomData))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::{Quat, Vec2, Vec3, Vec4};

    #[test]
    fn pretty_source_is_stable_and_lossless() {
        use KeyframeValue as V;
        let values = [
            (V::F32(-0.125), Easing::Linear),
            (V::Vec2(Vec2::X), Easing::QuadInOut),
            (V::Vec3(Vec3::Y), Easing::SineOut),
            (V::Vec4(Vec4::Z), Easing::BackIn),
            (V::Quat(Quat::IDENTITY), Easing::CubicInOut),
            (V::Color(Color::rgba(0.1, 0.2, 0.3, 0.4)), Easing::ExpoIn),
            (V::Bool(true), Easing::Step),
            (V::I64(i64::MIN), Easing::BounceOut),
            (V::String("say \"hello\"\n雪".into()), Easing::ElasticInOut),
        ];
        let child = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let tracks: Vec<_> = values
            .into_iter()
            .enumerate()
            .map(|(index, (value, easing))| {
                let mut key = PropertyKeyframe::new(Duration::from_nanos(7), value, easing);
                if index == 0 {
                    key = key.with_tangents(V::F32(-2.0), V::F32(1.25));
                }
                PropertyTrack::new(
                    (index == 0).then_some(child),
                    ComponentTypeId::new("game.Light"),
                    format!("lights[{index}].value").parse().unwrap(),
                    vec![key],
                )
                .unwrap()
            })
            .collect();
        for mode in [
            PropertyPlaybackMode::Once,
            PropertyPlaybackMode::Loop,
            PropertyPlaybackMode::PingPong,
        ] {
            let clip = PropertyAnimationClip::new(
                Duration::from_nanos(u64::MAX),
                mode,
                tracks.clone(),
                vec![PropertyMarker {
                    time: Duration::from_nanos(29),
                    name: "start".into(),
                }],
            )
            .unwrap();
            let text = clip.to_ron().unwrap();
            let parsed = PropertyAnimationClip::from_ron(&text).unwrap();
            assert_eq!(parsed, clip);
            assert_eq!(parsed.to_ron().unwrap(), text);
        }
    }
}
