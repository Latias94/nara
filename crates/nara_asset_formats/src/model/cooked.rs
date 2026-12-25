use std::{collections::TryReserveError, str};

use nara_core::{Affine3A, EntityUuid, wire::ByteReader};
use uuid::Uuid;

use crate::{AssetProductIdentityError, AssetProductRef, cooked::MAX_NPAK_ENTRY_BYTES};

use super::{
    MAX_SKELETON_JOINTS, Material3dAssetError, MeshAssetError, ModelAsset, ModelAssetError,
    ModelClipKind, ModelNode, ModelPrimitive, ModelSkin, ModelTypedClip, SkeletonAsset,
    SkeletonAssetError, SkeletonJoint,
};

mod attachments;
mod material;
mod mesh;

const SKELETON_VERSION: u16 = 1;
const MODEL_VERSION: u16 = 1;
// Node counts are bounded to 2^20. The high bits announce optional trailing tables after the
// clips so truncating an extended asset can never yield a valid plain model.
const HAS_LODS: u32 = 1 << 31;
/// `NMDL` v1 header flag announcing a trailing 32-byte `NCHR` character rig product reference.
pub const HAS_CHARACTER_RIG: u32 = 1 << 30;
/// `NMDL` v1 header flag announcing a trailing typed clip table (`PCLIP` / `PDB0` / `NPAN`).
pub const HAS_TYPED_CLIPS: u32 = 1 << 29;
const MODEL_FLAGS_MASK: u32 = HAS_LODS | HAS_CHARACTER_RIG | HAS_TYPED_CLIPS;
const SKELETON_MAGIC: &[u8; 4] = b"NSKL";
const MODEL_MAGIC: &[u8; 4] = b"NMDL";
const AFFINE_BYTES: usize = 12 * size_of::<f32>();
const HIERARCHY_ROW_BYTES: usize = size_of::<u32>() + AFFINE_BYTES + size_of::<u16>();
const PRODUCT_BYTES: usize = 32;
const NO_PARENT: u32 = u32::MAX;
// Nodes and morph targets can use a few bytes on disk for several inline optional values.
const MAX_EXPANDED_ROWS: usize = 1 << 20;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CookedModelAssetError {
    #[error("invalid cooked 3D asset: {0}")]
    InvalidCooked(&'static str),
    #[error("unsupported cooked 3D asset version {0}")]
    UnsupportedVersion(u16),
    #[error("cooked 3D asset exceeds the {MAX_NPAK_ENTRY_BYTES}-byte limit")]
    TooLarge,
    #[error("cooked 3D asset table exceeds the {MAX_EXPANDED_ROWS}-row limit")]
    TooManyRows,
    #[error("3D asset name is {0} bytes long and must fit in a u16 length field")]
    NameTooLong(usize),
    #[error("cooked 3D asset name is not valid UTF-8: {0}")]
    Utf8(#[from] str::Utf8Error),
    #[error("could not allocate cooked 3D asset data: {0}")]
    Capacity(#[from] TryReserveError),
    #[error("invalid product reference: {0}")]
    Product(#[from] AssetProductIdentityError),
    #[error(transparent)]
    Mesh(#[from] MeshAssetError),
    #[error(transparent)]
    Skeleton(#[from] SkeletonAssetError),
    #[error(transparent)]
    Material(#[from] Material3dAssetError),
    #[error(transparent)]
    Model(#[from] ModelAssetError),
}

use CookedModelAssetError::InvalidCooked;

impl SkeletonAsset {
    /// Encodes NSKL v1. A `u16` version and `u32` joint count follow the magic.
    /// Each row holds its parent `u32` (`u32::MAX` for a root), rest transform, name as
    /// `u16` byte length plus UTF-8, and inverse bind transform. Transforms are twelve
    /// `f32` components in column order (three linear columns and a translation column).
    /// All numeric fields are little-endian.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedModelAssetError> {
        let mut bytes = header(SKELETON_MAGIC, SKELETON_VERSION);
        bytes.extend_from_slice(&(self.joints().len() as u32).to_le_bytes());
        for joint in self.joints() {
            write_hierarchy_row(&mut bytes, joint.parent, joint.local_transform, &joint.name)?;
            reserve(&mut bytes, AFFINE_BYTES)?;
            write_floats(&mut bytes, joint.inverse_bind.to_cols_array());
        }
        Ok(bytes)
    }

    /// Decodes exactly one NSKL v1 payload and validates the joint palette.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CookedModelAssetError> {
        let mut reader = Reader::open_version(bytes, SKELETON_MAGIC, SKELETON_VERSION)?;
        let count = reader.count()?;
        if !(1..=MAX_SKELETON_JOINTS).contains(&count) {
            return Err(SkeletonAssetError::InvalidJointCount(count).into());
        }
        let joints = reader.rows(count, HIERARCHY_ROW_BYTES + AFFINE_BYTES, |reader| {
            Ok(SkeletonJoint {
                parent: reader.parent()?,
                local_transform: reader.affine()?,
                name: reader.name()?,
                inverse_bind: reader.affine()?,
            })
        })?;
        reader.finish()?;
        Ok(Self::new(joints)?)
    }
}

impl ModelAsset {
    /// Encodes NMDL v1. A little-endian `u16` version and `u32` node count follow the magic.
    /// Each node starts with its UUID and the parent, transform, and name in NSKL row order.
    /// An optional skin contains the skeleton product, a `u32` joint count, and one `u32`
    /// node index per palette slot. A `u32` primitive count precedes each primitive's mesh
    /// product and optional material product. Each node ends with optional morph weights
    /// (nonzero `u32` count and `f32` values), camera, and light, in that order. A `u32` animation
    /// count precedes the clip products after the nodes. Products use
    /// [`AssetProductRef::to_bytes`]. All numbers are little-endian. Optional fields use
    /// a 0/1 presence byte. The model can contain up to 2^20 nodes and up to 2^20 weights per node.
    ///
    /// Both attachments start with an optional UTF-8 name and right, up, and forward XYZ axes.
    /// For a camera, tag 0 stores vertical FOV, near, optional aspect ratio, and optional far.
    /// Tag 1 stores orthographic half width, half height, near, and far. For a light, RGB and
    /// intensity follow the axes, then the kind tag. Tag 0 is directional. Tag 1 stores an
    /// optional point range. Tag 2 stores the spot's inner and outer half-angles and optional range.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedModelAssetError> {
        check_expanded_rows(self.nodes().len())?;
        let mut bytes = header(MODEL_MAGIC, MODEL_VERSION);
        let flags = (if self.lods.is_empty() { 0 } else { HAS_LODS })
            | (if self.character_rig.is_some() {
                HAS_CHARACTER_RIG
            } else {
                0
            })
            | (if self.typed_clips.is_empty() {
                0
            } else {
                HAS_TYPED_CLIPS
            });
        bytes.extend_from_slice(&(flags | self.nodes().len() as u32).to_le_bytes());
        for node in self.nodes() {
            reserve(&mut bytes, 16)?;
            bytes.extend_from_slice(node.id.as_uuid().as_bytes());
            write_hierarchy_row(&mut bytes, node.parent, node.local_transform, &node.name)?;
            reserve(&mut bytes, 1)?;
            bytes.push(u8::from(node.skin.is_some()));
            if let Some(skin) = &node.skin {
                reserve(
                    &mut bytes,
                    PRODUCT_BYTES + size_of::<u32>() * (1 + skin.joints.len()),
                )?;
                bytes.extend_from_slice(&skin.skeleton.to_bytes());
                bytes.extend_from_slice(&(skin.joints.len() as u32).to_le_bytes());
                for joint in &skin.joints {
                    bytes.extend_from_slice(&joint.to_le_bytes());
                }
            }
            let count = u32::try_from(node.primitives.len())
                .map_err(|_| CookedModelAssetError::TooLarge)?;
            reserve(&mut bytes, size_of::<u32>())?;
            bytes.extend_from_slice(&count.to_le_bytes());
            for primitive in &node.primitives {
                reserve(
                    &mut bytes,
                    PRODUCT_BYTES + 1 + product_len(primitive.material),
                )?;
                bytes.extend_from_slice(&primitive.mesh.to_bytes());
                write_optional_product(&mut bytes, primitive.material);
            }
            write_optional(&mut bytes, node.morph_weights.as_deref(), write_weights)?;
            write_optional(&mut bytes, node.camera.as_ref(), attachments::write_camera)?;
            write_optional(&mut bytes, node.light.as_ref(), attachments::write_light)?;
        }
        let clips = self.animation_clips();
        let clip_bytes = clips
            .len()
            .checked_mul(PRODUCT_BYTES)
            .and_then(|bytes| bytes.checked_add(size_of::<u32>()))
            .ok_or(CookedModelAssetError::TooLarge)?;
        reserve(&mut bytes, clip_bytes)?;
        bytes.extend_from_slice(&(clips.len() as u32).to_le_bytes());
        for clip in clips {
            bytes.extend_from_slice(&clip.to_bytes());
        }
        if !self.lods.is_empty() {
            check_expanded_rows(self.lods.len())?;
            reserve(&mut bytes, 4)?;
            bytes.extend_from_slice(&(self.lods.len() as u32).to_le_bytes());
            for levels in self.lods.values() {
                check_expanded_rows(levels.len())?;
                reserve(&mut bytes, 4)?;
                bytes.extend_from_slice(&(levels.len() as u32).to_le_bytes());
                for level in levels {
                    reserve(&mut bytes, PRODUCT_BYTES + 8)?;
                    bytes.extend_from_slice(&level.mesh.to_bytes());
                    bytes.extend_from_slice(&level.triangle_count.to_le_bytes());
                    bytes.extend_from_slice(&level.geometric_error.to_le_bytes());
                    write_optional(&mut bytes, level.max_distance, attachments::write_float)?;
                    write_optional(&mut bytes, level.bounds, |bytes, bounds| {
                        reserve(bytes, 24)?;
                        write_floats(bytes, bounds.min().to_array());
                        write_floats(bytes, bounds.max().to_array());
                        Ok(())
                    })?;
                }
            }
        }
        if let Some(rig) = self.character_rig {
            reserve(&mut bytes, PRODUCT_BYTES)?;
            bytes.extend_from_slice(&rig.to_bytes());
        }
        if !self.typed_clips.is_empty() {
            check_expanded_rows(self.typed_clips.len())?;
            let row_bytes = 1 + PRODUCT_BYTES;
            let section_bytes = self
                .typed_clips
                .len()
                .checked_mul(row_bytes)
                .and_then(|total| total.checked_add(size_of::<u32>()))
                .ok_or(CookedModelAssetError::TooLarge)?;
            reserve(&mut bytes, section_bytes)?;
            bytes.extend_from_slice(&(self.typed_clips.len() as u32).to_le_bytes());
            for clip in &self.typed_clips {
                bytes.push(match clip.kind {
                    ModelClipKind::PropertyAnimation => 0,
                    ModelClipKind::SkeletalClip => 1,
                    ModelClipKind::PoseDatabase => 2,
                });
                bytes.extend_from_slice(&clip.product.to_bytes());
            }
        }
        Ok(bytes)
    }

    /// Decodes exactly one NMDL v1 payload and validates the hierarchy and product links.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CookedModelAssetError> {
        let mut reader = Reader::open_version(bytes, MODEL_MAGIC, MODEL_VERSION)?;
        let tagged = u32::from_le_bytes(reader.array()?);
        let count = (tagged & !MODEL_FLAGS_MASK) as usize;
        check_expanded_rows(count)?;
        let nodes = reader.variable_rows(
            count,
            16 + HIERARCHY_ROW_BYTES + 1 + size_of::<u32>() + 3,
            |reader| {
                let id = EntityUuid::try_from_uuid(Uuid::from_bytes(reader.array()?))
                    .map_err(|_| InvalidCooked("nil model node UUID"))?;
                let parent = reader.parent()?;
                let local_transform = reader.affine()?;
                let name = reader.name()?;
                let skin = reader.optional(|reader| {
                    let skeleton = reader.product()?;
                    let count = reader.count()?;
                    if !(1..=MAX_SKELETON_JOINTS).contains(&count) {
                        return Err(InvalidCooked("invalid model skin palette length"));
                    }
                    let joints = reader.rows(count, size_of::<u32>(), |reader| {
                        Ok(u32::from_le_bytes(reader.array()?))
                    })?;
                    Ok(ModelSkin { skeleton, joints })
                })?;
                let count = reader.count()?;
                let primitives = reader.rows(count, PRODUCT_BYTES + 1, |reader| {
                    Ok(ModelPrimitive {
                        mesh: reader.product()?,
                        material: reader.optional(Reader::product)?,
                    })
                })?;
                Ok(ModelNode {
                    id,
                    name,
                    parent,
                    local_transform,
                    primitives,
                    skin,
                    morph_weights: reader.optional(read_weights)?,
                    camera: reader.optional(attachments::read_camera)?,
                    light: reader.optional(attachments::read_light)?,
                })
            },
        )?;
        let count = reader.count()?;
        let clips = reader.rows(count, PRODUCT_BYTES, Reader::product)?;
        let mut model = Self::with_animations(nodes, clips)?;
        if tagged & HAS_LODS != 0 {
            let count = reader.count()?;
            check_expanded_rows(count)?;
            if count == 0 {
                return Err(InvalidCooked("empty LOD table"));
            }
            let manifests = reader.variable_rows(count, 4, |reader| {
                let count = reader.count()?;
                check_expanded_rows(count)?;
                reader.rows(count, PRODUCT_BYTES + 10, |reader| {
                    Ok(super::ModelPrimitiveLod {
                        mesh: reader.product()?,
                        triangle_count: u32::from_le_bytes(reader.array()?),
                        geometric_error: reader.float()?,
                        max_distance: reader.optional(Reader::float)?,
                        bounds: reader.optional(|reader| {
                            nara_core::Aabb3d::new(
                                reader.floats::<3>()?.into(),
                                reader.floats::<3>()?.into(),
                            )
                            .ok_or(InvalidCooked("invalid LOD bounds"))
                        })?,
                    })
                })
            })?;
            model = model.with_primitive_lods(manifests)?;
        }
        if tagged & HAS_CHARACTER_RIG != 0 {
            let rig = reader.product()?;
            model = model.with_character_rig(rig)?;
        }
        if tagged & HAS_TYPED_CLIPS != 0 {
            let count = reader.count()?;
            check_expanded_rows(count)?;
            if count == 0 {
                return Err(InvalidCooked("empty typed clips table"));
            }
            let typed_clips = reader.rows(count, 1 + PRODUCT_BYTES, |reader| {
                let kind = match reader.array()? {
                    [0] => ModelClipKind::PropertyAnimation,
                    [1] => ModelClipKind::SkeletalClip,
                    [2] => ModelClipKind::PoseDatabase,
                    _ => return Err(InvalidCooked("unknown model clip kind")),
                };
                Ok(ModelTypedClip {
                    product: reader.product()?,
                    kind,
                })
            })?;
            model = model.with_typed_clips(typed_clips)?;
        }
        reader.finish()?;
        Ok(model)
    }
}

fn header(magic: &[u8; 4], version: u16) -> Vec<u8> {
    [magic.as_slice(), &version.to_le_bytes()].concat()
}

fn reserve(bytes: &mut Vec<u8>, additional: usize) -> Result<(), CookedModelAssetError> {
    if additional > MAX_NPAK_ENTRY_BYTES - bytes.len() {
        return Err(CookedModelAssetError::TooLarge);
    }
    Ok(bytes.try_reserve(additional)?)
}

fn check_expanded_rows(count: usize) -> Result<(), CookedModelAssetError> {
    if count > MAX_EXPANDED_ROWS {
        return Err(CookedModelAssetError::TooManyRows);
    }
    Ok(())
}

fn write_floats<const N: usize>(bytes: &mut Vec<u8>, values: [f32; N]) {
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
}

fn write_hierarchy_row(
    bytes: &mut Vec<u8>,
    parent: Option<u32>,
    transform: Affine3A,
    name: &str,
) -> Result<(), CookedModelAssetError> {
    reserve(bytes, size_of::<u32>() + AFFINE_BYTES)?;
    bytes.extend_from_slice(&parent.unwrap_or(NO_PARENT).to_le_bytes());
    write_floats(bytes, transform.to_cols_array());
    write_name(bytes, name)
}

fn write_name(bytes: &mut Vec<u8>, name: &str) -> Result<(), CookedModelAssetError> {
    let len =
        u16::try_from(name.len()).map_err(|_| CookedModelAssetError::NameTooLong(name.len()))?;
    reserve(bytes, size_of::<u16>() + name.len())?;
    bytes.extend_from_slice(&len.to_le_bytes());
    bytes.extend_from_slice(name.as_bytes());
    Ok(())
}

fn write_optional<T>(
    bytes: &mut Vec<u8>,
    value: Option<T>,
    write: impl FnOnce(&mut Vec<u8>, T) -> Result<(), CookedModelAssetError>,
) -> Result<(), CookedModelAssetError> {
    reserve(bytes, 1)?;
    bytes.push(u8::from(value.is_some()));
    if let Some(value) = value {
        write(bytes, value)?;
    }
    Ok(())
}

fn write_weights(bytes: &mut Vec<u8>, weights: &[f32]) -> Result<(), CookedModelAssetError> {
    check_expanded_rows(weights.len())?;
    let size = size_of_val(weights)
        .checked_add(size_of::<u32>())
        .ok_or(CookedModelAssetError::TooLarge)?;
    reserve(bytes, size)?;
    bytes.extend_from_slice(&(weights.len() as u32).to_le_bytes());
    for weight in weights {
        bytes.extend_from_slice(&weight.to_le_bytes());
    }
    Ok(())
}

fn read_weights(reader: &mut Reader<'_>) -> Result<Vec<f32>, CookedModelAssetError> {
    let count = reader.count()?;
    if count == 0 {
        return Err(InvalidCooked("empty model morph weight override"));
    }
    check_expanded_rows(count)?;
    reader.rows(count, size_of::<f32>(), Reader::float)
}

fn product_len(product: Option<AssetProductRef>) -> usize {
    usize::from(product.is_some()) * PRODUCT_BYTES
}

fn write_optional_product(bytes: &mut Vec<u8>, product: Option<AssetProductRef>) {
    bytes.push(u8::from(product.is_some()));
    if let Some(reference) = product {
        bytes.extend_from_slice(&reference.to_bytes());
    }
}

struct Reader<'a>(ByteReader<'a>);

impl<'a> Reader<'a> {
    fn open_version(
        bytes: &'a [u8],
        magic: &[u8; 4],
        expected: u16,
    ) -> Result<Self, CookedModelAssetError> {
        if bytes.len() > MAX_NPAK_ENTRY_BYTES {
            return Err(CookedModelAssetError::TooLarge);
        }
        let mut reader = Self(ByteReader::new(bytes));
        if reader.take(magic.len())? != magic {
            return Err(InvalidCooked("incorrect magic"));
        }
        let version = reader
            .0
            .u16()
            .map_err(|_| InvalidCooked("truncated field"))?;
        if version != expected {
            return Err(CookedModelAssetError::UnsupportedVersion(version));
        }
        Ok(reader)
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], CookedModelAssetError> {
        self.0
            .take(count)
            .map_err(|_| InvalidCooked("truncated field"))
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], CookedModelAssetError> {
        self.0.array().map_err(|_| InvalidCooked("truncated field"))
    }

    fn count(&mut self) -> Result<usize, CookedModelAssetError> {
        usize::try_from(self.0.u32().map_err(|_| InvalidCooked("truncated field"))?)
            .map_err(|_| CookedModelAssetError::TooLarge)
    }

    fn floats<const N: usize>(&mut self) -> Result<[f32; N], CookedModelAssetError> {
        self.0
            .floats()
            .map_err(|_| InvalidCooked("truncated field"))
    }

    fn float(&mut self) -> Result<f32, CookedModelAssetError> {
        self.0.f32().map_err(|_| InvalidCooked("truncated field"))
    }

    fn boolean(&mut self) -> Result<bool, CookedModelAssetError> {
        self.0.bool().map_err(|error| match error {
            nara_core::wire::WireError::Truncated => InvalidCooked("truncated field"),
            _ => InvalidCooked("invalid boolean or presence tag"),
        })
    }

    fn optional<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, CookedModelAssetError>,
    ) -> Result<Option<T>, CookedModelAssetError> {
        self.boolean()?.then(|| read(self)).transpose()
    }

    fn product(&mut self) -> Result<AssetProductRef, CookedModelAssetError> {
        Ok(AssetProductRef::from_bytes(self.array()?)?)
    }

    fn parent(&mut self) -> Result<Option<u32>, CookedModelAssetError> {
        let parent = u32::from_le_bytes(self.array()?);
        Ok((parent != NO_PARENT).then_some(parent))
    }

    fn affine(&mut self) -> Result<Affine3A, CookedModelAssetError> {
        Ok(Affine3A::from_cols_array(&self.floats()?))
    }

    fn name(&mut self) -> Result<String, CookedModelAssetError> {
        let len = usize::from(u16::from_le_bytes(self.array()?));
        let name = str::from_utf8(self.take(len)?)?;
        let mut owned = String::new();
        owned.try_reserve_exact(len)?;
        owned.push_str(name);
        Ok(owned)
    }

    fn check_rows(&self, count: usize, min_row_bytes: usize) -> Result<(), CookedModelAssetError> {
        if count > self.0.remaining() / min_row_bytes {
            return Err(InvalidCooked("record count exceeds remaining bytes"));
        }
        Ok(())
    }

    fn rows<T>(
        &mut self,
        count: usize,
        min_row_bytes: usize,
        mut read: impl FnMut(&mut Self) -> Result<T, CookedModelAssetError>,
    ) -> Result<Vec<T>, CookedModelAssetError> {
        self.check_rows(count, min_row_bytes)?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(count)?;
        for _ in 0..count {
            rows.push(read(self)?);
        }
        Ok(rows)
    }

    // A claimed count must not preallocate rows that are much larger in memory than on disk.
    fn variable_rows<T>(
        &mut self,
        count: usize,
        min_row_bytes: usize,
        mut read: impl FnMut(&mut Self) -> Result<T, CookedModelAssetError>,
    ) -> Result<Vec<T>, CookedModelAssetError> {
        self.check_rows(count, min_row_bytes)?;
        let mut rows = Vec::new();
        for _ in 0..count {
            let row = read(self)?;
            rows.try_reserve(1)?;
            rows.push(row);
        }
        Ok(rows)
    }

    fn finish(self) -> Result<(), CookedModelAssetError> {
        if !self.0.is_empty() {
            return Err(InvalidCooked("unexpected trailing bytes"));
        }
        Ok(())
    }
}
