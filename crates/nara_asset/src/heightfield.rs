use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use crate::NpakEntryKind;
#[cfg(feature = "runtime")]
use crate::{AssetLoadContext, AssetLoader};
use nara_core::{Affine3A, Vec2, Vec3};

const MAGIC: [u8; 4] = *b"NTER";
const VERSION: u16 = 1;
const SPLAT_FLAG: u16 = 1;
const HEADER_LEN: usize = 28;
const MAX_CELLS: usize = 4096 * 4096;
const BASE_SPLAT: [f32; 4] = [1.0, 0.0, 0.0, 0.0];
static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HeightfieldError {
    #[error("NTER header is truncated or has invalid magic")]
    InvalidHeader,
    #[error("unsupported NTER version {0}")]
    UnsupportedVersion(u16),
    #[error("unknown NTER flags {0:#06x}")]
    UnknownFlags(u16),
    #[error("a heightfield needs at least two rows and two columns and at most {MAX_CELLS} cells")]
    InvalidDimensions,
    #[error("heightfield size and height scale must be finite and positive")]
    InvalidScale,
    #[error("heightfield sample {0} has a non-finite raw or scaled height")]
    InvalidHeight(usize),
    #[error("expected {expected} heightfield samples, got {actual}")]
    SampleCount { expected: usize, actual: usize },
    #[error("expected {expected} NTER bytes, got {actual}")]
    ByteCount { expected: usize, actual: usize },
    #[error("could not reserve memory for NTER data")]
    Allocation,
    #[error("heightfield revision identifiers are exhausted")]
    RevisionExhausted,
}

/// Immutable, centered XZ heightfield. Samples are row-major, with Z indexing rows and X indexing
/// columns. Heights are in source units until multiplied by [`Self::height_scale`].
#[derive(Clone, Debug)]
pub struct Heightfield3dAsset {
    id: u64,
    generation: u64,
    rows: usize,
    columns: usize,
    size: Vec2,
    height_scale: f32,
    height_range: (f32, f32),
    heights: Arc<[f32]>,
    splat_weights: Option<Arc<[[u8; 4]]>>,
}

impl PartialEq for Heightfield3dAsset {
    fn eq(&self, other: &Self) -> bool {
        // A generation identifies immutable sample data, including the splat weights.
        self.generation == other.generation
    }
}

impl Eq for Heightfield3dAsset {}

impl Heightfield3dAsset {
    pub fn new(
        rows: usize,
        columns: usize,
        size: Vec2,
        height_scale: f32,
        heights: Arc<[f32]>,
    ) -> Result<Self, HeightfieldError> {
        let count = validate_grid(rows, columns, size, height_scale)?;
        check_sample_count(count, heights.len())?;
        validate_heights(heights.iter().copied(), height_scale)?;
        Self::from_validated(rows, columns, size, height_scale, heights, None)
    }

    /// Creates a constant-height grid in local units.
    pub fn flat(
        rows: usize,
        columns: usize,
        size: Vec2,
        height: f32,
    ) -> Result<Self, HeightfieldError> {
        Self::from_fn(rows, columns, size, 1.0, |_, _| height)
    }

    /// Evaluates `f(local_x, local_z)` at grid vertices, including both footprint edges.
    pub fn from_fn(
        rows: usize,
        columns: usize,
        size: Vec2,
        height_scale: f32,
        f: impl Fn(f32, f32) -> f32,
    ) -> Result<Self, HeightfieldError> {
        let count = validate_grid(rows, columns, size, height_scale)?;
        let mut heights = Vec::new();
        heights
            .try_reserve_exact(count)
            .map_err(|_| HeightfieldError::Allocation)?;
        for z in 0..rows {
            let local_z = grid_coordinate(z, rows, size.y);
            for x in 0..columns {
                let height = f(grid_coordinate(x, columns, size.x), local_z);
                if !(height * height_scale).is_finite() {
                    return Err(HeightfieldError::InvalidHeight(heights.len()));
                }
                heights.push(height);
            }
        }
        Self::from_validated(rows, columns, size, height_scale, heights.into(), None)
    }

