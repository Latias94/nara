use std::sync::Arc;

#[path = "font_atlas.rs"]
mod atlas;
pub use atlas::build_font_atlas_2d;

use skrifa::raw::{
    CollectionRef, FontRef, ReadError, TableProvider,
    tables::cmap::PlatformId,
    types::{NameId, Version16Dot16},
};
use thiserror::Error;

pub const MAX_FONT_CONTAINER_BYTES: usize = 32 * 1024 * 1024;

/// Stable identity for one admitted font face.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FontFaceId([u8; 32]);

impl FontFaceId {
    pub(crate) fn for_face(bytes: &[u8], face_index: u32) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(bytes);
        hasher.update(&face_index.to_le_bytes());
        Self(*hasher.finalize().as_bytes())
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// One validated face selected from an immutable font container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontFace {
    bytes: Arc<Vec<u8>>,
    face_index: u32,
    family_name: String,
    id: FontFaceId,
}

impl FontFace {
    pub fn from_bytes(bytes: Vec<u8>, face_index: u32) -> Result<Self, FontFaceError> {
        Self::from_shared_bytes(Arc::new(bytes), face_index)
    }

    /// Admits one face while allowing several selections to share the same container.
    pub fn from_shared_bytes(bytes: Arc<Vec<u8>>, face_index: u32) -> Result<Self, FontFaceError> {
        let family_name = validate_face(&bytes, face_index)?;
        Ok(Self::from_validated_bytes(bytes, face_index, family_name))
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn from_slice(bytes: &[u8], face_index: u32) -> Result<Self, FontFaceError> {
        let family_name = validate_face(bytes, face_index)?;
        Ok(Self::from_validated_bytes(
            Arc::new(bytes.to_vec()),
            face_index,
            family_name,
        ))
    }

    fn from_validated_bytes(bytes: Arc<Vec<u8>>, face_index: u32, family_name: String) -> Self {
        let id = FontFaceId::for_face(&bytes, face_index);

        Self {
            bytes,
            face_index,
            family_name,
            id,
        }
    }

    /// Checks that the selected face can be loaded without taking ownership of the font bytes.
    pub fn validate_bytes(bytes: &[u8], face_index: u32) -> Result<(), FontFaceError> {
        validate_face(bytes, face_index).map(drop)
    }

    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    #[must_use]
    pub const fn face_index(&self) -> u32 {
        self.face_index
    }

    #[must_use]
    pub fn family_name(&self) -> &str {
        &self.family_name
    }

    #[must_use]
    pub const fn id(&self) -> FontFaceId {
        self.id
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn shared_bytes(&self) -> Arc<Vec<u8>> {
        Arc::clone(&self.bytes)
    }
}

fn validate_face(bytes: &[u8], face_index: u32) -> Result<String, FontFaceError> {
    if bytes.len() > MAX_FONT_CONTAINER_BYTES {
        return Err(FontFaceError::ContainerTooLarge {
            actual: bytes.len(),
            maximum: MAX_FONT_CONTAINER_BYTES,
        });
    }
    if bytes.is_empty() {
        return Err(FontFaceError::Empty);
    }
    let face = FontRef::from_index(bytes, face_index).map_err(|error| match error {
        ReadError::InvalidCollectionIndex(_) => FontFaceError::FaceIndexOutOfBounds {
            requested: face_index,
            faces: CollectionRef::new(bytes).map_or(1, |collection| collection.len()),
        },
        _ => FontFaceError::Malformed,
    })?;
    // FontRef reads tables lazily. Check the mandatory face metrics before admission.
    let head = face.head().map_err(|_| FontFaceError::Malformed)?;
    face.hhea().map_err(|_| FontFaceError::Malformed)?;
    let maxp = face.maxp().map_err(|_| FontFaceError::Malformed)?;
    if !(16..=16384).contains(&head.units_per_em())
        || !matches!(head.index_to_loc_format(), 0 | 1)
        || !matches!(
            maxp.version(),
            Version16Dot16::VERSION_0_5 | Version16Dot16::VERSION_1_0
        )
        || maxp.num_glyphs() == 0
    {
        return Err(FontFaceError::Malformed);
    }
    let family_name = preferred_family_name(&face).ok_or(FontFaceError::MissingFamilyName)?;
    // Fontique needs a nominal character map to register the face for shaping.
    let cmap = face.cmap().map_err(|_| FontFaceError::Malformed)?;
    let has_unicode_cmap = cmap.encoding_records().iter().any(|record| {
        let Ok(table) = record.subtable(cmap.offset_data()) else {
            return false;
        };
        match (record.platform_id(), record.encoding_id()) {
            (PlatformId::Unicode, 0..=4 | 6) | (PlatformId::Windows, 1) => {
                matches!(table.format(), 0 | 4 | 6 | 10 | 12 | 13)
            }
            (PlatformId::Windows, 10) => matches!(table.format(), 12 | 13),
            _ => false,
        }
    });
    if !has_unicode_cmap {
        return Err(FontFaceError::Malformed);
    }
    Ok(family_name)
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum FontFaceError {
    #[error("invalid font size or atlas exceeds 4096 pixels per side")]
    InvalidAtlasSize,
    #[error("could not allocate a font atlas image handle")]
    AtlasHandle,
    #[error("font data is empty")]
    Empty,
    #[error("font container is malformed")]
    Malformed,
    #[error("font container has no Unicode family name")]
    MissingFamilyName,
    #[error("font face index {requested} is outside a container with {faces} faces")]
    FaceIndexOutOfBounds { requested: u32, faces: u32 },
    #[error("font container has {actual} bytes; maximum is {maximum}")]
    ContainerTooLarge { actual: usize, maximum: usize },
}

fn preferred_family_name(face: &FontRef<'_>) -> Option<String> {
    let names = face.name().ok()?;
    let data = names.string_data().as_bytes();
    [NameId::TYPOGRAPHIC_FAMILY_NAME, NameId::FAMILY_NAME]
        .into_iter()
        .find_map(|wanted| {
            names
                .name_record()
                .iter()
                .filter(|name| name.name_id() == wanted)
                .filter(|name| {
                    matches!(
                        (name.platform_id(), name.encoding_id()),
                        (0, _) | (3, 0 | 1 | 10)
                    )
                })
                .filter_map(|name| {
                    // Skip truncated or invalid UTF-16 rather than admitting a lossy family name.
                    let start = name.string_offset().to_u32() as usize;
                    let bytes = data.get(start..start + usize::from(name.length()))?;
                    let (pairs, []) = bytes.as_chunks::<2>() else {
                        return None;
                    };
                    let units = pairs.iter().copied().map(u16::from_be_bytes);
                    char::decode_utf16(units)
                        .collect::<Result<String, _>>()
                        .ok()
                })
                .find(|name| !name.trim().is_empty())
        })
}

#[cfg(feature = "runtime")]
pub use loader::FontFaceLoader;

#[cfg(feature = "runtime")]
mod loader {
    use nara_asset::{AssetLoadContext, AssetLoader, NpakEntryKind};

    use super::{FontFace, FontFaceError};

    /// Loads the first face of a game font through an asset source.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct FontFaceLoader;

    impl AssetLoader for FontFaceLoader {
        type Asset = FontFace;
        type Error = FontFaceError;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Font)
        }

        fn load(
            &self,
            bytes: &[u8],
            _: &mut AssetLoadContext<'_>,
        ) -> Result<FontFace, FontFaceError> {
            FontFace::from_slice(bytes, 0)
        }
    }
}
