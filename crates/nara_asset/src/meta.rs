use std::{error::Error, fmt};

use ron::{error::SpannedError, value::RawValue};
use serde::{Deserialize, Serialize};

use crate::{AssetSourceKind, StableAssetId};

pub(crate) const MAX_META_BYTES: usize = 64 * 1024;

pub(crate) const IMAGE_IMPORTER: &str = "nara.image";
pub(crate) const AUDIO_IMPORTER: &str = "nara.audio";
pub(crate) const FONT_IMPORTER: &str = "nara.font";
pub const SCENE_IMPORTER: &str = "nara.scene";
pub const PREFAB_IMPORTER: &str = "nara.prefab";
pub const MODEL_IMPORTER: &str = "nara.baozi";
#[cfg(any(unix, windows))]
pub(crate) const MATERIAL_IMPORTER: &str = "nara.material";
#[cfg(any(unix, windows))]
pub(crate) const TILESET_IMPORTER: &str = "nara.tileset";
#[cfg(any(unix, windows))]
pub(crate) const SPRITE_ANIMATION_IMPORTER: &str = "nara.sprite-animation";
#[cfg(any(unix, windows))]
pub(crate) const PROPERTY_ANIMATION_IMPORTER: &str = "nara.property-animation";
#[cfg(any(unix, windows))]
pub(crate) const NAV_MESH_IMPORTER: &str = "nara.nav-mesh";
#[cfg(any(unix, windows))]
pub(crate) const SHADER_IMPORTER: &str = "nara.shader";
#[cfg(any(unix, windows))]
pub(crate) const WESL_SHADER_IMPORTER: &str = "nara.shader-wesl";
#[cfg(any(unix, windows))]
pub(crate) const POST_PROCESS_SHADER_IMPORTER: &str = "nara.post-process-shader";
#[cfg(any(unix, windows))]
pub(crate) const FRET_DOCUMENT_IMPORTER: &str = "nara.fret";
#[cfg(any(unix, windows))]
pub(crate) const FRET_ATLAS_IMPORTER: &str = "nara.fret-atlas";
#[cfg(any(unix, windows))]
pub(crate) const FRET_SHADER_IMPORTER: &str = "nara.fret-shader";
#[cfg(any(unix, windows))]
pub const RAW_IMPORTER: &str = "nara.raw";

/// The stable identity and importer settings stored in a source file's `.meta` sidecar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetMeta {
    document: MetaDocument,
    source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename = "AssetMeta", deny_unknown_fields)]
struct MetaDocument {
    id: StableAssetId,
    importer: String,
    settings: Box<RawValue>,
}

impl MetaDocument {
    fn to_ron(&self) -> Result<String, ron::Error> {
        let mut source = ron::ser::to_string_pretty(
            self,
            ron::ser::PrettyConfig::default()
                .struct_names(true)
                .new_line("\n"),
        )?;
        source.push('\n');
        Ok(source)
    }
}

impl AssetMeta {
    /// Parses a UTF-8 sidecar up to 64 KiB without interpreting importer-specific settings.
    pub fn from_ron(source: impl Into<String>) -> Result<Self, AssetMetaError> {
        let source = source.into();
        if source.len() > MAX_META_BYTES {
            return Err(AssetMetaError::TooLarge);
        }
        let document: MetaDocument = ron::from_str(&source)?;
        if document.id.as_uuid().is_nil() {
            return Err(AssetMetaError::NilId);
        }
        if document.importer.is_empty()
            || document
                .importer
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
        {
            return Err(AssetMetaError::InvalidImporter);
        }
        Ok(Self { document, source })
    }

    #[must_use]
    pub const fn id(&self) -> StableAssetId {
        self.document.id
    }

    #[must_use]
    pub fn importer(&self) -> &str {
        &self.document.importer
    }

    /// Produces a canonical sidecar with a new importer, retaining the ID and settings.
    pub fn with_importer(&self, importer: &str) -> Result<Self, AssetMetaError> {
        let mut document = self.document.clone();
        document.importer = importer.to_owned();
        Self::from_ron(document.to_ron().map_err(AssetMetaError::Serialize)?)
    }

    /// Returns the exact sidecar text, including comments and whitespace.
    #[must_use]
    pub fn as_ron(&self) -> &str {
        &self.source
    }

    /// Returns the opaque importer settings as authored RON.
    #[must_use]
    pub fn settings_ron(&self) -> &str {
        self.document.settings.get_ron()
    }

    /// Decodes the settings as the importer's chosen type.
    ///
    /// Newly discovered assets start with `()`, which denotes importer defaults.
    pub fn settings<'a, T: Deserialize<'a>>(&'a self) -> Result<T, SpannedError> {
        self.document.settings.into_rust()
    }

    /// Classifies built-in importers. Other IDs are preserved for their owning importer.
    #[must_use]
    pub fn source_kind(&self) -> AssetSourceKind {
        match self.importer() {
            IMAGE_IMPORTER => AssetSourceKind::Image,
            AUDIO_IMPORTER => AssetSourceKind::Audio,
            FONT_IMPORTER => AssetSourceKind::Font,
            SCENE_IMPORTER => AssetSourceKind::Scene,
            PREFAB_IMPORTER => AssetSourceKind::Prefab,
            importer => AssetSourceKind::Other(importer.to_owned()),
        }
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn generated(id: StableAssetId, importer: &str) -> Result<Self, ron::Error> {
        let document = MetaDocument {
            id,
            importer: importer.to_owned(),
            settings: RawValue::from_rust(&())?,
        };
        let source = document.to_ron()?;
        Ok(Self { document, source })
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum AssetMetaError {
    TooLarge,
    Utf8(std::str::Utf8Error),
    Ron(Box<SpannedError>),
    Serialize(ron::Error),
    NilId,
    InvalidImporter,
}

impl fmt::Display for AssetMetaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => formatter.write_str("asset sidecar exceeds 64 KiB"),
            Self::Utf8(_) => formatter.write_str("asset sidecar is not UTF-8"),
            Self::Ron(error) => write!(formatter, "invalid RON: {error}"),
            Self::Serialize(error) => {
                write!(formatter, "could not serialize asset sidecar: {error}")
            }
            Self::NilId => formatter.write_str("asset id must not be nil"),
            Self::InvalidImporter => formatter.write_str(
                "asset importer must be nonempty and contain no whitespace or control characters",
            ),
        }
    }
}

impl Error for AssetMetaError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Utf8(error) => Some(error),
            Self::Ron(error) => Some(error.as_ref()),
            Self::Serialize(error) => Some(error),
            Self::TooLarge | Self::NilId | Self::InvalidImporter => None,
        }
    }
}

impl From<SpannedError> for AssetMetaError {
    fn from(error: SpannedError) -> Self {
        Self::Ron(Box::new(error))
    }
}