    /// Adds a splat revision while sharing the original height samples and heightfield ID.
    pub fn with_splat_weights(
        mut self,
        weights: impl Into<Arc<[[u8; 4]]>>,
    ) -> Result<Self, HeightfieldError> {
        let weights = weights.into();
        check_sample_count(self.heights.len(), weights.len())?;
        self.generation = next_revision()?;
        self.splat_weights = Some(weights);
        Ok(self)
    }

    fn from_validated(
        rows: usize,
        columns: usize,
        size: Vec2,
        height_scale: f32,
        heights: Arc<[f32]>,
        splat_weights: Option<Arc<[[u8; 4]]>>,
    ) -> Result<Self, HeightfieldError> {
        let id = next_revision()?;
        Ok(Self {
            id,
            generation: id,
            rows,
            columns,
            size,
            height_scale,
            height_range: heights
                .iter()
                .map(|height| height * height_scale)
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(low, high), height| {
                    (low.min(height), high.max(height))
                }),
            heights,
            splat_weights,
        })
    }

    pub const fn id(&self) -> u64 {
        self.id
    }
    pub const fn generation(&self) -> u64 {
        self.generation
    }
    pub const fn rows(&self) -> usize {
        self.rows
    }
    pub const fn columns(&self) -> usize {
        self.columns
    }
    pub const fn size(&self) -> Vec2 {
        self.size
    }
    pub const fn height_scale(&self) -> f32 {
        self.height_scale
    }
    pub const fn heights(&self) -> &Arc<[f32]> {
        &self.heights
    }
    pub const fn height_range(&self) -> (f32, f32) {
        self.height_range
    }

    /// Scaled grid vertices in row-major order, including both footprint edges.
    pub fn vertices(&self) -> impl ExactSizeIterator<Item = Vec3> + '_ {
        self.heights.iter().enumerate().map(|(index, height)| {
            Vec3::new(
                grid_coordinate(index % self.columns, self.columns, self.size.x),
                height * self.height_scale,
                grid_coordinate(index / self.columns, self.rows, self.size.y),
            )
        })
    }

    pub const fn splat_weights(&self) -> Option<&Arc<[[u8; 4]]>> {
        self.splat_weights.as_ref()
    }

    /// Encodes NTER v1. All numeric fields are little-endian. The header contains magic, u16
    /// version, u16 flags, u32 rows and columns, f32 X and Z extents, and f32 height scale.
    /// The header is followed by the f32 grid and, when bit 0 is set, one RGBA8 value per sample.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, HeightfieldError> {
        let splat = self.splat_weights.is_some();
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(cooked_len(self.heights.len(), splat))
            .map_err(|_| HeightfieldError::Allocation)?;
        bytes.extend(MAGIC);
        bytes.extend(VERSION.to_le_bytes());
        bytes.extend((u16::from(splat) * SPLAT_FLAG).to_le_bytes());
        bytes.extend((self.rows as u32).to_le_bytes());
        bytes.extend((self.columns as u32).to_le_bytes());
        for value in [self.size.x, self.size.y, self.height_scale] {
            bytes.extend(value.to_le_bytes());
        }
        for &height in self.heights.iter() {
            bytes.extend(height.to_le_bytes());
        }
        if let Some(weights) = &self.splat_weights {
            bytes.extend_from_slice(weights.as_flattened());
        }
        Ok(bytes)
    }

    /// Validates the whole wire representation before allocating its grids.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, HeightfieldError> {
        let (header, payload) = bytes
            .split_first_chunk::<HEADER_LEN>()
            .ok_or(HeightfieldError::InvalidHeader)?;
        if header[..4] != MAGIC {
            return Err(HeightfieldError::InvalidHeader);
        }
        let version = u16::from_le_bytes([header[4], header[5]]);
        if version != VERSION {
            return Err(HeightfieldError::UnsupportedVersion(version));
        }
        let flags = u16::from_le_bytes([header[6], header[7]]);
        if flags & !SPLAT_FLAG != 0 {
            return Err(HeightfieldError::UnknownFlags(flags));
        }
        let word = |offset| {
            [
                header[offset],
                header[offset + 1],
                header[offset + 2],
                header[offset + 3],
            ]
        };
        let rows = u32::from_le_bytes(word(8)) as usize;
        let columns = u32::from_le_bytes(word(12)) as usize;
        let size = Vec2::new(f32::from_le_bytes(word(16)), f32::from_le_bytes(word(20)));
        let height_scale = f32::from_le_bytes(word(24));
        let count = validate_grid(rows, columns, size, height_scale)?;
        let splat = flags & SPLAT_FLAG != 0;
        let expected = cooked_len(count, splat);
        if bytes.len() != expected {
            return Err(HeightfieldError::ByteCount {
                expected,
                actual: bytes.len(),
            });
        }
        let (heights, weights) = payload.split_at(count * size_of::<f32>());
        let heights_iter = heights
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(f32::from_le_bytes);
        validate_heights(heights_iter.clone(), height_scale)?;
        let mut decoded_heights = Vec::new();
        decoded_heights
            .try_reserve_exact(count)
            .map_err(|_| HeightfieldError::Allocation)?;
        decoded_heights.extend(heights_iter);
        let decoded_weights = if splat {
            let weight_rows = weights.as_chunks::<4>().0;
            let mut decoded = Vec::new();
            decoded
                .try_reserve_exact(weight_rows.len())
                .map_err(|_| HeightfieldError::Allocation)?;
            decoded.extend_from_slice(weight_rows);
            Some(Arc::from(decoded))
        } else {
            None
        };
        Self::from_validated(
            rows,
            columns,
            size,
            height_scale,
            Arc::from(decoded_heights),
            decoded_weights,
        )
    }

    /// Samples the exact source-grid triangle, including the outer edges.
    pub fn sample_height(&self, local_x: f32, local_z: f32) -> Option<f32> {
        let ([base, east, south], [x, z], _) = self.triangle(local_x, local_z)?;
        Some(((base * (1.0 - x - z) + east * x + south * z) * f64::from(self.height_scale)) as f32)
    }

    /// Returns the upward-facing geometric normal of the same triangle as [`Self::sample_height`].
    /// On the diagonal, the triangle adjacent to the cell's minimum X/Z corner takes precedence.
    pub fn sample_normal(&self, local_x: f32, local_z: f32) -> Option<Vec3> {
        let ([base, x, z], _, direction) = self.triangle(local_x, local_z)?;
        let rise = f64::from(self.height_scale) * direction;
        let dx = (x - base) * rise * (self.columns - 1) as f64 / f64::from(self.size.x);
        let dz = (z - base) * rise * (self.rows - 1) as f64 / f64::from(self.size.y);
        let length = dx.hypot(dz).hypot(1.0);
        Some(Vec3::new(
            (-dx / length) as f32,
            (1.0 / length) as f32,
            (-dz / length) as f32,
        ))
    }

    /// Bilinearly blends and normalizes the four channels. Missing, zero, and outside weights
    /// select layer zero.
    pub fn sample_splat(&self, local_x: f32, local_z: f32) -> [f32; 4] {
        let Some((weights, ([a, b, c, d], [x, z]))) =
            self.splat_weights.as_ref().zip(self.cell(local_x, local_z))
        else {
            return BASE_SPLAT;
        };
        let blended = std::array::from_fn(|layer| {
            let [a, b, c, d] = [a, b, c, d].map(|i| f64::from(weights[i][layer]));
            (a * (1.0 - x) + b * x) * (1.0 - z) + (c * (1.0 - x) + d * x) * z
        });
        let total: f64 = blended.iter().sum();
        if total > 0.0 {
            blended.map(|w| (w / total) as f32)
        } else {
            BASE_SPLAT
        }
    }

    /// Projects a world position along the transformed local Y axis onto this heightfield.
    pub fn sample_surface_world(
        &self,
        transform: impl Into<Affine3A>,
        position: Vec3,
    ) -> Option<Vec3> {
        let transform = transform.into();
        let local = world_to_local(transform, position)?;
        let height = self.sample_height(local.x, local.z)?;
        let world = transform.transform_point3(Vec3::new(local.x, height, local.z));
        world.is_finite().then_some(world)
    }

    /// Returns the world Y of [`Self::sample_surface_world`].
    pub fn sample_height_world(
        &self,
        transform: impl Into<Affine3A>,
        position: Vec3,
    ) -> Option<f32> {
        Some(self.sample_surface_world(transform, position)?.y)
    }

    pub fn sample_normal_world(
        &self,
        transform: impl Into<Affine3A>,
        position: Vec3,
    ) -> Option<Vec3> {
        let transform = transform.into();
        let local = world_to_local(transform, position)?;
        let normal = self.sample_normal(local.x, local.z)?;
        (transform.matrix3.inverse().transpose() * normal).try_normalize()
    }

    pub fn sample_splat_world(&self, transform: impl Into<Affine3A>, position: Vec3) -> [f32; 4] {
        world_to_local(transform.into(), position)
            .map_or(BASE_SPLAT, |local| self.sample_splat(local.x, local.z))
    }

    fn cell(&self, x: f32, z: f32) -> Option<([usize; 4], [f64; 2])> {
        let x = grid_position(x, self.size.x, self.columns)?;
        let z = grid_position(z, self.size.y, self.rows)?;
        let column = (x as usize).min(self.columns - 2);
        let row = (z as usize).min(self.rows - 2);
        let a = row * self.columns + column;
        let c = a + self.columns;
        Some(([a, a + 1, c, c + 1], [x - column as f64, z - row as f64]))
    }

    fn triangle(&self, x: f32, z: f32) -> Option<([f64; 3], [f64; 2], f64)> {
        // Parry's default heightfield diagonal runs from (x+1, z) to (x, z+1).
        let ([a, b, c, d], [x, z]) = self.cell(x, z)?;
        let (indices, fractions, direction) = if x + z <= 1.0 {
            ([a, b, c], [x, z], 1.0)
        } else {
            ([d, c, b], [1.0 - x, 1.0 - z], -1.0)
        };
        Some((
            indices.map(|i| f64::from(self.heights[i])),
            fractions,
            direction,
        ))
    }
}

