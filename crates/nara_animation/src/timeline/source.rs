use serde::Deserialize;

use super::{TimelineAsset, TimelineError, TimelineTrack, asset::VERSION};

pub const MAX_TIMELINE_SOURCE_BYTES: usize = 8 * 1024 * 1024;

/// A version 1 `.timeline.ron` document.
///
/// ```ron
/// (
///     version: 1,
///     duration: 1.0,
///     tracks: [
///         Property(target: SelfEntity, component_type: "nara.RenderOrder2d", field_path: "sub_order",
///                  keyframes: [(time_secs: 0.0, value: F32(0.0)),
///                              (time_secs: 1.0, value: F32(2.0))]),
///         Signal(name: "sequence", markers: [(time_secs: 1.0, name: "done")]),
///     ],
/// )
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimelineSource {
    pub version: u16,
    pub duration: f32,
    pub tracks: Vec<TimelineTrack>,
}

impl TimelineSource {
    pub fn from_ron(source: &str) -> Result<Self, TimelineSourceError> {
        Self::from_bytes(source.as_bytes())
    }

    pub(super) fn from_bytes(source: &[u8]) -> Result<Self, TimelineSourceError> {
        if source.len() > MAX_TIMELINE_SOURCE_BYTES {
            return Err(TimelineSourceError::SourceTooLarge);
        }
        let source: Self = ron::Options::default()
            .with_recursion_limit(32)
            .from_str(std::str::from_utf8(source)?)?;
        source.check_version()?;
        Ok(source)
    }

    pub fn compile(self) -> Result<TimelineAsset, TimelineSourceError> {
        self.check_version()?;
        Ok(TimelineAsset::new(self.duration, self.tracks)?)
    }

    /// Builds a migrated source document and validates it before returning it to the caller.
    pub fn migrate_spatial_tracks(self) -> Result<Self, TimelineSourceError> {
        use nara_reflect::{ComponentFieldPath, ComponentTypeId};
        use nara_scene_data::authoring::spatial_track_destinations;
        use std::collections::{BTreeMap, BTreeSet};

        use super::TimelineInterpolation;
        use crate::clip::planar_key_channel;

        self.check_version()?;
        let mut authored = BTreeMap::<_, BTreeSet<_>>::new();
        for (index, track) in self.tracks.iter().enumerate() {
            if let TimelineTrack::Property {
                target,
                component_type,
                field_path,
                ..
            } = track
            {
                let component = ComponentTypeId::try_new(component_type.as_str())
                    .map_err(TimelineError::from)?;
                let path: ComponentFieldPath = field_path.parse().map_err(TimelineError::from)?;
                if !authored
                    .entry((target.clone(), component))
                    .or_default()
                    .insert(path)
                {
                    return Err(
                        TimelineError::InvalidTrack(index, "duplicate property target").into(),
                    );
                }
            }
        }
        let mut tracks = Vec::new();
        for (index, track) in self.tracks.into_iter().enumerate() {
            let TimelineTrack::Property {
                target,
                component_type,
                field_path,
                keyframes,
            } = track
            else {
                tracks.push(track);
                continue;
            };
            let component =
                ComponentTypeId::try_new(component_type).map_err(TimelineError::from)?;
            let path: ComponentFieldPath = field_path.parse().map_err(TimelineError::from)?;
            let destinations = spatial_track_destinations(&component, &path);
            let split = destinations.len() == 2;
            let authored_paths = &authored[&(target.clone(), component)];
            for (axis, (component, path)) in destinations.into_iter().enumerate() {
                if split && authored_paths.contains(&path) {
                    continue;
                }
                let mut keyframes = keyframes.clone();
                if split {
                    let channel = |value: &crate::KeyframeValue| {
                        planar_key_channel(value, axis).ok_or(TimelineError::InvalidTrack(
                            index,
                            "retired planar track requires Vec2 keys and tangents",
                        ))
                    };
                    for key in &mut keyframes {
                        key.value = channel(&key.value)?;
                        if let TimelineInterpolation::Hermite(tangents) = &mut key.interpolation {
                            tangents.incoming = channel(&tangents.incoming)?;
                            tangents.outgoing = channel(&tangents.outgoing)?;
                        }
                    }
                }
                tracks.push(TimelineTrack::Property {
                    target: target.clone(),
                    component_type: component.to_string(),
                    field_path: path.to_string(),
                    keyframes,
                });
            }
        }
        let source = Self { tracks, ..self };
        source.clone().compile()?;
        Ok(source)
    }

