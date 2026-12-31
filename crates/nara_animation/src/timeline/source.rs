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