/// Loader for cooked heightfield products. Games can also decode NTER directly.
#[derive(Clone, Copy, Debug, Default)]
pub struct Heightfield3dLoader;

impl Heightfield3dLoader {
    pub const fn kind() -> NpakEntryKind {
        NpakEntryKind::Heightfield
    }
}

#[cfg(feature = "runtime")]
impl AssetLoader for Heightfield3dLoader {
    type Asset = Heightfield3dAsset;
    type Error = HeightfieldError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(Self::kind())
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        Heightfield3dAsset::from_cooked(bytes)
    }
}

fn validate_grid(
    rows: usize,
    columns: usize,
    size: Vec2,
    scale: f32,
) -> Result<usize, HeightfieldError> {
    let count = rows
        .checked_mul(columns)
        .filter(|&count| rows >= 2 && columns >= 2 && count <= MAX_CELLS)
        .ok_or(HeightfieldError::InvalidDimensions)?;
    validate_scale(size, scale)?;
    Ok(count)
}

fn validate_scale(size: Vec2, scale: f32) -> Result<(), HeightfieldError> {
    if !size.is_finite() || size.min_element() <= 0.0 || !scale.is_finite() || scale <= 0.0 {
        return Err(HeightfieldError::InvalidScale);
    }
    Ok(())
}