    pub fn migrate_camera_tracks(self) -> Result<Self, TimelineSourceError> {
        self.migrate_camera_tracks_with_bindings(|_| Vec::new())
    }

    pub fn migrate_camera_tracks_with_bindings<'a>(
        mut self,
        mut resolve: impl FnMut(
            &super::TimelineTarget,
        ) -> Vec<&'a nara_scene_data::authoring::SceneEntity>,
    ) -> Result<Self, TimelineSourceError> {
        use crate::clip::{camera_translation, extend_camera_key};
        let mut seen = std::collections::BTreeSet::new();
        for (index, track) in self.tracks.iter_mut().enumerate() {
            let TimelineTrack::Property {
                target,
                component_type,
                field_path,
                keyframes,
            } = track
            else {
                continue;
            };
            let (id, path) = nara_scene_data::authoring::camera_track_destination(
                component_type,
                field_path,
                || resolve(target),
            )
            .map_err(TimelineSourceError::CameraTrack)?;
            if !seen.insert((target.clone(), id.clone(), path.clone())) {
                return Err(TimelineError::InvalidTrack(index, "duplicate camera track").into());
            }
            if camera_translation(component_type, field_path) {
                let extend = |key: &mut crate::KeyframeValue| {
                    extend_camera_key(key)
                        .map_err(|e| TimelineSourceError::CameraTrack(e.to_string()))
                };
                for key in keyframes {
                    extend(&mut key.value)?;
                    if let super::TimelineInterpolation::Hermite(t) = &mut key.interpolation {
                        extend(&mut t.incoming)?;
                        extend(&mut t.outgoing)?;
                    }
                }
            }
            *component_type = id;
            *field_path = path;
        }
        self.clone().compile()?;
        Ok(self)
    }
    fn check_version(&self) -> Result<(), TimelineSourceError> {
        if self.version != VERSION {
            return Err(TimelineSourceError::UnsupportedVersion(self.version));
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TimelineSourceError {
    #[error("camera track: {0}")]
    CameraTrack(String),
    #[error("timeline source exceeds {MAX_TIMELINE_SOURCE_BYTES} bytes")]
    SourceTooLarge,
    #[error("unsupported timeline source version {0}")]
    UnsupportedVersion(u16),
    #[error("timeline source is not UTF-8")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("timeline RON: {0}")]
    Ron(#[from] ron::error::SpannedError),
    #[error(transparent)]
    Timeline(#[from] TimelineError),
}

/// Adds the `.timeline.ron` importer to a Cook or development import registry.
#[cfg(feature = "cook")]
pub fn register_timeline_importer(
    importers: &mut nara_asset::ImporterRegistry,
) -> Result<(), nara_asset::ImportError> {
    use nara_asset::{
        ImportError, ImportedBundle, NpakEntryKind, TIMELINE_EXTENSIONS, TIMELINE_IMPORTER,
    };

    importers.register_limited_path_independent_adapter_with_extensions(
        TIMELINE_IMPORTER,
        "nara.timeline.ntml.v1",
        MAX_TIMELINE_SOURCE_BYTES,
        TIMELINE_EXTENSIONS,
        |bytes, context| {
            let timeline = TimelineSource::from_bytes(bytes)
                .and_then(TimelineSource::compile)
                .map_err(ImportError::adapter)?;
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Timeline,
                timeline.encode_cooked().map_err(ImportError::adapter)?,
                timeline.asset_dependencies().to_vec(),
            ))
        },
    )
}
