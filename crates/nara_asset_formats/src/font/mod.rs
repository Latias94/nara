//! Immutable SFNT identities shared by asset admission, cook and runtime consumers.
#![forbid(unsafe_code)]

pub use crate::bmfont;
use std::sync::Arc;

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
    pub fn for_face(bytes: &[u8], face_index: u32) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(bytes);
        Self::from_prefix(hasher, face_index)
    }

    fn from_prefix(mut hasher: blake3::Hasher, face_index: u32) -> Self {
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
    source: FontFaceSource,
    family_name: String,
    id: FontFaceId,
}

/// Read-only view for rasterizers that need the container and its directory index together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontFaceSource {
    pub bytes: Arc<Vec<u8>>,
    pub face_index: u32,
}

impl std::ops::Deref for FontFace {
    type Target = FontFaceSource;
    fn deref(&self) -> &Self::Target {
        &self.source
    }
}

impl FontFace {
    /// Nominal Unicode mapping for scalar coverage diagnostics.
    pub fn charmap(&self) -> skrifa::charmap::Charmap<'_> {
        use skrifa::MetadataProvider;
        FontRef::from_index(&self.bytes, self.face_index)
            .expect("immutable validated face")
            .charmap()
    }

    pub fn from_bytes(bytes: Vec<u8>, face_index: u32) -> Result<Self, FontFaceError> {
        Self::from_shared_bytes(Arc::new(bytes), face_index)
    }

    /// Admits one face while allowing several selections to share the same container.
    pub fn from_shared_bytes(bytes: Arc<Vec<u8>>, face_index: u32) -> Result<Self, FontFaceError> {
        let family_name = validate_face(&bytes, face_index)?;
        Ok(Self::from_validated_bytes(bytes, face_index, family_name))
    }

    pub fn from_slice(bytes: &[u8], face_index: u32) -> Result<Self, FontFaceError> {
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
            source: FontFaceSource { bytes, face_index },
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
        self.source.face_index
    }

    #[must_use]
    pub fn family_name(&self) -> &str {
        &self.family_name
    }

    #[must_use]
    pub const fn id(&self) -> FontFaceId {
        self.id
    }

    pub fn shared_bytes(&self) -> Arc<Vec<u8>> {
        Arc::clone(&self.bytes)
    }
}

fn check_size(bytes: &[u8]) -> Result<(), FontFaceError> {
    if bytes.len() > MAX_FONT_CONTAINER_BYTES {
        return Err(FontFaceError::ContainerTooLarge {
            actual: bytes.len(),
            maximum: MAX_FONT_CONTAINER_BYTES,
        });
    }
    if bytes.is_empty() {
        return Err(FontFaceError::Empty);
    }
    Ok(())
}

fn validate_face(bytes: &[u8], face_index: u32) -> Result<String, FontFaceError> {
    check_size(bytes)?;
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

/// Digest of the complete file, independent of the face selected for shaping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FontContainerId([u8; 32]);

impl FontContainerId {
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// All faces share a single immutable byte allocation.
#[derive(Clone, Debug)]
pub struct FontContainer {
    id: FontContainerId,
    faces: Arc<[FontFace]>,
}

impl FontContainer {
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, FontFaceError> {
        Self::from_shared_bytes(Arc::new(bytes))
    }

    pub fn from_shared_bytes(bytes: Arc<Vec<u8>>) -> Result<Self, FontFaceError> {
        check_size(&bytes)?;
        let mut prefix = blake3::Hasher::new();
        prefix.update(&bytes);
        let mut faces = Vec::new();
        Self::visit(&bytes, |face_index, family_name| {
            faces.push(FontFace {
                source: FontFaceSource {
                    bytes: bytes.clone(),
                    face_index,
                },
                family_name,
                id: FontFaceId::from_prefix(prefix.clone(), face_index),
            });
        })?;
        Ok(Self {
            id: FontContainerId(*prefix.finalize().as_bytes()),
            faces: faces.into(),
        })
    }

    pub fn validate_bytes(bytes: &[u8]) -> Result<(), FontFaceError> {
        Self::visit(bytes, |_, _| {})
    }

    fn visit(bytes: &[u8], mut admit: impl FnMut(u32, String)) -> Result<(), FontFaceError> {
        check_size(bytes)?;
        let count = if bytes.starts_with(b"ttcf") {
            let collection = CollectionRef::new(bytes).map_err(|_| FontFaceError::Malformed)?;
            // A collection can alias a single directory many times in a small file.
            if !matches!(&bytes[4..8], [0, 1 | 2, 0, 0 | 1])
                || !(1..=4096).contains(&collection.len())
            {
                return Err(FontFaceError::Malformed);
            }
            collection.len()
        } else {
            1
        };
        for index in 0..count {
            admit(index, validate_face(bytes, index)?);
        }
        Ok(())
    }

    pub const fn id(&self) -> FontContainerId {
        self.id
    }
    pub fn face_count(&self) -> u32 {
        self.faces.len() as u32
    }
    pub fn shared_bytes(&self) -> Arc<Vec<u8>> {
        self.faces[0].shared_bytes()
    }
    pub fn face(&self, index: u32) -> Result<FontFace, FontFaceError> {
        self.faces
            .get(index as usize)
            .cloned()
            .ok_or(FontFaceError::FaceIndexOutOfBounds {
                requested: index,
                faces: self.face_count(),
            })
    }
    pub fn faces(&self) -> impl ExactSizeIterator<Item = FontFace> + '_ {
        self.faces.iter().cloned()
    }
}

/// Four-byte OpenType axis tag in wire order.
pub type Tag4 = [u8; 4];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FontInstanceId([u8; 32]);

impl From<FontInstanceId> for [u8; 32] {
    fn from(id: FontInstanceId) -> Self {
        id.0
    }
}

impl FontInstanceId {
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum FontInstanceError {
    #[error("non-finite variation coordinate for {0:?}")]
    NonFinite(Tag4),
    #[error("duplicate variation axis {0:?}")]
    DuplicateAxis(Tag4),
}

/// A face with canonical, tag-ordered design coordinates. Omitted axes use font defaults.
#[derive(Clone, Debug, PartialEq)]
pub struct FontInstance {
    face: FontFace,
    variation_coords: Box<[(Tag4, f32)]>,
    id: FontInstanceId,
}

impl FontInstance {
    pub fn new(
        face: FontFace,
        coords: impl IntoIterator<Item = (Tag4, f32)>,
    ) -> Result<Self, FontInstanceError> {
        let mut coords: Vec<_> = coords.into_iter().collect();
        coords.sort_unstable_by_key(|&(tag, _)| tag);
        let mut previous = None;
        let mut hash = blake3::Hasher::new();
        hash.update(face.id().as_bytes());
        for (tag, value) in &mut coords {
            if previous == Some(*tag) {
                return Err(FontInstanceError::DuplicateAxis(*tag));
            }
            previous = Some(*tag);
            if !value.is_finite() {
                return Err(FontInstanceError::NonFinite(*tag));
            }
            if *value == 0.0 {
                *value = 0.0;
            }
            hash.update(tag);
            hash.update(&value.to_le_bytes());
        }
        Ok(Self {
            face,
            variation_coords: coords.into_boxed_slice(),
            id: FontInstanceId(*hash.finalize().as_bytes()),
        })
    }

    pub fn face(&self) -> &FontFace {
        &self.face
    }
    pub fn variation_coords(&self) -> &[(Tag4, f32)] {
        &self.variation_coords
    }
    pub const fn id(&self) -> FontInstanceId {
        self.id
    }
}
