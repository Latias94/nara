use std::sync::{Arc, OnceLock};

use thiserror::Error;
use ttf_parser::{Face, FaceParsingError, PlatformId, cmap::Format, name_id};

pub const MAX_FONT_CONTAINER_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_FONT_FACES: usize = 8;
pub const MAX_TOTAL_FONT_BYTES: usize = 64 * 1024 * 1024;
pub const BUNDLED_FONT_BYTE_LEN: usize = 438_028;
pub const BUNDLED_FONT_SHA256: &str =
    "12b632bf96ea4e760691f345ef7743c549ca387a018681e11094fcf6146244f1";
pub const BUNDLED_FONT_LICENSE_SHA256: &str =
    "99bfb7c1e845b79d1031fcf37e678178eb4a8c7cc74a3f218ddf7223083a6fcd";

const BUNDLED_FONT_BYTES: &[u8] = include_bytes!("../../assets/FiraSans-Bold.ttf");

/// Stable identity for one admitted font face.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FontFaceId([u8; 32]);

impl FontFaceId {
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
        let mut hasher = blake3::Hasher::new();
        hasher.update(&bytes);
        hasher.update(&face_index.to_le_bytes());
        let id = FontFaceId(*hasher.finalize().as_bytes());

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

    pub(crate) fn bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }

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
    if let Some(face_count) = ttf_parser::fonts_in_collection(bytes) {
        let table_bytes = usize::try_from(face_count)
            .ok()
            .and_then(|count| count.checked_mul(4))
            .and_then(|length| length.checked_add(12))
            .ok_or(FontFaceError::Malformed)?;
        if table_bytes > bytes.len() {
            return Err(FontFaceError::Malformed);
        }
    }
    let parsed = Face::parse(bytes, face_index).map_err(|error| match error {
        FaceParsingError::FaceIndexOutOfBounds => FontFaceError::FaceIndexOutOfBounds {
            requested: face_index,
            faces: ttf_parser::fonts_in_collection(bytes).unwrap_or(1),
        },
        _ => FontFaceError::Malformed,
    })?;
    let family_name = preferred_family_name(&parsed).ok_or(FontFaceError::MissingFamilyName)?;
    swash::FontRef::from_index(bytes, face_index as usize).ok_or(FontFaceError::Malformed)?;
    // Fontique needs a nominal character map to register the face for shaping.
    let has_unicode_cmap = parsed.tables().cmap.is_some_and(|map| {
        (0..map.subtables.len())
            .filter_map(|index| map.subtables.get(index))
            .any(|table| {
                table.is_unicode()
                    && (table.platform_id != PlatformId::Unicode
                        || matches!(table.encoding_id, 0..=4 | 6))
                    && matches!(
                        table.format,
                        Format::ByteEncodingTable(_)
                            | Format::SegmentMappingToDeltaValues(_)
                            | Format::TrimmedTableMapping(_)
                            | Format::TrimmedArray(_)
                            | Format::SegmentedCoverage(_)
                            | Format::ManyToOneRangeMappings(_)
                    )
            })
    });
    if !has_unicode_cmap {
        return Err(FontFaceError::Malformed);
    }
    Ok(family_name)
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum FontFaceError {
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

pub fn bundled_font_face() -> Result<FontFace, FontFaceError> {
    static BUNDLED_FACE: OnceLock<Result<FontFace, FontFaceError>> = OnceLock::new();
    BUNDLED_FACE
        .get_or_init(|| FontFace::from_bytes(BUNDLED_FONT_BYTES.to_vec(), 0))
        .clone()
}

/// A regular-weight bundled face for dense interfaces without synthetic weight conversion.
pub fn bundled_regular_font_face() -> Result<FontFace, FontFaceError> {
    static FACE: OnceLock<Result<FontFace, FontFaceError>> = OnceLock::new();
    FACE.get_or_init(|| {
        FontFace::from_bytes(
            include_bytes!("../../assets/FiraSans-Regular.ttf").to_vec(),
            0,
        )
    })
    .clone()
}

fn preferred_family_name(face: &Face<'_>) -> Option<String> {
    [name_id::TYPOGRAPHIC_FAMILY, name_id::FAMILY]
        .into_iter()
        .find_map(|wanted| {
            face.names()
                .into_iter()
                .filter(|name| name.name_id == wanted)
                .filter_map(|name| name.to_string())
                .find(|name| !name.trim().is_empty())
        })
}