fn validate_heights(
    mut heights: impl Iterator<Item = f32>,
    scale: f32,
) -> Result<(), HeightfieldError> {
    match heights.position(|height| !(height * scale).is_finite()) {
        Some(index) => Err(HeightfieldError::InvalidHeight(index)),
        None => Ok(()),
    }
}

fn check_sample_count(expected: usize, actual: usize) -> Result<(), HeightfieldError> {
    if expected == actual {
        Ok(())
    } else {
        Err(HeightfieldError::SampleCount { expected, actual })
    }
}

fn next_revision() -> Result<u64, HeightfieldError> {
    NEXT_REVISION
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| HeightfieldError::RevisionExhausted)
}

fn cooked_len(count: usize, splat: bool) -> usize {
    HEADER_LEN + count * (size_of::<f32>() + usize::from(splat) * 4)
}

fn grid_coordinate(index: usize, samples: usize, extent: f32) -> f32 {
    ((index as f64 / (samples - 1) as f64 - 0.5) * f64::from(extent)) as f32
}

fn grid_position(pos: f32, extent: f32, samples: usize) -> Option<f64> {
    if !pos.is_finite() || pos.abs() > extent * 0.5 {
        return None;
    }
    // The representable f32 endpoints are included even for subnormal extents.
    let last = (samples - 1) as f64;
    Some(((f64::from(pos) / f64::from(extent) + 0.5) * last).clamp(0.0, last))
}

