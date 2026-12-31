use std::{error::Error, fmt};

use ron::{error::SpannedError, value::RawValue};
use serde::{Deserialize, Serialize};

use crate::{
    AUDIO_IMPORTER, AssetId, AssetSourceKind, FONT_IMPORTER, HDR_IMAGE_IMPORTER, IMAGE_IMPORTER,
    PREFAB_IMPORTER, SCENE_IMPORTER,
};

pub const MAX_META_BYTES: usize = 64 * 1024;

/// The stable identity and importer settings stored in a source file's `.meta` sidecar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetMeta {
    document: MetaDocument,
    source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename = "AssetMeta", deny_unknown_fields)]
struct MetaDocument {
    id: AssetId,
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
        Self::validate_importer(&document.importer)?;
        Ok(Self { document, source })
    }

    #[must_use]
    pub const fn id(&self) -> AssetId {
        self.document.id
    }

    #[must_use]
    pub fn importer(&self) -> &str {
        &self.document.importer
    }

    pub(super) fn validate_importer(id: &str) -> Result<(), AssetMetaError> {
        if id.is_empty() || id.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
            return Err(AssetMetaError::InvalidImporter);
        }
        if id.len() > MAX_META_BYTES {
            return Err(AssetMetaError::TooLarge);
        }
        Ok(())
    }

    fn canonical(document: MetaDocument) -> Result<Self, AssetMetaError> {
        Self::from_ron(document.to_ron()?)
    }

    /// Produces a canonical sidecar with a new importer, retaining the ID and settings.
    pub fn with_importer(&self, importer: &str) -> Result<Self, AssetMetaError> {
        Self::validate_importer(importer)?;
        let mut document = self.document.clone();
        document.importer = importer.to_owned();
        Self::canonical(document)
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
            IMAGE_IMPORTER | HDR_IMAGE_IMPORTER => AssetSourceKind::Image,
            AUDIO_IMPORTER => AssetSourceKind::Audio,
            FONT_IMPORTER => AssetSourceKind::Font,
            SCENE_IMPORTER => AssetSourceKind::Scene,
            PREFAB_IMPORTER => AssetSourceKind::Prefab,
            importer => AssetSourceKind::Other(importer.to_owned()),
        }
    }

    /// Serializes a new sidecar using the importer's default settings.
    pub fn generated(id: AssetId, importer: &str) -> Result<Self, AssetMetaError> {
        Self::validate_importer(importer)?;
        Self::canonical(MetaDocument {
            id,
            importer: importer.to_owned(),
            settings: RawValue::from_rust(&())?,
        })
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum AssetMetaError {
    TooLarge,
    Utf8(std::str::Utf8Error),
    Ron(Box<SpannedError>),
    Serialize(ron::Error),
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
            Self::TooLarge | Self::InvalidImporter => None,
        }
    }
}

impl From<ron::Error> for AssetMetaError {
    fn from(error: ron::Error) -> Self {
        Self::Serialize(error)
    }
}

impl From<SpannedError> for AssetMetaError {
    fn from(error: SpannedError) -> Self {
        Self::Ron(Box::new(error))
    }
}

#[test]
fn generated_sidecar_round_trips_at_the_serialized_limit() {
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let base = AssetMeta::generated(id, "a").unwrap();
    let exact = "a".repeat(MAX_META_BYTES + 1 - base.as_ron().len());
    let meta = AssetMeta::generated(id, &exact).unwrap();
    assert_eq!(meta.as_ron().len(), MAX_META_BYTES);
    assert_eq!(AssetMeta::from_ron(meta.as_ron()).unwrap(), meta);
    for bad in [
        "",
        "a b",
        "a\u{1}",
        &format!("{exact}a"),
        &"z".repeat(MAX_META_BYTES + 1),
    ] {
        for result in [AssetMeta::generated(id, bad), base.with_importer(bad)] {
            if bad.len() > exact.len() {
                assert!(matches!(result, Err(AssetMetaError::TooLarge)));
            } else {
                assert!(matches!(result, Err(AssetMetaError::InvalidImporter)));
            }
        }
    }
}

#[test]
fn serialization_failures_preserve_the_ron_error() {
    let error = ron::Error::Message("serialization failed".into());
    assert!(
        matches!(AssetMetaError::from(error), AssetMetaError::Serialize(ron::Error::Message(message)) if message == "serialization failed")
    );
}