fn world_to_local(affine: Affine3A, position: Vec3) -> Option<Vec3> {
    let determinant = affine.matrix3.determinant();
    if !determinant.is_finite() || determinant == 0.0 {
        return None;
    }
    let local = affine.inverse().transform_point3(position);
    local.is_finite().then_some(local)
}

#[cfg(all(feature = "heightfield-import", any(unix, windows)))]
pub use authoring::register_heightfield_importer;
#[cfg(feature = "authoring")]
pub use authoring::{
    HeightfieldSource, HeightfieldSourceData, HeightfieldSourceError, MAX_HEIGHTFIELD_SOURCE_BYTES,
};

#[cfg(feature = "authoring")]
mod authoring {
    use std::fmt;

    use serde::{
        Deserialize, Deserializer, Serialize,
        de::{Error, SeqAccess, Visitor},
    };

    use super::{
        HeightfieldError, MAX_CELLS, Vec2, validate_grid, validate_heights, validate_scale,
    };

    /// Maximum encoded size of a `.heightfield.ron` document.
    pub const MAX_HEIGHTFIELD_SOURCE_BYTES: usize = 64 * 1024 * 1024;

    /// A versioned authoring document for a centered XZ heightfield.
    #[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct HeightfieldSource {
        pub version: u16,
        pub size: [f32; 2],
        #[serde(default = "unit_scale")]
        pub height_scale: f32,
        pub data: HeightfieldSourceData,
    }

    #[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub enum HeightfieldSourceData {
        /// Row-major samples, with rows along Z and columns along X.
        Grid {
            rows: usize,
            columns: usize,
            #[serde(deserialize_with = "read_heights")]
            heights: Vec<f32>,
        },
        /// A PNG path relative to this document, within the project's asset root. Grayscale
        /// samples or the red channel of RGBA8 map linearly into the unscaled height range.
        /// Image rows run along increasing Z; alpha and color-space metadata are ignored.
        Image {
            path: String,
            min_height: f32,
            max_height: f32,
        },
    }

    #[derive(Debug, thiserror::Error)]
    #[non_exhaustive]
    pub enum HeightfieldSourceError {
        #[error("heightfield source exceeds {MAX_HEIGHTFIELD_SOURCE_BYTES} bytes")]
        SourceTooLarge,
        #[error("invalid heightfield RON: {0}")]
        Ron(#[from] ron::error::SpannedError),
        #[error("unsupported heightfield source version {0}")]
        UnsupportedVersion(u16),
        #[error(transparent)]
        InvalidGrid(#[from] HeightfieldError),
        #[error("heightfield image path must refer to a .png file")]
        InvalidImagePath,
        #[error("heightfield image range must be finite, ordered, and finite after scaling")]
        InvalidImageRange,
        #[cfg(feature = "heightfield-import")]
        #[error(
            "encoded heightmap PNG exceeds the {}-byte limit",
            crate::image::MAX_PNG_BYTES
        )]
        EncodedImageTooLarge,
        #[cfg(feature = "heightfield-import")]
        #[error("heightmap PNG must decode to Luma16, Luma8, or Rgba8")]
        UnsupportedImageFormat,
        #[cfg(feature = "heightfield-import")]
        #[error("heightmap PNG decoding failed: {0}")]
        ImageDecode(#[from] ::image::ImageError),
    }

    impl HeightfieldSource {
        /// Parses and validates the authoring document, including inline samples.
        pub fn from_ron(source: &str) -> Result<Self, HeightfieldSourceError> {
            if source.len() > MAX_HEIGHTFIELD_SOURCE_BYTES {
                return Err(HeightfieldSourceError::SourceTooLarge);
            }
            let source: Self = ron::from_str(source)?;
            source.validate()?;
            Ok(source)
        }

        fn validate(&self) -> Result<(), HeightfieldSourceError> {
            if self.version != 1 {
                return Err(HeightfieldSourceError::UnsupportedVersion(self.version));
            }
            let size = Vec2::from_array(self.size);
            validate_scale(size, self.height_scale)?;
            match &self.data {
                HeightfieldSourceData::Grid {
                    rows,
                    columns,
                    heights,
                } => {
                    let count = validate_grid(*rows, *columns, size, self.height_scale)?;
                    super::check_sample_count(count, heights.len())?;
                    validate_heights(heights.iter().copied(), self.height_scale)?;
                }
                HeightfieldSourceData::Image {
                    path,
                    min_height,
                    max_height,
                } => {
                    if !path
                        .rsplit_once('.')
                        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("png"))
                    {
                        return Err(HeightfieldSourceError::InvalidImagePath);
                    }
                    if min_height > max_height
                        || !(*min_height * self.height_scale).is_finite()
                        || !(*max_height * self.height_scale).is_finite()
                    {
                        return Err(HeightfieldSourceError::InvalidImageRange);
                    }
                }
            }
            Ok(())
        }

        /// Cooks either an inline grid or a heightmap supplied by the caller's dependency reader.
        #[cfg(feature = "heightfield-import")]
        pub fn cook(
            self,
            read_heightmap: impl FnOnce(&str) -> Result<Vec<u8>, crate::ImportError>,
        ) -> Result<super::Heightfield3dAsset, crate::ImportError> {
            use crate::ImportError;

            self.validate().map_err(ImportError::adapter)?;
            let size = Vec2::from_array(self.size);
            match self.data {
                HeightfieldSourceData::Grid {
                    rows,
                    columns,
                    heights,
                } => super::Heightfield3dAsset::new(
                    rows,
                    columns,
                    size,
                    self.height_scale,
                    heights.into(),
                )
                .map_err(ImportError::adapter),
                HeightfieldSourceData::Image {
                    path,
                    min_height,
                    max_height,
                } => {
                    let png = read_heightmap(&path)?;
                    decode_png(&png, size, self.height_scale, min_height, max_height)
                        .map_err(ImportError::adapter)
                }
            }
        }
    }

    const fn unit_scale() -> f32 {
        1.0
    }

    fn read_heights<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<f32>, D::Error> {
        struct Heights;

        impl<'de> Visitor<'de> for Heights {
            type Value = Vec<f32>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "at most {MAX_CELLS} heightfield samples")
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let mut heights = Vec::new();
                while let Some(height) = sequence.next_element()? {
                    if heights.len() == MAX_CELLS {
                        return Err(A::Error::custom("heightfield sample limit exceeded"));
                    }
                    heights.try_reserve(1).map_err(A::Error::custom)?;
                    heights.push(height);
                }
                Ok(heights)
            }
        }

        deserializer.deserialize_seq(Heights)
    }

    #[cfg(feature = "heightfield-import")]
    fn decode_png(
        bytes: &[u8],
        size: Vec2,
        scale: f32,
        min_height: f32,
        max_height: f32,
    ) -> Result<super::Heightfield3dAsset, HeightfieldSourceError> {
        use ::image::{ColorType, DynamicImage, ImageDecoder, Limits, codecs::png::PngDecoder};
        use std::io::Cursor;

        if bytes.len() > crate::image::MAX_PNG_BYTES {
            return Err(HeightfieldSourceError::EncodedImageTooLarge);
        }
        let mut limits = Limits::default();
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        limits.max_alloc = Some(16 * 1024 * 1024);
        let mut decoder = PngDecoder::with_limits(Cursor::new(bytes), limits)?;
        let (columns, rows) = decoder.dimensions();
        let (rows, columns) = (rows as usize, columns as usize);
        let count = validate_grid(rows, columns, size, scale)?;
        if !matches!(
            decoder.color_type(),
            ColorType::L16 | ColorType::L8 | ColorType::Rgba8
        ) {
            return Err(HeightfieldSourceError::UnsupportedImageFormat);
        }
        let mut pixel_limits = Limits::no_limits();
        pixel_limits.max_alloc = Some((count * 4) as u64);
        decoder.set_limits(pixel_limits)?;
        let image = DynamicImage::from_decoder(decoder)?;
        let mut heights = Vec::new();
        heights
            .try_reserve_exact(count)
            .map_err(|_| HeightfieldError::Allocation)?;
        let height = |sample: u16, maximum: u16| {
            let fraction = f64::from(sample) / f64::from(maximum);
            ((1.0 - fraction) * f64::from(min_height) + fraction * f64::from(max_height)) as f32
        };
        match image {
            DynamicImage::ImageLuma16(pixels) => heights.extend(
                pixels
                    .into_raw()
                    .into_iter()
                    .map(|value| height(value, u16::MAX)),
            ),
            DynamicImage::ImageLuma8(pixels) => heights.extend(
                pixels
                    .into_raw()
                    .into_iter()
                    .map(|value| height(u16::from(value), 255)),
            ),
            DynamicImage::ImageRgba8(pixels) => heights.extend(
                pixels
                    .pixels()
                    .map(|pixel| height(u16::from(pixel[0]), 255)),
            ),
            _ => return Err(HeightfieldSourceError::UnsupportedImageFormat),
        }
        Ok(super::Heightfield3dAsset::new(
            rows,
            columns,
            size,
            scale,
            heights.into(),
        )?)
    }

    #[cfg(all(feature = "heightfield-import", any(unix, windows)))]
    pub fn register_heightfield_importer(
        importers: &mut crate::ImporterRegistry,
    ) -> Result<(), crate::ImportError> {
        use crate::{
            AssetImporter, HEIGHTFIELD_EXTENSIONS, HEIGHTFIELD_IMPORTER, ImportContext,
            ImportError, ImportedBundle, NpakEntryKind,
        };

        struct HeightfieldImporter;

        impl AssetImporter for HeightfieldImporter {
            fn id(&self) -> &str {
                HEIGHTFIELD_IMPORTER
            }

            fn version(&self) -> &str {
                "nara.heightfield.nter.v1"
            }

            fn extensions(&self) -> &[&str] {
                HEIGHTFIELD_EXTENSIONS
            }

            fn source_limit(&self) -> usize {
                MAX_HEIGHTFIELD_SOURCE_BYTES
            }

            fn import(
                &self,
                bytes: &[u8],
                context: &ImportContext<'_>,
            ) -> Result<ImportedBundle, ImportError> {
                let source = std::str::from_utf8(bytes).map_err(ImportError::adapter)?;
                let heightfield = HeightfieldSource::from_ron(source)
                    .map_err(ImportError::adapter)?
                    .cook(|path| {
                        let id = context.resolve_relative_path(path)?;
                        context.read_dependency_source(id, crate::image::MAX_PNG_BYTES)
                    })?;
                Ok(ImportedBundle::primary_only(
                    context.source_id(),
                    NpakEntryKind::Heightfield,
                    heightfield.encode_cooked().map_err(ImportError::adapter)?,
                    Vec::new(),
                ))
            }
        }

        importers.register(HeightfieldImporter)
    }
}
